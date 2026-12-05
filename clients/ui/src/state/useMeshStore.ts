// 只通过 ClientBridge 维护连接、会话与第 1 阶段操作。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { ClientBridge, HostConnectionState, LocalDaemonStatus } from "../bridge/interface";
import type { ProviderInfo, QueuedMessage, SlashCommand } from "../protocol";
import { createMeshActions } from "./actions";
import { applyEnvelopes, type LiveData } from "./apply";
import { foldTimeline, unionEvents } from "./timeline";
import { messageOf, type MeshController, type ThemeMode } from "./types";

const EMPTY: LiveData = { sessions: [], events: [], queues: {}, notice: null };
const EMPTY_QUEUE: QueuedMessage[] = [];

export function useMeshStore(bridge: ClientBridge): MeshController {
  const hostRef = useRef("local");
  const [theme, setTheme] = useState<ThemeMode>(() => readTheme());
  const [daemon, setDaemon] = useState<LocalDaemonStatus>({
    supported: false,
    running: false,
    wsUrl: null,
    nodeName: null,
  });
  const [daemonBusy, setDaemonBusy] = useState(false);
  const [connection, setConnection] = useState<HostConnectionState>({ state: "disconnected" });
  const [live, setLive] = useState<LiveData>(EMPTY);
  const [showArchived, setShowArchived] = useState(false);
  const [query, setQuery] = useState("");
  const [activeId, setActiveId] = useState<string | null>(null);
  const [providers, setProviders] = useState<ProviderInfo[]>([]);
  const [slash, setSlash] = useState<SlashCommand[]>([]);

  const snapRef = useRef({
    query: "",
    archived: false,
    connected: false,
    activeId: null as string | null,
    daemonRunning: false,
  });
  snapRef.current = {
    query,
    archived: showArchived,
    connected: connection.state === "connected",
    activeId,
    daemonRunning: daemon.running,
  };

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
    let pending: Parameters<typeof applyEnvelopes>[1] = [];
    let rafId: number | null = null;
    const flush = () => {
      rafId = null;
      if (!alive || pending.length === 0) return;
      const batch = pending;
      pending = [];
      setLive((prev) => applyEnvelopes(prev, batch, snapRef.current));
    };
    const unsub = bridge.subscribe((event) => {
      if (!alive) return;
      if (event.kind === "state_changed") {
        hostRef.current = event.hostId;
        setConnection(event.connection);
        return;
      }
      pending.push(event.envelope);
      if (rafId === null) {
        rafId = window.requestAnimationFrame(flush);
      }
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
      if (rafId !== null) window.cancelAnimationFrame(rafId);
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
    if (!activeId || connection.state !== "connected") {
      setSlash([]);
      return;
    }
    let stale = false;
    void (async () => {
      try {
        const reply = await bridge.invoke(hostRef.current, { type: "get_session", session_id: activeId });
        if (stale || reply.type !== "session_detail") return;
        const slashReply = await bridge.invoke(hostRef.current, {
          type: "list_slash_commands",
          session_id: activeId,
        });
        if (stale) return;
        setLive((prev) => ({
          ...prev,
          events: unionEvents(prev.events, reply.events),
          queues: { ...prev.queues, [activeId]: reply.queue },
        }));
        setSlash(slashReply.type === "slash_commands" ? slashReply.commands : []);
      } catch (err) {
        if (!stale) setLive((prev) => ({ ...prev, notice: messageOf(err) }));
      }
    })();
    return () => {
      stale = true;
    };
  }, [bridge, connection.state, activeId]);

  const notify = useCallback((text: string | null) => {
    setLive((prev) => ({ ...prev, notice: text }));
  }, []);

  const toggleTheme = useCallback(() => {
    setTheme((prev) => (prev === "dark" ? "light" : "dark"));
  }, []);

  const dismissNotice = useCallback(() => notify(null), [notify]);

  const actions = useMemo(
    () =>
      createMeshActions({
        bridge,
        getHostId: () => hostRef.current,
        setHostId: (hostId) => {
          hostRef.current = hostId;
        },
        isConnected: () => snapRef.current.connected,
        getActiveId: () => snapRef.current.activeId,
        isDaemonRunning: () => snapRef.current.daemonRunning,
        setDaemonBusy,
        setDaemon,
        setConnection,
        onSessionSelected: (sessionId) => {
          setShowArchived(false);
          setActiveId(sessionId);
        },
        notify,
      }),
    [bridge, notify],
  );

  const timeline = useMemo(
    () => foldTimeline(live.events.filter((item) => item.session_id === activeId)),
    [live.events, activeId],
  );
  const active = useMemo(
    () => live.sessions.find((item) => item.id === activeId) ?? null,
    [live.sessions, activeId],
  );
  const queue = activeId ? (live.queues[activeId] ?? EMPTY_QUEUE) : EMPTY_QUEUE;
  const capabilities = useMemo(
    () => ({ canManageLocalDaemon: bridge.capabilities.canManageLocalDaemon }),
    [bridge.capabilities.canManageLocalDaemon],
  );

  return {
    theme,
    toggleTheme,
    daemon,
    daemonBusy,
    connection,
    capabilities,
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
    dismissNotice,
    ...actions,
  };
}

function readTheme(): ThemeMode {
  try {
    return localStorage.getItem("meshagent-theme") === "dark" ? "dark" : "light";
  } catch {
    return "light";
  }
}
