// 消息流：时间分隔、用户消息、助手回答、注记与错误；没有消息时显示空会话页。

import { memo } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { errorLine } from "../../state/errors";
import {
  clock,
  dayLabel,
  fullTime,
  modelLabel,
  sessionDir,
  tailPath,
  VENDOR_NAME,
} from "../../state/format";
import { useModels, useTimeline } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Entry, ModelInfo, Session, SwitchNoteMeta } from "../../state/types";
import { copyText, fillComposer, openLightbox, openWorkspaceFile } from "../../state/ui";
import { useNow } from "../hooks";
import { TurnView } from "./TurnView";
import styles from "./Flow.module.css";

const DIVIDER_GAP = 30 * 60_000;
const SUGGESTIONS = [
  "梳理一下这个项目的目录结构与模块职责",
  "跑一遍测试，告诉我哪些用例失败",
  "找出最近改动里潜在的回归风险",
  "为核心模块补充单元测试",
];

export function Flow(props: {
  session: Session;
  matchedKeys?: ReadonlySet<string>;
  activeMatchKey?: string | null;
}) {
  const { session } = props;
  const timeline = useTimeline(session.id);
  const models = useModels(session.provider);
  const now = useNow(60_000);
  const entries = timeline.entries;
  if (entries.length === 0) {
    return timeline.loaded ? <EmptyChat session={session} models={models} /> : null;
  }
  const last = entries.length - 1;
  return (
    <>
      {timeline.loadingMore ? (
        <div className={styles.moreWrap}>
          <span className={styles.moreHint}>
            <Icon name="spin" size={12} spin />
            正在加载更早消息…
          </span>
        </div>
      ) : null}
      {entries.map((entry, i) => {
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
              entry={entry}
              isLast={i === last}
              searching={isMatch}
            />
          </div>
        );
      })}
    </>
  );
}

const EntryView = memo(function EntryView(props: {
  sessionId: string;
  entry: Entry;
  isLast: boolean;
  searching: boolean;
}) {
  const { entry } = props;
  switch (entry.kind) {
    case "user":
      return (
        <div className={styles.user}>
          {entry.images.length > 0 ? (
            <div className={styles.atts}>
              {entry.images.map((img, i) => {
                const src = `data:${img.mime_type};base64,${img.data_base64}`;
                return (
                  <button
                    key={`${img.name}${i}`}
                    type="button"
                    className={styles.att}
                    title={img.name}
                    onClick={() => openLightbox(src)}
                  >
                    <img className={styles.attThumb} src={src} alt="" />
                    <span className={styles.attName}>{img.name}</span>
                  </button>
                );
              })}
            </div>
          ) : null}
          {entry.text ? <div className={styles.bubble}>{entry.text}</div> : null}
          <div className={styles.umeta}>
            <span title={fullTime(entry.ts)}>{clock(entry.ts)}</span>
            {entry.text ? (
              <IconButton size="sm" title="复制" onClick={() => copyText(entry.text)}>
                <Icon name="copy" size={12} />
              </IconButton>
            ) : null}
          </div>
        </div>
      );
    case "turn":
      return (
        <TurnView
          sessionId={props.sessionId}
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
  const suffix = props.switched?.resumed
    ? "（待恢复原线程）"
    : !archive && props.switched?.hasContext
      ? "（待续接对话）"
      : "";
  const label = props.switched
    ? `已切换至 ${VENDOR_NAME[props.switched.provider]} · ${modelLabel(models, props.switched.model, null, false)}${suffix}`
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
