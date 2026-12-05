// 纯展示内联审批卡（琥珀色）与 Agent 提问卡（强调蓝）。

import { useState } from "react";
import type { ApprovalDecision, DecisionActor, QuestionOption } from "../protocol";
import { Button } from "./Button";
import { Icon } from "./Icon";
import { useImeGuard } from "./useImeGuard";
import styles from "./ApprovalCard.module.css";

export function ApprovalCard(props: {
  toolName: string;
  summary: string;
  detail: string | null;
  decision: ApprovalDecision | null;
  resolvedBy: DecisionActor;
  onDecide: (decision: ApprovalDecision) => void;
}) {
  const pending = props.decision === null;
  const actorPrefix = props.resolvedBy === "parent_session" ? "父会话已" : "已";

  return (
    <div className={pending ? styles.appr : `${styles.appr} ${styles.settled}`}>
      <div className={styles.head}>
        <Icon name="shield" size={15} className={pending ? styles.warnIco : styles.mutedIco} />
        <b className={styles.title}>{pending ? "需要确认操作" : "审批已处理"}</b>
        <span className={styles.chip}>{props.toolName}</span>
        {!pending ? (
          <span className={props.decision === "allow" ? styles.allowed : styles.denied}>
            <Icon name={props.decision === "allow" ? "check" : "x"} size={12} />
            <span>{props.decision === "allow" ? `${actorPrefix}允许` : `${actorPrefix}拒绝`}</span>
          </span>
        ) : null}
      </div>
      <div className={styles.cmd}>{props.summary}</div>
      {props.detail ? <p className={styles.reason}>{props.detail}</p> : null}
      {pending ? (
        <div className={styles.actions}>
          <Button variant="primary" size="sm" onClick={() => props.onDecide("allow")}>
            允许执行
          </Button>
          <Button variant="secondary" size="sm" onClick={() => props.onDecide("deny")}>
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
  resolvedBy: DecisionActor;
  onAnswer: (answer: string) => void;
}) {
  const [draft, setDraft] = useState("");
  const { imeProps, isImeKeyDown } = useImeGuard();
  const pending = props.answer === null;

  const submitCustom = () => {
    const text = draft.trim();
    if (!text) return;
    setDraft("");
    props.onAnswer(text);
  };

  return (
    <div className={pending ? styles.qa : `${styles.qa} ${styles.settled}`}>
      <div className={styles.head}>
        <Icon name="help" size={15} className={pending ? styles.accentIco : styles.mutedIco} />
        <b className={styles.title}>{pending ? "Agent 向你提问" : "已回答"}</b>
        {!pending && props.resolvedBy === "parent_session" ? (
          <span className={styles.chip}>父会话已代答</span>
        ) : null}
      </div>
      <p className={styles.prompt}>{props.prompt}</p>
      {pending ? (
        <>
          {props.options.length > 0 ? (
            <div className={styles.options}>
              {props.options.map((opt) => (
                <button
                  key={opt.id}
                  type="button"
                  className={styles.optionBtn}
                  onClick={() => props.onAnswer(opt.label)}
                >
                  {opt.label}
                </button>
              ))}
            </div>
          ) : null}
          <div className={styles.customRow}>
            <input
              className={styles.input}
              value={draft}
              placeholder="输入自定义回答…"
              onChange={(event) => setDraft(event.target.value)}
              {...imeProps}
              onKeyDown={(event) => {
                if (isImeKeyDown(event)) return;
                if (event.key === "Enter") submitCustom();
              }}
            />
            <Button variant="primary" size="sm" disabled={!draft.trim()} onClick={submitCustom}>
              发送
            </Button>
          </div>
        </>
      ) : (
        <div className={styles.answerRow}>
          <Icon name="check" size={13} className={styles.allowed} />
          <span>{props.answer}</span>
        </div>
      )}
    </div>
  );
}
