// 只存在本 Link 的偏好（持久化到本地）：主题、字号、发送键、可拖动尺寸、置顶与上次新建会话的选择。

import { useEffect } from "react";
import { create } from "zustand";
import { persist } from "zustand/middleware";
import type { PermissionMode, ProviderKind } from "./types";

export type ThemePref = "system" | "light" | "dark";
export type SendKey = "enter" | "mod";

export interface NotifyPrefs {
  approval: boolean;
  done: boolean;
  failed: boolean;
  sound: boolean;
}

export interface LastChoice {
  provider: ProviderKind;
  accountId: string | null;
  model: string | null;
  effort: string | null;
  fast: boolean;
  thinking: boolean;
  permission: PermissionMode;
  dir: string | null;
}

interface Prefs {
  theme: ThemePref;
  fontScale: number;
  sendKey: SendKey;
  sideWidth: number;
  panelWidth: number;
  inputMin: number;
  pinned: string[];
  /** 上次选中的 Hub 编号（重启后自动回到该 Hub）。 */
  lastHubId: string | null;
  notify: NotifyPrefs;
  last: LastChoice;
  /** 按 Hub 隔离的「上次新建会话选择」，防止多台电脑间目录与账号串台。 */
  lastByHub: Record<string, LastChoice>;
  set: (patch: Partial<Omit<Prefs, "set" | "setNotify" | "togglePin" | "setLastForHub">>) => void;
  setNotify: (patch: Partial<NotifyPrefs>) => void;
  togglePin: (sessionId: string) => void;
  setLastForHub: (hubId: string | null, next: LastChoice) => void;
}

export const SIZE = {
  side: { def: 268, min: 220, max: 440 },
  panel: { def: 420, min: 320 },
} as const;

const DEFAULT_NOTIFY: NotifyPrefs = {
  approval: true,
  done: true,
  failed: true,
  sound: false,
};

const DEFAULT_LAST: LastChoice = {
  provider: "cursor",
  accountId: null,
  model: null,
  effort: null,
  fast: false,
  thinking: false,
  permission: "auto",
  dir: null,
};

function mergeChoice(raw: Partial<LastChoice> | undefined, base: LastChoice): LastChoice {
  if (!raw || typeof raw !== "object") return { ...base };
  return {
    provider: raw.provider ?? base.provider,
    accountId: raw.accountId ?? null,
    model: raw.model ?? null,
    effort: raw.effort ?? null,
    fast: Boolean(raw.fast),
    thinking: Boolean(raw.thinking),
    permission: raw.permission ?? base.permission,
    dir: raw.dir ?? null,
  };
}

/** 结合当前 Hub 历史与全局默认偏好生成新建会话初始值（纯函数，避免在 Zustand selector 中构造新引用）。 */
export function resolveLastChoice(
  hubChoice: Partial<LastChoice> | undefined,
  fallback: LastChoice,
): LastChoice {
  return hubChoice
    ? mergeChoice(hubChoice, DEFAULT_LAST)
    : { ...mergeChoice(fallback, DEFAULT_LAST), dir: null, accountId: null };
}

function mergePersistedPrefs(persisted: unknown, current: Prefs): Prefs {
  if (!persisted || typeof persisted !== "object") return current;
  const raw = persisted as Partial<Prefs>;
  const notify: NotifyPrefs =
    raw.notify && typeof raw.notify === "object"
      ? { ...DEFAULT_NOTIFY, ...raw.notify }
      : { ...DEFAULT_NOTIFY };
  const last = mergeChoice(raw.last, DEFAULT_LAST);
  const lastByHub: Record<string, LastChoice> = {};
  if (raw.lastByHub && typeof raw.lastByHub === "object") {
    for (const [id, item] of Object.entries(raw.lastByHub)) {
      lastByHub[id] = mergeChoice(item, DEFAULT_LAST);
    }
  }
  const pinned = Array.isArray(raw.pinned)
    ? raw.pinned.filter((x): x is string => typeof x === "string")
    : current.pinned;
  return {
    ...current,
    theme: raw.theme === "light" || raw.theme === "dark" ? raw.theme : "system",
    fontScale:
      typeof raw.fontScale === "number" && Number.isFinite(raw.fontScale)
        ? raw.fontScale
        : current.fontScale,
    sendKey: raw.sendKey === "mod" ? "mod" : "enter",
    sideWidth:
      typeof raw.sideWidth === "number" && Number.isFinite(raw.sideWidth)
        ? raw.sideWidth
        : current.sideWidth,
    panelWidth:
      typeof raw.panelWidth === "number" && Number.isFinite(raw.panelWidth)
        ? raw.panelWidth
        : current.panelWidth,
    inputMin:
      typeof raw.inputMin === "number" && Number.isFinite(raw.inputMin)
        ? raw.inputMin
        : current.inputMin,
    lastHubId: typeof raw.lastHubId === "string" ? raw.lastHubId : null,
    pinned,
    notify,
    last,
    lastByHub,
  };
}

export const usePrefs = create<Prefs>()(
  persist(
    (set) => ({
      theme: "system",
      fontScale: 1,
      sendKey: "enter",
      sideWidth: SIZE.side.def,
      panelWidth: SIZE.panel.def,
      inputMin: 0,
      pinned: [],
      lastHubId: null,
      notify: { ...DEFAULT_NOTIFY },
      last: { ...DEFAULT_LAST },
      lastByHub: {},
      set: (patch) => set(patch),
      setNotify: (patch) => set((s) => ({ notify: { ...s.notify, ...patch } })),
      togglePin: (sessionId) =>
        set((s) => ({
          pinned: s.pinned.includes(sessionId)
            ? s.pinned.filter((id) => id !== sessionId)
            : [sessionId, ...s.pinned],
        })),
      setLastForHub: (hubId, next) =>
        set((s) => ({
          last: next,
          lastByHub: hubId ? { ...s.lastByHub, [hubId]: next } : s.lastByHub,
        })),
    }),
    {
      name: "meshagent.prefs",
      version: 2,
      merge: mergePersistedPrefs,
    },
  ),
);

/** 把主题、字号与可拖动尺寸同步到根元素（仅订阅样式字段，避免置顶/切 Hub 触发根组件重绘）。 */
export function useApplyPrefs() {
  const theme = usePrefs((s) => s.theme);
  const fontScale = usePrefs((s) => s.fontScale);
  const sideWidth = usePrefs((s) => s.sideWidth);
  const panelWidth = usePrefs((s) => s.panelWidth);
  const inputMin = usePrefs((s) => s.inputMin);

  useEffect(() => {
    const media = window.matchMedia("(prefers-color-scheme: dark)");
    const apply = () => {
      document.documentElement.dataset.theme =
        theme === "system" ? (media.matches ? "dark" : "light") : theme;
    };
    apply();
    media.addEventListener("change", apply);
    return () => media.removeEventListener("change", apply);
  }, [theme]);

  useEffect(() => {
    const root = document.documentElement.style;
    root.setProperty("--fz", String(fontScale));
    root.setProperty("--side-w", `${sideWidth}px`);
    root.setProperty("--panel-w", `${panelWidth}px`);
    root.setProperty("--input-min", `${inputMin}px`);
  }, [fontScale, sideWidth, panelWidth, inputMin]);
}
