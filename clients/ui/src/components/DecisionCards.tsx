// 回答里需要人决策的卡片：审批卡（警示色）与提问卡（强调色）。

import { useEffect, useRef, useState } from "react";
import type { ApprovalDecision, DecisionActor, QuestionItem, QuestionOption } from "../protocol";
import { Button, Select } from "./controls";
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

type HistorySource = { value: string; label: string; description: string };

export function HistoryApprovalCard(props: {
  scopeKey?: string;
  reason: string;
  decision: ApprovalDecision | null;
  cancelled: boolean;
  blocked: string | null;
  sources: HistorySource[];
  grantedSource?: string;
  onRespond: (sourceId: string | null) => Promise<boolean>;
}) {
  const pending = props.decision === null && !props.cancelled;
  // 过滤空值并去重，避免初始空占位被误判为有效来源从而默认放行。
  const seen = new Set<string>();
  const sources = props.sources.filter((s) => {
    if (!s.value || seen.has(s.value)) return false;
    seen.add(s.value);
    return true;
  });
  // 单一边界隔离表单局部状态：上下文、理由或禁用态变化时重新挂载表单。
  const formKey = JSON.stringify([props.scopeKey ?? null, props.blocked, props.reason]);

  return (
    <div className={`${styles.card} ${styles.history} ${pending ? styles.warn : styles.settled}`}>
      <div className={styles.head}>
        <Icon name="alert" size={15} className={pending ? styles.icoWarn : styles.icoMuted} />
        <b>单次查阅会话记录</b>
        {pending ? null : props.cancelled ? (
          <span className={styles.state}>已取消</span>
        ) : props.decision === "allow" ? (
          <span className={`${styles.state} ${styles.allowed}`}>已授权</span>
        ) : (
          <span className={`${styles.state} ${styles.denied}`}>已拒绝</span>
        )}
      </div>
      {props.reason ? (
        <div className={styles.reason}>
          Agent 提供的理由（未经核实）
          <pre className={styles.cmd} dir="auto">
            {props.reason}
          </pre>
        </div>
      ) : null}
      {pending ? (
        <HistoryApprovalForm
          key={formKey}
          blocked={props.blocked}
          sources={sources}
          onRespond={props.onRespond}
        />
      ) : props.decision === "allow" && props.grantedSource ? (
        <div className={styles.reason}>只读来源：{props.grantedSource}</div>
      ) : null}
    </div>
  );
}

function HistoryApprovalForm(props: {
  blocked: string | null;
  sources: HistorySource[];
  onRespond: (sourceId: string | null) => Promise<boolean>;
}) {
  const [picked, setPicked] = useState<{ value: string; description: string } | null>(null);
  const [sending, setSending] = useState(false);
  const busy = useRef(false);
  const alive = useRef(true);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const selected = picked
    ? props.sources.find((s) => s.value === picked.value && s.description === picked.description)
    : undefined;
  // 来源移除、归档或描述变化后清选，即使恢复也必须重新人工确认。
  useEffect(() => {
    if (picked && !selected) setPicked(null);
  }, [picked, selected]);

  const disabled = sending || Boolean(props.blocked);
  const placeholder = props.blocked ?? (props.sources.length ? "请选择来源会话" : "暂无可选会话");

  function selectSource(value: string) {
    const match = value ? props.sources.find((s) => s.value === value) : undefined;
    setPicked(match ? { value: match.value, description: match.description } : null);
  }

  async function respond(id: string | null) {
    if (disabled || busy.current) return;
    if (id !== null && (!id || !props.sources.some((s) => s.value === id))) return;
    busy.current = true;
    setSending(true);
    let ok = false;
    try {
      // 成功后等待 Hub 的审批结果，不用本地选择冒充已授权来源。
      ok = await props.onRespond(id);
    } catch {
      ok = false;
    }
    if (!ok && alive.current) {
      busy.current = false;
      setPicked(null);
      setSending(false);
    }
  }

  return (
    <>
      <div>
        仅本次授权，只读。当前会话可反复查阅你确认时已保存的对话正文，不含思考、附件、工具记录或后续消息。
      </div>
      <label className={styles.source}>
        来源会话
        <Select
          wide
          value={selected?.value ?? ""}
          disabled={disabled || !props.sources.length}
          onChange={selectSource}
          groups={[{ options: [{ value: "", label: placeholder }, ...props.sources] }]}
        />
      </label>
      {selected ? <div className={styles.reason}>{selected.description}</div> : null}
      <div className={styles.actions}>
        <Button
          variant="primary"
          disabled={disabled || !selected}
          onClick={() => selected && void respond(selected.value)}
        >
          仅允许本次查阅
        </Button>
        <Button disabled={disabled} onClick={() => void respond(null)}>
          拒绝
        </Button>
      </div>
    </>
  );
}

