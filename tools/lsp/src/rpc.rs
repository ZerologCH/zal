//! JSON-RPC 2.0 over stdio with LSP `Content-Length` framing.

use std::io::{self, BufRead, Write};

use serde_json::Value;

/// Largest message accepted (editors send whole documents on change).
const MAX_MESSAGE: usize = 64 << 20;

/// Next message, or `None` at end of input.
pub fn read_message(r: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut len: Option<usize> = None;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if len.is_some() {
                break;
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                let n: usize = v.trim().parse().map_err(|_| bad(format!("bad Content-Length: {v}")))?;
                if n > MAX_MESSAGE {
                    return Err(bad(format!("message of {n} bytes exceeds the {MAX_MESSAGE}-byte limit")));
                }
                len = Some(n);
            }
        }
    }
    let mut buf = vec![0; len.unwrap_or(0)];
    r.read_exact(&mut buf)?;
    serde_json::from_slice(&buf).map(Some).map_err(|e| bad(format!("invalid JSON: {e}")))
}

pub fn write_message(w: &mut impl Write, v: &Value) -> io::Result<()> {
    let body = serde_json::to_string(v).map_err(|e| bad(e.to_string()))?;
    write!(w, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    w.flush()
}

fn bad(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}
