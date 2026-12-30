// 消息流：时间分隔、用户消息、助手回答、注记与错误；没有消息时显示极简空白会话页。

import { memo, useCallback, useRef, useState, type RefObject } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button } from "../../components/controls";
import { errorLine } from "../../state/errors";
import { dayLabel, modelLabel, nextDayLabelDelayMs, tailPath, VENDOR_NAME } from "../../lib/format";
import { usePendingSends } from "../../state/pendingSends";
import { useModels } from "../../state/selectors";
import type { Entry, ProviderKind, Session, SwitchNoteMeta } from "../../state/types";
import { useScheduledText } from "../hooks";
import { UserMessage } from "./UserMessage";
import { TurnView } from "./TurnView";
import type { ChatWindowRange } from "./chatWindow";
import styles from "./Flow.module.css";

const DIVIDER_GAP = 30 * 60_000;

const TimeDivider = memo(function TimeDivider(props: { ts: number; active?: boolean }) {
  const { ts, active = true } = props;
  const compute = useCallback((now: number) => dayLabel(ts, now), [ts]);
  const nextDelay = useCallback((now: number) => nextDayLabelDelayMs(ts, now), [ts]);
  return <div className={styles.divider}>{useScheduledText(compute, nextDelay, active)}</div>;
});

interface FlowProps {
  session: Session;
  entries: Entry[];
  loaded: boolean;
  loadError?: string | null;
  onRetryLoad?: () => void;
  connected?: boolean;
  hasMore?: boolean;
  onLoadEarlier?: () => void;
  loadingMore: boolean;
  loadEarlierFailed?: boolean;
  range: ChatWindowRange;
  topSpacerRef: RefObject<HTMLDivElement | null>;
  bottomSpacerRef: RefObject<HTMLDivElement | null>;
  matchedKeys?: ReadonlySet<string>;
  activeMatchKey?: string | null;
  activeMatchPartId?: string | null;
  active?: boolean;
}

function sameFlowProps(prev: FlowProps, next: FlowProps): boolean {
  if (
    prev.entries !== next.entries ||
    prev.loaded !== next.loaded ||
    prev.loadError !== next.loadError ||
    prev.onRetryLoad !== next.onRetryLoad ||
    prev.connected !== next.connected ||
    prev.hasMore !== next.hasMore ||
    prev.onLoadEarlier !== next.onLoadEarlier ||
    prev.loadingMore !== next.loadingMore ||
    prev.loadEarlierFailed !== next.loadEarlierFailed ||
    prev.range.start !== next.range.start ||
    prev.range.end !== next.range.end ||
    prev.range.topPx !== next.range.topPx ||
    prev.range.bottomPx !== next.range.bottomPx ||
    prev.topSpacerRef !== next.topSpacerRef ||
    prev.bottomSpacerRef !== next.bottomSpacerRef ||
    prev.matchedKeys !== next.matchedKeys ||
    prev.activeMatchKey !== next.activeMatchKey ||
    prev.activeMatchPartId !== next.activeMatchPartId ||
    prev.active !== next.active
  ) {
    return false;
  }
  if (
    prev.session.id !== next.session.id ||
    prev.session.provider !== next.session.provider ||
    prev.session.parent_id !== next.session.parent_id
  ) {
    return false;
  }
  if (next.entries.length === 0) {
    return (
      prev.session.model === next.session.model &&
      prev.session.effort === next.session.effort &&
      prev.session.fast === next.session.fast &&
      prev.session.thinking === next.session.thinking &&
      prev.session.context_tier === next.session.context_tier &&
      prev.session.cwd === next.session.cwd &&
      prev.session.permission === next.session.permission
    );
  }
  return true;
}

