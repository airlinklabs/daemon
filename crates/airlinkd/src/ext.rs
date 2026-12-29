//! Runs the WebAssembly part of plugins. A module sees nothing but one function, and every call is checked against the
//! capabilities an administrator granted. Instructions, memory and time are limited.
//!
//! Module contract: export `memory`, `airlink_alloc(len) -> ptr` and `airlink_run(ptr, len) -> (ptr << 32 | len)`.
//! Import `airlink.call(ptr, len) -> (ptr << 32 | len)`. All data is JSON in UTF-8.

use crate::app::App;
use crate::server::Server;
use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wasmi::{Caller, Config, Engine, Extern, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder};

const FUEL: u64 = 500_000_000;
const MEMORY: usize = 32 << 20;
const MESSAGE: usize = 4 << 20;
pub struct Modules {
    engine: Engine,
    cache: Mutex<VecDeque<(String, Module)>>,
}
impl Default for Modules {
    fn default() -> Self {
        let mut c = Config::default();
        c.consume_fuel(true);
        Self { engine: Engine::new(&c), cache: Mutex::default() }
    }
}
impl Modules {
    pub fn get(&self, sha: &str) -> Option<Module> {
        self.cache.lock().unwrap().iter().find(|(s, _)| s == sha).map(|(_, m)| m.clone())
    }
    pub fn add(&self, sha: &str, data: &[u8]) -> Result<Module, String> {
        if hex::encode(Sha256::digest(data)) != sha {
            return Err("checksum".into());
        }
        let m = Module::new(&self.engine, data).map_err(|e| e.to_string())?;
        let mut c = self.cache.lock().unwrap();
        c.push_front((sha.into(), m.clone()));
        c.truncate(32);
        Ok(m)
    }
}
struct Host {
    app: Arc<App>,
    server: Arc<Server>,
    caps: Vec<String>,
    limits: StoreLimits,
    until: Instant,
    log: Vec<String>,
}
fn memory(c: &Caller<'_, Host>) -> Result<Memory, wasmi::Error> {
    c.get_export("memory").and_then(Extern::into_memory).ok_or_else(|| wasmi::Error::new("no memory"))
}
fn pack(p: u32, n: usize) -> i64 {
    ((u64::from(p) << 32) | n as u64).cast_signed()
}
fn unpack(v: i64) -> (usize, usize) {
    let v = v.cast_unsigned();
    ((v >> 32) as usize, (v & 0xffff_ffff) as usize)
}

