// 向 Hub 同步本客户端的聚焦会话、前台活跃态、桌面端身份与高频流过滤模式（兼顾多端防重通知与省流过滤）。

import type { ClientBridge } from "../bridge/interface";
import type { StreamFilter } from "../protocol";
import { NARROW_MEDIA_QUERY } from "./format";
import { isViewingSession, useMesh } from "./store";
import {
  beginStreamSwitch,
  clearWatchedStreamSession,
  confirmStreamWatch,
  confirmStreamWatchImmediate,
  finishStreamSwitch,
  setStreamUnwatched,
} from "./streamWatch";
import { clearPendingTimeline } from "./timelineCache";
import { isStatusBusy } from "./types";

function markStaleIfLoaded(sessionId: string) {
  clearPendingTimeline(sessionId);
  useMesh.setState((s) => {
    const tl = s.timelines[sessionId];
    if (!tl?.loaded) return s;
    return { timelines: { ...s.timelines, [sessionId]: { ...tl, loaded: false } } };
  });
}

function resolveWatchedSession(
  desktop: boolean,
  active: boolean,
  s: Pick<ReturnType<typeof useMesh.getState>, "activeId" | "mode" | "narrowView">,
): string | null {
  if (desktop) return s.activeId;
  // 移动端停留在当前会话（含查看其工作区文件/Git/网页）时保持正文流；仅在切后台、退回列表或进设置页时停流省 5G 流量。
  return active && s.mode === "chat" && s.narrowView !== "list" ? s.activeId : null;
}

export type FocusSyncCleanup = (() => void) & { onHostResume: () => void };

