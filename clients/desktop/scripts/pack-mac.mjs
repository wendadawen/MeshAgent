// macOS Electron 应用打包与发版产物脚本：
// 输出 target/release/bundle/macos/MeshAgent.app；传 --release 时并行生成 .dmg、.app.tar.gz 与 minisign .sig。

import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import {
  copyRuntimeNodeModules,
  isInsideDir,
  resolvePackageDir,
} from "./pack-mac-deps.mjs";
import {
  isEntrypointModule,
  resolveSigningIdentity,
  signMacApp,
} from "./sign-mac.mjs";

export { copyRuntimeNodeModules };

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const DESKTOP_DIR = path.resolve(__dirname, "..");
const CLIENTS_DIR = path.resolve(DESKTOP_DIR, "..");
const ROOT_DIR = path.resolve(CLIENTS_DIR, "..");
const IS_RELEASE = process.argv.includes("--release");

function run(cmd, args, opts = {}) {
  execFileSync(cmd, args, { stdio: "inherit", ...opts });
}

function runAsync(cmd, args, opts = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, { stdio: "inherit", ...opts });
    child.on("error", reject);
    child.on("exit", (code, signal) => {
      if (code === 0) resolve();
      else
        reject(
          new Error(
            `${cmd} ${args.join(" ")} 失败（code=${code}, signal=${signal}）`,
          ),
        );
    });
  });
}

function cloneTree(src, dest) {
  try {
    // APFS 写时复制瞬时克隆（0.8s 替代完整字节拷贝），非 APFS 卷自动回退普通复制。
    execFileSync("/bin/cp", ["-cR", src, dest], { stdio: "pipe" });
  } catch {
    fs.rmSync(dest, { recursive: true, force: true });
    run("/bin/cp", ["-R", src, dest]);
  }
}

/** 在 Electron 下载缓存目录中定位与当前版本和架构匹配的预下载 zip（深度不超过 2 层）。 */
export function findCachedElectronZip(cacheRoot, version, arch) {
  if (!cacheRoot || !fs.existsSync(cacheRoot)) return null;
  const targetName = `electron-v${version}-darwin-${arch}.zip`;
  const direct = path.join(cacheRoot, targetName);
  if (fs.existsSync(direct)) return direct;
  let entries;
  try {
    entries = fs.readdirSync(cacheRoot, { withFileTypes: true });
  } catch {
    return null;
  }
  for (const entry of entries) {
    if (!entry.isDirectory()) continue;
    const nested = path.join(cacheRoot, entry.name, targetName);
    if (fs.existsSync(nested)) return nested;
  }
  return null;
}

/**
 * 复用已解压的 Electron 运行时目录，避免 electron-builder 每次发版重复解压 120MB zip。
 * 优先级：node_modules/electron/dist -> target/electron-dist-cache/<ver>-<arch> -> 从本机缓存 zip 首次解压。
 */
export function resolveElectronDist(
  electronDir,
  version,
  arch,
  targetDir,
  cacheRoot,
) {
  const pkgDist = path.join(electronDir, "dist");
  if (fs.existsSync(path.join(pkgDist, "Electron.app"))) return pkgDist;

  const unpacked = path.join(
    targetDir,
    "electron-dist-cache",
    `${version}-${arch}`,
  );
  if (fs.existsSync(path.join(unpacked, "Electron.app"))) return unpacked;

  const effectiveCache =
    cacheRoot ||
    process.env.ELECTRON_CACHE?.trim() ||
    path.join(os.homedir(), "Library", "Caches", "electron");
  const zipPath = findCachedElectronZip(effectiveCache, version, arch);
  if (!zipPath) return null;

  const tmpDir = `${unpacked}.tmp-${process.pid}-${Date.now()}`;
  fs.mkdirSync(path.dirname(unpacked), { recursive: true });
  fs.rmSync(tmpDir, { recursive: true, force: true });
  try {
    fs.mkdirSync(tmpDir, { recursive: true });
    run("/usr/bin/ditto", ["-xk", zipPath, tmpDir]);
    if (!fs.existsSync(path.join(tmpDir, "Electron.app"))) {
      fs.rmSync(tmpDir, { recursive: true, force: true });
      return null;
    }
    fs.rmSync(unpacked, { recursive: true, force: true });
    fs.renameSync(tmpDir, unpacked);
    return unpacked;
  } catch {
    fs.rmSync(tmpDir, { recursive: true, force: true });
    return null;
  }
}

