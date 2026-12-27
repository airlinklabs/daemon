# Airlinkd (Rust) - `daemon-v2`

**Cross-platform rewrite of the Airlink node daemon.** Same HTTP API, same
WebSocket protocol, same `.env` variables and the same security layers as
[`../daemon`](../daemon) - delivered as a single native binary for Linux,
macOS and Windows, with no Node runtime, no `npm install` and no native
addons to compile.

```
airlinkd serve      # run the node agent
airlinkd dev watch  # developer CLI: rebuild + restart on change
```

---

## Why the rewrite

| | Node daemon (`../daemon`) | Rust daemon (`daemon-v2`) |
|---|---|---|
| Runtime | Node.js 18+, `npm install` | none - static binary |
| Deploy | clone + install + pm2 | download `airlinkd.exe`, run |
| Platforms | Linux first, Windows patched at runtime | Linux, macOS, Windows first-class |
| File sandbox | native addons (`secure_open`, `rename_at`) | portable path resolver, `O_NOFOLLOW` on unix |
| Archives | shells out to `unzip`/`tar`/`7z`/WinRAR/explorer | pure Rust zip/tar/gzip/7z |
| File listing | re-reads `fileSpecifier.json` per entry | extension categories loaded once |
| Stats | `os-utils` sampling per request | timer-sampled, lock-free reads |
| Container state | Docker event stream | Docker event stream + in-memory map |
| Concurrency | single-threaded event loop | multi-threaded tokio runtime (one worker per core) |

No API behaviour was changed: the panel talks to it exactly as before.

---

## Quick start

### 1. Download a release

Grab the archive for your platform from the GitHub **Releases** page (built
automatically by `.github/workflows/release.yml`):

| Platform | File |
|---|---|
| Windows x64 | `airlinkd-windows-x86_64.zip` → `airlinkd.exe` |
| Linux x64 | `airlinkd-linux-x86_64.tar.gz` |
| Linux arm64 | `airlinkd-linux-aarch64.tar.gz` |
| macOS Intel | `airlinkd-macos-x86_64.tar.gz` |
| macOS Apple Silicon | `airlinkd-macos-aarch64.tar.gz` |

### 2. Configure

```bash
./airlinkd dev init          # writes .env with a random key
```

or copy `example.env` to `.env` and set at minimum:

| Variable | Default | Description |
|---|---|---|
| `port` | `3002` | HTTP/WebSocket listen port |
| `key` | *(default key)* | Shared secret - must match the panel node key |
| `remote` | `localhost` | Hostname advertised to clients (SFTP, panel) |
| `DEBUG` | `false` | Verbose logging |
| `environment` | `development` | `development` enables stack traces |
| `STATS_INTERVAL` | `10000` | Host stats sampling interval (ms) |
| `REQUIRE_HMAC` | `false` | Reject unsigned requests |
| `ALLOWED_IPS` | *(unset)* | Comma separated IP allowlist |
| `DATA_DIR` | cwd | Root for `volumes/`, `backups/`, `storage/`, `logs/` |
| `COMPAT_MODE` | `auto` | `auto`, `force` or `off` (see below) |
| `DOCKER_HOST` | socket | Optional remote Docker endpoint (`tcp://…`) |
| `RATE_LIMIT_PER_MINUTE` | `300` | Per-IP request budget |
| `MAX_BODY_MB` | `100` | Request body limit |

### 3. Run

```bash
./airlinkd              # or: airlinkd serve
./airlinkd doctor       # verify Docker, port, data dir, key
```

Windows: double-click `airlinkd.exe`, or run it from PowerShell. macOS may
require `xattr -d com.apple.quarantine ./airlinkd` on the downloaded binary.

---

## Fast start scripts

`scripts/` has a start script for every platform. A script creates `.env` with a
random key on the first run, builds the binary when it is missing, and then
starts the daemon.

| Platform | Start the daemon |
|---|---|
| Windows | double-click `scripts\start-windows.bat` |
| Linux | `./scripts/start-linux.sh` |
| macOS | `./scripts/start-macos.sh` |

- Add `dev` to rebuild and restart on source changes: `./scripts/start-linux.sh dev`
  or `scripts\start-windows.bat dev`.
- Extra flags go to `airlinkd serve`: `./scripts/start.sh --port 3002 --debug`.
- `scripts/start.sh` holds the shared Linux and macOS logic. On macOS, run
  `chmod +x scripts/*.sh` once if the files lost their execute bit.
- `scripts/start-windows.bat` calls `scripts/start-windows.ps1` with PowerShell.
  If the daemon stops with an error, the window stays open to show it.

---

## Compatibility mode (Linux • macOS • Windows)

`COMPAT_MODE` (or `--compat`) selects how platform-specific behaviour is
handled. The default `auto` is portable everywhere; `force` removes the last
platform-optimised shortcuts; `off` is the fastest path on unix.

