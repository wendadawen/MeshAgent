// 「Hub」设置：Hub 服务、Link 配对与授权、网络与中继。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { QrCode } from "../../components/QrCode";
import {
  Button,
  IconButton,
  Segmented,
  Select,
  StatusDot,
  Switch,
  Tag,
  TextInput,
} from "../../components/controls";
import { isComposing } from "../../components/keys";
import { Dialog } from "../../components/overlays";
import { registerBackHandler } from "../../state/back";
import * as conn from "../../state/connection";
import { reportError } from "../../state/errors";
import { homePath, relAgo, VENDOR_NAME } from "../../state/format";
import { readServerLog } from "../../state/workspace";
import * as hubActions from "../../state/hubActions";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { copyText } from "../../state/ui";
import { useConfirmAction, useNow } from "../hooks";
import { Delegation } from "./Delegation";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import { ProcessCard } from "./ProcessCard";
import styles from "./Settings.module.css";

const NETWORK_MODES = [
  ["auto", "自动"],
  ["lan_only", "仅局域网"],
  ["relay_only", "仅中继"],
] as const;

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
  const hubId = useMesh((s) => s.hubId);
  const connection = useMesh((s) => s.connection);
  const busy = useMesh((s) => s.localHubBusy);
  const localHub = useMesh((s) => s.localHub);
  const hubName = useMesh((s) => s.hubName);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const providers = useMesh((s) => s.providers);
  const delegatedModels = useMesh((s) => s.delegatedModels);
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const { current, online, localStopped, localOutdated, meta } = useHubStatus();
  const { armed: stopArmed, trigger: triggerStop, disarm: disarmStop } = useConfirmAction();
  const canEdit = online && isAdmin;
  const server = connection.state === "connected" ? connection.server : null;
  const isLocal = conn.isOnThisMachine(current);
  const canLocalStart = conn.capabilities().canStartLocalHub;
  const canOpenLocal = Boolean(server && isLocal && conn.canOpenLocalPath());
  const canRestartLocal = isLocal && canLocalStart;
  const canStartHere = localStopped && canLocalStart;
  const canAutoStart = isLocal && conn.canAutoStartLocalHub(localHub);
  const autoStartOn = localHub.autoStartEnabled === true;
  const dotTone =
    connection.state !== "connected" ? "offline" : connection.via === "relay" ? "relay" : "online";
  const [logOpen, setLogOpen] = useState(false);
  const [busyKey, setBusyKey] = useState<"delegation" | "autoStart" | null>(null);
  const autoStartBusy = busyKey === "autoStart";

  useEffect(() => {
    setBusyKey(null);
    disarmStop();
  }, [hubId, canEdit, disarmStop]);

  const runGuard = async (key: "delegation" | "autoStart", task: () => Promise<boolean>) => {
    if (busyKey !== null) return;
    const epoch = conn.currentHubEpoch();
    setBusyKey(key);
    try {
      await task();
    } finally {
      if (conn.isHubEpoch(epoch)) setBusyKey(null);
    }
  };
  const copyPath = (p: string | undefined, notice: string) => (
    <Button size="xs" disabled={!p} onClick={() => p && copyText(p, notice)}>
      复制
    </Button>
  );
  return (
    <>
      <Card>
        <div className={styles.hstat}>
          <StatusDot tone={dotTone} large />
          <div className={styles.rowText}>
            <b>
              <EditableText
                value={hubName}
                onCommit={(name) => void hubActions.updateHubSettings({ name })}
                disabled={!canEdit}
                title={canEdit ? "点击改名" : undefined}
                className={canEdit ? `${styles.hubName} ${styles.editable}` : styles.hubName}
                inputClassName={styles.hubNameInput}
              />
            </b>
            <small>
              {connection.state === "connected"
                ? `${meta} · ${connection.server.platform} · v${connection.server.version}`
                : meta}
            </small>
            {stopArmed === "stop_hub" ? (
              <small role="alert" className={canRestartLocal ? undefined : styles.warnText}>
                {canRestartLocal
                  ? "停止后将断开所有已连接设备，可在当前机器重新启动。"
                  : "停止后将断开所有设备，无法远程重新启动，只能在 Hub 所在机器重新启动。"}
              </small>
            ) : null}
          </div>
          {localOutdated || canEdit || canStartHere ? (
            <div className={styles.linkActs}>
              {localOutdated ? (
                <Button
                  variant="primary"
                  size="sm"
                  disabled={busy}
                  onClick={() => void hubActions.upgradeLocalHub()}
                >
                  <Icon name="restore" size={14} />
                  {busy ? "重启中…" : "重启换新"}
                </Button>
              ) : null}
              {canEdit ? (
                <Button
                  variant="danger"
                  size="sm"
                  disabled={busy}
                  onClick={() => triggerStop("stop_hub", hubActions.stopHub)}
                >
                  <Icon name="power" size={14} />
                  {stopArmed === "stop_hub" ? "确认停止" : "停止"}
                </Button>
              ) : null}
              {canStartHere ? (
                <Button
                  variant="primary"
                  size="sm"
                  disabled={busy}
                  onClick={() => void hubActions.startHub()}
                >
                  <Icon name="power" size={14} />
                  启动
                </Button>
              ) : null}
            </div>
          ) : null}
        </div>
      </Card>
      <Group title="运行" />
      <Card>
        <Row label="地址">
          <Value>{current?.lanUrls[0]?.replace(/^wss?:\/\/|\/ws$/g, "") ?? "—"}</Value>
        </Row>
        {canAutoStart ? (
          <Row
            label="登录时启动 Hub"
            sub={autoStartBusy ? "正在更新…" : autoStartOn ? "已开启" : "已关闭"}
            hint="仅配置本机系统登录项，不会立即启动或停止 Hub；打开 Link 也不会自动启动 Hub。"
          >
            <Switch
              on={autoStartOn}
              label="登录时启动 Hub"
              disabled={autoStartBusy}
              onChange={(on) => void runGuard("autoStart", () => hubActions.setHubAutoStart(on))}
            />
          </Row>
        ) : null}
        <Row
          label="空闲休眠"
          hint="会话闲置超过该时长，就关闭它在后台的 CLI 进程以节省资源；下次发消息时自动重启并接上原对话。"
        >
          <Select
            value={String(idleMinutes ?? "")}
            disabled={!canEdit || idleMinutes === null}
            groups={[{ options: idleOptions(idleMinutes) }]}
            onChange={(v) => void hubActions.updateHubSettings({ idleMinutes: Number(v) })}
          />
        </Row>
        <Row label="数据目录" sub={server?.data_dir ? homePath(server.data_dir) : "—"} mono>
          {canOpenLocal && server?.data_dir ? (
            <Button size="xs" onClick={() => conn.openLocalPath(server.data_dir)}>
              打开
            </Button>
          ) : (
            copyPath(server?.data_dir, "已复制数据目录路径")
          )}
        </Row>
        <Row label="日志" sub={server?.log_path ? homePath(server.log_path) : "—"} mono>
          {canEdit ? (
            <Button size="xs" onClick={() => setLogOpen(true)}>
              查看
            </Button>
          ) : (
            copyPath(server?.log_path, "已复制日志路径")
          )}
        </Row>
      </Card>
      <Delegation
        providers={providers}
        vendorNames={VENDOR_NAME}
        delegatedModels={delegatedModels}
        ready={idleMinutes !== null}
        canEdit={canEdit}
        busy={busyKey === "delegation"}
        onToggle={(provider, modelId) =>
          void runGuard("delegation", () => hubActions.toggleDelegatedModel(provider, modelId))
        }
        onClear={() => void runGuard("delegation", hubActions.clearDelegatedModels)}
      />
      <ProcessCard online={online} />
      {logOpen ? (
        <ServerLogModal
          logPath={server?.log_path ?? null}
          canOpenLocal={canOpenLocal}
          onClose={() => setLogOpen(false)}
        />
      ) : null}
    </>
  );
}