/**
 * 仅在根 Cargo.toml 的 [workspace.metadata.meshagent] 节（或根层点号键）内解析版本号，
 * 绝不跨过下一个 [table] 误抓其他节（如 [workspace.package] 的 0.1.0）。
 */
export function readWorkspaceVersionFromToml(toml) {
  let inRoot = true;
  let inSection = false;
  for (const rawLine of String(toml ?? "").split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    const sectionMatch = line.match(/^\[([^\]]+)\](?:\s*#.*)?$/);
    if (sectionMatch) {
      inRoot = false;
      inSection = sectionMatch[1].trim() === "workspace.metadata.meshagent";
      continue;
    }
    const kv = inSection
      ? line.match(/^version\s*=\s*(?:"([^"]+)"|'([^']+)')(?:\s*#.*)?$/)
      : inRoot
        ? line.match(
            /^workspace\.metadata\.meshagent\.version\s*=\s*(?:"([^"]+)"|'([^']+)')(?:\s*#.*)?$/,
          )
        : null;
    const value = kv?.[1] ?? kv?.[2];
    if (value) return value;
  }
  return null;
}

// 零回溯逐行提取 SPDX-License-Identifier，块注释仅接受严格配对的单行 /* ... */。
function extractSpdxIdentifier(text) {
  for (const line of text.split(/\r?\n/)) {
    const s = line.trim();
    let body = s;
    if (s.startsWith("/*")) {
      if (!s.endsWith("*/") || s.length < 4) continue;
      body = s.slice(2, -2).trim();
      if (body.includes("*/")) continue;
    } else if (s.startsWith("//")) {
      body = s.slice(2).trim();
      if (body.includes("*/")) continue;
    } else if (s.startsWith("#") || s.startsWith("*")) {
      body = s.slice(1).trim();
      if (body.includes("*/")) continue;
    } else if (body.includes("*/")) {
      continue;
    }
    const prefix = "SPDX-License-Identifier:";
    if (!body.startsWith(prefix)) continue;
    const value = body.slice(prefix.length).trim();
    if (value) return value;
  }
  return null;
}

export function buildStagePackageJson(
  desktopPkg,
  version,
  desktopDir = DESKTOP_DIR,
) {
  const raw =
    typeof desktopPkg?.license === "string" ? desktopPkg.license.trim() : "";
  if (!raw) throw new Error("clients/desktop/package.json 缺少 license 字段");
  let license = raw;
  if (/^SEE LICENSE IN\b/i.test(raw)) {
    const relTarget = raw.slice("SEE LICENSE IN".length).trim();
    if (!relTarget) {
      throw new Error("许可证文件路径不能为空");
    }
    const repoRootReal = fs.realpathSync(path.resolve(desktopDir, "..", ".."));
    const realTarget = fs.realpathSync(path.resolve(desktopDir, relTarget));
    if (
      !isInsideDir(realTarget, repoRootReal) ||
      !fs.statSync(realTarget).isFile()
    ) {
      throw new Error(`许可证文件路径越界或非普通文件: ${relTarget}`);
    }
    const text = fs.readFileSync(realTarget, "utf8");
    const spdx = extractSpdxIdentifier(text);
    if (!spdx)
      throw new Error(`许可证文件缺少 SPDX-License-Identifier: ${relTarget}`);
    license = spdx;
  }
  return {
    name: "meshagent",
    productName: "MeshAgent",
    version,
    author: "MeshAgent",
    description: "MeshAgent Desktop",
    license,
    type: "module",
    main: "dist-electron/main.js",
    dependencies: desktopPkg.dependencies ?? {},
  };
}

function readVersion() {
  if (process.env.VERSION && process.env.VERSION.trim()) {
    return process.env.VERSION.trim();
  }
  const toml = fs.readFileSync(path.join(ROOT_DIR, "Cargo.toml"), "utf8");
  const version = readWorkspaceVersionFromToml(toml);
  if (!version)
    throw new Error(
      "无法从根 Cargo.toml [workspace.metadata.meshagent] 读取版本号",
    );
  return version;
}

function resolveElectronBuilderBin() {
  const candidates = [
    path.join(CLIENTS_DIR, "node_modules", ".bin", "electron-builder"),
    path.join(DESKTOP_DIR, "node_modules", ".bin", "electron-builder"),
  ];
  for (const bin of candidates) {
    if (fs.existsSync(bin)) return bin;
  }
  throw new Error("未找到 electron-builder，请先运行 make install");
}

