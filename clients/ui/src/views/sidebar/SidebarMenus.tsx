// 侧栏顶部的两个弹层入口：Hub 切换与全局「待处理」。

import { useCallback, useContext, useEffect, useId, useMemo, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { useKeyedLock } from "../../components/asyncHooks";
import { Button, StatusDot } from "../../components/controls";
import { MenuItem, MenuSep, MenuTitle, Popover, useNarrowSheet } from "../../components/overlays";
import { answer, decide, selectSession } from "../../state/actions";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { reportError } from "../../state/errors";
import { relAgo, titleOf } from "../../lib/format";
import { loadPending, switchHub } from "../../state/hubActions";
import { isInteractive } from "../../state/reconnectGrace";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { PendingItem } from "../../state/types";
import { openDialog } from "../../state/ui";
import { useDismiss, useHubActionLock, useNow } from "../hooks";
import { safeBidiText } from "../../lib/format";
import { SidebarActiveCtx } from "./SessionRow";
import layout from "../../components/layout.module.css";
import styles from "./SidebarMenus.module.css";

function handleMenuKeyNav(e: globalThis.KeyboardEvent) {
  if (e.key !== "ArrowDown" && e.key !== "ArrowUp" && e.key !== "Home" && e.key !== "End") return;
  const root = e.currentTarget;
  if (!(root instanceof HTMLElement)) return;
  const items = Array.from(
    root.querySelectorAll<HTMLButtonElement>(
      '[role="menuitem"]:not(:disabled), [role="menuitemcheckbox"]:not(:disabled)',
    ),
  );
  if (items.length === 0) return;
  e.preventDefault();
  const idx = items.indexOf(document.activeElement as HTMLButtonElement);
  let nextIdx = 0;
  if (e.key === "ArrowDown") nextIdx = idx < 0 ? 0 : (idx + 1) % items.length;
  else if (e.key === "ArrowUp")
    nextIdx = idx < 0 ? items.length - 1 : (idx - 1 + items.length) % items.length;
  else if (e.key === "End") nextIdx = items.length - 1;
  items[nextIdx]?.focus({ preventScroll: true });
}

export function HubMenu() {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const btnRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const prevOpenRef = useRef(false);
  const menuId = useId();
  const switchLock = useHubActionLock<"switch">(reportError);
  const hubs = useMesh((s) => s.hubs);
  const hubName = useMesh((s) => s.hubName);
  const { current, meta, tone } = useHubStatus();
  const close = useCallback(() => setOpen(false), []);
  useDismiss(ref, open, close, popRef);

  // Popover 初始聚焦外层容器，必须在容器本身监听方向键导航（V50-004 / S2-102）。
  useEffect(() => {
    if (!open) return;
    const pop = popRef.current;
    if (!pop) return;
    pop.addEventListener("keydown", handleMenuKeyNav);
    return () => pop.removeEventListener("keydown", handleMenuKeyNav);
  }, [open]);

  useEffect(() => {
    const wasOpen = prevOpenRef.current;
    prevOpenRef.current = open;
    if (wasOpen && !open) {
      const active = document.activeElement;
      if (!active || active === document.body) {
        btnRef.current?.focus({ preventScroll: true });
      }
    }
  }, [open]);

  const safeHubName = safeBidiText(hubName);
  const statusTitle = current ? `连接状态：${meta}` : "未添加 Hub";
  const buttonLabel = current ? `切换 Hub：${safeHubName}，${meta}` : "切换或添加 Hub";

  return (
    <div className={styles.anchor} ref={ref}>
      <button
        ref={btnRef}
        type="button"
        aria-label={buttonLabel}
        aria-expanded={open}
        aria-haspopup="menu"
        aria-controls={open ? menuId : undefined}
        title={current ? `${safeHubName} · ${meta}` : "未添加 Hub"}
        className={open ? `${styles.host} ${styles.hostOn}` : styles.host}
        onClick={() => setOpen((v) => !v)}
      >
        <StatusDot tone={tone} title={statusTitle} />
        <span className={styles.hostName}>
          <bdi>{current ? safeHubName : "未添加 Hub"}</bdi>
        </span>
        <Icon name="updown" size={13} className={styles.hostIco} />
      </button>
      {open ? (
        <Popover
          placement="below-start"
          mobileSheet
          sheetTitle="切换 Hub"
          contentRef={popRef}
          onDismiss={close}
          className={styles.hubPop}
        >
          <div id={menuId} role="menu" aria-label="切换 Hub">
            <div className={styles.desktopOnly}>
              <MenuTitle>Hub</MenuTitle>
            </div>
            {hubs.map((hub) =>
              hub.hubId === current?.hubId ? (
                <MenuItem
                  key={hub.hubId}
                  icon="monitor"
                  label={safeHubName}
                  meta={meta}
                  checked
                  onClick={close}
                />
              ) : (
                <MenuItem
                  key={hub.hubId}
                  icon="monitor"
                  disabled={switchLock.busy}
                  label={safeBidiText(hub.name)}
                  meta={hub.relayUrl ? "中继" : undefined}
                  onClick={() => {
                    if (switchLock.busyKeyRef.current !== null) return;
                    close();
                    void switchLock.run("switch", () => switchHub(hub.hubId), undefined, {
                      guardEpoch: false,
                    });
                  }}
                />
              ),
            )}
            {hubs.length > 0 ? <MenuSep /> : null}
            <MenuItem
              icon="plus"
              label="添加 Hub"
              onClick={() => {
                // 先将焦点还给触发按钮，确保 Dialog 的焦点陷阱记录到持久节点并在 Esc 后正确归还焦点。
                btnRef.current?.focus({ preventScroll: true });
                close();
                openDialog({ kind: "addHub" });
              }}
            />
          </div>
        </Popover>
      ) : null}
    </div>
  );
}

const PENDING_DEBOUNCE_MS = 150;

export function InboxMenu() {
  const [open, setOpen] = useState(false);
  const [items, setItems] = useState<PendingItem[]>([]);
  const ref = useRef<HTMLDivElement>(null);
  const lastTriggerRef = useRef<{
    hubId: string | null;
    online: boolean;
    waitingVersion: string;
  } | null>(null);
  const inboxId = useId();
  const hubId = useMesh((s) => s.hubId);
  const online = useMesh((s) => s.connection.state === "connected");
  const interactive = useMesh(isInteractive);
  const sessions = useMesh((s) => s.sessions);
  const pendingVersion = useMesh((s) => s.pendingVersion);
  const waitingVersion = useMemo(() => {
    const parts: string[] = [];
    for (const s of sessions) {
      if (!s.archived && (s.status === "waiting_approval" || Boolean(s.pending_summary))) {
        parts.push(`${s.id}:${s.status}:${s.pending_summary ?? ""}`);
      }
    }
    return parts.join("\x1e");
  }, [sessions]);
  const version = `${hubId ?? ""}|${pendingVersion}|${waitingVersion}`;
  const close = useCallback(() => setOpen(false), []);
  useDismiss(ref, open, close);

  // 切换 Hub 时立即清空旧 Hub 的待处理条目与展开态，杜绝跨 Hub 残影。
  useEffect(() => {
    setItems([]);
    setOpen(false);
  }, [hubId]);

  useEffect(() => {
    if (!hubId) {
      lastTriggerRef.current = null;
      setItems([]);
      setOpen(false);
      return;
    }
    if (!online) {
      lastTriggerRef.current = { hubId, online: false, waitingVersion };
      return;
    }
    const prev = lastTriggerRef.current;
    const immediate =
      !prev || prev.hubId !== hubId || !prev.online || prev.waitingVersion !== waitingVersion;
    lastTriggerRef.current = { hubId, online, waitingVersion };
    const epoch = currentHubEpoch();
    let stale = false;
    const runFetch = () => {
      loadPending()
        .then((list) => {
          if (!stale && isHubEpoch(epoch)) {
            setItems(list);
            if (list.length === 0) setOpen(false);
          }
        })
        .catch((err) => {
          if (!stale && isHubEpoch(epoch)) reportError(err);
        });
    };
    if (immediate) {
      runFetch();
      return () => {
        stale = true;
      };
    }
    // 仅由高频 pendingVersion 变化触发时防抖合并，避免密集回合完成引发服务端扫盘风暴。
    const timer = window.setTimeout(runFetch, PENDING_DEBOUNCE_MS);
    return () => {
      stale = true;
      window.clearTimeout(timer);
    };
  }, [hubId, version, online, waitingVersion]);

  useEffect(() => {
    if (items.length === 0 && open) setOpen(false);
  }, [items.length, open]);

  if (items.length === 0) return null;
  return (
    <div className={styles.anchor} ref={ref}>
      <button
        type="button"
        aria-expanded={open}
        aria-haspopup="dialog"
        aria-controls={open ? inboxId : undefined}
        className={styles.inbox}
        onClick={() => setOpen((v) => !v)}
      >
        <Icon name="inbox" size={15} className={styles.inboxIco} />
        待处理
        <span className={styles.badge}>{items.length}</span>
      </button>
      {open ? (
        <InboxPopover
          key={hubId ?? "none"}
          id={inboxId}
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

const pendingKey = (item: PendingItem) => `${item.sessionId}:${item.id}`;

function InboxPopover(props: {
  id: string;
  items: PendingItem[];
  online: boolean;
  onDismiss: () => void;
  onOpen: (sessionId: string) => void;
}) {
  const sessions = useMesh((s) => s.sessions);
  const active = useContext(SidebarActiveCtx);
  const asSheet = useNarrowSheet(true);
  const now = useNow(active ? 20_000 : null);
  const { busyKeys: busyIds, run } = useKeyedLock(reportError);
  const [optimisticResolved, setOptimisticResolved] = useState<ReadonlySet<string>>(
    () => new Set(),
  );

  // 刷新回包中已消失的条目从乐观集合移除，避免集合无限增长。
  useEffect(() => {
    const present = new Set(props.items.map(pendingKey));
    setOptimisticResolved((prev) => {
      if (prev.size === 0) return prev;
      let changed = false;
      const next = new Set<string>();
      for (const k of prev) {
        if (present.has(k)) next.add(k);
        else changed = true;
      }
      return changed ? next : prev;
    });
  }, [props.items]);

  const submitItem = (key: string, task: () => Promise<boolean>) => {
    if (!props.online || optimisticResolved.has(key)) return;
    const epoch = currentHubEpoch();
    run(key, async () => {
      const ok = await task();
      if (ok && isHubEpoch(epoch)) {
        setOptimisticResolved((prev) => {
          if (prev.has(key)) return prev;
          const next = new Set(prev);
          next.add(key);
          return next;
        });
      }
    });
  };

  const list = props.items;
  return (
    <Popover
      placement="below-start"
      mobileSheet
      sheetTitle={`待处理 · ${list.length}`}
      onDismiss={props.onDismiss}
      className={styles.ibx}
    >
      <div
        id={props.id}
        role={asSheet ? undefined : "dialog"}
        aria-label={asSheet ? undefined : `待处理 · ${list.length}`}
      >
        <div className={styles.desktopOnly}>
          <MenuTitle>待处理 · {list.length}</MenuTitle>
        </div>
        {list.map((item) => {
          const itemKey = pendingKey(item);
          const s = sessions.find((x) => x.id === item.sessionId);
          const parent = s?.parent_id ? sessions.find((x) => x.id === s.parent_id) : null;
          const resolved = optimisticResolved.has(itemKey);
          const disabled = !props.online || busyIds.has(itemKey) || resolved;
          return (
            <div key={itemKey} className={styles.ibxItem}>
              <div className={styles.ibxHead}>
                <StatusDot tone="waiting" />
                {s ? <VendorMark kind={s.provider} /> : null}
                <span className={layout.truncateFlex}>
                  <bdi>{safeBidiText(titleOf(s))}</bdi>
                </span>
                <span className={styles.ibxWhen}>{relAgo(item.ts, now)}</span>
              </div>
              {parent ? (
                <div className={styles.ibxSub}>
                  子会话 · <bdi>{safeBidiText(titleOf(parent))}</bdi>
                </div>
              ) : null}
              {item.kind === "approval" ? (
                <>
                  <div className={styles.ibxCmd}>
                    <bdi>{safeBidiText(item.command)}</bdi>
                  </div>
                  {item.reason ? (
                    <div className={styles.ibxSub}>
                      <bdi>{safeBidiText(item.reason)}</bdi>
                    </div>
                  ) : null}
                  <div className={styles.ibxActs}>
                    <Button
                      variant="primary"
                      size="xs"
                      disabled={disabled}
                      onClick={() =>
                        submitItem(itemKey, () => decide(item.sessionId, item.id, "allow"))
                      }
                    >
                      允许
                    </Button>
                    <Button
                      size="xs"
                      disabled={disabled}
                      onClick={() =>
                        submitItem(itemKey, () => decide(item.sessionId, item.id, "deny"))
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
                  <div className={styles.ibxQ}>
                    <bdi>{safeBidiText(item.prompt)}</bdi>
                  </div>
                  {item.items.length === 1 &&
                  !item.items[0]?.multi_select &&
                  item.options.length > 0 ? (
                    <div className={styles.ibxOpts}>
                      {item.options.map((o) => (
                        <button
                          key={o.id}
                          type="button"
                          disabled={disabled}
                          className={styles.ibxOpt}
                          onClick={() =>
                            submitItem(itemKey, () =>
                              answer(item.sessionId, item.id, [
                                { item_id: item.items[0]!.id, option_ids: [o.id], text: "" },
                              ]),
                            )
                          }
                        >
                          <bdi>{safeBidiText(o.label)}</bdi>
                        </button>
                      ))}
                    </div>
                  ) : null}
                  <div className={styles.ibxActs}>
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
      </div>
    </Popover>
  );
}
