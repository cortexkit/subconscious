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
