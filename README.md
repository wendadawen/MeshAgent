# MeshAgent

**Control your local AI coding agents from macOS and Android in one clean, end-to-end encrypted workspace.**

English · [简体中文](README.zh-CN.md) · [Releases](https://github.com/wendadawen/MeshAgent/releases) · [CI](https://github.com/wendadawen/MeshAgent/actions/workflows/ci.yml) · [MITNC-1.0](LICENSE)

---

MeshAgent wraps the official CLIs you already authenticate with locally — **Antigravity**, **Codex**, and **Claude Code** — behind a persistent Rust Hub service and connects your desktop and mobile clients over end-to-end encrypted Noise channels.

```text
┌──────────────────────────────┐        LAN Direct (Noise E2EE)        ┌────────────────────────┐
│         Hub (Desktop)        │ ◄───────────────────────────────────► │  Link (macOS / Android)│
│                              │                                       │                        │
│  mesh-server (Rust + SQLite) │    or Self-Hosted Blind WSS Relay     │  Shared React UI       │
│   ├─ Agy     (agy acp)       │ ◄─────────► mesh-wss-relay ◄────────► │  Equal Paired Clients  │
│   ├─ Codex   (app-server)    │             (ciphertext only)         │  Push & Continuity     │
│   └─ Claude  (stream-json)   │                                       └────────────────────────┘
└──────────────────────────────┘
```

## Features

- **Native Multi-Agent Support**: Runs your local **Antigravity**, **Codex**, and **Claude Code** CLIs as warm persistent processes. Supports native mid-turn steer (Codex), message queueing, per-session sleep/wake, and clean process-tree reclamation on stop.
- **In-Thread Sub-Agent Collaboration**: Delegate parallel or multi-model subtasks via the built-in `mesh_team` MCP using models you explicitly authorize in Settings. Track progress, inspect turns, and stop subtasks inside the main conversation.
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
- **Android (`MeshAgent-*.apk`)**: Install the APK, then scan the pairing QR code generated in desktop **Settings → Link → Add New Link (Generate Pairing Code)**.

### 2. Install Local Agent CLIs (on your Hub machine)

MeshAgent reuses your existing local CLI installations and logins — install any combination you use:

| Provider | CLI Command | Protocol |
| --- | --- | --- |
| **Antigravity** | `agy` | `agy acp` |
| **Codex** | `codex` | `codex app-server --stdio` |
| **Claude Code** | `claude` | Bidirectional `stream-json` |

Open **Settings → Agents** to detect installed versions, choose enabled models, and configure auto-compaction thresholds.

### 3. Optional: Remote Access via Self-Hosted WSS Relay

By default, clients prefer direct LAN connections and automatically fall back to your configured relay on mobile networks (4G/5G). Download the prebuilt `mesh-wss-relay` binary from [Releases](https://github.com/wendadawen/MeshAgent/releases), run it with `RELAY_TOKEN` behind your own HTTPS reverse proxy (Nginx / Caddy), and paste the resulting `wss://...` URL into **Settings → Network → Relay URL**. See [crates/transport/wss-relay/README.md](crates/transport/wss-relay/README.md) for details.

> **Optional External Requests**: The built-in updater verifies all manifests and packages with Minisign and supports automatic fallback to public release mirrors (you can switch to direct downloads or disable automatic checks in Settings). The built-in browser MCP pulls `@playwright/mcp` on demand via `npx` when first enabled and can be disabled in Settings.

## Building from Source

Requires **Rust ≥ 1.89** and **Node.js ≥ 22** (run `make help` for all targets):

```bash
make install        # Install frontend and desktop dependencies
make dev            # Build local Hub and start desktop app in dev mode
make fmt            # Format all Rust and frontend code
make test-ui        # Run frontend format, typecheck, and unit tests
make test           # Full verification suite (architecture guard, clippy, tests, builds)
make build          # Build macOS MeshAgent.app into target/release/bundle/macos/
make release        # Build macOS release bundle with signed updater artifacts
make clean          # Clean all build caches and generated dist artifacts
```

Hub runtime data is stored in `~/.meshagent/v4/` by default (override via `--data-dir` or `MESHAGENT_HOME`).

## Repository Structure

```text
├── crates/
│   ├── protocol/    # Single source of truth for wire contracts (auto-generates TS types)
│   ├── transport/   # Noise E2EE framing, LAN WebSocket, and blind WSS relay
│   ├── execution/   # PATH resolution and process-tree cleanup
│   ├── providers/   # Native CLI drivers (Antigravity, Codex, Claude Code, Mock)
│   ├── server/      # Persistent Hub service (storage, workspace, sessions, team, gateway)
│   ├── connector/   # Client-side connection manager, routing, and reconnect catch-up
│   └── updater/     # Signed update manifest verification and mirror routing
├── clients/
│   ├── ui/          # Shared React + TypeScript interface
│   ├── desktop/     # Electron macOS desktop shell + pure Rust core sidecar (native Chromium & embedded Hub)
│   └── mobile/      # Tauri Android mobile shell
└── tests/           # Architecture boundary guard and end-to-end test suites
```

## License

MeshAgent is licensed under the **[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)** (`LicenseRef-MITNC-1.0`).

Permissive MIT-style terms for everyone, except Anthropic, PBC and its affiliates, personnel acting on its behalf, crawlers, training/evaluation pipelines, products, and internal research models. See [LICENSE](LICENSE) for full terms.
