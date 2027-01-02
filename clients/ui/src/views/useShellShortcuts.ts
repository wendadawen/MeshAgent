// 应用骨架全局键盘快捷键 Hook（从 AppShell.tsx 拆出保持单文件精简）：会话乒乓、Mod+K 快切、Mod+P 快开文件、待处理跳转、后退前进与布局操作。

import { useEffect, type Dispatch, type SetStateAction } from "react";
import { isEditableTarget, isNativeImeEvent } from "../components/keys";
import { openNewChat, selectSession } from "../state/actions";
import { capabilities } from "../state/connection";
import { isInteractive } from "../state/reconnectGrace";
import { sessionById } from "../state/sessionIndex";
import { stepTrail } from "../state/sessionTrail";
import { useMesh } from "../state/store";
import { getNextTriageSession, getPingPongTarget } from "../state/triage";
import { openSettings, togglePanelMaximized } from "../state/ui";
import { navigateBack } from "./useSwipeNav";

export function useShellShortcuts(opts: {
  narrow: boolean;
  quickOpen: boolean;
  quickFileOpen: boolean;
  setQuickOpen: Dispatch<SetStateAction<boolean>>;
  setQuickFileOpen: Dispatch<SetStateAction<boolean>>;
  setCollapsed: (next: boolean | ((v: boolean) => boolean)) => void;
}) {
  const { narrow, quickOpen, quickFileOpen, setQuickOpen, setQuickFileOpen, setCollapsed } = opts;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.repeat || isNativeImeEvent(e)) return;
      const isMacPlatform = capabilities().platform === "macos";
      const mod = isMacPlatform ? e.metaKey && !e.ctrlKey : e.ctrlKey && !e.metaKey;
      const key = e.key.toLowerCase();
      const s = useMesh.getState();
      const hasFullscreenOverlay = () =>
        Boolean(document.querySelector("[data-fullscreen-overlay]"));
      const hasModalDialog = () => Boolean(document.querySelector('[role="dialog"]'));
      const hasPopover = () => Boolean(document.querySelector("[data-mesh-popover]"));

      // Ctrl+Tab 在最近两个会话间快速乒乓切回（Mac 与其他平台均用物理 Ctrl+Tab，避免冲突系统 Cmd+Tab）。
      if (e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey && e.key === "Tab") {
        if (
          s.dialog ||
          s.lightbox ||
          quickOpen ||
          quickFileOpen ||
          hasFullscreenOverlay() ||
          hasModalDialog() ||
          hasPopover()
        ) {
          return;
        }
        const targetId = getPingPongTarget(s.sessions, s.activeId);
        if (!targetId) return;
        e.preventDefault();
        selectSession(targetId);
        return;
      }

      // Mod+K 唤出 / 关闭会话快切面板（与快开文件互斥，避免双弹层叠加）。
      if (mod && !e.shiftKey && !e.altKey && key === "k") {
        if (
          s.dialog ||
          s.lightbox ||
          hasFullscreenOverlay() ||
          (!quickOpen && !quickFileOpen && (hasModalDialog() || hasPopover()))
        ) {
          return;
        }
        e.preventDefault();
        setQuickFileOpen(false);
        setQuickOpen((v) => !v);
        return;
      }

      // Mod+P 唤出 / 关闭全局快开文件弹层（按平台取 mod，避免 macOS 上劫持 Ctrl+P 光标上移）。
      if (mod && !e.shiftKey && !e.altKey && key === "p") {
        if (
          s.dialog ||
          s.lightbox ||
          hasFullscreenOverlay() ||
          (!quickFileOpen && !quickOpen && (hasModalDialog() || hasPopover()))
        ) {
          return;
        }
        const activeSession = s.activeId ? sessionById(s.sessions, s.activeId) : undefined;
        const canOpen =
          s.mode === "chat" && Boolean(activeSession?.cwd) && s.connection.state === "connected";
        if (!quickFileOpen && !canOpen) return;
        e.preventDefault();
        setQuickOpen(false);
        setQuickFileOpen((v) => !v);
        return;
      }

      if (
        quickOpen ||
        quickFileOpen ||
        hasModalDialog() ||
        hasFullscreenOverlay() ||
        hasPopover()
      ) {
        return;
      }

      // Mod+Shift+J 一键跳到下一待处理会话。
      if (mod && e.shiftKey && !e.altKey && key === "j") {
        const next = getNextTriageSession(s.sessions, s.activeId);
        if (!next) return;
        e.preventDefault();
        selectSession(next.session.id);
        return;
      }

      // Mod+Alt+E 切换桌面端右侧工作区最大化 / 还原（优先匹配物理键位 KeyE，兼容 macOS Option+E 死键）。
      // Windows/Linux 的 AltGr+E 会触发 AltGraph 修饰态或产出 € 等非 e 字符，仅放行真实 AltGraph/字符输入，避免误杀 Ctrl+Alt+E。
      const isAltGraph = typeof e.getModifierState === "function" && e.getModifierState("AltGraph");
      const producesAltChar = !isMacPlatform && e.key.length === 1 && key !== "e";
      const isKeyE = e.code === "KeyE" || key === "e";
      if (
        mod &&
        e.altKey &&
        !isAltGraph &&
        !producesAltChar &&
        !e.shiftKey &&
        isKeyE &&
        !narrow &&
        s.mode === "chat" &&
        s.activeId
      ) {
        e.preventDefault();
        togglePanelMaximized(s.activeId);
        return;
      }

      if (!mod || e.shiftKey || e.altKey) return;
      // 按物理键位认，中文输入法下方括号会变成【】。
      if (e.code === "BracketLeft" || e.code === "BracketRight") {
        if (s.dialog || s.lightbox) return;
        e.preventDefault();
        const inPanel = Boolean(document.activeElement?.closest("[data-workspace-panel]"));
        if (e.code === "BracketLeft") navigateBack(narrow, inPanel);
        else stepTrail(1);
      } else if (key === "n" && s.hubId && isInteractive(s) && !s.dialog && !s.lightbox) {
        e.preventDefault();
        openNewChat();
      } else if (
        key === "b" &&
        !narrow &&
        !isEditableTarget(e.target) &&
        !s.dialog &&
        !s.lightbox
      ) {
        e.preventDefault();
        setCollapsed((v) => !v);
      } else if (key === "," && !s.dialog && !s.lightbox) {
        e.preventDefault();
        openSettings();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [narrow, quickOpen, quickFileOpen, setQuickOpen, setQuickFileOpen, setCollapsed]);
}
