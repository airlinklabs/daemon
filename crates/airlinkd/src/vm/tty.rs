//! The serial line of a machine as a terminal. The daemon stays connected as its only client, so the machine never
//! waits for a reader, and hands the output to everyone who looks.

use super::qemu;
use crate::app::App;
use airlink_proto::VmSpec;
use bytes::Bytes;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc};

/// A machine that writes without end keeps only this much.
const KEEP: usize = 64 << 10;
pub struct Tty {
    pid: i32,
    log: Mutex<Vec<u8>>,
    out: broadcast::Sender<Bytes>,
    keys: mpsc::Sender<Bytes>,
}
impl Tty {
    fn add(&self, b: Bytes) {
        // The lock covers both, so nobody misses or gets anything twice.
        let mut l = self.log.lock().unwrap_or_else(|e| e.into_inner());
        l.extend_from_slice(&b);
        if l.len() > KEEP * 2 {
            let cut = l.len() - KEEP;
            l.drain(..cut);
        }
        let _ = self.out.send(b);
    }
    /// What was shown so far, and everything from now on.
    pub fn watch(&self) -> (Bytes, broadcast::Receiver<Bytes>) {
        let l = self.log.lock().unwrap_or_else(|e| e.into_inner());
        (tail(&l), self.out.subscribe())
    }
    pub async fn send(&self, b: Bytes) -> bool {
        self.keys.send(b).await.is_ok()
    }
    /// Resolves when the machine is off.
    pub async fn closed(&self) {
        self.keys.closed().await;
    }
    fn open(&self) -> bool {
        !self.keys.is_closed()
    }
}
/// Starts at a full line, so no half character or color code stands at the top.
fn tail(l: &[u8]) -> Bytes {
    let part = &l[l.len().saturating_sub(KEEP)..];
    let at =
        if part.len() < l.len() { part.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1) } else { 0 };
    Bytes::copy_from_slice(&part[at..])
}
pub fn get(app: &App, id: &str) -> Option<Arc<Tty>> {
    app.vms.ttys.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned()
}
pub fn log(app: &App, id: &str) -> String {
    get(app, id).map(|t| String::from_utf8_lossy(&t.watch().0).into_owned()).unwrap_or_default()
}
/// Connects to the line if that has not happened yet.
pub async fn attach(app: &Arc<App>, v: &VmSpec, pid: i32) {
    if get(app, &v.id).is_some_and(|t| t.pid == pid && t.open()) {
        return;
    }
    let Ok(s) = qemu::connect(v, "tty").await else { return };
    let (keys, mut typed) = mpsc::channel::<Bytes>(64);
    let t = Arc::new(Tty { pid, log: Mutex::default(), out: broadcast::channel(256).0, keys });
    app.vms.ttys.lock().unwrap_or_else(|e| e.into_inner()).insert(v.id.clone(), t.clone());
    tokio::spawn(async move {
        let (mut r, mut w) = s.into_split();
        let read = async {
            let mut buf = vec![0u8; 16 << 10];
            while let Ok(n @ 1..) = r.read(&mut buf).await {
                t.add(Bytes::copy_from_slice(&buf[..n]));
            }
        };
        // A machine that does not read its keys only stops its own typing, never the output.
        let write = async {
            while let Some(b) = typed.recv().await {
                if w.write_all(&b).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! { () = read => {} () = write => {} }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_log_starts_at_a_full_line() {
        assert_eq!(&super::tail(b"a\nb")[..], b"a\nb");
        let long = [vec![b'x'; super::KEEP], b"\nend".to_vec()].concat();
        assert_eq!(&super::tail(&long)[..], b"end");
    }
}
