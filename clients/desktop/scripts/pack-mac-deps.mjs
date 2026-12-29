// macOS 打包运行时依赖镜像拷贝助手：按 (realPkgDir, dest) 去重，保留层级、本地 bundled 与嵌套子依赖，并免疫软链环。

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const DESKTOP_DIR = path.resolve(__dirname, "..");
const CLIENTS_DIR = path.resolve(DESKTOP_DIR, "..");

export function isInsideDir(candidate, root) {
  const rel = path.relative(root, candidate);
  return (
    rel !== "" &&
    rel !== ".." &&
    !rel.startsWith(`..${path.sep}`) &&
    !path.isAbsolute(rel)
  );
}

export function resolvePackageDir(pkgName, searchFrom) {
  let cur = searchFrom;
  while (true) {
    const candidate = path.join(cur, "node_modules", pkgName);
    if (fs.existsSync(path.join(candidate, "package.json"))) return candidate;
    const parent = path.dirname(cur);
    if (parent === cur) return null;
    cur = parent;
  }
}

function collectPackageDeps(pkgJson, pkgDir) {
  const declared = new Set([
    ...Object.keys(pkgJson.dependencies ?? {}),
    ...Object.keys(pkgJson.optionalDependencies ?? {}),
  ]);
  const rawBundled = pkgJson.bundledDependencies ?? pkgJson.bundleDependencies;
  const bundled = new Set(
    rawBundled === true
      ? Array.from(declared)
      : Array.isArray(rawBundled)
        ? rawBundled.filter((name) => typeof name === "string")
        : [],
  );
  // 仅当包内 node_modules/<name> 真实存在时才视为本地 bundled，已提升到上层的依赖仍交由 BFS 拷贝。
  const hasLocalEmbedded = (name) =>
    fs.existsSync(path.join(pkgDir, "node_modules", ...name.split("/")));
  const localBundled = Array.from(bundled).filter(hasLocalEmbedded);
  const localBundledSet = new Set(localBundled);
  const managedByBfs = new Set(
    Array.from(declared).filter((name) => !localBundledSet.has(name)),
  );
  return { managedByBfs, localBundled };
}

function enqueueBundledHoistedDeps(
  pkgDir,
  pkgDest,
  localBundled,
  queue,
  seenBundled,
) {
  for (const name of localBundled) {
    const dir = path.join(pkgDir, "node_modules", ...name.split("/"));
    let real;
    try {
      real = fs.realpathSync(dir);
    } catch {
      continue;
    }
    if (seenBundled.has(real)) continue;
    seenBundled.add(real);
    let subPkg;
    try {
      subPkg = JSON.parse(
        fs.readFileSync(path.join(real, "package.json"), "utf8"),
      );
    } catch {
      continue;
    }
    const subDest = path.join(pkgDest, "node_modules", ...name.split("/"));
    const sub = collectPackageDeps(subPkg, real);
    for (const dep of sub.managedByBfs)
      queue.push({ name: dep, from: real, parentDest: subDest });
    enqueueBundledHoistedDeps(
      real,
      subDest,
      sub.localBundled,
      queue,
      seenBundled,
    );
  }
}

function isProtectedOrAncestor(candidate, protectedDirs) {
  return protectedDirs.some(
    (p) => p === candidate || isInsideDir(p, candidate),
  );
}

function cleanDestPreservingProtected(dest, protectedDirs) {
  if (protectedDirs.length === 0) {
    fs.rmSync(dest, { recursive: true, force: true });
    return;
  }
  if (!fs.existsSync(dest)) return;
  for (const entry of fs.readdirSync(dest, { withFileTypes: true })) {
    const child = path.join(dest, entry.name);
    if (protectedDirs.includes(child)) continue;
    if (isProtectedOrAncestor(child, protectedDirs)) {
      cleanDestPreservingProtected(child, protectedDirs);
    } else {
      fs.rmSync(child, { recursive: true, force: true });
    }
  }
}

