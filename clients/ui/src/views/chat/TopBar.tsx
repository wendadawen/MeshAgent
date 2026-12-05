// 对话顶栏：返回 / 展开侧栏、可改名标题、路径、上下文胶囊（会话信息弹层）与工作区开关。

import { useCallback, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, ProgressBar } from "../../components/controls";
import { Popover } from "../../components/overlays";
import { isPlainEnter } from "../../components/keys";
import { rename } from "../../state/actions";
import { limit, sessionDir, tailPath, tokens } from "../../state/format";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { copyText, setNarrowView, togglePanel } from "../../state/ui";
import { useDismiss } from "../hooks";
import { SessionInfo } from "./SessionInfo";
import styles from "./TopBar.module.css";

/** 上限为 0 表示尚未接入，只显示已用量。 */
export function contextText(session: Session): string {
  const used = session.context_used === null ? "—" : tokens(session.context_used);
  return session.context_limit > 0 ? `${used} / ${limit(session.context_limit)}` : used;
}

export function contextPercent(session: Session): number | null {
  return session.context_limit > 0 ? ((session.context_used ?? 0) / session.context_limit) * 100 : null;
}

export function TopBar(props: { session: Session; narrow: boolean; collapsed: boolean; onExpand: () => void }) {
  const { session } = props;
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState("");
  const [infoOpen, setInfoOpen] = useState(false);
  const infoRef = useRef<HTMLDivElement>(null);
  const panelOpen = useMesh((s) => s.panels[session.id]?.open ?? false);
  const closeInfo = useCallback(() => setInfoOpen(false), []);
  useDismiss(infoRef, infoOpen, closeInfo);
  const dir = sessionDir(session);
  const pct = contextPercent(session);

  const commit = () => {
    setEditing(false);
    const next = draft.trim();
    if (next && next !== session.title) void rename(session.id, next);
  };

  return (
    <header className={styles.top}>
      {props.narrow ? (
        <IconButton title="返回" onClick={() => setNarrowView("list")}>
          <Icon name="back" />
        </IconButton>
      ) : props.collapsed ? (
        <IconButton title="展开侧栏" onClick={props.onExpand}>
          <Icon name="sidebar" />
        </IconButton>
      ) : null}

      <div className={styles.titleWrap}>
        {editing ? (
          <input
            className={styles.titleInput}
            value={draft}
            autoFocus
            onFocus={(e) => e.target.select()}
            onChange={(e) => setDraft(e.target.value)}
            onBlur={commit}
            onKeyDown={(e) => {
              if (isPlainEnter(e)) commit();
              if (e.key === "Escape") setEditing(false);
            }}
          />
        ) : (
          <span
            className={styles.title}
            onClick={() => {
              setDraft(session.title);
              setEditing(true);
            }}
          >
            {session.title}
          </span>
        )}
        <button type="button" className={styles.path} title={dir} onClick={() => copyText(dir, "已复制路径")}>
          {tailPath(dir, 3)}
        </button>
      </div>

      <div className={styles.anchor} ref={infoRef}>
        <button
          type="button"
          className={infoOpen ? `${styles.ctx} ${styles.ctxOn}` : styles.ctx}
          title="会话信息"
          onClick={() => setInfoOpen((v) => !v)}
        >
          {pct === null ? null : (
            <span className={styles.ctxBar}>
              <ProgressBar percent={pct} variant="thin" warnAt={70} />
            </span>
          )}
          {contextText(session)}
        </button>
        {infoOpen ? (
          <Popover placement="below-end" className={styles.info}>
            <SessionInfo session={session} />
          </Popover>
        ) : null}
      </div>
      <IconButton title="工作区" active={panelOpen && !props.narrow} onClick={() => togglePanel(session.id, props.narrow)}>
        <Icon name="panelR" />
      </IconButton>
    </header>
  );
}
