# LocalSync

[简体中文](README.md) | **English**

LocalSync is a LAN peer-to-peer file synchronization application for Windows desktop, Debian desktop, and Android. Devices on the same Wi-Fi / hotspot connect directly and sync in a fully peer-to-peer, pull-based model, without accounts or cloud services.

## Interface

![Local page](doc/assets/readme-local.png)

### Devices

Lists paired devices and their online status. Click "Add Device" to discover nearby devices and complete short-code pairing. Open a device to browse its shared directories, preview differences, resolve conflicts, and run synchronization.

### Local

Shows device identity, key protection, and device renaming, and provides global sync filtering and "My Directories" management (add, share, edit, and remove). Share scope and ignore rules are managed from directory or peer-directory entries.

### Trash

Summarizes overwritten, deleted, and conflict-archived previous versions by directory. Supports search, filtering, paging, restore, and permanent deletion; expired entries are cleaned up automatically when opening the page or running a sync.

## Features

- **Automatic discovery and direct connection**: mDNS primary with UDP broadcast fallback; after discovery, connections use QUIC + TLS 1.3 mutual authentication.
- **Pair once, then no interruptions**: both sides verify a short code for the initial pairing; device identity is bound to an Ed25519 key.
- **Directory mapping**: peer shared directories can be mapped to local directories, with share-scope exclusions, global name filters, and per-relation ignore rules.
- **Two sync modes**: the default loose mode only adds and updates; strict mode treats the peer as the sole source of truth and moves deleted items to the local trash first.
- **Preview, stop, and recover**: preview differences and the pending delete list before execution; resolve conflicts item by item; recover overwrites and deletions from the trash; keep temporary prefixes for resume after disconnects.

Functional semantics, platform constraints, and execution rules are documented in `doc/Design.md`, `doc/StateMachine.md`, and `doc/Protocol.md` respectively.

## Quick Start

- Installation, first pairing, directory sharing, sync, trash, and troubleshooting: see [`doc/UserGuide.md`](doc/UserGuide.md).
- Build, packaging, gate checks, dependency rationale, and Android build environment: see [`doc/Dev.md`](doc/Dev.md).
- Repository layering, module responsibilities, and data ownership: see [`AGENTS.md`](AGENTS.md).
- Milestones, acceptance results, decisions, and risks: see [`doc/Roadmap.md`](doc/Roadmap.md).
- Version history and notable changes: see [`CHANGELOG.md`](CHANGELOG.md).

## Documentation

| Document | Contents |
| --- | --- |
| [`doc/Design.md`](doc/Design.md) | Functional semantics, sync modes, role model, and platform constraints |
| [`doc/Protocol.md`](doc/Protocol.md) | Protocol messages, encoding, path encoding, and version negotiation |
| [`doc/StateMachine.md`](doc/StateMachine.md) | Difference classification, action matrix, conflict outcomes, and session state machine |
| [`doc/Database.md`](doc/Database.md) | SQLite schema, transaction boundaries, and migration rules |
| [`doc/UI.md`](doc/UI.md) | UI structure and interaction contract |
| [`doc/Testing.md`](doc/Testing.md) | Test infrastructure, fixtures, and fault injection |
| [`doc/Dev.md`](doc/Dev.md) | Build methods, gate commands, dependency rationale, and environment limits |
| [`doc/Roadmap.md`](doc/Roadmap.md) | Milestone status, acceptance results, decisions, and risks |
| [`doc/UserGuide.md`](doc/UserGuide.md) | Installation, usage, and troubleshooting |
| [`doc/Compliance.md`](doc/Compliance.md) | License compliance policy and distribution obligations |
| [`CHANGELOG.md`](CHANGELOG.md) | Version history and notable changes |

## License

LocalSync is released under the GNU General Public License v3.0 (`GPL-3.0-only`). See [`LICENSE`](LICENSE) for the full license text, [`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md) for third-party notices, and [`doc/Compliance.md`](doc/Compliance.md) for distribution obligations.
