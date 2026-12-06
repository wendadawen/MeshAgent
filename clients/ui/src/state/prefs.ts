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
  treeHeight: number;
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

/** 结合当前 Hub 历史与全局默认偏好生成新建会话初始值（纯函数，避免在 Zustand selector 中构造新引用）。 */
export function resolveLastChoice(
  hubChoice: LastChoice | undefined,
  fallback: LastChoice,
): LastChoice {
  return hubChoice ?? { ...fallback, dir: null, accountId: null };
}

export const SIZE = {
  side: { def: 268, min: 220, max: 440 },
  panel: { def: 420, min: 320 },
  tree: { def: 220, min: 72 },
} as const;

export const usePrefs = create<Prefs>()(
  persist(
    (set) => ({
      theme: "system",
      fontScale: 1,
      sendKey: "enter",
      sideWidth: SIZE.side.def,
      panelWidth: SIZE.panel.def,
      treeHeight: SIZE.tree.def,
      inputMin: 0,
      pinned: [],
      lastHubId: null,
      notify: {
        approval: true,
        done: true,
        failed: true,
        sound: false,
      },
      last: {
        provider: "cursor",
        accountId: null,
        model: null,
        effort: null,
        fast: false,
        thinking: false,
        permission: "auto",
        dir: null,
      },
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
    { name: "meshagent.prefs" },
  ),
);

/** 把主题、字号与可拖动尺寸同步到根元素（CSS 变量与 data-theme）。 */
export function useApplyPrefs() {
  const { theme, fontScale, sideWidth, panelWidth, treeHeight, inputMin } = usePrefs();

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
    root.setProperty("--tree-h", `${treeHeight}px`);
    root.setProperty("--input-min", `${inputMin}px`);
  }, [fontScale, sideWidth, panelWidth, treeHeight, inputMin]);
}
