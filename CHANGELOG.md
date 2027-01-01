# Changelog

This project follows [semantic versioning](https://semver.org). The newest version is on top. The [changelog of the panel](https://github.com/airlinklabs/panel/blob/main/CHANGELOG.md) describes what changes for people who use Airlink.

## [Unreleased]

- **Undo for the assistant:** the files of a server go back to an earlier state. Only what differs is written, newer files are removed, and worlds, player data and databases stay untouched
- **Storage for servers and backups:** other disks can keep the files of servers and their local backups. Servers move between disks with all their files, permissions and times. If a disk is missing, its servers wait for it instead of starting empty
- **Traffic:** the node counts what servers and virtual machines send and receive, also across restarts, and can switch their network off when the panel says that a limit is reached. Virtual machines report their speed instead of a sum
- **Upload speed:** a limit now reaches the speed that is set. Before, large packets were dropped and only a part of it was left, about a fifth at 100 Mbit/s
- **Disks for virtual machines:** the node reports every disk and what it is used for. Free space in LVM, also in thin pools as on Proxmox, can become a storage. It gets a new volume, existing ones stay untouched
- **Tunnels for nodes:** servers and private machines can use the line of another node or a WireGuard server. Nothing falls back to the line of the node
- **Machines only through tunnels:** optional, traffic of machines never leaves over the line of the node
- **Fixed:** a server whose IP address is missing on the node is no longer opened on all addresses. Only nodes that use the line of another one do that
- **WireGuard installs itself:** the node installs WireGuard as soon as the first tunnel needs it, also on kernels without the module

## [3.0.0-beta.1]

- **Airlink v3:** the daemon now has a repository of its own
