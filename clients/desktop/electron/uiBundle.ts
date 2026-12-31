// 桌面端前端热更目录解析、防白屏启动计数回滚与热切路径安全校验（纯模块，零 Electron 运行时依赖）。

import fs from "node:fs";
import path from "node:path";

const UI_BUNDLES_DIR = "ui-bundles";
const ACTIVE_UI_FILE = "active.json";
const MAX_UNCONFIRMED_BOOTS = 2;
const SAFE_BUNDLE_DIR_RE = /^v[0-9A-Za-z._-]{1,139}$/;

interface ActiveUiRecord {
  version: string;
  min_native_version: string;
  protocol_version: number;
  bundle_dir: string;
  confirmed: boolean;
  boot_attempts: number;
}

function parseSemverTuple(raw: string): [number, number, number, string] | null {
  const clean = raw.trim().replace(/^[vV]/, "").split("+")[0] ?? "";
  const match = clean.match(/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z.-]+))?$/);
  if (!match) return null;
  return [Number(match[1]), Number(match[2]), Number(match[3]), match[4] ?? ""];
}

function comparePrerelease(a: string, b: string): number {
  if (a === b) return 0;
  if (!a) return 1;
  if (!b) return -1;
  const pa = a.split(".");
  const pb = b.split(".");
  const len = Math.max(pa.length, pb.length);
  for (let i = 0; i < len; i += 1) {
    const sa = pa[i];
    const sb = pb[i];
    if (sa === undefined) return -1;
    if (sb === undefined) return 1;
    if (sa === sb) continue;
    const na = /^\d+$/.test(sa);
    const nb = /^\d+$/.test(sb);
    if (na && nb) return Number(sa) < Number(sb) ? -1 : 1;
    if (na) return -1;
    if (nb) return 1;
    return sa < sb ? -1 : 1;
  }
  return 0;
}

export function compareSemver(a: string, b: string): number | null {
  const va = parseSemverTuple(a);
  const vb = parseSemverTuple(b);
  if (!va || !vb) return null;
  for (let i = 0; i < 3; i += 1) {
    if (va[i]! !== vb[i]!) return va[i]! < vb[i]! ? -1 : 1;
  }
  return comparePrerelease(va[3], vb[3]);
}

function isRegularNonEmptyFile(filePath: string): boolean {
  try {
    const st = fs.lstatSync(filePath);
    return st.isFile() && !st.isSymbolicLink() && st.size > 0;
  } catch {
    return false;
  }
}

function isRealDirWithIndex(dirPath: string): boolean {
  try {
    const st = fs.lstatSync(dirPath);
    if (!st.isDirectory() || st.isSymbolicLink()) return false;
    return isRegularNonEmptyFile(path.join(dirPath, "index.html"));
  } catch {
    return false;
  }
}

function readActiveRecord(activePath: string): ActiveUiRecord | null {
  try {
    const st = fs.lstatSync(activePath);
    if (!st.isFile() || st.isSymbolicLink() || st.size === 0 || st.size > 16_384) {
      return null;
    }
    const parsed: unknown = JSON.parse(fs.readFileSync(activePath, "utf8"));
    if (typeof parsed !== "object" || parsed === null) return null;
    const rec = parsed as Record<string, unknown>;
    if (
      typeof rec.version !== "string" ||
      typeof rec.min_native_version !== "string" ||
      typeof rec.protocol_version !== "number" ||
      typeof rec.bundle_dir !== "string" ||
      typeof rec.confirmed !== "boolean" ||
      typeof rec.boot_attempts !== "number" ||
      !Number.isInteger(rec.boot_attempts) ||
      rec.boot_attempts < 0
    ) {
      return null;
    }
    return {
      version: rec.version,
      min_native_version: rec.min_native_version,
      protocol_version: rec.protocol_version,
      bundle_dir: rec.bundle_dir,
      confirmed: rec.confirmed,
      boot_attempts: rec.boot_attempts,
    };
  } catch {
    return null;
  }
}

function writeJsonAtomic(filePath: string, value: ActiveUiRecord): void {
  const tmp = `${filePath}.${process.pid}.${Date.now()}.tmp`;
  try {
    fs.writeFileSync(tmp, `${JSON.stringify(value, null, 2)}\n`, {
      mode: 0o600,
    });
    fs.renameSync(tmp, filePath);
  } catch {
    try {
      fs.rmSync(tmp, { force: true });
    } catch {
      // ignore
    }
  }
}

export interface ActiveUiState {
  dir: string;
  usingBundle: boolean;
}

/** 启动期解析应加载的前端目录：校验版本与完整性，连续未确认启动超限自动回滚至内置前端。 */
export function resolveInitialUiDistDir(
  appDataDir: string,
  bundledUiDistDir: string,
  appVersion: string,
): ActiveUiState {
  const fallback: ActiveUiState = { dir: bundledUiDistDir, usingBundle: false };
  const rootDir = path.join(appDataDir, UI_BUNDLES_DIR);
  const activePath = path.join(rootDir, ACTIVE_UI_FILE);
  const rec = readActiveRecord(activePath);
  if (!rec) return fallback;
  if (!SAFE_BUNDLE_DIR_RE.test(rec.bundle_dir) || rec.bundle_dir.includes("..")) {
    return fallback;
  }
  const cmpNew = compareSemver(rec.version, appVersion);
  const cmpMin = compareSemver(appVersion, rec.min_native_version);
  if (cmpNew === null || cmpMin === null || cmpNew <= 0 || cmpMin < 0) {
    return fallback;
  }
  const candidate = path.join(rootDir, rec.bundle_dir);
  if (!isRealDirWithIndex(candidate)) return fallback;
  if (!rec.confirmed) {
    if (rec.boot_attempts >= MAX_UNCONFIRMED_BOOTS) {
      try {
        fs.rmSync(activePath, { force: true });
      } catch {
        // ignore
      }
      return fallback;
    }
    writeJsonAtomic(activePath, {
      ...rec,
      boot_attempts: rec.boot_attempts + 1,
    });
  }
  return { dir: candidate, usingBundle: true };
}

/** 校验 `HostEvent::UiReload` 传入目录必须位于 `<appDataDir>/ui-bundles` 内且含有效 `index.html`。 */
export function validateReloadUiDistDir(
  appDataDir: string,
  bundledUiDistDir: string,
  candidateDir: string,
): string | null {
  if (!candidateDir) return null;
  if (path.resolve(candidateDir) === path.resolve(bundledUiDistDir)) {
    return isRealDirWithIndex(bundledUiDistDir) ? bundledUiDistDir : null;
  }
  const rootDir = path.join(appDataDir, UI_BUNDLES_DIR);
  try {
    const canonRoot = fs.realpathSync(rootDir);
    const canonCandidate = fs.realpathSync(candidateDir);
    if (
      canonCandidate === canonRoot ||
      !canonCandidate.startsWith(`${canonRoot}${path.sep}`)
    ) {
      return null;
    }
    return isRealDirWithIndex(canonCandidate) ? canonCandidate : null;
  } catch {
    return null;
  }
}

/** 渲染进程异常退出时，若当前热更包尚未确认稳定则立即撤销并回落内置前端。 */
export function rollbackUnconfirmedUiBundle(appDataDir: string): boolean {
  const activePath = path.join(appDataDir, UI_BUNDLES_DIR, ACTIVE_UI_FILE);
  const rec = readActiveRecord(activePath);
  if (!rec || rec.confirmed) return false;
  try {
    fs.rmSync(activePath, { force: true });
  } catch {
    // ignore
  }
  return true;
}
