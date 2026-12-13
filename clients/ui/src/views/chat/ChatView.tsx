// 对话页：顶栏 + 消息流 + 底部悬浮输入舱；不在底部时显示「回到底部 / 新消息」胶囊。

import {
  type KeyboardEvent as ReactKeyboardEvent,
  useCallback,
  useEffect,
  useMemo,
  useState,
} from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { ensureLoaded, loadEarlier, markSessionRead, openNewChat } from "../../state/actions";
import { registerBackHandler } from "../../state/back";
import { clearNotificationTarget, consumeNotificationTarget } from "../../state/notificationTarget";
import { useActiveSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { setNarrowView } from "../../state/ui";
import { Composer } from "../composer/Composer";
import { ChatSearchBar, findMatchingEntryKeys } from "./ChatSearchBar";
import { Collaboration } from "./Collaboration";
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

  // 同时监听 `loaded`：当 `onStreamLagged` 清空过期时间线后自动触发当前会话重拉，避免永久白屏。
  useEffect(() => {
    if (sessionId && connected && !loaded) void ensureLoaded(sessionId);
  }, [sessionId, connected, loaded]);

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
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [activeIdx, setActiveIdx] = useState(0);
  // 仅在搜索栏展开时订阅时间线条目，避免流式输出期间每帧触发整个对话外壳（TopBar/Composer/Collaboration）重渲染。
  const searchEntries = useMesh((s) => (searchOpen ? s.timelines[session.id]?.entries : undefined));

  const matchedKeys = useMemo(
    () => (searchOpen && searchEntries ? findMatchingEntryKeys(searchEntries, searchQuery) : []),
    [searchOpen, searchEntries, searchQuery],
  );
  const matchedSet = useMemo<ReadonlySet<string>>(
    () => (matchedKeys.length > 0 ? new Set(matchedKeys) : EMPTY_MATCHED_SET),
    [matchedKeys],
  );
  const safeIdx = matchedKeys.length > 0 ? Math.min(activeIdx, matchedKeys.length - 1) : 0;
  const activeMatchKey = matchedKeys[safeIdx] ?? null;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "f" && !e.shiftKey && !e.altKey) {
        // 对话框或全屏覆盖层打开、以及窄屏未在对话页时不抢焦点。
        if (document.querySelector('[role="dialog"], [data-fullscreen-overlay]')) return;
        if (props.narrow && useMesh.getState().narrowView !== "chat") return;
        e.preventDefault();
        setSearchOpen(true);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [props.narrow]);

  const stepMatch = useCallback(
    (delta: number) => {
      if (matchedKeys.length === 0) return;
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
      closeSearch();
      return true;
    });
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
}) {
  const loaded = useMesh((s) => s.timelines[props.session.id]?.loaded === true);
  const narrowView = useMesh((s) => s.narrowView);
  const visible = !props.narrow || narrowView !== "list";
  const read = useCallback(() => {
    const s = useMesh.getState();
    const hasTarget = s.notificationTarget !== null;
    const isUnread =
      props.session.unread || s.sessions.some((x) => x.id === props.session.id && x.unread);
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
  const firstSeq = useMesh((s) => s.timelines[props.session.id]?.firstSeq ?? null);
  const lastChatSeq = useMesh((s) => s.timelines[props.session.id]?.lastChatSeq ?? 0);
  const hasMore = useMesh((s) => s.timelines[props.session.id]?.hasMore ?? false);
  const loadingMore = useMesh((s) => s.timelines[props.session.id]?.loadingMore ?? false);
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
  const { scroll, flow, dock, away, fresh, onScroll, jump, unstick, followIfSticky } =
    useChatScroll(firstSeq, lastChatSeq, {
      loaded,
      hasMore,
      loadingMore,
      visible,
      onLoadEarlier,
      notificationTarget,
      onNotificationTargetApplied: consumeNotificationTarget,
    });

  useEffect(() => {
    if (!props.activeMatchKey || !flow.current) return;
    const target = flow.current.querySelector(
      `[data-entry-key="${CSS.escape(props.activeMatchKey)}"]`,
    );
    if (!target) return;
    unstick();
    target.scrollIntoView?.({ block: "center", behavior: "smooth" });
  }, [props.activeMatchKey, flow, unstick]);

  // 滚轮与触控开始必须挂 passive 监听，避免 React 非 passive Capture 阻塞浏览器合成器滚动。
  useEffect(() => {
    const el = scroll.current;
    if (!el) return;
    el.addEventListener("wheel", read, { passive: true, capture: true });
    el.addEventListener("touchstart", read, { passive: true, capture: true });
    return () => {
      el.removeEventListener("wheel", read, true);
      el.removeEventListener("touchstart", read, true);
    };
  }, [scroll, read]);

  return (
    <div
      className={styles.scroll}
      ref={scroll}
      onScroll={onScroll}
      onPointerDownCapture={read}
      onKeyDownCapture={onReadKey}
      onInputCapture={read}
    >
      <div className={styles.column}>
        <div className={styles.flow} ref={flow}>
          <Flow
            session={props.session}
            scrollRef={scroll}
            flowRef={flow}
            matchedKeys={props.matchedKeys}
            activeMatchKey={props.activeMatchKey}
            notificationTarget={notificationTarget}
            onUnstick={unstick}
          />
          {!props.session.parent_id ? <Collaboration session={props.session} /> : null}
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
            <Composer session={props.session} onSent={followIfSticky} />
          </div>
        </div>
      </div>
    </div>
  );
}
