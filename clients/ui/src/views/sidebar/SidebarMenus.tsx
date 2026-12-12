// 侧栏顶部的两个弹层入口：Hub 切换与全局「待处理」。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, StatusDot, type DotTone } from "../../components/controls";
import { MenuItem, MenuSep, MenuTitle, Popover } from "../../components/overlays";
import { answer, decide, selectSession } from "../../state/actions";
import { reportError } from "../../state/errors";
import { relAgo, titleOf } from "../../state/format";
import { loadPending, switchHub } from "../../state/hubActions";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { PendingItem } from "../../state/types";
import { openDialog } from "../../state/ui";
import { useDismiss, useNow } from "../hooks";
import ibxStyles from "./SidebarMenus.module.css";
import styles from "./Sidebar.module.css";

export function HubMenu() {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const connection = useMesh((s) => s.connection);
  const hubs = useMesh((s) => s.hubs);
  const hubName = useMesh((s) => s.hubName);
  const { current, localStopped, meta } = useHubStatus();
  const close = useCallback(() => setOpen(false), []);
  useDismiss(ref, open, close);

  const tone: DotTone =
    connection.state === "connected"
      ? connection.via === "relay"
        ? "relay"
        : "online"
      : localStopped || connection.state === "disconnected"
        ? "offline"
        : "warn";

  return (
    <div className={styles.anchor} ref={ref}>
      <button
        type="button"
        className={open ? `${styles.host} ${styles.hostOn}` : styles.host}
        onClick={() => setOpen((v) => !v)}
      >
        <StatusDot tone={tone} />
        <span className={styles.hostName}>{current ? hubName : "未添加 Hub"}</span>
        <Icon name="updown" size={13} className={styles.hostIco} />
      </button>
      {open ? (
        <Popover placement="below-start">
          <MenuTitle>Hub</MenuTitle>
          {hubs.map((hub) =>
            hub.hubId === current?.hubId ? (
              <MenuItem
                key={hub.hubId}
                icon="monitor"
                label={hubName}
                meta={meta}
                checked
                onClick={close}
              />
            ) : (
              <MenuItem
                key={hub.hubId}
                icon="monitor"
                label={hub.name}
                meta={hub.relayUrl ? "支持中继" : "切换"}
                onClick={() => {
                  close();
                  void switchHub(hub.hubId);
                }}
              />
            ),
          )}
          {hubs.length > 0 ? <MenuSep /> : null}
          <MenuItem
            icon="plus"
            label="添加 Hub"
            onClick={() => {
              close();
              openDialog({ kind: "addHub" });
            }}
          />
        </Popover>
      ) : null}
    </div>
  );
}

export function InboxMenu() {
  const [open, setOpen] = useState(false);
  const [items, setItems] = useState<PendingItem[]>([]);
  const ref = useRef<HTMLDivElement>(null);
  const sessions = useMesh((s) => s.sessions);
  const pendingVersion = useMesh((s) => s.pendingVersion);
  const waiting = sessions.filter((s) => s.status === "waiting_approval" && !s.archived);
  const version = `${pendingVersion}|${waiting.map((s) => `${s.id}:${s.updated_at}`).join("|")}`;
  const close = useCallback(() => setOpen(false), []);
  useDismiss(ref, open, close);

  useEffect(() => {
    if (waiting.length === 0) {
      setItems([]);
      setOpen(false);
      return;
    }
    let stale = false;
    loadPending()
      .then((list) => {
        if (!stale) setItems(list);
      })
      .catch(reportError);
    return () => {
      stale = true;
    };
  }, [version, waiting.length]);

  if (items.length === 0) return null;
  return (
    <div className={styles.anchor} ref={ref}>
      <button
        type="button"
        className={open ? `${styles.inbox} ${styles.inboxOn}` : styles.inbox}
        onClick={() => setOpen((v) => !v)}
      >
        <Icon name="inbox" size={15} className={styles.inboxIco} />
        待处理
        <span className={styles.badge}>{items.length}</span>
      </button>
      {open ? (
        <InboxPopover
          items={items}
          onOpen={(id) => {
            close();
            selectSession(id);
          }}
        />
      ) : null}
    </div>
  );
}

function InboxPopover(props: { items: PendingItem[]; onOpen: (sessionId: string) => void }) {
  const sessions = useMesh((s) => s.sessions);
  const now = useNow(20_000);
  const list = props.items;
  return (
    <Popover placement="below-start" className={ibxStyles.ibx}>
      <MenuTitle>待处理 · {list.length}</MenuTitle>
      {list.length === 0 ? <div className={ibxStyles.ibxEmpty}>没有待处理</div> : null}
      {list.map((item) => {
        const s = sessions.find((x) => x.id === item.sessionId);
        const parent = s?.parent_id ? sessions.find((x) => x.id === s.parent_id) : null;
        return (
          <div key={item.id} className={ibxStyles.ibxItem}>
            <div className={ibxStyles.ibxHead}>
              <StatusDot tone="waiting" />
              {s ? <VendorMark kind={s.provider} /> : null}
              <span className={ibxStyles.ibxTitle}>{titleOf(s)}</span>
              <span className={ibxStyles.ibxWhen}>{relAgo(item.ts, now)}</span>
            </div>
            {parent ? <div className={ibxStyles.ibxSub}>子会话 · {titleOf(parent)}</div> : null}
            {item.kind === "history" ? (
              <div className={ibxStyles.ibxActs}>
                单次查阅会话记录
                <span className={styles.spacer} />
                <Button size="xs" onClick={() => props.onOpen(item.sessionId)}>
                  查看请求
                </Button>
              </div>
            ) : item.kind === "approval" ? (
              <>
                <div className={ibxStyles.ibxCmd}>{item.command}</div>
                {item.reason ? <div className={ibxStyles.ibxSub}>{item.reason}</div> : null}
                <div className={ibxStyles.ibxActs}>
                  <Button
                    variant="primary"
                    size="xs"
                    onClick={() => void decide(item.sessionId, item.id, "allow")}
                  >
                    允许
                  </Button>
                  <Button size="xs" onClick={() => void decide(item.sessionId, item.id, "deny")}>
                    拒绝
                  </Button>
                  <span className={styles.spacer} />
                  <Button size="xs" onClick={() => props.onOpen(item.sessionId)}>
                    查看
                  </Button>
                </div>
              </>
            ) : (
              <>
                <div className={ibxStyles.ibxQ}>{item.prompt}</div>
                <div className={ibxStyles.ibxOpts}>
                  {item.options.map((o) => (
                    <Button
                      key={o.id}
                      size="xs"
                      className={ibxStyles.ibxOpt}
                      onClick={() => void answer(item.sessionId, item.id, o.label)}
                    >
                      {o.label}
                    </Button>
                  ))}
                </div>
                <div className={ibxStyles.ibxActs}>
                  <span className={styles.spacer} />
                  <Button size="xs" onClick={() => props.onOpen(item.sessionId)}>
                    查看
                  </Button>
                </div>
              </>
            )}
          </div>
        );
      })}
    </Popover>
  );
}