function ServerLogModal(props: {
  logPath: string | null;
  canOpenLocal: boolean;
  onClose: () => void;
}) {
  const [loading, setLoading] = useState(false);
  const [content, setContent] = useState("");
  const [truncated, setTruncated] = useState(false);
  const [sizeBytes, setSizeBytes] = useState(0);
  const [filter, setFilter] = useState("");
  const preRef = useRef<HTMLPreElement>(null);

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const res = await readServerLog(500);
      setContent(res.content);
      setTruncated(res.truncated);
      setSizeBytes(res.size_bytes);
      requestAnimationFrame(() => {
        if (preRef.current) preRef.current.scrollTop = preRef.current.scrollHeight;
      });
    } catch (err) {
      reportError(err);
    } finally {
      setLoading(false);
    }
  }, []);

  const onCloseRef = useRef(props.onClose);
  onCloseRef.current = props.onClose;

  useEffect(() => {
    void load();
  }, [load]);

  useEffect(() => {
    return registerBackHandler(() => {
      onCloseRef.current();
      return true;
    });
  }, []);

  const filterResult = useMemo(() => {
    const tokens = filter.trim().toLowerCase().split(/\s+/).filter(Boolean);
    if (tokens.length === 0 || !content) {
      return { active: false, text: content, matched: 0, total: 0 };
    }
    const lines = content.split("\n");
    const kept = lines.filter((line) => {
      const lower = line.toLowerCase();
      return tokens.every((tok) => lower.includes(tok));
    });
    return { active: true, text: kept.join("\n"), matched: kept.length, total: lines.length };
  }, [content, filter]);

  const sizeText =
    sizeBytes >= 1024 * 1024
      ? `${(sizeBytes / (1024 * 1024)).toFixed(1)} MB`
      : sizeBytes >= 1024
        ? `${(sizeBytes / 1024).toFixed(1)} KB`
        : `${sizeBytes} B`;

  const displayContent =
    loading && !content
      ? "正在读取日志…"
      : !content
        ? "暂无日志"
        : filterResult.active && filterResult.matched === 0
          ? "无匹配日志行"
          : filterResult.text;

  return (
    <Dialog title="Hub 服务日志" onClose={props.onClose}>
      <div className={styles.logBar}>
        <span className={styles.logMeta}>
          {sizeText}
          {truncated ? " · 仅显示末尾 500 行" : ""}
          {filterResult.active ? ` · 匹配 ${filterResult.matched} / ${filterResult.total} 行` : ""}
        </span>
        <div className={styles.logActs}>
          <Button size="xs" disabled={loading} onClick={() => void load()}>
            {loading ? "读取中…" : "刷新"}
          </Button>
          <Button
            size="xs"
            disabled={!filterResult.text}
            onClick={() => copyText(filterResult.text, "已复制日志")}
          >
            复制
          </Button>
          {props.canOpenLocal && props.logPath ? (
            <Button size="xs" onClick={() => conn.openLocalPath(props.logPath!)}>
              {conn.capabilities().platform === "macos" ? "访达显示" : "打开目录"}
            </Button>
          ) : null}
        </div>
      </div>
      <div className={styles.logFilter}>
        <Icon name="search" size={13} />
        <input
          type="text"
          value={filter}
          placeholder="筛选日志（多关键词用空格分隔）…"
          aria-label="筛选 Hub 服务日志"
          onChange={(e) => setFilter(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Escape" && !isComposing(e) && filter) {
              e.preventDefault();
              e.stopPropagation();
              setFilter("");
            }
          }}
        />
        {filter ? (
          <button
            type="button"
            className={styles.logFilterClear}
            aria-label="清空筛选"
            onClick={() => setFilter("")}
          >
            <Icon name="x" size={12} />
          </button>
        ) : null}
      </div>
      <pre ref={preRef} className={styles.logPre}>
        {displayContent}
      </pre>
    </Dialog>
  );
}