| | `auto` (default) | `force` | `off` |
|---|---|---|---|
| Docker endpoint | unix socket / Windows named pipe auto-detect | same | same |
| File sandbox | component walk + symlink refusal | same | adds `O_NOFOLLOW` leaf open on unix |
| Archives | pure Rust | pure Rust | pure Rust |
| Path separators | `/` and `\` both accepted | same | same |
| File names | Windows reserved names rejected on all platforms | same | same |
| External tools | rar only (auto-found UnRAR/7-Zip/unar) | rar only | rar only |

What this means in practice:

- The panel can send POSIX-style (`plugins/config.yml`) paths to a Windows
  node and they resolve correctly.
- `volumes/<id>` is bind-mounted into containers the way Docker Desktop
  expects on Windows and macOS.
- Backups, zips, unzips, 7z extraction and radar bundles are produced
  identically on all three platforms - no `unzip`, `tar`, WinRAR or
  `explorer.exe` dependency. Only `.rar` needs a host tool (UnRAR, 7-Zip or
  `unar`), which is located in the usual install paths as well as on `PATH`.
- `.tar.gz` restore, `zip` extraction and radar zips all refuse entries that
  escape the target directory.

`airlinkd doctor` prints the active mode and the Docker socket it will use.

---

## Security parity

The request pipeline is the same and runs in the same order as the Node
daemon, before any handler:

```
IP allowlist → HTTP basic auth → HMAC-SHA256 signature → rate limit → media type
```

- **Basic auth** - username `Airlink`, password = `key`, compared in constant
  time. Missing credentials get `401` with `WWW-Authenticate`.
- **HMAC signing** - payload `{timestamp}:{METHOD}:{path}:{body}`, headers
  `X-Airlink-Timestamp` / `X-Airlink-Signature`, ±30 s replay window,
  constant-time verification. Permissive by default (unsigned requests are
  logged), strict when `REQUIRE_HMAC=true`. Both the raw body and the
  compact re-serialised JSON are accepted, so panel versions that sign
  `JSON.stringify(body)` keep working.
- **IP allowlist** - `ALLOWED_IPS` rejects everything else with `403` before
  auth logic runs.
- **Rate limiting** - 300 requests/minute/IP by default.
- **Media type filter** - mutating requests with an unhandled content type get
  `415`.
- **Headers** - `nosniff`, `DENY` framing, no-referrer, CORP, plus an
  `x-airlinkd-version` marker.
- **Filesystem sandbox** - every path is split into components, `..`, drive
  letters and NTFS stream names are refused, symlinks are refused at every
  level, and the resolved path must stay inside `volumes/<id>`. Backup
  download/restore/delete paths are constrained to `backups/`.
- **WebSockets** - authenticated by the first `auth` frame with the node key
  (constant time), 30 s auth deadline, container IDs validated.

---

## API surface (unchanged)

```
GET    /                            health/version
GET    /stats                       host stats history + uptime
GET    /health                      readiness + request counter

POST   /container/installer         run an install script container
POST   /container/install           pull image + download scripts
GET    /container/status/:id        install state
POST   /container/start             create + start server container
POST   /container/stop              graceful stop then remove
DELETE /container/kill              force remove
POST   /container/command           stdin command
DELETE /container                   remove container + volume
GET    /container/status?id=        running state (cache first)
GET    /container/stats?id=         memory/cpu/storage
POST   /container/backup            tar.gz backup
POST   /container/restore           restore backup
DELETE /container/backup            delete backup
GET    /container/backup/download   stream backup

GET    /fs/list  /fs/size  /fs/info
GET    /fs/file/content   POST /fs/file/content
GET    /fs/download
POST   /fs/upload  /fs/create-empty-file  /fs/append-file  /fs/mkdir
POST   /fs/zip  /fs/unzip  /fs/rename
DELETE /fs/rm

GET    /minecraft/players           server-list ping (protocol 1.7+)
POST   /radar/scan  /radar/zip      plugin/mod scanning
POST   /sftp/credentials  DELETE /sftp/credentials  GET /sftp/status

