//! Minecraft Server List Ping (protocol 1.7+), implemented directly so the
//! daemon has no Node dependency and can ping with a single TCP round trip.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Debug, Serialize)]
pub struct PlayerInfo {
    pub name: String,
    pub uuid: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct PingResult {
    pub players: Vec<PlayerInfo>,
    #[serde(rename = "maxPlayers")]
    pub max_players: i64,
    #[serde(rename = "onlinePlayers")]
    pub online_players: i64,
    pub description: String,
    pub version: String,
    pub online: bool,
}

impl PingResult {
    pub fn offline() -> Self {
        PingResult {
            players: Vec::new(),
            max_players: 0,
            online_players: 0,
            description: String::new(),
            version: String::new(),
            online: false,
        }
    }
}

#[derive(Deserialize)]
struct RawStatus {
    #[serde(default)]
    players: Option<RawPlayers>,
    #[serde(default)]
    version: Option<RawVersion>,
    #[serde(default)]
    description: Option<Value>,
}

#[derive(Deserialize)]
struct RawPlayers {
    #[serde(default)]
    max: Option<i64>,
    #[serde(default)]
    online: Option<i64>,
    #[serde(default)]
    sample: Option<Vec<RawSample>>,
}

#[derive(Deserialize)]
struct RawSample {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    id: Option<String>,
}

#[derive(Deserialize)]
struct RawVersion {
    #[serde(default)]
    name: Option<String>,
}

fn write_varint(out: &mut Vec<u8>, mut value: i32) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value = ((value as u32) >> 7) as i32;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn write_string(out: &mut Vec<u8>, text: &str) {
    write_varint(out, text.len() as i32);
    out.extend_from_slice(text.as_bytes());
}

async fn read_varint(stream: &mut TcpStream) -> std::io::Result<i32> {
    let mut result: i32 = 0;
    let mut shift = 0;
    loop {
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).await?;
        result |= ((byte[0] & 0x7F) as i32) << shift;
        if byte[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 35 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "varint too long",
            ));
        }
    }
    Ok(result)
}

async fn read_string(stream: &mut TcpStream, len: usize) -> std::io::Result<String> {
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).to_string())
}

/// A ping failure. `transient` failures mean "server not ready yet" and are
/// reported to the panel as an empty status, never as an error.
#[derive(Debug)]
pub struct PingFailure {
    pub transient: bool,
    pub message: String,
}

impl PingFailure {
    fn io(err: std::io::Error) -> PingFailure {
        // Locale-independent classification: Windows WSAECONNREFUSED is 10061,
        // Linux ECONNREFUSED is 111, and so on. Message text is localised.
        let transient = matches!(
            err.kind(),
            std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::NotFound
                | std::io::ErrorKind::AddrNotAvailable
                | std::io::ErrorKind::WouldBlock
        ) || matches!(
            err.raw_os_error(),
            Some(10061) | Some(10060) | Some(10051) | Some(111) | Some(110) | Some(113)
        );
        PingFailure {
            transient,
            message: err.to_string(),
        }
    }

    fn protocol(message: impl Into<String>) -> PingFailure {
        PingFailure {
            transient: false,
            message: message.into(),
        }
    }
}

/// Ping a Minecraft server and return its status.
pub async fn ping(host: &str, port: u16, timeout_ms: u64) -> Result<PingResult, PingFailure> {
    let operation = async {
        let mut stream = TcpStream::connect((host, port))
            .await
            .map_err(PingFailure::io)?;
        stream.set_nodelay(true).ok();

        // Handshake (protocol -1 = "status only", accepted by all 1.7+ servers)
        let mut handshake = Vec::new();
        write_varint(&mut handshake, 0x00);
        write_varint(&mut handshake, -1);
        write_string(&mut handshake, host);
        handshake.extend_from_slice(&port.to_be_bytes());
        write_varint(&mut handshake, 1);

        let mut packet = Vec::new();
        write_varint(&mut packet, handshake.len() as i32);
        packet.extend_from_slice(&handshake);
        stream.write_all(&packet).await.map_err(PingFailure::io)?;

        // Status request
        stream
            .write_all(&[0x01, 0x00])
            .await
            .map_err(PingFailure::io)?;

        let length = read_varint(&mut stream).await.map_err(PingFailure::io)?;
        if length <= 0 {
            return Err(PingFailure::protocol("empty status response"));
        }
        let packet_id = read_varint(&mut stream).await.map_err(PingFailure::io)?;
        if packet_id != 0x00 {
            return Err(PingFailure::protocol(format!(
                "unexpected packet id {packet_id}"
            )));
        }
        let string_len = read_varint(&mut stream).await.map_err(PingFailure::io)?;
        if string_len <= 0 || string_len as usize > 2 * 1024 * 1024 {
            return Err(PingFailure::protocol("invalid status length"));
        }
        let json = read_string(&mut stream, string_len as usize)
            .await
            .map_err(PingFailure::io)?;
        Ok::<String, PingFailure>(json)
    };

    let json = tokio::time::timeout(Duration::from_millis(timeout_ms), operation)
        .await
        .map_err(|_| PingFailure {
            transient: true,
            message: "request timed out".to_string(),
        })??;

    let status: RawStatus = serde_json::from_str(&json)
        .map_err(|e| PingFailure::protocol(format!("invalid status json: {e}")))?;

    let players = status
        .players
        .as_ref()
        .and_then(|p| p.sample.as_ref())
        .map(|sample| {
            sample
                .iter()
                .filter_map(|entry| match (&entry.name, &entry.id) {
                    (Some(name), Some(id)) => Some(PlayerInfo {
                        name: name.clone(),
                        uuid: id.clone(),
                    }),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let description = status
        .description
        .as_ref()
        .map(flatten_description)
        .unwrap_or_default();

    Ok(PingResult {
        players,
        max_players: status
            .players
            .as_ref()
            .and_then(|p| p.max)
            .unwrap_or(0),
        online_players: status
            .players
            .as_ref()
            .and_then(|p| p.online)
            .unwrap_or(0),
        description,
        version: status
            .version
            .as_ref()
            .and_then(|v| v.name.clone())
            .unwrap_or_default(),
        online: true,
    })
}

fn flatten_description(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(map) => {
            let mut out = map
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(extra) = map.get("extra").and_then(|v| v.as_array()) {
                for item in extra {
                    out.push_str(&flatten_description(item));
                }
            }
            out
        }
        Value::Array(items) => items
            .iter()
            .map(flatten_description)
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

