// 「Link」设置：通用（本 Link 名称、外观、输入）、通知、Hub 列表。

import { useEffect, useRef, useState } from "react";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { useKeyedLock, useSubmitLock } from "../../components/asyncHooks";
import { Button, IconButton, Segmented, Switch, Tag } from "../../components/controls";
import {
  capabilities,
  isIgnoringBatteryOptimizations,
  notificationsEnabled,
  openNotificationSettings,
  requestIgnoreBatteryOptimizations,
  subscribeHostResume,
} from "../../state/connection";
import { reportError } from "../../state/errors";
import { forgetHub, renameCurrentLink, switchHub } from "../../state/hubActions";
import { usePrefs, type SendKey, type ThemePref } from "../../state/prefs";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { openDialog } from "../../state/ui";
import { useConfirmAction } from "../hooks";
import { Card, EmptyRow, Group, NOTIFY_ROWS, Row, THEME_OPTIONS, Value } from "./parts";
import linkStyles from "./SettingsPages.module.css";
import styles from "./Settings.module.css";

const FONT_SCALES = [
  ["0.93", "小"],
  ["1", "标准"],
  ["1.07", "大"],
  ["1.15", "特大"],
] as const;
export function GeneralPage() {
  const theme = usePrefs((s) => s.theme);
  const fontScale = usePrefs((s) => s.fontScale);
  const sendKey = usePrefs((s) => s.sendKey);
  const setPrefs = usePrefs((s) => s.set);
  const hubId = useMesh((s) => s.hubId);
  const currentLink = useMesh((s) => s.currentLink);
  const connected = useMesh((s) => s.connection.state === "connected");
  const [editingName, setEditingName] = useState(false);
  const caps = capabilities();
  const sendKeys: readonly (readonly [SendKey, string])[] = [
    ["enter", "Enter"],
    ["mod", caps.platform === "macos" ? "⌘ Enter" : "Ctrl Enter"],
  ];
  const commitHubId = hubId;
  const commitLinkId = currentLink?.id ?? null;
  return (
    <>
      <Group title="本 Link" />
      <Card>
        <Row label="名称">
          {currentLink ? (
            <span
              className={
                editingName
                  ? `${linkStyles.nameEditWrap} ${linkStyles.nameEditWrapActive}`
                  : linkStyles.nameEditWrap
              }
            >
              <EditableText
                key={`${commitHubId ?? "none"}:${commitLinkId ?? "none"}`}
                value={currentLink.name}
                disabled={!connected}
                onCommit={(name) => {
                  const s = useMesh.getState();
                  if (s.hubId !== commitHubId || s.currentLink?.id !== commitLinkId) return;
                  void renameCurrentLink(name);
                }}
                onEditingChange={setEditingName}
                title={connected ? "重命名" : undefined}
                className={
                  connected ? `${linkStyles.nameValue} ${styles.editable}` : linkStyles.nameValue
                }
                inputClassName={linkStyles.nameInput}
              />
              {connected && !editingName ? (
                <button
                  type="button"
                  className={styles.editCue}
                  aria-label="修改名称"
                  onClick={(e) => {
                    const target = e.currentTarget.previousElementSibling;
                    if (target instanceof HTMLElement) target.click();
                  }}
                >
                  <Icon name="compose" size={13} />
                </button>
              ) : null}
            </span>
          ) : (
            <Value tone="off">{connected ? "正在确认身份…" : "未连接 Hub"}</Value>
          )}
        </Row>
      </Card>
      <Group title="外观" />
      <Card>
        <Row label="主题" stacked>
          <Segmented<ThemePref>
            value={theme}
            options={THEME_OPTIONS}
            onChange={(next) => setPrefs({ theme: next })}
          />
        </Row>
        <Row label="字体大小" stacked>
          <Segmented
            value={String(fontScale)}
            options={FONT_SCALES}
            onChange={(v) => setPrefs({ fontScale: Number(v) })}
          />
        </Row>
      </Card>
      {caps.hasHardwareKeyboard ? (
        <>
          <Group title="输入" />
          <Card>
            <Row label="发送消息" stacked>
              <Segmented<SendKey>
                value={sendKey}
                options={sendKeys}
                onChange={(next) => setPrefs({ sendKey: next })}
              />
            </Row>
          </Card>
        </>
      ) : null}
    </>
  );
}

