// 前端系统通知与提示音分发：仅负责把状态层产出的 Alert 按偏好投递（不再叠加重复的应用内 Toast）。

import type { ClientBridge } from "../bridge/interface";
import type { EventEnvelope } from "../protocol";
import { createAlertBatcher } from "./alertBatch";
import { errorText, fail, reportError } from "./errors";
import { usePrefs } from "./prefs";
import type { Alert } from "./types";

const alertBatcher = createAlertBatcher();

function alertDedupKey(alert: Alert): string | null {
  const target = alert.target;
  if (!target) return null;
  const id = target.requestId ?? target.turnId;
  if (!id) return null;
  return `${target.hubId}\0${target.sessionId ?? ""}\0${target.kind}\0${id}`;
}

const ALERT_TEXT: Record<Exclude<Alert["kind"], "failed">, string> = {
  done: "已完成",
  approval: "等待审批",
  question: "等待回答",
};

/** 复用单个 AudioContext 实例，避免自动播放受限时反复创建泄露原生音频线程。 */
let sharedAudioCtx: AudioContext | null = null;

/** 按本 Link 的通知开关决定是否弹系统原生通知与提示音（单通道提醒，避免与应用内 Toast 重复打扰）。 */
export function announceAlerts(bridge: ClientBridge | null, alerts: Alert[]) {
  // 移动端由 Rust 原生层直接消费连接事件并发送系统通知，前端仅保留提示音避免重复弹出。
  const native =
    bridge?.capabilities.canNativeNotify && !bridge.capabilities.nativeBackgroundNotify
      ? bridge
      : null;
  const prefs = usePrefs.getState().notify;
  const seen = new Set<string>();
  let chimed = false;
  for (const alert of alerts) {
    const key = alertDedupKey(alert);
    if (key) {
      if (seen.has(key)) continue;
      seen.add(key);
    }
    const enabled =
      alert.kind === "done" ? prefs.done : alert.kind === "failed" ? prefs.failed : prefs.approval;
    if (!enabled) continue;
    const text =
      alert.kind === "failed"
        ? `出错：${errorText(alert.error ?? fail("turn_failed"))}`
        : ALERT_TEXT[alert.kind];
    // 窗口失焦/后台或用户位于其他会话/页面时统一走系统原生通知，避免正盯着当前对话时重复打扰。
    const unfocused =
      typeof document !== "undefined" &&
      (document.hidden || (typeof document.hasFocus === "function" && !document.hasFocus()));
    if (native && (alert.away || unfocused)) {
      const sendNotify = alert.target
        ? native.notify(alert.title, text, alert.target)
        : native.notify(alert.title, text);
      void sendNotify.catch(reportError);
    }
    if (prefs.sound && !chimed) {
      chimed = true;
      playChime();
    }
  }
}

export function onHubConnected(hubId: string, latestSeq: number, enteredConnected: boolean) {
  alertBatcher.onConnected(hubId, latestSeq, enteredConnected);
}

export function announceBatch(
  bridge: ClientBridge | null,
  hubId: string | null,
  batch: EventEnvelope[],
  rawAlerts: Alert[],
) {
  const filtered = alertBatcher.processBatch(hubId, batch, rawAlerts);
  if (filtered.length > 0) announceAlerts(bridge, filtered);
}

export function flushCatchupAlerts(bridge: ClientBridge | null, hubId: string | null) {
  const pending = alertBatcher.flushCatchup(hubId);
  if (pending.length > 0) announceAlerts(bridge, pending);
}

export function leaveHubAlerts(hubId: string | null) {
  alertBatcher.leaveHub(hubId);
}

export function clearHubAlerts(hubId: string | null) {
  alertBatcher.clearHub(hubId);
}

export function resetAlertState() {
  alertBatcher.reset();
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
