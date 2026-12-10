//! Frames JSON-RPC envelopes with a four-byte little-endian length prefix; requests carry IDs and
//! event notifications omit them.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const JSONRPC_VERSION: &str = "2.0";
/// Reject absurd frames rather than allocating gigabytes.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// How much a frame's buffer is given before any of its body has arrived. The length prefix is
/// only a claim: four bytes from a peer must not be able to reserve the full [`MAX_FRAME_BYTES`].
/// Past this the buffer grows with the bytes actually received.
const FRAME_INITIAL_CAPACITY: usize = 64 * 1024;

/// A JSON-RPC request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl Request {
    pub fn new(id: u64, method: impl Into<String>, params: Option<Value>) -> Self {
        Request {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: Some(id),
            method: method.into(),
            params,
        }
    }
}

/// A JSON-RPC response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: Option<u64>, result: Value) -> Self {
        Response {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }
    pub fn err(id: Option<u64>, error: RpcError) -> Self {
        Response {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// A JSON-RPC error object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        RpcError {
            code,
            message: message.into(),
            data: None,
        }
    }
    pub fn method_not_found(method: &str) -> Self {
        RpcError::new(-32601, format!("method not found: {method}"))
    }
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        RpcError::new(-32602, msg)
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        RpcError::new(-32000, msg)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

/// A server-pushed notification (no `id`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    pub params: Value,
}

impl Notification {
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Notification {
            jsonrpc: JSONRPC_VERSION.to_string(),
            method: method.into(),
            params,
        }
    }
}

/// Write one length-prefixed frame.
pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, payload: &[u8]) -> std::io::Result<()> {
    let len = (payload.len() as u32).to_le_bytes();
    w.write_all(&len).await?;
    w.write_all(payload).await?;
    w.flush().await?;
    Ok(())
}

/// Serialize `msg` and write it as one frame.
pub async fn write_message<W, T>(w: &mut W, msg: &T) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let bytes = serde_json::to_vec(msg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    write_frame(w, &bytes).await
}

/// Reads one length-prefixed frame, returning None on clean EOF.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(len_buf) as usize;
    if n > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("frame too large: {n} bytes"),
        ));
    }
    let mut buf = Vec::new();
    read_frame_body(r, n, &mut buf).await?;
    Ok(Some(buf))
}

/// Reads exactly `n` body bytes into `buf`, which grows as they arrive instead of being sized
/// from the declared length up front. A stream that ends early is an error, as it always was.
async fn read_frame_body<R: AsyncRead + Unpin>(
    r: &mut R,
    n: usize,
    buf: &mut Vec<u8>,
) -> std::io::Result<()> {
    buf.reserve(n.min(FRAME_INITIAL_CAPACITY));
    let got = r.take(n as u64).read_to_end(buf).await?;
    if got < n {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("frame ended after {got} of {n} bytes"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_roundtrip() {
        let req = Request::new(1, "repo.list", None);
        let mut buf: Vec<u8> = Vec::new();
        write_message(&mut buf, &req).await.unwrap();

        let mut cursor = std::io::Cursor::new(buf);
        let frame = read_frame(&mut cursor).await.unwrap().unwrap();
        let back: Request = serde_json::from_slice(&frame).unwrap();
        assert_eq!(back.method, "repo.list");
        assert_eq!(back.id, Some(1));
        assert_eq!(back.jsonrpc, "2.0");
    }

    /// A frame larger than the first reservation still arrives whole.
    #[tokio::test]
    async fn a_large_frame_round_trips() {
        let payload: Vec<u8> = (0..FRAME_INITIAL_CAPACITY * 3 + 17)
            .map(|i| (i % 251) as u8)
            .collect();
        let mut wire: Vec<u8> = Vec::new();
        write_frame(&mut wire, &payload).await.unwrap();
        let mut cursor = std::io::Cursor::new(wire);
        assert_eq!(read_frame(&mut cursor).await.unwrap().unwrap(), payload);
        assert!(read_frame(&mut cursor).await.unwrap().is_none());
    }

    /// Four header bytes claiming the maximum, followed by almost nothing: the reader must not
    /// have reserved the claimed size by the time the stream ends.
    #[tokio::test]
    async fn a_declared_length_does_not_reserve_memory_before_the_body_arrives() {
        let mut wire = (MAX_FRAME_BYTES as u32).to_le_bytes().to_vec();
        wire.extend_from_slice(b"only ten b");
        let mut cursor = std::io::Cursor::new(&wire[4..]);
        let mut buf = Vec::new();
        let error = read_frame_body(&mut cursor, MAX_FRAME_BYTES, &mut buf)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        assert!(
            buf.capacity() <= FRAME_INITIAL_CAPACITY * 2,
            "reserved {} bytes for a 10 byte body",
            buf.capacity()
        );

        // The public entry point reports the same truncated frame as an error, not as a frame.
        let mut cursor = std::io::Cursor::new(wire);
        assert!(read_frame(&mut cursor).await.is_err());
    }

    /// One byte over the limit is refused before anything is read.
    #[tokio::test]
    async fn an_oversized_frame_is_refused() {
        let wire = ((MAX_FRAME_BYTES + 1) as u32).to_le_bytes().to_vec();
        let mut cursor = std::io::Cursor::new(wire);
        let error = read_frame(&mut cursor).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn clean_eof_is_none() {
        let mut cursor = std::io::Cursor::new(Vec::<u8>::new());
        assert!(read_frame(&mut cursor).await.unwrap().is_none());
    }
}
