// Link 本地偏好存储与轻量格式化工具（主题偏好、上次新建预设与相对时间）。

import type { LastUsedPreset, ThemePref } from "./types";

const DEFAULT_PRESET: LastUsedPreset = {
  provider: "cursor",
  model: "grok-4.7",
  effort: "medium",
  fast: false,
  permission: "auto",
};

export function querySystemDark(): boolean {
  return typeof window !== "undefined" && window.matchMedia("(prefers-color-scheme: dark)").matches;
}

export function readThemePref(): ThemePref {
  try {
    const val = localStorage.getItem("meshagent.theme");
    return val === "light" || val === "dark" || val === "system" ? val : "system";
  } catch {
    return "system";
  }
}

export function writeThemePref(pref: ThemePref) {
  try {
    localStorage.setItem("meshagent.theme", pref);
  } catch {
    // 隐私模式写不进本地存储时忽略。
  }
}

export function readPreset(): LastUsedPreset {
  try {
    const raw = localStorage.getItem("meshagent.last_preset");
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
  try {
    localStorage.setItem("meshagent.last_preset", JSON.stringify(preset));
  } catch {
    // 忽略存储受限。
  }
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
  return n >= 1000 ? `${Math.round(n / 100) / 10}k` : String(n);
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