fn call(mut c: Caller<'_, Host>, ptr: u32, len: u32) -> Result<i64, wasmi::Error> {
    if len as usize > MESSAGE {
        return Err(wasmi::Error::new("message too large"));
    }
    if Instant::now() > c.data().until {
        return Err(wasmi::Error::new("time limit"));
    }
    let mem = memory(&c)?;
    let mut buf = vec![0; len as usize];
    mem.read(&c, ptr as usize, &mut buf).map_err(|_| wasmi::Error::new("out of bounds"))?;
    let out = match serde_json::from_slice::<Value>(&buf) {
        Ok(v) => op(c.data_mut(), &v).unwrap_or_else(|e| json!({ "error": e })),
        Err(_) => json!({ "error": "invalid_json" }),
    };
    let out = serde_json::to_vec(&out).unwrap_or_default();
    let alloc = c
        .get_export("airlink_alloc")
        .and_then(Extern::into_func)
        .ok_or_else(|| wasmi::Error::new("no airlink_alloc"))?
        .typed::<u32, u32>(&c)?;
    let n = u32::try_from(out.len()).map_err(|_| wasmi::Error::new("answer too large"))?;
    let p = alloc.call(&mut c, n)?;
    mem.write(&mut c, p as usize, &out).map_err(|_| wasmi::Error::new("out of bounds"))?;
    Ok(pack(p, out.len()))
}
fn op(h: &mut Host, v: &Value) -> Result<Value, String> {
    let s = |k: &str| v[k].as_str().unwrap_or_default();
    let name = s("op");
    let host = if name == "http" {
        reqwest::Url::parse(s("url"))
            .ok()
            .filter(crate::fetch::allowed)
            .and_then(|u| u.host_str().map(str::to_owned))
            .ok_or("invalid_url")?
    } else {
        String::new()
    };
    let cap = match name {
        "log" => "",
        "read" | "list" => "files:read",
        "write" => "files:write",
        "command" => "console:write",
        "stats" => "stats:read",
        "processes" => "processes:read",
        "http" => &format!("http:{host}"),
        _ => return Err("unknown_op".into()),
    };
    if !cap.is_empty() && !h.caps.iter().any(|c| c == cap) {
        return Err(format!("forbidden:{cap}"));
    }
    let err = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => "file_not_found".to_owned(),
        _ => e.to_string(),
    };
    let rt = tokio::runtime::Handle::current();
    let files = &h.server.files;
    Ok(match name {
        "log" => {
            if h.log.len() < 200 {
                h.log.push(s("text").chars().take(2000).collect());
            }
            json!({})
        }
        "read" => {
            let d = files.read_limited(s("path"), 2 << 20).map_err(err)?;
            if v["base64"].as_bool() == Some(true) {
                json!({ "data": base64::engine::general_purpose::STANDARD.encode(d) })
            } else {
                json!({ "text": String::from_utf8_lossy(&d) })
            }
        }
        "list" => {
            json!({ "entries": files.list(s("path")).map_err(err)?.iter().take(5000).map(|e| json!({ "name": e.name, "size": e.size, "dir": e.kind == airlink_fs::Kind::Dir })).collect::<Vec<_>>() })
        }
        "write" => {
            let t = s("text");
            crate::files::denied(&h.server, s("path")).map_err(err)?;
            crate::files::room(&h.server, t.len() as u64).map_err(|_| "disk_full")?;
            files.write(s("path"), t.as_bytes()).map_err(err)?;
            crate::files::used(&h.server, t.len() as u64);
            json!({})
        }
        "command" => {
            let t = s("text");
            if t.contains(['\n', '\r', '\0']) || t.len() > 4000 {
                return Err("invalid_command".into());
            }
            rt.block_on(h.server.send(t)).map_err(|e| e.to_string())?;
            json!({})
        }
        "stats" => serde_json::to_value(crate::stats::view(&h.server)).map_err(|e| e.to_string())?,
        "processes" => json!({ "list": crate::stats::processes(&h.server) }),
        _ => rt.block_on(async {
            let m = reqwest::Method::from_bytes(v["method"].as_str().unwrap_or("GET").as_bytes())
                .map_err(|e| e.to_string())?;
            // Redirects are not followed: they could lead to a host that was not granted.
            let mut q = h.app.ext_http.request(m, s("url")).timeout(Duration::from_secs(10));
            if let Some(b) = v["body"].as_str() {
                q = q.header("content-type", "application/json").body(b.to_owned());
            }
            let mut r = q.send().await.map_err(|_| "unreachable")?;
            let mut out = Vec::new();
            while let Some(b) = r.chunk().await.map_err(|_| "unreachable")? {
                out.extend_from_slice(&b);
                if out.len() > 1 << 20 {
                    return Err("answer_too_large".into());
                }
            }
            Ok::<_, String>(json!({ "status": r.status().as_u16(), "text": String::from_utf8_lossy(&out) }))
        })?,
    })
}
/// Blocking. Call it away from the async threads.
pub fn run(
    app: Arc<App>,
    server: Arc<Server>,
    module: &Module,
    caps: Vec<String>,
    input: &Value,
) -> Result<Value, String> {
    let engine = app.modules.engine.clone();
    let mut store = Store::new(
        &engine,
        Host {
            app,
            server,
            caps,
            limits: StoreLimitsBuilder::new()
                .memory_size(MEMORY)
                .table_elements(10_000)
                .instances(1)
                .memories(1)
                .tables(4)
                .build(),
            until: Instant::now() + Duration::from_secs(20),
            log: vec![],
        },
    );
    store.limiter(|h| &mut h.limits);
    store.set_fuel(FUEL).map_err(|e| e.to_string())?;
    let mut linker = Linker::new(&engine);
    linker.func_wrap("airlink", "call", call).map_err(|e| e.to_string())?;
    let i = linker.instantiate_and_start(&mut store, module).map_err(|e| e.to_string())?;
    let mem = i.get_memory(&store, "memory").ok_or("no memory")?;
    let data = serde_json::to_vec(input).map_err(|e| e.to_string())?;
    let len = u32::try_from(data.len()).map_err(|e| e.to_string())?;
    let p = i
        .get_typed_func::<u32, u32>(&store, "airlink_alloc")
        .map_err(|e| e.to_string())?
        .call(&mut store, len)
        .map_err(|e| e.to_string())?;
    mem.write(&mut store, p as usize, &data).map_err(|e| e.to_string())?;
    let r = i
        .get_typed_func::<(u32, u32), i64>(&store, "airlink_run")
        .map_err(|e| e.to_string())?
        .call(&mut store, (p, len))
        .map_err(|e| e.to_string())?;
    let (p, n) = unpack(r);
    let out = mem
        .data(&store)
        .get(p..p.saturating_add(n))
        .filter(|_| n <= MESSAGE)
        .ok_or("out of bounds")?
        .to_vec();
    Ok(
        json!({ "output": serde_json::from_slice::<Value>(&out).map_err(|_| "The module did not return JSON.")?, "log": store.data().log }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn module(body: &str) -> (Modules, Module) {
        let w = wat::parse_str(format!(r#"(module (import "airlink" "call" (func $c (param i32 i32) (result i64))) (memory (export "memory") 1) (func (export "airlink_alloc") (param i32) (result i32) (i32.const 1024)) (func (export "airlink_run") (param i32 i32) (result i64) {body}))"#)).unwrap();
        let m = Modules::default();
        let sha = hex::encode(Sha256::digest(&w));
        assert!(m.add("00", &w).is_err());
        let x = m.add(&sha, &w).unwrap();
        assert!(m.get(&sha).is_some());
        (m, x)
    }
    /// The same limits as in `run`, without a server behind it.
    fn go(body: &str) -> Result<i64, String> {
        let (m, x) = module(body);
        let mut s = Store::new(&m.engine, StoreLimitsBuilder::new().memory_size(MEMORY).build());
        s.limiter(|l| l);
        s.set_fuel(1_000_000).unwrap();
        let mut l = Linker::new(&m.engine);
        l.func_wrap("airlink", "call", |_: u32, _: u32| -> i64 { 0 }).unwrap();
        let i = l.instantiate_and_start(&mut s, &x).map_err(|e| e.to_string())?;
        i.get_typed_func::<(u32, u32), i64>(&s, "airlink_run")
            .unwrap()
            .call(&mut s, (0, 0))
            .map_err(|e| e.to_string())
    }
    #[test]
    fn endless_loops_end() {
        assert!(go("(loop (br 0)) (i64.const 0)").unwrap_err().contains("fuel"));
    }
    #[test]
    fn memory_is_limited() {
        assert_eq!(go("(i64.extend_i32_s (memory.grow (i32.const 2000)))"), Ok(-1));
    }
    #[test]
    fn foreign_imports_are_refused() {
        let m = Modules::default();
        let w = wat::parse_str(
            r#"(module (import "wasi_snapshot_preview1" "fd_write" (func (param i32) (result i32))))"#,
        )
        .unwrap();
        let x = m.add(&hex::encode(Sha256::digest(&w)), &w).unwrap();
        assert!(
            Linker::<()>::new(&m.engine).instantiate_and_start(&mut Store::new(&m.engine, ()), &x).is_err()
        );
    }
}