WS     /container/:id               console (auth frame + CMD frames)
WS     /containerstatus/:id         state + stats stream
WS     /containerevents/:id         lifecycle events
```

---

## Performance

The daemon is built to make panel requests cheap:

- **Docker connection pool** - one bollard client for the whole process, no
  per-request socket setup.
- **Container state cache** - `GET /container/status` answers from an
  in-memory map kept current by Docker's event stream; `inspect` is only a
  fallback.
- **Category map** - extension → category is loaded once at startup instead
  of reading a JSON file per directory entry.
- **Listing cache** - identical `(container, path)` listings inside 1 s are
  served from memory.
- **Stats sampling** - host stats are sampled on a timer; `/stats` reads
  memory, it never touches the filesystem.
- **Blocking work off the reactor** - directory walks, zips and tarballs run
  on `spawn_blocking` so HTTP and WebSocket traffic is never stalled.
- **gzip compression** for large JSON responses, `TCP_NODELAY` on the
  Minecraft ping, release profile with `lto = "thin"`, `codegen-units = 1`.

Measure it yourself against a running node:

```bash
airlinkd dev probe --requests 500 --path /stats
airlinkd dev bench --requests 5000 --concurrency 32 --path /
```

`bench` reports throughput (req/s) and p50/p95/max latency.

---

## Developer CLI

```
airlinkd dev init                  # .env + data dirs with a random key
airlinkd dev run                   # serve with DEBUG=true
airlinkd dev watch                 # cargo build + restart on src/ changes
airlinkd dev probe                 # latency (min/p50/p95/max) for one route
airlinkd dev bench                 # concurrent throughput benchmark
airlinkd dev sign POST /container/stop '{"id":"abc"}'
                                   # print auth + HMAC headers and a curl line
airlinkd dev config                # resolved config with the key redacted
airlinkd dev token                 # basic auth header for manual requests
airlinkd dev doctor                # Docker, port, data dir, key checks
airlinkd dev fmt | lint | test | build
```

`dev sign` is the quickest way to hit a `REQUIRE_HMAC=true` node by hand:

```bash
airlinkd dev sign GET /stats
curl -s http://127.0.0.1:3002/stats \
  -H "Authorization: Basic ⋯" \
  -H "X-Airlink-Timestamp: 1760000000" \
  -H "X-Airlink-Signature: ⋯"
```

---

## Testing

```bash
cargo test                 # 22 unit + HTTP-level tests, no Docker required
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

The suite boots the real router on a loopback port and drives it over HTTP, so
the checks cover the same middleware the panel hits: basic auth, HMAC
(valid/tampered/stale/strict), IP allowlist, rate limiting, media types,
filesystem CRUD + zips, path-traversal refusals, backups/restore, native 7z
and tar.gz round-trips, and the Minecraft status ping against a fake server.
No Docker daemon is needed; container endpoints that require it are exercised
by hand.

`.github/workflows/ci.yml` runs those checks on Linux, macOS and Windows for
every push and pull request, so all three platform builds are verified.

---

## Building from source

Requires Rust 1.75+ and Docker:

```bash
cargo build --release
./target/release/airlinkd doctor
```

Cross-compiling is handled by CI; locally you can add targets with
`rustup target add`.

---

## Releases (GitHub Actions)

`.github/workflows/release.yml` builds and publishes binaries for all five
targets on every `v*` tag (and on manual dispatch):

| Target | Runner | Output |
|---|---|---|
| `x86_64-unknown-linux-gnu` | ubuntu-latest | `airlinkd-linux-x86_64.tar.gz` |
| `aarch64-unknown-linux-gnu` | ubuntu-latest (cross) | `airlinkd-linux-aarch64.tar.gz` |
| `x86_64-pc-windows-msvc` | windows-latest | `airlinkd-windows-x86_64.zip` (`.exe`) |
| `x86_64-apple-darwin` | macos-13 | `airlinkd-macos-x86_64.tar.gz` |
| `aarch64-apple-darwin` | macos-14 | `airlinkd-macos-aarch64.tar.gz` |

Each build is cached with `Swatinem/rust-cache`, packaged, uploaded as a
workflow artifact, then attached to the GitHub Release together with a
`SHA256SUMS` file.

Release flow:

```bash
git tag v2.0.0
git push origin v2.0.0
```

> The workflow assumes `daemon-v2` is the repository root. If you keep it as a
> subdirectory, add `working-directory: daemon-v2` to the build/package steps
> (or move `.github/workflows/release.yml` to the monorepo root and set the
> working directory accordingly).

---

## Migration notes

- **Config is drop-in.** The existing `.env` works unchanged; `version` is
  only used for the `/` banner if set.
- **Data is drop-in.** Mount the same directory: `volumes/`, `backups/`,
  `storage/install_logs.json`, `storage/systemStats.json` keep their formats.
  Existing server volumes start exactly as they did.
- **Install script cache** now lives in `storage/alc/files/<sha256>`; the old
  `storage/alc.json` + `locations.json` pair is not read (safe to leave).
- **rar/7z extraction** still needs an external tool (`7z`/`7zz`/`unar`); zip,
  tar and tar.gz are fully built in.
- **Docker must be running** for container routes; the daemon boots anyway and
  retries the connection every 5 s instead of exiting.
- **PM2/systemd** are no longer required - run the binary directly. On Linux,
  a systemd unit can simply point `ExecStart` at the binary.

---

## License

MIT - see [`LICENSE`](LICENSE).
