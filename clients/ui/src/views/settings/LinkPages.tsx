// 「Link」设置：通用（本 Link 名称、外观、输入、语言）、通知、Hub 列表。

import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { Button, IconButton, PhaseTag, Segmented, Switch, Tag } from "../../components/controls";
import { forgetHub, renameCurrentLink } from "../../state/hubActions";
import { usePrefs, type SendKey, type ThemePref } from "../../state/prefs";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { openDialog } from "../../state/ui";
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
const SEND_KEYS = [
  ["enter", "Enter"],
  ["mod", "⌘ Enter"],
] as const;

export function GeneralPage() {
  const prefs = usePrefs();
  const currentLink = useMesh((s) => s.currentLink);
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
      </Card>
      <Group title="外观" />
      <Card>
        <Row label="主题">
          <Segmented<ThemePref>
            value={prefs.theme}
            options={THEMES}
            onChange={(theme) => prefs.set({ theme })}
          />
        </Row>
        <Row label="字体大小">
          <Segmented
            value={String(prefs.fontScale)}
            options={FONT_SCALES}
            onChange={(v) => prefs.set({ fontScale: Number(v) })}
          />
        </Row>
      </Card>
      <Group title="输入" />
      <Card>
        <Row label="发送消息">
          <Segmented<SendKey>
            value={prefs.sendKey}
            options={SEND_KEYS}
            onChange={(sendKey) => prefs.set({ sendKey })}
          />
        </Row>
      </Card>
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
  const rows: [string, boolean][] = [
    ["审批请求", true],
    ["任务完成", true],
    ["异常与卡死", true],
    ["提示音", false],
  ];
  return (
    <Card>
      {rows.map(([label, on]) => (
        <Row key={label} label={label}>
          <PhaseTag phase={2} />
          <Switch on={on} label={label} disabled />
        </Row>
      ))}
    </Card>
  );
}

export function HubsPage() {
  const hubs = useMesh((s) => s.hubs);
  const hubName = useMesh((s) => s.hubName);
  const count = useMesh((s) => s.sessions.filter((x) => !x.parent_id && !x.archived).length);
  const { current, meta } = useHubStatus();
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
            />
          ) : (
            <Row
              key={hub.hubId}
              icon={<Icon name="monitor" size={18} className={styles.rowIco} />}
              label={hub.name}
              sub="未连接"
            >
              <PhaseTag phase={2} />
              <Button size="xs" disabled>
                切换
              </Button>
              <IconButton title="移除" onClick={() => void forgetHub(hub.hubId)}>
                <Icon name="trash" size={14} />
              </IconButton>
            </Row>
          ),
        )}
      </Card>
    </>
  );
}
