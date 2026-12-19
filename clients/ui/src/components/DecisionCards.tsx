// 回答里需要人决策的卡片：审批卡（警示色）与提问卡（强调色），纯展示组件。

import { useCallback, useEffect, useRef, useState } from "react";
import type { ApprovalDecision, DecisionActor, QuestionItem, QuestionOption } from "../protocol";
import { useSubmitLock } from "./asyncHooks";
import { Button } from "./controls";
import { DecisionCommandPreview } from "./DecisionCommandPreview";
import { Icon } from "./Icon";
import {
  hasBlockingOverlay,
  isEditableTarget,
  isNativeImeEvent,
  isPlainEnter,
  parseDigitHotkey,
  useCompositionGuard,
} from "./keys";
import { QuestionStepper, type QuestionDraftState } from "./QuestionStepper";
import styles from "./DecisionCards.module.css";

const EMPTY_DRAFT: QuestionDraftState = {
  step: 0,
  picked: {},
  customs: {},
  singleDraft: "",
};

function SourceBadge(props: { sourceTitle?: string | null; onOpenSource?: () => void }) {
  if (!props.sourceTitle) return null;
  if (props.onOpenSource) {
    return (
      <button
        type="button"
        className={styles.sourceBtn}
        title={`打开子会话：${props.sourceTitle}`}
        onClick={props.onOpenSource}
      >
        子会话 · {props.sourceTitle}
      </button>
    );
  }
  return <span className={styles.source}>子会话 · {props.sourceTitle}</span>;
}

