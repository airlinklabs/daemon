//! Airlinkd - the Airlink node daemon, rewritten in Rust.
//!
//! Drop-in replacement for the Node daemon (same env vars, same HTTP API, same
//! WebSocket protocol, same security layers) with a native single binary for
//! Linux, macOS and Windows.

mod app;
mod archive;
mod cli;
mod config;
mod docker;
mod error;
mod events;
mod fsops;
mod logging;
mod minecraft;
mod qemu;
mod radar;
mod routes;
mod security;
mod sftp;
mod state;
mod stats;
#[cfg(test)]
mod tests;
mod ws;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    let worker_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .max(2);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .thread_name("airlinkd")
        .enable_all()
        .build();

    let code = match runtime {
        Ok(runtime) => runtime.block_on(cli::dispatch(args)),
        Err(err) => {
            eprintln!("failed to start async runtime: {err}");
            1
        }
    };

    std::process::exit(code);
}
