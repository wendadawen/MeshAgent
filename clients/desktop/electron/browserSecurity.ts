// 内置浏览器安全守卫：分区权限全拒绝、下载兜底拦截、协议白名单、云元数据与本机敏感端口 SSRF 阻断。

import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import type { Session } from "electron";
import { classifyHost } from "./browserHostPolicy.js";

export const BROWSER_PARTITION = "persist:meshagent-browser";
export const DEFAULT_HUB_PORT = 39771;

// 已知本机敏感端口（SSH、Docker、etcd、常见数据库、Chromium/Node 调试端口与 Hub 默认端口）。
const KNOWN_SENSITIVE_LOOPBACK_PORTS: readonly number[] = [
  22,
  2375,
  2376,
  2379,
  2380,
  3306,
  5432,
  5984,
  6379,
  9222,
  9229,
  9333,
  11211,
  27017,
  DEFAULT_HUB_PORT,
];

const installedSessions = new WeakSet<Session>();

export function defaultHubDataDir(): string {
  const custom = process.env.MESHAGENT_HOME?.trim();
  if (custom) return custom;
  const home = process.env.HOME || process.env.USERPROFILE || os.homedir();
  return path.join(home, ".meshagent", "v4");
}

function parsePort(raw: unknown): number | null {
  if (
    typeof raw === "number" &&
    Number.isInteger(raw) &&
    raw > 0 &&
    raw <= 65535
  ) {
    return raw;
  }
  if (typeof raw === "string" && /^\d+$/.test(raw)) {
    const port = Number.parseInt(raw, 10);
    return Number.isInteger(port) && port > 0 && port <= 65535 ? port : null;
  }
  return null;
}

function extractPortFromListenAddr(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (trimmed.startsWith("[")) {
    const closeIdx = trimmed.indexOf("]");
    if (closeIdx < 0 || trimmed[closeIdx + 1] !== ":") return null;
    return parsePort(trimmed.slice(closeIdx + 2));
  }
  const colonIdx = trimmed.lastIndexOf(":");
  if (colonIdx < 0) return null;
  return parsePort(trimmed.slice(colonIdx + 1));
}

export function readHubPortFromDiscovery(
  hubDataDir = defaultHubDataDir(),
): number | null {
  try {
    const raw = fs.readFileSync(path.join(hubDataDir, "server.json"), "utf8");
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null) return null;
    const record = parsed as Record<string, unknown>;
    if (typeof record.listen_addr === "string") {
      const fromListen = extractPortFromListenAddr(record.listen_addr);
      if (fromListen !== null) return fromListen;
    }
    if (typeof record.ws_url === "string") {
      const url = new URL(record.ws_url);
      return parsePort(url.port);
    }
  } catch {
    return null;
  }
  return null;
}

/** 动态维护内置浏览器禁止访问的回环端口集合（实时覆盖调试端口、CDP 代理端口、Hub 端口与动态内部端口）。 */
export class BlockedPortRegistry {
  private readonly portSet = new Set<number>(KNOWN_SENSITIVE_LOOPBACK_PORTS);
  private readonly dynamicHubPorts = new Set<number>();
  private upstreamPort: number | null = null;
  private cdpProxyPort: number | null = null;
  private hubPort: number | null = null;

  constructor(hubDataDir = defaultHubDataDir()) {
    this.hubPort = readHubPortFromDiscovery(hubDataDir);
    if (this.hubPort !== null) this.portSet.add(this.hubPort);
  }

  private rebuild(): void {
    this.portSet.clear();
    for (const p of KNOWN_SENSITIVE_LOOPBACK_PORTS) this.portSet.add(p);
    if (this.upstreamPort !== null) this.portSet.add(this.upstreamPort);
    if (this.cdpProxyPort !== null) this.portSet.add(this.cdpProxyPort);
    if (this.hubPort !== null) this.portSet.add(this.hubPort);
    for (const p of this.dynamicHubPorts) this.portSet.add(p);
  }

  setUpstreamPort(port: number | null): void {
    this.upstreamPort = parsePort(port);
    this.rebuild();
  }

  setCdpProxyPort(port: number | null): void {
    this.cdpProxyPort = parsePort(port);
    this.rebuild();
  }

  setHubPort(port: number | null): void {
    this.hubPort = parsePort(port);
    this.rebuild();
  }

  setDynamicHubPorts(ports: Iterable<number>): void {
    this.dynamicHubPorts.clear();
    for (const raw of ports) {
      const valid = parsePort(raw);
      if (valid !== null) this.dynamicHubPorts.add(valid);
    }
    this.rebuild();
  }

  addDynamicHubPort(port: number): void {
    const valid = parsePort(port);
    if (valid === null) return;
    this.dynamicHubPorts.add(valid);
    this.portSet.add(valid);
  }

  refreshHubPort(hubDataDir = defaultHubDataDir()): void {
    this.setHubPort(readHubPortFromDiscovery(hubDataDir));
  }

  ports(): ReadonlySet<number> {
    return this.portSet;
  }
}

function hasForbiddenCtrlOrWs(s: string): boolean {
  for (let i = 0; i < s.length; i += 1) {
    const c = s.charCodeAt(i);
    if (c <= 0x20 || c === 0x7f) return true;
  }
  return false;
}

export interface UrlCheckOptions {
  isFrame?: boolean;
  resourceType?: string;
}