export function LinksPage() {
  const hubId = useMesh((s) => s.hubId);
  const links = useMesh((s) => s.links);
  const currentLink = useMesh((s) => s.currentLink);
  const canEdit =
    useMesh((s) => s.connection.state === "connected") && currentLink?.level === "admin";
  const [pair, setPair] = useState<{ code: string; expiresAt: number } | null>(null);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const { armed, trigger, disarm } = useConfirmAction();
  const now = useNow(pair ? 1000 : links.length > 0 ? 30_000 : null);
  const left = pair ? Math.max(0, Math.round((pair.expiresAt - now) / 1000)) : 0;
  const legacyCount = links.filter((d) => d.level === "write").length;

  useEffect(() => {
    if (pair && left === 0) setPair(null);
  }, [pair, left]);

  useEffect(() => {
    setPair(null);
    setBusyKey(null);
    disarm();
  }, [hubId, canEdit, disarm]);

  const run = async <T,>(key: string, task: () => Promise<T>, onDone?: (res: T) => void) => {
    if (busyKey || !canEdit) return;
    const epoch = conn.currentHubEpoch();
    setBusyKey(key);
    try {
      const res = await task();
      if (conn.isHubEpoch(epoch)) onDone?.(res);
    } finally {
      if (conn.isHubEpoch(epoch)) setBusyKey(null);
    }
  };

  const busy = busyKey !== null;
  const act = (key: string, task: () => Promise<unknown>) => trigger(key, () => run(key, task));
  const extra =
    legacyCount > 0 ? <span className={styles.warnTag}>{legacyCount} 台待升级</span> : null;
  const pairSub =
    currentLink?.level === "write"
      ? "当前为旧版读写 Link（待升级），请由已有平等设备批准升级，或移除后用新配对码重配。"
      : "新配对的手机、平板和电脑与当前设备完全平等，不再区分读写与管理。";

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
                  剩余 {Math.floor(left / 60)}:{String(left % 60).padStart(2, "0")} · 一次性配对码
                </span>
                <span className={styles.spacer} />
                <Button size="xs" onClick={() => copyText(pair.code)}>
                  <Icon name="copy" size={13} />
                  复制
                </Button>
                <IconButton size="sm" title="关闭" onClick={() => setPair(null)}>
                  <Icon name="x" size={14} />
                </IconButton>
              </div>
              <div className={styles.pairCode} title={pair.code}>
                {pair.code}
              </div>
              <div className={styles.pairHint}>
                新配对的手机、平板和电脑权限完全平等；用新客户端扫码或粘贴配对码连接
              </div>
            </div>
          </div>
        ) : (
          <Row label="添加新 Link" sub={pairSub}>
            <div className={styles.linkActs}>
              <Button
                variant="primary"
                size="sm"
                disabled={!canEdit || busy}
                onClick={() =>
                  void run("pair", hubActions.createPairingCode, (res) => res && setPair(res))
                }
              >
                {busyKey === "pair" ? "生成中…" : "生成配对码"}
              </Button>
            </div>
          </Row>
        )}
      </Card>
      <Group title="已配对" extra={extra} />
      <Card>
        {links.length === 0 ? <EmptyRow>无</EmptyRow> : null}
        {links.map((d) => {
          const isSelf = d.id === currentLink?.id;
          const legacy = d.level === "write";
          const ak = `a:${d.id}`;
          const rk = `r:${d.id}`;
          const approving = armed === ak;
          const revoking = armed === rk;
          const sub = approving ? (
            <span className={styles.warnText} role="alert">
              批准后将升级为平等 Link，可管理 Hub 与其他设备，且不可降级。
            </span>
          ) : (
            `${legacy ? "旧版读写 Link · 保持受限，等待已授权设备批准或移除" : "平等 Link"} · 最近在线 ${relAgo(d.last_seen_at, now)}`
          );
          const iconName = /mac|pc|windows/i.test(d.name) ? "monitor" : "phone";
          return (
            <Row
              key={d.id}
              icon={<Icon name={iconName} size={18} className={styles.rowIco} />}
              label={
                <>
                  {d.name}
                  {isSelf ? <Tag accent>本 Link</Tag> : null}
                  {legacy ? <span className={styles.warnTag}>待升级</span> : null}
                </>
              }
              sub={sub}
            >
              {isSelf ? null : (
                <div className={styles.linkActs}>
                  {legacy ? (
                    <Button
                      size="xs"
                      variant={approving ? "primary" : undefined}
                      disabled={!canEdit || busy}
                      onClick={() => act(ak, () => hubActions.approveLinkUpgrade(d.id))}
                    >
                      {busyKey === ak ? "批准中…" : approving ? "确认批准" : "批准升级"}
                    </Button>
                  ) : null}
                  <Button
                    size="xs"
                    variant={revoking ? "danger" : undefined}
                    disabled={!canEdit || busy}
                    onClick={() => act(rk, () => hubActions.revokeLink(d.id))}
                  >
                    {busyKey === rk ? "踢出中…" : revoking ? "确认踢出" : "踢下线"}
                  </Button>
                </div>
              )}
            </Row>
          );
        })}
      </Card>
    </>
  );
}

