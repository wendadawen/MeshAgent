// 只通过 ClientBridge 维护连接、会话与第 1 阶段操作。

import { useEffect, useRef, useState } from "react";
import type { ClientBridge, HostConnectionState, LocalDaemonStatus } from "../bridge/interface";
import type { ProviderInfo, QueuedMessage, SlashCommand } from "../protocol";
import { applyEnvelope, type LiveData } from "./apply";
import { foldTimeline, unionEvents } from "./timeline";
import { messageOf, type MeshController, type NewSessionInput, type ThemeMode } from "./types";

const EMPTY: LiveData = { sessions: [], events: [], queues: {}, notice: null };

export function useMeshStore(bridge: ClientBridge): MeshController {
  const hostRef = useRef("local");
  const viewRef = useRef({ query: "", archived: false });
  const [theme, setTheme] = useState<ThemeMode>(() => readTheme());
  const [daemon, setDaemon] = useState<LocalDaemonStatus>({ supported: false, running: false, wsUrl: null, nodeName: null });
  const [daemonBusy, setDaemonBusy] = useState(false);
  const [connection, setConnection] = useState<HostConnectionState>({ state: "disconnected" });
  const [live, setLive] = useState<LiveData>(EMPTY);
  const [showArchived, setShowArchived] = useState(false);
  const [query, setQuery] = useState("");
  const [activeId, setActiveId] = useState<string | null>(null);
  const [providers, setProviders] = useState<ProviderInfo[]>([]);
  const [slash, setSlash] = useState<SlashCommand[]>([]);
  viewRef.current = { query, archived: showArchived };

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    try {
      localStorage.setItem("meshagent-theme", theme);
    } catch {
      // 隐私模式写不进本地存储时直接忽略。
    }
  }, [theme]);

  useEffect(() => {
    if (!live.notice) return;
    const timer = window.setTimeout(() => {
      setLive((prev) => ({ ...prev, notice: null }));
    }, 3200);
    return () => window.clearTimeout(timer);
  }, [live.notice]);

  useEffect(() => {
    let alive = true;
    const unsub = bridge.subscribe((event) => {
      if (!alive) return;
      if (event.kind === "state_changed") {
        hostRef.current = event.hostId;
        setConnection(event.connection);
        return;
      }
      setLive((prev) => applyEnvelope(prev, event.envelope, viewRef.current));
    });
    void (async () => {
      try {
        const status = await bridge.localDaemonStatus();
        if (!alive) return;
        setDaemon(status);
        if (!status.running && !bridge.capabilities.canManageLocalDaemon) return;
        setDaemonBusy(true);
        const target = await bridge.startLocalDaemon();
        if (!alive) return;
        hostRef.current = target.hostId;
        await bridge.connect(target);
        if (!alive) return;
        setDaemon(await bridge.localDaemonStatus());
        setConnection(await bridge.getHostState(target.hostId));
      } catch (err) {
        if (alive) setLive((prev) => ({ ...prev, notice: messageOf(err) }));
      } finally {
        if (alive) setDaemonBusy(false);
      }
    })();
    return () => {
      alive = false;
      unsub();
    };
  }, [bridge]);

  useEffect(() => {
    if (connection.state !== "connected") return;
    let stale = false;
    void (async () => {
      try {
        const reply = await bridge.invoke(hostRef.current, {
          type: "list_sessions",
          include_archived: true,
          query: query.trim() || null,
        });
        if (stale || reply.type !== "sessions") return;
        const visible = reply.sessions
          .filter((session) => session.archived === showArchived)
          .sort((left, right) => right.updated_at - left.updated_at);
        setLive((prev) => ({ ...prev, sessions: visible }));
        setActiveId((current) => current ?? visible[0]?.id ?? null);
      } catch (err) {
        if (!stale) setLive((prev) => ({ ...prev, notice: messageOf(err) }));
      }
    })();
    return () => {
      stale = true;
    };
  }, [bridge, connection.state, query, showArchived]);

  useEffect(() => {
    if (connection.state !== "connected") return;
    let stale = false;
    void (async () => {
      try {
        const reply = await bridge.invoke(hostRef.current, { type: "list_providers" });
        if (!stale && reply.type === "providers") setProviders(reply.providers);
      } catch (err) {
        if (!stale) setLive((prev) => ({ ...prev, notice: messageOf(err) }));
      }
    })();
    return () => {
      stale = true;
    };
  }, [bridge, connection.state]);

  useEffect(() => {
    if (!activeId || connection.state !== "connected") return;
    let stale = false;
    void (async () => {
      try {
        const reply = await bridge.invoke(hostRef.current, { type: "get_session", session_id: activeId });
        if (stale || reply.type !== "session_detail") return;
        const slashReply = await bridge.invoke(hostRef.current, { type: "list_slash_commands", session_id: activeId });
        if (stale) return;
        setLive((prev) => ({
          ...prev,
          events: unionEvents(prev.events, reply.events),
          queues: { ...prev.queues, [activeId]: reply.queue },
        }));
        if (slashReply.type === "slash_commands") setSlash(slashReply.commands);
      } catch (err) {
        if (!stale) setLive((prev) => ({ ...prev, notice: messageOf(err) }));
      }
    })();
    return () => {
      stale = true;
    };
  }, [bridge, connection.state, activeId]);

  const note = (text: string | null) => setLive((prev) => ({ ...prev, notice: text }));
  const fail = (err: unknown) => note(messageOf(err));
  const connected = connection.state === "connected";

  async function guard(task: () => Promise<void>) {
    try {
      await task();
    } catch (err) {
      fail(err);
    }
  }

  const requireSession = () => {
    if (!connected) throw new Error("未连接");
    if (!activeId) throw new Error("未选择会话");
    return activeId;
  };

  const timeline = foldTimeline(live.events.filter((item) => item.session_id === activeId));
  const active = live.sessions.find((item) => item.id === activeId) ?? null;
  const queue: QueuedMessage[] = activeId ? (live.queues[activeId] ?? []) : [];

  const controller: MeshController = {
    theme,
    toggleTheme: () => setTheme((prev) => (prev === "dark" ? "light" : "dark")),
    daemon,
    daemonBusy,
    toggleDaemon: () => guard(async () => {
      setDaemonBusy(true);
      try {
        if (daemon.running) await bridge.stopLocalDaemon();
        else await bridge.connect(await bridge.startLocalDaemon());
        setDaemon(await bridge.localDaemonStatus());
      } finally {
        setDaemonBusy(false);
      }
    }),
    connection,
    capabilities: { canManageLocalDaemon: bridge.capabilities.canManageLocalDaemon },
    sessions: live.sessions,
    showArchived,
    setShowArchived,
    query,
    setQuery,
    activeId,
    active,
    selectSession: setActiveId,
    timeline,
    queue,
    providers,
    slash,
    notice: live.notice,
    dismissNotice: () => note(null),
    createSession,
    importTerminal: async (provider, externalId, cwd, title) => {
      if (!connected) throw new Error("未连接");
      const reply = await bridge.invoke(hostRef.current, {
        type: "import_terminal_session",
        provider,
        external_id: externalId,
        cwd,
        title,
      });
      if (reply.type !== "session") throw new Error("导入失败");
      setShowArchived(false);
      setActiveId(reply.id);
    },
    listDirs: async (path) => {
      if (!connected) throw new Error("未连接");
      const reply = await bridge.invoke(hostRef.current, { type: "list_dirs", path });
      if (reply.type !== "dirs") throw new Error("无法读取目录");
      return { current: reply.current, parent: reply.parent, entries: reply.entries };
    },
    listTerminal: async (provider) => {
      if (!connected) throw new Error("未连接");
      const reply = await bridge.invoke(hostRef.current, { type: "list_terminal_sessions", provider });
      if (reply.type !== "terminal_sessions") throw new Error("无法读取终端会话");
      return reply.candidates;
    },
    send: (text, steer) => guard(async () => {
      const body = text.trim();
      const sessionId = requireSession();
      if (!body) return;
      if (body === "/compact") {
        await bridge.invoke(hostRef.current, { type: "compact_session", session_id: sessionId });
        return;
      }
      const reply = await bridge.invoke(hostRef.current, { type: "send_message", session_id: sessionId, text: body, steer });
      if (reply.type !== "message_accepted") throw new Error("发送失败");
    }),
    cancelQueued: (queueId) => guard(async () => {
      const sessionId = requireSession();
      await bridge.invoke(hostRef.current, { type: "cancel_queued_message", session_id: sessionId, queue_id: queueId });
    }),
    interrupt: () => guard(async () => {
      await bridge.invoke(hostRef.current, { type: "interrupt_session", session_id: requireSession() });
    }),
    decide: (approvalId, decision) => guard(async () => {
      await bridge.invoke(hostRef.current, {
        type: "respond_approval",
        session_id: requireSession(),
        approval_id: approvalId,
        decision,
      });
    }),
    setModel: (model) => guard(() => mutate({ type: "set_session_model", session_id: requireSession(), model })),
    setPermission: (permission) => guard(() => mutate({ type: "set_session_permission", session_id: requireSession(), permission })),
    rename: (title) => guard(() => mutate({ type: "rename_session", session_id: requireSession(), title })),
    archive: (archived) => guard(() => mutate({ type: "archive_session", session_id: requireSession(), archived })),
    compact: () => guard(() => mutate({ type: "compact_session", session_id: requireSession() })),
    copyResume: () => guard(async () => {
      const reply = await bridge.invoke(hostRef.current, { type: "get_resume_command", session_id: requireSession() });
      if (reply.type !== "resume_command") throw new Error("没有续聊命令");
      try {
        await navigator.clipboard.writeText(reply.command);
        note("已复制续聊命令");
      } catch {
        note(reply.command);
      }
    }),
  };

  async function createSession(input: NewSessionInput) {
    if (!connected) throw new Error("未连接");
    const reply = await bridge.invoke(hostRef.current, {
      type: "create_session",
      provider: input.provider,
      model: input.model,
      cwd: input.cwd,
      title: input.title,
      permission: input.permission,
    });
    if (reply.type !== "session") throw new Error("未能新建会话");
    setShowArchived(false);
    setActiveId(reply.id);
  }

  function mutate(command: Parameters<ClientBridge["invoke"]>[1]) {
    return bridge.invoke(hostRef.current, command).then((reply) => {
      if (reply.type !== "ok" && reply.type !== "session") throw new Error("操作失败");
    });
  }

  return controller;
}

function readTheme(): ThemeMode {
  try {
    return localStorage.getItem("meshagent-theme") === "dark" ? "dark" : "light";
  } catch {
    return "light";
  }
}
