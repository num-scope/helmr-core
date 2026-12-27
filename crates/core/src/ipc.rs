use anyhow::{Result, ensure};
use helmr_protocol::{Error, MAX_FRAME, Response};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

// Keep partial frames across select! cancellation and cap memory before allocating.
pub async fn frame(reader: &mut (impl AsyncBufRead + Unpin), buf: &mut Vec<u8>) -> Result<Vec<u8>> {
    bounded_frame(reader, buf, MAX_FRAME).await
}
pub async fn bounded_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
    buf: &mut Vec<u8>,
    limit: usize,
) -> Result<Vec<u8>> {
    loop {
        let bytes = reader.fill_buf().await?;
        ensure!(!bytes.is_empty(), "connection closed");
        let end = bytes.iter().position(|b| *b == b'\n');
        let len = end.unwrap_or(bytes.len());
        ensure!(buf.len() + len <= limit, "frame too large");
        buf.extend_from_slice(&bytes[..len]);
        reader.consume(len + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(std::mem::take(buf));
        }
    }
}

pub fn failure(code: &str, message: &str) -> Error {
    Error {
        code: code.into(),
        message: message.into(),
    }
}

pub fn response(id: Value, result: Result<Value, Error>) -> Vec<u8> {
    let r = match result {
        Ok(value) => Response {
            id,
            ok: true,
            result: Some(value),
            error: None,
        },
        Err(error) => Response {
            id,
            ok: false,
            result: None,
            error: Some(error),
        },
    };
    let mut bytes = serde_json::to_vec(&r).unwrap();
    bytes.push(b'\n');
    bytes
}
