// 前端入口：选定通信桥并建立 Hub 连接，同步本地偏好，渲染带异常隔离边界的应用骨架。

import { useEffect } from "react";
import { loadBridge } from "./bridge";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { isEditableTarget, isNativeImeEvent } from "./components/keys";
import { startConnection } from "./state/connection";
import { reportError } from "./state/errors";
import { refreshHub } from "./state/hubSync";
import { useApplyPrefs } from "./state/prefs";
import { createEmptyHubState, useMesh } from "./state/store";
import { AppShell } from "./views/AppShell";

const KB_NAV_KEYS = new Set([
  "Tab",
  "ArrowUp",
  "ArrowDown",
  "ArrowLeft",
  "ArrowRight",
  "Home",
  "End",
]);

/** 仅在真实键盘导航时开启全局焦点环标记，触屏/鼠标点击或程序化 .focus() 绝不挂出残留蓝框。 */
function useKeyboardFocusModality() {
  useEffect(() => {
    const root = document.documentElement;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.metaKey || e.ctrlKey || e.altKey || isNativeImeEvent(e)) return;
      if (!KB_NAV_KEYS.has(e.key)) return;
      if (e.key !== "Tab" && isEditableTarget(e.target)) return;
      root.dataset.kbFocus = "1";
    };
    const clear = () => {
      delete root.dataset.kbFocus;
    };
    const onVis = () => {
      if (document.hidden) clear();
    };
    window.addEventListener("keydown", onKeyDown, true);
    window.addEventListener("pointerdown", clear, true);
    window.addEventListener("mousedown", clear, true);
    window.addEventListener("touchstart", clear, true);
    window.addEventListener("blur", clear);
    document.addEventListener("visibilitychange", onVis);
    return () => {
      window.removeEventListener("keydown", onKeyDown, true);
      window.removeEventListener("pointerdown", clear, true);
      window.removeEventListener("mousedown", clear, true);
      window.removeEventListener("touchstart", clear, true);
      window.removeEventListener("blur", clear);
      document.removeEventListener("visibilitychange", onVis);
      clear();
    };
  }, []);
}

const SCROLL_HIDE_DELAY_MS = 800;
const USER_SCROLL_WINDOW_MS = 700;
const SCROLL_KEYS = new Set(["ArrowUp", "ArrowDown", "PageUp", "PageDown", "Home", "End", " "]);

/** 仅在用户主动滑动/滚轮/拖拽期间为目标滚动容器挂出 data-scrolling="1"，平时默认隐藏滚动条且不被自动跟底闪烁打扰。 */
function useScrollActivityVisibility() {
  useEffect(() => {
    const timers = new Map<HTMLElement, ReturnType<typeof setTimeout>>();
    let lastUserScrollAt = 0;
    let pointerDown = false;
    const markUserScroll = () => {
      lastUserScrollAt = Date.now();
    };
    const onPointerDown = () => {
      pointerDown = true;
      markUserScroll();
    };
    const onPointerUp = () => {
      pointerDown = false;
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (SCROLL_KEYS.has(e.key) && !isEditableTarget(e.target)) markUserScroll();
    };
    const onScroll = (e: Event) => {
      const target = e.target;
      if (!(target instanceof HTMLElement)) return;
      if (!pointerDown && Date.now() - lastUserScrollAt > USER_SCROLL_WINDOW_MS) return;
      if (target.dataset.scrolling !== "1") target.dataset.scrolling = "1";
      const prev = timers.get(target);
      if (prev !== undefined) clearTimeout(prev);
      timers.set(
        target,
        setTimeout(() => {
          delete target.dataset.scrolling;
          timers.delete(target);
        }, SCROLL_HIDE_DELAY_MS),
      );
    };
    window.addEventListener("wheel", markUserScroll, { capture: true, passive: true });
    window.addEventListener("touchmove", markUserScroll, { capture: true, passive: true });
    window.addEventListener("pointerdown", onPointerDown, true);
    window.addEventListener("pointerup", onPointerUp, true);
    window.addEventListener("pointercancel", onPointerUp, true);
    window.addEventListener("blur", onPointerUp);
    window.addEventListener("keydown", onKeyDown, true);
    window.addEventListener("scroll", onScroll, { capture: true, passive: true });
    return () => {
      window.removeEventListener("wheel", markUserScroll, true);
      window.removeEventListener("touchmove", markUserScroll, true);
      window.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("pointerup", onPointerUp, true);
      window.removeEventListener("pointercancel", onPointerUp, true);
      window.removeEventListener("blur", onPointerUp);
      window.removeEventListener("keydown", onKeyDown, true);
      window.removeEventListener("scroll", onScroll, true);
      for (const [el, timer] of timers) {
        clearTimeout(timer);
        delete el.dataset.scrolling;
      }
      timers.clear();
    };
  }, []);
}

function PrefsSync() {
  useApplyPrefs();
  useKeyboardFocusModality();
  useScrollActivityVisibility();
  return null;
}

export function App() {
  useEffect(() => {
    let active = true;
    let stop: (() => void) | undefined;
    void loadBridge()
      .then((bridge) => {
        if (active) stop = startConnection(bridge);
      })
      .catch((err: unknown) => {
        if (active) reportError(err);
      });
    return () => {
      active = false;
      stop?.();
    };
  }, []);
  return (
    <ErrorBoundary
      onReset={() => {
        const prev = useMesh.getState();
        const wasConnected = prev.connection.state === "connected";
        useMesh.setState({
          ...createEmptyHubState(),
          sessionLoadGen: prev.sessionLoadGen + 1,
          newChat: null,
          dialog: null,
          lightbox: null,
          settingsPage: null,
          mode: "chat",
          narrowView: "list",
        });
        if (wasConnected) void refreshHub(true).catch((err: unknown) => reportError(err));
      }}
    >
      <PrefsSync />
      <AppShell />
    </ErrorBoundary>
  );
}
