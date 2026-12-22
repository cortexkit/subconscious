use std::time::Duration;

use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::oneshot,
};

use subc_transport::{write_frame, FrameIoError};

use super::{queued_frame_bytes, Frame, FrameSink, OutboundFrame, EGRESS_TERMINAL};

/// A place in the writer's FIFO, without a snapshot or a reply body. The
/// producer may prepare a frame only after the writer grants this turn.
pub(crate) struct WriterTurn {
    ready: oneshot::Sender<()>,
    frame: oneshot::Receiver<Frame>,
    finished: oneshot::Sender<()>,
}

impl std::fmt::Debug for WriterTurn {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("WriterTurn").finish_non_exhaustive()
    }
}

pub(crate) struct ReadyWriter {
    frame: oneshot::Sender<Frame>,
    finished: oneshot::Receiver<()>,
}

impl ReadyWriter {
    pub(crate) fn publish(self, frame: Frame) -> Option<oneshot::Receiver<()>> {
        self.frame.send(frame).ok()?;
        Some(self.finished)
    }
}

impl FrameSink {
    pub(crate) async fn reserve_writer_turn(&self, marker: Frame) -> Option<ReadyWriter> {
        let (ready, wait) = oneshot::channel();
        let (send, frame) = oneshot::channel();
        let (finished, completion) = oneshot::channel();
        let charge = self
            .charge_waiting(queued_frame_bytes(&marker), EGRESS_TERMINAL)
            .await
            .ok()?;
        let mut outbound = OutboundFrame::charged(marker, charge);
        outbound.writer_turn = Some(Box::new(WriterTurn {
            ready,
            frame,
            finished,
        }));
        if self
            .send_outbound(outbound, EGRESS_TERMINAL, || {})
            .await
            .ok()?
            != 0
        {
            return None;
        }
        wait.await.ok()?;
        Some(ReadyWriter {
            frame: send,
            finished: completion,
        })
    }
}

impl WriterTurn {
    pub(crate) async fn write<W: AsyncWrite + Unpin>(
        self,
        writer: &mut tokio::io::BufWriter<W>,
    ) -> Result<(), FrameIoError> {
        if self.ready.is_closed() {
            return Ok(());
        }
        writer.flush().await.map_err(FrameIoError::Io)?;
        if self.ready.send(()).is_err() {
            return Ok(());
        }
        // A dropped producer frees the turn immediately. The timeout also
        // leaves the FIFO usable if revalidation never reports completion.
        let Ok(Ok(frame)) = tokio::time::timeout(Duration::from_secs(6), self.frame).await else {
            return Ok(());
        };
        // Handoff committed the frame. Once started, finish it even if the
        // caller cancels: truncating a frame would corrupt the entire stream.
        write_frame(writer.get_mut(), &frame).await?;
        writer.get_mut().flush().await.map_err(FrameIoError::Io)?;
        let _ = self.finished.send(());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::{poll_fn, Future},
        task::Poll,
    };

    use subc_protocol::FrameType;
    use tokio::io::{duplex, AsyncReadExt, BufWriter};

    use super::*;

    #[tokio::test]
    async fn writer_turn_waits_for_buffered_output_before_signalling_ready() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (socket, mut peer) = duplex(2);
            let mut writer = BufWriter::with_capacity(8, socket);
            let prior = b"before";
            writer.write_all(prior).await.unwrap();
            assert_eq!(writer.buffer(), prior);

            let (ready, mut readiness) = oneshot::channel();
            let (producer, frame) = oneshot::channel();
            let (finished, _completion) = oneshot::channel();
            {
                let turn = WriterTurn {
                    ready,
                    frame,
                    finished,
                }
                .write(&mut writer);
                tokio::pin!(turn);
                // Poll once while the peer is still undrained. The tiny socket
                // accepts only part of the buffered output on this poll.
                assert!(poll_fn(|cx| Poll::Ready(turn.as_mut().poll(cx)))
                    .await
                    .is_pending());
                assert_eq!(
                    readiness.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                );

                let drain = async {
                    let mut received = [0; 6];
                    peer.read_exact(&mut received).await.unwrap();
                    assert_eq!(&received, prior);
                    readiness.await.unwrap();
                    drop(producer);
                };
                let (result, ()) = tokio::join!(turn, drain);
                result.unwrap();
            }

            let ordinary = Frame::build(
                FrameType::Pong,
                crate::control::control_flags(),
                0,
                0,
                17,
                vec![],
            )
            .unwrap();
            let send = async {
                write_frame(&mut writer, &ordinary).await.unwrap();
                writer.flush().await.unwrap();
            };
            let ((), received) = tokio::join!(send, subc_transport::read_frame(&mut peer));
            assert_eq!(received.unwrap(), Some(ordinary));
        })
        .await
        .expect("writer and peer can complete after the blocked flush");
    }
}
