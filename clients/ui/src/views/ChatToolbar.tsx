// 48px 单顶栏（1:1 对齐 docs/prototype/meshagent.html：单击标题改名、单击路径复制、左进右字上下文胶囊与会话信息弹层）。

import { useEffect, useRef, useState } from "react";
import { Button } from "../components/Button";
import { Icon, VENDOR_LABELS } from "../components/Icon";
import { EFFORT_LABELS } from "../components/ModelPopover";
import { useImeGuard } from "../components/useImeGuard";
import { formatShortTime, shortPath, shortTokens, tailPath } from "../state/prefs";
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
  const [infoOpen, setInfoOpen] = useState(false);
  const rightRef = useRef<HTMLDivElement>(null);
  const barFillRef = useRef<HTMLElement>(null);
  const meterFillRef = useRef<HTMLElement>(null);
  const { imeProps, isImeKeyDown } = useImeGuard();

  useEffect(() => {
    if (!infoOpen) return;
    const onDown = (event: MouseEvent) => {
      if (rightRef.current && !rightRef.current.contains(event.target as Node)) setInfoOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    return () => window.removeEventListener("mousedown", onDown);
  }, [infoOpen]);

  const used = session?.context_used ?? 0;
  const limit = session?.context_limit ?? null;
  const pct = limit && limit > 0 ? Math.min(100, (used / limit) * 100) : 0;

  useEffect(() => {
    const w = `${pct.toFixed(1)}%`;
    if (barFillRef.current) barFillRef.current.style.width = w;
    if (meterFillRef.current) meterFillRef.current.style.width = w;
  }, [pct, infoOpen]);

  if (!session) return null;

  const startEdit = () => {
    setDraft(session.title);
    setEditing(true);
    setInfoOpen(false);
  };

  const commitEdit = () => {
    const next = draft.trim();
    setEditing(false);
    if (next && next !== session.title) void props.store.rename(next);
  };

  const copyPath = () => {
    if (!session.cwd) return;
    void navigator.clipboard?.writeText(session.cwd).then(() => props.store.notify("已复制路径"));
  };

  const turns = props.store.timeline.filter((e) => e.kind === "assistant").length;
  const paramStr = [session.model, session.effort, session.fast ? "fast" : null].filter(Boolean).join(" · ");
  const modelDisplay = [
    session.model,
    session.effort ? (EFFORT_LABELS[session.effort] ?? session.effort) : null,
    session.fast ? "快速" : null,
  ]
    .filter(Boolean)
    .join(" · ");

  return (
    <header className={styles.top}>
      {props.narrow ? (
        <button type="button" className={styles.ib} title="返回" onClick={props.onBackToList}>
          <Icon name="back" size={16} />
        </button>
      ) : props.sidebarCollapsed ? (
        <button type="button" className={styles.ib} title="展开侧栏 (⌘B)" onClick={props.onExpandSidebar}>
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
            {...imeProps}
            onKeyDown={(event) => {
              if (isImeKeyDown(event)) return;
              if (event.key === "Enter") commitEdit();
              if (event.key === "Escape") setEditing(false);
            }}
          />
        ) : (
          <button type="button" className={styles.title} title="点击重命名" onClick={startEdit}>
            {session.title}
          </button>
        )}
        <button
          type="button"
          className={styles.path}
          title={session.cwd ? `${shortPath(session.cwd)}（点击复制）` : "无项目"}
          onClick={copyPath}
        >
          {session.cwd ? tailPath(session.cwd, 3) : "无项目"}
        </button>
      </div>

      <div className={styles.right} ref={rightRef}>
        <button
          type="button"
          className={[styles.ctxCap, pct > 70 ? styles.ctxHi : "", infoOpen ? styles.on : ""].filter(Boolean).join(" ")}
          title="会话信息"
          onClick={() => setInfoOpen((v) => !v)}
        >
          {limit ? (
            <span className={styles.bar}>
              <i ref={barFillRef} />
            </span>
          ) : null}
          <span>{formatUsage(session.context_used, session.context_limit)}</span>
        </button>

        {infoOpen ? (
          <div className={styles.ustat}>
            <div className={styles.uh}>
              <span>用量</span>
              <Button
                variant="ghost"
                size="xs"
                onClick={() => {
                  setInfoOpen(false);
                  void props.store.compact();
                }}
              >
                压缩 /compact
              </Button>
            </div>
            <div className={styles.ur}>
              <span>上下文</span>
              <b>{formatUsage(session.context_used, session.context_limit)}</b>
            </div>
            {limit ? (
              <div className={pct > 75 ? `${styles.meter} ${styles.meterHi}` : styles.meter}>
                <i ref={meterFillRef} />
              </div>
            ) : null}
            <div className={styles.ur}>
              <span>回合</span>
              <b>
                {turns} 轮 · 创建于 {formatShortTime(session.created_at)}
              </b>
            </div>
            <div className={styles.sep} />
            <div className={styles.uh}>
              <span>运行</span>
            </div>
            <div className={styles.ur}>
              <span>Agent</span>
              <b>{VENDOR_LABELS[session.provider]}</b>
            </div>
            <div className={styles.ur}>
              <span>模型</span>
              <b>{modelDisplay}</b>
            </div>
            <div className={styles.ur}>
              <span>参数</span>
              <b className={styles.mono}>{paramStr}</b>
            </div>
            <div className={styles.ur}>
              <span>目录</span>
              <button type="button" className={styles.upath} title={session.cwd ?? "无项目"} onClick={copyPath}>
                <span>{session.cwd ? tailPath(session.cwd, 3) : "无项目"}</span>
                {session.cwd ? <Icon name="copy" size={12} /> : null}
              </button>
            </div>
          </div>
        ) : null}
      </div>
    </header>
  );
}

function formatUsage(used: number | null, limit: number | null): string {
  const u = used ?? 0;
  if (limit === null) return u > 0 ? shortTokens(u) : "上下文";
  return `${shortTokens(u)} / ${shortTokens(limit)}`;
}
