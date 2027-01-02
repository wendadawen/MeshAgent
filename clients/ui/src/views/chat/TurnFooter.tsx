// 回合页脚：双端统一精简直出复制、耗时、TPS 与令牌/缓存命中率，多步推理明细按需展开。

import { memo, useCallback, useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import { Icon } from "../../components/Icon";
import { Button, CopyButton } from "../../components/controls";
import { send } from "../../state/actions";
import { errorLine, errorText } from "../../state/errors";
import { resumeQueue } from "../../state/sessionOps";
import { compactDuration, formatTokRate, fullTime, tick } from "../../lib/format";
import { isInteractive } from "../../state/reconnectGrace";
import { sessionById } from "../../state/sessionIndex";
import { useMesh } from "../../state/store";
import { assistantReplyText } from "../../state/timelineHelpers";
import { calcTokRate, calcTurnInferences } from "../../state/timing";
import type { ProviderKind, TurnEntry } from "../../state/types";
import { copyQuietly } from "../../state/ui";
import { useNow } from "../hooks";
import layout from "../../components/layout.module.css";
import styles from "./TurnFooter.module.css";
import { notifyChatToggle } from "../../components/chatToggle";
import { TurnInferenceTable, TurnMetricsInline, TurnTimeLabel } from "./TurnTiming";

function sumMergedWaitMs(turn: TurnEntry, now: number): number {
  const intervals: Array<[number, number]> = [];
  for (const p of turn.parts) {
    if (p.kind !== "approval" && p.kind !== "question") continue;
    if (p.kind === "question" && p.deferred) continue;
    if (p.resolvedAt === null || !Number.isFinite(p.resolvedAt) || !Number.isFinite(p.ts)) continue;
    const start = Math.max(turn.ts, p.ts);
    const end = Math.min(now, p.resolvedAt);
    if (end > start) intervals.push([start, end]);
  }
  if (intervals.length === 0) return 0;
  intervals.sort((a, b) => a[0] - b[0]);
  let total = 0;
  let [curStart, curEnd] = intervals[0]!;
  for (let i = 1; i < intervals.length; i += 1) {
    const [s, e] = intervals[i]!;
    if (s <= curEnd) {
      if (e > curEnd) curEnd = e;
    } else {
      total += curEnd - curStart;
      curStart = s;
      curEnd = e;
    }
  }
  return total + (curEnd - curStart);
}

const LiveTurnFooter = memo(function LiveTurnFooter(props: { turn: TurnEntry; active?: boolean }) {
  const { turn } = props;
  const now = useNow(props.active === false ? null : 1000);
  // 速度只随计时跳动换值，不跟着每个增量抖。
  const rate = useMemo(() => calcTokRate(turn), [now]);
  const waiting = turn.parts.find(
    (p) =>
      (p.kind === "approval" && !p.cancelled && p.decision === null) ||
      (p.kind === "question" && !p.cancelled && !p.deferred && p.answer === null),
  );
  if (waiting && (waiting.kind === "approval" || waiting.kind === "question")) {
    return (
      <div className={styles.footWrap}>
        <div className={`${styles.foot} ${styles.footLive}`}>
          <span className={styles.footLiveText}>
            <Icon name="alert" size={12} />
            <span className={layout.truncate}>
              {waiting.kind === "approval" ? "等待审批" : "等待回答"} ·{" "}
              {tick(Math.max(0, now - waiting.ts))}
            </span>
          </span>
        </div>
      </div>
    );
  }
  const tail = turn.parts.at(-1);
  // 首段独立思考已自带本段计时，避免与页脚整轮计时完全重复；多步回合再思考时在页脚保留整轮累计耗时。
  if (tail?.kind === "think" && turn.parts.length === 1) {
    return null;
  }
  const waited = sumMergedWaitMs(turn, now);
  const thinkingTail = tail?.kind === "think";
  const elapsed = compactDuration(Math.max(1000, now - turn.ts - waited));
  const steps = turn.parts.filter((p) => p.kind === "tool").length;
  return (
    <div className={styles.footWrap}>
      <div className={`${styles.foot} ${styles.footLive}`}>
        <span className={styles.footLiveText}>
          {thinkingTail ? (
            <Icon name="clock" size={12} />
          ) : (
            <Icon name="spin" size={12} spin className={styles.run} />
          )}
          <span className={layout.truncate}>
            {thinkingTail ? `本轮 ${elapsed}` : elapsed}
            {rate !== null ? (
              <>
                {" · "}
                <span className={styles.rate}>{formatTokRate(rate.rate, rate.estimated)}</span>
              </>
            ) : null}
            {steps > 0 ? ` · ${steps} 步` : null}
          </span>
        </span>
      </div>
    </div>
  );
});

const ResumeFooter = memo(function ResumeFooter(props: {
  sessionId: string;
  resumeAt: number;
  active?: boolean;
}) {
  const now = useNow(props.active === false ? null : 1000);
  const online = useMesh(isInteractive);
  const seconds = Math.max(0, Math.ceil((props.resumeAt - now) / 1000));
  const wait =
    seconds >= 60 ? `${Math.ceil(seconds / 60)} 分钟后` : seconds > 0 ? `${seconds} 秒后` : "即将";
  return (
    <div className={styles.footWrap}>
      <div className={`${styles.foot} ${styles.footLive}`}>
        <span className={styles.footLiveText}>
          <Icon name="clock" size={12} />
          <span className={layout.truncate}>上游繁忙，{wait}自动继续</span>
        </span>
        <Button
          size="xs"
          className={styles.footAct}
          disabled={!online}
          onClick={() => void resumeQueue(props.sessionId)}
        >
          立即继续
        </Button>
      </div>
    </div>
  );
});

export const TurnFooter = memo(function TurnFooter(props: {
  sessionId: string;
  sessionProvider?: ProviderKind;
  turn: TurnEntry;
  isLast: boolean;
  active?: boolean;
  stepsOpen?: boolean;
  onToggleSteps?: () => void;
  searchErrorHit?: boolean;
}) {
  const { turn } = props;
  const live = turn.state === "live";
  const [localStepsOpen, setLocalStepsOpen] = useState(false);
  const stepsOpen = props.onToggleSteps ? Boolean(props.stepsOpen) : localStepsOpen;
  const [errOpen, setErrOpen] = useState(false);
  const wrapRef = useRef<HTMLDivElement>(null);
  const onToggleStepsProp = props.onToggleSteps;
  const toggleSteps = useCallback(
    (e: MouseEvent<HTMLButtonElement>) => {
      notifyChatToggle(e.currentTarget, wrapRef.current);
      if (onToggleStepsProp) onToggleStepsProp();
      else setLocalStepsOpen((v) => !v);
    },
    [stepsOpen, onToggleStepsProp],
  );
  const [retrying, setRetrying] = useState(false);
  const retryingRef = useRef(false);
  const retryTokenRef = useRef(0);

  // 仅在切换会话或复用至另一回合时收起展开态，绝不因新回合到达导致 isLast 翻转而误折叠用户正在查看的明细。
  useEffect(() => {
    setErrOpen(false);
    setLocalStepsOpen(false);
  }, [props.sessionId, turn.key]);

  useEffect(() => {
    retryTokenRef.current += 1;
    retryingRef.current = false;
    setRetrying(false);
    return () => {
      retryTokenRef.current += 1;
      retryingRef.current = false;
    };
  }, [props.sessionId, props.isLast, turn.key]);

  const canRetry = useMesh((s) =>
    turn.state === "error" && props.isLast
      ? isInteractive(s) && !sessionById(s.sessions, props.sessionId)?.archived
      : true,
  );
  const hasCopyText = useMemo(
    () =>
      !live &&
      turn.parts.some((p) => p.kind === "text" && Boolean(assistantReplyText(p.text, false))),
    [live, turn.parts],
  );
  const replyText = () =>
    turn.parts
      .map((p) => (p.kind === "text" ? assistantReplyText(p.text, false) : ""))
      .filter(Boolean)
      .join("\n\n");

  if (live) {
    if (turn.resumeAt) {
      return (
        <ResumeFooter sessionId={props.sessionId} resumeAt={turn.resumeAt} active={props.active} />
      );
    }
    return <LiveTurnFooter turn={turn} active={props.active} />;
  }
  if (turn.finishedAt === null) return null;

  const fin = turn.finishedAt;
  const dur =
    Number.isFinite(turn.durationMs) && turn.durationMs >= 0
      ? compactDuration(turn.durationMs)
      : "—";
  const quiet = !props.isLast && turn.state === "done";
  const inferences = stepsOpen ? calcTurnInferences(turn) : null;
  const copy = hasCopyText ? (
    <CopyButton
      className={styles.footCopy}
      title="复制回答"
      text={replyText}
      onCopy={copyQuietly}
    />
  ) : null;

  const renderSummaryFooter = (statusText?: string) => (
    <div ref={wrapRef} className={styles.footWrap}>
      <div
        className={
          quiet ? `${styles.foot} ${styles.footQuiet}` : `${styles.foot} ${styles.footLatest}`
        }
        data-open={stepsOpen ? "true" : undefined}
      >
        {copy}
        <TurnMetricsInline
          turn={turn}
          finishedAt={fin}
          active={props.active}
          statusText={statusText}
          durationText={dur}
          leadingTitle={fullTime(fin)}
          stepsOpen={stepsOpen}
          onToggleSteps={toggleSteps}
        />
      </div>
      {inferences ? <TurnInferenceTable inferences={inferences} /> : null}
    </div>
  );

  if (turn.state === "stopped") {
    return renderSummaryFooter("已停止");
  }

  if (turn.state === "error") {
    const retry = turn.retry;
    const disconnected = turn.error?.code === "agent_connection";
    const continueTurn = disconnected && turn.parts.some((part) => part.kind !== "think");
    const resumeText = "继续处理上一个未完成的请求。请先核对已经执行的操作，再从中断处继续。";
    const hasPartialTiming =
      turn.timing?.firstOutputAt != null || turn.usage !== null || Boolean(turn.model);
    const errMsg = disconnected ? errorText(turn.error) : errorLine(turn.error);
    return (
      <div
        ref={wrapRef}
        className={styles.footWrap}
        data-turn-error=""
        data-search-part-hit={props.searchErrorHit ? "" : undefined}
      >
        <div className={`${styles.foot} ${styles.footErr}`}>
          {hasPartialTiming ? (
            <TurnMetricsInline
              turn={turn}
              finishedAt={fin}
              active={props.active}
              statusText="失败"
              durationText={dur}
              leadingTitle={fullTime(fin)}
              tone="error"
              stepsOpen={stepsOpen}
              onToggleSteps={toggleSteps}
            />
          ) : (
            <TurnTimeLabel
              finishedAt={fin}
              absTime={fullTime(fin)}
              statusText="失败"
              durationText={dur}
              active={props.active}
              tone="error"
              className={styles.footErrTag}
              agoClassName={styles.footErrAgo}
            />
          )}
          {errMsg ? (
            <button
              type="button"
              className={errOpen ? `${styles.err} ${styles.errOpen}` : styles.err}
              aria-expanded={errOpen}
              title={errMsg}
              onClick={(e) => {
                notifyChatToggle(e.currentTarget, wrapRef.current);
                setErrOpen((v) => !v);
              }}
            >
              {errMsg}
            </button>
          ) : null}
          {props.isLast && retry ? (
            <Button
              size="xs"
              className={styles.footAct}
              disabled={!canRetry || retrying}
              onClick={() => {
                if (retryingRef.current || !canRetry) return;
                retryingRef.current = true;
                setRetrying(true);
                const token = retryTokenRef.current;
                const req = continueTurn
                  ? send(props.sessionId, resumeText, [])
                  : send(props.sessionId, retry.text, retry.images, false, undefined, turn.turnId);
                void Promise.resolve(req)
                  .catch(() => undefined)
                  .finally(() => {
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
        {inferences ? <TurnInferenceTable inferences={inferences} /> : null}
        {disconnected && turn.error?.detail ? (
          <details
            key={`${props.sessionId}\0${turn.key}`}
            className={styles.errorDetail}
            onToggle={(e) => {
              if (e.currentTarget.open) notifyChatToggle(e.currentTarget, e.currentTarget);
            }}
          >
            <summary>连接详情</summary>
            <div className={styles.errorDetailBody}>{turn.error.detail}</div>
          </details>
        ) : null}
      </div>
    );
  }

  return renderSummaryFooter();
});
