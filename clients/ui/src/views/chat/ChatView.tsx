// 对话页：顶栏 + 消息流 + 底部悬浮输入舱；不在底部时显示「回到底部 / 新消息」胶囊。

import {
  type KeyboardEvent as ReactKeyboardEvent,
  useCallback,
  useDeferredValue,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { isNativeImeEvent } from "../../components/keys";
import {
  ensureLoaded,
  loadEarlier,
  markSessionRead,
  openNewChat,
  retryLoadSession,
} from "../../state/actions";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import { subscribeHostResume } from "../../state/connection";
import { clearNotificationTarget, consumeNotificationTarget } from "../../state/notificationTarget";
import { usePrefs } from "../../state/prefs";
import { sessionById, useActiveSession, useTimeline } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { setNarrowView } from "../../state/ui";
import { Composer } from "../composer/Composer";
import { ChatSearchBar, findMatchingEntryKeys } from "./ChatSearchBar";
import { Collaboration } from "./Collaboration";
import { DecisionDock } from "./DecisionDock";
import { Flow } from "./Flow";
import { NewChat } from "./NewChat";
import { TopBar } from "./TopBar";
import { useChatScroll } from "./useChatScroll";
import styles from "./ChatView.module.css";

export function ChatView(props: { narrow: boolean; collapsed: boolean; onExpand: () => void }) {
  const hubId = useMesh((s) => s.hubId);
  const session = useActiveSession();
  const start = useMesh((s) => s.newChat);
  const connected = useMesh((s) => s.connection.state === "connected");
  const sessionId = session?.id ?? null;
  const loaded = useMesh((s) => (sessionId ? Boolean(s.timelines[sessionId]?.loaded) : false));
  const loadError = useMesh((s) => (sessionId ? (s.sessionLoadErrors[sessionId] ?? null) : null));
  const loadGen = useMesh((s) => s.sessionLoadGen);
  const [docVisible, setDocVisible] = useState(
    () => typeof document === "undefined" || !document.hidden,
  );

  useEffect(() => {
    if (typeof document === "undefined") return;
    const sync = () => {
      const visible = !document.hidden;
      setDocVisible(visible);
      if (visible) {
        const s = useMesh.getState();
        const sid = s.activeId;
        if (
          sid &&
          s.connection.state === "connected" &&
          !s.timelines[sid]?.loaded &&
          s.sessionLoadErrors[sid]
        ) {
          void retryLoadSession(sid);
        }
      }
    };
    document.addEventListener("visibilitychange", sync);
    const offResume = subscribeHostResume(sync);
    return () => {
      document.removeEventListener("visibilitychange", sync);
      offResume();
    };
  }, []);

  // 同时监听 `loaded`、`docVisible` 与 `loadGen`：仅在页面前台可见时补拉，避免后台冻结期间发出的请求锁死错误态。
  useEffect(() => {
    if (sessionId && connected && docVisible && !loaded && !loadError) void ensureLoaded(sessionId);
  }, [sessionId, connected, docVisible, loaded, loadError, loadGen]);

  if (start) return <NewChat key={start.key} draft={start} {...props} />;
  if (!session) {
    return (
      <section className={styles.chat}>
        {props.narrow || props.collapsed ? (
          <div className={styles.welcomeBar}>
            {props.narrow ? (
              <IconButton title="返回会话列表" onClick={() => setNarrowView("list")}>
                <Icon name="back" />
              </IconButton>
            ) : (
              <IconButton title="展开侧栏" onClick={props.onExpand}>
                <Icon name="sidebar" size={15} />
              </IconButton>
            )}
          </div>
        ) : null}
        <div className={styles.welcome}>
          <p>选择或新建会话</p>
          <Button variant="primary" onClick={() => openNewChat()}>
            <Icon name="compose" size={15} />
            新建会话
          </Button>
        </div>
      </section>
    );
  }
  return (
    <ActiveChatView
      key={`${hubId ?? ""}:${session.id}`}
      session={session}
      narrow={props.narrow}
      collapsed={props.collapsed}
      onExpand={props.onExpand}
    />
  );
}

const EMPTY_MATCHED_SET: ReadonlySet<string> = new Set();

function ActiveChatView(props: {
  session: Session;
  narrow: boolean;
  collapsed: boolean;
  onExpand: () => void;
}) {
  const { session } = props;
  const narrowRef = useRef(props.narrow);
  narrowRef.current = props.narrow;
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [activeIdx, setActiveIdx] = useState(0);
  const [searchNavTick, setSearchNavTick] = useState(0);
  // 仅在搜索栏展开时订阅时间线条目，并用 useDeferredValue 延后流式重扫，避免每帧阻塞主线程。
  const searchEntries = useMesh((s) => (searchOpen ? s.timelines[session.id]?.entries : undefined));
  const deferredEntries = useDeferredValue(searchEntries);
  const deferredQuery = useDeferredValue(searchQuery);
  const prevMatchRef = useRef<{ keys: string[]; set: ReadonlySet<string> }>({
    keys: [],
    set: EMPTY_MATCHED_SET,
  });

  const { matchedKeys, matchedSet } = useMemo(() => {
    const nextKeys =
      searchOpen && deferredEntries ? findMatchingEntryKeys(deferredEntries, deferredQuery) : [];
    const prev = prevMatchRef.current;
    if (
      prev.keys.length === nextKeys.length &&
      prev.keys.every((key, idx) => key === nextKeys[idx])
    ) {
      return { matchedKeys: prev.keys, matchedSet: prev.set };
    }
    const nextSet = nextKeys.length > 0 ? new Set(nextKeys) : EMPTY_MATCHED_SET;
    prevMatchRef.current = { keys: nextKeys, set: nextSet };
    return { matchedKeys: nextKeys, matchedSet: nextSet };
  }, [searchOpen, deferredEntries, deferredQuery]);
  const safeIdx = matchedKeys.length > 0 ? Math.min(activeIdx, matchedKeys.length - 1) : 0;
  const activeMatchKey = matchedKeys[safeIdx] ?? null;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (
        (e.metaKey || e.ctrlKey) &&
        e.key.toLowerCase() === "f" &&
        !e.shiftKey &&
        !e.altKey &&
        !e.defaultPrevented &&
        !isNativeImeEvent(e)
      ) {
        // 对话框或全屏覆盖层打开、窄屏未在对话页、桌面工作区最大化、或焦点位于工作区面板内时不抢焦点。
        if (document.querySelector('[role="dialog"], [data-fullscreen-overlay]')) return;
        const s = useMesh.getState();
        if (props.narrow) {
          if (s.narrowView !== "chat") return;
        } else if (Boolean(s.panels[session.id]?.open) && usePrefs.getState().panelMaximized) {
          return;
        }
        const inWorkspace = (node: EventTarget | null) =>
          node instanceof Element && Boolean(node.closest("[data-workspace-panel]"));
        if (inWorkspace(e.target) || inWorkspace(document.activeElement)) return;
        e.preventDefault();
        setSearchOpen(true);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [props.narrow, session.id]);

  const stepMatch = useCallback(
    (delta: number) => {
      if (matchedKeys.length === 0) return;
      setSearchNavTick((n) => n + 1);
      setActiveIdx((cur) => (cur + delta + matchedKeys.length) % matchedKeys.length);
    },
    [matchedKeys.length],
  );

  const closeSearch = useCallback(() => {
    setSearchOpen(false);
    setSearchQuery("");
    setActiveIdx(0);
  }, []);

  useEffect(() => {
    if (!searchOpen) return;
    return registerBackHandler(() => {
      if (narrowRef.current && useMesh.getState().narrowView !== "chat") return false;
      closeSearch();
      return true;
    }, BACK_PRIORITY.overlay);
  }, [searchOpen, closeSearch]);

  const toggleSearch = useCallback(() => {
    setSearchOpen((open) => {
      if (open) {
        setSearchQuery("");
        setActiveIdx(0);
        return false;
      }
      return true;
    });
  }, []);

  return (
    <section className={styles.chat}>
      <TopBar
        session={session}
        narrow={props.narrow}
        collapsed={props.collapsed}
        onExpand={props.onExpand}
        searchOpen={searchOpen}
        onToggleSearch={toggleSearch}
      />
      {searchOpen ? (
        <ChatSearchBar
          query={searchQuery}
          matchCount={matchedKeys.length}
          activeIndex={safeIdx}
          onChange={(q) => {
            setSearchQuery(q);
            setActiveIdx(0);
          }}
          onPrev={() => stepMatch(-1)}
          onNext={() => stepMatch(1)}
          onClose={closeSearch}
        />
      ) : null}
      <div className={styles.stage}>
        <ChatScroll
          session={session}
          narrow={props.narrow}
          matchedKeys={matchedSet}
          activeMatchKey={activeMatchKey}
          searchNavTick={searchNavTick}
        />
      </div>
    </section>
  );
}

const MODIFIER_KEYS = new Set(["Meta", "Control", "Alt", "Shift", "CapsLock"]);

function ChatScroll(props: {
  session: Session;
  narrow: boolean;
  matchedKeys: ReadonlySet<string>;
  activeMatchKey: string | null;
  searchNavTick: number;
}) {
  const hubId = useMesh((s) => s.hubId);
  const timeline = useTimeline(props.session.id);
  const connected = useMesh((s) => s.connection.state === "connected");
  const loadError = useMesh((s) => s.sessionLoadErrors[props.session.id] ?? null);
  const narrowView = useMesh((s) => s.narrowView);
  const prevNarrowViewRef = useRef(narrowView);
  const visible = !props.narrow || narrowView !== "list";
  const pageActive = !props.narrow || narrowView === "chat";

  // 窄屏从当前可见对话返回会话列表（如系统返回手势）时主动消读，防止列表页残留未读绿点。
  useEffect(() => {
    const prev = prevNarrowViewRef.current;
    prevNarrowViewRef.current = narrowView;
    if (!props.narrow || prev !== "chat" || narrowView !== "list") return;
    const s = useMesh.getState();
    if (s.mode === "chat" && s.activeId === props.session.id && !s.dialog && !s.lightbox) {
      void markSessionRead(props.session.id);
    }
  }, [props.narrow, narrowView, props.session.id]);
  const read = useCallback(() => {
    const s = useMesh.getState();
    const hasTarget = s.notificationTarget !== null;
    const isUnread =
      props.session.unread || Boolean(sessionById(s.sessions, props.session.id)?.unread);
    if (!hasTarget && !isUnread) return;
    if (hasTarget) clearNotificationTarget();
    if (
      isUnread &&
      s.mode === "chat" &&
      s.activeId === props.session.id &&
      (!props.narrow || s.narrowView === "chat") &&
      !s.dialog &&
      !s.lightbox
    ) {
      void markSessionRead(props.session.id);
    }
  }, [props.session.id, props.session.unread, props.narrow]);
  const onReadKey = useCallback(
    (e: ReactKeyboardEvent<HTMLDivElement>) => {
      // 忽略纯修饰键与系统/窗口级组合键（如 Cmd+Tab），避免切窗时替用户自动标记已读。
      if (MODIFIER_KEYS.has(e.key) || e.metaKey || e.ctrlKey || e.altKey) return;
      read();
    },
    [read],
  );
  const notificationTarget = useMesh((s) =>
    s.notificationTarget &&
    s.notificationTarget.hubId === s.hubId &&
    s.notificationTarget.sessionId === props.session.id
      ? s.notificationTarget
      : null,
  );
  const onLoadEarlier = useCallback(() => {
    void loadEarlier(props.session.id);
  }, [props.session.id]);
  const onRetryLoad = useCallback(() => {
    void retryLoadSession(props.session.id);
  }, [props.session.id]);
  const {
    scroll,
    flow,
    dock,
    topSpacerRef,
    bottomSpacerRef,
    range,
    away,
    fresh,
    onScroll,
    jump,
    followOnSend,
  } = useChatScroll({
    entries: timeline.entries,
    firstSeq: timeline.firstSeq,
    lastSeq: timeline.lastSeq,
    loaded: timeline.loaded,
    hasMore: timeline.hasMore,
    loadingMore: timeline.loadingMore,
    loadEarlierFailed: timeline.loadEarlierFailed,
    connected,
    visible,
    narrow: props.narrow,
    memoryKey: `${hubId ?? ""}:${props.session.id}`,
    activeMatchKey: props.activeMatchKey,
    searchNavTick: props.searchNavTick,
    notificationTarget,
    onLoadEarlier,
    onNotificationTargetApplied: consumeNotificationTarget,
    onUserInteract: read,
  });

  return (
    <div
      className={styles.chatBody}
      onPointerDownCapture={read}
      onKeyDownCapture={onReadKey}
      onInputCapture={read}
    >
      <div className={styles.scrollArea}>
        <div className={styles.scroll} ref={scroll} onScroll={onScroll}>
          <div className={styles.column}>
            <div className={styles.flow} ref={flow}>
              <Flow
                session={props.session}
                entries={timeline.entries}
                loaded={timeline.loaded}
                loadError={loadError}
                onRetryLoad={onRetryLoad}
                loadingMore={timeline.loadingMore}
                loadEarlierFailed={timeline.loadEarlierFailed}
                onRetryLoadEarlier={onLoadEarlier}
                range={range}
                topSpacerRef={topSpacerRef}
                bottomSpacerRef={bottomSpacerRef}
                matchedKeys={props.matchedKeys}
                activeMatchKey={props.activeMatchKey}
                active={pageActive}
              />
              {!props.session.parent_id ? <Collaboration session={props.session} /> : null}
            </div>
          </div>
        </div>
      </div>
      <div className={styles.dock} ref={dock}>
        <div className={styles.dockIn}>
          {away ? (
            <button
              type="button"
              className={fresh ? `${styles.jump} ${styles.jumpNew}` : styles.jump}
              aria-label={fresh ? "查看新消息" : "回到底部"}
              onClick={jump}
            >
              <Icon name="down" size={14} />
              {fresh ? "新消息" : null}
            </button>
          ) : null}
          <DecisionDock session={props.session} />
          <Composer session={props.session} onSent={followOnSend} />
        </div>
      </div>
    </div>
  );
}
