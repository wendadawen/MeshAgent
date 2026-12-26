// 前端系统通知与提示音分发：仅负责把状态层产出的 Alert 按偏好投递与同步通知开关。

import type { ClientBridge } from "../bridge/interface";
import { errorText, fail, reportError } from "./errors";
import { isDesktopWindowBlurred } from "./focusSync";
import { NARROW_MEDIA_QUERY } from "../lib/format";
import { usePrefs } from "./prefs";
import {
  dismissNotifyToastsForSession,
  hasNotifyToastNavigator,
  showNotifyToast,
} from "./notifyToast";
import { isViewingSession, useMesh } from "./store";
import type { Alert } from "./types";

const ALERT_TEXT: Record<Exclude<Alert["kind"], "failed">, string> = {
  done: "已完成",
  approval: "等待审批",
  question: "等待回答",
};

/** 复用单个 AudioContext 实例，避免自动播放受限时反复创建泄露原生音频线程。 */
let sharedAudioCtx: AudioContext | null = null;

/** 同步本 Link 通知开关到原生宿主并监听后续变更，返回取消订阅函数。 */
export function bindNotifyPrefs(bridge: ClientBridge): () => void {
  const push = () => {
    const { done, failed, approval } = usePrefs.getState().notify;
    void bridge.syncNotifyPrefs({ done, failed, approval }).catch(() => undefined);
  };
  push();
  return usePrefs.subscribe((state, prev) => {
    if (state.notify !== prev.notify) push();
  });
}

function subscribeSessionVisibility(
  onStore: () => void,
  onVisibility: () => void,
  windowListeners?: Record<string, () => void>,
): () => void {
  const offStore = useMesh.subscribe((state, prev) => {
    if (
      state.hubId !== prev.hubId ||
      state.activeId !== prev.activeId ||
      state.mode !== prev.mode ||
      state.narrowView !== prev.narrowView
    ) {
      onStore();
    }
  });
  const narrow =
    typeof window !== "undefined" ? window.matchMedia?.(NARROW_MEDIA_QUERY) : undefined;
  if (typeof document !== "undefined") document.addEventListener("visibilitychange", onVisibility);
  if (typeof window !== "undefined" && windowListeners) {
    for (const [evt, fn] of Object.entries(windowListeners)) window.addEventListener(evt, fn);
  }
  narrow?.addEventListener?.("change", onVisibility);
  return () => {
    offStore();
    if (typeof document !== "undefined")
      document.removeEventListener("visibilitychange", onVisibility);
    if (typeof window !== "undefined" && windowListeners) {
      for (const [evt, fn] of Object.entries(windowListeners)) window.removeEventListener(evt, fn);
    }
    narrow?.removeEventListener?.("change", onVisibility);
  };
}

/** 同步移动端前台当前正直视的 `(hubId, sessionId)` 到原生通知层，切会话/切页/退后台时自动更新或清空。 */
export function bindActiveSessionSync(bridge: ClientBridge): () => void {
  if (!bridge.capabilities.nativeBackgroundNotify || !bridge.syncActiveSession) {
    return () => undefined;
  }
  const sync = bridge.syncActiveSession;
  let lastKey: string | null = null;
  let hiddenByPage = false;
  const push = (forceNull = false) => {
    const s = useMesh.getState();
    const visible = typeof document === "undefined" || !document.hidden;
    const target =
      !forceNull &&
      !hiddenByPage &&
      visible &&
      s.hubId &&
      s.activeId &&
      isViewingSession(s, s.activeId)
        ? { hubId: s.hubId, sessionId: s.activeId }
        : null;
    const key = target ? `${target.hubId}\0${target.sessionId}` : "";
    if (lastKey === key) return;
    lastKey = key;
    void sync(target).catch(() => undefined);
  };
  const onVisibility = () => {
    if (typeof document === "undefined" || !document.hidden) hiddenByPage = false;
    push();
  };
  push();
  const off = subscribeSessionVisibility(push, onVisibility, {
    pagehide: () => {
      hiddenByPage = true;
      push(true);
    },
    pageshow: () => {
      hiddenByPage = false;
      push();
    },
  });
  return () => {
    off();
    if (lastKey !== "") {
      lastKey = "";
      void sync(null).catch(() => undefined);
    }
  };
}

