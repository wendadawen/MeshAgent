// 只通过 ClientBridge 维护 Hub 连接、会话、未读、本地草稿、主题偏好与操作。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { ClientBridge, HostConnectionState, LocalDaemonStatus } from "../bridge/interface";
import type { DeviceInfo, EventEnvelope, ProviderInfo, QueuedMessage, SlashCommand } from "../protocol";
import { createMeshActions } from "./actions";
import { applyEnvelopes, type LiveData } from "./apply";
import {
  querySystemDark,
  readFontScale,
  readPinnedIds,
  readPreset,
  readSendKey,
  readThemePref,
  writeFontScale,
  writePinnedIds,
  writePreset,
  writeSendKey,
  writeThemePref,
  type SendKeyPref,
} from "./prefs";
import { foldTimeline, makeHelpEntries, unionEvents } from "./timeline";
import {
  messageOf,
  type LastUsedPreset,
  type MeshController,
  type SessionDraft,
  type ThemeMode,
  type ThemePref,
  type TimelineEntry,
} from "./types";

const EMPTY: LiveData = { sessions: [], events: [], queues: {}, unread: [], notice: null };
const EMPTY_QUEUE: QueuedMessage[] = [];
const EMPTY_DRAFT: SessionDraft = { text: "", images: [] };

