# MeshAgent

<p align="center">
  <strong>Control your local AI coding agents from macOS and Android in one clean, end-to-end encrypted workspace.</strong>
</p>

<p align="center">
  <a href="https://github.com/wendadawen/MeshAgent/releases"><img src="https://img.shields.io/github/v/release/wendadawen/MeshAgent?style=flat-square" alt="Latest Release" /></a>
  <a href="https://github.com/wendadawen/MeshAgent/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/wendadawen/MeshAgent/ci.yml?branch=main&style=flat-square&label=CI" alt="CI Status" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-PolyForm%20Noncommercial%201.0.0-blue?style=flat-square" alt="License" /></a>
</p>

<p align="center">
  English · <a href="README.zh-CN.md">简体中文</a>
</p>

---

MeshAgent wraps the official CLIs you already authenticate with locally — **Cursor**, **Antigravity**, **Codex**, and **Claude Code** — behind a persistent Rust Hub service and connects your desktop and mobile clients over end-to-end encrypted Noise channels.

```text
┌──────────────────────────────┐        LAN Direct (Noise E2EE)        ┌────────────────────────┐
│         Hub (Desktop)        │ ◄───────────────────────────────────► │  Link (macOS / Android)│
│                              │                                       │                        │
│  mesh-server (Rust + SQLite) │    or Self-Hosted Blind WSS Relay     │  Shared React UI       │
│   ├─ Cursor  (agent acp)     │ ◄─────────► mesh-wss-relay ◄────────► │  Equal Paired Clients  │
│   ├─ Agy     (agy acp)       │             (ciphertext only)         │  Push & Continuity     │
│   ├─ Codex   (app-server)    │                                       └────────────────────────┘
│   └─ Claude  (stream-json)   │
└──────────────────────────────┘
```

## Features

- **Native Multi-Agent Support**: Runs your local **Cursor**, **Antigravity**, **Codex**, and **Claude Code** CLIs as warm persistent processes. Supports native mid-turn steer (Codex), message queueing, per-session sleep/wake, and clean process-tree reclamation on stop.
- **In-Thread Sub-Agent Collaboration**: Delegate parallel or multi-model subtasks via the built-in `mesh_team` MCP using models you explicitly authorize in Settings. Track progress, inspect turns, and stop individual or all subtasks inside the main conversation.
- **Desktop & Mobile Continuity**: Pair multiple macOS and Android devices via one-time QR/pairing codes. Every paired Link is equal; sessions, read state, queues, approvals, and questions stay synchronized while unsent drafts stay local per device.
- **Integrated Workspace**:
  - **Files**: Unified filename & content search, virtualized large-file preview with on-demand syntax highlighting, downloads, and read-only interactive HTML/Canvas previews.
  - **Git**: Read-only branches, commit graph, status, and diffs.
  - **Tasks**: Persistent background shell commands, logs, session process tree, and durable timers via `mesh_bg` MCP.
  - **Web**: Live view and interactive control of agent-driven Chrome tabs isolated per session via CDP.
- **End-to-End Encrypted Networking**: Direct LAN connections and optional self-hosted blind WSS relay (`mesh-wss-relay`) both use Noise encryption with Hub public-key pinning.
- **Built-In Performance & Quota Visibility**: Provider quotas, context window usage and charts, auto-compaction thresholds, TTFT, and per-turn token throughput.

## Quick Start

### 1. Install Clients

Download the latest binaries from [GitHub Releases](https://github.com/wendadawen/MeshAgent/releases):

- **macOS (`MeshAgent_*.dmg`)**: Drag `MeshAgent.app` to Applications. Launch the app, start the local Hub, and it pairs automatically. Supports signed in-app updates.
- **Android (`MeshAgent_*.apk`)**: Install the APK, then scan the pairing QR code generated in desktop **Settings → Link → Pair New Device**.

### 2. Install Local Agent CLIs (on your Hub machine)

MeshAgent reuses your existing local CLI installations and logins — install any combination you use:

| Provider | CLI Command | Protocol |
| --- | --- | --- |
| **Cursor** | `agent` | `agent acp` |
| **Antigravity** | `agy` | `agy acp` |
| **Codex** | `codex` | `codex app-server --stdio` |
| **Claude Code** | `claude` | Bidirectional `stream-json` |

Open **Settings → Agents** to detect installed versions, choose enabled models, and configure auto-compaction thresholds.

### 3. Optional: Remote Access via Self-Hosted WSS Relay

By default, clients prefer direct LAN connections and automatically fall back to your configured relay on mobile networks (4G/5G). You can deploy the blind relay on any public Linux server with a single command:

```bash
curl -fsSL https://raw.githubusercontent.com/wendadawen/MeshAgent/main/scripts/deploy-wss-relay.sh -o deploy-wss-relay.sh
sudo DOMAIN=relay.example.com bash deploy-wss-relay.sh
```

Paste the generated `wss://...` URL into **Settings → Network → Remote Relay URL**. See [crates/transport/wss-relay/README.md](crates/transport/wss-relay/README.md) for details.

## Building from Source

Requires **Rust ≥ 1.88** and **Node.js ≥ 22**:

```bash
make install        # Install frontend and desktop dependencies
make dev            # Build local Hub and start desktop app in dev mode
make fmt            # Format all Rust and frontend code
make test-ui        # Run frontend format, typecheck, and unit tests
make test-hub       # Run Hub E2E tests (mock driver)
make test-sessions  # Run session lifecycle & isolation E2E tests
make test           # Full verification suite (architecture guard, clippy, tests, builds)
make build          # Build macOS MeshAgent.app into target/release/bundle/macos/
```

Hub runtime data is stored in `~/.meshagent/v4/` by default (override via `--data-dir` or `MESHAGENT_HOME`).

## Repository Structure

```text
├── crates/
│   ├── protocol/    # Single source of truth for wire contracts (auto-generates TS types)
│   ├── transport/   # Noise E2EE framing, LAN WebSocket, and blind WSS relay
│   ├── execution/   # Process boundaries, PATH resolution, and process-tree cleanup
│   ├── providers/   # Native CLI drivers (Cursor, Antigravity, Codex, Claude Code, Mock)
│   ├── server/      # Persistent Hub service (storage, workspace, sessions, team, gateway)
│   ├── connector/   # Client-side connection manager, routing, and reconnect catch-up
│   └── updater/     # Signed update manifest verification and mirror routing
├── clients/
│   ├── ui/          # Shared React + TypeScript interface
│   ├── desktop/     # Tauri macOS desktop shell (with embedded Hub launcher)
│   └── mobile/      # Tauri Android mobile shell
├── scripts/         # Relay deployment and update manifest helpers
└── tests/           # Architecture boundary guard and end-to-end test suites
```

## License

MeshAgent is licensed under the **[PolyForm Noncommercial License 1.0.0](LICENSE)**.

Free for personal, educational, and noncommercial use. Commercial use is not permitted under this license.
