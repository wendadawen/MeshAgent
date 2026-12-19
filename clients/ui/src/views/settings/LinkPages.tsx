// 「Link」设置：通用（本 Link 名称、外观、输入）、通知、Hub 列表。

import { useEffect, useState } from "react";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { useKeyedLock, useSubmitLock } from "../../components/asyncHooks";
import { Button, IconButton, Segmented, Switch, Tag } from "../../components/controls";
import {
  capabilities,
  isIgnoringBatteryOptimizations,
  requestIgnoreBatteryOptimizations,
  subscribeHostResume,
} from "../../state/connection";
import { forgetHub, renameCurrentLink, switchHub } from "../../state/hubActions";
import { usePrefs, type NotifyPrefs, type SendKey, type ThemePref } from "../../state/prefs";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { openDialog } from "../../state/ui";
import { useConfirmAction } from "../hooks";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import styles from "./Settings.module.css";

const THEMES = [
  ["system", "跟随系统"],
  ["light", "亮色"],
  ["dark", "暗色"],
] as const;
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
  const currentLink = useMesh((s) => s.currentLink);
  const connected = useMesh((s) => s.connection.state === "connected");
  const [editingName, setEditingName] = useState(false);
  const caps = capabilities();
  const sendKeys: readonly (readonly [SendKey, string])[] = [
    ["enter", "Enter"],
    ["mod", caps.platform === "macos" ? "⌘ Enter" : "Ctrl Enter"],
  ];
  return (
    <>
      <Group title="本 Link" />
      <Card>
        <Row label="名称">
          {currentLink ? (
            <span
              className={
                editingName
                  ? `${styles.nameEditWrap} ${styles.nameEditWrapActive}`
                  : styles.nameEditWrap
              }
            >
              <EditableText
                value={currentLink.name}
                disabled={!connected}
                onCommit={(name) => void renameCurrentLink(name)}
                onEditingChange={setEditingName}
                title={connected ? "点击改名" : undefined}
                className={connected ? `${styles.nameValue} ${styles.editable}` : styles.nameValue}
                inputClassName={styles.nameInput}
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
            options={THEMES}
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
  const [batteryIgnored, setBatteryIgnored] = useState<boolean | null>(null);

  useEffect(() => {
    if (!caps.canManageBatteryOptimization) return;
    let active = true;
    const check = () => {
      void isIgnoringBatteryOptimizations().then((ignored) => {
        if (active) setBatteryIgnored(ignored);
      });
    };
    check();
    const off = subscribeHostResume(check);
    return () => {
      active = false;
      off();
    };
  }, [caps.canManageBatteryOptimization]);

  const rows: { key: keyof NotifyPrefs; label: string }[] = [
    { key: "approval", label: "审批请求" },
    { key: "done", label: "任务完成" },
    { key: "failed", label: "异常与卡死" },
    { key: "sound", label: "提示音" },
  ];
  return (
    <>
      <Card>
        {rows.map(({ key, label }) => (
          <Row key={key} label={label}>
            <Switch on={notify[key]} label={label} onChange={(on) => setNotify({ [key]: on })} />
          </Row>
        ))}
      </Card>
      {caps.canManageBatteryOptimization ? (
        <>
          <Group title="后台保活" />
          <Card>
            <Row label="忽略电池优化" hint="允许后台保活，减少系统省电导致的断连与漏通知。">
              <span className={styles.inline}>
                <Value tone={batteryIgnored ? "ok" : "off"}>
                  {batteryIgnored === null ? "检测中…" : batteryIgnored ? "已放行" : "受限制"}
                </Value>
                {batteryIgnored === false ? (
                  <Button size="xs" onClick={() => void requestIgnoreBatteryOptimizations()}>
                    去设置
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
  const { armed, trigger } = useConfirmAction();
  const { busyKeys: removingIds, run: runRemoveLock } = useKeyedLock();
  const [switchingId, setSwitchingId] = useState<string | null>(null);
  const switchLock = useSubmitLock();

  const runRemove = (hubId: string) => runRemoveLock(hubId, () => forgetHub(hubId));

  const runSwitch = (hubId: string) => {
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
    return armed === hubId ? (
      <Button
        size="xs"
        variant="danger"
        disabled={removing}
        onClick={() => trigger(hubId, () => runRemove(hubId))}
      >
        {removing ? "移除中…" : "确认移除"}
      </Button>
    ) : (
      <IconButton
        title="移除"
        disabled={removing}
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
                disabled={switchingId !== null || removingIds.has(hub.hubId)}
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
