# Airlink v3 daemon

The daemon of [Airlink](https://github.com/airlinklabs/panel), written in Rust. It runs on every node, connects to the panel by itself and looks after servers, websites and, experimental, virtual machines there.

- Servers and websites as Docker containers that keep running while the daemon restarts or updates
- Files, SFTP, backups in the restic format, Git, console and statistics
- KVM machines with cloud-init, own addresses, WireGuard and clusters (experimental)
- One static program. `unsafe` code is forbidden

## Install

The installer of the panel also installs the daemon, updates it and sets it up as a service. Open **Administration → Nodes → Add node** in your panel and run the command it shows on the new machine. See the [guide for nodes](https://airlinklabs.github.io/panel/nodes/).

Supported are Ubuntu 24.04 and 26.04 and Debian 12 and 13 with Docker 25 or newer.

## Work on it

`rustup` reads the right version of Rust from this repository. With a panel running on `http://localhost:8080` ([how to](https://airlinklabs.github.io/panel/contributing/)):

```bash
cargo build
sudo -E cargo run -- enroll --panel http://localhost:8080 --token TOKEN
sudo -E cargo run -- run
```

Before you send a change:

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

The tests with a real panel, two nodes and real containers are in the repository of the panel. Put both repositories next to each other, as `panel` and `daemon`, build this one and run `tests/stack.sh` there.

| Folder            |                                                         |
| :---------------- | :------------------------------------------------------ |
| `crates/airlinkd` | The daemon                                              |
| `crates/fs`       | Safe access to files of servers                         |
| `crates/conf`     | Reads and changes config files                          |
| `crates/proto`    | Rust code for the messages between panel and daemon     |
| `proto`           | These messages. The panel has a copy that must be equal |
| `deploy`          | Build script and start of the container                 |

After a change in `proto`, copy `proto/airlink` to the panel and run `pnpm gen:proto` there. The installer, the systemd service, the [architecture](https://github.com/airlinklabs/panel/blob/main/docs/ARCHITECTURE.md) and the [threat model](https://github.com/airlinklabs/panel/blob/main/docs/THREAT_MODEL.md) are in the repository of the panel.

Releases are made in the panel. They need a tag with the same version here first, for example `v3.0.0`.

Report security problems [privately](https://github.com/airlinklabs/daemon/security), not as an issue. Licence: [MIT](LICENSE).
