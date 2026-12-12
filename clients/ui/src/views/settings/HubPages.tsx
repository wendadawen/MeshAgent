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
  Tag,
  TextInput,
} from "../../components/controls";
import { isComposing } from "../../components/keys";
import { Dialog } from "../../components/overlays";
import { registerBackHandler } from "../../state/back";
import {
  canOpenLocalPath,
  capabilities,
  currentHubEpoch,
  isOnThisMachine,
  openLocalPath,
} from "../../state/connection";
import { reportError } from "../../state/errors";
import { homePath, relAgo, VENDOR_NAME } from "../../state/format";
import { readServerLog } from "../../state/workspace";
import {
  clearDelegatedModels,
  createPairingCode,
  refreshDelegation,
  revokeLink,
  setHubNetwork,
  startHub,
  stopHub,
  syncDelegation,
  toggleDelegatedModel,
  updateHubSettings,
  updateLinkLevel,
  upgradeLocalHub,
  useDelegation,
  type DelegatedModelsMap,
} from "../../state/hubActions";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { LinkLevel } from "../../state/types";
import { copyText } from "../../state/ui";
import { useConfirmAction, useNow } from "../hooks";
import { Delegation } from "./Delegation";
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
  const hubId = useMesh((s) => s.hubId);
  const connection = useMesh((s) => s.connection);
  const busy = useMesh((s) => s.localHubBusy);
  const hubName = useMesh((s) => s.hubName);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const { current, online, localStopped, localOutdated, meta } = useHubStatus();
  const stopConfirm = useConfirmAction();
  const canEdit = online && isAdmin;
  const server = connection.state === "connected" ? connection.server : null;
  const dataDirText = server?.data_dir ? homePath(server.data_dir) : "—";
  const logPathText = server?.log_path ? homePath(server.log_path) : "—";
  const canOpenLocal = Boolean(server && isOnThisMachine(current) && canOpenLocalPath());
  const [logOpen, setLogOpen] = useState(false);
  return (
    <>
      <Card>
        <div className={styles.hstat}>
          <StatusDot
            tone={
              connection.state === "connected"
                ? connection.via === "relay"
                  ? "relay"
                  : "online"
                : "offline"
            }
            large
          />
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
                ? `${meta} · ${connection.server.platform} · v${connection.server.version}`
                : meta}
            </small>
            {stopConfirm.armed === "stop_hub" && !canOpenLocal ? (
              <small role="alert">停止后将断开所有设备，只能在 Hub 所在电脑重新启动。</small>
            ) : null}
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
            <Button
              variant="danger"
              size="sm"
              disabled={busy}
              onClick={() => stopConfirm.trigger("stop_hub", () => stopHub())}
            >
              <Icon name="power" size={14} />
              {stopConfirm.armed === "stop_hub" ? "确认停止" : "停止"}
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
        <Row label="数据目录" sub={dataDirText} mono>
          {canOpenLocal && server?.data_dir ? (
            <Button size="xs" onClick={() => openLocalPath(server.data_dir)}>
              打开
            </Button>
          ) : (
            <Button
              size="xs"
              disabled={!server?.data_dir}
              onClick={() => server?.data_dir && copyText(server.data_dir, "已复制数据目录路径")}
            >
              复制
            </Button>
          )}
        </Row>
        <Row label="日志" sub={logPathText} mono>
          {canEdit ? (
            <Button size="xs" onClick={() => setLogOpen(true)}>
              查看
            </Button>
          ) : (
            <Button
              size="xs"
              disabled={!server?.log_path}
              onClick={() => server?.log_path && copyText(server.log_path, "已复制日志路径")}
            >
              复制
            </Button>
          )}
        </Row>
      </Card>
      <HubDelegation hubId={hubId} online={online} canEdit={canEdit} />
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

const EMPTY_DELEGATED: DelegatedModelsMap = {};

function HubDelegation(props: { hubId: string | null; online: boolean; canEdit: boolean }) {
  const providers = useMesh((s) => s.providers);
  const d = useDelegation();

  useEffect(() => {
    void syncDelegation(props.hubId, props.online);
  }, [props.hubId, props.online]);

  const sameTarget =
    props.hubId !== null && d.hubId === props.hubId && d.epoch === currentHubEpoch();
  const ready = sameTarget && d.loaded;

  return (
    <Delegation
      key={props.hubId ?? "none"}
      providers={providers}
      vendorNames={VENDOR_NAME}
      delegatedModels={ready ? d.delegatedModels : EMPTY_DELEGATED}
      online={props.online}
      canEdit={props.canEdit}
      ready={ready}
      loading={sameTarget && d.loading}
      saving={sameTarget && d.saving}
      refreshing={sameTarget && d.refreshing}
      loadError={sameTarget ? d.loadError : null}
      saveError={sameTarget ? d.saveError : null}
      onToggle={(provider, modelId) => void toggleDelegatedModel(provider, modelId)}
      onClear={() => void clearDelegatedModels()}
      onRefresh={() => void refreshDelegation()}
      onRetry={() => void syncDelegation(props.hubId, props.online)}
    />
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
            <Button size="xs" onClick={() => openLocalPath(props.logPath!)}>
              {capabilities().platform === "macos" ? "访达显示" : "打开目录"}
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
  const links = useMesh((s) => s.links);
  const selfId = useMesh((s) => s.currentLink?.id);
  const online = useMesh((s) => s.connection.state === "connected");
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const canEdit = online && isAdmin;
  const [level, setLevel] = useState<LinkLevel>("write");
  const [issuing, setIssuing] = useState(false);
  const [pair, setPair] = useState<{ code: string; expiresAt: number; level: LinkLevel } | null>(
    null,
  );
  const revokeConfirm = useConfirmAction();
  const now = useNow(pair ? 1000 : links.length > 0 ? 30_000 : null);
  const left = pair ? Math.max(0, Math.round((pair.expiresAt - now) / 1000)) : 0;

  useEffect(() => {
    if (pair && left === 0) setPair(null);
  }, [pair, left]);

  const issue = async () => {
    if (issuing) return;
    setIssuing(true);
    try {
      const res = await createPairingCode(level);
      if (res) setPair({ ...res, level });
    } finally {
      setIssuing(false);
    }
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
                <IconButton size="sm" title="关闭" onClick={() => setPair(null)}>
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
            <Button
              variant="primary"
              size="sm"
              disabled={!canEdit || issuing}
              onClick={() => void issue()}
            >
              {issuing ? "生成中…" : "生成配对码"}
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
              <Button
                size="xs"
                variant={revokeConfirm.armed === d.id ? "danger" : undefined}
                disabled={!canEdit}
                onClick={() => revokeConfirm.trigger(d.id, () => revokeLink(d.id))}
              >
                {revokeConfirm.armed === d.id ? "确认踢出" : "踢下线"}
              </Button>
            )}
          </Row>
        ))}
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
              options={
                [
                  ["auto", "自动"],
                  ["lan_only", "仅局域网"],
                  ["relay_only", "仅中继"],
                ] as const
              }
              onChange={(networkMode) => {
                if (networkMode !== current.networkMode) void setHubNetwork({ networkMode });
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
    </>
  );
}