export function ApprovalCard(props: {
  tool: string;
  command: string;
  reason: string | null;
  decision: ApprovalDecision | null;
  by: DecisionActor;
  isChild?: boolean;
  cancelled: boolean;
  sourceTitle?: string | null;
  onOpenSource?: () => void;
  docked?: boolean;
  onCollapse?: () => void;
  onDecide?: (decision: ApprovalDecision) => void | Promise<unknown>;
}) {
  const { busy: submitting, run } = useSubmitLock();
  const pending = props.decision === null && !props.cancelled;
  const by = props.by === "parent_session" ? "父会话" : props.isChild ? "人工" : "";
  const cls = [
    styles.card,
    pending ? styles.warn : styles.settled,
    props.docked ? styles.docked : "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <div className={cls} data-decision-card="approval" data-docked={props.docked || undefined}>
      <div className={styles.head}>
        <Icon name="alert" size={15} className={pending ? styles.icoWarn : styles.icoMuted} />
        <b>{pending ? "需要审批" : "审批"}</b>
        <span className={styles.chip}>{props.tool}</span>
        <SourceBadge sourceTitle={props.sourceTitle} onOpenSource={props.onOpenSource} />
        {pending ? (
          props.onCollapse ? (
            <button
              type="button"
              className={styles.collapseBtn}
              aria-label="收起待处理卡片"
              title="收起"
              onClick={props.onCollapse}
            >
              <Icon name="chevD" size={14} />
            </button>
          ) : null
        ) : props.cancelled ? (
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
      {props.command ? (
        <DecisionCommandPreview command={props.command} compact={props.docked} />
      ) : null}
      {props.reason ? <div className={styles.reason}>{props.reason}</div> : null}
      {pending ? (
        <div
          className={props.docked ? `${styles.actions} ${styles.actionsDocked}` : styles.actions}
        >
          <Button
            variant="primary"
            size="sm"
            disabled={submitting}
            onClick={() => run(() => props.onDecide?.("allow"))}
          >
            <Icon name="check" size={14} />
            允许执行
          </Button>
          <Button
            size="sm"
            disabled={submitting}
            onClick={() => run(() => props.onDecide?.("deny"))}
          >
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
  sourceTitle?: string | null;
  onOpenSource?: () => void;
  docked?: boolean;
  onCollapse?: () => void;
  draft?: QuestionDraftState;
  onDraftChange?: (patch: Partial<QuestionDraftState>) => void;
  autoAdvanceMs?: number;
  enableHotkeys?: boolean;
  /** 聚焦输入框时数字快捷键的修饰键文案（按平台传 "⌥" 或 "Alt+"，默认 "Alt+"）。 */
  altKeyLabel?: string;
  onAnswer?: (answer: string) => void | Promise<unknown>;
}) {
  const { busy: submitting, run } = useSubmitLock();
  const ime = useCompositionGuard();
  const [localDraft, setLocalDraft] = useState<QuestionDraftState>(EMPTY_DRAFT);
  const draft = props.draft ?? localDraft;
  const updateDraft = useCallback(
    (patch: Partial<QuestionDraftState>) => {
      if (props.onDraftChange) {
        props.onDraftChange(patch);
      } else {
        setLocalDraft((prev) => ({ ...prev, ...patch }));
      }
    },
    [props.onDraftChange],
  );
  const cardRef = useRef<HTMLDivElement>(null);
  const [inputFocused, setInputFocused] = useState(false);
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
  const firstItem = items[0];

  const { onAnswer, enableHotkeys } = props;

  const submitSingle = useCallback(() => {
    const text = draft.singleDraft.trim();
    if (text && !submitting) run(() => onAnswer?.(text));
  }, [draft.singleDraft, submitting, run, onAnswer]);

  // 单题单选同样支持数字键 1–9 快速直选（自定义框聚焦时需配合 Alt/Ctrl，绝不劫持外部输入框与顶层浮层）。
  useEffect(() => {
    if (!pending || multiMode || !firstItem || enableHotkeys === false || submitting) return;
    if (firstItem.options.length === 0) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.defaultPrevented || isNativeImeEvent(e) || hasBlockingOverlay(cardRef.current)) return;
      const num = parseDigitHotkey(e);
      if (num === null) return;
      const option = firstItem.options[num - 1];
      if (!option) return;
      const target = e.target;
      const inEditable = isEditableTarget(target);
      const insideCard =
        target instanceof Node && cardRef.current ? cardRef.current.contains(target) : false;
      if (inEditable) {
        if (!insideCard || (!e.altKey && !e.ctrlKey) || e.metaKey) return;
      } else if (e.metaKey || e.ctrlKey || e.altKey) {
        return;
      }
      e.preventDefault();
      run(() => onAnswer?.(option.label));
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [pending, multiMode, firstItem, enableHotkeys, submitting, run, onAnswer]);

  if (!pending) {
    return (
      <div className={`${styles.card} ${styles.settled}`} data-decision-card="question">
        <div className={styles.head}>
          <Icon name="help" size={15} className={styles.icoMuted} />
          <b>{props.cancelled ? "提问已取消" : "提问"}</b>
          <SourceBadge sourceTitle={props.sourceTitle} onOpenSource={props.onOpenSource} />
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

  const cls = [styles.card, styles.ask, props.docked ? styles.docked : ""]
    .filter(Boolean)
    .join(" ");
  const altKeyLabel = props.altKeyLabel ?? "Alt+";
  const hintPrefix = inputFocused ? altKeyLabel : "";

  return (
    <div
      ref={cardRef}
      className={cls}
      data-decision-card="question"
      data-docked={props.docked || undefined}
    >
      <div className={styles.head}>
        <Icon name="help" size={15} className={styles.icoAccent} />
        <b>{props.awaitingParent ? "等待父会话回答" : "需要你回答"}</b>
        <SourceBadge sourceTitle={props.sourceTitle} onOpenSource={props.onOpenSource} />
        {props.awaitingParent ? <span className={styles.state}>也可直接人工回答</span> : null}
        {props.onCollapse ? (
          <button
            type="button"
            className={props.awaitingParent ? styles.collapseBtnInline : styles.collapseBtn}
            aria-label="收起待处理卡片"
            title="收起"
            onClick={props.onCollapse}
          >
            <Icon name="chevD" size={14} />
          </button>
        ) : null}
      </div>
      {!multiMode ? (
        <>
          <div className={styles.question}>{firstItem?.prompt ?? summaryPrompt}</div>
          {(firstItem?.options.length ?? 0) > 0 ? (
            <div className={styles.options}>
              {(firstItem?.options ?? []).map((o, idx) => (
                <button
                  key={o.id}
                  type="button"
                  disabled={submitting}
                  aria-label={o.label}
                  className={styles.option}
                  onClick={() => run(() => props.onAnswer?.(o.label))}
                >
                  <span className={styles.optLabel}>{o.label}</span>
                  {idx < 9 ? (
                    <kbd className={styles.kbd} aria-hidden="true">{`${hintPrefix}${idx + 1}`}</kbd>
                  ) : null}
                </button>
              ))}
            </div>
          ) : null}
          <div className={styles.custom}>
            <input
              className={styles.input}
              value={draft.singleDraft}
              disabled={submitting}
              placeholder="其他回答"
              onFocus={() => setInputFocused(true)}
              onBlur={() => setInputFocused(false)}
              onChange={(e) => updateDraft({ singleDraft: e.target.value })}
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
            <Button
              size="sm"
              disabled={submitting || !draft.singleDraft.trim()}
              onClick={submitSingle}
            >
              回答
            </Button>
          </div>
        </>
      ) : (
        <QuestionStepper
          items={items}
          draft={draft}
          onDraftChange={updateDraft}
          submitting={submitting}
          autoAdvanceMs={props.autoAdvanceMs}
          enableHotkeys={props.enableHotkeys}
          altKeyLabel={altKeyLabel}
          onSubmit={(text) => run(() => props.onAnswer?.(text))}
        />
      )}
    </div>
  );
}
