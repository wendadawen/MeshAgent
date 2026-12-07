// 第 6 期 Cursor 风格 `/side` 旁路对话抽屉：独立并行追问、独立模型切换、审批/提问决策卡、重置/转正与一键「引用回主对话」。

import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { ApprovalCard, QuestionCard } from "../../components/DecisionCards";
import { Icon } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { Button, IconButton } from "../../components/controls";
import { isComposing } from "../../components/keys";
import { answer, decide, ensureLoaded } from "../../state/actions";
import { openExternalUrl } from "../../state/connection";
import { errorText } from "../../state/errors";
import { describeModel } from "../../state/format";
import { isBusy, useVisibleModels } from "../../state/selectors";
import {
  closeSideDrawer,
  insertToComposer,
  interruptSession,
  openSideSession,
  promoteSideSession,
  sendToSession,
  setSessionModel,
} from "../../state/side";
import { toast, useMesh } from "../../state/store";
import type { Session, TurnEntry } from "../../state/types";
import { writeClipboard } from "../../state/ui";
import styles from "./SideChatDrawer.module.css";

function formatQuoteBack(text: string): string {
  const compact = text.trim().slice(0, 1200);
  const quoted = compact
    .split(/\r?\n/)
    .map((line) => `> ${line}`)
    .join("\n");
  return `> **[旁路对话引用]**\n${quoted}\n\n`;
}

function turnText(turn: TurnEntry): string {
  return turn.parts
    .filter((p) => p.kind === "text")
    .map((p) => p.text)
    .join("\n")
    .trim();
}