export function NetworkPage() {
  const { current, online, meta } = useHubStatus();
  const relayUrl = useMesh((s) => s.relayUrl);
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const [draftRelay, setDraftRelay] = useState(relayUrl ?? "");

  useEffect(() => {
    setDraftRelay(relayUrl ?? "");
  }, [relayUrl]);

  const dirty = draftRelay.trim() !== (relayUrl ?? "");
  const canEdit = online && isAdmin;

  return (
    <>
      <Group title="连接" />
      <Card>
        <Row
          label="连接方式"
          sub={meta}
          hint="自动优先直连，无法直连时使用中继。手动指定后，断线也只重试该方式。"
        >
          {current ? (
            <Segmented
              value={current.networkMode}
              options={NETWORK_MODES}
              onChange={(networkMode) => {
                if (networkMode !== current.networkMode)
                  void hubActions.setHubNetwork({ networkMode });
              }}
            />
          ) : (
            <Value>未添加 Hub</Value>
          )}
        </Row>
        {current?.networkMode === "relay_only" && !current.relayUrl ? (
          <Row label="未配置中继地址" sub="请切回自动，连上 Hub 后再配置中继。" />
        ) : null}
        {canEdit ? (
          <>
            <Row
              label="中继地址"
              hint="填写自建 WSS 中继地址（支持 ?token=口令；保存后口令只写不回显），留空保存则关闭远程中继。"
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
                onClick={() => void hubActions.updateHubSettings({ relayUrl: draftRelay.trim() })}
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
    </>
  );
}
