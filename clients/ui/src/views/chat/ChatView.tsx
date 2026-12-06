// 对话页：顶栏 + 消息流 + 底部悬浮输入舱；不在底部时显示「回到底部 / 新消息」胶囊。

import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button } from "../../components/controls";
import { ensureLoaded } from "../../state/actions";
import { useActiveSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { openDialog } from "../../state/ui";
import { Composer } from "../composer/Composer";
import { Flow } from "./Flow";
import { TopBar } from "./TopBar";
import styles from "./ChatView.module.css";

const NEAR_BOTTOM = 90;
const SHOW_JUMP = 400;

export function ChatView(props: { narrow: boolean; collapsed: boolean; onExpand: () => void }) {
  const session = useActiveSession();
  const connected = useMesh((s) => s.connection.state === "connected");
  const sessionId = session?.id ?? null;

  useEffect(() => {
    if (sessionId && connected) void ensureLoaded(sessionId);
  }, [sessionId, connected]);

  if (!session) {
    return (
      <section className={styles.welcome}>
        <p>选择左侧的会话，或新建一个会话开始</p>
        <Button
          variant="primary"
          onClick={() => openDialog({ kind: "new", dir: null, noDir: false })}
        >
          <Icon name="compose" size={15} />
          新建会话
        </Button>
      </section>
    );
  }
  return (
    <section className={styles.chat}>
      <TopBar
        session={session}
        narrow={props.narrow}
        collapsed={props.collapsed}
        onExpand={props.onExpand}
      />
      <ChatScroll key={session.id} session={session} />
    </section>
  );
}

function ChatScroll(props: { session: Session }) {
  const scroll = useRef<HTMLDivElement>(null);
  const flow = useRef<HTMLDivElement>(null);
  const dock = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const lastClientH = useRef(0);
  const firstSeq = useMesh((s) => s.timelines[props.session.id]?.firstSeq ?? null);
  const prevFirstSeq = useRef<number | null>(firstSeq);
  const prevScrollH = useRef(0);
  const prepending = useRef(false);
  const [away, setAway] = useState(false);
  const [fresh, setFresh] = useState(false);

  // 向前翻页插入更早消息时，按高度增量同步补偿 scrollTop，保持当前阅读位置不跳动。
  useLayoutEffect(() => {
    const el = scroll.current;
    const prev = prevFirstSeq.current;
    prevFirstSeq.current = firstSeq;
    if (!el) return;
    if (firstSeq !== null && prev !== null && firstSeq < prev && prevScrollH.current > 0) {
      const delta = el.scrollHeight - prevScrollH.current;
      if (delta > 0) {
        prepending.current = true;
        el.scrollTop += delta;
      }
    }
    prevScrollH.current = el.scrollHeight;
  }, [firstSeq]);

  useEffect(() => {
    const el = scroll.current;
    if (el) {
      lastClientH.current = el.clientHeight;
      prevScrollH.current = el.scrollHeight;
    }
    const toBottom = () => {
      if (stick.current && scroll.current) {
        scroll.current.scrollTop = scroll.current.scrollHeight;
        prevScrollH.current = scroll.current.scrollHeight;
      }
    };
    const onFlow = new ResizeObserver(() => {
      const box = scroll.current;
      if (prepending.current) {
        prepending.current = false;
        if (box) prevScrollH.current = box.scrollHeight;
        return;
      }
      if (box) prevScrollH.current = box.scrollHeight;
      if (stick.current) toBottom();
      else {
        setAway(true);
        setFresh(true);
      }
    });
    const onDock = new ResizeObserver(toBottom);
    // 软键盘升降或横竖屏旋转引起滚动容器高度变化时，保留原有贴底意图而不误判为用户上翻。
    const onViewport = new ResizeObserver(() => {
      const box = scroll.current;
      if (!box) return;
      lastClientH.current = box.clientHeight;
      if (stick.current) box.scrollTop = box.scrollHeight;
    });
    if (flow.current) onFlow.observe(flow.current);
    if (dock.current) onDock.observe(dock.current);
    if (el) onViewport.observe(el);
    return () => {
      onFlow.disconnect();
      onDock.disconnect();
      onViewport.disconnect();
    };
  }, []);

  const onScroll = () => {
    const el = scroll.current;
    if (!el) return;
    if (el.clientHeight !== lastClientH.current) {
      lastClientH.current = el.clientHeight;
      if (stick.current) el.scrollTop = el.scrollHeight;
      return;
    }
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
    stick.current = dist < NEAR_BOTTOM;
    if (stick.current) {
      setAway(false);
      setFresh(false);
    } else if (dist > SHOW_JUMP) {
      setAway(true);
    }
  };

  const jump = () => {
    stick.current = true;
    setAway(false);
    setFresh(false);
    scroll.current?.scrollTo({ top: scroll.current.scrollHeight, behavior: "smooth" });
  };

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
