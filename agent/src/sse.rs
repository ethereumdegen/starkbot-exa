//! Byte-oriented decoder adapted from omp-desktop; see LICENSE-THIRD-PARTY.
use anyhow::{Result, anyhow, bail};

pub(crate) const MAX_FRAME_BYTES: usize = 512 * 1024;

pub(crate) struct Event {
    pub name: String,
    pub data: String,
}

#[derive(Default)]
pub(crate) struct Decoder {
    line: Vec<u8>,
    name: String,
    data: String,
    has_data: bool,
    after_cr: bool,
    started: bool,
    frame_bytes: usize,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Event>> {
        let mut events = Vec::new();
        for &byte in bytes {
            if self.after_cr {
                self.after_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            self.frame_bytes += 1;
            if self.frame_bytes > MAX_FRAME_BYTES {
                bail!("Provider SSE frame exceeds the byte limit");
            }
            if byte == b'\r' || byte == b'\n' {
                self.finish_line(&mut events)?;
                self.after_cr = byte == b'\r';
            } else {
                self.line.push(byte);
            }
        }
        Ok(events)
    }

    fn finish_line(&mut self, events: &mut Vec<Event>) -> Result<()> {
        let mut line = std::str::from_utf8(&self.line)
            .map_err(|_| anyhow!("Provider SSE contains invalid UTF-8"))?;
        if !self.started {
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
            self.started = true;
        }
        if line.is_empty() {
            if self.has_data {
                self.data.pop();
                events.push(Event {
                    name: std::mem::take(&mut self.name),
                    data: std::mem::take(&mut self.data),
                });
                self.has_data = false;
            } else {
                self.name.clear();
            }
            self.frame_bytes = 0;
        } else if !line.starts_with(':') {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => {
                    self.name.clear();
                    self.name.push_str(value);
                }
                "data" => {
                    self.data.push_str(value);
                    self.data.push('\n');
                    self.has_data = true;
                }
                "id" | "retry" => {}
                _ => bail!("Provider response is not an SSE stream"),
            }
        }
        self.line.clear();
        Ok(())
    }

    pub fn finish(&self) -> Result<()> {
        if !self.line.is_empty() || self.has_data || !self.name.is_empty() {
            bail!("Provider SSE ended inside an unfinished frame");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_utf8_and_crlf_split_is_lossless() {
        let source =
            "\u{feff}: ping\r\nevent: text\r\ndata: hé🌍\r\ndata: second\r\n\r\ndata: done\n\n";
        for split in 0..=source.len() {
            let mut decoder = Decoder::default();
            let mut events = decoder.push(&source.as_bytes()[..split]).unwrap();
            events.extend(decoder.push(&source.as_bytes()[split..]).unwrap());
            decoder.finish().unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].name, "text");
            assert_eq!(events[0].data, "hé🌍\nsecond");
        }
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        for byte in source.as_bytes() {
            events.extend(decoder.push(&[*byte]).unwrap());
        }
        assert_eq!(events[1].data, "done");
    }

    #[test]
    fn rejects_invalid_utf8_truncation_and_comment_flood() {
        assert!(Decoder::default().push(b"data: \xff\n\n").is_err());
        let mut decoder = Decoder::default();
        decoder.push(b"data: incomplete").unwrap();
        assert!(decoder.finish().is_err());
        let mut decoder = Decoder::default();
        let line = b": keepalive\n";
        for _ in 0..MAX_FRAME_BYTES / line.len() {
            decoder.push(line).unwrap();
        }
        assert!(decoder.push(&vec![b'x'; line.len()]).is_err());
    }
}
