//! Streaming mbox reader. Never holds more than one message in memory.
use std::io::{self, BufRead, BufReader, Read};

pub struct MboxReader<R: Read> {
    r: BufReader<R>,
    pending: Option<Vec<u8>>, // the first line of the next message ("From " line), already consumed
    started: bool,
}

impl<R: Read> MboxReader<R> {
    pub fn new(r: R) -> Self {
        Self { r: BufReader::with_capacity(1 << 20, r), pending: None, started: false }
    }

    /// Next raw message (without the leading "From " envelope line). Returns None at EOF.
    pub fn next_message(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut msg = Vec::new();
        let mut line = Vec::new();

        if !self.started {
            self.started = true;
            // skip to first envelope line
            loop {
                line.clear();
                if self.r.read_until(b'\n', &mut line)? == 0 { return Ok(None); }
                if line.starts_with(b"From ") { break; }
            }
        } else if self.pending.take().is_none() {
            return Ok(None);
        }

        loop {
            line.clear();
            if self.r.read_until(b'\n', &mut line)? == 0 {
                self.pending = None;
                break;
            }
            if line.starts_with(b"From ") {
                self.pending = Some(line.clone());
                break;
            }
            msg.extend_from_slice(&line);
        }
        if self.pending.is_none() && msg.is_empty() { return Ok(None); }
        // drop the blank separator line that precedes the next envelope line
        while msg.ends_with(b"\n\n") || msg.ends_with(b"\r\n\r\n") { msg.pop(); }
        Ok(Some(msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn splits() {
        let data = b"From - Mon\nSubject: a\n\nbody\n\nFrom - Tue\nSubject: b\n\n>From x\nend\n";
        let mut r = MboxReader::new(&data[..]);
        let a = r.next_message().unwrap().unwrap();
        assert!(a.starts_with(b"Subject: a"));
        let b = r.next_message().unwrap().unwrap();
        assert!(b.starts_with(b"Subject: b") && b.ends_with(b"end\n"));
        assert!(r.next_message().unwrap().is_none());
    }
}