/** 监听前台聚焦与会话切换：用户进入目标会话或窗口重新聚焦到该会话时自动撤回其过期应用内 Toast 与桌面系统通知。 */
export function bindNotifyToastCleanup(bridge?: ClientBridge | null): () => void {
  const flush = () => {
    const s = useMesh.getState();
    if (!s.hubId || !s.activeId || !isViewingSession(s, s.activeId)) return;
    if (typeof document.hasFocus === "function" && !document.hasFocus()) return;
    dismissNotifyToastsForSession(s.hubId, s.activeId);
    void bridge?.dismissSessionNotifications?.(s.hubId, s.activeId).catch(() => undefined);
  };
  flush();
  return subscribeSessionVisibility(flush, flush, { focus: flush });
}

/** 按本 Link 的通知开关决定是否弹应用内可点击 Toast、系统原生通知与提示音（单通道提醒，避免重复打扰）。 */
export function announceAlerts(bridge: ClientBridge | null, alerts: Alert[]) {
  if (alerts.length === 0) return;
  // 移动端由 Rust 原生层直接消费连接事件并发送系统通知，前端仅保留提示音避免重复弹出。
  const native =
    bridge?.capabilities.canNativeNotify && !bridge.capabilities.nativeBackgroundNotify
      ? bridge
      : null;
  const prefs = usePrefs.getState().notify;
  let chimed = false;
  for (const alert of alerts) {
    const enabled =
      alert.kind === "done" ? prefs.done : alert.kind === "failed" ? prefs.failed : prefs.approval;
    if (!enabled) continue;
    const text =
      alert.kind === "failed"
        ? `出错：${errorText(alert.error ?? fail("turn_failed"))}`
        : ALERT_TEXT[alert.kind];
    // 移动端由 Rust 原生层直发系统通知，不再叠加应用内 Toast；
    // 桌面端窗口在前台聚焦时：正在直视该会话本身（!alert.away）不打扰，
    // 其他会话（alert.away）的完成/出错与审批/提问统一经应用内可点击跳转 Toast 提醒；
    // 窗口失焦/后台时再发系统原生通知。
    const focused =
      typeof document !== "undefined" &&
      !document.hidden &&
      !isDesktopWindowBlurred() &&
      (typeof document.hasFocus === "function" ? document.hasFocus() : true);
    let notified = false;
    if (!focused) {
      if (native) {
        const sendNotify = alert.target
          ? native.notify(alert.title, text, alert.target)
          : native.notify(alert.title, text);
        void sendNotify.catch(reportError);
        notified = true;
      }
    } else if (
      !bridge?.capabilities.nativeBackgroundNotify &&
      alert.away &&
      alert.target &&
      hasNotifyToastNavigator()
    ) {
      showNotifyToast(alert, text);
      notified = true;
    }
    const shouldChime =
      notified || (Boolean(bridge?.capabilities.nativeBackgroundNotify) && alert.away);
    if (prefs.sound && shouldChime && !chimed) {
      chimed = true;
      playChime();
    }
  }
}

/** 用浏览器内置 Web Audio 播放轻柔提示音，复用单实例避免自动播放受限时泄漏音频线程。 */
function playChime() {
  try {
    const AudioCtx = window.AudioContext;
    if (!AudioCtx) return;
    if (!sharedAudioCtx || sharedAudioCtx.state === "closed") {
      sharedAudioCtx = new AudioCtx();
    }
    const ctx = sharedAudioCtx;
    if (ctx.state === "suspended") {
      void ctx.resume().catch(() => undefined);
    }
    const osc = ctx.createOscillator();
    const gain = ctx.createGain();
    osc.type = "sine";
    osc.frequency.setValueAtTime(784, ctx.currentTime);
    gain.gain.setValueAtTime(0.06, ctx.currentTime);
    gain.gain.exponentialRampToValueAtTime(0.0001, ctx.currentTime + 0.18);
    osc.connect(gain);
    gain.connect(ctx.destination);
    osc.start();
    osc.stop(ctx.currentTime + 0.18);
  } catch {
    // 忽略自动播放限制或无音频输出设备
  }
}
