use crate::messages::{AudioFrameHeader, STREAM_KIND_POPUP_VIDEO, VideoFrameHeader};
use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_JSON_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_VIDEO_FRAME_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_AUDIO_FRAME_BYTES: usize = 256 * 1024;
pub const MAX_CLIPBOARD_BYTES: usize = 8 * 1024 * 1024;

pub async fn write_stream_kind<W>(writer: &mut W, kind: u8) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(&[kind]).await?;
    Ok(())
}

pub async fn read_stream_kind<R>(reader: &mut R) -> Result<u8>
where
    R: AsyncRead + Unpin,
{
    let mut buf = [0u8; 1];
    reader.read_exact(&mut buf).await?;
    Ok(buf[0])
}

pub async fn write_popup_stream_header<W>(writer: &mut W, hwnd: u64) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut hdr = [0u8; 9];
    hdr[0] = STREAM_KIND_POPUP_VIDEO;
    hdr[1..9].copy_from_slice(&hwnd.to_be_bytes());
    writer.write_all(&hdr).await?;
    Ok(())
}

pub async fn read_popup_stream_hwnd<R>(reader: &mut R) -> Result<u64>
where
    R: AsyncRead + Unpin,
{
    let mut buf = [0u8; 8];
    reader.read_exact(&mut buf).await?;
    Ok(u64::from_be_bytes(buf))
}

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

pub async fn write_audio_frame<W>(
    writer: &mut W,
    header: &AudioFrameHeader,
    payload: &[u8],
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    if payload.len() > MAX_AUDIO_FRAME_BYTES {
        bail!(
            "audio frame too large: {} bytes (limit {})",
            payload.len(),
            MAX_AUDIO_FRAME_BYTES
        );
    }
    let mut header = *header;
    header.payload_len = u32::try_from(payload.len()).context("audio frame overflows u32")?;
    writer.write_all(&header.to_bytes()).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    Ok(())
}

pub async fn read_audio_frame<R>(reader: &mut R) -> Result<(AudioFrameHeader, Vec<u8>)>
where
    R: AsyncRead + Unpin,
{
    let mut hdr_buf = [0u8; AudioFrameHeader::SIZE];
    reader.read_exact(&mut hdr_buf).await?;
    let header = AudioFrameHeader::from_bytes(hdr_buf);
    let len = header.payload_len as usize;
    if len > MAX_AUDIO_FRAME_BYTES {
        bail!(
            "incoming audio frame too large: {} bytes (limit {})",
            len,
            MAX_AUDIO_FRAME_BYTES
        );
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    Ok((header, payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{
        AUDIO_FLAG_SILENCE, AudioConfig, ControlRequest, STREAM_KIND_AUDIO, STREAM_KIND_VIDEO,
        VIDEO_FLAG_KEYFRAME,
    };

    #[tokio::test]
    async fn json_framing_roundtrip() {
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let req = ControlRequest::AttachApp {
            app_id: "aurora".into(),
            initial_width: Some(1440),
            initial_height: Some(900),
            audio: Some(AudioConfig::default()),
            clipboard: Some(true),
            popups: Some(true),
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

    #[tokio::test]
    async fn stream_kind_and_audio_framing_roundtrip() {
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        write_stream_kind(&mut tx, STREAM_KIND_VIDEO)
            .await
            .expect("write kind video");
        write_stream_kind(&mut tx, STREAM_KIND_AUDIO)
            .await
            .expect("write kind audio");
        assert_eq!(read_stream_kind(&mut rx).await.expect("read kind video"), STREAM_KIND_VIDEO);
        assert_eq!(read_stream_kind(&mut rx).await.expect("read kind audio"), STREAM_KIND_AUDIO);

        let payload = vec![0xAA, 0xBB, 0xCC, 0xDD];
        let header = AudioFrameHeader {
            seq: 1,
            timestamp_us: 20_000,
            flags: 0,
            payload_len: payload.len() as u32,
        };
        write_audio_frame(&mut tx, &header, &payload)
            .await
            .expect("write audio");
        let (got_hdr, got_payload) = read_audio_frame(&mut rx).await.expect("read audio");
        assert_eq!(got_hdr, header);
        assert_eq!(got_payload, payload);

        let silence_hdr = AudioFrameHeader {
            seq: 2,
            timestamp_us: 40_000,
            flags: AUDIO_FLAG_SILENCE,
            payload_len: 0,
        };
        write_audio_frame(&mut tx, &silence_hdr, &[])
            .await
            .expect("write silence");
        let (got_sil, got_empty) = read_audio_frame(&mut rx).await.expect("read silence");
        assert_eq!(got_sil, silence_hdr);
        assert!(got_empty.is_empty());
    }

    #[tokio::test]
    async fn popup_stream_header_roundtrip() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        write_popup_stream_header(&mut tx, 0x1122_3344_5566_7788)
            .await
            .expect("write popup header");
        assert_eq!(
            read_stream_kind(&mut rx).await.expect("read kind"),
            STREAM_KIND_POPUP_VIDEO
        );
        assert_eq!(
            read_popup_stream_hwnd(&mut rx).await.expect("read hwnd"),
            0x1122_3344_5566_7788
        );
    }
}