function copyDirNoSymlinkLoop(
  srcDir,
  destDir,
  activeAncestors,
  managedNodeModules = null,
  protectedDirs = [],
) {
  const realSrc = fs.realpathSync(srcDir);
  if (activeAncestors.has(realSrc)) return;
  activeAncestors.add(realSrc);
  try {
    fs.mkdirSync(destDir, { recursive: true });
    for (const entry of fs.readdirSync(srcDir, { withFileTypes: true })) {
      const srcPath = path.join(srcDir, entry.name);
      const destPath = path.join(destDir, entry.name);
      if (managedNodeModules && entry.name === "node_modules") {
        let realNm;
        try {
          if (!fs.statSync(srcPath).isDirectory()) continue;
          realNm = fs.realpathSync(srcPath);
        } catch {
          continue;
        }
        if (activeAncestors.has(realNm)) continue;
        activeAncestors.add(realNm);
        try {
          copyManagedNodeModulesDir(
            realNm,
            destPath,
            activeAncestors,
            managedNodeModules,
            protectedDirs,
          );
        } finally {
          activeAncestors.delete(realNm);
        }
        continue;
      }
      if (protectedDirs.includes(destPath)) continue;
      copyEntryNoLoop(srcPath, destPath, activeAncestors, protectedDirs);
    }
  } finally {
    activeAncestors.delete(realSrc);
  }
}

function copyManagedNodeModulesDir(
  srcNm,
  destNm,
  activeAncestors,
  managedByBfs,
  protectedDirs,
) {
  let entries;
  try {
    entries = fs.readdirSync(srcNm, { withFileTypes: true });
  } catch {
    return;
  }
  for (const entry of entries) {
    const srcPath = path.join(srcNm, entry.name);
    const destPath = path.join(destNm, entry.name);
    if (entry.name.startsWith("@")) {
      let isDir = false;
      let realScope = null;
      try {
        isDir = fs.statSync(srcPath).isDirectory();
        if (isDir) realScope = fs.realpathSync(srcPath);
      } catch {
        continue;
      }
      if (isDir && realScope) {
        if (activeAncestors.has(realScope)) continue;
        activeAncestors.add(realScope);
        try {
          for (const scoped of fs.readdirSync(realScope, {
            withFileTypes: true,
          })) {
            const pkgName = `${entry.name}/${scoped.name}`;
            if (managedByBfs.has(pkgName)) continue;
            const scopedDest = path.join(destPath, scoped.name);
            if (protectedDirs.includes(scopedDest)) continue;
            copyEntryNoLoop(
              path.join(realScope, scoped.name),
              scopedDest,
              activeAncestors,
              protectedDirs,
            );
          }
        } finally {
          activeAncestors.delete(realScope);
        }
        continue;
      }
    }
    if (managedByBfs.has(entry.name) || protectedDirs.includes(destPath))
      continue;
    copyEntryNoLoop(srcPath, destPath, activeAncestors, protectedDirs);
  }
}

function copyEntryNoLoop(
  srcPath,
  destPath,
  activeAncestors,
  protectedDirs = [],
) {
  let lstat;
  try {
    lstat = fs.lstatSync(srcPath);
  } catch {
    return;
  }
  let targetPath = srcPath;
  let targetStat = lstat;
  if (lstat.isSymbolicLink()) {
    try {
      targetPath = fs.realpathSync(srcPath);
      targetStat = fs.statSync(srcPath);
    } catch {
      return;
    }
  }
  if (targetStat.isDirectory()) {
    if (!activeAncestors.has(targetPath)) {
      copyDirNoSymlinkLoop(
        targetPath,
        destPath,
        activeAncestors,
        null,
        protectedDirs,
      );
    }
  } else if (targetStat.isFile()) {
    fs.mkdirSync(path.dirname(destPath), { recursive: true });
    fs.copyFileSync(targetPath, destPath);
    fs.chmodSync(destPath, targetStat.mode);
  }
}