function useToggleKeySet(): [ReadonlySet<string>, (key: string) => void] {
  const [keys, setKeys] = useState<ReadonlySet<string>>(() => new Set());
  const toggle = useCallback((key: string) => {
    setKeys((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  }, []);
  return [keys, toggle];
}

export const Flow = memo(function Flow(props: FlowProps) {
  // 按 session.id 隔离 5 个本地展开集合，避免不卸载切换会话时同 entry.key 串台。
  return <FlowBody key={props.session.id} {...props} />;
}, sameFlowProps);

function FlowBody(props: FlowProps) {
  const { session, entries, range } = props;
  // 展开态统一挂在虚拟窗口外，滚出 overscan 再回来不会丢失展开态并破坏高度缓存。
  const [openWakes, toggleWake] = useToggleKeySet();
  const [openUsers, toggleUser] = useToggleKeySet();
  const [openSteps, toggleSteps] = useToggleKeySet();
  const [openChanges, toggleChanges] = useToggleKeySet();
  const [openFooterSteps, toggleFooterSteps] = useToggleKeySet();
  const hadMoreRef = useRef(Boolean(props.hasMore));
  if (props.hasMore) hadMoreRef.current = true;
  const pendingSends = usePendingSends(session.id);
  const isChild = Boolean(session.parent_id);
  if (entries.length === 0 && pendingSends.length === 0) {
    if (props.loaded) return <EmptyChat session={session} />;
    if (props.loadError) {
      return (
        <div className={styles.loadErr} role="alert">
          <Icon name="alert" size={16} />
          <p className={styles.loadErrText}>加载会话失败：{props.loadError}</p>
          {props.onRetryLoad ? (
            <Button size="xs" onClick={props.onRetryLoad}>
              <Icon name="refresh" size={12} />
              重试
            </Button>
          ) : null}
        </div>
      );
    }
    return (
      <div className={styles.loading} role="status" aria-live="polite">
        <Icon name="spin" size={16} spin />
        <span>正在加载会话…</span>
      </div>
    );
  }
  const last = entries.length - 1;
  const visibleEntries = entries.slice(range.start, range.end + 1);
  const canLoadEarlier = props.connected !== false;
  return (
    <>
      {props.loadingMore ? (
        <div className={styles.moreWrap}>
          <span className={styles.moreHint}>
            <Icon name="spin" size={12} spin />
            加载更早消息…
          </span>
        </div>
      ) : props.loadEarlierFailed && props.onLoadEarlier ? (
        <div className={styles.moreWrap}>
          <button
            type="button"
            className={styles.moreRetry}
            disabled={!canLoadEarlier}
            onClick={props.onLoadEarlier}
          >
            <Icon name="refresh" size={12} />
            加载更早消息失败，点击重试
          </button>
        </div>
      ) : props.hasMore && props.onLoadEarlier ? (
        <div className={styles.moreWrap}>
          <button
            type="button"
            className={styles.moreBtn}
            disabled={!canLoadEarlier}
            onClick={props.onLoadEarlier}
          >
            加载更早消息
          </button>
        </div>
      ) : props.loaded && hadMoreRef.current && entries.length > 0 ? (
        <div className={styles.moreWrap} data-flow-origin="">
          <span className={styles.moreHint}>已是最初消息</span>
        </div>
      ) : null}
      {range.topPx > 0 ? <div ref={props.topSpacerRef} className={styles.virtualSpacer} /> : null}
      {visibleEntries.map((entry, offset) => {
        const i = range.start + offset;
        const prev = entries[i - 1];
        const divider = !prev || entry.ts - prev.ts >= DIVIDER_GAP;
        const consecutiveTurn = Boolean(
          entry.kind === "turn" && prev && prev.kind === "turn" && !divider,
        );
        const isMatch = Boolean(props.matchedKeys?.has(entry.key));
        const isActiveMatch = props.activeMatchKey === entry.key;
        return (
          <div
            key={entry.key}
            data-entry-key={entry.key}
            className={[
              styles.entry,
              isActiveMatch ? styles.searchActive : isMatch ? styles.searchHit : null,
            ]
              .filter(Boolean)
              .join(" ")}
          >
            {divider ? <TimeDivider ts={entry.ts} active={props.active} /> : null}
            <EntryView
              sessionId={session.id}
              sessionProvider={session.provider}
              isChild={isChild}
              entry={entry}
              isLast={i === last}
              consecutive={consecutiveTurn}
              activeSearch={isActiveMatch}
              activeSearchPartId={isActiveMatch ? (props.activeMatchPartId ?? null) : null}
              wakeOpen={openWakes.has(entry.key)}
              onToggleWake={toggleWake}
              userOpen={openUsers.has(entry.key)}
              onToggleUser={toggleUser}
              stepsOpen={openSteps.has(entry.key)}
              onToggleSteps={toggleSteps}
              changesOpen={openChanges.has(entry.key)}
              onToggleChanges={toggleChanges}
              footerStepsOpen={openFooterSteps.has(entry.key)}
              onToggleFooterSteps={toggleFooterSteps}
              active={props.active}
            />
          </div>
        );
      })}
      {range.bottomPx > 0 ? (
        <div ref={props.bottomSpacerRef} className={styles.virtualSpacer} />
      ) : null}
      {pendingSends.length > 0 && (entries.length === 0 || range.end >= last)
        ? pendingSends.map((item) => (
            <div key={`pending:${item.key}`} className={styles.entry}>
              <UserMessage entry={item} sending />
            </div>
          ))
        : null}
      {!props.loaded && props.loadError ? (
        <div className={styles.entry} role="alert">
          <button
            type="button"
            className={styles.moreRetry}
            onClick={props.onRetryLoad}
            disabled={!props.onRetryLoad}
          >
            <Icon name="refresh" size={12} />
            同步最新消息失败（{props.loadError}），点击重试
          </button>
        </div>
      ) : null}
    </>
  );
}

const EntryView = memo(function EntryView(props: {
  sessionId: string;
  sessionProvider: ProviderKind;
  isChild: boolean;
  entry: Entry;
  isLast: boolean;
  consecutive: boolean;
  activeSearch: boolean;
  activeSearchPartId: string | null;
  wakeOpen: boolean;
  onToggleWake: (key: string) => void;
  userOpen: boolean;
  onToggleUser: (key: string) => void;
  stepsOpen: boolean;
  onToggleSteps: (key: string) => void;
  changesOpen: boolean;
  onToggleChanges: (key: string) => void;
  footerStepsOpen: boolean;
  onToggleFooterSteps: (key: string) => void;
  active?: boolean;
}) {
  const { entry } = props;
  switch (entry.kind) {
    case "user":
      return (
        <UserMessage
          entry={entry}
          searching={props.activeSearch}
          wakeKey={entry.key}
          wakeOpen={props.wakeOpen}
          onToggleWake={props.onToggleWake}
          userKey={entry.key}
          userOpen={props.userOpen}
          onToggleUser={props.onToggleUser}
        />
      );
    case "turn":
      return (
        <TurnView
          sessionId={props.sessionId}
          sessionProvider={props.sessionProvider}
          isChild={props.isChild}
          turn={entry}
          isLast={props.isLast}
          consecutive={props.consecutive}
          activeSearchPartId={props.activeSearchPartId}
          active={props.active}
          stepsOpen={props.stepsOpen}
          onToggleSteps={props.onToggleSteps}
          changesOpen={props.changesOpen}
          onToggleChanges={props.onToggleChanges}
          footerStepsOpen={props.footerStepsOpen}
          onToggleFooterSteps={props.onToggleFooterSteps}
        />
      );
    case "note":
      return <NoteRow text={entry.text} switched={entry.switched} />;
    case "error":
      return <div className={styles.error}>{errorLine(entry.error)}</div>;
  }
});

function NoteRow(props: { text: string; switched?: SwitchNoteMeta }) {
  const models = useModels(props.switched?.provider);
  const label = props.switched
    ? `已切换至 ${VENDOR_NAME[props.switched.provider]} · ${modelLabel(models, props.switched.model, null, false)}`
    : props.text;
  return (
    <div className={styles.note}>
      <span className={styles.noteText}>{label}</span>
    </div>
  );
}

function EmptyChat(props: { session: Session }) {
  const { session } = props;
  const models = useModels(session.provider);
  const modelText = modelLabel(
    models,
    session.model,
    session.effort,
    session.fast,
    session.thinking,
    session.context_tier,
  );
  return (
    <div className={styles.empty}>
      <VendorMark kind={session.provider} size="hero" />
      <h2>{VENDOR_NAME[session.provider]}</h2>
      <div className={styles.emptyMeta}>
        <span title={session.cwd ?? undefined}>
          {session.cwd ? tailPath(session.cwd) : "无项目"}
        </span>
        <span aria-hidden="true" className={styles.metaDot}>
          ·
        </span>
        <span>{modelText}</span>
        <span aria-hidden="true" className={styles.metaDot}>
          ·
        </span>
        <span>{session.permission === "ask" ? "需审批" : "全自动"}</span>
      </div>
    </div>
  );
}
