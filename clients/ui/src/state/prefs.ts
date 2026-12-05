// Link 本地偏好存储与轻量格式化工具（主题、字号、发送快捷键、置顶、拖动尺寸与时间格式）。

import type { LastUsedPreset, ThemePref } from "./types";

export type SendKeyPref = "enter" | "mod";

const DEFAULT_PRESET: LastUsedPreset = {
  provider: "cursor",
  model: "grok-4.7",
  effort: "medium",
  fast: false,
  permission: "auto",
};

export function lsGet(key: string): string | null {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

export function lsSet(key: string, value: string) {
  try {
    localStorage.setItem(key, value);
  } catch {
    // 隐私模式或存储受限时忽略。
  }
}

export function querySystemDark(): boolean {
  return typeof window !== "undefined" && window.matchMedia("(prefers-color-scheme: dark)").matches;
}

export function readThemePref(): ThemePref {
  const val = lsGet("meshagent.theme");
  return val === "light" || val === "dark" || val === "system" ? val : "system";
}

export function writeThemePref(pref: ThemePref) {
  lsSet("meshagent.theme", pref);
}

export function readFontScale(): number {
  const raw = parseFloat(lsGet("meshagent.fz") ?? "");
  return Number.isFinite(raw) && raw >= 0.85 && raw <= 1.3 ? raw : 1;
}

export function writeFontScale(scale: number) {
  lsSet("meshagent.fz", String(scale));
}

export function readSendKey(): SendKeyPref {
  return lsGet("meshagent.sendKey") === "mod" ? "mod" : "enter";
}

export function writeSendKey(key: SendKeyPref) {
  lsSet("meshagent.sendKey", key);
}

export function readPinnedIds(): string[] {
  try {
    const raw = lsGet("meshagent.pinned");
    if (!raw) return [];
    const parsed = JSON.parse(raw) as unknown;
    return Array.isArray(parsed) ? parsed.filter((v): v is string => typeof v === "string") : [];
  } catch {
    return [];
  }
}

export function writePinnedIds(ids: string[]) {
  lsSet("meshagent.pinned", JSON.stringify(ids));
}

export function readPreset(): LastUsedPreset {
  try {
    const raw = lsGet("meshagent.last_preset");
    if (!raw) return DEFAULT_PRESET;
    const parsed = JSON.parse(raw) as Partial<LastUsedPreset>;
    if (parsed.provider && parsed.model) {
      return {
        provider: parsed.provider,
        model: parsed.model,
        effort: parsed.effort ?? null,
        fast: Boolean(parsed.fast),
        permission: parsed.permission === "ask" ? "ask" : "auto",
      };
    }
  } catch {
    // 忽略损坏的本地缓存。
  }
  return DEFAULT_PRESET;
}

export function writePreset(preset: LastUsedPreset) {
  lsSet("meshagent.last_preset", JSON.stringify(preset));
}

export function formatShortTime(ts: number): string {
  const diff = Math.max(0, Date.now() - ts);
  const mins = Math.floor(diff / 60_000);
  if (mins < 1) return "刚刚";
  if (mins < 60) return `${mins}m`;
  const hours = Math.floor(mins / 60);
  if (hours < 24) return `${hours}h`;
  return `${Math.floor(hours / 24)}d`;
}

export function formatDuration(ms: number): string {
  if (ms < 1000) return `${ms}ms`;
  const secs = ms / 1000;
  if (secs < 60) return `${secs.toFixed(1)}s`;
  const m = Math.floor(secs / 60);
  const s = Math.round(secs % 60);
  return `${m}m${s}s`;
}

export function shortTokens(n: number): string {
  if (n >= 1_000_000) return `${Math.round(n / 100_000) / 10}M`;
  if (n >= 1000) return `${Math.round(n / 100) / 10}k`;
  return String(n);
}

export function formatClock(ts: number): string {
  return new Date(ts).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

export function formatStamp(ts: number): string {
  const d = new Date(ts);
  const today = new Date();
  const sameDay =
    d.getFullYear() === today.getFullYear() &&
    d.getMonth() === today.getMonth() &&
    d.getDate() === today.getDate();
  return sameDay ? formatClock(ts) : `${d.getMonth() + 1}月${d.getDate()}日 ${formatClock(ts)}`;
}

export function shortPath(path: string): string {
  return path.replace(/^\/Users\/[^/]+/, "~");
}

export function tailPath(path: string, segments = 3): string {
  const shortened = shortPath(path);
  const parts = shortened.split("/").filter(Boolean);
  if (parts.length <= segments) return shortened;
  return `…/${parts.slice(-segments).join("/")}`;
}

export function folderName(path: string): string {
  const clean = path.replace(/\/+$/, "");
  const idx = clean.lastIndexOf("/");
  return idx >= 0 ? clean.slice(idx + 1) || clean : clean;
}

export function readFileBase64(file: File): Promise<string | null> {
  return new Promise((resolve) => {
    const reader = new FileReader();
    reader.onload = () => {
      const result = typeof reader.result === "string" ? reader.result : "";
      const comma = result.indexOf(",");
      resolve(comma >= 0 ? result.slice(comma + 1) : null);
    };
    reader.onerror = () => resolve(null);
    reader.readAsDataURL(file);
  });
}
