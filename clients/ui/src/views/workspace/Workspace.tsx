// 右侧工作区（每个会话独立）：文件、提交图、后台、终端与网页标签；后端第 5 期上线前显示空状态。

import { useCallback, useRef, useState, type ReactNode } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { MenuItem, Popover } from "../../components/overlays";
import { useActiveSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { PanelState, PanelTabItem, Session } from "../../state/types";
import {
  addTab,
  closeTab,
  DEFAULT_PANEL,
  selectTab,
  setNarrowView,
  togglePanel,
} from "../../state/ui";
import { useDismiss } from "../hooks";
import styles from "./Workspace.module.css";

export function Workspace(props: { narrow: boolean }) {
  const session = useActiveSession();
  const panel = useMesh((s) => (session ? s.panels[session.id] : undefined)) ?? DEFAULT_PANEL;
  if (!session) return null;
  return <Panel session={session} panel={panel} narrow={props.narrow} />;
}

function Panel(props: { session: Session; panel: PanelState; narrow: boolean }) {
  const { session, panel } = props;
  const [adding, setAdding] = useState(false);
  const addRef = useRef<HTMLDivElement>(null);
  const closeAdd = useCallback(() => setAdding(false), []);
  useDismiss(addRef, adding, closeAdd);
  const fixed: [string, string][] = [
    ["files", "文件"],
    ...(session.cwd ? [["git", "提交图"] as [string, string]] : []),
    ["bg", "后台"],
  ];
  const tab = panel.tab === "git" && !session.cwd ? "files" : panel.tab;
  const dynamic = panel.tabs.find((t) => t.id === tab);

  return (
    <div className={styles.panel}>
      <div className={styles.tabBar}>
        <div className={styles.tabs}>
          {props.narrow ? (
            <IconButton title="返回" onClick={() => setNarrowView("chat")}>
              <Icon name="back" size={15} />
            </IconButton>
          ) : null}
          {fixed.map(([id, label]) => (
            <button
              key={id}
              type="button"
              className={tab === id ? `${styles.tab} ${styles.tabOn}` : styles.tab}
              onClick={() => selectTab(session.id, id)}
            >
              {label}
            </button>
          ))}
          {panel.tabs.map((t) => (
            <div key={t.id} className={tab === t.id ? `${styles.tab} ${styles.tabOn}` : styles.tab}>
              <button
                type="button"
                className={styles.tabBtn}
                onClick={() => selectTab(session.id, t.id)}
              >
                <Icon name={t.type === "term" ? "terminal" : "globe"} size={14} />
                {t.title}
              </button>
              <button
                type="button"
                className={styles.tabClose}
                aria-label={`关闭 ${t.title}`}
                onClick={() => closeTab(session.id, t.id)}
              >
                <Icon name="x" size={11} />
              </button>
            </div>
          ))}
          <div className={styles.anchor} ref={addRef}>
            <IconButton title="新建标签" onClick={() => setAdding((v) => !v)}>
              <Icon name="plus" size={15} />
            </IconButton>
            {adding ? (
              <Popover placement="below-end">
                <MenuItem
                  icon="terminal"
                  label="终端"
                  onClick={() => {
                    closeAdd();
                    addTab(session.id, "term");
                  }}
                />
                <MenuItem
                  icon="globe"
                  label="新标签页"
                  onClick={() => {
                    closeAdd();
                    addTab(session.id, "web");
                  }}
                />
              </Popover>
            ) : null}
          </div>
        </div>
        {props.narrow ? null : (
          <IconButton title="收起工作区" active onClick={() => togglePanel(session.id, false)}>
            <Icon name="panelR" />
          </IconButton>
        )}
      </div>
      <div className={styles.body}>
        {dynamic ? <DynamicTab tab={dynamic} /> : <FixedTab tab={tab} session={session} />}
      </div>
    </div>
  );
}

function Soon(props: {
  icon: "file" | "branch" | "cpu" | "terminal" | "globe";
  children: ReactNode;
}) {
  return (
    <div className={styles.soon}>
      <Icon name={props.icon} size={28} />
      <span>{props.children}</span>
    </div>
  );
}

function FixedTab(props: { tab: string; session: Session }) {
  if (props.tab === "git") {
    return (
      <>
        <div className={styles.ghead}>
          <span className={styles.branch}>
            <Icon name="branch" size={13} />
            {props.session.worktree_branch ?? "—"}
          </span>
        </div>
        <Soon icon="branch">提交图将在第 5 期上线</Soon>
      </>
    );
  }
  if (props.tab === "bg") return <Soon icon="cpu">后台进程管理将在第 5 期上线</Soon>;
  return (
    <div className={styles.pad}>
      <label className={styles.search}>
        <Icon name="search" size={13} />
        <input placeholder="搜索文件" autoComplete="off" disabled />
      </label>
      <Soon icon="file">文件浏览将在第 5 期上线</Soon>
    </div>
  );
}

function DynamicTab(props: { tab: PanelTabItem }) {
  if (props.tab.type === "term") return <Soon icon="terminal">终端将在第 5 期上线</Soon>;
  return (
    <>
      <div className={styles.wbar}>
        <IconButton title="后退" disabled>
          <Icon name="back" size={15} />
        </IconButton>
        <IconButton title="刷新" disabled>
          <Icon name="refresh" size={15} />
        </IconButton>
        <label className={styles.url}>
          <Icon name="globe" size={13} />
          <input placeholder="输入网址" autoComplete="off" disabled />
        </label>
      </div>
      <Soon icon="globe">
        网页标签将在第 5 期上线，届时显示 Agent 通过浏览器 MCP 操作的实时画面
      </Soon>
    </>
  );
}
