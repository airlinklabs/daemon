//! Console output as numbered lines with a bounded history. Slow viewers never slow down a server.

use regex::{Regex, RegexBuilder};
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const LINES: usize = 5000;
const BYTES: usize = 4 << 20;
const LINE_MAX: usize = 16 << 10;
/// How long the answer to a question of the panel may take.
const QUIET: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub s: u64,
    /// Unix milliseconds
    pub t: i64,
    pub x: String,
    /// Set for messages from the daemon, so the interface can translate them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub c: Option<&'static str>,
    /// Answers a question of the panel. People do not see it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub q: bool,
}
#[derive(Debug, Clone)]
pub enum Event {
    Lines(Arc<Vec<Line>>),
    Partial(Arc<str>),
    State(&'static str),
    Stats(Arc<serde_json::Value>),
}

#[derive(Default)]
struct Ring {
    lines: VecDeque<Line>,
    bytes: usize,
    seq: u64,
    partial: Vec<u8>,
    shown: usize,
    quiet: Vec<(Regex, Instant)>,
}
pub struct Console {
    ring: Mutex<Ring>,
    pub tx: broadcast::Sender<Event>,
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

impl Console {
    pub fn new() -> Self {
        Self { ring: Mutex::default(), tx: broadcast::channel(512).0 }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Ring> {
        self.ring.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn add(r: &mut Ring, x: String, c: Option<&'static str>) -> Line {
        r.seq += 1;
        let mut q = false;
        if c.is_none() && !r.quiet.is_empty() {
            r.quiet.retain(|(_, until)| *until > Instant::now());
            q = r.quiet.iter().any(|(m, _)| m.is_match(&plain(&x)));
        }
        let l = Line { s: r.seq, t: now_ms(), x, c, q };
        r.bytes += l.x.len();
        r.lines.push_back(l.clone());
        while r.lines.len() > LINES || r.bytes > BYTES {
            if let Some(o) = r.lines.pop_front() {
                r.bytes -= o.x.len();
            }
        }
        l
    }
    /// Feeds raw output and returns the completed lines.
    pub fn feed(&self, data: &[u8]) -> Arc<Vec<Line>> {
        let mut r = self.lock();
        let mut out = Vec::new();
        for chunk in data.split_inclusive(|b| *b == b'\n') {
            r.partial.extend_from_slice(chunk);
            if chunk.ends_with(b"\n") || r.partial.len() > LINE_MAX {
                let p = std::mem::take(&mut r.partial);
                r.shown = 0;
                let l = Self::add(&mut r, clean(&p), None);
                out.push(l);
            }
        }
        drop(r);
        let out = Arc::new(out);
        let seen = if out.iter().any(|l| l.q) {
            Arc::new(out.iter().filter(|l| !l.q).cloned().collect())
        } else {
            out.clone()
        };
        if !seen.is_empty() {
            let _ = self.tx.send(Event::Lines(seen));
        }
        out
    }
    /// Hides matching lines for a moment.
    pub fn quiet(&self, pattern: &str) -> anyhow::Result<()> {
        let m = RegexBuilder::new(pattern).size_limit(1 << 20).build()?;
        let mut r = self.lock();
        r.quiet.retain(|(_, until)| *until > Instant::now());
        if r.quiet.len() < 16 {
            r.quiet.push((m, Instant::now() + QUIET));
        }
        Ok(())
    }
    /// Someone typed a command and wants to see whatever comes back.
    pub fn loud(&self) {
        self.lock().quiet.clear();
    }
    /// Shows an unfinished line such as a prompt once output pauses.
    pub fn flush_partial(&self) {
        let mut r = self.lock();
        if r.partial.len() != r.shown {
            r.shown = r.partial.len();
            let p = clean(&r.partial);
            drop(r);
            let _ = self.tx.send(Event::Partial(p.into()));
        }
    }
    pub fn system(&self, code: &'static str, text: impl Into<String>) {
        let l = Self::add(&mut self.lock(), text.into(), Some(code));
        let _ = self.tx.send(Event::Lines(Arc::new(vec![l])));
    }
    pub fn since(&self, after: u64) -> Vec<Line> {
        self.lock().lines.iter().filter(|l| l.s > after && !l.q).cloned().collect()
    }
    /// The last lines, with `all` also those that people do not see.
    pub fn tail(&self, n: usize, all: bool) -> Vec<Line> {
        let mut l: Vec<_> = self.lock().lines.iter().rev().filter(|l| all || !l.q).take(n).cloned().collect();
        l.reverse();
        l
    }
    /// Sequence numbers start over with the process, so clients get an id to notice that.
    pub fn viewers(&self) -> usize {
        self.tx.receiver_count()
    }
}
/// Applies carriage returns the way a terminal would and drops invalid bytes.
fn clean(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b);
    let s = s.trim_end_matches(['\n', '\r']);
    let s = s.rsplit('\r').find(|p| !p.is_empty()).unwrap_or("");
    s.replace('\0', "")
}
/// Removes terminal escape sequences, for pattern matching.
pub fn plain(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains('\x1b') {
        return s.into();
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('[') => {
                for c in it.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = it.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' {
                        it.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lines_are_split_and_numbered() {
        let c = Console::new();
        assert_eq!(c.feed(b"a\r\nb").len(), 1);
        let l = c.feed(b"c\n10%\r20%\r\n");
        assert_eq!(l.iter().map(|l| (l.s, l.x.as_str())).collect::<Vec<_>>(), [(2, "bc"), (3, "20%")]);
        assert_eq!(c.since(2).len(), 1);
    }
    #[test]
    fn history_is_bounded() {
        let c = Console::new();
        for _ in 0..9000 {
            c.feed(b"x\n");
        }
        assert_eq!((c.tail(9999, true).len(), c.tail(1, true)[0].s), (LINES, 9000));
        c.feed(&vec![b'y'; 40 << 10]);
        assert!(c.tail(1, true)[0].x.len() <= 41 << 10);
    }
    #[test]
    fn answers_for_the_panel_stay_hidden() {
        let c = Console::new();
        let mut rx = c.tx.subscribe();
        c.quiet("^TPS from").unwrap();
        assert!(c.quiet("(").is_err());
        assert_eq!(c.feed(b"hello\n\x1b[32mTPS from last 1m: 20\n").len(), 2);
        let Ok(Event::Lines(l)) = rx.try_recv() else { panic!() };
        assert_eq!((l.len(), l[0].x.as_str()), (1, "hello"));
        c.feed(b"TPS from last 1m: 20\n");
        assert!(rx.try_recv().is_err());
        assert_eq!(
            (c.since(0).len(), c.tail(9, true).len(), c.tail(1, false)[0].x.as_str()),
            (1, 3, "hello")
        );
        c.loud();
        assert!(!c.feed(b"TPS from last 1m: 20\n")[0].q);
    }
    #[test]
    fn escapes_are_removed() {
        assert_eq!(plain("\x1b[32mDone\x1b[0m \x1b]0;t\x07!"), "Done !");
    }
}
