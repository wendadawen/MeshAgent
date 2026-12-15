// 闪断静默宽限窗口：已连上后首次短断连在宽限期内隐藏重连横幅、稳住指示与发送交互，超时或重试升级后再显式提示。

import type { HubConnectionState } from "../bridge/interface";
import { currentHubEpoch, isHubEpoch } from "./rpc";
import { useMesh, type MeshState, type ReconnectGrace } from "./store";

/** 首次自动重连静默宽限时长（毫秒）：覆盖移动弱网 / 中继常规 0.5–2.5s 闪断恢复。 */
export const RECONNECT_GRACE_MS = 3000;
/** 静默宽限期内触发写操作时最多等待重连恢复的时长（毫秒）。 */
export const RECONNECT_SEND_WAIT_MS = 4500;
/** RPC 因断线先于 `state_changed(reconnecting)` 到达 JS 时，短暂等待状态迁移落位的窗口（毫秒）。 */
export const DISCONNECT_STATE_SETTLE_MS = 150;

let graceTimer = 0;
const waiters = new Set<() => void>();

function clearGraceTimer() {
  if (graceTimer) {
    window.clearTimeout(graceTimer);
    graceTimer = 0;
  }
}

function abortWaiters() {
  if (waiters.size === 0) return;
  const list = [...waiters];
  waiters.clear();
  for (const abort of list) abort();
}

export function isQuietReconnecting(
  state: Pick<MeshState, "connection" | "reconnectGrace">,
): boolean {
  return state.connection.state === "reconnecting" && state.reconnectGrace !== null;
}

/** 界面可交互态：已连接，或正处于首次闪断 3 秒静默宽限期内。 */
export function isInteractive(state: Pick<MeshState, "connection" | "reconnectGrace">): boolean {
  return state.connection.state === "connected" || isQuietReconnecting(state);
}

/** 切 Hub、停连或重置代际时立刻清理宽限计时器、状态与挂起中的等待者。 */
export function clearReconnectGrace() {
  clearGraceTimer();
  abortWaiters();
  if (useMesh.getState().reconnectGrace !== null) {
    useMesh.setState({ reconnectGrace: null });
  }
}

/** 根据连接状态迁移计算下一宽限快照，并返回迁移前的宽限状态供“已重连”提示判重。 */
export function transitionReconnectGrace(
  prevConn: HubConnectionState,
  nextConn: HubConnectionState,
  onExpire?: () => void,
): { prevGrace: ReconnectGrace | null; nextGrace: ReconnectGrace | null } {
  const prevGrace = useMesh.getState().reconnectGrace;
  if (nextConn.state === "reconnecting") {
    if (prevConn.state === "connected" && nextConn.attempt === 1) {
      const viaLabel = prevConn.via === "relay" ? "中继" : "局域网";
      const meta = prevConn.latencyMs !== null ? `${viaLabel} · ${prevConn.latencyMs}ms` : viaLabel;
      clearGraceTimer();
      const epoch = currentHubEpoch();
      graceTimer = window.setTimeout(() => {
        graceTimer = 0;
        if (!isHubEpoch(epoch)) return;
        const cur = useMesh.getState();
        if (cur.connection.state === "reconnecting" && cur.reconnectGrace !== null) {
          useMesh.setState({ reconnectGrace: null });
          onExpire?.();
        }
      }, RECONNECT_GRACE_MS);
      return { prevGrace, nextGrace: { via: prevConn.via, meta } };
    }
    if (prevConn.state === "reconnecting" && nextConn.attempt === 1 && prevGrace !== null) {
      return { prevGrace, nextGrace: prevGrace };
    }
    clearGraceTimer();
    return { prevGrace, nextGrace: null };
  }
  clearGraceTimer();
  return { prevGrace, nextGrace: null };
}

/** 若处于静默重连宽限期，短时等待连接恢复后再发出写操作，避免闪断瞬间误报红错。 */
export function waitForReconnectIfQuiet(
  epoch: number,
  timeoutMs = RECONNECT_SEND_WAIT_MS,
): Promise<boolean> {
  const state = useMesh.getState();
  if (!isHubEpoch(epoch)) return Promise.resolve(false);
  if (state.connection.state === "connected") return Promise.resolve(true);
  if (!isQuietReconnecting(state)) return Promise.resolve(false);
  return new Promise((resolve) => {
    let settled = false;
    const finish = (ok: boolean) => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      waiters.delete(abort);
      unsub();
      resolve(ok);
    };
    const abort = () => finish(false);
    waiters.add(abort);
    const unsub = useMesh.subscribe((s) => {
      if (!isHubEpoch(epoch)) return finish(false);
      if (s.connection.state === "connected") return finish(true);
      if (s.connection.state !== "reconnecting") return finish(false);
    });
    const timer = window.setTimeout(() => finish(false), timeoutMs);
  });
}

/**
 * 处理 Rust 连接器先拒绝在途 RPC、随后才经事件通道推送 `state_changed(reconnecting)` 的临界竞态：
 * 若此刻仍显示 `connected`，短等状态切入静默宽限后再等待恢复；非静默断连或超窗立即返回 `false`。
 */
export async function awaitQuietReconnectAfterDisconnect(
  epoch: number,
  settleMs = DISCONNECT_STATE_SETTLE_MS,
): Promise<boolean> {
  if (!isHubEpoch(epoch)) return false;
  const cur = useMesh.getState();
  if (isQuietReconnecting(cur)) return waitForReconnectIfQuiet(epoch);
  if (cur.connection.state !== "connected") return false;
  const enteredQuiet = await new Promise<boolean>((resolve) => {
    let settled = false;
    const finish = (ok: boolean) => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      waiters.delete(abort);
      unsub();
      resolve(ok);
    };
    const abort = () => finish(false);
    waiters.add(abort);
    const unsub = useMesh.subscribe((s) => {
      if (!isHubEpoch(epoch)) return finish(false);
      if (s.connection.state === "reconnecting") return finish(s.reconnectGrace !== null);
      if (s.connection.state !== "connected") return finish(false);
    });
    const timer = window.setTimeout(() => finish(false), settleMs);
  });
  if (!enteredQuiet || !isHubEpoch(epoch)) return false;
  return waitForReconnectIfQuiet(epoch);
}
