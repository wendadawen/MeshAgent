// 「本 Link」设置：通用（外观、输入、语言）、通知、Hub 列表。

import { Icon } from "../../components/Icon";
import { Button, Segmented, Switch, Tag } from "../../components/controls";
import { notYet } from "../../state/hubActions";
import { usePrefs, type SendKey, type ThemePref } from "../../state/prefs";
import { useMesh } from "../../state/store";
import { openDialog } from "../../state/ui";
import { Card, Group, Row, Value } from "./parts";
import styles from "./Settings.module.css";

const THEMES = [["system", "跟随系统"], ["light", "亮色"], ["dark", "暗色"]] as const;
const FONT_SCALES = [["0.93", "小"], ["1", "标准"], ["1.07", "大"], ["1.15", "特大"]] as const;
const SEND_KEYS = [["enter", "Enter"], ["mod", "⌘ Enter"]] as const;

export function GeneralPage() {
  const prefs = usePrefs();
  return (
    <>
      <Group title="外观" />
      <Card>
        <Row label="主题">
          <Segmented<ThemePref> value={prefs.theme} options={THEMES} onChange={(theme) => prefs.set({ theme })} />
        </Row>
        <Row label="字体大小">
          <Segmented value={String(prefs.fontScale)} options={FONT_SCALES} onChange={(v) => prefs.set({ fontScale: Number(v) })} />
        </Row>
      </Card>
      <Group title="输入" />
      <Card>
        <Row label="发送消息">
          <Segmented<SendKey> value={prefs.sendKey} options={SEND_KEYS} onChange={(sendKey) => prefs.set({ sendKey })} />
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
          <Switch on={on} label={label} onChange={() => notYet(2)} />
        </Row>
      ))}
    </Card>
  );
}

export function HubsPage() {
  const connection = useMesh((s) => s.connection);
  const hubName = useMesh((s) => s.hubName);
  const count = useMesh((s) => s.sessions.filter((x) => !x.parent_id && !x.archived).length);
  const daemon = useMesh((s) => s.daemon);
  const online = connection.state === "connected";
  const meta = online
    ? `局域网${connection.latencyMs !== null ? ` · ${connection.latencyMs}ms` : ""}`
    : daemon.supported && !daemon.running
      ? "已停止"
      : "离线";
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
        <Row
          icon={<Icon name="monitor" size={18} className={styles.rowIco} />}
          label={
            <>
              {hubName}
              <Tag accent>当前</Tag>
            </>
          }
          sub={`${meta} · ${count} 个会话`}
        />
      </Card>
    </>
  );
}
