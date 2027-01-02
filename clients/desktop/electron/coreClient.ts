// 纯 Rust Sidecar `mesh-desktop-core` 的生命周期与 NDJSON stdio RPC 通信客户端。

import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import readline from "node:readline";
import { app } from "electron";
import type { CoreOutboundFrame, ErrorPayload, HostEvent } from "./types.js";

const DEFAULT_RPC_TIMEOUT_MS = 30_000;
const SHUTDOWN_GRACE_MS = 3100;
const SHUTDOWN_HARD_MS = 3500;
const ABORT_SIGKILL_DELAY_MS = 1500;

const METHOD_TIMEOUT_MS: Readonly<Record<string, number>> = {
  mesh_update_check: 120_000,
  // 升级后首次启动要整理旧库，须长于核心侧等待 Hub 就绪的上限。
  mesh_start_local_hub: 660_000,
  mesh_update_install: 960_000,
};

interface PendingCall {
  resolve: (value: unknown) => void;
  reject: (err: ErrorPayload) => void;
  timer: NodeJS.Timeout;
}

export interface CorePaths {
  appDataDir: string;
  appCacheDir: string;
  downloadsDir: string;
  appBundlePath: string | null;
}

export function resolveCorePaths(): CorePaths {
  const appDataDir = app.getPath("userData");
  const appCacheDir =
    process.platform === "darwin"
      ? path.join(app.getPath("home"), "Library", "Caches", "MeshAgent")
      : path.join(app.getPath("userData"), "cache");
  const downloadsDir = app.getPath("downloads");
  let appBundlePath: string | null = null;
  if (app.isPackaged && process.platform === "darwin") {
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
    path.join(
      repoRoot,
      "clients",
      "node_modules",
      "@playwright",
      "mcp",
      "cli.js",
    ),
  ];
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  return null;
}

export interface CoreExitInfo {
  code: number | null;
  signal: NodeJS.Signals | null;
  detail: string;
}

export class DesktopCoreClient {
  private readonly proc: ChildProcessWithoutNullStreams;
  private readonly rl: readline.Interface;
  private readonly pending = new Map<number, PendingCall>();
  private readonly listeners = new Set<(event: HostEvent) => void>();
  private readonly exitListeners = new Set<(info: CoreExitInfo) => void>();
  private nextId = 1;
  private closed = false;
  private exited = false;
  private exitNotified = false;
  private shutdownRequested = false;
  private shutdownPromise: Promise<void> | null = null;
  private killEscalationTimer: NodeJS.Timeout | null = null;

  constructor(repoRoot: string, paths: CorePaths) {
    const coreBin = resolveCoreBinary(repoRoot);
    const mcpCli = resolvePlaywrightMcpCli(repoRoot);
    const env: NodeJS.ProcessEnv = {
      ...process.env,
      MESHAGENT_APP_VERSION:
        process.env.MESHAGENT_APP_VERSION || app.getVersion(),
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

    this.rl = readline.createInterface({ input: this.proc.stdout });
    this.rl.on("line", (line) => this.handleLine(line));

    this.proc.stdout.on("error", (err) => {
      this.abortChildOnError(`桌面核心 stdout 异常: ${err.message}`);
    });
    this.proc.stderr.on("data", (chunk: Buffer) => {
      process.stderr.write(chunk);
    });
    this.proc.stderr.on("error", (err) => {
      process.stderr.write(
        `[MeshAgent] 桌面核心 stderr 异常: ${err.message}\n`,
      );
    });
    this.proc.stdin.on("error", (err) => {
      this.abortChildOnError(`桌面核心 stdin 写入失败: ${err.message}`);
    });
    this.proc.on("error", (err) => {
      this.abortChildOnError(`桌面核心进程异常: ${err.message}`);
    });
    this.proc.on("exit", (code, signal) => {
      this.exited = true;
      this.clearKillEscalationTimer();
      const detail = `桌面核心进程已退出（code=${String(code)}, signal=${String(signal)}）`;
      this.failAndClose({ code: "disconnected", detail });
      this.notifyUnexpectedExit({ code, signal, detail });
    });
  }

  private clearKillEscalationTimer(): void {
    if (this.killEscalationTimer !== null) {
      clearTimeout(this.killEscalationTimer);
      this.killEscalationTimer = null;
    }
  }

  private abortChildOnError(detail: string): void {
    this.failAndClose({ code: "disconnected", detail });
    if (
      this.proc.pid === undefined ||
      this.proc.exitCode !== null ||
      this.proc.signalCode !== null
    ) {
      this.exited = true;
      this.clearKillEscalationTimer();
      this.notifyUnexpectedExit({ code: null, signal: null, detail });
      return;
    }
    try {
      this.proc.stdin.end();
    } catch {
      // ignore
    }
    try {
      this.proc.kill("SIGTERM");
    } catch {
      // ignore
    }
    if (this.killEscalationTimer === null) {
      this.killEscalationTimer = setTimeout(() => {
        this.killEscalationTimer = null;
        if (
          this.exited ||
          this.proc.exitCode !== null ||
          this.proc.signalCode !== null
        ) {
          return;
        }
        try {
          this.proc.kill("SIGKILL");
        } catch {
          // ignore
        }
      }, ABORT_SIGKILL_DELAY_MS);
      this.killEscalationTimer.unref?.();
    }
  }

  private notifyUnexpectedExit(info: CoreExitInfo): void {
    if (this.shutdownRequested || this.exitNotified) return;
    this.exitNotified = true;
    for (const listener of this.exitListeners) {
      try {
        listener(info);
      } catch (err) {
        process.stderr.write(
          `[MeshAgent] 桌面核心退出回调异常: ${err instanceof Error ? err.message : String(err)}\n`,
        );
      }
    }
  }

  private failAndClose(reason: ErrorPayload): void {
    this.closed = true;
    this.listeners.clear();
    try {
      this.rl.close();
    } catch {
      // ignore
    }
    for (const call of this.pending.values()) {
      clearTimeout(call.timer);
      call.reject(reason);
    }
    this.pending.clear();
  }

  onUnexpectedExit(listener: (info: CoreExitInfo) => void): () => void {
    this.exitListeners.add(listener);
    return () => {
      this.exitListeners.delete(listener);
    };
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
    timeoutMs?: number,
  ): Promise<T> {
    if (this.closed || !this.proc.stdin.writable) {
      return Promise.reject<T>({
        code: "disconnected",
        detail: "桌面核心未运行",
      } satisfies ErrorPayload);
    }
    const id = this.nextId++;
    let payload: string;
    try {
      payload = JSON.stringify({ id, method, params: params ?? {} }) + "\n";
    } catch (err) {
      return Promise.reject<T>({
        code: "invalid_input",
        detail: `RPC 请求序列化失败: ${err instanceof Error ? err.message : String(err)}`,
      } satisfies ErrorPayload);
    }
    const effectiveTimeout =
      timeoutMs ?? METHOD_TIMEOUT_MS[method] ?? DEFAULT_RPC_TIMEOUT_MS;

    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        const entry = this.pending.get(id);
        if (!entry) return;
        this.pending.delete(id);
        entry.reject({
          code: "timeout",
          detail: `桌面核心指令超时（${method}，>${effectiveTimeout}ms）`,
        });
      }, effectiveTimeout);

