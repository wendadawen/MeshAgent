// 纯 Rust Sidecar `mesh-desktop-core` 的生命周期与 NDJSON stdio RPC 通信客户端。

import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import readline from "node:readline";
import { app } from "electron";
import type { CoreOutboundFrame, ErrorPayload, HostEvent } from "./types.js";

interface PendingCall {
  resolve: (value: unknown) => void;
  reject: (err: ErrorPayload) => void;
}

export interface CorePaths {
  appDataDir: string;
  appCacheDir: string;
  downloadsDir: string;
  appBundlePath: string | null;
}

export function resolveCorePaths(): CorePaths {
  const appDataDir = path.join(app.getPath("appData"), "dev.meshagent.desktop");
  const appCacheDir =
    process.platform === "darwin"
      ? path.join(app.getPath("home"), "Library", "Caches", "dev.meshagent.desktop")
      : path.join(app.getPath("userData"), "cache");
  const downloadsDir = app.getPath("downloads");
  let appBundlePath: string | null = null;
  if (app.isPackaged && process.platform === "darwin") {
    // .../MeshAgent.app/Contents/MacOS/MeshAgent -> .../MeshAgent.app
    const contentsDir = path.dirname(path.dirname(process.execPath));
    const candidate = path.dirname(contentsDir);
    if (candidate.endsWith(".app")) {
      appBundlePath = candidate;
    }
  }
  return { appDataDir, appCacheDir, downloadsDir, appBundlePath };
}

function binaryName(base: string): string {
  return process.platform === "win32" ? `${base}.exe` : base;
}

function resolveCoreBinary(repoRoot: string): string {
  const name = binaryName("mesh-desktop-core");
  const candidates: string[] = [];
  if (process.env.MESHAGENT_DESKTOP_CORE_BIN) {
    candidates.push(process.env.MESHAGENT_DESKTOP_CORE_BIN);
  }
  if (app.isPackaged) {
    candidates.push(path.join(process.resourcesPath, "bin", name));
  }
  if (process.env.CARGO_TARGET_DIR) {
    candidates.push(path.join(process.env.CARGO_TARGET_DIR, "debug", name));
    candidates.push(path.join(process.env.CARGO_TARGET_DIR, "release", name));
  }
  candidates.push(path.join(repoRoot, "target", "debug", name));
  candidates.push(path.join(repoRoot, "target", "release", name));

  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  throw new Error(`未找到 ${name}，请先运行 cargo build -p mesh-desktop-core`);
}

function resolvePlaywrightMcpCli(repoRoot: string): string | null {
  const candidates = [
    path.join(app.getAppPath(), "node_modules", "@playwright", "mcp", "cli.js"),
    path.join(repoRoot, "clients", "node_modules", "@playwright", "mcp", "cli.js"),
  ];
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  return null;
}

export class DesktopCoreClient {
  private readonly proc: ChildProcessWithoutNullStreams;
  private readonly pending = new Map<number, PendingCall>();
  private readonly listeners = new Set<(event: HostEvent) => void>();
  private nextId = 1;
  private closed = false;

  constructor(repoRoot: string, paths: CorePaths) {
    const coreBin = resolveCoreBinary(repoRoot);
    const mcpCli = resolvePlaywrightMcpCli(repoRoot);
    const env: NodeJS.ProcessEnv = {
      ...process.env,
      MESHAGENT_APP_VERSION: process.env.MESHAGENT_APP_VERSION || app.getVersion(),
      MESHAGENT_APP_DATA_DIR: paths.appDataDir,
      MESHAGENT_APP_CACHE_DIR: paths.appCacheDir,
      MESHAGENT_DOWNLOADS_DIR: paths.downloadsDir,
      MESHAGENT_NODE_BIN: process.execPath,
      ...(paths.appBundlePath
        ? { MESHAGENT_APP_BUNDLE_PATH: paths.appBundlePath }
        : {}),
      ...(mcpCli ? { MESHAGENT_PLAYWRIGHT_MCP_CLI: mcpCli } : {}),
    };

    this.proc = spawn(coreBin, [], {
      stdio: ["pipe", "pipe", "pipe"],
      env,
    });

    const rl = readline.createInterface({ input: this.proc.stdout });
    rl.on("line", (line) => this.handleLine(line));

    this.proc.stderr.on("data", (chunk: Buffer) => {
      process.stderr.write(chunk);
    });

    this.proc.on("exit", (code, signal) => {
      this.closed = true;
      const reason: ErrorPayload = {
        code: "disconnected",
        detail: `桌面核心进程已退出（code=${String(code)}, signal=${String(signal)}）`,
      };
      for (const call of this.pending.values()) {
        call.reject(reason);
      }
      this.pending.clear();
    });
  }

  onEvent(listener: (event: HostEvent) => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  invoke<T = unknown>(
    method: string,
    params?: Record<string, unknown>,
  ): Promise<T> {
    if (this.closed || !this.proc.stdin.writable) {
      return Promise.reject<T>({
        code: "disconnected",
        detail: "桌面核心未运行",
      } satisfies ErrorPayload);
    }
    const id = this.nextId++;
    const payload = JSON.stringify({ id, method, params: params ?? {} }) + "\n";
    return new Promise<T>((resolve, reject) => {
      this.pending.set(id, {
        resolve: (value) => resolve(value as T),
        reject,
      });
      this.proc.stdin.write(payload, (err) => {
        if (err) {
          this.pending.delete(id);
          reject({ code: "disconnected", detail: err.message });
        }
      });
    });
  }

  async shutdown(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    await new Promise<void>((resolve) => {
      const timer = setTimeout(() => {
        try {
          this.proc.kill("SIGTERM");
        } catch {
          // ignore
        }
        resolve();
      }, 1500);
      this.proc.once("exit", () => {
        clearTimeout(timer);
        resolve();
      });
      try {
        this.proc.stdin.end();
      } catch {
        clearTimeout(timer);
        resolve();
      }
    });
  }

  private handleLine(line: string): void {
    const trimmed = line.trim();
    if (!trimmed) return;
    let frame: CoreOutboundFrame;
    try {
      frame = JSON.parse(trimmed) as CoreOutboundFrame;
    } catch {
      return;
    }
    if (frame.type === "response") {
      const entry = this.pending.get(frame.id);
      if (!entry) return;
      this.pending.delete(frame.id);
      if (frame.ok) {
        entry.resolve(frame.result ?? null);
      } else {
        entry.reject(
          frame.error ?? { code: "unknown", detail: "桌面核心返回未知错误" },
        );
      }
      return;
    }
    if (frame.type === "event") {
      for (const listener of this.listeners) {
        try {
          listener(frame);
        } catch {
          // 单个监听器异常不中断事件循环
        }
      }
    }
  }
}
