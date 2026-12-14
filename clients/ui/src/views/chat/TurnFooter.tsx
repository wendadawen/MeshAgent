// 回合页脚：Mac 与手机端严格单行极简呈现耗时、速率与复制，点击展开清爽性能详情。

import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { send } from "../../state/actions";
import { errorLine, errorText } from "../../state/errors";
import {
  compactDuration,
  describeModel,
  formatTokRate,
  fullTime,
  relAgo,
  tick,
} from "../../state/format";
import { useModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import {
  assistantReplyText,
  calcFinishedTokRate,
  calcLiveTokRate,
} from "../../state/timelineHelpers";
import { calcTurnTiming, formatTtft } from "../../state/timing";
import type { ProviderKind, TurnEntry } from "../../state/types";
import { copyText } from "../../state/ui";
import { useNow } from "../hooks";
import styles from "./Flow.module.css";
import { TurnTiming, TurnTimingTrigger } from "./TurnTiming";

function liveTokRate(turn: TurnEntry, now: number): string | null {
  const rate = calcLiveTokRate(turn, now);
  return rate !== null ? formatTokRate(rate, true) : null;
}

function finishedTokRate(turn: TurnEntry): string | null {
  const result = calcFinishedTokRate(turn);
  return result ? formatTokRate(result.rate, result.estimated) : null;
}

export const TurnFooter = memo(function TurnFooter(props: {
  sessionId: string;
  sessionProvider?: ProviderKind;
  turn: TurnEntry;
  isLast: boolean;
}) {
  const { turn } = props;
  const live = turn.state === "live";
  // 完成超 1 小时的历史回合无需每 20s 轮询刷新；进行中每秒刷新，近 1 小时内每 20s 刷新相对时间。
  const tickMs = live
    ? 1000
    : turn.finishedAt !== null && Date.now() - turn.finishedAt < 3_600_000
      ? 20_000
      : null;
  const now = useNow(tickMs);
  const [detailOpen, setDetailOpen] = useState(false);
  const [retrying, setRetrying] = useState(false);
  const retryingRef = useRef(false);
  const retryTokenRef = useRef(0);

  useEffect(() => {
    retryTokenRef.current += 1;
    retryingRef.current = false;
    setRetrying(false);
    return () => {
      retryTokenRef.current += 1;
      retryingRef.current = false;
    };
  }, [props.sessionId, props.isLast, turn.key]);
  const storeProvider = useMesh((s) =>
    props.sessionProvider === undefined && !turn.provider
      ? s.sessions.find((x) => x.id === props.sessionId)?.provider
      : undefined,
  );
  const models = useModels(turn.provider ?? props.sessionProvider ?? storeProvider);
  const modelText = useMemo(
    () => (turn.model ? describeModel(models, turn.model) : null),
    [models, turn.model],
  );
  const hasCopyText = useMemo(
    () =>
      !live &&
      turn.parts.some((p) => p.kind === "text" && Boolean(assistantReplyText(p.text, false))),
    [live, turn.parts],
  );
  const onCopyReply = useCallback(() => {
    const text = turn.parts
      .map((p) => (p.kind === "text" ? assistantReplyText(p.text, false) : ""))
      .filter(Boolean)
      .join("\n\n");
    if (text) copyText(text);
  }, [turn.parts]);
  const finRate = useMemo(() => (live ? null : finishedTokRate(turn)), [live, turn]);

  if (live) {
    const waiting = turn.parts.find(
      (p) =>
        (p.kind === "approval" && p.decision === null) ||
        (p.kind === "question" && p.answer === null),
    );
    if (waiting && (waiting.kind === "approval" || waiting.kind === "question")) {
      return (
        <div className={styles.footWrap}>
          <div className={`${styles.foot} ${styles.footLive}`}>
            <span className={styles.footLiveText}>
              <Icon name="alert" size={12} />
              {waiting.kind === "approval" ? "等待审批" : "等待回答"} · {tick(now - waiting.ts)}
            </span>
          </div>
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
      <div className={styles.footWrap}>
        <div className={`${styles.foot} ${styles.footLive}`}>
          <span className={styles.footLiveText}>
            <Icon name="spin" size={12} spin className={styles.run} />
            {tick(now - turn.ts - waited)}
            {liveTtftText ? ` · ${liveTtftText}` : ""}
            {liveRate ? ` · ${liveRate}` : ""}
          </span>
        </div>
      </div>
    );
  }
  if (turn.finishedAt === null) return null;

  const fin = turn.finishedAt;
  const ago = relAgo(fin, now);
  const dur = compactDuration(turn.durationMs);
  const copy = hasCopyText ? (
    <IconButton
      size="sm"
      className={`${styles.footCopy} ${styles.x}`}
      title="复制回答"
      onClick={onCopyReply}
    >
      <Icon name="copy" size={13} />
    </IconButton>
  ) : null;

  if (turn.state === "stopped") {
    const summaryText = `${ago} · 已停止 · ${dur}`;
    return (
      <div className={styles.footWrap}>
        <div className={styles.foot}>
          <TurnTimingTrigger
            summary={summaryText}
            open={detailOpen}
            title={fullTime(fin)}
            onToggle={() => setDetailOpen((v) => !v)}
          />
          {modelText ? (
            <span className={styles.footModel} title={modelText}>
              {modelText}
            </span>
          ) : null}
          {copy}
        </div>
        {detailOpen ? <TurnTiming turn={turn} modelLabel={modelText} /> : null}
      </div>
    );
  }

  if (turn.state === "error") {
    const retry = turn.retry;
    const disconnected = turn.error?.code === "agent_connection";
    const continueTurn = disconnected && turn.parts.some((part) => part.kind !== "think");
    const resumeText = "继续处理上一个未完成的请求。请先核对已经执行的操作，再从中断处继续。";
    const hasPartialTiming = turn.timing?.firstOutputAt != null || turn.usage !== null;
    const summaryText = `${ago} · 失败 · ${dur}`;
    const errMsg = disconnected ? errorText(turn.error) : errorLine(turn.error);
    return (
      <div className={styles.footWrap}>
        <div className={styles.foot}>
          {hasPartialTiming ? (
            <TurnTimingTrigger
              summary={summaryText}
              open={detailOpen}
              tone="error"
              title={fullTime(fin)}
              onToggle={() => setDetailOpen((v) => !v)}
            />
          ) : (
            <span className={styles.footErrTag} title={fullTime(fin)}>
              <Icon name="alert" size={12} />
              {summaryText}
            </span>
          )}
          {errMsg ? (
            <span className={styles.err} title={errMsg}>
              {errMsg}
            </span>
          ) : null}
          {props.isLast && retry ? (
            <Button
              size="xs"
              className={styles.footAct}
              disabled={retrying}
              onClick={() => {
                if (retryingRef.current) return;
                retryingRef.current = true;
                setRetrying(true);
                const token = retryTokenRef.current;
                const req = continueTurn
                  ? send(props.sessionId, resumeText, [])
                  : send(props.sessionId, retry.text, retry.images);
                void Promise.resolve(req).finally(() => {
                  if (retryTokenRef.current !== token) return;
                  retryingRef.current = false;
                  setRetrying(false);
                });
              }}
            >
              <Icon name="refresh" size={12} />
              {continueTurn ? "继续上轮" : "重试"}
            </Button>
          ) : null}
        </div>
        {detailOpen && hasPartialTiming ? <TurnTiming turn={turn} modelLabel={modelText} /> : null}
        {disconnected && turn.error?.detail ? (
          <details className={styles.errorDetail}>
            <summary>连接详情</summary>
            <div>{turn.error.detail}</div>
          </details>
        ) : null}
      </div>
    );
  }

  const summaryText = finRate ? `${ago} · ${dur} · ${finRate}` : `${ago} · ${dur}`;
  return (
    <div className={styles.footWrap}>
      <div className={styles.foot}>
        <TurnTimingTrigger
          summary={summaryText}
          open={detailOpen}
          title={fullTime(fin)}
          onToggle={() => setDetailOpen((v) => !v)}
        />
        {modelText ? (
          <span className={styles.footModel} title={modelText}>
            {modelText}
          </span>
        ) : null}
        {copy}
      </div>
      {detailOpen ? <TurnTiming turn={turn} modelLabel={modelText} /> : null}
    </div>
  );
});
