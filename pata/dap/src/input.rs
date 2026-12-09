//! Input adapter for the DAP stream. The `dap` crate models `configurationDone` as a request
//! with no arguments, so a client that sends the spec's empty `"arguments": {}` gets a parse
//! error and the request is lost. This adapter makes that object null in such a message and
//! passes every other byte through as it was.

use std::io::{self, BufRead, BufReader, Read};

pub struct NormalizeInput<R: Read> {
    inner: BufReader<R>,
    /// The current message, rewritten, not yet read out.
    pending: Vec<u8>,
    pos: usize,
}

impl<R: Read> NormalizeInput<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner: BufReader::new(inner),
            pending: Vec::new(),
            pos: 0,
        }
    }

    /// Read the next message (its headers and body) into `pending`. False at the end of input.
    fn next_message(&mut self) -> io::Result<bool> {
        let mut other_headers = String::new();
        let mut length: Option<usize> = None;
        loop {
            let mut line = String::new();
            if self.inner.read_line(&mut line)? == 0 {
                if other_headers.is_empty() && length.is_none() {
                    return Ok(false);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mwisho wa ujumbe kabla ya kichwa",
                ));
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            match line.strip_prefix("Content-Length:") {
                Some(value) => length = value.trim().parse().ok(),
                None => other_headers.push_str(&line),
            }
        }
        let Some(length) = length else {
            // Not a message this adapter understands: the server reports it as before.
            self.pending = format!("{other_headers}\r\n").into_bytes();
            self.pos = 0;
            return Ok(true);
        };
        let mut body = vec![0; length];
        self.inner.read_exact(&mut body)?;
        let body = normalize_body(body);
        self.pending = format!("{other_headers}Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        self.pending.extend_from_slice(&body);
        self.pos = 0;
        Ok(true)
    }
}

/// The body with an empty `arguments` object of a `configurationDone` request made null; any
/// other body, or one that is not JSON, unchanged.
fn normalize_body(body: Vec<u8>) -> Vec<u8> {
    let Ok(mut message) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let empty_arguments = message
        .get("arguments")
        .and_then(serde_json::Value::as_object)
        .is_some_and(serde_json::Map::is_empty);
    let configuration_done = message.get("command").and_then(serde_json::Value::as_str)
        == Some("configurationDone");
    if configuration_done && empty_arguments {
        // The crate reads the request's `arguments` key as present but null for a request without
        // arguments.
        if let Some(object) = message.as_object_mut() {
            object.insert("arguments".to_string(), serde_json::Value::Null);
        }
        if let Ok(rewritten) = serde_json::to_vec(&message) {
            return rewritten;
        }
    }
    body
}

impl<R: Read> Read for NormalizeInput<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.pending.len() {
            if !self.next_message()? {
                return Ok(0);
            }
        }
        let available = &self.pending[self.pos..];
        let n = buf.len().min(available.len());
        buf[..n].copy_from_slice(&available[..n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dap::prelude::*;

    fn frame(body: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{body}", body.len())
    }

    /// The `configurationDone` with `"arguments": {}` that the crate rejects parses once
    /// normalized, and the messages around it are read unchanged.
    #[test]
    fn empty_arguments_on_configuration_done_are_dropped() {
        let first = r#"{"seq":1,"type":"request","command":"launch","arguments":{"program":"a.as"}}"#;
        let done = r#"{"seq":2,"type":"request","command":"configurationDone","arguments":{}}"#;
        let last = r#"{"seq":3,"type":"request","command":"disconnect","arguments":{}}"#;
        let input = format!("{}{}{}", frame(first), frame(done), frame(last));

        let mut reader = dap::server::Server::new(
            BufReader::new(NormalizeInput::new(input.as_bytes())),
            std::io::BufWriter::new(Vec::new()),
        );
        let mut commands = Vec::new();
        while let Some(request) = reader.poll_request().expect("every message parses") {
            commands.push(request.command);
        }
        assert_eq!(commands.len(), 3);
        assert!(matches!(commands[1], Command::ConfigurationDone));
        assert!(matches!(commands[2], Command::Disconnect(_)));
    }

    /// Bodies the adapter does not rewrite are passed through byte for byte.
    #[test]
    fn other_messages_pass_through_unchanged() {
        let body = r#"{"seq":5,"type":"request","command":"next","arguments":{}}"#;
        let input = frame(body);
        let mut out = String::new();
        NormalizeInput::new(input.as_bytes())
            .read_to_string(&mut out)
            .expect("read");
        assert_eq!(out, input);
    }
}
