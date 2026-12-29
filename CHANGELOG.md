# Changelog

This project follows [semantic versioning](https://semver.org). The newest version is on top. The [changelog of the panel](https://github.com/airlinklabs/panel/blob/main/CHANGELOG.md) describes what changes for people who use Airlink.

## [Unreleased]

- **Storage for servers and backups:** other disks can keep the files of servers and their local backups. Servers move between disks with all their files, permissions and times. If a disk is missing, its servers wait for it instead of starting empty
- **Disks for virtual machines:** the node reports every disk and what it is used for. Free space in LVM, also in thin pools as on Proxmox, can become a storage. It gets a new volume, existing ones stay untouched
- **Tunnels for nodes:** servers and private machines can use the line of another node or a WireGuard server. Nothing falls back to the line of the node
- **Machines only through tunnels:** optional, traffic of machines never leaves over the line of the node
- **WireGuard installs itself:** the node installs WireGuard as soon as the first tunnel needs it, also on kernels without the module

## [3.0.0-beta.1]

- **Airlink v3:** the daemon now has a repository of its own
