// 向 Hub 同步本客户端的聚焦会话、前台活跃态、桌面端身份与高频流过滤模式（兼顾多端防重通知与省流过滤）。

import type { ClientBridge } from "../bridge/interface";
import type { StreamFilter } from "../protocol";
import { NARROW_MEDIA_QUERY } from "./format";
import { isViewingSession, useMesh } from "./store";
import { clearWatchedStreamSession, setWatchedStreamSession } from "./streamWatch";
import { isStatusBusy } from "./types";

function markStaleIfLoaded(sessionId: string) {
  useMesh.setState((s) => {
    const tl = s.timelines[sessionId];
    if (!tl?.loaded) return s;
    return { timelines: { ...s.timelines, [sessionId]: { ...tl, loaded: false } } };
  });
}

/** 订阅连接状态、当前会话与页面可见性，去重上报 `Command::SetFocus` 与省流 `StreamFilter` 到 Hub。 */
export function bindHubFocusSync(bridge: ClientBridge): () => void {
  const desktop = !bridge.capabilities.nativeBackgroundNotify;
  let lastKey: string | null = null;
  let pageHidden = false;
  let watched: string | null = null;
  let initialized = false;

  const push = (forceInactive = false) => {
    const s = useMesh.getState();
    if (!s.hubId || s.connection.state !== "connected") {
      lastKey = null;
      watched = null;
      clearWatchedStreamSession();
      return;
    }
    const docVisible = typeof document === "undefined" || !document.hidden;
    const winFocused =
      !desktop || typeof document === "undefined" || typeof document.hasFocus !== "function"
        ? true
        : document.hasFocus();
    const active = !forceInactive && !pageHidden && docVisible && winFocused;
    const sessionId = active && s.activeId && isViewingSession(s, s.activeId) ? s.activeId : null;
    // 桌面端始终订阅当前打开的会话（切窗不掉实时流）；移动端仅在前台直视会话时订阅，退回列表或切后台暂停正文流省 5G 流量。
    const nextWatched = desktop ? s.activeId : sessionId;
    const stream: StreamFilter = nextWatched
      ? { mode: "session", session_id: nextWatched }
      : { mode: "none" };
    const connGen = s.connection.connGen ?? "";
    const key = `${s.hubId}\0${connGen}\0${sessionId ?? ""}\0${active ? "1" : "0"}\0${nextWatched ?? ""}`;
    if (lastKey === key) return;

    const wasInitialized = initialized;
    const prevWatched = watched;
    initialized = true;
    watched = nextWatched;
    setWatchedStreamSession(nextWatched);
    if (wasInitialized && prevWatched && prevWatched !== nextWatched) {
      const prevSess = s.sessions.find((x) => x.id === prevWatched);
      if (isStatusBusy(prevSess?.status)) {
        markStaleIfLoaded(prevWatched);
      }
    }

    lastKey = key;
    void bridge
      .invoke(s.hubId, {
        type: "set_focus",
        session_id: sessionId,
        active,
        desktop,
        stream,
      })
      .catch(() => {
        if (lastKey === key) lastKey = null;
      });

    // 从后台或列表页切回曾被置旧的会话，或切入后台运行中的会话时，标旧并递增 sessionLoadGen 驱动静默补齐（零闪屏）。
    if (wasInitialized && nextWatched && nextWatched !== prevWatched) {
      const nextSess = s.sessions.find((x) => x.id === nextWatched);
      const tl = useMesh.getState().timelines[nextWatched];
      if (tl?.loaded && isStatusBusy(nextSess?.status)) {
        markStaleIfLoaded(nextWatched);
        useMesh.setState((cur) => ({ sessionLoadGen: cur.sessionLoadGen + 1 }));
      } else if (tl && !tl.loaded) {
        useMesh.setState((cur) => ({ sessionLoadGen: cur.sessionLoadGen + 1 }));
      }
    }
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
    clearWatchedStreamSession();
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
