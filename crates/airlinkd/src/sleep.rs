//! Sleeping Minecraft servers: the daemon answers on the server's port and starts it when someone joins.

use crate::app::App;
use crate::mc::{Reader, read_packet, string, varint, write_packet};
use crate::server::Server;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

static LISTENING: LazyLock<Mutex<HashMap<String, Vec<JoinHandle<()>>>>> = LazyLock::new(Mutex::default);
pub fn release(s: &Server) {
    if let Some(t) = LISTENING.lock().unwrap_or_else(|e| e.into_inner()).remove(&s.id) {
        for t in t {
            t.abort();
        }
    }
}

pub fn listen(s: &Arc<Server>, app: &Arc<App>) {
    release(s);
    let spec = s.spec();
    let tasks = spec
        .ports
        .iter()
        .filter(|p| p.primary && p.protocol == "tcp")
        .map(|p| {
            let (s, app, ip, port) = (s.clone(), app.clone(), p.ip.clone(), p.port as u16);
            tokio::spawn(async move {
                // The container engine needs a moment to give the port back.
                let l = loop {
                    match TcpListener::bind((ip.as_str(), port)).await {
                        Ok(l) => break l,
                        Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
                    }
                };
                while let Ok((c, _)) = l.accept().await {
                    let (s, app) = (s.clone(), app.clone());
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(Duration::from_secs(10), greet(c, &s, &app)).await;
                    });
                }
            })
        })
        .collect();
    LISTENING.lock().unwrap_or_else(|e| e.into_inner()).insert(s.id.clone(), tasks);
}
async fn greet(mut c: TcpStream, s: &Arc<Server>, app: &Arc<App>) -> std::io::Result<()> {
    let b = read_packet(&mut c, 1024).await?;
    let mut r = Reader(&b);
    let bad = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    if r.varint() != Some(0) {
        return Err(bad());
    }
    let protocol = r.varint().ok_or_else(bad)?;
    r.string(255).ok_or_else(bad)?;
    r.take(2).ok_or_else(bad)?;
    let mut out = vec![0];
    if r.varint() == Some(1) {
        read_packet(&mut c, 16).await?;
        string(&json!({ "version": { "name": "Sleeping", "protocol": protocol }, "players": { "online": 0, "max": 0 }, "description": { "text": "This server is asleep. Join to wake it up.", "color": "gray" } }).to_string(), &mut out);
        write_packet(&mut c, &out).await?;
        let ping = read_packet(&mut c, 16).await?;
        return write_packet(&mut c, &ping).await;
    }
    string(
        &json!({ "text": "The server is starting. Try again in a moment.", "color": "yellow" }).to_string(),
        &mut out,
    );
    write_packet(&mut c, &out).await?;
    let mut end = Vec::new();
    varint(0, &mut end);
    s.console.system("waking", "Someone joined, so the server is starting.");
    let (s, app) = (s.clone(), app.clone());
    tokio::spawn(async move {
        release(&s);
        let _ = s.start(&app).await;
    });
    Ok(())
}
