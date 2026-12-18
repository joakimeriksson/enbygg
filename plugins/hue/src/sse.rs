//! The bridge's event stream, without I/O: an HTTP/1.1 response (plain or chunked) carrying
//! server-sent events. Bytes go in; the status and each event's `data` come out.

#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    /// The response's status, once the headers are in.
    Status(u16),
    /// One event's data (its `data:` lines joined).
    Event(String),
}

/// Where a chunked body is: at a size line, inside a chunk, or at the CRLF after one.
#[derive(Debug, Default, Clone, Copy)]
enum Chunk {
    #[default]
    Size,
    Data(usize),
    End,
}

#[derive(Debug, Default)]
pub struct Stream {
    buf: Vec<u8>,
    headers_done: bool,
    chunked: bool,
    chunk: Chunk,
    body: Vec<u8>,
    data: Vec<String>,
}

/// Responses bigger than this before the headers end are not an event stream.
const MAX_HEADERS: usize = 16 * 1024;

impl Stream {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Out>, String> {
        let mut out = Vec::new();
        self.buf.extend_from_slice(bytes);
        if !self.headers_done {
            let Some(end) = find(&self.buf, b"\r\n\r\n") else {
                if self.buf.len() > MAX_HEADERS {
                    return Err("the response headers never ended".into());
                }
                return Ok(out);
            };
            let head = String::from_utf8_lossy(&self.buf[..end]).to_string();
            self.buf.drain(..end + 4);
            let mut lines = head.split("\r\n");
            let status = lines
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or("not an HTTP response")?;
            self.chunked = lines.any(|l| {
                let l = l.to_ascii_lowercase();
                l.starts_with("transfer-encoding:") && l.contains("chunked")
            });
            self.headers_done = true;
            out.push(Out::Status(status));
        }
        self.decode_body()?;
        self.events(&mut out);
        Ok(out)
    }

    /// Move decoded body bytes from `buf` to `body`.
    fn decode_body(&mut self) -> Result<(), String> {
        if !self.chunked {
            self.body.append(&mut self.buf);
            return Ok(());
        }
        loop {
            match self.chunk {
                Chunk::Size => {
                    let Some(end) = find(&self.buf, b"\r\n") else {
                        return Ok(());
                    };
                    let line = String::from_utf8_lossy(&self.buf[..end]).to_string();
                    let size =
                        usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
                            .map_err(|_| format!("bad chunk size `{line}`"))?;
                    self.buf.drain(..end + 2);
                    if size == 0 {
                        return Err("the event stream ended".into());
                    }
                    self.chunk = Chunk::Data(size);
                }
                Chunk::Data(left) => {
                    if self.buf.is_empty() {
                        return Ok(());
                    }
                    let take = left.min(self.buf.len());
                    self.body.extend(self.buf.drain(..take));
                    self.chunk = if take == left {
                        Chunk::End
                    } else {
                        Chunk::Data(left - take)
                    };
                }
                Chunk::End => {
                    if self.buf.len() < 2 {
                        return Ok(());
                    }
                    self.buf.drain(..2);
                    self.chunk = Chunk::Size;
                }
            }
        }
    }

    /// Complete lines of the body, as server-sent events.
    fn events(&mut self, out: &mut Vec<Out>) {
        while let Some(nl) = self.body.iter().position(|b| *b == b'\n') {
            let raw: Vec<u8> = self.body.drain(..=nl).collect();
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if !self.data.is_empty() {
                    out.push(Out::Event(self.data.join("\n")));
                    self.data.clear();
                }
            } else if let Some(d) = line.strip_prefix("data:") {
                self.data.push(d.strip_prefix(' ').unwrap_or(d).to_string());
            }
            // `id:`, `event:`, `retry:` and `: comments` carry nothing enbygg needs.
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_chunked_streams() {
        let mut s = Stream::new();
        let mut out = s
            .push(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n: hi\n\n")
            .unwrap();
        out.extend(s.push(b"id: 1:0\ndata: [{\"a\":").unwrap());
        out.extend(s.push(b"1}]\n\n").unwrap());
        assert_eq!(out, [Out::Status(200), Out::Event("[{\"a\":1}]".into())]);

        let mut s = Stream::new();
        let body = "data: [1]\n\ndata: [2]\n\n";
        let wire = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
            body.len(),
            body
        );
        let mut out = Vec::new();
        // One byte at a time: chunk boundaries anywhere.
        for b in wire.as_bytes() {
            out.extend(s.push(&[*b]).unwrap());
        }
        assert_eq!(
            out,
            [
                Out::Status(200),
                Out::Event("[1]".into()),
                Out::Event("[2]".into())
            ]
        );
        assert!(s.push(b"0\r\n\r\n").is_err(), "the end of the stream");
    }

    #[test]
    fn a_refused_key_shows_as_status() {
        let mut s = Stream::new();
        let out = s.push(b"HTTP/1.1 403 Forbidden\r\n\r\n").unwrap();
        assert_eq!(out, [Out::Status(403)]);
    }
}
