use crate::messages::VideoFrameHeader;
use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_JSON_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_VIDEO_FRAME_BYTES: usize = 32 * 1024 * 1024;

pub async fn write_json_message<W, T>(writer: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(msg).context("serialize JSON message")?;
    if payload.len() > MAX_JSON_FRAME_BYTES {
        bail!(
            "JSON message too large: {} bytes (limit {})",
            payload.len(),
            MAX_JSON_FRAME_BYTES
        );
    }
    let len = u32::try_from(payload.len()).context("payload length overflows u32")?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_json_message<R, T>(reader: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_JSON_FRAME_BYTES {
        bail!(
            "incoming JSON message too large: {} bytes (limit {})",
            len,
            MAX_JSON_FRAME_BYTES
        );
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let value = serde_json::from_slice(&buf).context("deserialize JSON message")?;
    Ok(value)
}

pub async fn write_video_frame<W>(
    writer: &mut W,
    header: &VideoFrameHeader,
    payload: &[u8],
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    if payload.len() > MAX_VIDEO_FRAME_BYTES {
        bail!(
            "video frame too large: {} bytes (limit {})",
            payload.len(),
            MAX_VIDEO_FRAME_BYTES
        );
    }
    let mut header = *header;
    header.payload_len = u32::try_from(payload.len()).context("video frame overflows u32")?;
    writer.write_all(&header.to_bytes()).await?;
    writer.write_all(payload).await?;
    Ok(())
}

pub async fn read_video_frame<R>(reader: &mut R) -> Result<(VideoFrameHeader, Vec<u8>)>
where
    R: AsyncRead + Unpin,
{
    let mut hdr_buf = [0u8; VideoFrameHeader::SIZE];
    reader.read_exact(&mut hdr_buf).await?;
    let header = VideoFrameHeader::from_bytes(hdr_buf);
    let len = header.payload_len as usize;
    if len > MAX_VIDEO_FRAME_BYTES {
        bail!(
            "incoming video frame too large: {} bytes (limit {})",
            len,
            MAX_VIDEO_FRAME_BYTES
        );
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok((header, payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{ControlRequest, VIDEO_FLAG_KEYFRAME};

    #[tokio::test]
    async fn json_framing_roundtrip() {
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let req = ControlRequest::AttachApp {
            app_id: "aurora".into(),
            initial_width: Some(1440),
            initial_height: Some(900),
        };
        write_json_message(&mut tx, &req).await.expect("write");
        let got: ControlRequest = read_json_message(&mut rx).await.expect("read");
        assert_eq!(got, req);
    }

    #[tokio::test]
    async fn video_framing_roundtrip() {
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let payload = vec![0u8, 0, 0, 1, 0x67, 0x42, 0xE0, 0x1E];
        let header = VideoFrameHeader {
            seq: 7,
            timestamp_us: 123_456,
            width: 1280,
            height: 720,
            flags: VIDEO_FLAG_KEYFRAME,
            payload_len: payload.len() as u32,
        };
        write_video_frame(&mut tx, &header, &payload)
            .await
            .expect("write");
        let (got_hdr, got_payload) = read_video_frame(&mut rx).await.expect("read");
        assert_eq!(got_hdr, header);
        assert_eq!(got_payload, payload);
    }
}
