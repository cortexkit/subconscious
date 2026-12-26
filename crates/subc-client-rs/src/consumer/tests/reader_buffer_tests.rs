use super::*;
use std::sync::atomic::AtomicUsize;
use tokio::io::ReadBuf;

/// Gives out at most `chunk` bytes per read and counts the reads that got any.
struct CountedReads {
    bytes: Vec<u8>,
    at: usize,
    chunk: usize,
    reads: Arc<AtomicUsize>,
}

impl AsyncRead for CountedReads {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let at = self.at;
        let end = at + self.chunk.min(buf.remaining()).min(self.bytes.len() - at);
        if end > at {
            buf.put_slice(&self.bytes[at..end]);
            self.at = end;
            self.reads.fetch_add(1, Ordering::SeqCst);
        }
        Poll::Ready(Ok(()))
    }
}

#[tokio::test(start_paused = true)]
async fn frames_that_arrive_together_take_one_read_and_split_frames_stay_whole() {
    const FRAMES: u64 = 100;
    for (chunk, expected_reads) in [(usize::MAX, Some(1)), (7, None)] {
        let (shared, consumer, _receiver) = route_open_stand_in(seeded_random(1));
        let mut pushes = consumer.control_pushes(FRAMES as usize);
        let mut bytes = Vec::new();
        for n in 0..FRAMES {
            let body = serde_json::to_vec(&serde_json::json!({"op": "test", "n": n})).unwrap();
            let frame = Frame::build(FrameType::Push, Flags(0), 0, 0, 0, body).unwrap();
            write_frame(&mut bytes, &frame).await.unwrap();
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let reader = CountedReads {
            bytes,
            at: 0,
            chunk,
            reads: Arc::clone(&reads),
        };
        reader_loop(Arc::clone(&shared), reader, 1).await;
        for n in 0..FRAMES {
            assert_eq!(pushes.try_recv().unwrap().body["n"], n);
        }
        assert!(pushes.try_recv().is_err());
        if let Some(expected) = expected_reads {
            assert_eq!(reads.load(Ordering::SeqCst), expected);
        }
        shared.close_sync("test complete");
    }
}
