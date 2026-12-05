// 极简 48px 会话单顶栏：双击改名标题 + 目录路径 + 上下文胶囊信息弹层 + `···` 溢出菜单。

import { useEffect, useRef, useState } from "react";
import { Icon, VENDOR_LABELS } from "../components/Icon";
import type { MeshController } from "../state/types";
import styles from "./ChatToolbar.module.css";

export function ChatToolbar(props: {
  store: MeshController;
  narrow: boolean;
  sidebarCollapsed: boolean;
  onBackToList: () => void;
  onExpandSidebar: () => void;
}) {
  const session = props.store.active;
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState("");
  const [pop, setPop] = useState<"none" | "ctx" | "more">("none");
  const rightRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (pop === "none") return;
    const onDown = (event: MouseEvent) => {
      if (rightRef.current && !rightRef.current.contains(event.target as Node)) {
        setPop("none");
      }
    };
    window.addEventListener("mousedown", onDown);
    return () => window.removeEventListener("mousedown", onDown);
  }, [pop]);

  if (!session) return null;

  const startEdit = () => {
    setDraft(session.title);
    setEditing(true);
    setPop("none");
  };

  const commitEdit = () => {
    const next = draft.trim();
    setEditing(false);
    if (next && next !== session.title) void props.store.rename(next);
  };

  const used = session.context_used ?? 0;
  const limit = session.context_limit ?? null;
  const ratio = limit && limit > 0 ? Math.min(1, used / limit) : 0;
  const highUsage = ratio >= 0.8;
  const barTier = ratio >= 0.8 ? styles.p80 : ratio >= 0.5 ? styles.p50 : ratio >= 0.2 ? styles.p25 : ratio > 0 ? styles.p10 : styles.p0;

  return (
    <header className={styles.top}>
      {props.narrow ? (
        <button type="button" className={styles.ib} title="返回会话列表" onClick={props.onBackToList}>
          <Icon name="back" size={16} />
        </button>
      ) : props.sidebarCollapsed ? (
        <button type="button" className={styles.ib} title="展开侧栏" onClick={props.onExpandSidebar}>
          <Icon name="sidebar" size={16} />
        </button>
      ) : null}

      <div className={styles.titleWrap}>
        {editing ? (
          <input
            className={styles.titleInput}
            value={draft}
            autoFocus
            onChange={(event) => setDraft(event.target.value)}
            onBlur={commitEdit}
            onKeyDown={(event) => {
              if (event.key === "Enter") commitEdit();
              if (event.key === "Escape") setEditing(false);
            }}
          />
        ) : (
          <button type="button" className={styles.title} title="双击重命名" onDoubleClick={startEdit}>
            {session.title}
          </button>
        )}
        <span className={styles.path} title={session.cwd ?? "无项目（独立沙箱目录）"}>
          {session.cwd ? shortenPath(session.cwd) : "无项目"}
        </span>
      </div>

      <div className={styles.right} ref={rightRef}>
        <button
          type="button"
          className={pop === "ctx" ? `${styles.ctxCap} ${styles.on}` : styles.ctxCap}
          onClick={() => setPop((cur) => (cur === "ctx" ? "none" : "ctx"))}
        >
          <span>{formatUsage(session.context_used, session.context_limit)}</span>
          {limit ? (
            <span className={highUsage ? `${styles.bar} ${styles.barHi}` : styles.bar}>
              <i className={barTier} />
            </span>
          ) : null}
        </button>

        <button
          type="button"
          className={pop === "more" ? `${styles.ib} ${styles.on}` : styles.ib}
          title="更多操作"
          onClick={() => setPop((cur) => (cur === "more" ? "none" : "more"))}
        >
          <Icon name="more" size={16} />
        </button>

        {pop === "ctx" ? (
          <div className={styles.popInfo}>
            <div className={styles.popHead}>会话信息</div>
            <div className={styles.infoRow}>
              <span>Agent</span>
              <b>{VENDOR_LABELS[session.provider]}</b>
            </div>
            <div className={styles.infoRow}>
              <span>模型参数</span>
              <b className={styles.mono}>
                {session.model}
                {session.effort ? ` · ${session.effort}` : ""}
                {session.fast ? " · fast" : ""}
              </b>
            </div>
            <div className={styles.infoRow}>
              <span>工作目录</span>
              <b className={styles.mono} title={session.cwd ?? "独立沙箱目录"}>
                {session.cwd ? shortenPath(session.cwd) : "无项目"}
              </b>
            </div>
            <div className={styles.infoRow}>
              <span>上下文</span>
              <b className={styles.mono}>{formatUsage(session.context_used, session.context_limit)}</b>
            </div>
            {session.external_id ? (
              <div className={styles.infoRow}>
                <span>续聊句柄</span>
                <b className={styles.mono}>{session.external_id.slice(0, 12)}</b>
              </div>
            ) : null}
          </div>
        ) : null}

        {pop === "more" ? (
          <div className={styles.popMenu}>
            <button type="button" className={styles.menuItem} onClick={startEdit}>
              <Icon name="edit" size={14} />
              <span>重命名</span>
            </button>
            <button
              type="button"
              className={styles.menuItem}
              onClick={() => {
                setPop("none");
                void props.store.compact();
              }}
            >
              <Icon name="spark" size={14} />
              <span>压缩上下文</span>
              <span className={styles.menuHint}>/compact</span>
            </button>
            <div className={styles.sep} />
            <button
              type="button"
              className={styles.menuItem}
              onClick={() => {
                setPop("none");
                void props.store.archive(!session.archived);
              }}
            >
              <Icon name={session.archived ? "restore" : "archive"} size={14} />
              <span>{session.archived ? "恢复会话" : "归档会话"}</span>
            </button>
          </div>
        ) : null}
      </div>
    </header>
  );
}

function shortenPath(path: string): string {
  return path.replace(/^\/Users\/[^/]+/, "~");
}

function formatUsage(used: number | null, limit: number | null): string {
  if (used === null) return limit ? `0 / ${shortNum(limit)}` : "上下文";
  if (limit === null) return shortNum(used);
  return `${shortNum(used)} / ${shortNum(limit)}`;
}

function shortNum(value: number): string {
  if (value >= 1_000_000) return `${Math.round(value / 100_000) / 10}M`;
  if (value >= 1000) return `${Math.round(value / 100) / 10}k`;
  return String(value);
}
