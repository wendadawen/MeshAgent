// 会话信息弹层：用量、运行参数、子会话编组（或子会话的来源）。

import type { ReactNode } from "react";
import { Icon } from "../../components/Icon";
import { Button, ProgressBar } from "../../components/controls";
import { MenuSep } from "../../components/overlays";
import { selectSession } from "../../state/actions";
import {
  fullTime,
  modelLabel,
  modelParams,
  relAgo,
  sessionDir,
  tailPath,
  titleOf,
  tokens,
  VENDOR_NAME,
} from "../../state/format";
import { useModels, useSession, useTimeline } from "../../state/selectors";
import type { Session } from "../../state/types";
import { copyText, openDialog } from "../../state/ui";
import { useNow } from "../hooks";
import { contextPercent, contextText } from "./TopBar";
import styles from "./TopBar.module.css";

function Row(props: { label: string; children: ReactNode; title?: string }) {
  return (
    <div className={styles.ur}>
      <span>{props.label}</span>
      <b title={props.title}>{props.children}</b>
    </div>
  );
}

export function SessionInfo(props: { session: Session }) {
  const { session } = props;
  const models = useModels(session.provider);
  const timeline = useTimeline(session.id);
  const parent = useSession(session.parent_id);
  const now = useNow(20_000);
  const turns = timeline.entries.filter((e) => e.kind === "turn" && e.finishedAt !== null);
  const hasUsage = turns.some((e) => e.kind === "turn" && e.usage !== null);
  const sum = (pick: "input_tokens" | "output_tokens") =>
    turns.reduce((n, e) => n + (e.kind === "turn" ? (e.usage?.[pick] ?? 0) : 0), 0);
  const dir = sessionDir(session);
  const pct = contextPercent(session);

  return (
    <>
      <div className={styles.uh}>用量</div>
      <Row label="上下文">{contextText(session)}</Row>
      {pct === null ? null : (
        <div className={styles.meter}>
          <ProgressBar percent={pct} variant="meter" warnAt={75} />
        </div>
      )}
      <Row label="tokens">
        {hasUsage
          ? `${tokens(sum("input_tokens"))} 输入 · ${tokens(sum("output_tokens"))} 输出`
          : "—"}
      </Row>
      <Row label="费用">—</Row>
      <Row label="回合" title={fullTime(session.created_at)}>
        {turns.length} 轮 · 创建于 {relAgo(session.created_at, now)}
      </Row>
      <MenuSep />
      <div className={styles.uh}>运行</div>
      <Row label="账号">{VENDOR_NAME[session.provider]} · 本机登录</Row>
      <Row label="模型">
        {modelLabel(models, session.model, session.effort, session.fast, session.thinking)}
      </Row>
      <Row label="参数">
        <span className={styles.mono}>
          {modelParams(session.model, session.effort, session.fast, session.thinking)}
        </span>
      </Row>
      <Row label="代理">直连</Row>
      <div className={styles.ur}>
        <span>目录</span>
        <button
          type="button"
          className={styles.upath}
          title={dir}
          onClick={() => copyText(dir, "已复制路径")}
        >
          <span>{tailPath(dir)}</span>
          <Icon name="copy" size={12} />
        </button>
      </div>
      <MenuSep />
      {parent ? (
        <>
          <div className={styles.uh}>来源</div>
          <div className={styles.ur}>
            <span>父会话</span>
            <button type="button" className={styles.upath} onClick={() => selectSession(parent.id)}>
              <span>{titleOf(parent)}</span>
              <Icon name="chevR" size={12} />
            </button>
          </div>
        </>
      ) : (
        <>
          <div className={styles.uh}>
            子会话编组
            <Button size="xs" onClick={() => openDialog({ kind: "roster", sessionId: session.id })}>
              配置
            </Button>
          </div>
          <div className={styles.unote}>未配置，不会拉起子会话</div>
        </>
      )}
    </>
  );
}