export function NotifyPage() {
  const notify = usePrefs((s) => s.notify);
  const setNotify = usePrefs((s) => s.setNotify);
  const caps = capabilities();
  const [batteryState, setBatteryState] = useState<"loading" | "ignored" | "restricted" | "error">(
    "loading",
  );
  const [blocked, setBlocked] = useState(false);
  const notificationLock = useSubmitLock(reportError);
  const batteryLock = useSubmitLock(reportError);

  useEffect(() => {
    if (!caps.canManageBatteryOptimization) return;
    let active = true;
    let seq = 0;
    const check = () => {
      const reqId = (seq += 1);
      notificationsEnabled()
        .then((enabled) => {
          if (active && reqId === seq) setBlocked(!enabled);
        })
        .catch(reportError);
      isIgnoringBatteryOptimizations()
        .then((ignored) => {
          if (active && reqId === seq) setBatteryState(ignored ? "ignored" : "restricted");
        })
        .catch(() => {
          if (active && reqId === seq) setBatteryState("error");
        });
    };
    check();
    const off = subscribeHostResume(check);
    return () => {
      active = false;
      off();
    };
  }, [caps.canManageBatteryOptimization]);

  return (
    <>
      <Card>
        {blocked && (
          <Row label="系统通知已关闭">
            <Button
              size="xs"
              disabled={notificationLock.busy}
              onClick={() => notificationLock.run(openNotificationSettings)}
            >
              打开通知设置
            </Button>
          </Row>
        )}
        {NOTIFY_ROWS.map(({ key, label }) => (
          <Row key={key} label={label}>
            <Switch on={notify[key]} label={label} onChange={(on) => setNotify({ [key]: on })} />
          </Row>
        ))}
      </Card>
      {caps.canManageBatteryOptimization ? (
        <>
          <Group title="后台保活" />
          <Card>
            <Row label="忽略电池优化" hint="防止省电断连与漏通知">
              <span className={styles.inline}>
                <Value tone={batteryState === "ignored" ? "ok" : "off"}>
                  {batteryState === "loading"
                    ? "检测中…"
                    : batteryState === "ignored"
                      ? "已放行"
                      : batteryState === "error"
                        ? "检测失败"
                        : "受限制"}
                </Value>
                {batteryState === "restricted" ? (
                  <Button
                    size="xs"
                    disabled={batteryLock.busy}
                    onClick={() => batteryLock.run(() => requestIgnoreBatteryOptimizations())}
                  >
                    {batteryLock.busy ? "打开中…" : "去设置"}
                  </Button>
                ) : null}
              </span>
            </Row>
          </Card>
        </>
      ) : null}
    </>
  );
}

export function HubsPage() {
  const hubs = useMesh((s) => s.hubs);
  const hubName = useMesh((s) => s.hubName);
  const count = useMesh((s) => s.sessions.filter((x) => !x.parent_id && !x.archived).length);
  const { current, meta } = useHubStatus();
  const { armed, trigger, disarm } = useConfirmAction();
  const { busyKeys: removingIds, run: runRemoveLock } = useKeyedLock();
  const removingAny = removingIds.size > 0;
  const removingAnyRef = useRef(removingAny);
  removingAnyRef.current = removingAny;
  const [switchingId, setSwitchingId] = useState<string | null>(null);
  const switchLock = useSubmitLock();

  const runRemove = (hubId: string) => {
    if (switchLock.busyRef.current) return;
    runRemoveLock(hubId, () => forgetHub(hubId));
  };

  const runSwitch = (hubId: string) => {
    if (removingAnyRef.current) return;
    disarm();
    switchLock.run(async () => {
      setSwitchingId(hubId);
      try {
        await switchHub(hubId);
      } finally {
        if (switchLock.mountedRef.current) setSwitchingId(null);
      }
    });
  };

  const renderRemove = (hubId: string) => {
    const removing = removingIds.has(hubId);
    const disabled = removing || switchingId !== null;
    return armed === hubId ? (
      <Button
        size="xs"
        variant="danger"
        disabled={disabled}
        onClick={() => trigger(hubId, () => runRemove(hubId))}
      >
        确认移除
      </Button>
    ) : (
      <IconButton
        title="移除"
        disabled={disabled}
        onClick={() => trigger(hubId, () => runRemove(hubId))}
      >
        <Icon name="trash" size={14} />
      </IconButton>
    );
  };
  return (
    <>
      <Group
        title="已添加"
        extra={
          <Button size="xs" onClick={() => openDialog({ kind: "addHub" })}>
            <Icon name="plus" size={13} />
            添加 Hub
          </Button>
        }
      />
      <Card>
        {hubs.length === 0 ? <EmptyRow>还没有添加 Hub</EmptyRow> : null}
        {hubs.map((hub) =>
          hub.hubId === current?.hubId ? (
            <Row
              key={hub.hubId}
              icon={<Icon name="monitor" size={18} className={styles.rowIco} />}
              label={
                <>
                  {hubName}
                  <Tag accent>当前</Tag>
                </>
              }
              sub={`${meta} · ${count} 个会话`}
            >
              {renderRemove(hub.hubId)}
            </Row>
          ) : (
            <Row
              key={hub.hubId}
              icon={<Icon name="monitor" size={18} className={styles.rowIco} />}
              label={hub.name}
              sub={hub.relayUrl ? "支持远程中继" : "仅局域网"}
            >
              <Button
                size="xs"
                disabled={switchingId !== null || removingAny}
                onClick={() => runSwitch(hub.hubId)}
              >
                {switchingId === hub.hubId ? "切换中…" : "切换"}
              </Button>
              {renderRemove(hub.hubId)}
            </Row>
          ),
        )}
      </Card>
    </>
  );
}
