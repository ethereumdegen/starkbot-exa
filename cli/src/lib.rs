//! Shared authenticated-stream framing for the CLI and optional native desktop.
use anyhow::{Result, bail};

const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub id: String,
    pub event: String,
    pub data: String,
}

/// Byte-oriented SSE decoder: UTF-8 is decoded only after a full line arrives.
/// Supports CR, LF, CRLF, comments, multiline data, BOM, and persistent IDs.
#[derive(Default)]
pub struct SseDecoder {
    line: Vec<u8>,
    data: String,
    event: String,
    id: String,
    skip_lf: bool,
    started: bool,
}
impl SseDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseFrame>> {
        let mut frames = Vec::new();
        for &byte in bytes {
            if self.skip_lf {
                self.skip_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if byte == b'\r' || byte == b'\n' {
                self.finish_line(&mut frames)?;
                self.skip_lf = byte == b'\r';
            } else {
                if self.line.len() + self.data.len() + self.event.len() + self.id.len()
                    >= MAX_FRAME_BYTES
                {
                    bail!("SSE frame exceeds 8 MiB");
                }
                self.line.push(byte);
            }
        }
        Ok(frames)
    }

    fn finish_line(&mut self, frames: &mut Vec<SseFrame>) -> Result<()> {
        let mut line = std::str::from_utf8(&self.line)?;
        if !self.started {
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
            self.started = true;
        }
        if line.is_empty() {
            if !self.data.is_empty() {
                self.data.pop(); // final newline added for the last data field
                frames.push(SseFrame {
                    id: self.id.clone(),
                    event: if self.event.is_empty() {
                        "message".into()
                    } else {
                        std::mem::take(&mut self.event)
                    },
                    data: std::mem::take(&mut self.data),
                });
            }
            self.event.clear();
        } else if !line.starts_with(':') {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "data" => {
                    self.data.push_str(value);
                    self.data.push('\n');
                }
                "event" => {
                    self.event.clear();
                    self.event.push_str(value);
                }
                "id" if !value.contains('\0') => {
                    self.id.clear();
                    self.id.push_str(value);
                }
                _ => {}
            }
        }
        self.line.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_and_crlf_at_every_chunk_boundary() {
        let input = "\u{feff}: keepalive\r\nid: 42\r\nevent: text_delta\r\ndata: {\"text\":\"hi 🦀 世界\"}\r\n\r\n".as_bytes();
        for split in 0..=input.len() {
            let mut decoder = SseDecoder::default();
            let mut frames = decoder.push(&input[..split]).unwrap();
            frames.extend(decoder.push(&input[split..]).unwrap());
            assert_eq!(
                frames,
                vec![SseFrame {
                    id: "42".into(),
                    event: "text_delta".into(),
                    data: "{\"text\":\"hi 🦀 世界\"}".into()
                }]
            );
        }
    }

    #[test]
    fn multiline_cursor_comments_and_empty_id() {
        let mut decoder = SseDecoder::default();
        let frames = decoder
            .push(b"id: 7\rdata: first\rdata: second\r\r: ping\ndata: third\n\nid:\ndata:\n\n")
            .unwrap();
        assert_eq!(
            frames
                .iter()
                .map(|f| (f.id.as_str(), f.data.as_str()))
                .collect::<Vec<_>>(),
            vec![("7", "first\nsecond"), ("7", "third"), ("", "")]
        );
    }

    #[test]
    fn partial_event_is_not_dispatched() {
        let mut decoder = SseDecoder::default();
        assert!(decoder.push(b"data: incomplete\n").unwrap().is_empty());
        assert_eq!(decoder.push(b"\n").unwrap()[0].data, "incomplete");
    }

    #[test]
    fn rejects_invalid_utf8_and_oversize_frames() {
        assert!(SseDecoder::default().push(b"data: \xff\n").is_err());
        assert!(
            SseDecoder::default()
                .push(&vec![b'x'; MAX_FRAME_BYTES + 1])
                .is_err()
        );
    }
}