/** 订阅连接状态、当前会话与页面可见性，去重上报 `Command::SetFocus` 与省流 `StreamFilter` 到 Hub。 */
export function bindHubFocusSync(
  bridge: ClientBridge,
  flushPendingBatch?: () => void,
): FocusSyncCleanup {
  const desktop = !bridge.capabilities.nativeBackgroundNotify;
  let lastKey: string | null = null;
  let lastHubId: string | null = null;
  let lastConnKey: string | null = null;
  let pageHidden = false;
  let watched: string | null = null;
  let hadRestrictionOnConn = false;
  const unwatchedBaseline = new Map<string, number>();

  const recordUnwatched = (sessionId: string, updatedAt: number) => {
    if (!unwatchedBaseline.has(sessionId)) {
      unwatchedBaseline.set(sessionId, updatedAt);
    }
  };

  const push = (forceInactive = false) => {
    const s = useMesh.getState();
    if (s.hubId !== lastHubId) {
      lastHubId = s.hubId;
      unwatchedBaseline.clear();
    }
    if (!s.hubId || s.connection.state !== "connected") {
      if (watched) {
        const cur = s.sessions.find((x) => x.id === watched);
        recordUnwatched(watched, cur?.updated_at ?? 0);
      }
      lastKey = null;
      lastConnKey = null;
      watched = null;
      hadRestrictionOnConn = false;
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
    const nextWatched = resolveWatchedSession(desktop, active, s);
    const stream: StreamFilter = nextWatched
      ? { mode: "session", session_id: nextWatched }
      : { mode: "none" };
    const connGen = s.connection.connGen ?? "";
    const connKey = `${s.hubId}\0${connGen}`;
    const key = `${connKey}\0${sessionId ?? ""}\0${active ? "1" : "0"}\0${nextWatched ?? ""}`;
    if (lastKey === key) return;

    const isFreshConn = lastConnKey !== connKey;
    const prevWatched = isFreshConn ? null : watched;
    if (isFreshConn) {
      lastConnKey = connKey;
      hadRestrictionOnConn = false;
    }

    if (prevWatched && prevWatched !== nextWatched) {
      hadRestrictionOnConn = true;
      const prevSess = s.sessions.find((x) => x.id === prevWatched);
      recordUnwatched(prevWatched, prevSess?.updated_at ?? 0);
      const prevTl = s.timelines[prevWatched];
      if (isStatusBusy(prevSess?.status) || prevTl?.open !== null) {
        markStaleIfLoaded(prevWatched);
      }
    }

    watched = nextWatched;
    lastKey = key;
    const hubId = s.hubId;

    if (!nextWatched) {
      hadRestrictionOnConn = true;
      // 切后台/退列表时为所有已加载时间线记录离开基线，回前台后可精准感知离线/后台期变动。
      for (const [sid, tl] of Object.entries(s.timelines)) {
        if (!tl.loaded) continue;
        const sess = s.sessions.find((x) => x.id === sid);
        recordUnwatched(sid, sess?.updated_at ?? 0);
      }
      setStreamUnwatched();
      void bridge
        .invoke(hubId, { type: "set_focus", session_id: sessionId, active, desktop, stream })
        .catch(() => {
          if (lastKey === key) lastKey = null;
        });
      return;
    }

    // 仅当新连接从未启用过过滤且本次无需等待旧过滤流排空时才立即确认；否则必须等 Hub 确认 SetFocus 并刷空预聚焦事件后再放行。
    const needsConfirm = hadRestrictionOnConn && nextWatched !== prevWatched;
    if (!needsConfirm) {
      confirmStreamWatchImmediate(nextWatched);
      const baseline = unwatchedBaseline.get(nextWatched);
      unwatchedBaseline.delete(nextWatched);
      const nextSess = s.sessions.find((x) => x.id === nextWatched);
      const tl = s.timelines[nextWatched];
      const updatedWhileAway =
        baseline !== undefined && nextSess !== undefined && nextSess.updated_at > baseline;
      if (tl?.loaded && updatedWhileAway) {
        markStaleIfLoaded(nextWatched);
        useMesh.setState((cur) => ({ sessionLoadGen: cur.sessionLoadGen + 1 }));
      }
      void bridge
        .invoke(hubId, { type: "set_focus", session_id: sessionId, active, desktop, stream })
        .catch(() => {
          if (lastKey === key) lastKey = null;
        });
      return;
    }

    // 此前连接已开启过 StreamFilter：先原地标旧（保留旧画面零闪屏）并进入待确认态，
    // 彻底杜绝 SetFocus 在途或跨通道 0.2ms 乱序把服务端已过滤正文的残缺回合折叠进时间线。
    if (s.timelines[nextWatched]?.loaded) {
      markStaleIfLoaded(nextWatched);
    }
    let resolveConfirm!: () => void;
    const confirmPromise = new Promise<void>((resolve) => {
      resolveConfirm = resolve;
    });
    const seq = beginStreamSwitch(nextWatched, confirmPromise);
    void bridge
      .invoke(hubId, { type: "set_focus", session_id: sessionId, active, desktop, stream })
      .then(() => {
        // 先以未确认态刷空 SetFocus 之前已入队的过滤事件，确保任何残缺回合一律标旧而非误折叠。
        flushPendingBatch?.();
        const cur = useMesh.getState();
        const curConnKey =
          cur.hubId && cur.connection.state === "connected"
            ? `${cur.hubId}\0${cur.connection.connGen ?? ""}`
            : null;
        if (curConnKey !== connKey || watched !== nextWatched) return;
        confirmStreamWatch(seq, nextWatched);
        unwatchedBaseline.delete(nextWatched);
        const tl = cur.timelines[nextWatched];
        if (!tl?.loaded) {
          useMesh.setState((state) => ({ sessionLoadGen: state.sessionLoadGen + 1 }));
        }
      })
      .catch(() => {
        if (lastKey === key) lastKey = null;
      })
      .finally(() => {
        finishStreamSwitch(seq);
        resolveConfirm();
      });
  };

  const onVisible = () => {
    if (typeof document === "undefined" || !document.hidden) pageHidden = false;
    push();
  };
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

  const cleanup = (() => {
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
  }) as FocusSyncCleanup;
  cleanup.onHostResume = onVisible;
  return cleanup;
}
