// 稳定的操作集合：只依赖桥实例与只读引用，避免渲染抖动触发子组件副作用重跑。

import type { ClientBridge, HostConnectionState, LocalDaemonStatus } from "../bridge/interface";
import type { ApprovalDecision, Command, ProviderKind } from "../protocol";
import { messageOf, type MeshController, type NewSessionInput } from "./types";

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
  onSessionSelected: (sessionId: string) => void;
  notify: (message: string | null) => void;
}

export type MeshActions = Pick<
  MeshController,
  | "toggleDaemon"
  | "createSession"
  | "importTerminal"
  | "listDirs"
  | "listTerminal"
  | "send"
  | "cancelQueued"
  | "interrupt"
  | "decide"
  | "setModel"
  | "setPermission"
  | "rename"
  | "archive"
  | "compact"
  | "copyResume"
>;

export function createMeshActions(ctx: ActionContext): MeshActions {
  const requireConnected = () => {
    if (!ctx.isConnected()) throw new Error("未连接");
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
        cwd: input.cwd,
        title: input.title,
        permission: input.permission,
      });
      if (reply.type !== "session") throw new Error("未能新建会话");
      ctx.onSessionSelected(reply.id);
    },

    importTerminal: async (provider: ProviderKind, externalId: string, cwd: string, title: string) => {
      requireConnected();
      const reply = await ctx.bridge.invoke(ctx.getHostId(), {
        type: "import_terminal_session",
        provider,
        external_id: externalId,
        cwd,
        title,
      });
      if (reply.type !== "session") throw new Error("导入失败");
      ctx.onSessionSelected(reply.id);
    },

    listDirs: async (path: string | null) => {
      requireConnected();
      const reply = await ctx.bridge.invoke(ctx.getHostId(), { type: "list_dirs", path });
      if (reply.type !== "dirs") throw new Error("无法读取目录");
      return { current: reply.current, parent: reply.parent, entries: reply.entries };
    },

    listTerminal: async (provider: ProviderKind) => {
      requireConnected();
      const reply = await ctx.bridge.invoke(ctx.getHostId(), { type: "list_terminal_sessions", provider });
      if (reply.type !== "terminal_sessions") throw new Error("无法读取终端会话");
      return reply.candidates;
    },

    send: (text: string, steer: boolean) =>
      guard(async () => {
        const body = text.trim();
        const sessionId = requireSession();
        if (!body) return;
        if (body === "/compact") {
          await mutate({ type: "compact_session", session_id: sessionId });
          return;
        }
        const reply = await ctx.bridge.invoke(ctx.getHostId(), {
          type: "send_message",
          session_id: sessionId,
          text: body,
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

    setModel: (model: string) =>
      guard(() => mutate({ type: "set_session_model", session_id: requireSession(), model })),

    setPermission: (permission: "auto" | "ask") =>
      guard(() => mutate({ type: "set_session_permission", session_id: requireSession(), permission })),

    rename: (title: string) =>
      guard(() => mutate({ type: "rename_session", session_id: requireSession(), title })),

    archive: (archived: boolean) =>
      guard(() => mutate({ type: "archive_session", session_id: requireSession(), archived })),

    compact: () =>
      guard(() => mutate({ type: "compact_session", session_id: requireSession() })),

    copyResume: () =>
      guard(async () => {
        const reply = await ctx.bridge.invoke(ctx.getHostId(), {
          type: "get_resume_command",
          session_id: requireSession(),
        });
        if (reply.type !== "resume_command") throw new Error("没有续聊命令");
        try {
          await navigator.clipboard.writeText(reply.command);
          ctx.notify("已复制续聊命令");
        } catch {
          ctx.notify(reply.command);
        }
      }),
  };
}