export function SideChatDrawer(props: { mainSession: Session; narrow: boolean }) {
  const { mainSession, narrow } = props;
  const side = useMesh((s) => s.sessions.find((x) => x.side_of === mainSession.id && !x.archived));
  const connected = useMesh((s) => s.connection.state === "connected");
  const timeline = useMesh((s) => (side ? s.timelines[side.id] : undefined));
  const models = useVisibleModels(side?.provider ?? mainSession.provider);
  const [text, setText] = useState("");
  const [sending, setSending] = useState(false);
  const [busyAction, setBusyAction] = useState(false);
  const listRef = useRef<HTMLDivElement>(null);
  const stickRef = useRef(true);
  const inputRef = useRef<HTMLTextAreaElement>(null);

  useEffect(() => {
    if (side && connected && !timeline?.loaded) {
      void ensureLoaded(side.id);
    }
  }, [side, connected, timeline?.loaded]);

  useEffect(() => {
    stickRef.current = true;
    if (!narrow) inputRef.current?.focus({ preventScroll: true });
  }, [side?.id, narrow]);

  const entryCount = timeline?.entries.length ?? 0;
  useEffect(() => {
    const el = listRef.current;
    if (el && stickRef.current) el.scrollTop = el.scrollHeight;
  }, [entryCount, timeline?.lastSeq]);

  const onMessagesScroll = () => {
    const el = listRef.current;
    if (!el) return;
    stickRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 64;
  };

  const busy = side ? isBusy(side) : false;

  const submit = async () => {
    if (!connected || sending) return;
    if (busy && !text.trim() && side) {
      void interruptSession(side.id);
      return;
    }
    const body = text.trim();
    if (!body) return;
    setSending(true);
    stickRef.current = true;
    try {
      const target = side ?? (await openSideSession(mainSession.id, false));
      if (!target) return;
      const ok = await sendToSession(target.id, body, [], false);
      if (ok) setText("");
    } finally {
      setSending(false);
    }
  };

  const onKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (isComposing(e)) return;
    if (e.key === "Enter" && !e.shiftKey && !e.metaKey && !e.ctrlKey) {
      e.preventDefault();
      void submit();
    }
  };

  const handleReset = async () => {
    if (busyAction || !connected) return;
    setBusyAction(true);
    try {
      const next = await openSideSession(mainSession.id, true);
      if (next) toast("已按主会话最新进度重开旁路对话");
    } finally {
      setBusyAction(false);
    }
  };

  const handlePromote = async () => {
    if (!side || busyAction || !connected) return;
    setBusyAction(true);
    try {
      await promoteSideSession(mainSession.id, side.id);
    } finally {
      setBusyAction(false);
    }
  };

  const quoteBack = (body: string) => {
    insertToComposer(mainSession.id, formatQuoteBack(body));
    if (narrow) closeSideDrawer(mainSession.id);
    toast("已引用到主对话输入框");
  };

  return (
    <aside
      className={narrow ? `${styles.drawer} ${styles.drawerNarrow}` : styles.drawer}
      aria-label="旁路对话"
    >
      <header className={styles.head}>
        <div className={styles.titleGroup}>
          <span className={styles.badge}>/side</span>
          <span className={styles.title}>旁路对话</span>
        </div>
        <div className={styles.actions}>
          {side && models.length > 0 ? (
            <select
              className={styles.modelSelect}
              aria-label="旁路模型"
              value={side.model}
              disabled={!connected || busy}
              onChange={(e) => {
                const next = models.find((m) => m.id === e.target.value);
                if (next) {
                  void setSessionModel(
                    side.id,
                    next.id,
                    next.default_effort,
                    false,
                    next.default_thinking,
                  );
                }
              }}
            >
              {models.map((m) => (
                <option key={m.id} value={m.id}>
                  {describeModel(models, m.id)}
                </option>
              ))}
            </select>
          ) : null}
          <IconButton
            title="按主会话最新上下文清空重开"
            disabled={!connected || busyAction}
            onClick={() => void handleReset()}
          >
            <Icon name="refresh" size={14} />
          </IconButton>
          {side ? (
            <IconButton
              title="转正为独立会话"
              disabled={!connected || busyAction}
              onClick={() => void handlePromote()}
            >
              <Icon name="compose" size={14} />
            </IconButton>
          ) : null}
          <IconButton title="收起旁路对话" onClick={() => closeSideDrawer(mainSession.id)}>
            <Icon name="x" size={14} />
          </IconButton>
        </div>
      </header>

      <div className={styles.subHint}>继承主会话快照 · 并行追问不打断主对话 · 不进入左侧主列表</div>

      <div className={styles.messages} ref={listRef} onScroll={onMessagesScroll}>
        {!timeline || timeline.entries.length === 0 ? (
          <div className={styles.empty}>
            <Icon name="spark" size={22} />
            <p>随时查资料、问概念或讨论方案</p>
            <span>主会话运行时也能并行提问，结论可一键引用回主对话</span>
          </div>
        ) : (
          timeline.entries.map((entry) => {
            if (entry.kind === "user") {
              return (
                <div key={entry.key} className={styles.userMsg}>
                  {entry.text}
                </div>
              );
            }
            if (entry.kind === "turn") {
              const body = turnText(entry);
              const toolCount = entry.parts.filter((p) => p.kind === "tool").length;
              const decisions = entry.parts.filter(
                (p) => p.kind === "approval" || p.kind === "question",
              );
              return (
                <div key={entry.key} className={styles.turn}>
                  {toolCount > 0 ? (
                    <div className={styles.toolNote}>已调用 {toolCount} 次只读检查工具</div>
                  ) : null}
                  {side
                    ? decisions.map((part) =>
                        part.kind === "approval" ? (
                          <ApprovalCard
                            key={part.id}
                            tool={part.tool}
                            command={part.command}
                            reason={part.reason}
                            decision={part.decision}
                            by={part.by}
                            awaitingParent={part.awaitingParent}
                            cancelled={part.cancelled}
                            onDecide={(d) => void decide(side.id, part.id, d)}
                          />
                        ) : (
                          <QuestionCard
                            key={part.id}
                            prompt={part.prompt}
                            options={part.options}
                            answer={part.answer}
                            by={part.by}
                            awaitingParent={part.awaitingParent}
                            cancelled={part.cancelled}
                            onAnswer={(ans) => void answer(side.id, part.id, ans)}
                          />
                        ),
                      )
                    : null}
                  {body ? (
                    <Markdown
                      text={body}
                      streaming={entry.state === "live"}
                      onOpenLink={(url) => void openExternalUrl(url)}
                      onCopy={writeClipboard}
                    />
                  ) : entry.state === "live" && decisions.length === 0 ? (
                    <div className={styles.thinking}>正在思考…</div>
                  ) : null}
                  {entry.error ? (
                    <div className={styles.errText}>{errorText(entry.error)}</div>
                  ) : null}
                  {body && entry.state !== "live" ? (
                    <div className={styles.turnFoot}>
                      <Button size="xs" onClick={() => quoteBack(body)}>
                        引用回主对话
                      </Button>
                    </div>
                  ) : null}
                </div>
              );
            }
            if (entry.kind === "error") {
              return (
                <div key={entry.key} className={styles.errText}>
                  {errorText(entry.error)}
                </div>
              );
            }
            return null;
          })
        )}
      </div>

      <form
        className={styles.composer}
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        <textarea
          ref={inputRef}
          className={styles.textarea}
          rows={2}
          value={text}
          onChange={(e) => setText(e.target.value)}
          onKeyDown={onKeyDown}
          disabled={!connected}
          placeholder="输入旁路问题…（Enter 发送，Shift+Enter 换行）"
        />
        <Button
          size="xs"
          variant={busy && !text.trim() ? "danger" : "primary"}
          type="submit"
          disabled={!connected || sending || (!busy && !text.trim())}
        >
          {busy && !text.trim() ? "停止" : "发送"}
        </Button>
      </form>
    </aside>
  );
}
