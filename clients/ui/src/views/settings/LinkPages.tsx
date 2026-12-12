// 「Link」设置：通用（本 Link 名称、外观、输入、语言）、通知、Hub 列表。

import { useEffect, useState } from "react";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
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
  const caps = capabilities();
  const sendKeys: readonly (readonly [SendKey, string])[] = [
    ["enter", "Enter"],
    ["mod", caps.platform === "macos" ? "⌘ Enter" : "Ctrl Enter"],
  ];
  return (
    <>
      <Group title="本 Link" />
      <Card>
        <Row label="名称" hint="显示在当前 Hub 的 Link 列表里，便于区分是哪台设备。">
          {currentLink ? (
            <EditableText
              value={currentLink.name}
              onCommit={(name) => void renameCurrentLink(name)}
              title="点击改名"
              className={`${styles.nameValue} ${styles.editable}`}
              inputClassName={styles.nameInput}
            />
          ) : (
            <Value tone="off">未连接 Hub</Value>
          )}
        </Row>
        {currentLink?.level === "write" ? (
          <Row
            label={
              <>
                权限状态
                <span className={styles.warnTag}>待升级</span>
              </>
            }
            sub={
              <span className={styles.warnText}>
                当前为旧版读写 Link，不会自动提权。请在已授权的平等设备上打开「设置 → Hub →
                Link」批准升级，或移除后用新配对码重新配对。
              </span>
            }
          />
        ) : null}
      </Card>
      <Group title="外观" />
      <Card>
        <Row label="主题">
          <Segmented<ThemePref>
            value={theme}
            options={THEMES}
            onChange={(next) => setPrefs({ theme: next })}
          />
        </Row>
        <Row label="字体大小">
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
            <Row label="发送消息">
              <Segmented<SendKey>
                value={sendKey}
                options={sendKeys}
                onChange={(next) => setPrefs({ sendKey: next })}
              />
            </Row>
          </Card>
        </>
      ) : null}
      <Group title="语言" />
      <Card>
        <Row label="界面语言">
          <Value>简体中文</Value>
        </Row>
      </Card>
    </>
  );
}

export function NotifyPage() {
  const notify = usePrefs((s) => s.notify);
  const setNotify = usePrefs((s) => s.setNotify);
  const caps = capabilities();
  const [batteryIgnored, setBatteryIgnored] = useState(true);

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

  const rows: { key: keyof NotifyPrefs; label: string; hint?: string }[] = [
    { key: "approval", label: "审批请求", hint: "需要你允许操作或回答提问时提醒" },
    { key: "done", label: "任务完成", hint: "会话一轮回复结束时提醒" },
    { key: "failed", label: "异常与卡死", hint: "会话执行失败或中断出错时提醒" },
    { key: "sound", label: "提示音", hint: "弹出提醒时播放轻柔提示音" },
  ];
  return (
    <>
      <Card>
        {rows.map(({ key, label, hint }) => (
          <Row key={key} label={label} hint={hint}>
            <Switch on={notify[key]} label={label} onChange={(on) => setNotify({ [key]: on })} />
          </Row>
        ))}
      </Card>
      {caps.canManageBatteryOptimization ? (
        <>
          <Group title="后台保活" />
          <Card>
            <Row
              label="忽略电池优化"
              hint="允许 MeshAgent 在后台保持连接，避免系统休眠或省电策略断网导致漏通知与切回前台重连。"
              sub={
                batteryIgnored
                  ? "系统已允许后台持续保持 Hub 连接"
                  : "当前受系统省电限制，退后台后可能断开连接并延误通知"
              }
            >
              <span className={styles.inline}>
                <Value tone={batteryIgnored ? "ok" : "off"}>
                  {batteryIgnored ? "已放行" : "受限制"}
                </Value>
                {!batteryIgnored ? (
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
  const renderRemove = (hubId: string) =>
    armed === hubId ? (
      <Button size="xs" variant="danger" onClick={() => trigger(hubId, () => forgetHub(hubId))}>
        确认移除
      </Button>
    ) : (
      <IconButton title="移除" onClick={() => trigger(hubId, () => forgetHub(hubId))}>
        <Icon name="trash" size={14} />
      </IconButton>
    );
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
              <Button size="xs" onClick={() => void switchHub(hub.hubId)}>
                切换
              </Button>
              {renderRemove(hub.hubId)}
            </Row>
          ),
        )}
      </Card>
    </>
  );
}
