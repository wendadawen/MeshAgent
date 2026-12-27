// macOS Electron 应用打包与发版产物脚本：
// 输出 target/release/bundle/macos/MeshAgent.app；传 --release 时同步生成 .dmg、.app.tar.gz 与 minisign .sig。

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const DESKTOP_DIR = path.resolve(__dirname, "..");
const CLIENTS_DIR = path.resolve(DESKTOP_DIR, "..");
const ROOT_DIR = path.resolve(CLIENTS_DIR, "..");
const IS_RELEASE = process.argv.includes("--release");

function run(cmd, args, opts = {}) {
  execFileSync(cmd, args, { stdio: "inherit", ...opts });
}

function readVersion() {
  if (process.env.VERSION && process.env.VERSION.trim()) {
    return process.env.VERSION.trim();
  }
  const toml = fs.readFileSync(path.join(ROOT_DIR, "Cargo.toml"), "utf8");
  const match = toml.match(
    /\[workspace\.metadata\.meshagent\][\s\S]*?^\s*version\s*=\s*"([^"]+)"/m,
  );
  if (!match?.[1]) throw new Error("无法从根 Cargo.toml 读取版本号");
  return match[1];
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

function main() {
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
  fs.cpSync(path.join(DESKTOP_DIR, "dist-electron"), path.join(stageDir, "dist-electron"), {
    recursive: true,
  });
  fs.cpSync(uiDist, path.join(stageDir, "ui-dist"), { recursive: true });
  fs.cpSync(path.join(DESKTOP_DIR, "icons"), path.join(stageDir, "icons"), { recursive: true });
  fs.copyFileSync(serverBin, path.join(stageDir, "bin", "mesh-server"));
  fs.copyFileSync(coreBin, path.join(stageDir, "bin", "mesh-desktop-core"));
  fs.chmodSync(path.join(stageDir, "bin", "mesh-server"), 0o755);
  fs.chmodSync(path.join(stageDir, "bin", "mesh-desktop-core"), 0o755);

  const desktopPkg = JSON.parse(fs.readFileSync(path.join(DESKTOP_DIR, "package.json"), "utf8"));
  const electronDir = resolvePackageDir("electron", DESKTOP_DIR);
  if (!electronDir) {
    throw new Error("未找到已安装的 electron 包，请先运行 make install");
  }
  const electronPkg = JSON.parse(fs.readFileSync(path.join(electronDir, "package.json"), "utf8"));
  const electronDist = path.join(electronDir, "dist");
  const stagePkg = {
    name: "meshagent",
    productName: "MeshAgent",
    version,
    author: "MeshAgent",
    description: "MeshAgent Desktop",
    license: "MIT",
    type: "module",
    main: "dist-electron/main.js",
    dependencies: desktopPkg.dependencies ?? {},
  };
  fs.writeFileSync(path.join(stageDir, "package.json"), JSON.stringify(stagePkg, null, 2) + "\n");

  // 仅复制声明的运行时依赖树到 stageDir/node_modules，彻底兼容 npm workspaces 变量提升且不打入开发依赖。
  copyRuntimeNodeModules(Object.keys(stagePkg.dependencies), path.join(stageDir, "node_modules"));

  const ebConfig = {
    appId: "dev.meshagent.desktop",
    productName: "MeshAgent",
    asar: false,
    electronVersion: electronPkg.version,
    ...(fs.existsSync(electronDist) ? { electronDist } : {}),
    directories: {
      app: stageDir,
      output: ebOutDir,
    },
    files: ["dist-electron/**/*", "ui-dist/**/*", "node_modules/**/*", "package.json"],
    extraResources: [{ from: path.join(stageDir, "bin"), to: "bin" }],
    mac: {
      category: "public.app-category.developer-tools",
      icon: path.join(stageDir, "icons", "icon.icns"),
      identity: null,
      hardenedRuntime: false,
      target: [{ target: "dir", arch: [process.arch === "arm64" ? "arm64" : "x64"] }],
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

  // 3. Ad-hoc（或指定证书）深度签名，确保 codesign --verify --deep --strict 通过
  const signIdentity = process.env.APPLE_SIGNING_IDENTITY || "-";
  run("codesign", ["--force", "--deep", "--sign", signIdentity, finalApp]);
  run("codesign", ["--verify", "--deep", "--strict", finalApp]);

  if (IS_RELEASE) {
    // 4. 生成 OTA 更新归档 MeshAgent.app.tar.gz 与 minisign 签名
    const tarball = path.join(macosBundleDir, "MeshAgent.app.tar.gz");
    fs.rmSync(tarball, { force: true });
    fs.rmSync(`${tarball}.sig`, { force: true });
    run("/usr/bin/tar", ["-C", macosBundleDir, "-czf", tarball, "MeshAgent.app"]);

    if (process.env.TAURI_SIGNING_PRIVATE_KEY) {
      run("npm", ["--prefix", path.join(CLIENTS_DIR, "mobile"), "run", "tauri", "--", "signer", "sign", tarball], {
        cwd: ROOT_DIR,
        env: {
          ...process.env,
          TAURI_SIGNING_PRIVATE_KEY_PASSWORD: process.env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ?? "",
        },
      });
    } else {
      console.log("提示：未设置 TAURI_SIGNING_PRIVATE_KEY，跳过生成 .sig 签名");
    }

    // 5. 生成标准拖拽安装 DMG（MeshAgent_<version>_<arch>.dmg）
    fs.mkdirSync(dmgBundleDir, { recursive: true });
    const archLabel = process.arch === "arm64" ? "aarch64" : "x64";
    const safeVer = version.replaceAll("+", ".");
    const dmgPath = path.join(dmgBundleDir, `MeshAgent_${safeVer}_${archLabel}.dmg`);
    const dmgStage = path.join(stageDir, "dmg-root");
    fs.rmSync(dmgStage, { recursive: true, force: true });
    fs.mkdirSync(dmgStage, { recursive: true });
    run("/bin/cp", ["-R", finalApp, path.join(dmgStage, "MeshAgent.app")]);
    fs.symlinkSync("/Applications", path.join(dmgStage, "Applications"));
    fs.rmSync(dmgPath, { force: true });
    run("/usr/bin/hdiutil", [
      "create",
      "-volname",
      "MeshAgent",
      "-srcfolder",
      dmgStage,
      "-ov",
      "-format",
      "UDZO",
      dmgPath,
    ]);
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

function resolvePackageDir(pkgName, searchFrom) {
  let cur = searchFrom;
  while (true) {
    const candidate = path.join(cur, "node_modules", pkgName);
    if (fs.existsSync(path.join(candidate, "package.json"))) return candidate;
    const parent = path.dirname(cur);
    if (parent === cur) return null;
    cur = parent;
  }
}

function copyRuntimeNodeModules(rootDeps, destNodeModules) {
  fs.mkdirSync(destNodeModules, { recursive: true });
  const visited = new Set();
  const queue = rootDeps.map((name) => ({ name, from: DESKTOP_DIR }));

  while (queue.length > 0) {
    const item = queue.shift();
    if (!item || visited.has(item.name)) continue;
    const pkgDir = resolvePackageDir(item.name, item.from);
    if (!pkgDir) continue;
    visited.add(item.name);

    const dest = path.join(destNodeModules, item.name);
    fs.mkdirSync(path.dirname(dest), { recursive: true });
    fs.cpSync(pkgDir, dest, { recursive: true, dereference: true });

    try {
      const pkgJson = JSON.parse(fs.readFileSync(path.join(pkgDir, "package.json"), "utf8"));
      const deps = {
        ...(pkgJson.dependencies ?? {}),
        ...(pkgJson.optionalDependencies ?? {}),
      };
      for (const depName of Object.keys(deps)) {
        if (!visited.has(depName)) {
          queue.push({ name: depName, from: pkgDir });
        }
      }
    } catch {
      // ignore malformed package.json
    }
  }
}

main();
