// 「Hub」设置：Hub 服务、Link 配对与授权、网络与代理。

import { useEffect, useState } from "react";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Segmented, Select, StatusDot, Switch, TextInput } from "../../components/controls";
import { relAgo } from "../../state/format";
import { createPairingCode, notYet, revokeDevice, toggleDaemon, updateHubSettings } from "../../state/hubActions";
import { capabilities } from "../../state/connection";
import { useMesh } from "../../state/store";
import type { DeviceLevel } from "../../state/types";
import { copyText } from "../../state/ui";
import { useNow } from "../hooks";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import styles from "./Settings.module.css";

const LEVELS = [["write", "读写"], ["admin", "管理"]] as const;
const LEVEL_LABEL: Record<DeviceLevel, string> = { write: "读写", admin: "管理" };

/** 空闲休眠可选档位；当前值不在档位里时也一并列出。 */
function idleOptions(current: number | null) {
  const minutes = [...new Set([5, 15, 30, 60, ...(current ? [current] : [])])].sort((a, b) => a - b);
  return [...minutes, 0].map((m) => ({ value: String(m), label: m === 0 ? "不休眠" : `${m} 分钟` }));
}

export function HubServicePage() {
  const connection = useMesh((s) => s.connection);
  const daemon = useMesh((s) => s.daemon);
  const busy = useMesh((s) => s.daemonBusy);
  const hubName = useMesh((s) => s.hubName);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const online = connection.state === "connected";
  const port = daemon.wsUrl?.match(/:(\d+)\//)?.[1] ?? "—";
  return (
    <>
      <Card>
        <div className={styles.hstat}>
          <StatusDot tone={online ? "online" : "offline"} large />
          <div className={styles.rowText}>
            <b>
              <EditableText
                value={hubName}
                onCommit={(name) => void updateHubSettings({ name })}
                disabled={!online}
                title={online ? "点击改名" : undefined}
                className={online ? `${styles.hubName} ${styles.editable}` : styles.hubName}
                inputClassName={styles.hubNameInput}
              />
            </b>
            <small>
              {online
                ? `运行中 · ${connection.server.platform} · v${connection.server.version} · seq ${connection.latestSeq.toLocaleString("en-US")}`
                : "已停止"}
            </small>
          </div>
          {capabilities().canManageLocalDaemon ? (
            <Button variant={daemon.running ? "danger" : "primary"} size="sm" disabled={busy} onClick={() => void toggleDaemon()}>
              <Icon name="power" size={14} />
              {daemon.running ? "停止" : "启动"}
            </Button>
          ) : null}
        </div>
      </Card>
      <Group title="运行" />
      <Card>
        <Row label="端口">
          <Value>{port}</Value>
        </Row>
        <Row label="空闲休眠" hint="会话闲置超过该时长，就关闭它在后台的 CLI 进程以节省资源；下次发消息时自动重启并接上原对话。">
          <Select
            value={String(idleMinutes ?? "")}
            disabled={!online || idleMinutes === null}
            groups={[{ options: idleOptions(idleMinutes) }]}
            onChange={(v) => void updateHubSettings({ idleMinutes: Number(v) })}
          />
        </Row>
        <Row label="数据目录" sub="~/.meshagent" mono>
          <Button size="xs" onClick={() => notYet(5)}>
            打开
          </Button>
        </Row>
        <Row label="日志" sub="~/.meshagent/server.log" mono>
          <Button size="xs" onClick={() => notYet(5)}>
            打开
          </Button>
        </Row>
      </Card>
    </>
  );
}

export function LinksPage() {
  const devices = useMesh((s) => s.devices);
  const [level, setLevel] = useState<DeviceLevel>("write");
  const [pair, setPair] = useState<{ code: string; expiresAt: number; level: DeviceLevel } | null>(null);
  const now = useNow(1000);
  const left = pair ? Math.max(0, Math.round((pair.expiresAt - now) / 1000)) : 0;

  useEffect(() => {
    if (pair && left === 0) setPair(null);
  }, [pair, left]);

  const issue = async () => {
    const res = await createPairingCode(level);
    if (res) setPair({ ...res, level });
  };

  return (
    <>
      <Group title="配对" />
      <Card>
        {pair && left > 0 ? (
          <div className={styles.row}>
            <div className={styles.rowText}>
              <span className={styles.pair}>{pair.code}</span>
              <small>
                {Math.floor(left / 60)}:{String(left % 60).padStart(2, "0")} · {LEVEL_LABEL[pair.level]}
              </small>
            </div>
            <Button size="sm" onClick={() => copyText(pair.code)}>
              <Icon name="copy" size={14} />
              复制
            </Button>
            <IconButton title="作废" onClick={() => setPair(null)}>
              <Icon name="x" size={15} />
            </IconButton>
          </div>
        ) : (
          <Row label="权限">
            <Segmented<DeviceLevel> value={level} options={LEVELS} onChange={setLevel} />
            <Button variant="primary" size="sm" onClick={() => void issue()}>
              生成配对码
            </Button>
          </Row>
        )}
      </Card>
      <Group title="已配对" />
      <Card>
        {devices.length === 0 ? <EmptyRow>无</EmptyRow> : null}
        {devices.map((d) => (
          <Row
            key={d.id}
            icon={<Icon name={/mac|pc|windows/i.test(d.name) ? "monitor" : "phone"} size={18} className={styles.rowIco} />}
            label={d.name}
            sub={`${LEVEL_LABEL[d.level]} · 最近在线 ${relAgo(d.last_seen_at, now)}`}
          >
            <Select
              value={d.level}
              groups={[{ options: LEVELS.map(([value, label]) => ({ value, label })) }]}
              onChange={() => notYet(2)}
            />
            <Button size="xs" onClick={() => void revokeDevice(d.id)}>
              踢下线
            </Button>
          </Row>
        ))}
      </Card>
    </>
  );
}

export function NetworkPage() {
  const [proxyType, setProxyType] = useState("SOCKS5");
  return (
    <>
      <Group title="连接" />
      <Card>
        <Row label="局域网优先">
          <Switch on label="局域网优先" onChange={() => notYet(2)} />
        </Row>
        <Row label="移动网络走中继">
          <Switch on={false} label="移动网络走中继" onChange={() => notYet(2)} />
        </Row>
        <Row label="中继地址">
          <Value tone="off">未配置</Value>
        </Row>
      </Card>
      <Group title="代理" />
      <Card>
        <EmptyRow>暂无代理</EmptyRow>
        <div className={styles.row}>
          <TextInput placeholder="名称" className={styles.nameInput} />
          <Select value={proxyType} groups={[{ options: [{ value: "SOCKS5", label: "SOCKS5" }, { value: "HTTP", label: "HTTP" }] }]} onChange={setProxyType} />
          <TextInput grow placeholder="host:port" />
          <Button size="sm" onClick={() => notYet(3)}>
            添加
          </Button>
        </div>
      </Card>
    </>
  );
}
