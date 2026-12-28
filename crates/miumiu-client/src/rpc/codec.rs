use super::{Response, RpcError, ServerFrame, StreamEndReason, MAX_FRAME_BYTES};
use serde::{de::DeserializeOwned, Serialize};
use std::io::{self, ErrorKind};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

fn check_size(len: usize) -> io::Result<()> {
    if !(1..=MAX_FRAME_BYTES).contains(&len) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid RPC frame length",
        ));
    }
    Ok(())
}

/// Read a complete frame or fail the connection. Never resume a cancelled read.
pub async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let len = reader.read_u32_le().await? as usize;
    check_size(len)?;
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload).await?;
    let (frame, trailing) = postcard::take_from_bytes(&payload)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    if !trailing.is_empty() {
        return Err(io::Error::new(ErrorKind::InvalidData, "trailing RPC bytes"));
    }
    Ok(frame)
}

/// Each connection has exactly one writer. A partial write is fatal.
pub async fn write_frame<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    frame: &T,
) -> io::Result<()> {
    EncodedFrame::encode(frame)?.write(writer).await
}

/// Only complete, bounded payloads enter a writer queue. Once writing starts,
/// every error is a transport failure and the connection must be retired.
pub struct EncodedFrame(Vec<u8>);

impl EncodedFrame {
    pub fn encode(frame: &impl Serialize) -> io::Result<Self> {
        postcard::serialize_with_flavor(frame, Payload(Vec::new()))
            .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e.to_string()))
    }

    pub async fn write(self, writer: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        writer.write_u32_le(self.0.len() as u32).await?;
        writer.write_all(&self.0).await?;
        writer.flush().await
    }

    pub fn response(id: u64, result: Result<Response, RpcError>) -> Self {
        Self::encode(&ServerFrame::Response { id, result }).unwrap_or_else(|_| {
            Self::encode(&ServerFrame::Response {
                id,
                result: Err(RpcError::Internal(
                    "cannot encode RPC response within frame limit".into(),
                )),
            })
            .expect("fixed RPC error fits one frame")
        })
    }

    pub fn stream_end(stream_id: u64, reason: StreamEndReason) -> Self {
        Self::encode(&ServerFrame::StreamEnd { stream_id, reason }).unwrap_or_else(|_| {
            Self::encode(&ServerFrame::StreamEnd {
                stream_id,
                reason: StreamEndReason::Error(RpcError::Internal(
                    "cannot encode RPC stream end".into(),
                )),
            })
            .expect("fixed stream error fits one frame")
        })
    }
}

// Stop postcard at the limit, even for an arbitrarily large history or blob.
struct Payload(Vec<u8>);

impl postcard::ser_flavors::Flavor for Payload {
    type Output = EncodedFrame;

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        if self.0.len() == MAX_FRAME_BYTES {
            return Err(postcard::Error::SerializeBufferFull);
        }
        self.0.push(byte);
        Ok(())
    }

    fn try_extend(&mut self, bytes: &[u8]) -> postcard::Result<()> {
        if bytes.len() > MAX_FRAME_BYTES - self.0.len() {
            return Err(postcard::Error::SerializeBufferFull);
        }
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<EncodedFrame> {
        if self.0.is_empty() {
            return Err(postcard::Error::SerializeBufferFull);
        }
        Ok(EncodedFrame(self.0))
    }
}
