// 桌面端前端热更目录安全边界校验、启动单一真源适配与首屏确认看门狗（纯模块，零 Electron 运行时依赖）。

import fs from "node:fs";
import path from "node:path";
import { MIME_BY_EXT } from "./mainHelpers.js";

const UI_BUNDLES_DIR = "ui-bundles";
const ACTIVE_UI_FILE = "active.json";
const ASSET_CACHE_MAX_BYTES = 16 * 1024 * 1024;
const IMMUTABLE_CACHE_CONTROL = "public, max-age=31536000, immutable";
export const UI_CONFIRM_WATCHDOG_MS = 15_000;

export interface InitialUiBundleDto {
  dir: string;
  version: string;
  confirmed: boolean;
}

export interface ActiveUiState {
  version: string | null;
  dir: string;
  usingBundle: boolean;
  confirmed: boolean;
}

function isRealDirWithIndex(dirPath: string): boolean {
  try {
    const st = fs.lstatSync(dirPath);
    if (!st.isDirectory() || st.isSymbolicLink()) return false;
    const idx = fs.lstatSync(path.join(dirPath, "index.html"));
    return idx.isFile() && !idx.isSymbolicLink() && idx.size > 0;
  } catch {
    return false;
  }
}

/** 校验 `mesh-desktop-core` 返回的热更目录必须位于 `<appDataDir>/ui-bundles` 内且含有效 `index.html`。 */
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

/** 将 `mesh-desktop-core` 单一真源（已校验 `protocol_version`、SemVer 与启动计数）解析结果转为活跃目录状态。 */
export function resolveInitialUiFromCore(
  appDataDir: string,
  bundledUiDistDir: string,
  coreResult: InitialUiBundleDto | null | undefined,
): ActiveUiState {
  const fallback: ActiveUiState = {
    dir: bundledUiDistDir,
    version: null,
    usingBundle: false,
    confirmed: true,
  };
  if (!coreResult || typeof coreResult.dir !== "string") return fallback;
  const validated = validateReloadUiDistDir(
    appDataDir,
    bundledUiDistDir,
    coreResult.dir,
  );
  if (!validated || validated === bundledUiDistDir) return fallback;
  return {
    dir: validated,
    version: coreResult.version,
    usingBundle: true,
    confirmed: coreResult.confirmed === true,
  };
}

/** 当 Rust 核心不可达时的磁盘兜底清理（仅用于崩溃回滚保底）。 */
export function clearActiveUiFileFallback(appDataDir: string): void {
  try {
    fs.rmSync(path.join(appDataDir, UI_BUNDLES_DIR, ACTIVE_UI_FILE), {
      force: true,
    });
  } catch {
    // ignore
  }
}

export interface UiConfirmWatchdog {
  arm: () => void;
  disarm: () => void;
  isArmed: () => boolean;
}

/** 未确认热更包首屏健康看门狗：限时内未收到前端确认自动触发回滚，避免白屏死锁。 */
export function createUiConfirmWatchdog(
  timeoutMs: number,
  onTimeout: () => void,
): UiConfirmWatchdog {
  let timer: ReturnType<typeof setTimeout> | null = null;
  const disarm = () => {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  };
  const arm = () => {
    disarm();
    timer = setTimeout(() => {
      timer = null;
      onTimeout();
    }, timeoutMs);
    timer.unref?.();
  };
  return {
    arm,
    disarm,
    isArmed: () => timer !== null,
  };
}

interface CachedAssetEntry {
  body: Buffer;
  contentType: string;
}

class BoundedAssetLru {
  private readonly entries = new Map<string, CachedAssetEntry>();
  private totalBytes = 0;
  private boundRoot = "";

  constructor(private readonly maxBytes: number) {}

  resetIfRootChanged(rootDir: string): void {
    if (this.boundRoot !== rootDir) {
      this.boundRoot = rootDir;
      this.entries.clear();
      this.totalBytes = 0;
    }
  }

  get(key: string): CachedAssetEntry | undefined {
    const hit = this.entries.get(key);
    if (!hit) return undefined;
    this.entries.delete(key);
    this.entries.set(key, hit);
    return hit;
  }

  set(key: string, entry: CachedAssetEntry): void {
    const size = entry.body.length;
    if (size > this.maxBytes) return;
    const prev = this.entries.get(key);
    if (prev) {
      this.totalBytes -= prev.body.length;
      this.entries.delete(key);
    }
    while (this.totalBytes + size > this.maxBytes) {
      const oldest = this.entries.keys().next();
      if (oldest.done) break;
      const evicted = this.entries.get(oldest.value);
      this.entries.delete(oldest.value);
      if (evicted) this.totalBytes -= evicted.body.length;
    }
    this.entries.set(key, entry);
    this.totalBytes += size;
  }
}