/** 判断 URL 是否应被内置浏览器阻断（默认严格仅放行安全 http/https，子资源按类型收口）。 */
export function isBlockedBrowserUrl(
  raw: string,
  blockedPorts: ReadonlySet<number>,
  options: UrlCheckOptions = {},
): boolean {
  const isFrame = options.isFrame ?? true;
  const resourceType = options.resourceType;
  if (!raw || hasForbiddenCtrlOrWs(raw)) return true;
  if (raw === "about:blank") return false;
  if (raw === "about:srcdoc" && resourceType === "subFrame") return false;

  let parsed: URL;
  try {
    parsed = new URL(raw);
  } catch {
    return true;
  }

  const scheme = parsed.protocol;
  if (scheme === "data:" || scheme === "blob:") {
    return (
      isFrame ||
      !resourceType ||
      resourceType === "mainFrame" ||
      resourceType === "subFrame"
    );
  }
  const isWs = scheme === "ws:" || scheme === "wss:";
  if (isWs && (isFrame || resourceType !== "webSocket")) {
    return true;
  }
  if (scheme !== "http:" && scheme !== "https:" && !isWs) {
    return true;
  }

  const hostClass = classifyHost(parsed.hostname);
  if (hostClass === "forbidden") return true;
  if (hostClass === "loopback") {
    const defaultPort = scheme === "https:" || scheme === "wss:" ? 443 : 80;
    const effectivePort = parsed.port
      ? Number.parseInt(parsed.port, 10)
      : defaultPort;
    if (
      !Number.isInteger(effectivePort) ||
      effectivePort <= 0 ||
      blockedPorts.has(effectivePort)
    ) {
      return true;
    }
  }
  return false;
}

export function sanitizeNavigationUrl(
  raw: string | undefined,
  blockedPorts: ReadonlySet<number> = new Set(KNOWN_SENSITIVE_LOOPBACK_PORTS),
): string {
  const trimmed = (raw ?? "").trim();
  if (!trimmed || trimmed === "about:blank") return "about:blank";
  let candidate = trimmed;
  const looksLocal = /^(localhost|127\.0\.0\.1|\[::1\])(?::\d+)?(\/|$)/i.test(
    candidate,
  );
  if (looksLocal) {
    candidate = `http://${candidate}`;
  } else if (!/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(candidate)) {
    candidate = `https://${candidate}`;
  }
  try {
    const parsed = new URL(candidate);
    if (
      (parsed.protocol === "http:" || parsed.protocol === "https:") &&
      !isBlockedBrowserUrl(parsed.href, blockedPorts, { isFrame: true })
    ) {
      return parsed.href;
    }
  } catch {
    return "about:blank";
  }
  return "about:blank";
}

/** 仅允许 Electron 原生独立开发者工具窗口（webContents.getType() === "remote"）加载内置 devtools:// 资源。 */
export function isAllowedDevToolsRequest(
  rawUrl: string,
  webContentsType: string | undefined,
): boolean {
  if (webContentsType !== "remote" || !rawUrl || hasForbiddenCtrlOrWs(rawUrl)) {
    return false;
  }
  return (
    rawUrl.startsWith("devtools://devtools/") ||
    rawUrl.startsWith("devtools://theme/")
  );
}

/**
 * 为内置浏览器分区安装幂等安全策略（权限全拒绝、阻止未授权自动下载、webRequest 拦截 SSRF 与非法协议）。
 * 主分区与隔离内存分区共用同一套防线。
 */
export function installBrowserPartitionSecurity(
  ses: Session,
  getBlockedPorts: () => ReadonlySet<number>,
): void {
  if (installedSessions.has(ses)) return;
  installedSessions.add(ses);

  // 默认拒绝一切权限请求与权限检查（剪贴板/摄像头/麦克风/定位/通知等）。
  ses.setPermissionRequestHandler((_wc, _permission, callback) => {
    callback(false);
  });
  ses.setPermissionCheckHandler(() => false);

  // 兜底阻断内置浏览器未授权自动下载，杜绝网页或自动化脚本任意写宿主机磁盘。
  ses.on("will-download", (event, item) => {
    event.preventDefault();
    try {
      item.cancel();
    } catch {
      // 忽略已终止下载项
    }
  });

  // 在发起网络请求前统一拦截非法协议、云元数据地址与本机敏感端口；放行原生开发者工具自身资源。
  ses.webRequest.onBeforeRequest((details, callback) => {
    if (
      isAllowedDevToolsRequest(details.url, details.webContents?.getType?.())
    ) {
      callback({});
      return;
    }
    const isFrame =
      details.resourceType === "mainFrame" ||
      details.resourceType === "subFrame";
    const blocked = isBlockedBrowserUrl(details.url, getBlockedPorts(), {
      isFrame,
      resourceType: details.resourceType,
    });
    callback(blocked ? { cancel: true } : {});
  });
}

/** 为每个托管 WebContents 挂载顶层/子框架导航与重定向拦截（含 will-navigate/will-frame-navigate/will-redirect）。 */
export function attachTabNavigationGuards(
  wc: Electron.WebContents,
  getBlockedPorts: () => ReadonlySet<number>,
): void {
  wc.on("will-navigate", (event, navUrl) => {
    if (isBlockedBrowserUrl(navUrl, getBlockedPorts(), { isFrame: true })) {
      event.preventDefault();
    }
  });
  wc.on("will-frame-navigate", (details) => {
    const resourceType = details.isMainFrame ? "mainFrame" : "subFrame";
    if (
      isBlockedBrowserUrl(details.url, getBlockedPorts(), {
        isFrame: true,
        resourceType,
      })
    ) {
      details.preventDefault();
    }
  });
  wc.on("will-redirect", (details) => {
    const resourceType = details.isMainFrame ? "mainFrame" : "subFrame";
    if (
      isBlockedBrowserUrl(details.url, getBlockedPorts(), {
        isFrame: true,
        resourceType,
      })
    ) {
      details.preventDefault();
    }
  });
}