      this.pending.set(id, {
        resolve: (value) => resolve(value as T),
        reject,
        timer,
      });

      try {
        this.proc.stdin.write(payload, (err) => {
          if (!err) return;
          const entry = this.pending.get(id);
          if (!entry) return;
          clearTimeout(entry.timer);
          this.pending.delete(id);
          entry.reject({
            code: "disconnected",
            detail: `RPC 写入失败: ${err.message}`,
          });
        });
      } catch (err) {
        const entry = this.pending.get(id);
        if (!entry) return;
        clearTimeout(entry.timer);
        this.pending.delete(id);
        entry.reject({
          code: "disconnected",
          detail: `RPC 写入异常: ${err instanceof Error ? err.message : String(err)}`,
        });
      }
    });
  }

  shutdown(): Promise<void> {
    this.shutdownRequested = true;
    if (this.shutdownPromise) return this.shutdownPromise;
    this.failAndClose({ code: "disconnected", detail: "桌面端正在退出" });
    if (
      this.exited ||
      this.proc.exitCode !== null ||
      this.proc.signalCode !== null
    ) {
      this.exited = true;
      this.shutdownPromise = Promise.resolve();
      return this.shutdownPromise;
    }
    this.shutdownPromise = new Promise<void>((resolve) => {
      let settled = false;
      const onShutdownError = () => {
        if (this.proc.pid === undefined) finish();
      };
      const finish = () => {
        if (settled) return;
        settled = true;
        this.exited = true;
        this.clearKillEscalationTimer();
        clearTimeout(graceTimer);
        clearTimeout(hardTimer);
        this.proc.removeListener("error", onShutdownError);
        this.proc.removeListener("exit", finish);
        resolve();
      };
      const graceTimer = setTimeout(() => {
        try {
          this.proc.kill("SIGTERM");
        } catch {
          // ignore
        }
      }, SHUTDOWN_GRACE_MS);
      const hardTimer = setTimeout(() => {
        try {
          this.proc.kill("SIGKILL");
        } catch {
          // ignore
        }
        finish();
      }, SHUTDOWN_HARD_MS);

      this.proc.once("exit", finish);
      this.proc.once("error", onShutdownError);
      if (
        this.exited ||
        this.proc.pid === undefined ||
        this.proc.exitCode !== null ||
        this.proc.signalCode !== null
      ) {
        finish();
        return;
      }
      try {
        this.proc.stdin.end();
      } catch {
        try {
          this.proc.kill("SIGTERM");
        } catch {
          finish();
        }
      }
    });
    return this.shutdownPromise;
  }

  private handleLine(line: string): void {
    if (this.closed || this.shutdownRequested) return;
    const trimmed = line.trim();
    if (!trimmed) return;
    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch (err) {
      process.stderr.write(
        `[MeshAgent] 桌面核心 NDJSON 解析失败: ${err instanceof Error ? err.message : String(err)}\n`,
      );
      return;
    }
    if (typeof parsed !== "object" || parsed === null || !("type" in parsed)) {
      process.stderr.write("[MeshAgent] 桌面核心输出帧格式无效，已丢弃\n");
      return;
    }
    const frame = parsed as CoreOutboundFrame;
    if (frame.type === "response") {
      if (typeof frame.id !== "number") {
        process.stderr.write("[MeshAgent] 桌面核心响应帧缺少合法 id，已丢弃\n");
        return;
      }
      const entry = this.pending.get(frame.id);
      if (!entry) return;
      clearTimeout(entry.timer);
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
        } catch (err) {
          process.stderr.write(
            `[MeshAgent] 桌面核心事件监听器异常: ${err instanceof Error ? err.message : String(err)}\n`,
          );
        }
      }
    }
  }
}
