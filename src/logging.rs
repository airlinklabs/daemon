//! Structured logger with the same visual format as the Node daemon, without
//! pulling in a logging framework. Files are opened once and appended to.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::OnceLock;

struct Logger {
    debug: bool,
    color: bool,
    logs_dir: PathBuf,
    combined: Mutex<Option<File>>,
    errors: Mutex<Option<File>>,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

fn logger() -> &'static Logger {
    LOGGER.get_or_init(|| Logger {
        debug: false,
        color: false,
        logs_dir: PathBuf::from("logs"),
        combined: Mutex::new(None),
        errors: Mutex::new(None),
    })
}

pub fn init(debug: bool, logs_dir: PathBuf) {
    let color = std::env::var("NO_COLOR").is_err();
    let _ = fs::create_dir_all(&logs_dir);
    let combined = OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs_dir.join("combined.log"))
        .ok();
    let errors = OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs_dir.join("error.log"))
        .ok();
    let _ = LOGGER.set(Logger {
        debug,
        color,
        logs_dir,
        combined: Mutex::new(combined),
        errors: Mutex::new(errors),
    });
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Success,
    Warn,
    Error,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Success => "SUCCESS",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }

    fn style(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Level::Debug => ("\x1b[35m", "\x1b[45m", "\u{2699}"),
            Level::Info => ("\x1b[34m", "\x1b[44m", "\u{2139}"),
            Level::Success => ("\x1b[32m", "\x1b[42m", "\u{2714}"),
            Level::Warn => ("\x1b[33m", "\x1b[43m", "\u{26a0}"),
            Level::Error => ("\x1b[31m", "\x1b[41m", "\u{2716}"),
        }
    }
}

pub fn log(level: Level, message: &str) {
    let l = logger();
    if level == Level::Debug && !l.debug {
        return;
    }

    let ts = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let (fg, bg, icon) = level.style();
    let line = if l.color {
        format!(
            "\x1b[90m{ts}\x1b[0m {fg}{icon} {bg}\x1b[1m{}\x1b[0m {fg}{message}\x1b[0m",
            level.label()
        )
    } else {
        format!("{ts} {}: {message}", level.label())
    };
    println!("{line}");

    let file_line = format!("[{ts}] {}: {message}\n", level.label());
    let target = if level == Level::Error {
        &l.errors
    } else {
        &l.combined
    };
    if let Ok(mut guard) = target.lock() {
        if let Some(f) = guard.as_mut() {
            let _ = f.write_all(file_line.as_bytes());
        }
    }
    if level == Level::Error {
        // Errors also land in the combined log, matching the Node behaviour.
        if let Ok(mut guard) = l.combined.lock() {
            if let Some(f) = guard.as_mut() {
                let _ = f.write_all(file_line.as_bytes());
            }
        }
    }
    let _ = &l.logs_dir;
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::logging::log($crate::logging::Level::Info, &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_success {
    ($($arg:tt)*) => { $crate::logging::log($crate::logging::Level::Success, &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::logging::log($crate::logging::Level::Warn, &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => { $crate::logging::log($crate::logging::Level::Error, &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => { $crate::logging::log($crate::logging::Level::Debug, &format!($($arg)*)) };
}
