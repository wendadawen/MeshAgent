// Hub 级操作：本机 Hub 启停、Hub 设置、Link 配对与授权、目录浏览、汇总待处理。

import type { DeviceLevel, DirEntryInfo } from "../protocol";
import { connectLocal, invoke, messageOf, stopLocal } from "./connection";
import { toast, useMesh } from "./store";
import type { PendingItem } from "./types";

export async function toggleDaemon() {
  try {
    if (useMesh.getState().daemon.running) await stopLocal();
    else await connectLocal();
  } catch (err) {
    toast(messageOf(err), "alert");
  }
}

/** 修改 Hub 名称或空闲休眠时长（只传要改的字段）。 */
export async function updateHubSettings(patch: { name?: string; idleMinutes?: number }) {
  try {
    const reply = await invoke({ type: "update_hub_settings", name: patch.name ?? null, idle_minutes: patch.idleMinutes ?? null });
    if (reply.type === "hub_settings") useMesh.setState({ hubName: reply.name, idleMinutes: reply.idle_minutes });
  } catch (err) {
    toast(messageOf(err), "alert");
  }
}

export async function refreshProviders() {
  try {
    const reply = await invoke({ type: "list_providers" });
    if (reply.type === "providers") {
      useMesh.setState({ providers: reply.providers });
      toast("检测完成", "check");
    }
  } catch (err) {
    toast(messageOf(err), "alert");
  }
}

export async function refreshDevices() {
  try {
    const reply = await invoke({ type: "list_devices" });
    if (reply.type === "devices") useMesh.setState({ devices: reply.devices });
  } catch (err) {
    toast(messageOf(err), "alert");
  }
}

export async function createPairingCode(level: DeviceLevel): Promise<{ code: string; expiresAt: number } | null> {
  try {
    const reply = await invoke({ type: "create_pairing_code", level });
    if (reply.type !== "pairing_code") throw new Error("生成配对码失败");
    return { code: reply.code, expiresAt: reply.expires_at };
  } catch (err) {
    toast(messageOf(err), "alert");
    return null;
  }
}

export async function revokeDevice(deviceId: string) {
  try {
    await invoke({ type: "revoke_device", device_id: deviceId });
    toast("已踢下线", "check");
    await refreshDevices();
  } catch (err) {
    toast(messageOf(err), "alert");
  }
}

export interface DirListing {
  current: string;
  parent: string | null;
  entries: DirEntryInfo[];
}

export async function listDirs(path: string | null): Promise<DirListing> {
  const reply = await invoke({ type: "list_dirs", path });
  if (reply.type !== "dirs") throw new Error("无法读取目录");
  return { current: reply.current, parent: reply.parent, entries: reply.entries.filter((e) => e.is_dir) };
}

/** 汇总当前 Hub 所有等待处理的审批与提问（最新的在前）。 */
export async function loadPending(): Promise<PendingItem[]> {
  const waiting = useMesh.getState().sessions.filter((s) => s.status === "waiting_approval" && !s.archived);
  const out: PendingItem[] = [];
  for (const session of waiting) {
    const reply = await invoke({ type: "get_session", session_id: session.id });
    if (reply.type !== "session_detail") continue;
    for (const a of reply.pending_approvals) {
      out.push({ kind: "approval", sessionId: session.id, ts: a.created_at, id: a.id, command: a.summary, reason: a.detail });
    }
    for (const q of reply.pending_questions) {
      out.push({ kind: "question", sessionId: session.id, ts: q.created_at, id: q.id, prompt: q.prompt, options: q.options });
    }
  }
  return out.sort((a, b) => b.ts - a.ts);
}

/** 后端尚未支持的操作统一提示，不伪造成功。 */
export function notYet(phase: number) {
  toast(`该功能将在第 ${phase} 期上线`, "alert");
}