export function useMeshStore(bridge: ClientBridge): MeshController {
  const hostRef = useRef("local");
  const [themePref, setThemePrefState] = useState<ThemePref>(() => readThemePref());
  const [fontScale, setFontScaleState] = useState<number>(() => readFontScale());
  const [sendKey, setSendKeyState] = useState<SendKeyPref>(() => readSendKey());
  const [pinnedList, setPinnedList] = useState<string[]>(() => readPinnedIds());
  const [sysDark, setSysDark] = useState<boolean>(() => querySystemDark());
  const [daemon, setDaemon] = useState<LocalDaemonStatus>({
    supported: false,
    running: false,
    wsUrl: null,
    nodeName: null,
  });
  const [daemonBusy, setDaemonBusy] = useState(false);
  const [connection, setConnection] = useState<HostConnectionState>({ state: "disconnected" });
  const [live, setLive] = useState<LiveData>(EMPTY);
  const [query, setQuery] = useState("");
  const [activeId, setActiveId] = useState<string | null>(null);
  const [providers, setProviders] = useState<ProviderInfo[]>([]);
  const [devices, setDevices] = useState<DeviceInfo[]>([]);
  const [slash, setSlash] = useState<SlashCommand[]>([]);
  const [drafts, setDrafts] = useState<Record<string, SessionDraft>>({});
  const [localNotes, setLocalNotes] = useState<Record<string, TimelineEntry[]>>({});
  const [lastPreset, setLastPreset] = useState<LastUsedPreset>(() => readPreset());

  const theme: ThemeMode = themePref === "system" ? (sysDark ? "dark" : "light") : themePref;
  const snapRef = useRef({ connected: false, activeId: null as string | null, daemonRunning: false });
  snapRef.current = { connected: connection.state === "connected", activeId, daemonRunning: daemon.running };

  useEffect(() => {
    const media = window.matchMedia("(prefers-color-scheme: dark)");
    const onChange = () => setSysDark(media.matches);
    media.addEventListener("change", onChange);
    return () => media.removeEventListener("change", onChange);
  }, []);

  useEffect(() => { document.documentElement.dataset.theme = theme; }, [theme]);
  useEffect(() => { document.documentElement.style.setProperty("--fz", String(fontScale)); }, [fontScale]);

  const setThemePref = useCallback((pref: ThemePref) => { setThemePrefState(pref); writeThemePref(pref); }, []);
  const setFontScale = useCallback((scale: number) => { setFontScaleState(scale); writeFontScale(scale); }, []);
  const setSendKey = useCallback((key: SendKeyPref) => { setSendKeyState(key); writeSendKey(key); }, []);
  const savePreset = useCallback((preset: LastUsedPreset) => { setLastPreset(preset); writePreset(preset); }, []);
  const togglePin = useCallback((sessionId: string) => {
    setPinnedList((prev) => {
      const next = prev.includes(sessionId) ? prev.filter((id) => id !== sessionId) : [sessionId, ...prev];
      writePinnedIds(next);
      return next;
    });
  }, []);

  useEffect(() => {
    if (!live.notice) return;
    const timer = window.setTimeout(() => setLive((prev) => ({ ...prev, notice: null })), 3200);
    return () => window.clearTimeout(timer);
  }, [live.notice]);

  useEffect(() => {
    let alive = true;
    const pending: EventEnvelope[] = [];
    let rafId = 0;
    const flush = () => {
      rafId = 0;
      if (!alive || pending.length === 0) return;
      const batch = pending.splice(0, pending.length);
      setLive((prev) => applyEnvelopes(prev, batch, snapRef.current.activeId));
    };
    const off = bridge.subscribe((event) => {
      if (!alive || event.hostId !== hostRef.current) return;
      if (event.kind === "state_changed") setConnection(event.connection);
      else if (event.kind === "envelope") {
        pending.push(event.envelope);
        if (!rafId) rafId = window.requestAnimationFrame(flush);
      }
    });
    void (async () => {
      try {
        let status = await bridge.localDaemonStatus();
        if (!alive) return;
        setDaemon(status);
        if (status.supported && !status.running) {
          setDaemonBusy(true);
          try {
            const target = await bridge.startLocalDaemon();
            if (!alive) return;
            hostRef.current = target.hostId;
            await bridge.connect(target);
            status = await bridge.localDaemonStatus();
            if (!alive) return;
            setDaemon(status);
            setConnection(await bridge.getHostState(target.hostId));
            return;
          } finally {
            if (alive) setDaemonBusy(false);
          }
        }
        if (status.running && status.wsUrl) {
          const target = status.supported
            ? await bridge.startLocalDaemon()
            : { hostId: hostRef.current, name: status.nodeName ?? "本机 Hub", lanUrls: [status.wsUrl] };
          if (!alive) return;
          hostRef.current = target.hostId;
          await bridge.connect(target);
          if (alive) setConnection(await bridge.getHostState(target.hostId));
        }
      } catch (err) {
        if (alive) setLive((prev) => ({ ...prev, notice: messageOf(err) }));
      }
    })();
    return () => {
      alive = false;
      if (rafId) window.cancelAnimationFrame(rafId);
      off();
    };
  }, [bridge]);

  useEffect(() => {
    if (connection.state !== "connected") return;
    let stale = false;
    void (async () => {
      try {
        const reply = await bridge.invoke(hostRef.current, { type: "list_sessions", include_archived: true, query: null });
        if (stale || reply.type !== "sessions") return;
        const sorted = [...reply.sessions].sort((a, b) => b.updated_at - a.updated_at);
        setLive((prev) => ({ ...prev, sessions: sorted }));
        setActiveId((cur) => cur ?? sorted.find((s) => !s.archived)?.id ?? sorted[0]?.id ?? null);
      } catch (err) {
        if (!stale) setLive((prev) => ({ ...prev, notice: messageOf(err) }));
      }
    })();
    return () => { stale = true; };
  }, [bridge, connection.state]);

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
    return () => { stale = true; };
  }, [bridge, connection.state]);

  useEffect(() => {
    if (!activeId || connection.state !== "connected") {
      setSlash([]);
      return;
    }
    let stale = false;
    setLive((prev) =>
      prev.unread.includes(activeId) ? { ...prev, unread: prev.unread.filter((id) => id !== activeId) } : prev,
    );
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
        setSlash(slashReply.type === "slash_commands" ? slashReply.commands : []);
      } catch (err) {
        if (!stale) setLive((prev) => ({ ...prev, notice: messageOf(err) }));
      }
    })();
    return () => { stale = true; };
  }, [bridge, connection.state, activeId]);

  const notify = useCallback((text: string | null) => setLive((prev) => ({ ...prev, notice: text })), []);
  const dismissNotice = useCallback(() => notify(null), [notify]);
  const selectSession = useCallback((sessionId: string) => {
    setActiveId(sessionId);
    setLive((prev) =>
      prev.unread.includes(sessionId) ? { ...prev, unread: prev.unread.filter((id) => id !== sessionId) } : prev,
    );
  }, []);
  const getDraft = useCallback((sessionId: string) => drafts[sessionId] ?? EMPTY_DRAFT, [drafts]);
  const setDraft = useCallback((sessionId: string, draft: SessionDraft) => {
    setDrafts((prev) => ({ ...prev, [sessionId]: draft }));
  }, []);

  const clearLocalNotes = useCallback((sessionId: string) => {
    setLocalNotes((prev) => (prev[sessionId] ? { ...prev, [sessionId]: [] } : prev));
  }, []);
  const showHelp = useCallback(() => {
    const sid = snapRef.current.activeId;
    if (!sid) return;
    setLocalNotes((prev) => ({ ...prev, [sid]: [...(prev[sid] ?? []), ...makeHelpEntries(Date.now())] }));
  }, []);

  const actions = useMemo(
    () =>
      createMeshActions({
        bridge,
        getHostId: () => hostRef.current,
        setHostId: (id) => { hostRef.current = id; },
        isConnected: () => snapRef.current.connected,
        getActiveId: () => snapRef.current.activeId,
        isDaemonRunning: () => snapRef.current.daemonRunning,
        setDaemonBusy, setDaemon, setConnection, setDevices, savePreset,
        onSessionSelected: selectSession, onCleared: clearLocalNotes, notify,
      }),
    [bridge, clearLocalNotes, notify, savePreset, selectSession],
  );

  const needle = query.trim().toLowerCase();
  const filtered = useMemo(
    () =>
      needle.length === 0
        ? live.sessions
        : live.sessions.filter((s) => `${s.title} ${s.cwd ?? ""} ${s.model}`.toLowerCase().includes(needle)),
    [live.sessions, needle],
  );
  const sessions = useMemo(() => filtered.filter((s) => !s.archived), [filtered]);
  const archivedSessions = useMemo(() => filtered.filter((s) => s.archived), [filtered]);
  const unreadIds = useMemo(() => new Set(live.unread), [live.unread]);
  const pinnedIds = useMemo(() => new Set(pinnedList), [pinnedList]);
  const timeline = useMemo(() => {
    const sessionEvents = live.events.filter((item) => item.session_id === activeId);
    const serverEntries = foldTimeline(sessionEvents);
    const notes = activeId ? (localNotes[activeId] ?? []) : [];
    if (notes.length === 0) return serverEntries;
    let clearedAt = 0;
    for (const ev of sessionEvents) if (ev.event.type === "session_cleared") clearedAt = Math.max(clearedAt, ev.ts);
    const visibleNotes = notes.filter((n) => n.ts >= clearedAt);
    return visibleNotes.length === 0 ? serverEntries : [...serverEntries, ...visibleNotes].sort((a, b) => a.ts - b.ts);
  }, [live.events, activeId, localNotes]);
  const active = useMemo(() => live.sessions.find((item) => item.id === activeId) ?? null, [live.sessions, activeId]);
  const queue = activeId ? (live.queues[activeId] ?? EMPTY_QUEUE) : EMPTY_QUEUE;
  const capabilities = useMemo(
    () => ({ canManageLocalDaemon: bridge.capabilities.canManageLocalDaemon }),
    [bridge.capabilities.canManageLocalDaemon],
  );

  return {
    theme, themePref, setThemePref, fontScale, setFontScale, sendKey, setSendKey,
    daemon, daemonBusy, connection, capabilities,
    sessions, archivedSessions, unreadIds, pinnedIds, togglePin, query, setQuery, activeId, active, selectSession,
    timeline, queue, providers, devices, slash, notice: live.notice, dismissNotice, notify,
    getDraft, setDraft, lastPreset, showHelp, ...actions,
  };
}
