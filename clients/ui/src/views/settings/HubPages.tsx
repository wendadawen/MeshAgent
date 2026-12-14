// 「Hub」设置：Hub 服务、Link 管理、网络与中继。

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
import { Dialog } from "../../components/overlays";
import * as conn from "../../state/connection";
import { reportError } from "../../state/errors";
import { formatBytes, relAgo } from "../../state/format";
import { readServerLog } from "../../state/workspace";
import * as hubActions from "../../state/hubActions";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { copyText } from "../../state/ui";
import { useConfirmAction, useModalBack, useNow } from "../hooks";
import { FilterInput, filterLogLines } from "../workspace/FilterInput";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import { ProcessCard } from "./ProcessCard";
import styles from "./Settings.module.css";

/** 与设置回写一致：去掉查询口令并收掉末尾斜杠，供保存成功后回填草稿。 */
function normalizeRelayDraft(raw: string): string {
  return raw.trim().split("?")[0]?.replace(/\/+$/, "") ?? "";
}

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
  const hubName = useMesh((s) => s.hubName);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const { current, online, localStopped, localOutdated, meta } = useHubStatus();
  const { armed: stopArmed, trigger: triggerStop, disarm: disarmStop } = useConfirmAction();
  const server = connection.state === "connected" ? connection.server : null;
  const isLocal = conn.isOnThisMachine(current);
  const canLocalStart = conn.capabilities().canStartLocalHub;
  const canOpenLocal = Boolean(server && isLocal && conn.canOpenLocalPath());
  const canRestartLocal = isLocal && canLocalStart;
  const canStartHere = localStopped && canLocalStart;
  const dotTone =
    connection.state !== "connected" ? "offline" : connection.via === "relay" ? "relay" : "online";
  const [logOpen, setLogOpen] = useState(false);
  const closeLog = useCallback(() => setLogOpen(false), []);

  useEffect(() => {
    disarmStop();
    setLogOpen(false);
  }, [hubId, online, disarmStop]);
  const copyPath = (p: string | undefined, notice: string) => (
    <Button size="xs" disabled={!p} onClick={() => p && copyText(p, notice)}>
      复制路径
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
                disabled={!online}
                title={online ? "点击改名" : undefined}
                className={online ? `${styles.hubName} ${styles.editable}` : styles.hubName}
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
          {localOutdated || online || canStartHere ? (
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
              {online ? (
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
        <Row label="空闲休眠" hint="超时自动休眠后台进程，下次发消息时恢复。">
          <Select
            value={String(idleMinutes ?? "")}
            disabled={!online || idleMinutes === null}
            groups={[{ options: idleOptions(idleMinutes) }]}
            onChange={(v) => void hubActions.updateHubSettings({ idleMinutes: Number(v) })}
          />
        </Row>
        <Row label="数据目录">
          {canOpenLocal && server?.data_dir ? (
            <Button size="xs" onClick={() => conn.openLocalPath(server.data_dir)}>
              打开
            </Button>
          ) : (
            copyPath(server?.data_dir, "已复制数据目录路径")
          )}
        </Row>
        <Row label="日志">
          {online ? (
            <Button size="xs" onClick={() => setLogOpen(true)}>
              查看
            </Button>
          ) : (
            copyPath(server?.log_path, "已复制日志路径")
          )}
        </Row>
      </Card>
      <ProcessCard online={online} />
      {logOpen ? (
        <ServerLogModal
          logPath={server?.log_path ?? null}
          canOpenLocal={canOpenLocal}
          onClose={closeLog}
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
  const hubId = useMesh((s) => s.hubId);
  const online = useMesh((s) => s.connection.state === "connected");
  const [loading, setLoading] = useState(false);
  const [content, setContent] = useState("");
  const [truncated, setTruncated] = useState(false);
  const [sizeBytes, setSizeBytes] = useState(0);
  const [filter, setFilter] = useState("");
  const preRef = useRef<HTMLPreElement>(null);
  const mountedRef = useRef(true);
  const reqSeqRef = useRef(0);
  const initialHubRef = useRef(hubId);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      reqSeqRef.current += 1;
    };
  }, []);

  useEffect(() => {
    if (hubId !== initialHubRef.current || !online) {
      props.onClose();
    }
  }, [hubId, online, props.onClose]);

  const load = useCallback(async () => {
    const epoch = conn.currentHubEpoch();
    const seq = (reqSeqRef.current += 1);
    setLoading(true);
    try {
      const res = await readServerLog(500);
      if (!mountedRef.current || !conn.isHubEpoch(epoch) || reqSeqRef.current !== seq) return;
      setContent(res.content);
      setTruncated(res.truncated);
      setSizeBytes(res.size_bytes);
      requestAnimationFrame(() => {
        if (mountedRef.current && preRef.current) {
          preRef.current.scrollTop = preRef.current.scrollHeight;
        }
      });
    } catch (err) {
      if (mountedRef.current && conn.isHubEpoch(epoch) && reqSeqRef.current === seq) {
        reportError(err);
      }
    } finally {
      if (mountedRef.current && conn.isHubEpoch(epoch) && reqSeqRef.current === seq) {
        setLoading(false);
      }
    }
  }, []);

  useModalBack(props.onClose);
  useEffect(() => {
    void load();
  }, [load]);

  const filterResult = useMemo(() => filterLogLines(content, filter), [content, filter]);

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
          {formatBytes(sizeBytes)}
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
      <FilterInput
        className={styles.logFilter}
        value={filter}
        placeholder="筛选日志…"
        ariaLabel="筛选 Hub 服务日志"
        clearLabel="清空筛选"
        onChange={setFilter}
      />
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
  const online = useMesh((s) => s.connection.state === "connected");
  const [pair, setPair] = useState<{ code: string; expiresAt: number } | null>(null);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const { armed, trigger, disarm } = useConfirmAction();
  const now = useNow(pair ? 1000 : links.length > 0 ? 30_000 : null);
  const left = pair ? Math.max(0, Math.round((pair.expiresAt - now) / 1000)) : 0;

  useEffect(() => {
    if (pair && left === 0) setPair(null);
  }, [pair, left]);

  useEffect(() => {
    setPair(null);
    setBusyKey(null);
    disarm();
  }, [hubId, online, disarm]);

  const run = async <T,>(key: string, task: () => Promise<T>, onDone?: (res: T) => void) => {
    if (busyKey || !online) return;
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
                  剩余 {Math.floor(left / 60)}:{String(left % 60).padStart(2, "0")}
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
            </div>
          </div>
        ) : (
          <Row label="添加新 Link">
            <Button
              variant="primary"
              size="sm"
              disabled={!online || busy}
              onClick={() =>
                void run("pair", hubActions.createPairingCode, (res) => res && setPair(res))
              }
            >
              {busyKey === "pair" ? "生成中…" : "生成配对码"}
            </Button>
          </Row>
        )}
      </Card>
      <Group title="已配对" />
      <Card>
        {links.length === 0 ? <EmptyRow>无</EmptyRow> : null}
        {links.map((d) => {
          const isSelf = currentLink !== null && d.id === currentLink.id;
          const rk = `r:${d.id}`;
          const revoking = armed === rk;
          const sub = `最近在线 ${relAgo(d.last_seen_at, now)}`;
          const iconName = /mac|pc|windows/i.test(d.name) ? "monitor" : "phone";
          return (
            <Row
              key={d.id}
              icon={<Icon name={iconName} size={18} className={styles.rowIco} />}
              label={
                <>
                  {d.name}
                  {isSelf ? <Tag accent>本 Link</Tag> : null}
                </>
              }
              sub={sub}
            >
              {!currentLink || isSelf ? null : (
                <Button
                  size="xs"
                  variant={revoking ? "danger" : undefined}
                  disabled={!online || busy}
                  onClick={() => act(rk, () => hubActions.revokeLink(d.id))}
                >
                  {busyKey === rk ? "踢出中…" : revoking ? "确认踢出" : "踢下线"}
                </Button>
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
  const hubId = current?.hubId ?? null;
  const relayUrl = useMesh((s) => s.relayUrl);
  const savedRelay = online ? (relayUrl ?? "") : (current?.relayUrl ?? "");
  const [draftRelay, setDraftRelay] = useState(savedRelay);
  const [saving, setSaving] = useState(false);
  const mountedRef = useRef(true);
  const saveSeqRef = useRef(0);
  const savedRelayRef = useRef(savedRelay);
  savedRelayRef.current = savedRelay;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // 只在切换 Hub 时重置草稿。连接抖动与远端回写不覆盖未保存内容，也不作废在途保存序号。
  useEffect(() => {
    saveSeqRef.current += 1;
    setDraftRelay(savedRelayRef.current);
    setSaving(false);
  }, [hubId]);

  const dirty = draftRelay.trim() !== savedRelay;

  const saveRelay = async () => {
    if (!dirty || saving) return;
    const next = draftRelay.trim();
    const normalized = normalizeRelayDraft(next);
    const epoch = conn.currentHubEpoch();
    const targetHubId = hubId;
    const seq = (saveSeqRef.current += 1);
    setSaving(true);
    try {
      if (online) {
        const ok = await hubActions.updateHubSettings({ relayUrl: next });
        if (ok && mountedRef.current && conn.isHubEpoch(epoch) && saveSeqRef.current === seq) {
          setDraftRelay(normalized);
        }
      } else {
        await hubActions.setHubNetwork({ relayUrl: next });
        if (
          mountedRef.current &&
          useMesh.getState().hubId === targetHubId &&
          saveSeqRef.current === seq
        ) {
          setDraftRelay(normalized);
        }
      }
    } finally {
      if (mountedRef.current && saveSeqRef.current === seq) setSaving(false);
    }
  };

  return (
    <>
      <Group title="连接" />
      <Card>
        <Row label="连接方式" sub={meta} hint="自动优先局域网直连，不通时走中继。">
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
          <Row label="未配置中继地址" sub="切回自动或填写中继地址后保存。" />
        ) : null}
        {current ? (
          <>
            <Row
              label="中继地址"
              hint={
                online
                  ? "自建 WSS 中继地址，支持 ?token= 口令；留空关闭。"
                  : "离线时仅修改本机连接地址并重连。"
              }
            >
              <Value tone={savedRelay ? undefined : "off"}>
                {savedRelay ? (online ? "已启用" : "仅本机") : "未配置"}
              </Value>
            </Row>
            <div className={styles.row}>
              <TextInput
                grow
                disabled={saving}
                value={draftRelay}
                onChange={(e) => setDraftRelay(e.target.value)}
                placeholder="wss://relay.example.com"
              />
              <Button
                variant="primary"
                size="sm"
                disabled={!dirty || saving}
                onClick={() => void saveRelay()}
              >
                {saving ? "保存中…" : "保存"}
              </Button>
            </div>
          </>
        ) : (
          <Row label="中继地址">
            <Value tone="off">未配置</Value>
          </Row>
        )}
      </Card>
    </>
  );
}
