// 对话页：顶栏 + 消息流 + 底部悬浮输入舱；不在底部时显示「回到底部 / 新消息」胶囊。

import { useCallback, useEffect } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { ensureLoaded, loadEarlier } from "../../state/actions";
import { useActiveSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { openDialog, setNarrowView } from "../../state/ui";
import { Composer } from "../composer/Composer";
import { Flow } from "./Flow";
import { SideChatDrawer } from "./SideChatDrawer";
import { TopBar } from "./TopBar";
import { useChatScroll } from "./useChatScroll";
import styles from "./ChatView.module.css";

export function ChatView(props: { narrow: boolean; collapsed: boolean; onExpand: () => void }) {
  const session = useActiveSession();
  const connected = useMesh((s) => s.connection.state === "connected");
  const sessionId = session?.id ?? null;
  const loaded = useMesh((s) => (sessionId ? Boolean(s.timelines[sessionId]?.loaded) : false));
  const sideOpen = useMesh((s) => (sessionId ? Boolean(s.sideOpen[sessionId]) : false));

  // 同时监听 `loaded`：当 `onStreamLagged` 清空过期时间线后自动触发当前会话重拉，避免永久白屏。
  useEffect(() => {
    if (sessionId && connected && !loaded) void ensureLoaded(sessionId);
  }, [sessionId, connected, loaded]);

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
          <p>
            {props.narrow
              ? "返回列表选择会话，或新建一个会话开始"
              : "选择左侧的会话，或新建一个会话开始"}
          </p>
          <Button
            variant="primary"
            onClick={() => openDialog({ kind: "new", dir: null, noDir: false })}
          >
            <Icon name="compose" size={15} />
            新建会话
          </Button>
        </div>
      </section>
    );
  }
  return (
    <section key={session.id} className={styles.chat}>
      <TopBar
        session={session}
        narrow={props.narrow}
        collapsed={props.collapsed}
        onExpand={props.onExpand}
      />
      <div className={styles.stage}>
        <ChatScroll session={session} />
        {sideOpen && !session.side_of && !session.archived ? (
          <SideChatDrawer mainSession={session} narrow={props.narrow} />
        ) : null}
      </div>
    </section>
  );
}

function ChatScroll(props: { session: Session }) {
  const firstSeq = useMesh((s) => s.timelines[props.session.id]?.firstSeq ?? null);
  const lastSeq = useMesh((s) => s.timelines[props.session.id]?.lastSeq ?? 0);
  const hasMore = useMesh((s) => s.timelines[props.session.id]?.hasMore ?? false);
  const loadingMore = useMesh((s) => s.timelines[props.session.id]?.loadingMore ?? false);
  const onLoadEarlier = useCallback(() => {
    void loadEarlier(props.session.id);
  }, [props.session.id]);
  const { scroll, flow, dock, away, fresh, onScroll, jump } = useChatScroll(firstSeq, lastSeq, {
    hasMore,
    loadingMore,
    onLoadEarlier,
  });

  return (
    <div className={styles.scroll} ref={scroll} onScroll={onScroll}>
      <div className={styles.column}>
        <div className={styles.flow} ref={flow}>
          <Flow session={props.session} />
        </div>
        <div className={styles.dock} ref={dock}>
          <div className={styles.dockIn}>
            {away ? (
              <button
                type="button"
                className={fresh ? `${styles.jump} ${styles.jumpNew}` : styles.jump}
                onClick={jump}
              >
                <Icon name="down" size={14} />
                {fresh ? "新消息" : null}
              </button>
            ) : null}
            <Composer session={props.session} />
          </div>
        </div>
      </div>
    </div>
  );
}
