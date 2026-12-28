use std::{hint::black_box, io};

/// A recovery input. It isn't printable, and its buffer is cleared after use.
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn new(words: String) -> Self {
        Self(words.into_bytes())
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    pub(crate) fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("input is UTF-8")
    }

    pub(crate) fn push_str(&mut self, text: &str) -> bool {
        if text.len() > self.0.capacity() - self.0.len() {
            return false;
        }
        self.0.extend_from_slice(text.as_bytes());
        true
    }

    pub(crate) fn pop(&mut self) {
        if let Some((index, _)) = self.as_str().char_indices().next_back() {
            self.truncate(index);
        }
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.0[len..].fill(0);
        black_box(self.0.as_slice());
        self.0.truncate(len);
    }

    pub(crate) fn keep_from(&mut self, start: usize) {
        self.0.copy_within(start.., 0);
        self.truncate(self.0.len() - start);
    }

    pub(crate) fn read_bounded(reader: &mut impl io::Read, max: usize) -> io::Result<Self> {
        let mut bytes = Self(vec![0; max + 1]);
        let mut len = 0;
        while len <= max {
            match reader.read(&mut bytes.0[len..]) {
                Ok(0) => {
                    bytes.truncate(len);
                    return Ok(bytes);
                }
                Ok(n) => len += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("the program's answer is too long"))
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.truncate(0);
    }
}
