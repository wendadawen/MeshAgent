// 回答里需要人决策的卡片：审批卡（警示色）与提问卡（强调色），纯展示组件。

import { useCallback, useEffect, useRef, useState } from "react";
import type {
  ApprovalDecision,
  QuestionAnswer,
  DecisionActor,
  QuestionItem,
  QuestionOption,
} from "../protocol";
import { useSubmitLock } from "./asyncHooks";
import { Button } from "./controls";
import { DecisionCommandPreview } from "./DecisionCommandPreview";
import { Icon } from "./Icon";
import { useCompositionGuard } from "./keys";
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
  disabled?: boolean;
  onCollapse?: () => void;
  onDecide?: (decision: ApprovalDecision, reason?: string) => void | Promise<unknown>;
}) {
  const { busy: submitting, run } = useSubmitLock();
  const locked = submitting || Boolean(props.disabled);
  const [denyOpen, setDenyOpen] = useState(false);
  const [denyReason, setDenyReason] = useState("");
  const denyInputRef = useRef<HTMLInputElement>(null);
  const denyToggleRef = useRef<HTMLButtonElement>(null);
  const ime = useCompositionGuard();
  const pending = props.decision === null && !props.cancelled;
  const by = props.by === "parent_session" ? "父会话" : props.isChild ? "人工" : "";
  const reqKey = `${props.tool}\0${props.command}\0${props.reason ?? ""}\0${props.sourceTitle ?? ""}`;
  const prevReqKeyRef = useRef(reqKey);

  useEffect(() => {
    if (prevReqKeyRef.current !== reqKey || !pending) {
      prevReqKeyRef.current = reqKey;
      setDenyOpen(false);
      setDenyReason("");
    }
  }, [reqKey, pending]);

  useEffect(() => {
    if (!denyOpen) return;
    denyInputRef.current?.focus();
  }, [denyOpen]);

  const submitDeny = () => {
    if (locked) return;
    const trimmed = denyReason.trim();
    void run(() => props.onDecide?.("deny", trimmed || undefined));
  };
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
      {pending && denyOpen ? (
        <div className={styles.denyBox}>
          <input
            ref={denyInputRef}
            type="text"
            className={styles.denyInput}
            value={denyReason}
            disabled={locked}
            aria-label="拒绝原因"
            placeholder="拒绝原因（回车发送）"
            onChange={(e) => setDenyReason(e.target.value)}
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={(e) => {
              if (ime.shouldIgnoreKeyDown(e)) {
                if (e.key === "Escape") {
                  e.preventDefault();
                  e.stopPropagation();
                }
                return;
              }
              if (e.key === "Enter") {
                e.preventDefault();
                submitDeny();
              } else if (e.key === "Escape") {
                e.preventDefault();
                e.stopPropagation();
                setDenyOpen(false);
                denyToggleRef.current?.focus({ preventScroll: true });
              }
            }}
          />
        </div>
      ) : null}
      {pending ? (
        <div
          className={props.docked ? `${styles.actions} ${styles.actionsDocked}` : styles.actions}
        >
          <Button
            variant="primary"
            size="sm"
            disabled={locked}
            onClick={() => run(() => props.onDecide?.("allow"))}
          >
            <Icon name="check" size={14} />
            允许执行
          </Button>
          <Button size="sm" disabled={locked} onClick={submitDeny}>
            {denyOpen && denyReason.trim() ? "拒绝并发送" : "拒绝"}
          </Button>
          <button
            ref={denyToggleRef}
            type="button"
            className={styles.denyToggle}
            disabled={locked}
            aria-expanded={denyOpen}
            onClick={() => setDenyOpen((v) => !v)}
          >
            {denyOpen ? "收起说明" : "拒绝并说明"}
          </button>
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
  disabled?: boolean;
  onCollapse?: () => void;
  draft?: QuestionDraftState;
  onDraftChange?: (patch: Partial<QuestionDraftState>) => void;
  autoAdvanceMs?: number;
  enableHotkeys?: boolean;
  /** 聚焦输入框时数字快捷键的修饰键文案（按平台传 "⌥" 或 "Alt+"，默认 "Alt+"）。 */
  altKeyLabel?: string;
  onAnswer?: (answer: QuestionAnswer[]) => void | Promise<unknown>;
}) {
  const { busy: submitting, run } = useSubmitLock();
  const locked = submitting || Boolean(props.disabled);
  const [localDraft, setLocalDraft] = useState<QuestionDraftState>(EMPTY_DRAFT);
  const draft = props.draft ?? localDraft;
  const updateDraft = useCallback(
    (patch: Partial<QuestionDraftState>) => {
      if (props.onDraftChange) props.onDraftChange(patch);
      else setLocalDraft((prev) => ({ ...prev, ...patch }));
    },
    [props.onDraftChange],
  );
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
            required: false,
            allow_text: true,
          },
        ];
  const itemsKey = `${props.sourceTitle ?? ""}\0${items
    .map((it) => `${it.id}\x01${it.prompt}\x01${it.options.map((o) => o.id).join(",")}`)
    .join("\x02")}`;
  const prevItemsKeyRef = useRef(itemsKey);
  useEffect(() => {
    if (prevItemsKeyRef.current !== itemsKey || !pending) {
      prevItemsKeyRef.current = itemsKey;
      setLocalDraft(EMPTY_DRAFT);
    }
  }, [itemsKey, pending]);
  const summaryPrompt =
    items
      .map((it) => it.prompt.trim())
      .filter(Boolean)
      .join("\n") ||
    props.prompt ||
    "";
  const multiMode = items.length > 1 || Boolean(items[0]?.multi_select);

  if (!pending) {
    return (
      <div className={`${styles.card} ${styles.settled}`} data-decision-card="question">
        <div className={styles.head}>
          <Icon name="help" size={15} className={styles.icoMuted} />
          <b>{props.cancelled ? "提问已取消" : "提问"}</b>
          <SourceBadge sourceTitle={props.sourceTitle} onOpenSource={props.onOpenSource} />
          {!props.cancelled && props.by === "parent_session" ? (
            <span className={styles.chip}>父会话已回答</span>
          ) : !props.cancelled && props.by === "hub" ? (
            <span className={styles.chip}>主会话未及时答复，已让它自行决定</span>
          ) : !props.cancelled && props.isChild ? (
            <span className={styles.chip}>人工已回答</span>
          ) : null}
        </div>
        <div className={styles.questionDone}>{summaryPrompt}</div>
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

  return (
    <div className={cls} data-decision-card="question" data-docked={props.docked || undefined}>
      <div className={styles.head}>
        <Icon name="help" size={15} className={styles.icoAccent} />
        <b>{props.awaitingParent ? "等待父会话回答" : "需要你回答"}</b>
        <SourceBadge sourceTitle={props.sourceTitle} onOpenSource={props.onOpenSource} />
        {props.awaitingParent ? <span className={styles.state}>可代答</span> : null}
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
      <QuestionStepper
        items={items}
        draft={draft}
        onDraftChange={updateDraft}
        submitting={locked}
        instantSingle={!multiMode}
        autoAdvanceMs={props.autoAdvanceMs}
        enableHotkeys={props.enableHotkeys}
        altKeyLabel={props.altKeyLabel}
        onSubmit={(answers) => run(() => props.onAnswer?.(answers))}
      />
    </div>
  );
}
