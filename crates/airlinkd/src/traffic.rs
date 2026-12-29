//! Counts what servers and virtual machines send and receive. The counters of the kernel start again with every new
//! device, so the sums are kept here. The panel compares them with the limits and says what happens at the limit.

use crate::app::App;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Received and sent, seen from the server or the machine.
pub type Bytes = (u64, u64);
#[derive(Default, Clone, serde::Serialize, serde::Deserialize, PartialEq, Debug)]
struct Count {
    sum: Bytes,
    /// The last values of the device with this name. Another one starts at zero.
    seen: Bytes,
    device: String,
    #[serde(skip)]
    saved: Option<Instant>,
}
#[derive(Default)]
pub struct Meter(Mutex<HashMap<String, Count>>);

impl Count {
    fn add(&mut self, device: &str, now: Bytes) {
        // Also guards against counters that went back although it is the same device.
        if self.device != device || now.0 < self.seen.0 || now.1 < self.seen.1 {
            self.device = device.into();
            self.seen = (0, 0);
        }
        self.sum.0 = self.sum.0.saturating_add(now.0 - self.seen.0);
        self.sum.1 = self.sum.1.saturating_add(now.1 - self.seen.1);
        self.seen = now;
    }
}
fn key(id: &str) -> String {
    format!("traffic:{id}")
}
/// The device on our side sends what the other side receives.
fn read(device: &str) -> Option<(String, Bytes)> {
    static BOOT: LazyLock<String> =
        LazyLock::new(|| std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default());
    let n = |f: &str| {
        std::fs::read_to_string(format!("/sys/class/net/{device}/{f}")).ok()?.trim().parse::<u64>().ok()
    };
    Some((
        format!("{}:{}", BOOT.trim(), n("ifindex")?),
        (n("statistics/tx_bytes")?, n("statistics/rx_bytes")?),
    ))
}
/// Takes over the counters of the device and returns the sums since the server or machine is on this node.
/// Call it once when a device is made, so its first bytes count as well.
pub fn count(app: &App, id: &str, device: &str) -> Bytes {
    let mut m = app.traffic.0.lock().unwrap_or_else(|e| e.into_inner());
    let mut new = false;
    let c = m.entry(id.into()).or_insert_with(|| {
        let old = app.store.get(&key(id)).ok().flatten();
        old.and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| {
            new = true;
            Count::default()
        })
    });
    if let Some((name, now)) = read(device) {
        if new {
            // What went through before anybody counted, for example with an older daemon, belongs to no month.
            (c.device, c.seen) = (name.clone(), now);
        }
        let fresh = new || c.device != name;
        let before = c.sum;
        c.add(&name, now);
        // After a crash the device is still there and knows the rest, so saving now and then is enough.
        if fresh || (c.sum != before && c.saved.is_none_or(|t| t.elapsed() > Duration::from_secs(60))) {
            save(app, id, c);
        }
    }
    c.sum
}
fn save(app: &App, id: &str, c: &mut Count) {
    c.saved = Some(Instant::now());
    if let Err(e) = app.store.set(&key(id), &serde_json::to_vec(c).unwrap_or_default()) {
        tracing::warn!("could not save the traffic of {id}: {e}");
    }
}
/// Call it before a device goes away.
pub fn finish(app: &App, id: &str, device: &str) {
    count(app, id, device);
    if let Some(c) = app.traffic.0.lock().unwrap_or_else(|e| e.into_inner()).get_mut(id) {
        save(app, id, c);
    }
}
pub fn forget(app: &App, id: &str) {
    app.traffic.0.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
    let _ = app.store.unset(&key(id));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sums_survive_new_devices() {
        let mut c = Count::default();
        c.add("a:1", (100, 10));
        c.add("a:1", (150, 30));
        assert_eq!(c.sum, (150, 30));
        // The machine was started again. The new device already counted more than the old one.
        c.add("a:2", (500, 40));
        assert_eq!(c.sum, (650, 70));
        c.add("a:2", (5, 5));
        assert_eq!(c.sum, (655, 75));
    }
    #[test]
    fn sums_survive_the_daemon() {
        let mut c = Count::default();
        c.add("a:1", (100, 10));
        let mut c: Count = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
        c.add("a:1", (120, 10));
        assert_eq!(c.sum, (120, 10));
    }
}
