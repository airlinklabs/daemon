//! The parts of the Minecraft and Source query protocols needed for player counts and waking up.

use serde_json::Value;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

pub fn varint(mut v: i32, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7f) as u8;
        v = ((v as u32) >> 7) as i32;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}
pub fn string(s: &str, out: &mut Vec<u8>) {
    varint(s.len() as i32, out);
    out.extend_from_slice(s.as_bytes());
}
pub struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    pub fn u8(&mut self) -> Option<u8> {
        let (a, b) = self.0.split_first()?;
        self.0 = b;
        Some(*a)
    }
    pub fn varint(&mut self) -> Option<i32> {
        let mut v = 0u32;
        for i in 0..5 {
            let b = self.u8()?;
            v |= u32::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                return Some(v as i32);
            }
        }
        None
    }
    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.0.len() {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    pub fn string(&mut self, max: usize) -> Option<&'a str> {
        let n = usize::try_from(self.varint()?).ok()?;
        if n > max * 4 {
            return None;
        }
        std::str::from_utf8(self.take(n)?).ok()
    }
}
pub async fn read_packet(s: &mut (impl AsyncRead + Unpin), max: usize) -> std::io::Result<Vec<u8>> {
    let mut len = 0u32;
    for i in 0..4 {
        let b = s.read_u8().await?;
        len |= u32::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            break;
        }
        if i == 3 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
    }
    if len as usize > max {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut b = vec![0; len as usize];
    s.read_exact(&mut b).await?;
    Ok(b)
}
pub async fn write_packet(s: &mut (impl AsyncWrite + Unpin), body: &[u8]) -> std::io::Result<()> {
    let mut o = Vec::new();
    varint(body.len() as i32, &mut o);
    o.extend_from_slice(body);
    s.write_all(&o).await
}

pub struct Info {
    pub online: u32,
    pub max: u32,
    pub names: Vec<String>,
}
pub async fn minecraft(addr: SocketAddr) -> Option<Info> {
    let work = async {
        let mut s = TcpStream::connect(addr).await.ok()?;
        let mut p = vec![0];
        varint(-1, &mut p);
        string("localhost", &mut p);
        p.extend_from_slice(&addr.port().to_be_bytes());
        varint(1, &mut p);
        write_packet(&mut s, &p).await.ok()?;
        write_packet(&mut s, &[0]).await.ok()?;
        let b = read_packet(&mut s, 2 << 20).await.ok()?;
        let mut r = Reader(&b);
        r.varint()?;
        let v: Value = serde_json::from_str(r.string(1 << 20)?).ok()?;
        let p = v.get("players")?;
        Some(Info {
            online: p.get("online")?.as_u64()? as u32,
            max: p.get("max")?.as_u64().unwrap_or(0) as u32,
            names: p
                .get("sample")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|x| Some(x.get("name")?.as_str()?.to_owned())).collect())
                .unwrap_or_default(),
        })
    };
    tokio::time::timeout(Duration::from_secs(4), work).await.ok()?
}
pub async fn source(addr: SocketAddr) -> Option<Info> {
    let work = async {
        let s = UdpSocket::bind("0.0.0.0:0").await.ok()?;
        s.connect(addr).await.ok()?;
        let ask = b"\xff\xff\xff\xffTSource Engine Query\0";
        let mut b = [0; 1500];
        s.send(ask).await.ok()?;
        let mut n = s.recv(&mut b).await.ok()?;
        if n >= 9 && b[4] == b'A' {
            s.send(&[&ask[..], &b[5..9]].concat()).await.ok()?;
            n = s.recv(&mut b).await.ok()?;
        }
        let mut r = Reader(b.get(4..n)?);
        if r.u8()? != b'I' {
            return None;
        }
        r.u8()?;
        for _ in 0..4 {
            while r.u8()? != 0 {}
        }
        r.take(2)?;
        Some(Info { online: r.u8()?.into(), max: r.u8()?.into(), names: vec![] })
    };
    tokio::time::timeout(Duration::from_secs(3), work).await.ok()?
}
