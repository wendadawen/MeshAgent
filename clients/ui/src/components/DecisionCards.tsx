// 回答里需要人决策的卡片：审批卡（警示色）与提问卡（强调色）。

import { useEffect, useRef, useState } from "react";
import type { ApprovalDecision, DecisionActor, QuestionItem, QuestionOption } from "../protocol";
import { Button } from "./controls";
import { Icon } from "./Icon";
import { isPlainEnter, useCompositionGuard } from "./keys";
import styles from "./DecisionCards.module.css";

function isPromiseLike(value: unknown): value is PromiseLike<unknown> {
  return (
    (typeof value === "object" || typeof value === "function") &&
    value !== null &&
    "then" in value &&
    typeof (value as { then?: unknown }).then === "function"
  );
}

/** 审批与提问卡片的本地防重入提交锁：异步提交期间禁用交互，结束后自动释放。 */
function useSubmitLock() {
  const [submitting, setSubmitting] = useState(false);
  const busyRef = useRef(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const run = (task: () => void | Promise<unknown>) => {
    if (busyRef.current) return;
    busyRef.current = true;
    setSubmitting(true);
    let result: void | Promise<unknown>;
    try {
      result = task();
    } catch {
      busyRef.current = false;
      if (mountedRef.current) setSubmitting(false);
      return;
    }
    if (!isPromiseLike(result)) {
      busyRef.current = false;
      if (mountedRef.current) setSubmitting(false);
      return;
    }
    void Promise.resolve(result)
      .catch(() => undefined)
      .finally(() => {
        busyRef.current = false;
        if (mountedRef.current) setSubmitting(false);
      });
  };

  return { submitting, run };
}

export function ApprovalCard(props: {
  tool: string;
  command: string;
  reason: string | null;
  decision: ApprovalDecision | null;
  by: DecisionActor;
  isChild?: boolean;
  cancelled: boolean;
  onDecide: (decision: ApprovalDecision) => void | Promise<unknown>;
}) {
  const { submitting, run } = useSubmitLock();
  const pending = props.decision === null && !props.cancelled;
  const by = props.by === "parent_session" ? "父会话" : props.isChild ? "人工" : "";
  return (
    <div className={pending ? `${styles.card} ${styles.warn}` : `${styles.card} ${styles.settled}`}>
      <div className={styles.head}>
        <Icon name="alert" size={15} className={pending ? styles.icoWarn : styles.icoMuted} />
        <b>{pending ? "需要审批" : "审批"}</b>
        <span className={styles.chip}>{props.tool}</span>
        {pending ? null : props.cancelled ? (
          <span className={styles.state}>已取消</span>
        ) : props.decision === "allow" ? (
          <span className={`${styles.state} ${styles.allowed}`}>
            <Icon name="check" size={13} />
            {by}已允许
          </span>
        ) : (
          <span className={`${styles.state} ${styles.denied}`}>
            <Icon name="x" size={13} />
            {by}已拒绝
          </span>
        )}
      </div>
      {props.command ? <pre className={styles.cmd}>{props.command}</pre> : null}
      {props.reason ? <div className={styles.reason}>{props.reason}</div> : null}
      {pending ? (
        <div className={styles.actions}>
          <Button
            variant="primary"
            size="sm"
            disabled={submitting}
            onClick={() => run(() => props.onDecide("allow"))}
          >
            <Icon name="check" size={14} />
            允许执行
          </Button>
          <Button size="sm" disabled={submitting} onClick={() => run(() => props.onDecide("deny"))}>
            拒绝
          </Button>
        </div>
      ) : null}
    </div>
  );
}

export function QuestionCard(props: {
  prompt?: string;
  options?: QuestionOption[];
  items?: QuestionItem[];
  answer: string | null;
  by: DecisionActor;
  isChild?: boolean;
  awaitingParent?: boolean;
  cancelled: boolean;
  onAnswer: (answer: string) => void | Promise<unknown>;
}) {
  const { submitting, run } = useSubmitLock();
  const ime = useCompositionGuard();
  const [draft, setDraft] = useState("");
  const [picked, setPicked] = useState<Record<string, string[]>>({});
  const [customs, setCustoms] = useState<Record<string, string>>({});
  const pending = props.answer === null && !props.cancelled;

  const items: QuestionItem[] =
    props.items && props.items.length > 0
      ? props.items
      : [
          {
            id: "q-0",
            prompt: props.prompt ?? "",
            options: props.options ?? [],
            multi_select: false,
          },
        ];
  const summaryPrompt =
    items
      .map((it) => it.prompt.trim())
      .filter(Boolean)
      .join("\n") ||
    props.prompt ||
    "";
  const multiMode = items.length > 1 || Boolean(items[0]?.multi_select);

  const submitSingle = () => {
    const text = draft.trim();
    if (text && !submitting) run(() => props.onAnswer(text));
  };

  const toggleOption = (item: QuestionItem, optionId: string) => {
    setPicked((prev) => {
      const cur = prev[item.id] ?? [];
      if (item.multi_select) {
        const next = cur.includes(optionId)
          ? cur.filter((x) => x !== optionId)
          : [...cur, optionId];
        return { ...prev, [item.id]: next };
      }
      return { ...prev, [item.id]: cur[0] === optionId ? [] : [optionId] };
    });
  };

  const buildAnswerFor = (item: QuestionItem): string => {
    const selIds = picked[item.id] ?? [];
    const sel = selIds
      .map((id) => item.options.find((o) => o.id === id)?.label)
      .filter((label): label is string => Boolean(label));
    const extra = (customs[item.id] ?? "").trim();
    const parts = extra ? [...sel, extra] : sel;
    return parts.join("、");
  };

  const hasMultiAnswer = items.some((it) => buildAnswerFor(it).length > 0);

  const submitMulti = () => {
    if (!hasMultiAnswer || submitting) return;
    if (items.length === 1) {
      const only = items[0];
      if (!only) return;
      const ans = buildAnswerFor(only);
      if (ans) run(() => props.onAnswer(ans));
      return;
    }
    const lines = items.map((it, idx) => `${idx + 1}. ${buildAnswerFor(it) || "未选"}`);
    run(() => props.onAnswer(lines.join("\n")));
  };

  if (!pending) {
    return (
      <div className={`${styles.card} ${styles.settled}`}>
        <div className={styles.head}>
          <Icon name="help" size={15} className={styles.icoMuted} />
          <b>{props.cancelled ? "提问已取消" : "提问"}</b>
          {!props.cancelled && props.by === "parent_session" ? (
            <span className={styles.chip}>父会话已回答</span>
          ) : !props.cancelled && props.isChild ? (
            <span className={styles.chip}>人工已回答</span>
          ) : null}
        </div>
        <div className={`${styles.question} ${styles.questionDone}`}>{summaryPrompt}</div>
        {props.answer ? (
          <div className={styles.answer}>
            <Icon name="check" size={13} className={styles.allowed} />
            <span>{props.answer}</span>
          </div>
        ) : null}
      </div>
    );
  }

  return (
    <div className={`${styles.card} ${styles.ask}`}>
      <div className={styles.head}>
        <Icon name="help" size={15} className={styles.icoAccent} />
        <b>{props.awaitingParent ? "等待父会话回答" : "需要你回答"}</b>
        {props.awaitingParent ? <span className={styles.state}>也可直接人工回答</span> : null}
      </div>
      {!multiMode ? (
        <>
          <div className={styles.question}>{items[0]?.prompt ?? summaryPrompt}</div>
          {(items[0]?.options.length ?? 0) > 0 ? (
            <div className={styles.options}>
              {(items[0]?.options ?? []).map((o) => (
                <button
                  key={o.id}
                  type="button"
                  disabled={submitting}
                  className={styles.option}
                  onClick={() => run(() => props.onAnswer(o.label))}
                >
                  {o.label}
                </button>
              ))}
            </div>
          ) : null}
          <div className={styles.custom}>
            <input
              className={styles.input}
              value={draft}
              disabled={submitting}
              placeholder="其他回答"
              onChange={(e) => setDraft(e.target.value)}
              onCompositionStart={ime.onCompositionStart}
              onCompositionEnd={ime.onCompositionEnd}
              onKeyDown={(e) => {
                if (ime.shouldIgnoreKeyDown(e)) return;
                if (isPlainEnter(e)) {
                  e.preventDefault();
                  submitSingle();
                }
              }}
            />
            <Button size="sm" disabled={submitting || !draft.trim()} onClick={submitSingle}>
              回答
            </Button>
          </div>
        </>
      ) : (
        <div className={styles.multiList}>
          {items.map((item, idx) => {
            const sel = picked[item.id] ?? [];
            return (
              <div key={item.id} className={styles.multiItem}>
                <div className={styles.question}>
                  {items.length > 1 ? `${idx + 1}. ` : ""}
                  {item.prompt}
                  {item.multi_select ? <span className={styles.multiTag}>多选</span> : null}
                </div>
                {item.options.length > 0 ? (
                  <div className={styles.options}>
                    {item.options.map((o) => {
                      const on = sel.includes(o.id);
                      return (
                        <button
                          key={o.id}
                          type="button"
                          disabled={submitting}
                          aria-pressed={on}
                          className={on ? `${styles.option} ${styles.optionOn}` : styles.option}
                          onClick={() => toggleOption(item, o.id)}
                        >
                          <span className={styles.optCheck}>
                            {on ? <Icon name="check" size={12} /> : null}
                          </span>
                          <span>{o.label}</span>
                        </button>
                      );
                    })}
                  </div>
                ) : null}
                <input
                  className={`${styles.input} ${styles.multiInput}`}
                  value={customs[item.id] ?? ""}
                  disabled={submitting}
                  placeholder="补充说明"
                  onChange={(e) => setCustoms((prev) => ({ ...prev, [item.id]: e.target.value }))}
                />
              </div>
            );
          })}
          <div className={styles.actions}>
            <Button
              variant="primary"
              size="sm"
              disabled={submitting || !hasMultiAnswer}
              onClick={submitMulti}
            >
              提交回答
            </Button>
          </div>
        </div>
      )}
    </div>
  );
}
