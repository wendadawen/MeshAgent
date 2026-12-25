// 回合页脚：免点击直出复制、耗时、模型、TTFT/TPS 与令牌/缓存命中率，多步推理明细按需展开。

import { memo, useCallback, useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { send } from "../../state/actions";
import { errorLine, errorText } from "../../state/errors";
import {
  compactDuration,
  describeModel,
  fullTime,
  nextRelAgoDelayMs,
  relAgo,
  tick,
} from "../../state/format";
import { useModels } from "../../state/selectors";
import { isInteractive } from "../../state/reconnectGrace";
import { useMesh } from "../../state/store";
import { assistantReplyText } from "../../state/timelineHelpers";
import { calcTurnInferences } from "../../state/timing";
import type { ProviderKind, TurnEntry } from "../../state/types";
import { copyText } from "../../state/ui";
import { useNow, useScheduledText } from "../hooks";
import layout from "../../components/layout.module.css";
import styles from "./Flow.module.css";
import { releaseChatStick } from "./chatScrollInput";
import { TurnInferenceTable, TurnMetricsInline } from "./TurnTiming";

/** 独立叶节点按相对时间真实跳变边界更新文案，杜绝时间戳变化波及回合页脚与整条会话流重绘。 */
const RelativeAgo = memo(function RelativeAgo(props: { ts: number; active?: boolean }) {
  const { ts, active = true } = props;
  const compute = useCallback((now: number) => relAgo(ts, now), [ts]);
  const nextDelay = useCallback((now: number) => nextRelAgoDelayMs(ts, now), [ts]);
  return <>{useScheduledText(compute, nextDelay, active)}</>;
});

const LiveTurnFooter = memo(function LiveTurnFooter(props: { turn: TurnEntry; active?: boolean }) {
  const { turn } = props;
  const now = useNow(props.active === false ? null : 1000);
  const waiting = turn.parts.find(
    (p) =>
      (p.kind === "approval" && !p.cancelled && p.decision === null) ||
      (p.kind === "question" && !p.cancelled && p.answer === null),
  );
  if (waiting && (waiting.kind === "approval" || waiting.kind === "question")) {
    return (
      <div className={styles.footWrap}>
        <div className={`${styles.foot} ${styles.footLive}`}>
          <span className={styles.footLiveText}>
            <Icon name="alert" size={12} />
            <span className={layout.truncate}>
              {waiting.kind === "approval" ? "等待审批" : "等待回答"} · {tick(now - waiting.ts)}
            </span>
          </span>
        </div>
      </div>
    );
  }
  if (turn.parts.at(-1)?.kind === "think") {
    return null;
  }
  const waited = turn.parts.reduce(
    (ms, p) =>
      (p.kind === "approval" || p.kind === "question") && p.resolvedAt
        ? ms + p.resolvedAt - p.ts
        : ms,
    0,
  );
  return (
    <div className={styles.footWrap}>
      <div className={`${styles.foot} ${styles.footLive}`}>
        <span className={styles.footLiveText}>
          <Icon name="spin" size={12} spin className={styles.run} />
          <span className={layout.truncate}>{tick(now - turn.ts - waited)}</span>
        </span>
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
}) {
  const { turn } = props;
  const live = turn.state === "live";
  const [stepsOpen, setStepsOpen] = useState(false);
  const [errOpen, setErrOpen] = useState(false);
  const toggleSteps = useCallback(
    (e: MouseEvent<HTMLButtonElement>) => {
      if (!stepsOpen) releaseChatStick(e.currentTarget);
      setStepsOpen((v) => !v);
    },
    [stepsOpen],
  );
  const [retrying, setRetrying] = useState(false);
  const retryingRef = useRef(false);
  const retryTokenRef = useRef(0);

  useEffect(() => {
    retryTokenRef.current += 1;
    retryingRef.current = false;
    setRetrying(false);
    setErrOpen(false);
    setStepsOpen(false);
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
  const canRetryOnline = useMesh((s) =>
    turn.state === "error" && props.isLast ? isInteractive(s) : true,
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

  if (live) {
    return <LiveTurnFooter turn={turn} active={props.active} />;
  }
  if (turn.finishedAt === null) return null;

  const fin = turn.finishedAt;
  const dur = compactDuration(turn.durationMs);
  const quiet = !props.isLast && turn.state === "done";
  const inferences = stepsOpen ? calcTurnInferences(turn) : null;
  const copy = hasCopyText ? (
    <IconButton size="sm" className={styles.footCopy} title="复制回答" onClick={onCopyReply}>
      <Icon name="copy" size={13} />
    </IconButton>
  ) : null;

  const renderSummaryFooter = (statusText?: string) => (
    <div className={styles.footWrap}>
      <div
        className={
          quiet ? `${styles.foot} ${styles.footQuiet}` : `${styles.foot} ${styles.footLatest}`
        }
        data-open={stepsOpen ? "true" : undefined}
      >
        {copy}
        <TurnMetricsInline
          turn={turn}
          modelLabel={modelText}
          relativeTime={<RelativeAgo ts={fin} active={props.active} />}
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
      <div className={styles.footWrap}>
        <div className={`${styles.foot} ${styles.footErr}`}>
          {hasPartialTiming ? (
            <TurnMetricsInline
              turn={turn}
              modelLabel={modelText}
              relativeTime={<RelativeAgo ts={fin} active={props.active} />}
              statusText="失败"
              durationText={dur}
              leadingTitle={fullTime(fin)}
              tone="error"
              stepsOpen={stepsOpen}
              onToggleSteps={toggleSteps}
            />
          ) : (
            <span className={styles.footErrTag} title={fullTime(fin)} data-turn-time="">
              <Icon name="alert" size={12} />
              <RelativeAgo ts={fin} active={props.active} />
              {` · 失败 · ${dur}`}
            </span>
          )}
          {errMsg ? (
            <button
              type="button"
              className={errOpen ? `${styles.err} ${styles.errOpen}` : styles.err}
              aria-expanded={errOpen}
              title={errMsg}
              onClick={(e) => {
                if (!errOpen) releaseChatStick(e.currentTarget);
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
              disabled={!canRetryOnline || retrying}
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
        {inferences ? <TurnInferenceTable inferences={inferences} /> : null}
        {disconnected && turn.error?.detail ? (
          <details
            className={styles.errorDetail}
            onToggle={(e) => {
              if (e.currentTarget.open) releaseChatStick(e.currentTarget);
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
