// 向 Hub 同步本客户端的聚焦会话、前台活跃态与桌面端身份（仅用于多端防重通知，绝不丢弃任何正文流事件）。

import type { ClientBridge } from "../bridge/interface";
import { NARROW_MEDIA_QUERY } from "./format";
import { isViewingSession, useMesh } from "./store";

/** 订阅连接状态、当前会话与页面可见性，去重上报 `Command::SetFocus` 到 Hub。 */
export function bindHubFocusSync(bridge: ClientBridge): () => void {
  const desktop = !bridge.capabilities.nativeBackgroundNotify;
  let lastKey: string | null = null;
  let pageHidden = false;

  const push = (forceInactive = false) => {
    const s = useMesh.getState();
    if (!s.hubId || s.connection.state !== "connected") {
      lastKey = null;
      return;
    }
    const docVisible = typeof document === "undefined" || !document.hidden;
    const winFocused =
      !desktop || typeof document === "undefined" || typeof document.hasFocus !== "function"
        ? true
        : document.hasFocus();
    const active = !forceInactive && !pageHidden && docVisible && winFocused;
    const sessionId = active && s.activeId && isViewingSession(s, s.activeId) ? s.activeId : null;
    const connGen = s.connection.connGen ?? "";
    const key = `${s.hubId}\0${connGen}\0${sessionId ?? ""}\0${active ? "1" : "0"}`;
    if (lastKey === key) return;
    lastKey = key;
    void bridge
      .invoke(s.hubId, {
        type: "set_focus",
        session_id: sessionId,
        active,
        desktop,
      })
      .catch(() => {
        if (lastKey === key) lastKey = null;
      });
  };

  const onVisible = () => push();
  const onBlur = () => {
    if (desktop) push();
  };
  const onPageHide = () => {
    pageHidden = true;
    push(true);
  };
  const onPageShow = () => {
    pageHidden = false;
    push();
  };

  const offStore = useMesh.subscribe((state, prev) => {
    const prevConnGen = prev.connection.state === "connected" ? prev.connection.connGen : undefined;
    const nextConnGen =
      state.connection.state === "connected" ? state.connection.connGen : undefined;
    if (
      state.hubId !== prev.hubId ||
      state.connection.state !== prev.connection.state ||
      nextConnGen !== prevConnGen ||
      state.activeId !== prev.activeId ||
      state.mode !== prev.mode ||
      state.narrowView !== prev.narrowView
    ) {
      push();
    }
  });
  const narrow =
    typeof window !== "undefined" ? window.matchMedia?.(NARROW_MEDIA_QUERY) : undefined;
  if (typeof document !== "undefined") document.addEventListener("visibilitychange", onVisible);
  if (typeof window !== "undefined") {
    window.addEventListener("focus", onVisible);
    window.addEventListener("blur", onBlur);
    window.addEventListener("pagehide", onPageHide);
    window.addEventListener("pageshow", onPageShow);
  }
  narrow?.addEventListener?.("change", onVisible);
  push();

  return () => {
    offStore();
    if (typeof document !== "undefined")
      document.removeEventListener("visibilitychange", onVisible);
    if (typeof window !== "undefined") {
      window.removeEventListener("focus", onVisible);
      window.removeEventListener("blur", onBlur);
      window.removeEventListener("pagehide", onPageHide);
      window.removeEventListener("pageshow", onPageShow);
    }
    narrow?.removeEventListener?.("change", onVisible);
  };
}