function isWithinRoot(canonRoot: string, canonTarget: string): boolean {
  return (
    canonTarget === canonRoot ||
    canonTarget.startsWith(`${canonRoot}${path.sep}`)
  );
}

/** 构造 `meshagent://app/` 异步安全静态资源处理器（零 Electron 运行时依赖，支持 /assets/* 有界 LRU 缓存与软链防逃逸）。 */
export function createAppProtocolHandler(
  getUiDistDir: () => string,
  appCsp: string,
  maxCacheBytes = ASSET_CACHE_MAX_BYTES,
): (request: { url: string }) => Promise<Response> {
  const assetCache = new BoundedAssetLru(maxCacheBytes);
  let cachedRootRaw = "";
  let cachedCanonRoot: string | null = null;

  const resolveCanonRoot = async (resolvedRoot: string): Promise<string> => {
    if (cachedRootRaw === resolvedRoot && cachedCanonRoot !== null) {
      return cachedCanonRoot;
    }
    const canon = await fs.promises.realpath(resolvedRoot);
    cachedRootRaw = resolvedRoot;
    cachedCanonRoot = canon;
    return canon;
  };

  return async (request: { url: string }): Promise<Response> => {
    let parsed: URL;
    try {
      parsed = new URL(request.url);
    } catch {
      return new Response("Bad Request", { status: 400 });
    }
    if (parsed.hostname !== "app") {
      return new Response("Not Found", { status: 404 });
    }
    let decodedPath: string;
    try {
      decodedPath = decodeURIComponent(parsed.pathname);
    } catch {
      return new Response("Bad Request", { status: 400 });
    }
    if (decodedPath.includes("\0") || decodedPath.includes("\\")) {
      return new Response("Bad Request", { status: 400 });
    }
    const relPath =
      decodedPath === "/" || decodedPath === ""
        ? "index.html"
        : decodedPath.replace(/^\/+/, "");
    const resolvedRoot = path.resolve(getUiDistDir());
    assetCache.resetIfRootChanged(resolvedRoot);
    if (cachedRootRaw !== resolvedRoot) {
      cachedCanonRoot = null;
    }

    const isImmutableAsset = relPath.startsWith("assets/");
    if (isImmutableAsset) {
      const cached = assetCache.get(relPath);
      if (cached) {
        return new Response(new Uint8Array(cached.body), {
          status: 200,
          headers: {
            "Content-Type": cached.contentType,
            "Content-Security-Policy": appCsp,
            "X-Content-Type-Options": "nosniff",
            "Cache-Control": IMMUTABLE_CACHE_CONTROL,
          },
        });
      }
    }

    const lexicalPath = path.resolve(resolvedRoot, relPath);
    if (!isWithinRoot(resolvedRoot, lexicalPath)) {
      return new Response("Forbidden", { status: 403 });
    }

    try {
      const canonRoot = await resolveCanonRoot(resolvedRoot);
      let targetPath: string | null = null;
      try {
        const st = await fs.promises.stat(lexicalPath);
        if (st.isFile()) {
          const canonFile = await fs.promises.realpath(lexicalPath);
          if (!isWithinRoot(canonRoot, canonFile)) {
            return new Response("Forbidden", { status: 403 });
          }
          targetPath = canonFile;
        }
      } catch {
        // 文件缺失或并发清理竞态：继续按扩展名判断 404 或 SPA 回落
      }

      if (targetPath === null) {
        if (path.extname(relPath) !== "") {
          return new Response("Not Found", {
            status: 404,
            headers: {
              "Content-Type": "text/plain; charset=utf-8",
              "X-Content-Type-Options": "nosniff",
            },
          });
        }
        const indexPath = path.join(canonRoot, "index.html");
        const canonIndex = await fs.promises.realpath(indexPath);
        if (!isWithinRoot(canonRoot, canonIndex)) {
          return new Response("Forbidden", { status: 403 });
        }
        targetPath = canonIndex;
      }

      const body = await fs.promises.readFile(targetPath);
      const ext = path.extname(targetPath).toLowerCase();
      const contentType = MIME_BY_EXT[ext] ?? "application/octet-stream";
      const headers: Record<string, string> = {
        "Content-Type": contentType,
        "Content-Security-Policy": appCsp,
        "X-Content-Type-Options": "nosniff",
      };
      if (ext === ".html" || ext === ".htm") {
        headers["Cache-Control"] = "no-store";
      } else if (isImmutableAsset) {
        headers["Cache-Control"] = IMMUTABLE_CACHE_CONTROL;
        assetCache.set(relPath, { body, contentType });
      }
      return new Response(new Uint8Array(body), { status: 200, headers });
    } catch {
      return new Response("未找到前端构建产物", { status: 404 });
    }
  };
}
