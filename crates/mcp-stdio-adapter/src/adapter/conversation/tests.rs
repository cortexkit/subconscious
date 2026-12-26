use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::io::{AsyncBufRead, AsyncRead, ReadBuf};

use super::{read_frame, OutputEnd};

/// Output that comes in pieces of at most `piece` bytes. Counts how often the
/// reader looked for more.
struct Output {
    bytes: Vec<u8>,
    at: usize,
    piece: usize,
    looks: usize,
}

impl Output {
    fn new(bytes: impl Into<Vec<u8>>, piece: usize) -> Self {
        Self {
            bytes: bytes.into(),
            at: 0,
            piece,
            looks: 0,
        }
    }
}

impl AsyncRead for Output {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.looks += 1;
        let end = self.bytes.len().min(self.at + buf.remaining());
        buf.put_slice(&self.bytes[self.at..end]);
        self.at = end;
        Poll::Ready(Ok(()))
    }
}

impl AsyncBufRead for Output {
    fn poll_fill_buf(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
        let this = self.get_mut();
        this.looks += 1;
        let end = this.bytes.len().min(this.at + this.piece);
        Poll::Ready(Ok(&this.bytes[this.at..end]))
    }

    fn consume(self: Pin<&mut Self>, amount: usize) {
        self.get_mut().at += amount;
    }
}

#[tokio::test]
async fn a_long_line_is_read_piece_by_piece_and_not_byte_by_byte() {
    let mut bytes = vec![b'x'; 1024 * 1024];
    bytes.push(b'\n');
    let mut output = Output::new(bytes, 8192);
    let line = read_frame(&mut output, 4 * 1024 * 1024).await.unwrap();
    assert_eq!(line, vec![b'x'; 1024 * 1024]);
    assert_eq!(output.looks, 129);
}

#[tokio::test]
async fn lines_end_where_they_should_however_the_output_is_cut() {
    for piece in 1..=12 {
        let mut output = Output::new("abcd\n\nefgh\nrest", piece);
        for expected in ["abcd", "", "efgh"] {
            let line = read_frame(&mut output, 4).await.unwrap();
            assert_eq!(line, expected.as_bytes(), "{piece}");
        }
        // The output ended inside a line.
        assert_eq!(read_frame(&mut output, 4).await, Err(OutputEnd::Closed));

        for too_long in ["abcde", "abcdefgh\n"] {
            let mut output = Output::new(too_long, piece);
            assert_eq!(
                read_frame(&mut output, 4).await,
                Err(OutputEnd::Framing { observed_bytes: 5 }),
                "{piece}"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_call_given_up_before_it_was_sent_lets_go_of_its_request() {
    use std::{process::Stdio, sync::Arc, time::Duration};

    use super::{CallEnd, Conversation, Room};

    let process = tokio::process::Command::new("sleep")
        .arg("60")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // Nobody serves the queues, as while a write to the child is stuck.
    let (child, _queues) = Conversation::new(
        process,
        Arc::new(Room::new(1)),
        Duration::from_secs(5),
        1024,
    );
    let payload = Arc::new(serde_json::json!({"method": "tools/call"}));
    for _ in 0..3 {
        let call = child.begin(&payload).unwrap();
        assert_eq!(Arc::strong_count(&payload), 2);
        assert_eq!(call.give_up().await, Err(CallEnd::GivenUp { sent: false }));
        assert_eq!(Arc::strong_count(&payload), 1);
    }
}
