// 开发模式启动脚本：并行拉起 Vite 前端开发服务器与 Electron 桌面壳（直连本地编译的 mesh-desktop-core 与 mesh-server）。

import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { readWorkspaceVersionFromToml } from "./pack-mac.mjs";
import { isEntrypointModule } from "./sign-mac.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const DESKTOP_DIR = path.resolve(__dirname, "..");
const ROOT_DIR = path.resolve(DESKTOP_DIR, "..", "..");
const DEV_URL = new URL("http://127.0.0.1:1420");

export function viteArgs(url = DEV_URL) {
  return [
    "--prefix",
    path.join(ROOT_DIR, "clients", "ui"),
    "run",
    "dev",
    "--",
    "--host",
    url.hostname,
    "--port",
    url.port,
  ];
}
const IS_WIN = process.platform === "win32";

function readWorkspaceVersion() {
  const toml = fs.readFileSync(path.join(ROOT_DIR, "Cargo.toml"), "utf8");
  return readWorkspaceVersionFromToml(toml) ?? "0.1.0";
}

export function waitHttpReady(
  url,
  timeoutMs = 30_000,
  getEarlyFailure = () => null,
) {
  const deadline = Date.now() + timeoutMs;
  return new Promise((resolve, reject) => {
    let settled = false;
    let retryTimer = null;
    const finish = (err) => {
      if (settled) return;
      settled = true;
      if (retryTimer !== null) clearTimeout(retryTimer);
      if (err) reject(err);
      else resolve();
    };
    const attempt = () => {
      if (settled) return;
      const earlyErr = getEarlyFailure();
      if (earlyErr) {
        finish(new Error(earlyErr));
        return;
      }
      const req = http.get(url, (res) => {
        res.resume();
        const error = getEarlyFailure();
        if (error) finish(new Error(error));
        else if (res.statusCode !== 200)
          finish(new Error(`开发服务器返回 HTTP ${res.statusCode}`));
        else finish(null);
      });
      req.setTimeout(2000, () => {
        req.destroy(new Error("timeout"));
      });
      req.on("error", () => {
        const exitErr = getEarlyFailure();
        if (exitErr) {
          finish(new Error(exitErr));
          return;
        }
        if (Date.now() >= deadline) {
          finish(new Error(`等待开发服务器就绪超时: ${url}`));
          return;
        }
        retryTimer = setTimeout(attempt, 200);
      });
    };
    attempt();
  });
}

function resolveElectronBin() {
  const name = IS_WIN ? "electron.cmd" : "electron";
  const candidates = [
    path.join(ROOT_DIR, "clients", "node_modules", ".bin", name),
    path.join(DESKTOP_DIR, "node_modules", ".bin", name),
  ];
  for (const bin of candidates) {
    if (fs.existsSync(bin)) return bin;
  }
  throw new Error("未找到 electron 可执行文件，请先运行 make install");
}

function terminateChildTree(child) {
  if (!child || child.exitCode !== null || child.killed) return;
  if (IS_WIN && child.pid) {
    try {
      const killer = spawn(
        "taskkill",
        ["/pid", String(child.pid), "/T", "/F"],
        {
          stdio: "ignore",
        },
      );
      killer.unref();
      return;
    } catch {
      // 回退常规 kill
    }
  }
  try {
    child.kill("SIGTERM");
  } catch {
    // ignore
  }
}

async function main() {
  const version = process.env.MESHAGENT_APP_VERSION || readWorkspaceVersion();
  const buildProc = spawn("npm", ["run", "build:electron"], {
    cwd: DESKTOP_DIR,
    stdio: "inherit",
    shell: IS_WIN,
  });
  const buildCode = await new Promise((resolve, reject) => {
    buildProc.once("error", reject);
    buildProc.once("exit", resolve);
  });
  if (buildCode !== 0) process.exit(buildCode ?? 1);

  const vite = spawn("npm", viteArgs(), {
    cwd: ROOT_DIR,
    stdio: "inherit",
    shell: IS_WIN,
  });

  let viteEarlyFailure = null;
  let cleaned = false;
  let appProc = null;
  const cleanup = () => {
    if (cleaned) return;
    cleaned = true;
    terminateChildTree(appProc);
    terminateChildTree(vite);
  };
  const onSignal = (sig) => {
    cleanup();
    process.exit(sig === "SIGINT" ? 130 : 143);
  };
  process.on("SIGINT", onSignal);
  process.on("SIGTERM", onSignal);

  vite.once("error", (err) => {
    viteEarlyFailure = `Vite 开发服务器启动失败: ${err.message}`;
  });
  vite.once("exit", (code, signal) => {
    if (!cleaned) {
      viteEarlyFailure = `Vite 开发服务器已提前退出（code=${String(code)}, signal=${String(signal)}）`;
    }
  });

  try {
    await waitHttpReady(DEV_URL, 30_000, () => viteEarlyFailure);

    const electronBin = resolveElectronBin();
    appProc = spawn(electronBin, ["."], {
      cwd: DESKTOP_DIR,
      stdio: "inherit",
      shell: IS_WIN,
      env: {
        ...process.env,
        MESH_DEV_URL: DEV_URL.href,
        MESHAGENT_APP_VERSION: version,
      },
    });
    const code = await new Promise((resolve, reject) => {
      appProc.once("error", reject);
      appProc.once("exit", resolve);
    });
    cleanup();
    process.exit(code ?? 0);
  } finally {
    process.off("SIGINT", onSignal);
    process.off("SIGTERM", onSignal);
    cleanup();
  }
}

if (isEntrypointModule(import.meta.url))
  main().catch((err) => {
    console.error(err instanceof Error ? err.message : String(err));
    process.exit(1);
  });
