// 对话页：顶栏 + 消息流 + 底部悬浮输入舱；不在底部时显示「回到底部 / 新消息」胶囊。

import {
  type CompositionEvent as ReactCompositionEvent,
  type KeyboardEvent as ReactKeyboardEvent,
  useCallback,
  useDeferredValue,
  useEffect,
  useRef,
  useState,
} from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { isNativeImeEvent } from "../../components/keys";
import { registerEscapeHandler } from "../../components/overlays";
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
import { sessionById } from "../../state/sessionIndex";
import { useActiveSession, useTimeline } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { setNarrowView } from "../../state/ui";
import { Composer } from "../composer/Composer";
import { ChatCollabRail, useChatCollabRail } from "./ChatCollabRail";
import { ChatSearchBar, useChatSearchMatches } from "./ChatSearchBar";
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
          <Button variant="primary" disabled={!hubId || !connected} onClick={() => openNewChat()}>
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

function ActiveChatView(props: {
  session: Session;
  narrow: boolean;
  collapsed: boolean;
  onExpand: () => void;
}) {
  const { session } = props;
  const sectionRef = useRef<HTMLElement>(null);
  const narrowRef = useRef(props.narrow);
  narrowRef.current = props.narrow;
  const lastFocusRef = useRef<HTMLElement | null>(null);
  const compEndAtRef = useRef<number | null>(null);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [activeIdx, setActiveIdx] = useState(0);
  const [searchNavTick, setSearchNavTick] = useState(0);
  const [searchFocusTick, setSearchFocusTick] = useState(0);
  const prevMatchAnchorRef = useRef<{ query: string; entryKey: string; partId?: string } | null>(
    null,
  );
  // 仅在搜索栏展开时订阅时间线条目，结合 useDeferredValue 与流式 250ms 节流避免每帧阻塞主线程。
  const searchEntries = useMesh((s) => (searchOpen ? s.timelines[session.id]?.entries : undefined));
  const deferredEntries = useDeferredValue(searchEntries);
  const deferredQuery = useDeferredValue(searchQuery);
  const { matches, matchedSet } = useChatSearchMatches(deferredEntries, deferredQuery, searchOpen);

  // 跨页搜索期间 loadEarlier 前插旧匹配时，按 entryKey+partId 重定位下标，避免静默漂移丢掉当前命中。
  const anchor = prevMatchAnchorRef.current;
  let safeIdx = matches.length > 0 ? Math.min(activeIdx, matches.length - 1) : 0;
  if (matches.length > 0 && anchor && anchor.query === searchQuery) {
    const cur = matches[safeIdx];
    if (!cur || cur.entryKey !== anchor.entryKey || cur.partId !== anchor.partId) {
      const relocated = matches.findIndex(
        (m) => m.entryKey === anchor.entryKey && m.partId === anchor.partId,
      );
      if (relocated >= 0) safeIdx = relocated;
    }
  }
  const activeMatch = matches[safeIdx] ?? null;
  const activeMatchKey = activeMatch?.entryKey ?? null;
  const activeMatchPartId = activeMatch?.partId ?? null;
  useEffect(() => {
    if (safeIdx !== activeIdx) setActiveIdx(safeIdx);
    prevMatchAnchorRef.current = activeMatch
      ? { query: searchQuery, entryKey: activeMatch.entryKey, partId: activeMatch.partId }
      : null;
  }, [safeIdx, activeIdx, activeMatch, searchQuery]);

  const openAndFocusSearch = useCallback(() => {
    if (!searchOpen && document.activeElement instanceof HTMLElement) {
      lastFocusRef.current = document.activeElement;
    }
    setSearchOpen(true);
    setSearchFocusTick((n) => n + 1);
  }, [searchOpen]);

  useEffect(() => {
    if (!searchOpen || searchFocusTick === 0) return;
    const input = sectionRef.current?.querySelector<HTMLInputElement>(
      'input[aria-label="搜索当前会话"]',
    );
    input?.focus({ preventScroll: true });
    input?.select();
  }, [searchOpen, searchFocusTick]);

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
        // 对话框、右键菜单、下拉框或全屏覆盖层打开、窄屏未在对话页、桌面工作区最大化、或焦点位于工作区面板内时不抢焦点。
        if (
          document.querySelector(
            '[role="dialog"], [role="alertdialog"], [data-fullscreen-overlay], [role="menu"], [role="listbox"], [data-ss-pop], [data-mesh-popover], [data-file-mention="true"]',
          )
        ) {
          return;
        }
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
        openAndFocusSearch();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [props.narrow, session.id, openAndFocusSearch]);

  const stepMatch = useCallback(
    (delta: number) => {
      if (matches.length === 0) return;
      prevMatchAnchorRef.current = null;
      setSearchNavTick((n) => n + 1);
      setActiveIdx((cur) => {
        const len = matches.length;
        const base = Math.min(cur, len - 1);
        return (((base + delta) % len) + len) % len;
      });
    },
    [matches.length],
  );

  const restoreFocusRafRef = useRef<number | null>(null);
  useEffect(
    () => () => {
      if (restoreFocusRafRef.current !== null) {
        window.cancelAnimationFrame(restoreFocusRafRef.current);
        restoreFocusRafRef.current = null;
      }
    },
    [],
  );

  const closeSearch = useCallback(() => {
    prevMatchAnchorRef.current = null;
    setSearchOpen(false);
    setSearchQuery("");
    setActiveIdx(0);
    const restore = lastFocusRef.current;
    lastFocusRef.current = null;
    if (restoreFocusRafRef.current !== null) {
      window.cancelAnimationFrame(restoreFocusRafRef.current);
    }
    restoreFocusRafRef.current = window.requestAnimationFrame(() => {
      restoreFocusRafRef.current = null;
      const active = document.activeElement;
      // 若关闭后焦点已主动移至其他控件，绝不强行抢回旧焦点。
      if (active && active !== document.body && active !== document.documentElement) return;
      if (restore && restore.isConnected) {
        restore.focus({ preventScroll: true });
      } else {
        sectionRef.current
          ?.querySelector<HTMLButtonElement>("[data-chat-search-toggle]")
          ?.focus({ preventScroll: true });
      }
    });
  }, []);

  const canCloseSearchOnEsc = useCallback(
    () =>
      !(narrowRef.current && useMesh.getState().narrowView !== "chat") &&
      !document.querySelector(
        '[role="dialog"], [role="alertdialog"], [data-fullscreen-overlay], [data-ss-pop], [data-mesh-popover], [role="menu"], [role="listbox"], [data-file-mention="true"]',
      ),
    [],
  );

  useEffect(() => {
    if (!searchOpen) return;
    const offBack = registerBackHandler(() => {
      if (narrowRef.current && useMesh.getState().narrowView !== "chat") return false;
      closeSearch();
      return true;
    }, BACK_PRIORITY.overlay);
    const offEscape = registerEscapeHandler(() => {
      if (!canCloseSearchOnEsc()) return false;
      closeSearch();
      return true;
    }, 1);
    return () => {
      offBack();
      offEscape();
    };
  }, [searchOpen, closeSearch, canCloseSearchOnEsc]);

  const onSearchCompositionStart = useCallback(() => {
    compEndAtRef.current = null;
  }, []);

  const onSearchCompositionEnd = useCallback((e: ReactCompositionEvent<HTMLElement>) => {
    compEndAtRef.current = e.timeStamp;
  }, []);

  const onSearchEscCapture = useCallback(
    (e: ReactKeyboardEvent<HTMLElement>) => {
      if (e.key !== "Escape") {
        compEndAtRef.current = null;
        return;
      }
      if (!searchOpen || e.defaultPrevented || isNativeImeEvent(e.nativeEvent)) {
        compEndAtRef.current = null;
        return;
      }
      if (compEndAtRef.current !== null) {
        const delta = e.timeStamp - compEndAtRef.current;
        compEndAtRef.current = null;
        if (delta >= 0 && delta <= 24) return;
      }
      const target = e.target;
      if (
        target instanceof Element &&
        (target.closest("[data-workspace-panel]") ||
          target.closest("[data-decision-card]") ||
          target.closest("[data-queue-tray]") ||
          (target.tagName === "INPUT" && target.closest("header")))
      ) {
        return;
      }
      if (!canCloseSearchOnEsc()) return;
      e.preventDefault();
      e.stopPropagation();
      closeSearch();
    },
    [searchOpen, canCloseSearchOnEsc, closeSearch],
  );

  const toggleSearch = useCallback(() => {
    if (searchOpen) {
      closeSearch();
    } else {
      openAndFocusSearch();
    }
  }, [searchOpen, closeSearch, openAndFocusSearch]);

  const collabRail = useChatCollabRail(session, props.narrow);

  return (
    <section
      ref={sectionRef}
      className={styles.chat}
      onCompositionStartCapture={onSearchCompositionStart}
      onCompositionEndCapture={onSearchCompositionEnd}
      onKeyDownCapture={onSearchEscCapture}
    >
      <TopBar
        session={session}
        narrow={props.narrow}
        collapsed={props.collapsed}
        onExpand={props.onExpand}
        searchOpen={searchOpen}
        onToggleSearch={toggleSearch}
        collabRailActiveCount={
          collabRail.canShow && !collabRail.visible ? collabRail.activeCount : undefined
        }
        onOpenCollabRail={collabRail.canShow && !collabRail.visible ? collabRail.open : undefined}
      />
      {searchOpen ? (
        <ChatSearchBar
          query={searchQuery}
          matchCount={matches.length}
          activeIndex={safeIdx}
          onChange={(q) => {
            prevMatchAnchorRef.current = null;
            setSearchQuery(q);
            setActiveIdx(0);
            setSearchNavTick((n) => n + 1);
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
          hideInlineCollab={collabRail.visible}
          matchedKeys={matchedSet}
          activeMatchKey={activeMatchKey}
          activeMatchPartId={activeMatchPartId}
          activeMatchQuery={searchQuery}
          searchNavTick={searchNavTick}
        />
        {collabRail.visible ? (
          <ChatCollabRail
            session={session}
            active={!props.narrow}
            onCollapse={collabRail.collapse}
          />
        ) : null}
      </div>
    </section>
  );
}

const MODIFIER_KEYS = new Set(["Meta", "Control", "Alt", "Shift", "CapsLock"]);

function ChatScroll(props: {
  session: Session;
  narrow: boolean;
  hideInlineCollab?: boolean;
  matchedKeys: ReadonlySet<string>;
  activeMatchKey: string | null;
  activeMatchPartId: string | null;
  activeMatchQuery?: string;
  searchNavTick: number;
}) {
  const hubId = useMesh((s) => s.hubId);
  const timeline = useTimeline(props.session.id);
  const connected = useMesh((s) => s.connection.state === "connected");
  const loadError = useMesh((s) => s.sessionLoadErrors[props.session.id] ?? null);
  const narrowView = useMesh((s) => s.narrowView);
  const prevNarrowViewRef = useRef(narrowView);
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
    const target = s.notificationTarget;
    // 会话仍在加载（!tl.loaded）期间，偶发点击不提前清除尚未消费的 notificationTarget。
    const canClearTarget =
      target !== null &&
      (target.sessionId !== props.session.id || Boolean(s.timelines[props.session.id]?.loaded));
    const isUnread =
      props.session.unread || Boolean(sessionById(s.sessions, props.session.id)?.unread);
    if (!canClearTarget && !isUnread) return;
    if (canClearTarget) clearNotificationTarget();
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
    loadEarlier: triggerLoadEarlier,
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
    visible: pageActive,
    narrow: props.narrow,
    memoryKey: `${hubId ?? ""}:${props.session.id}`,
    activeMatchKey: props.activeMatchKey,
    activeMatchPartId: props.activeMatchPartId,
    activeMatchQuery: props.activeMatchQuery,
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
                connected={connected}
                hasMore={timeline.hasMore}
                onLoadEarlier={triggerLoadEarlier}
                loadingMore={timeline.loadingMore}
                loadEarlierFailed={timeline.loadEarlierFailed}
                range={range}
                topSpacerRef={topSpacerRef}
                bottomSpacerRef={bottomSpacerRef}
                matchedKeys={props.matchedKeys}
                activeMatchKey={props.activeMatchKey}
                activeMatchPartId={props.activeMatchPartId}
                active={pageActive}
              />
              {!props.session.parent_id && !props.hideInlineCollab ? (
                <Collaboration session={props.session} active={pageActive} />
              ) : null}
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
          <div className={styles.dockScroll}>
            <DecisionDock session={props.session} />
            <Composer session={props.session} onSent={followOnSend} />
          </div>
        </div>
      </div>
    </div>
  );
}
