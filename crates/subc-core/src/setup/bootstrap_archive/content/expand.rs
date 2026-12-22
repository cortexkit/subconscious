use std::io::{self, BufRead as _, BufReader, Read, Write};

use flate2::{Decompress, FlushDecompress, Status};

use super::{
    zip_layout::{Member, Method},
    MAX_BOOTSTRAP_EXECUTABLE_BYTES,
};

pub(super) fn copy(mut body: impl Read, member: Member, file: impl Write) -> io::Result<()> {
    let mut checked = Checked {
        file,
        crc: crc32fast::Hasher::new(),
    };
    let expanded = match member.method {
        // The layout check requires the stored sizes to match, and the caller
        // limits the input to the declared (already capped) member size.
        Method::Stored => io::copy(&mut body, &mut checked)?,
        Method::Deflated => inflate(body, member.compressed, &mut checked)?,
    };
    if expanded != member.expanded {
        return Err(invalid(
            "the expanded bootstrap executable does not match its ZIP size",
        ));
    }
    if checked.crc.finalize() != member.crc {
        return Err(invalid("the bootstrap ZIP member CRC does not match"));
    }
    Ok(())
}

fn inflate(body: impl Read, compressed: u64, mut output: impl Write) -> io::Result<u64> {
    let mut input = BufReader::new(body);
    let mut decoder = Decompress::new(false);
    let mut bytes = [0; 32 * 1024];
    loop {
        let before_in = decoder.total_in();
        let before_out = decoder.total_out();
        // Ask for at most one byte past the cap, even if the member declares
        // less. Do not write that extra byte to disk.
        let len = bytes
            .len()
            .min((MAX_BOOTSTRAP_EXECUTABLE_BYTES + 1 - before_out) as usize);
        let status =
            decoder.decompress(input.fill_buf()?, &mut bytes[..len], FlushDecompress::None)?;
        let used = (decoder.total_in() - before_in) as usize;
        let produced = (decoder.total_out() - before_out) as usize;
        if decoder.total_out() > MAX_BOOTSTRAP_EXECUTABLE_BYTES {
            return Err(invalid("the expanded bootstrap executable exceeds 256 MiB"));
        }
        input.consume(used);
        output.write_all(&bytes[..produced])?;
        if status == Status::StreamEnd {
            if decoder.total_in() != compressed {
                return Err(invalid(
                    "the deflated member does not consume its declared ZIP size",
                ));
            }
            return Ok(decoder.total_out());
        }
        if used == 0 && produced == 0 {
            return Err(invalid("the deflated member has no complete end of stream"));
        }
    }
}

struct Checked<W> {
    file: W,
    crc: crc32fast::Hasher,
}

impl<W: Write> Write for Checked<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.file.write(bytes)?;
        self.crc.update(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
