// 回合页脚：完成 / 打断 / 出错 / 进行中 / 等待你 五种形态（悬停整条回答再显示 tokens、模型与复制）。

import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { send } from "../../state/actions";
import { errorLine, errorText } from "../../state/errors";
import {
  describeModel,
  duration,
  formatTokRate,
  fullTime,
  relAgo,
  tick,
  tokens,
} from "../../state/format";
import { useModels, useSession } from "../../state/selectors";
import {
  assistantReplyText,
  calcFinishedTokRate,
  calcLiveTokRate,
} from "../../state/timelineHelpers";
import { calcTurnTiming, formatTtft } from "../../state/timing";
import type { TurnEntry } from "../../state/types";
import { copyText } from "../../state/ui";
import { useNow } from "../hooks";
import styles from "./Flow.module.css";
import { TurnTiming } from "./TurnTiming";

function liveTokRate(turn: TurnEntry, now: number): string | null {
  const rate = calcLiveTokRate(turn, now);
  return rate !== null ? formatTokRate(rate, true) : null;
}

function finishedTokRate(turn: TurnEntry): string | null {
  const result = calcFinishedTokRate(turn);
  return result ? formatTokRate(result.rate, result.estimated) : null;
}

export function TurnFooter(props: { sessionId: string; turn: TurnEntry; isLast: boolean }) {
  const { turn } = props;
  const live = turn.state === "live";
  const now = useNow(live ? 1000 : 20_000);
  const sessionProvider = useSession(props.sessionId)?.provider;
  const models = useModels(turn.provider ?? sessionProvider);

  if (live) {
    const waiting = turn.parts.find(
      (p) =>
        (p.kind === "approval" && p.decision === null) ||
        (p.kind === "question" && p.answer === null),
    );
    if (waiting && (waiting.kind === "approval" || waiting.kind === "question")) {
      return (
        <div className={`${styles.foot} ${styles.footLive}`}>
          <span>
            <Icon name="alert" size={12} />
            {waiting.kind === "approval" ? "等待审批" : "等待回答"} · 已等待{" "}
            {tick(now - waiting.ts)}
          </span>
        </div>
      );
    }
    const waited = turn.parts.reduce(
      (ms, p) =>
        (p.kind === "approval" || p.kind === "question") && p.resolvedAt
          ? ms + p.resolvedAt - p.ts
          : ms,
      0,
    );
    const liveRate = liveTokRate(turn, now);
    const liveTtft = calcTurnTiming(turn).ttft;
    const liveTtftText = liveTtft.value !== null ? `TTFT ${formatTtft(liveTtft)}` : null;
    return (
      <div className={`${styles.foot} ${styles.footLive}`}>
        <span>
          <Icon name="spin" size={12} spin className={styles.run} />
          进行中 {tick(now - turn.ts - waited)}
          {liveTtftText ? ` · ${liveTtftText}` : ""}
          {liveRate ? ` · ${liveRate}` : ""}
        </span>
      </div>
    );
  }
  if (turn.finishedAt === null) return null;

  const fin = turn.finishedAt;
  const text = turn.parts
    .map((p) => (p.kind === "text" ? assistantReplyText(p.text, false) : ""))
    .filter(Boolean)
    .join("\n\n");
  const copy = text ? (
    <IconButton size="sm" className={styles.x} title="复制回答" onClick={() => copyText(text)}>
      <Icon name="copy" size={13} />
    </IconButton>
  ) : null;

  if (turn.state === "stopped") {
    return (
      <div className={styles.foot}>
        <span title={fullTime(fin)}>已打断 · {relAgo(fin, now)}</span>
        <span>用时 {duration(turn.durationMs)}</span>
        <TurnTiming turn={turn} />
        {copy}
      </div>
    );
  }
  if (turn.state === "error") {
    const retry = turn.retry;
    const disconnected = turn.error?.code === "agent_connection";
    const continueTurn = disconnected && turn.parts.some((part) => part.kind !== "think");
    const resumeText = "继续处理上一个未完成的请求。请先核对已经执行的操作，再从中断处继续。";
    const hasPartialTiming = turn.timing?.firstOutputAt != null || turn.usage !== null;
    return (
      <div className={styles.foot}>
        <span className={styles.err}>
          <Icon name="alert" size={13} />
          {disconnected ? errorText(turn.error) : `出错 · ${errorLine(turn.error)}`}
        </span>
        <span title={fullTime(fin)}>{relAgo(fin, now)}</span>
        {hasPartialTiming ? <TurnTiming turn={turn} /> : null}
        {props.isLast && retry ? (
          <Button
            size="xs"
            onClick={() =>
              void (continueTurn
                ? send(props.sessionId, resumeText, [])
                : send(props.sessionId, retry.text, retry.images))
            }
          >
            <Icon name="refresh" size={12} />
            {continueTurn ? "继续上轮" : "重试"}
          </Button>
        ) : null}
        {disconnected && turn.error?.detail ? (
          <details className={styles.errorDetail}>
            <summary>连接详情</summary>
            <div>{turn.error.detail}</div>
          </details>
        ) : null}
      </div>
    );
  }
  const finRate = finishedTokRate(turn);
  return (
    <div className={styles.foot}>
      <span title={fullTime(fin)}>完成于 {relAgo(fin, now)}</span>
      <span>用时 {duration(turn.durationMs)}</span>
      {finRate ? <span>{finRate}</span> : null}
      <TurnTiming turn={turn} />
      {turn.waitMs > 1000 ? <span className={styles.x}>等待你 {duration(turn.waitMs)}</span> : null}
      {turn.usage ? (
        <span
          className={styles.x}
          title={
            turn.usage.cache_read_tokens > 0 || turn.usage.cache_creation_tokens > 0
              ? [
                  `输入 ${tokens(turn.usage.input_tokens)}`,
                  turn.usage.cache_read_tokens > 0
                    ? `缓存命中 ${tokens(turn.usage.cache_read_tokens)}`
                    : null,
                  turn.usage.cache_creation_tokens > 0
                    ? `缓存写入 ${tokens(turn.usage.cache_creation_tokens)}`
                    : null,
                  `输出 ${tokens(turn.usage.output_tokens)}`,
                ]
                  .filter(Boolean)
                  .join(" · ")
              : undefined
          }
        >
          {turn.usage.cache_read_tokens > 0
            ? `${tokens(turn.usage.input_tokens)} 输入（含 ${tokens(turn.usage.cache_read_tokens)} 缓存）· ${tokens(turn.usage.output_tokens)} 输出`
            : `${tokens(turn.usage.input_tokens)} 输入 · ${tokens(turn.usage.output_tokens)} 输出`}
        </span>
      ) : null}
      {turn.model ? <span className={styles.x}>{describeModel(models, turn.model)}</span> : null}
      {copy}
    </div>
  );
}
