// 向 Hub 同步本客户端的聚焦会话、前台活跃态、桌面端身份与高频流过滤模式（兼顾多端防重通知与省流过滤）。

import type { ClientBridge } from "../bridge/interface";
import type { StreamFilter } from "../protocol";
import { NARROW_MEDIA_QUERY } from "../lib/format";
import { expectReply } from "./rpc";
import { isViewingSession, useMesh } from "./store";
import {
  beginStreamSwitch,
  clearWatchedStreamSession,
  confirmStreamWatch,
  confirmStreamWatchImmediate,
  finishStreamSwitch,
  isSessionExplicitlyConfirmed,
  setStreamUnwatched,
} from "./streamWatch";
import { markStale } from "./timelineCache";

/** 切回时轮次还开着：离开期间的正文没有推过来，需重拉。 */
function markStaleIfOpen(sessionId: string) {
  useMesh.setState((s) => {
    const tl = s.timelines[sessionId];
    return tl?.loaded && tl.open !== null
      ? { timelines: { ...s.timelines, [sessionId]: markStale(tl) } }
      : s;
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

type FocusSyncCleanup = (() => void) & { onHostResume: () => void };

const RETRY_DELAYS_MS = [500, 1000, 2000, 4000, 8000, 15000] as const;

let sharedDesktopBlurred = false;

/** 供通知通道与失焦上报共享的桌面窗口失焦态，防止 blur 后与 `document.hasFocus()` 判定撕裂。 */
export function isDesktopWindowBlurred(): boolean {
  return sharedDesktopBlurred;
}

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
  let windowBlurred = false;
  sharedDesktopBlurred = false;
  let sawDocUnfocusedWhileBlurred = false;
  let watched: string | null = null;
  /** 断线前一直在看的会话，重连后由续传补齐，不算中断。 */
  let resumable: string | null = null;
  let pushSeq = 0;
  let retryAttempt = 0;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;

  const setWindowBlurred = (blurred: boolean) => {
    windowBlurred = blurred;
    if (desktop) sharedDesktopBlurred = blurred;
    if (!blurred) {
      sawDocUnfocusedWhileBlurred = false;
    } else if (typeof document !== "undefined" && typeof document.hasFocus === "function") {
      sawDocUnfocusedWhileBlurred = !document.hasFocus();
    }
  };

  const clearRetryTimer = () => {
    if (retryTimer !== null) {
      clearTimeout(retryTimer);
      retryTimer = null;
    }
  };

  const scheduleRetry = (mySeq: number) => {
    if (pushSeq !== mySeq) return;
    const cur = useMesh.getState();
    if (!cur.hubId || cur.connection.state !== "connected") return;
    const delay = RETRY_DELAYS_MS[Math.min(retryAttempt, RETRY_DELAYS_MS.length - 1)]!;
    retryAttempt += 1;
    clearRetryTimer();
    retryTimer = setTimeout(() => {
      retryTimer = null;
      if (pushSeq !== mySeq) return;
      push(false, true);
    }, delay);
  };

  const push = (forceInactive = false, fromRetry = false) => {
    clearRetryTimer();
    if (!fromRetry) retryAttempt = 0;
    const s = useMesh.getState();
    const hubSwitched = s.hubId !== lastHubId;
    lastHubId = s.hubId;
    if (hubSwitched) resumable = null;
    if (!s.hubId || s.connection.state !== "connected") {
      if (lastConnKey !== null && !hubSwitched) resumable = watched;
      pushSeq += 1;
      retryAttempt = 0;
      lastKey = null;
      lastConnKey = null;
      watched = null;
      // 同 Hub 断线保持 filterActive=true/confirmedWatched=null，仅切 Hub 时清零，防重连期误折叠漏正文。
      if (hubSwitched || !s.hubId) clearWatchedStreamSession();
      else setStreamUnwatched();
      return;
    }
    if (hubSwitched) clearWatchedStreamSession();
    const docVisible = typeof document === "undefined" || !document.hidden;
    const docHasFocus =
      !desktop || typeof document === "undefined" || typeof document.hasFocus !== "function"
        ? true
        : document.hasFocus();
    // 失焦期间若浏览器曾真正报告 hasFocus=false 后又恢复为 true（部分宿主漏发 window.focus），自动解除粘滞失焦。
    if (desktop && windowBlurred) {
      if (!docHasFocus) sawDocUnfocusedWhileBlurred = true;
      else if (sawDocUnfocusedWhileBlurred) setWindowBlurred(false);
    }
    const winFocused = !desktop ? true : !windowBlurred && docHasFocus;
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

    const mySeq = (pushSeq += 1);
    const isFreshConn = lastConnKey !== connKey;
    // 无感切链不经过断线状态，切换前正在看的会话同样由续传接上。
    const continued = lastConnKey === null ? resumable : watched;
    if (isFreshConn) resumable = null;
    lastConnKey = connKey;

    watched = nextWatched;
    lastKey = key;
    const hubId = s.hubId;

    if (!nextWatched) {
      setStreamUnwatched();
      void bridge
        .invoke(hubId, { type: "set_focus", session_id: sessionId, active, desktop, stream })
        .then(() => {
          if (pushSeq === mySeq) retryAttempt = 0;
        })
        .catch(() => {
          if (pushSeq === mySeq) {
            lastKey = null;
            scheduleRetry(mySeq);
          }
        });
      return;
    }

    // 子会话（或尚未在 sessions 中确认顶层归属的会话）在 Hub 默认 StreamFilter::All 下不会推送正文，
    // 必须显式等待 SetFocus(Session) 确认后再放行 get_session 与实时折叠，防止冷启动/重连漏事件。
    const nextSess = s.sessions.find((x) => x.id === nextWatched);
    const requiresExplicitWatch = !nextSess || Boolean(nextSess.parent_id);
    // 新连接默认推送全部顶层会话的正文，直接可信；其余情况要等 Hub 确认换好订阅。
    const needsConfirm = isFreshConn
      ? requiresExplicitWatch
      : !isSessionExplicitlyConfirmed(nextWatched);
    if (!needsConfirm) {
      if (isFreshConn) {
        if (continued !== nextWatched) markStaleIfOpen(nextWatched);
        confirmStreamWatchImmediate(nextWatched);
      }
      void bridge
        .invoke(hubId, { type: "set_focus", session_id: sessionId, active, desktop, stream })
        .then(() => {
          if (pushSeq === mySeq) retryAttempt = 0;
        })
        .catch(() => {
          if (pushSeq === mySeq) {
            lastKey = null;
            setStreamUnwatched();
            scheduleRetry(mySeq);
          }
        });
      return;
    }

    markStaleIfOpen(nextWatched);
    let resolveConfirm!: () => void;
    const confirmPromise = new Promise<void>((resolve) => {
      resolveConfirm = resolve;
    });
    const seq = beginStreamSwitch(nextWatched, confirmPromise, isFreshConn);
    void bridge
      .invoke(hubId, { type: "set_focus", session_id: sessionId, active, desktop, stream })
      .then((reply) => {
        if (pushSeq !== mySeq) return;
        const { seq: sentSeq } = expectReply(reply, "focused");
        retryAttempt = 0;
        // 先以未确认态刷空 SetFocus 之前已入队的过滤事件，确保任何残缺回合一律标旧而非误折叠。
        flushPendingBatch?.();
        if (pushSeq !== mySeq) return;
        const cur = useMesh.getState();
        const curConnKey =
          cur.hubId && cur.connection.state === "connected"
            ? `${cur.hubId}\0${cur.connection.connGen ?? ""}`
            : null;
        if (curConnKey !== connKey || watched !== nextWatched) return;
        confirmStreamWatch(seq, nextWatched, sentSeq);
        const tl = cur.timelines[nextWatched];
        if (!tl?.loaded) {
          useMesh.setState((state) => ({ sessionLoadGen: state.sessionLoadGen + 1 }));
        }
      })
      .catch(() => {
        // 仅最新一次推送失败时回滚并按有界退避自动重试，避免永久卡死未订阅态。
        if (pushSeq === mySeq) {
          lastKey = null;
          watched = null;
          scheduleRetry(mySeq);
        }
      })
      .finally(() => {
        finishStreamSwitch(seq);
        resolveConfirm();
      });
  };

  const onVisibilityChange = () => {
    if (typeof document !== "undefined" && document.hidden) {
      pageHidden = true;
      push(true);
      return;
    }
    pageHidden = false;
    push();
  };
  const onFocus = () => {
    setWindowBlurred(false);
    if (typeof document === "undefined" || !document.hidden) pageHidden = false;
    push();
  };
  const onBlur = () => {
    if (!desktop) return;
    setWindowBlurred(true);
    push(true);
  };
  const onPageHide = () => {
    pageHidden = true;
    push(true);
  };
  const onPageShow = () => {
    pageHidden = false;
    if (
      !desktop ||
      typeof document === "undefined" ||
      typeof document.hasFocus !== "function" ||
      document.hasFocus()
    ) {
      setWindowBlurred(false);
    }
    push();
  };
  const onNarrowChange = () => {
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
  if (typeof document !== "undefined")
    document.addEventListener("visibilitychange", onVisibilityChange);
  if (typeof window !== "undefined") {
    window.addEventListener("focus", onFocus);
    window.addEventListener("blur", onBlur);
    window.addEventListener("pagehide", onPageHide);
    window.addEventListener("pageshow", onPageShow);
  }
  narrow?.addEventListener?.("change", onNarrowChange);
  push();

  const cleanup = (() => {
    pushSeq += 1;
    retryAttempt = 0;
    clearRetryTimer();
    clearWatchedStreamSession();
    if (desktop) sharedDesktopBlurred = false;
    offStore();
    if (typeof document !== "undefined")
      document.removeEventListener("visibilitychange", onVisibilityChange);
    if (typeof window !== "undefined") {
      window.removeEventListener("focus", onFocus);
      window.removeEventListener("blur", onBlur);
      window.removeEventListener("pagehide", onPageHide);
      window.removeEventListener("pageshow", onPageShow);
    }
    narrow?.removeEventListener?.("change", onNarrowChange);
  }) as FocusSyncCleanup;
  cleanup.onHostResume = onFocus;
  return cleanup;
}
