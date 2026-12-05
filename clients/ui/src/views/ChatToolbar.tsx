// 会话顶栏：改名、模型、权限、用量、续聊与归档。

import { useState } from "react";
import { Button } from "../components/Button";
import type { MeshController } from "../state/types";
import styles from "./ChatToolbar.module.css";

export function ChatToolbar(props: { store: MeshController }) {
  const session = props.store.active;
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(session?.title ?? "");
  if (!session) return null;
  const models = props.store.providers.find((item) => item.kind === session.provider)?.models ?? [];
  const save = () => {
    const title = draft.trim();
    setEditing(false);
    if (title && title !== session.title) void props.store.rename(title);
  };

  return (
    <div className={styles.bar}>
      {editing ? (
        <input
          className={styles.titleInput}
          value={draft}
          autoFocus
          onChange={(event) => setDraft(event.target.value)}
          onBlur={save}
          onKeyDown={(event) => {
            if (event.key === "Enter") save();
            if (event.key === "Escape") setEditing(false);
          }}
        />
      ) : (
        <button type="button" className={styles.title} onDoubleClick={() => { setDraft(session.title); setEditing(true); }}>
          {session.title}
        </button>
      )}
      <Button variant="ghost" onClick={() => { setDraft(session.title); setEditing(true); }}>改名</Button>
      <select className={styles.select} value={session.model} onChange={(event) => void props.store.setModel(event.target.value)}>
        {models.some((item) => item.id === session.model) ? null : <option value={session.model}>{session.model}</option>}
        {models.map((item) => <option key={item.id} value={item.id}>{item.label}</option>)}
      </select>
      <div className={styles.perm}>
        <button type="button" className={session.permission === "auto" ? styles.on : styles.off} onClick={() => void props.store.setPermission("auto")}>全自动</button>
        <button type="button" className={session.permission === "ask" ? styles.on : styles.off} onClick={() => void props.store.setPermission("ask")}>需审批</button>
      </div>
      <span className={styles.pill}>{usage(session.context_used, session.context_limit)}</span>
      <Button variant="ghost" onClick={() => void props.store.compact()}>压缩</Button>
      <Button variant="ghost" onClick={() => void props.store.copyResume()}>续聊</Button>
      <Button variant="ghost" onClick={() => void props.store.archive(!session.archived)}>{session.archived ? "恢复" : "归档"}</Button>
    </div>
  );
}

function usage(used: number | null, limit: number | null): string {
  if (used === null) return "用量未知";
  if (limit === null) return shorten(used);
  return `${shorten(used)} / ${shorten(limit)}`;
}

function shorten(value: number): string {
  if (value < 1000) return String(value);
  return `${Math.round(value / 100) / 10}k`;
}
