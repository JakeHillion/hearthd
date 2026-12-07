//! The client side of a Wyoming speech-to-text session.
//!
//! Wyoming frames every event as one line of JSON, optionally followed by
//! more JSON that is merged into the event's data, then by a binary payload.

use std::io;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufRead;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::TcpStream;

use super::resample::SPEECH_RATE;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) type Reader = BufReader<Box<dyn AsyncRead + Send + Unpin>>;
pub(super) type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// Where to find the speech-to-text server.
pub(super) enum Transcriber {
    Tcp {
        host: String,
        port: u16,
    },
    /// Each connection is handed to the test as the server's end of a pipe.
    #[cfg(test)]
    Memory(tokio::sync::mpsc::UnboundedSender<tokio::io::DuplexStream>),
}

impl Transcriber {
    pub(super) async fn connect(&self) -> io::Result<(Reader, Writer)> {
        match self {
            Self::Tcp { host, port } => {
                let connecting = TcpStream::connect((host.as_str(), *port));
                let stream = tokio::time::timeout(CONNECT_TIMEOUT, connecting).await??;
                let (reader, writer) = stream.into_split();
                Ok((BufReader::new(Box::new(reader)), Box::new(writer)))
            }
            #[cfg(test)]
            Self::Memory(servers) => {
                let (client, server) = tokio::io::duplex(1 << 16);
                servers
                    .send(server)
                    .map_err(|_| io::Error::from(io::ErrorKind::ConnectionRefused))?;
                let (reader, writer) = tokio::io::split(client);
                Ok((BufReader::new(Box::new(reader)), Box::new(writer)))
            }
        }
    }
}

pub(super) struct Event {
    pub(super) kind: String,
    pub(super) data: Map<String, Value>,
    // Nothing a transcriber sends back carries one that hearthd uses.
    #[cfg_attr(not(test), expect(dead_code))]
    pub(super) payload: Vec<u8>,
}

/// What a speech-to-text server says about the audio it has been sent.
pub(super) enum Transcript {
    /// Everything heard so far, which may still be revised. Only servers that
    /// transcribe while audio arrives send these.
    Partial(String),
    Final(String),
}

impl Event {
    pub(super) fn transcript(&self) -> Option<Transcript> {
        let text = || {
            let text = self.data.get("text").and_then(Value::as_str);
            text.unwrap_or_default().trim().to_owned()
        };
        match self.kind.as_str() {
            "transcript-chunk" => Some(Transcript::Partial(text())),
            "transcript" => Some(Transcript::Final(text())),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct Header {
    #[serde(rename = "type")]
    kind: String,
    data: Option<Map<String, Value>>,
    #[serde(default)]
    data_length: usize,
    #[serde(default)]
    payload_length: usize,
}

/// The next event, or `None` once the peer has closed the connection.
pub(super) async fn read_event<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<Event>> {
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let header: Header = serde_json::from_str(&line)?;
    let mut data = header.data.unwrap_or_default();
    if header.data_length > 0 {
        let mut extra = vec![0; header.data_length];
        reader.read_exact(&mut extra).await?;
        data.extend(serde_json::from_slice::<Map<String, Value>>(&extra)?);
    }
    let mut payload = vec![0; header.payload_length];
    reader.read_exact(&mut payload).await?;
    Ok(Some(Event {
        kind: header.kind,
        data,
        payload,
    }))
}

pub(super) async fn write_event<W: AsyncWrite + Unpin>(
    writer: &mut W,
    kind: &str,
    data: Value,
    payload: &[u8],
) -> io::Result<()> {
    let mut header = json!({ "type": kind, "data": data });
    if !payload.is_empty() {
        header["payload_length"] = payload.len().into();
    }
    let mut line = serde_json::to_vec(&header)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.write_all(payload).await?;
    writer.flush().await
}

fn format() -> Value {
    json!({ "rate": SPEECH_RATE, "width": 2, "channels": 1 })
}

/// Ask for a transcription of the audio that follows.
pub(super) async fn begin<W: AsyncWrite + Unpin>(writer: &mut W) -> io::Result<()> {
    write_event(writer, "transcribe", json!({}), &[]).await?;
    write_event(writer, "audio-start", format(), &[]).await
}

pub(super) async fn audio<W: AsyncWrite + Unpin>(
    writer: &mut W,
    samples: &[i16],
) -> io::Result<()> {
    let payload: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    write_event(writer, "audio-chunk", format(), &payload).await
}

/// Mark the end of the audio. The server answers with the final transcript.
pub(super) async fn end<W: AsyncWrite + Unpin>(writer: &mut W) -> io::Result<()> {
    write_event(writer, "audio-stop", json!({}), &[]).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn additional_data_is_merged_and_the_payload_follows_it() {
        let extra = br#"{"text": " lamp on ", "language": "en"}"#;
        let mut wire = format!(
            "{{\"type\": \"transcript\", \"data\": {{\"text\": \"\"}}, \"version\": \"1.9.0\", \"data_length\": {}, \"payload_length\": 3}}\n",
            extra.len()
        )
        .into_bytes();
        wire.extend_from_slice(extra);
        wire.extend_from_slice(b"\x01\x02\x03{\"type\": \"audio-stop\"}\n");

        let mut reader = wire.as_slice();
        let first = read_event(&mut reader).await.unwrap().unwrap();
        assert_eq!(first.payload, [1, 2, 3]);
        assert!(matches!(first.transcript(), Some(Transcript::Final(text)) if text == "lamp on"));
        let second = read_event(&mut reader).await.unwrap().unwrap();
        assert_eq!(second.kind, "audio-stop");
        assert!(second.transcript().is_none());
        assert!(read_event(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_session_reads_back_as_it_was_written() {
        let mut wire = Vec::new();
        begin(&mut wire).await.unwrap();
        audio(&mut wire, &[0x1234, -2]).await.unwrap();
        end(&mut wire).await.unwrap();

        let mut reader = wire.as_slice();
        let mut next = async || read_event(&mut reader).await.unwrap();
        assert_eq!(next().await.unwrap().kind, "transcribe");
        let start = next().await.unwrap();
        assert_eq!(start.kind, "audio-start");
        assert_eq!(Value::Object(start.data), format());
        let chunk = next().await.unwrap();
        assert_eq!(chunk.kind, "audio-chunk");
        assert_eq!(chunk.payload, [0x34, 0x12, 0xfe, 0xff]);
        assert_eq!(next().await.unwrap().kind, "audio-stop");
        assert!(next().await.is_none());
    }
}
