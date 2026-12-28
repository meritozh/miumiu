use super::MAX_FRAME_BYTES;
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
    let payload = postcard::to_allocvec(frame)
        .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e.to_string()))?;
    check_size(payload.len())?;
    writer.write_u32_le(payload.len() as u32).await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}
