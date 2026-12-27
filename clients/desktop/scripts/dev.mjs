// 开发模式启动脚本：并行拉起 Vite 前端开发服务器与 Electron 桌面壳（直连本地编译的 mesh-desktop-core 与 mesh-server）。

import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const DESKTOP_DIR = path.resolve(__dirname, "..");
const ROOT_DIR = path.resolve(DESKTOP_DIR, "..", "..");
const DEV_URL = "http://127.0.0.1:1420";

function readWorkspaceVersion() {
  const toml = fs.readFileSync(path.join(ROOT_DIR, "Cargo.toml"), "utf8");
  const match = toml.match(
    /\[workspace\.metadata\.meshagent\][\s\S]*?^\s*version\s*=\s*"([^"]+)"/m,
  );
  return match?.[1] ?? "0.1.0";
}

function waitHttpReady(url, timeoutMs = 30_000) {
  const deadline = Date.now() + timeoutMs;
  return new Promise((resolve, reject) => {
    const attempt = () => {
      const req = http.get(url, (res) => {
        res.resume();
        resolve();
      });
      req.on("error", () => {
        if (Date.now() >= deadline) {
          reject(new Error(`等待开发服务器就绪超时: ${url}`));
          return;
        }
        setTimeout(attempt, 200);
      });
    };
    attempt();
  });
}

function resolveElectronBin() {
  const name = process.platform === "win32" ? "electron.cmd" : "electron";
  const candidates = [
    path.join(ROOT_DIR, "clients", "node_modules", ".bin", name),
    path.join(DESKTOP_DIR, "node_modules", ".bin", name),
  ];
  for (const bin of candidates) {
    if (fs.existsSync(bin)) return bin;
  }
  throw new Error("未找到 electron 可执行文件，请先运行 make install");
}

async function main() {
  const version = process.env.MESHAGENT_APP_VERSION || readWorkspaceVersion();
  const buildProc = spawn("npm", ["run", "build:electron"], {
    cwd: DESKTOP_DIR,
    stdio: "inherit",
  });
  const buildCode = await new Promise((resolve) => buildProc.on("exit", resolve));
  if (buildCode !== 0) process.exit(buildCode ?? 1);

  const vite = spawn("npm", ["--prefix", path.join(ROOT_DIR, "clients", "ui"), "run", "dev"], {
    cwd: ROOT_DIR,
    stdio: "inherit",
  });
  const cleanup = () => {
    try {
      vite.kill("SIGTERM");
    } catch {
      // ignore
    }
  };
  process.on("SIGINT", cleanup);
  process.on("SIGTERM", cleanup);

  await waitHttpReady(DEV_URL);

  const electronBin = resolveElectronBin();
  const appProc = spawn(electronBin, ["."], {
    cwd: DESKTOP_DIR,
    stdio: "inherit",
    env: {
      ...process.env,
      MESH_DEV_URL: DEV_URL,
      MESHAGENT_APP_VERSION: version,
    },
  });
  const code = await new Promise((resolve) => appProc.on("exit", resolve));
  cleanup();
  process.exit(code ?? 0);
}

main().catch((err) => {
  console.error(err instanceof Error ? err.message : String(err));
  process.exit(1);
});