function resolveCopyDest(
  realPkgDir,
  pkgName,
  searchRoots,
  destNodeModules,
  parentDest,
) {
  for (const root of searchRoots) {
    if (isInsideDir(realPkgDir, root)) {
      return path.join(destNodeModules, path.relative(root, realPkgDir));
    }
  }
  const base = parentDest
    ? path.join(parentDest, "node_modules")
    : destNodeModules;
  return path.join(base, pkgName);
}

/**
 * 按 `(realPkgDir, dest)` 去重并按原始 node_modules 层级镜像复制运行时依赖：
 * - 避免嵌套版本覆盖顶层同名包，并校验双 root 下不同源目录写入同一 `dest` 的冲突；
 * - 保留先拷入的嵌套子依赖、本地 bundledDependencies 与未交由 BFS 管理的嵌入依赖，同时免疫软链环。
 */
export function copyRuntimeNodeModules(
  rootDeps,
  destNodeModules,
  options = {},
) {
  const searchFrom = options.searchFrom ?? DESKTOP_DIR;
  const workspaceNodeModules =
    options.workspaceNodeModules ?? path.join(CLIENTS_DIR, "node_modules");
  const rawRoots = [
    workspaceNodeModules,
    path.join(searchFrom, "node_modules"),
  ];
  const searchRoots = [];
  for (const candidate of rawRoots) {
    if (!fs.existsSync(candidate)) continue;
    const real = fs.realpathSync(candidate);
    if (!searchRoots.includes(real)) searchRoots.push(real);
  }

  fs.mkdirSync(destNodeModules, { recursive: true });
  const visitedPairs = new Set();
  const copiedDestSources = new Map();
  const queue = rootDeps.map((name) => ({
    name,
    from: searchFrom,
    parentDest: null,
  }));

  while (queue.length > 0) {
    const item = queue.shift();
    if (!item) continue;
    const pkgDir = resolvePackageDir(item.name, item.from);
    if (!pkgDir) continue;
    let realPkgDir;
    try {
      realPkgDir = fs.realpathSync(pkgDir);
    } catch {
      continue;
    }

    let dest = resolveCopyDest(
      realPkgDir,
      item.name,
      searchRoots,
      destNodeModules,
      item.parentDest,
    );
    const existingSrc = copiedDestSources.get(dest);
    if (existingSrc && existingSrc !== realPkgDir) {
      if (item.parentDest) {
        dest = path.join(item.parentDest, "node_modules", item.name);
      }
      const nestedExisting = copiedDestSources.get(dest);
      if (nestedExisting && nestedExisting !== realPkgDir) {
        throw new Error(
          `运行时依赖目标冲突: ${dest}（${nestedExisting} vs ${realPkgDir}）`,
        );
      }
    }
    const visitKey = `${realPkgDir}\0${dest}`;
    if (visitedPairs.has(visitKey)) continue;
    visitedPairs.add(visitKey);
    copiedDestSources.set(dest, realPkgDir);

    let pkgJson = null;
    try {
      pkgJson = JSON.parse(
        fs.readFileSync(path.join(realPkgDir, "package.json"), "utf8"),
      );
    } catch {
      // ignore malformed package.json
    }
    const { managedByBfs, localBundled } = pkgJson
      ? collectPackageDeps(pkgJson, realPkgDir)
      : { managedByBfs: new Set(), localBundled: [] };
    const protectedDirs = Array.from(copiedDestSources.keys()).filter((d) =>
      isInsideDir(d, dest),
    );
    cleanDestPreservingProtected(dest, protectedDirs);
    copyDirNoSymlinkLoop(
      realPkgDir,
      dest,
      new Set(),
      managedByBfs,
      protectedDirs,
    );

    for (const depName of managedByBfs) {
      queue.push({ name: depName, from: realPkgDir, parentDest: dest });
    }
    enqueueBundledHoistedDeps(realPkgDir, dest, localBundled, queue, new Set());
  }
}