export function QuestionCard(props: {
  prompt: string;
  options: QuestionOption[];
  items?: QuestionItem[];
  answer: string | null;
  by: DecisionActor;
  isChild?: boolean;
  awaitingParent?: boolean;
  cancelled: boolean;
  onAnswer: (answer: string) => void;
}) {
  const [draft, setDraft] = useState("");
  const [picked, setPicked] = useState<Record<string, string[]>>({});
  const [customs, setCustoms] = useState<Record<string, string>>({});
  const pending = props.answer === null && !props.cancelled;

  const items: QuestionItem[] =
    props.items && props.items.length > 0
      ? props.items
      : [{ id: "q-0", prompt: props.prompt, options: props.options, multi_select: false }];
  const multiMode = items.length > 1 || Boolean(items[0]?.multi_select);

  const submitSingle = () => {
    const text = draft.trim();
    if (text) props.onAnswer(text);
  };

  const toggleOption = (item: QuestionItem, label: string) => {
    setPicked((prev) => {
      const cur = prev[item.id] ?? [];
      if (item.multi_select) {
        const next = cur.includes(label) ? cur.filter((x) => x !== label) : [...cur, label];
        return { ...prev, [item.id]: next };
      }
      return { ...prev, [item.id]: cur[0] === label ? [] : [label] };
    });
  };

  const buildAnswerFor = (item: QuestionItem): string => {
    const sel = picked[item.id] ?? [];
    const extra = (customs[item.id] ?? "").trim();
    const parts = extra ? [...sel, extra] : sel;
    return parts.join("、");
  };

  const hasMultiAnswer = items.some((it) => buildAnswerFor(it).length > 0);

  const submitMulti = () => {
    if (!hasMultiAnswer) return;
    if (items.length === 1) {
      const only = items[0];
      if (!only) return;
      const ans = buildAnswerFor(only);
      if (ans) props.onAnswer(ans);
      return;
    }
    const lines = items.map((it, idx) => `${idx + 1}. ${buildAnswerFor(it) || "（未选）"}`);
    props.onAnswer(lines.join("\n"));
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
          <div className={styles.question}>{items[0]?.prompt ?? props.prompt}</div>
          {(items[0]?.options.length ?? 0) > 0 ? (
            <div className={styles.options}>
              {(items[0]?.options ?? []).map((o) => (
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
                if (isPlainEnter(e)) submitSingle();
              }}
            />
            <Button size="sm" disabled={!draft.trim()} onClick={submitSingle}>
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
                      const on = sel.includes(o.label);
                      return (
                        <button
                          key={o.id}
                          type="button"
                          className={on ? `${styles.option} ${styles.optionOn}` : styles.option}
                          onClick={() => toggleOption(item, o.label)}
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
                  placeholder="补充说明（可选）"
                  onChange={(e) => setCustoms((prev) => ({ ...prev, [item.id]: e.target.value }))}
                />
              </div>
            );
          })}
          <div className={styles.actions}>
            <Button variant="primary" size="sm" disabled={!hasMultiAnswer} onClick={submitMulti}>
              提交回答
            </Button>
          </div>
        </div>
      )}
    </div>
  );
}
