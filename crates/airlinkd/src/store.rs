//! Local state in SQLite: what must survive a restart of the daemon or the host.

use airlink_proto::{Message, ServerSpec};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::Mutex;

pub struct Store(Mutex<Connection>);
pub struct SavedServer {
    pub spec: ServerSpec,
    pub slot: u32,
    pub desired: bool,
    pub state: String,
    pub removed: bool,
}
#[derive(Debug, Clone, serde::Serialize)]
pub struct Trashed {
    pub id: String,
    pub path: String,
    pub size: u64,
    pub kind: String,
    #[serde(rename = "deletedAt")]
    pub deleted_at: i64,
    #[serde(rename = "userId")]
    pub user_id: String,
}
#[derive(Debug, Clone, serde::Serialize)]
pub struct Version {
    pub id: String,
    pub path: String,
    pub size: u64,
    pub at: i64,
    #[serde(rename = "userId")]
    pub user_id: String,
}
type R<T> = rusqlite::Result<T>;

const MIGRATIONS: &[&str] = &["
create table servers (id text primary key, spec blob not null, generation integer not null, slot integer not null unique, desired integer not null default 0, state text not null default 'offline', removed integer not null default 0);
create table jobs (id text primary key, attempt integer not null, finished blob);
create table outbox (id integer primary key autoincrement, body blob not null);
create table trash (id text primary key, server text not null, path text not null, size integer not null, kind text not null, at integer not null, user text not null);
create index trash_server on trash (server, at);
create table versions (id text primary key, server text not null, path text not null, size integer not null, at integer not null, user text not null);
create index versions_path on versions (server, path, at);
create table kv (key text primary key, value blob not null);
"];

impl Store {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let c = Connection::open(path)?;
        // Holds keys of tunnels and the first-start settings of machines.
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        c.execute_batch(
            "pragma journal_mode = wal; pragma synchronous = normal; pragma busy_timeout = 5000;",
        )?;
        let v = c.query_row("pragma user_version", [], |r| r.get::<_, u32>(0))? as usize;
        anyhow::ensure!(
            v <= MIGRATIONS.len(),
            "The local database was written by a newer daemon. Update airlinkd."
        );
        for (i, m) in MIGRATIONS.iter().enumerate().skip(v) {
            c.execute_batch(&format!("begin; {m} pragma user_version = {}; commit;", i + 1))?;
        }
        Ok(Self(Mutex::new(c)))
    }
    fn c(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn servers(&self) -> R<Vec<SavedServer>> {
        self.c()
            .prepare("select spec, slot, desired, state, removed from servers")?
            .query_map([], |r| {
                let b: Vec<u8> = r.get(0)?;
                Ok(SavedServer {
                    spec: ServerSpec::decode(&*b).unwrap_or_default(),
                    slot: r.get(1)?,
                    desired: r.get(2)?,
                    state: r.get(3)?,
                    removed: r.get(4)?,
                })
            })?
            .collect()
    }
    /// Stores the wanted state and returns the server's network and user slot.
    pub fn put_server(&self, s: &ServerSpec, max_slots: u32) -> anyhow::Result<u32> {
        let c = self.c();
        if let Some(slot) = c
            .query_row(
                "update servers set spec = ?2, generation = ?3, removed = 0 where id = ?1 returning slot",
                params![s.id, s.encode_to_vec(), s.generation as i64],
                |r| r.get(0),
            )
            .optional()?
        {
            return Ok(slot);
        }
        let used: Vec<u32> = c
            .prepare("select slot from servers order by slot")?
            .query_map([], |r| r.get(0))?
            .collect::<R<_>>()?;
        let slot = used
            .iter()
            .enumerate()
            .find(|(i, s)| *i as u32 != **s)
            .map_or(used.len() as u32, |(i, _)| i as u32);
        anyhow::ensure!(
            slot < max_slots,
            "All {max_slots} networks of this node are in use. Enlarge network.subnet in daemon.toml."
        );
        c.execute(
            "insert into servers (id, spec, generation, slot) values (?1, ?2, ?3, ?4)",
            params![s.id, s.encode_to_vec(), s.generation as i64, slot],
        )?;
        Ok(slot)
    }
    /// The disk that keeps a server this node knows.
    pub fn storage_of(&self, id: &str) -> R<Option<String>> {
        let b: Option<Vec<u8>> =
            self.c().query_row("select spec from servers where id = ?1", [id], |r| r.get(0)).optional()?;
        Ok(b.map(|b| ServerSpec::decode(&*b).unwrap_or_default().storage))
    }
    pub fn set_state(&self, id: &str, state: &str, desired: bool) -> R<()> {
        self.c()
            .execute("update servers set state = ?2, desired = ?3 where id = ?1", params![id, state, desired])
            .map(drop)
    }
    pub fn mark_removed(&self, id: &str) -> R<()> {
        self.c().execute("update servers set removed = 1, desired = 0 where id = ?1", [id]).map(drop)
    }
    pub fn delete_server(&self, id: &str) -> R<()> {
        let c = self.c();
        for t in ["servers where id", "trash where server", "versions where server"] {
            c.execute(&format!("delete from {t} = ?1"), [id])?;
        }
        Ok(())
    }

    pub fn job_started(&self, id: &str, attempt: u32) -> R<()> {
        self.c()
            .execute("insert or replace into jobs (id, attempt) values (?1, ?2)", params![id, attempt])
            .map(drop)
    }
    pub fn job_finished(&self, id: &str, update: &[u8]) -> R<()> {
        self.c().execute("update jobs set finished = ?2 where id = ?1", params![id, update]).map(drop)
    }
    pub fn job_acked(&self, id: &str) -> R<()> {
        self.c().execute("delete from jobs where id = ?1 and finished is not null", [id]).map(drop)
    }
    /// All jobs the panel does not know the result of yet.
    pub fn jobs(&self) -> R<Vec<(String, u32, Option<Vec<u8>>)>> {
        self.c()
            .prepare("select id, attempt, finished from jobs")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    }

    pub fn outbox_push(&self, body: &[u8]) -> R<()> {
        let c = self.c();
        c.execute("insert into outbox (body) values (?1)", [body])?;
        c.execute("delete from outbox where id <= (select max(id) from outbox) - 50000", []).map(drop)
    }
    pub fn outbox(&self) -> R<Vec<(i64, Vec<u8>)>> {
        self.c()
            .prepare("select id, body from outbox order by id limit 500")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }
    pub fn outbox_drop(&self, upto: i64) -> R<()> {
        self.c().execute("delete from outbox where id <= ?1", [upto]).map(drop)
    }

    pub fn trash_add(&self, server: &str, t: &Trashed) -> R<()> {
        self.c()
            .execute(
                "insert into trash values (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![t.id, server, t.path, t.size as i64, t.kind, t.deleted_at, t.user_id],
            )
            .map(drop)
    }
    pub fn trash(&self, server: &str) -> R<Vec<Trashed>> {
        self.c()
            .prepare("select id, path, size, kind, at, user from trash where server = ?1 order by at desc")?
            .query_map([server], trashed)?
            .collect()
    }
    pub fn trash_del(&self, server: &str, id: &str) -> R<()> {
        self.c().execute("delete from trash where server = ?1 and id = ?2", [server, id]).map(drop)
    }
    pub fn trash_before(&self, at: i64) -> R<Vec<(String, String)>> {
        self.c()
            .prepare("select server, id from trash where at < ?1")?
            .query_map([at], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub fn version_add(&self, server: &str, v: &Version) -> R<()> {
        self.c()
            .execute(
                "insert into versions values (?1, ?2, ?3, ?4, ?5, ?6)",
                params![v.id, server, v.path, v.size as i64, v.at, v.user_id],
            )
            .map(drop)
    }
    pub fn versions(&self, server: &str, path: &str) -> R<Vec<Version>> {
        self.c().prepare("select id, path, size, at, user from versions where server = ?1 and path = ?2 order by at desc, rowid desc")?.query_map([server, path], |r| Ok(Version { id: r.get(0)?, path: r.get(1)?, size: r.get::<_, i64>(2)? as u64, at: r.get(3)?, user_id: r.get(4)? }))?.collect()
    }
    pub fn version_path(&self, server: &str, id: &str) -> R<Option<String>> {
        self.c()
            .query_row("select path from versions where server = ?1 and id = ?2", [server, id], |r| r.get(0))
            .optional()
    }
    pub fn version_del(&self, server: &str, id: &str) -> R<()> {
        self.c().execute("delete from versions where server = ?1 and id = ?2", [server, id]).map(drop)
    }

    pub fn get(&self, key: &str) -> R<Option<Vec<u8>>> {
        self.c().query_row("select value from kv where key = ?1", [key], |r| r.get(0)).optional()
    }
    pub fn unset(&self, key: &str) -> R<()> {
        self.c().execute("delete from kv where key = ?1", [key]).map(drop)
    }
    pub fn set(&self, key: &str, v: &[u8]) -> R<()> {
        self.c().execute("insert or replace into kv values (?1, ?2)", params![key, v]).map(drop)
    }
}
fn trashed(r: &rusqlite::Row<'_>) -> R<Trashed> {
    Ok(Trashed {
        id: r.get(0)?,
        path: r.get(1)?,
        size: r.get::<_, i64>(2)? as u64,
        kind: r.get(3)?,
        deleted_at: r.get(4)?,
        user_id: r.get(5)?,
    })
}