/** 构造 macOS OTA 归档 bsdtar 参数（gzip 3 级压缩与 DMG zlib-level=3 对齐，提速 3x+ 且保持标准 .tar.gz）。 */
export function buildMacTarArgs(macosBundleDir, tarball) {
  return [
    "-C",
    macosBundleDir,
    "--options",
    "gzip:compression-level=3",
    "-czf",
    tarball,
    "MeshAgent.app",
  ];
}

async function main() {
  if (process.platform !== "darwin") {
    throw new Error("pack-mac.mjs 仅支持 macOS");
  }
  const version = readVersion();
  const targetDir = process.env.TARGET_DIR || path.join(ROOT_DIR, "target");
  const releaseDir = path.join(targetDir, "release");
  const bundleRoot = path.join(releaseDir, "bundle");
  const macosBundleDir = path.join(bundleRoot, "macos");
  const dmgBundleDir = path.join(bundleRoot, "dmg");
  const stageDir = path.join(targetDir, "electron-stage");
  const ebOutDir = path.join(targetDir, "electron-out");

  const serverBin = path.join(releaseDir, "mesh-server");
  const coreBin = path.join(releaseDir, "mesh-desktop-core");
  const uiDist = path.join(CLIENTS_DIR, "ui", "dist");
  for (const req of [serverBin, coreBin, path.join(uiDist, "index.html")]) {
    if (!fs.existsSync(req)) {
      throw new Error(`打包缺少必需产物: ${req}`);
    }
  }

  // 1. 编译 Electron 主进程 TypeScript
  run("npm", ["run", "build:electron"], { cwd: DESKTOP_DIR });

  // 2. 准备隔离打包目录（注入动态版本号、前端产物与 Rust 二进制，不污染仓库源码）
  fs.rmSync(stageDir, { recursive: true, force: true });
  fs.rmSync(ebOutDir, { recursive: true, force: true });
  fs.mkdirSync(path.join(stageDir, "bin"), { recursive: true });
  fs.cpSync(
    path.join(DESKTOP_DIR, "dist-electron"),
    path.join(stageDir, "dist-electron"),
    {
      recursive: true,
    },
  );
  fs.cpSync(uiDist, path.join(stageDir, "ui-dist"), { recursive: true });
  fs.cpSync(path.join(DESKTOP_DIR, "icons"), path.join(stageDir, "icons"), {
    recursive: true,
  });
  fs.copyFileSync(serverBin, path.join(stageDir, "bin", "mesh-server"));
  fs.copyFileSync(coreBin, path.join(stageDir, "bin", "mesh-desktop-core"));
  fs.chmodSync(path.join(stageDir, "bin", "mesh-server"), 0o755);
  fs.chmodSync(path.join(stageDir, "bin", "mesh-desktop-core"), 0o755);

  const desktopPkg = JSON.parse(
    fs.readFileSync(path.join(DESKTOP_DIR, "package.json"), "utf8"),
  );
  const electronDir = resolvePackageDir("electron", DESKTOP_DIR);
  if (!electronDir) {
    throw new Error("未找到已安装的 electron 包，请先运行 make install");
  }
  const electronPkg = JSON.parse(
    fs.readFileSync(path.join(electronDir, "package.json"), "utf8"),
  );
  const macArch = process.arch === "arm64" ? "arm64" : "x64";
  const electronDist = resolveElectronDist(
    electronDir,
    electronPkg.version,
    macArch,
    targetDir,
  );
  const stagePkg = buildStagePackageJson(desktopPkg, version, DESKTOP_DIR);
  fs.writeFileSync(
    path.join(stageDir, "package.json"),
    JSON.stringify(stagePkg, null, 2) + "\n",
  );

  // 仅复制声明的运行时依赖树到 stageDir/node_modules，彻底兼容 npm workspaces 变量提升且不打入开发依赖。
  copyRuntimeNodeModules(
    Object.keys(stagePkg.dependencies),
    path.join(stageDir, "node_modules"),
  );

  const ebConfig = {
    appId: "dev.meshagent.desktop",
    productName: "MeshAgent",
    asar: false,
    npmRebuild: false,
    electronVersion: electronPkg.version,
    ...(electronDist ? { electronDist } : {}),
    directories: {
      app: stageDir,
      output: ebOutDir,
    },
    files: [
      "dist-electron/**/*",
      "ui-dist/**/*",
      "node_modules/**/*",
      "package.json",
    ],
    extraResources: [{ from: path.join(stageDir, "bin"), to: "bin" }],
    mac: {
      category: "public.app-category.developer-tools",
      icon: path.join(stageDir, "icons", "icon.icns"),
      identity: null,
      hardenedRuntime: false,
      target: [{ target: "dir", arch: [macArch] }],
    },
  };
  const ebConfigPath = path.join(stageDir, "electron-builder.json");
  fs.writeFileSync(ebConfigPath, JSON.stringify(ebConfig, null, 2) + "\n");

  const ebBin = resolveElectronBuilderBin();
  const ebArgs = ["--mac", "--config", ebConfigPath, "--publish", "never"];
  run(ebBin, ebArgs, { cwd: DESKTOP_DIR });

  const builtApp = findBuiltApp(ebOutDir);
  if (!builtApp) {
    throw new Error(`未在 ${ebOutDir} 找到打包产物 MeshAgent.app`);
  }

  fs.mkdirSync(macosBundleDir, { recursive: true });
  const finalApp = path.join(macosBundleDir, "MeshAgent.app");
  fs.rmSync(finalApp, { recursive: true, force: true });
  fs.renameSync(builtApp, finalApp);

  // 3. 自动选择固定代码签名证书（Developer ID -> MeshAgent Local Signing -> ad-hoc）并由内向外完整签名与校验
  const signSelection = resolveSigningIdentity();
  signMacApp(finalApp, signSelection);

  if (IS_RELEASE) {
    // 4 & 5. 并行生成 OTA 更新归档（.app.tar.gz）与标准拖拽安装 DMG（zlib-level=3 更快且更小）
    const tarball = path.join(macosBundleDir, "MeshAgent.app.tar.gz");
    fs.rmSync(tarball, { force: true });
    fs.rmSync(`${tarball}.sig`, { force: true });

    fs.mkdirSync(dmgBundleDir, { recursive: true });
    const archLabel = macArch === "arm64" ? "aarch64" : "x64";
    const safeVer = version.replaceAll("+", ".");
    const dmgPath = path.join(
      dmgBundleDir,
      `MeshAgent_${safeVer}_${archLabel}.dmg`,
    );
    const dmgStage = path.join(stageDir, "dmg-root");
    fs.rmSync(dmgStage, { recursive: true, force: true });
    fs.mkdirSync(dmgStage, { recursive: true });
    cloneTree(finalApp, path.join(dmgStage, "MeshAgent.app"));
    fs.symlinkSync("/Applications", path.join(dmgStage, "Applications"));
    fs.rmSync(dmgPath, { force: true });

    const tarTask = runAsync(
      "/usr/bin/tar",
      buildMacTarArgs(macosBundleDir, tarball),
    ).then(() => {
      if (!process.env.TAURI_SIGNING_PRIVATE_KEY) {
        console.log(
          "提示：未设置 TAURI_SIGNING_PRIVATE_KEY，跳过生成 .sig 签名",
        );
        return undefined;
      }
      return runAsync(
        "npm",
        [
          "--prefix",
          path.join(CLIENTS_DIR, "mobile"),
          "run",
          "tauri",
          "--",
          "signer",
          "sign",
          tarball,
        ],
        {
          cwd: ROOT_DIR,
          env: {
            ...process.env,
            TAURI_SIGNING_PRIVATE_KEY_PASSWORD:
              process.env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ?? "",
          },
        },
      );
    });
    const dmgTask = runAsync("/usr/bin/hdiutil", [
      "create",
      "-volname",
      "MeshAgent",
      "-srcfolder",
      dmgStage,
      "-ov",
      "-format",
      "UDZO",
      "-imagekey",
      "zlib-level=3",
      dmgPath,
    ]);

    await Promise.all([tarTask, dmgTask]);
  }

  fs.rmSync(stageDir, { recursive: true, force: true });
  fs.rmSync(ebOutDir, { recursive: true, force: true });
}

function findBuiltApp(dir) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory() && entry.name === "MeshAgent.app") return full;
    if (entry.isDirectory()) {
      const nested = findBuiltApp(full);
      if (nested) return nested;
    }
  }
  return null;
}

if (isEntrypointModule(import.meta.url)) {
  main().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}
