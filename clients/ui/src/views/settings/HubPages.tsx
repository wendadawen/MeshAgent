// 「Hub」设置：Hub 服务、Link 配对与授权、网络与代理。

import { useEffect, useState } from "react";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { QrCode } from "../../components/QrCode";
import {
  Button,
  IconButton,
  PhaseTag,
  Segmented,
  Select,
  StatusDot,
  Switch,
  Tag,
  TextInput,
} from "../../components/controls";
import { capabilities } from "../../state/connection";
import { relAgo } from "../../state/format";
import {
  createPairingCode,
  revokeLink,
  setHubNetwork,
  startHub,
  stopHub,
  testProxy,
  updateHubSettings,
  updateLinkLevel,
  upgradeLocalHub,
  type ProxyCheckResult,
} from "../../state/hubActions";
import { proxyEntryUrl, useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { LinkLevel, ProxyEntry } from "../../state/types";
import { copyText } from "../../state/ui";
import { useNow } from "../hooks";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import { ProcessCard } from "./ProcessCard";
import styles from "./Settings.module.css";

const LEVELS = [
  ["write", "读写"],
  ["admin", "管理"],
] as const;
const LEVEL_LABEL: Record<LinkLevel, string> = { write: "读写", admin: "管理" };

/** 空闲休眠可选档位；当前值不在档位里时也一并列出。 */
function idleOptions(current: number | null) {
  const minutes = [...new Set([5, 15, 30, 60, ...(current ? [current] : [])])].sort(
    (a, b) => a - b,
  );
  return [...minutes, 0].map((m) => ({
    value: String(m),
    label: m === 0 ? "不休眠" : `${m} 分钟`,
  }));
}

export function HubServicePage() {
  const connection = useMesh((s) => s.connection);
  const busy = useMesh((s) => s.localHubBusy);
  const hubName = useMesh((s) => s.hubName);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const { current, online, localStopped, localOutdated, meta } = useHubStatus();
  const canEdit = online && isAdmin;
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
                disabled={!canEdit}
                title={canEdit ? "点击改名" : undefined}
                className={canEdit ? `${styles.hubName} ${styles.editable}` : styles.hubName}
                inputClassName={styles.hubNameInput}
              />
            </b>
            <small>
              {connection.state === "connected"
                ? `运行中 · ${connection.server.platform} · v${connection.server.version}`
                : meta}
            </small>
          </div>
          {localOutdated ? (
            <Button
              variant="primary"
              size="sm"
              disabled={busy}
              onClick={() => void upgradeLocalHub()}
            >
              <Icon name="restore" size={14} />
              {busy ? "重启中…" : "重启换新"}
            </Button>
          ) : null}
          {canEdit ? (
            <Button variant="danger" size="sm" disabled={busy} onClick={() => void stopHub()}>
              <Icon name="power" size={14} />
              停止
            </Button>
          ) : null}
          {localStopped && capabilities().canStartLocalHub ? (
            <Button variant="primary" size="sm" disabled={busy} onClick={() => void startHub()}>
              <Icon name="power" size={14} />
              启动
            </Button>
          ) : null}
        </div>
      </Card>
      <Group title="运行" />
      <Card>
        <Row label="地址">
          <Value>{current?.lanUrls[0]?.replace(/^wss?:\/\/|\/ws$/g, "") ?? "—"}</Value>
        </Row>
        <Row
          label="空闲休眠"
          hint="会话闲置超过该时长，就关闭它在后台的 CLI 进程以节省资源；下次发消息时自动重启并接上原对话。"
        >
          <Select
            value={String(idleMinutes ?? "")}
            disabled={!canEdit || idleMinutes === null}
            groups={[{ options: idleOptions(idleMinutes) }]}
            onChange={(v) => void updateHubSettings({ idleMinutes: Number(v) })}
          />
        </Row>
        <Row label="数据目录" sub="~/.meshagent" mono>
          <PhaseTag phase={5} />
          <Button size="xs" disabled>
            打开
          </Button>
        </Row>
        <Row label="日志" sub="~/.meshagent/server.log" mono>
          <PhaseTag phase={5} />
          <Button size="xs" disabled>
            打开
          </Button>
        </Row>
      </Card>
      <ProcessCard online={online} canSleepAll={canEdit} />
    </>
  );
}

