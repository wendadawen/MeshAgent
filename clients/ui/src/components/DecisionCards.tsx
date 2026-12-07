// 回答里需要人决策的卡片：审批卡（警示色）与提问卡（强调色）。

import { useState } from "react";
import type { ApprovalDecision, DecisionActor, QuestionOption } from "../protocol";
import { Button } from "./controls";
import { Icon } from "./Icon";
import { isPlainEnter } from "./keys";
import styles from "./DecisionCards.module.css";

export function ApprovalCard(props: {
  tool: string;
  command: string;
  reason: string | null;
  decision: ApprovalDecision | null;
  by: DecisionActor;
  isChild?: boolean;
  awaitingParent?: boolean;
  cancelled: boolean;
  onDecide: (decision: ApprovalDecision) => void;
}) {
  const pending = props.decision === null && !props.cancelled;
  const by = props.by === "parent_session" ? "父会话" : props.isChild ? "人工" : "";
  return (
    <div className={pending ? `${styles.card} ${styles.warn}` : `${styles.card} ${styles.settled}`}>
      <div className={styles.head}>
        <Icon name="alert" size={15} className={pending ? styles.icoWarn : styles.icoMuted} />
        <b>{pending ? (props.awaitingParent ? "等待父会话审批" : "需要审批") : "审批"}</b>
        <span className={styles.chip}>{props.tool}</span>
        {pending && props.awaitingParent ? (
          <span className={styles.state}>也可直接人工处理</span>
        ) : null}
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
          <Button variant="primary" size="sm" onClick={() => props.onDecide("allow")}>
            <Icon name="check" size={14} />
            允许执行
          </Button>
          <Button size="sm" onClick={() => props.onDecide("deny")}>
            拒绝
          </Button>
        </div>
      ) : null}
    </div>
  );
}

export function QuestionCard(props: {
  prompt: string;
  options: QuestionOption[];
  answer: string | null;
  by: DecisionActor;
  isChild?: boolean;
  awaitingParent?: boolean;
  cancelled: boolean;
  onAnswer: (answer: string) => void;
}) {
  const [draft, setDraft] = useState("");
  const pending = props.answer === null && !props.cancelled;
  const submit = () => {
    const text = draft.trim();
    if (text) props.onAnswer(text);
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
        <div className={`${styles.question} ${styles.questionDone}`}>{props.prompt}</div>
        {props.answer ? (
          <div className={styles.answer}>
            <Icon name="check" size={13} className={styles.allowed} />
            {props.answer}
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
      <div className={styles.question}>{props.prompt}</div>
      {props.options.length > 0 ? (
        <div className={styles.options}>
          {props.options.map((o) => (
            <button
              key={o.id}
              type="button"
              className={styles.option}
              onClick={() => props.onAnswer(o.label)}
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
          placeholder="其他回答"
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (isPlainEnter(e)) submit();
          }}
        />
        <Button size="sm" disabled={!draft.trim()} onClick={submit}>
          回答
        </Button>
      </div>
    </div>
  );
}
