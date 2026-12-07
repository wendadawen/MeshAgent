// 右侧工作区（每个会话独立）：文件、Git、进程树观测、远端终端与宿主机真实浏览器实况。

import { useCallback, useRef, useState } from "react";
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
import { closeTerminal } from "../../state/workspace";
import { useDismiss } from "../hooks";
import { FilesTab } from "./FilesTab";
import { GitTab } from "./GitTab";
import { ProcessesTab } from "./ProcessesTab";
import { TerminalTab } from "./TerminalTab";
import { WebTab } from "./WebTab";
import styles from "./Workspace.module.css";

export function Workspace(props: { narrow: boolean }) {
  const session = useActiveSession();
  const panel = useMesh((s) => (session ? s.panels[session.id] : undefined)) ?? DEFAULT_PANEL;
  const visible = useMesh((s) =>
    props.narrow ? s.narrowView === "panel" : s.mode === "chat" && panel.open,
  );
  if (!session || !visible) return null;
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
    ...(session.cwd ? [["git", "Git"] as [string, string]] : []),
    ["proc", "进程"],
  ];
  const tab =
    panel.tab === "bg" ? "proc" : panel.tab === "git" && !session.cwd ? "files" : panel.tab;
  const dynamic = panel.tabs.find((t) => t.id === tab);

  const handleCloseTab = (item: PanelTabItem) => {
    if (item.type === "term" && item.terminalId) {
      void closeTerminal(item.terminalId).catch(() => undefined);
    }
    closeTab(session.id, item.id);
  };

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
                onClick={() => handleCloseTab(t)}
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
                  label="网页"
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
        {dynamic ? (
          dynamic.type === "term" ? (
            <TerminalTab
              key={`${session.id}:${dynamic.id}`}
              session={session}
              tab={dynamic}
              siblingTabs={panel.tabs}
            />
          ) : (
            <WebTab key={`${session.id}:${dynamic.id}`} session={session} />
          )
        ) : tab === "git" ? (
          <GitTab key={session.id} session={session} />
        ) : tab === "proc" ? (
          <ProcessesTab key={session.id} session={session} />
        ) : (
          <FilesTab key={session.id} session={session} />
        )}
      </div>
    </div>
  );
}
