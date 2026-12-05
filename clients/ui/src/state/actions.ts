// 稳定的操作集合：只依赖桥实例与只读引用，避免渲染抖动触发子组件副作用重跑。

import type { ClientBridge, HostConnectionState, LocalDaemonStatus } from "../bridge/interface";
import type { ApprovalDecision, Command, DeviceInfo, DeviceLevel, ImageAttachment } from "../protocol";
import { messageOf, type LastUsedPreset, type MeshController, type NewSessionInput } from "./types";

export interface ActionContext {
  bridge: ClientBridge;
  getHostId: () => string;
  setHostId: (hostId: string) => void;
  isConnected: () => boolean;
  getActiveId: () => string | null;
  isDaemonRunning: () => boolean;
  setDaemonBusy: (busy: boolean) => void;
  setDaemon: (status: LocalDaemonStatus) => void;
  setConnection: (connection: HostConnectionState) => void;
  setDevices: (devices: DeviceInfo[]) => void;
  savePreset: (preset: LastUsedPreset) => void;
  onSessionSelected: (sessionId: string) => void;
  onCleared: (sessionId: string) => void;
  notify: (message: string | null) => void;
}

export type MeshActions = Pick<
  MeshController,
  | "toggleDaemon"
  | "createSession"
  | "listDirs"
  | "send"
  | "cancelQueued"
  | "interrupt"
  | "decide"
  | "answerQuestion"
  | "setModel"
  | "setPermission"
  | "rename"
  | "archive"
  | "compact"
  | "clear"
  | "refreshDevices"
  | "createPairingCode"
  | "revokeDevice"
>;

export function createMeshActions(ctx: ActionContext): MeshActions {
  const requireConnected = () => {
    if (!ctx.isConnected()) throw new Error("Hub 未连接");
  };

  const requireSession = () => {
    requireConnected();
    const activeId = ctx.getActiveId();
    if (!activeId) throw new Error("未选择会话");
    return activeId;
  };

  const guard = async (task: () => Promise<void>) => {
    try {
      await task();
    } catch (err) {
      ctx.notify(messageOf(err));
    }
  };

  const mutate = async (command: Command) => {
    const reply = await ctx.bridge.invoke(ctx.getHostId(), command);
    if (reply.type !== "ok" && reply.type !== "session") {
      throw new Error("操作失败");
    }
  };

  return {
    toggleDaemon: () =>
      guard(async () => {
        ctx.setDaemonBusy(true);
        try {
          if (ctx.isDaemonRunning()) {
            await ctx.bridge.stopLocalDaemon();
          } else {
            const target = await ctx.bridge.startLocalDaemon();
            ctx.setHostId(target.hostId);
            await ctx.bridge.connect(target);
            ctx.setConnection(await ctx.bridge.getHostState(target.hostId));
          }
          ctx.setDaemon(await ctx.bridge.localDaemonStatus());
        } finally {
          ctx.setDaemonBusy(false);
        }
      }),

    createSession: async (input: NewSessionInput) => {
      requireConnected();
      const reply = await ctx.bridge.invoke(ctx.getHostId(), {
        type: "create_session",
        provider: input.provider,
        model: input.model,
        effort: input.effort,
        fast: input.fast,
        cwd: input.cwd,
        title: input.title,
        permission: input.permission,
      });
      if (reply.type !== "session") throw new Error("未能新建会话");
      ctx.savePreset({
        provider: input.provider,
        model: input.model,
        effort: input.effort,
        fast: input.fast,
        permission: input.permission,
      });
      ctx.onSessionSelected(reply.id);
    },

    listDirs: async (path: string | null) => {
      requireConnected();
      const reply = await ctx.bridge.invoke(ctx.getHostId(), { type: "list_dirs", path });
      if (reply.type !== "dirs") throw new Error("无法读取目录");
      return { current: reply.current, parent: reply.parent, entries: reply.entries };
    },

    send: (text: string, images: ImageAttachment[], steer: boolean) =>
      guard(async () => {
        const body = text.trim();
        const sessionId = requireSession();
        if (!body && images.length === 0) return;
        if (body === "/compact" && images.length === 0) {
          await mutate({ type: "compact_session", session_id: sessionId });
          return;
        }
        const reply = await ctx.bridge.invoke(ctx.getHostId(), {
          type: "send_message",
          session_id: sessionId,
          text: body,
          images,
          steer,
        });
        if (reply.type !== "message_accepted") throw new Error("发送失败");
      }),

    cancelQueued: (queueId: string) =>
      guard(() => mutate({ type: "cancel_queued_message", session_id: requireSession(), queue_id: queueId })),

    interrupt: () =>
      guard(() => mutate({ type: "interrupt_session", session_id: requireSession() })),

    decide: (approvalId: string, decision: ApprovalDecision) =>
      guard(() =>
        mutate({
          type: "respond_approval",
          session_id: requireSession(),
          approval_id: approvalId,
          decision,
        }),
      ),

    answerQuestion: (questionId: string, answer: string) =>
      guard(() =>
        mutate({
          type: "respond_question",
          session_id: requireSession(),
          question_id: questionId,
          answer,
        }),
      ),

    setModel: (model: string, effort: string | null, fast: boolean) =>
      guard(() =>
        mutate({
          type: "set_session_model",
          session_id: requireSession(),
          model,
          effort,
          fast,
        }),
      ),

    setPermission: (permission: "auto" | "ask") =>
      guard(() => mutate({ type: "set_session_permission", session_id: requireSession(), permission })),

    rename: (title: string) =>
      guard(() => mutate({ type: "rename_session", session_id: requireSession(), title })),

    archive: (archived: boolean, sessionId?: string) =>
      guard(() =>
        mutate({
          type: "archive_session",
          session_id: sessionId ?? requireSession(),
          archived,
        }),
      ),

    compact: () =>
      guard(() => mutate({ type: "compact_session", session_id: requireSession() })),

    clear: () =>
      guard(async () => {
        const sessionId = requireSession();
        await mutate({ type: "clear_session", session_id: sessionId });
        ctx.onCleared(sessionId);
        ctx.notify("已清空当前会话上下文");
      }),

    refreshDevices: () =>
      guard(async () => {
        requireConnected();
        const reply = await ctx.bridge.invoke(ctx.getHostId(), { type: "list_devices" });
        if (reply.type === "devices") ctx.setDevices(reply.devices);
      }),

    createPairingCode: async (level: DeviceLevel) => {
      requireConnected();
      const reply = await ctx.bridge.invoke(ctx.getHostId(), { type: "create_pairing_code", level });
      if (reply.type !== "pairing_code") throw new Error("生成配对码失败");
      return { code: reply.code, expiresAt: reply.expires_at };
    },

    revokeDevice: (deviceId: string) =>
      guard(async () => {
        requireConnected();
        await mutate({ type: "revoke_device", device_id: deviceId });
        const reply = await ctx.bridge.invoke(ctx.getHostId(), { type: "list_devices" });
        if (reply.type === "devices") ctx.setDevices(reply.devices);
        ctx.notify("已撤销 Link 授权");
      }),
  };
}
