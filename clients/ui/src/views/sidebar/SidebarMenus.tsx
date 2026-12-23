// 侧栏顶部的两个弹层入口：Hub 切换与全局「待处理」。

import { useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { useKeyedLock } from "../../components/asyncHooks";
import { Button, StatusDot, type DotTone } from "../../components/controls";
import { MenuItem, MenuSep, MenuTitle, Popover } from "../../components/overlays";
import { answer, decide, selectSession } from "../../state/actions";
import { reportError } from "../../state/errors";
import { relAgo, titleOf } from "../../state/format";
import { loadPending, switchHub } from "../../state/hubActions";
import { isInteractive } from "../../state/reconnectGrace";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { PendingItem } from "../../state/types";
import { openDialog } from "../../state/ui";
import { useDismiss, useNow } from "../hooks";
import { SidebarActiveCtx } from "./SessionRow";
import ibxStyles from "./SidebarMenus.module.css";
import styles from "./Sidebar.module.css";

export function HubMenu() {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const connection = useMesh((s) => s.connection);
  const reconnectGrace = useMesh((s) => s.reconnectGrace);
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
        : connection.state === "reconnecting" && reconnectGrace !== null
          ? reconnectGrace.via === "relay"
            ? "relay"
            : "online"
          : "warn";

  const statusTitle = current ? `连接状态：${meta}` : "未添加 Hub";
  const buttonLabel = current ? `切换 Hub：${hubName}，${meta}` : "切换或添加 Hub";

  return (
    <div className={styles.anchor} ref={ref}>
      <button
        type="button"
        aria-label={buttonLabel}
        aria-expanded={open}
        title={current ? `${hubName} · ${meta}` : "未添加 Hub"}
        className={open ? `${styles.host} ${styles.hostOn}` : styles.host}
        onClick={() => setOpen((v) => !v)}
      >
        <StatusDot tone={tone} title={statusTitle} />
        <span className={styles.hostName}>{current ? hubName : "未添加 Hub"}</span>
        <Icon name="updown" size={13} className={styles.hostIco} />
      </button>
      {open ? (
        <Popover placement="below-start" mobileSheet sheetTitle="切换 Hub" onDismiss={close}>
          <div className={ibxStyles.desktopOnly}>
            <MenuTitle>Hub</MenuTitle>
          </div>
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
  const hubId = useMesh((s) => s.hubId);
  const online = useMesh((s) => s.connection.state === "connected");
  const interactive = useMesh(isInteractive);
  const sessions = useMesh((s) => s.sessions);
  const pendingVersion = useMesh((s) => s.pendingVersion);
  const waitingVersion = useMemo(() => {
    const ids: string[] = [];
    for (const s of sessions) {
      if (s.status === "waiting_approval" && !s.archived) ids.push(s.id);
    }
    return ids.join(",");
  }, [sessions]);
  const hasWaiting = waitingVersion.length > 0;
  const version = `${hubId ?? ""}|${pendingVersion}|${waitingVersion}`;
  const close = useCallback(() => setOpen(false), []);
  useDismiss(ref, open, close);

  useEffect(() => {
    if (!hasWaiting) {
      setItems([]);
      setOpen(false);
      return;
    }
    if (!online) return;
    let stale = false;
    loadPending()
      .then((list) => {
        if (!stale) setItems(list);
      })
      .catch(reportError);
    return () => {
      stale = true;
    };
  }, [version, hasWaiting, online]);

  if (items.length === 0) return null;
  return (
    <div className={styles.anchor} ref={ref}>
      <button
        type="button"
        aria-expanded={open}
        className={styles.inbox}
        onClick={() => setOpen((v) => !v)}
      >
        <Icon name="inbox" size={15} className={styles.inboxIco} />
        待处理
        <span className={styles.badge}>{items.length}</span>
      </button>
      {open ? (
        <InboxPopover
          items={items}
          online={interactive}
          onDismiss={close}
          onOpen={(id) => {
            close();
            selectSession(id);
          }}
        />
      ) : null}
    </div>
  );
}

function InboxPopover(props: {
  items: PendingItem[];
  online: boolean;
  onDismiss: () => void;
  onOpen: (sessionId: string) => void;
}) {
  const sessions = useMesh((s) => s.sessions);
  const active = useContext(SidebarActiveCtx);
  const now = useNow(active ? 20_000 : null);
  const { busyKeys: busyIds, run } = useKeyedLock();

  const submitItem = (id: string, task: () => Promise<unknown>) => {
    if (!props.online) return;
    run(id, task);
  };

  const list = props.items;
  return (
    <Popover
      placement="below-start"
      mobileSheet
      sheetTitle={`待处理 · ${list.length}`}
      onDismiss={props.onDismiss}
      className={ibxStyles.ibx}
    >
      <div className={ibxStyles.desktopOnly}>
        <MenuTitle>待处理 · {list.length}</MenuTitle>
      </div>
      {list.map((item) => {
        const s = sessions.find((x) => x.id === item.sessionId);
        const parent = s?.parent_id ? sessions.find((x) => x.id === s.parent_id) : null;
        const disabled = !props.online || busyIds.has(item.id);
        return (
          <div key={item.id} className={ibxStyles.ibxItem}>
            <div className={ibxStyles.ibxHead}>
              <StatusDot tone="waiting" />
              {s ? <VendorMark kind={s.provider} /> : null}
              <span className={ibxStyles.ibxTitle}>{titleOf(s)}</span>
              <span className={ibxStyles.ibxWhen}>{relAgo(item.ts, now)}</span>
            </div>
            {parent ? <div className={ibxStyles.ibxSub}>子会话 · {titleOf(parent)}</div> : null}
            {item.kind === "approval" ? (
              <>
                <div className={ibxStyles.ibxCmd}>{item.command}</div>
                {item.reason ? <div className={ibxStyles.ibxSub}>{item.reason}</div> : null}
                <div className={ibxStyles.ibxActs}>
                  <Button
                    variant="primary"
                    size="xs"
                    disabled={disabled}
                    onClick={() =>
                      submitItem(item.id, () => decide(item.sessionId, item.id, "allow"))
                    }
                  >
                    允许
                  </Button>
                  <Button
                    size="xs"
                    disabled={disabled}
                    onClick={() =>
                      submitItem(item.id, () => decide(item.sessionId, item.id, "deny"))
                    }
                  >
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
                      disabled={disabled}
                      className={ibxStyles.ibxOpt}
                      onClick={() =>
                        submitItem(item.id, () => answer(item.sessionId, item.id, o.label))
                      }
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
