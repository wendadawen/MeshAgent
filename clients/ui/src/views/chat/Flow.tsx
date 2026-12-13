// 消息流：时间分隔、用户消息、助手回答、注记与错误；没有消息时显示空会话页。

import { memo, type RefObject } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button } from "../../components/controls";
import { errorLine } from "../../state/errors";
import { dayLabel, modelLabel, sessionDir, tailPath, VENDOR_NAME } from "../../state/format";
import { useModels, useTimeline } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Entry, ModelInfo, ProviderKind, Session, SwitchNoteMeta } from "../../state/types";
import { fillComposer, openWorkspaceFile } from "../../state/ui";
import { useNow } from "../hooks";
import { UserMessage } from "./UserMessage";
import { TurnView } from "./TurnView";
import type { ScrollNotificationTarget } from "./useChatScroll";
import { useChatWindow } from "./useChatWindow";
import styles from "./Flow.module.css";

const DIVIDER_GAP = 30 * 60_000;
const SUGGESTIONS = [
  "梳理项目目录结构与模块职责",
  "运行测试并定位失败用例",
  "检查最近改动的回归风险",
  "为核心模块补充单元测试",
];

export const Flow = memo(function Flow(props: {
  session: Session;
  scrollRef?: RefObject<HTMLDivElement | null>;
  flowRef?: RefObject<HTMLDivElement | null>;
  matchedKeys?: ReadonlySet<string>;
  activeMatchKey?: string | null;
  notificationTarget?: ScrollNotificationTarget | null;
  onUnstick?: () => void;
}) {
  const { session } = props;
  const timeline = useTimeline(session.id);
  const models = useModels(session.provider);
  const now = useNow(60_000);
  const entries = timeline.entries;
  const isChild = Boolean(session.parent_id);
  const { range, topSpacerRef, bottomSpacerRef } = useChatWindow({
    sessionId: session.id,
    entries,
    scrollRef: props.scrollRef,
    flowRef: props.flowRef,
    activeMatchKey: props.activeMatchKey,
    notificationTarget: props.notificationTarget,
    onUnstick: props.onUnstick,
  });
  if (entries.length === 0) {
    return timeline.loaded ? <EmptyChat session={session} models={models} /> : null;
  }
  const last = entries.length - 1;
  const visibleEntries = entries.slice(range.start, range.end + 1);
  return (
    <>
      {timeline.loadingMore ? (
        <div className={styles.moreWrap}>
          <span className={styles.moreHint}>
            <Icon name="spin" size={12} spin />
            加载更早消息…
          </span>
        </div>
      ) : null}
      {range.topPx > 0 ? <div ref={topSpacerRef} className={styles.virtualSpacer} /> : null}
      {visibleEntries.map((entry, offset) => {
        const i = range.start + offset;
        const prev = entries[i - 1];
        const divider = !prev || entry.ts - prev.ts >= DIVIDER_GAP;
        const isMatch = Boolean(props.matchedKeys?.has(entry.key));
        const isActiveMatch = props.activeMatchKey === entry.key;
        return (
          <div
            key={entry.key}
            data-entry-key={entry.key}
            className={isActiveMatch ? styles.searchActive : isMatch ? styles.searchHit : undefined}
          >
            {divider ? <div className={styles.divider}>{dayLabel(entry.ts, now)}</div> : null}
            <EntryView
              sessionId={session.id}
              sessionProvider={session.provider}
              isChild={isChild}
              entry={entry}
              isLast={i === last}
              searching={isMatch}
            />
          </div>
        );
      })}
      {range.bottomPx > 0 ? <div ref={bottomSpacerRef} className={styles.virtualSpacer} /> : null}
    </>
  );
});

const EntryView = memo(function EntryView(props: {
  sessionId: string;
  sessionProvider: ProviderKind;
  isChild: boolean;
  entry: Entry;
  isLast: boolean;
  searching: boolean;
}) {
  const { entry } = props;
  switch (entry.kind) {
    case "user":
      return <UserMessage entry={entry} />;
    case "turn":
      return (
        <TurnView
          sessionId={props.sessionId}
          sessionProvider={props.sessionProvider}
          isChild={props.isChild}
          turn={entry}
          isLast={props.isLast}
          searching={props.searching}
        />
      );
    case "note":
      return <NoteRow sessionId={props.sessionId} text={entry.text} switched={entry.switched} />;
    case "error":
      return <div className={styles.error}>{errorLine(entry.error)}</div>;
  }
});

function NoteRow(props: { sessionId: string; text: string; switched?: SwitchNoteMeta }) {
  const models = useModels(props.switched?.provider);
  const archive = props.switched?.handoffPath;
  const label = props.switched
    ? `已切换至 ${VENDOR_NAME[props.switched.provider]} · ${modelLabel(models, props.switched.model, null, false)}`
    : props.text;
  return (
    <div className={styles.note}>
      <span className={styles.noteText}>{label}</span>
      {archive ? (
        <Button size="xs" onClick={() => openWorkspaceFile(props.sessionId, archive)}>
          查看交接归档
        </Button>
      ) : null}
    </div>
  );
}

function EmptyChat(props: { session: Session; models: ModelInfo[] }) {
  const { session } = props;
  const dataDir = useMesh((s) =>
    s.connection.state === "connected" ? s.connection.server.data_dir : null,
  );
  const dir = sessionDir(session, dataDir);
  return (
    <div className={styles.empty}>
      <VendorMark kind={session.provider} size="hero" />
      <h2>{VENDOR_NAME[session.provider]}</h2>
      <div className={styles.emptyMeta}>
        <span title={dir}>{tailPath(dir)}</span>
        <span>
          {modelLabel(props.models, session.model, session.effort, session.fast, session.thinking)}
        </span>
        <span>{session.permission === "ask" ? "需审批" : "全自动"}</span>
      </div>
      <div className={styles.sugg}>
        {SUGGESTIONS.map((text) => (
          <button key={text} type="button" onClick={() => fillComposer(session.id, text)}>
            {text}
          </button>
        ))}
      </div>
    </div>
  );
}