export function LinksPage() {
  const links = useMesh((s) => s.links);
  const selfId = useMesh((s) => s.currentLink?.id);
  const online = useMesh((s) => s.connection.state === "connected");
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const canEdit = online && isAdmin;
  const [level, setLevel] = useState<LinkLevel>("write");
  const [pair, setPair] = useState<{ code: string; expiresAt: number; level: LinkLevel } | null>(
    null,
  );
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
          <div className={styles.pairCard}>
            <QrCode value={pair.code} label="Hub 配对二维码" />
            <div className={styles.pairBody}>
              <div className={styles.pairHead}>
                <span className={styles.pairMeta}>
                  剩余 {Math.floor(left / 60)}:{String(left % 60).padStart(2, "0")} ·{" "}
                  {LEVEL_LABEL[pair.level]}
                </span>
                <span className={styles.spacer} />
                <Button size="xs" onClick={() => copyText(pair.code)}>
                  <Icon name="copy" size={13} />
                  复制
                </Button>
                <IconButton size="sm" title="作废" onClick={() => setPair(null)}>
                  <Icon name="x" size={14} />
                </IconButton>
              </div>
              <div className={styles.pairCode} title={pair.code}>
                {pair.code}
              </div>
              <div className={styles.pairHint}>用手机扫码，或复制配对码在新客户端里粘贴连接</div>
            </div>
          </div>
        ) : (
          <Row label="权限">
            <Segmented<LinkLevel> value={level} options={LEVELS} onChange={setLevel} />
            <Button variant="primary" size="sm" disabled={!canEdit} onClick={() => void issue()}>
              生成配对码
            </Button>
          </Row>
        )}
      </Card>
      <Group title="已配对" />
      <Card>
        {links.length === 0 ? <EmptyRow>无</EmptyRow> : null}
        {links.map((d) => (
          <Row
            key={d.id}
            icon={
              <Icon
                name={/mac|pc|windows/i.test(d.name) ? "monitor" : "phone"}
                size={18}
                className={styles.rowIco}
              />
            }
            label={
              <>
                {d.name}
                {d.id === selfId ? <Tag accent>本 Link</Tag> : null}
              </>
            }
            sub={`${LEVEL_LABEL[d.level]} · 最近在线 ${relAgo(d.last_seen_at, now)}`}
          >
            <Select
              value={d.level}
              disabled={!canEdit}
              groups={[{ options: LEVELS.map(([value, label]) => ({ value, label })) }]}
              onChange={(next) => void updateLinkLevel(d.id, next as LinkLevel)}
            />
            {d.id === selfId ? null : (
              <Button size="xs" disabled={!canEdit} onClick={() => void revokeLink(d.id)}>
                踢下线
              </Button>
            )}
          </Row>
        ))}
      </Card>
    </>
  );
}

export function NetworkPage() {
  const { current, online } = useHubStatus();
  const relayUrl = useMesh((s) => s.relayUrl);
  const proxies = useMesh((s) => s.proxies);
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const [draftRelay, setDraftRelay] = useState(relayUrl ?? "");
  const [proxyName, setProxyName] = useState("");
  const [proxyScheme, setProxyScheme] = useState<"socks5" | "http">("socks5");
  const [proxyEndpoint, setProxyEndpoint] = useState("");
  const [testingId, setTestingId] = useState<string | null>(null);
  const [results, setResults] = useState<Record<string, ProxyCheckResult>>({});

  useEffect(() => {
    setDraftRelay(relayUrl ?? "");
  }, [relayUrl]);

  const dirty = draftRelay.trim() !== (relayUrl ?? "");
  const canEdit = online && isAdmin;

  const addProxy = async () => {
    const name = proxyName.trim();
    const endpoint = proxyEndpoint.trim();
    if (!name || !endpoint) return;
    const entry: ProxyEntry = { id: "", name, scheme: proxyScheme, endpoint };
    await updateHubSettings({ proxies: [...proxies, entry] });
    setProxyName("");
    setProxyEndpoint("");
  };

  const removeProxy = async (id: string) => {
    await updateHubSettings({ proxies: proxies.filter((p) => p.id !== id) });
  };

  const runTest = async (entry: ProxyEntry) => {
    setTestingId(entry.id);
    const res = await testProxy(proxyEntryUrl(entry), true);
    setTestingId(null);
    if (res) setResults((prev) => ({ ...prev, [entry.id]: res }));
  };

  return (
    <>
      <Group title="连接" />
      <Card>
        <Row
          label="局域网优先"
          hint="同一 Wi-Fi 下优先直连 Hub，延迟最低；关闭后将优先走远程中继。"
        >
          <Switch
            on={current?.lanFirst ?? true}
            label="局域网优先"
            disabled={!current}
            onChange={(lanFirst) => void setHubNetwork({ lanFirst })}
          />
        </Row>
        <Row label="移动网络走中继" hint="离开局域网后自动通过 WSS 中继连通 Hub，全程端到端加密。">
          <Switch
            on={current?.useRelay ?? true}
            label="移动网络走中继"
            disabled={!current}
            onChange={(useRelay) => void setHubNetwork({ useRelay })}
          />
        </Row>
        {canEdit ? (
          <>
            <Row
              label="中继地址"
              hint="填写自建 WSS 中继地址（支持 ?token=口令），留空保存则关闭远程中继。"
            >
              <Value tone={relayUrl ? undefined : "off"}>{relayUrl ? "已启用" : "未配置"}</Value>
            </Row>
            <div className={styles.row}>
              <TextInput
                grow
                value={draftRelay}
                onChange={(e) => setDraftRelay(e.target.value)}
                placeholder="wss://relay.example.com"
              />
              <Button
                variant="primary"
                size="sm"
                disabled={!dirty}
                onClick={() => void updateHubSettings({ relayUrl: draftRelay.trim() })}
              >
                保存
              </Button>
            </div>
          </>
        ) : (
          <Row label="中继地址">
            <Value tone={relayUrl ? undefined : "off"}>{relayUrl || "未配置"}</Value>
          </Row>
        )}
      </Card>
      <Group title="代理池" />
      <Card>
        {proxies.length === 0 ? (
          <EmptyRow>暂无出口代理（可在 Agents 页面按账号绑定）</EmptyRow>
        ) : null}
        {proxies.map((entry) => {
          const check = results[entry.id];
          const url = proxyEntryUrl(entry);
          return (
            <Row
              key={entry.id}
              label={
                <>
                  {entry.name}
                  <Tag>{entry.scheme.toUpperCase()}</Tag>
                </>
              }
              sub={
                check
                  ? check.ok
                    ? `${url} · 出口 ${check.exitCountry ?? "未知"}${check.latencyMs !== null ? ` · ${check.latencyMs}ms` : ""}`
                    : `${url} · ${check.detail}`
                  : url
              }
              mono
            >
              {check ? (
                <Tag accent={check.ok}>{check.ok ? (check.exitCountry ?? "可用") : "拦截"}</Tag>
              ) : null}
              <Button
                size="xs"
                disabled={!canEdit || testingId === entry.id}
                onClick={() => void runTest(entry)}
              >
                {testingId === entry.id ? "测速中…" : "测试"}
              </Button>
              {canEdit ? (
                <IconButton title="删除" onClick={() => void removeProxy(entry.id)}>
                  <Icon name="trash" size={14} />
                </IconButton>
              ) : null}
            </Row>
          );
        })}
        {canEdit ? (
          <div className={styles.row}>
            <TextInput
              placeholder="名称（如 日本节点）"
              className={styles.shortInput}
              value={proxyName}
              onChange={(e) => setProxyName(e.target.value)}
            />
            <Select
              value={proxyScheme}
              groups={[
                {
                  options: [
                    { value: "socks5", label: "SOCKS5" },
                    { value: "http", label: "HTTP" },
                  ],
                },
              ]}
              onChange={(v) => setProxyScheme(v as "socks5" | "http")}
            />
            <TextInput
              grow
              placeholder="127.0.0.1:7890"
              value={proxyEndpoint}
              onChange={(e) => setProxyEndpoint(e.target.value)}
            />
            <Button
              variant="primary"
              size="sm"
              disabled={!proxyName.trim() || !proxyEndpoint.trim()}
              onClick={() => void addProxy()}
            >
              添加
            </Button>
          </div>
        ) : null}
      </Card>
    </>
  );
}
