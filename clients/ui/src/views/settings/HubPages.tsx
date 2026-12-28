// 「Hub」设置：Hub 服务、Link 管理、网络与中继。

import { create as createQr } from "qrcode";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import {
  Button,
  IconButton,
  Segmented,
  Select,
  StatusDot,
  Tag,
  TextInput,
} from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import * as conn from "../../state/connection";
import { normalizeRelayUrl, relAgo } from "../../lib/format";
import * as hubActions from "../../state/hubActions";
import { isOnThisMachine } from "../../state/localHub";
import { isInteractive } from "../../state/reconnectGrace";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { copyText } from "../../state/ui";
import { useConfirmAction, useHubActionLock, useNow } from "../hooks";
import { useMountedRef } from "../../components/asyncHooks";
import { Card, EmptyRow, Group, NETWORK_MODE_OPTIONS, Row, Value } from "./parts";
import { ProcessCard } from "./ProcessCard";
import { validateRelayUrl } from "./relayUrl";
import { ServerLogModal } from "./ServerLogModal";
import { StorageCard } from "./StorageCard";
import hubStyles from "./HubPages.module.css";
import styles from "./Settings.module.css";

function QrCode(props: { value: string; label?: string }) {
  const qr = useMemo(() => {
    if (!props.value) return null;
    try {
      const m = createQr(props.value, { errorCorrectionLevel: "M" }).modules;
      const cmds: string[] = [];
      for (let y = 0; y < m.size; y += 1) {
        for (let x = 0; x < m.size; x += 1) {
          if (m.data[y * m.size + x]) cmds.push(`M${x} ${y}h1v1h-1z`);
        }
      }
      return { size: m.size, path: cmds.join("") };
    } catch {
      return null;
    }
  }, [props.value]);
  if (!qr) return null;
  return (
    <div className={hubStyles.qrBox} role="img" aria-label={props.label ?? "二维码"}>
      <svg
        className={hubStyles.qrSvg}
        viewBox={`0 0 ${qr.size} ${qr.size}`}
        xmlns="http://www.w3.org/2000/svg"
      >
        <path className={hubStyles.qrFg} d={qr.path} />
      </svg>
    </div>
  );
}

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
  const { current, online, localStopped, localOutdated, meta, tone: dotTone } = useHubStatus();
  const { armed: stopArmed, trigger: triggerStop, disarm: disarmStop } = useConfirmAction();
  const server = connection.state === "connected" ? connection.server : null;
  const isLocal = isOnThisMachine(current);
  const canLocalStart = conn.capabilities().canStartLocalHub;
  const canOpenLocal = Boolean(server && isLocal && conn.canOpenLocalPath());
  const canRestartLocal = isLocal && canLocalStart;
  const canStartHere = localStopped && canLocalStart;
  const [editingName, setEditingName] = useState(false);
  const [logOpen, setLogOpen] = useState(false);
  const [stopping, setStopping] = useState(false);
  const stoppingRef = useRef(false);
  const mountedRef = useMountedRef();
  const actionBusy = busy || stopping;
  const closeLog = useCallback(() => setLogOpen(false), []);

  useEffect(() => {
    disarmStop();
    setLogOpen(false);
    stoppingRef.current = false;
    setStopping(false);
  }, [hubId, online, disarmStop]);
  const copyPath = (p: string | undefined, notice: string) => (
    <Button size="xs" disabled={!p} onClick={() => p && copyText(p, notice)}>
      复制路径
    </Button>
  );
  return (
    <>
      <Card>
        <div className={hubStyles.hstat}>
          <StatusDot tone={dotTone} large />
          <div className={styles.rowText}>
            <b className={hubStyles.hubNameRow}>
              <EditableText
                key={hubId ?? "none"}
                value={hubName}
                onCommit={(name) => {
                  if (useMesh.getState().hubId !== hubId) return;
                  void hubActions.updateHubSettings({ name });
                }}
                disabled={!online}
                onEditingChange={setEditingName}
                title={online ? "点击改名" : undefined}
                className={online ? `${hubStyles.hubName} ${styles.editable}` : hubStyles.hubName}
                inputClassName={hubStyles.hubNameInput}
              />
              {online && !editingName ? (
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
            </b>
            <small>
              {connection.state === "connected"
                ? `${meta} · ${connection.server.platform} · v${connection.server.version}`
                : meta}
            </small>
            {stopArmed === "stop_hub" ? (
              <small role="alert" className={canRestartLocal ? undefined : hubStyles.warnText}>
                {canRestartLocal
                  ? "停止后将断开所有已连接 Link，可在当前机器重新启动。"
                  : "停止后将断开所有 Link，无法远程重新启动，只能在 Hub 所在机器重新启动。"}
              </small>
            ) : null}
          </div>
          {localOutdated || online || canStartHere ? (
            <div className={hubStyles.linkActs}>
              {localOutdated ? (
                <Button
                  variant="primary"
                  size="sm"
                  disabled={actionBusy}
                  onClick={() => {
                    if (stoppingRef.current) return;
                    void hubActions.upgradeLocalHub();
                  }}
                >
                  <Icon name="restore" size={14} />
                  {busy ? "重启中…" : "重启换新"}
                </Button>
              ) : null}
              {online ? (
                <Button
                  variant="danger"
                  size="sm"
                  disabled={actionBusy}
                  onClick={() =>
                    triggerStop("stop_hub", async () => {
                      if (stoppingRef.current) return;
                      stoppingRef.current = true;
                      setStopping(true);
                      try {
                        await hubActions.stopHub();
                      } finally {
                        stoppingRef.current = false;
                        if (mountedRef.current) setStopping(false);
                      }
                    })
                  }
                >
                  <Icon name="power" size={14} />
                  {stopping ? "停止中…" : stopArmed === "stop_hub" ? "确认停止" : "停止"}
                </Button>
              ) : null}
              {canStartHere ? (
                <Button
                  variant="primary"
                  size="sm"
                  disabled={actionBusy}
                  onClick={() => {
                    if (stoppingRef.current) return;
                    void hubActions.startHub();
                  }}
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
            title="空闲休眠"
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
          <Button size="xs" disabled={!online} onClick={() => setLogOpen(true)}>
            查看
          </Button>
        </Row>
      </Card>
      <ProcessCard online={online} />
      <StorageCard online={online} />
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

export function LinksPage() {
  const hubId = useMesh((s) => s.hubId);
  const links = useMesh((s) => s.links);
  const currentLink = useMesh((s) => s.currentLink);
  const connection = useMesh((s) => s.connection);
  const online = connection.state === "connected";
  const revoked = connection.state === "disconnected" && connection.reason?.code === "unauthorized";
  const interactive = useMesh(isInteractive);
  const [pair, setPair] = useState<{ code: string; expiresAt: number } | null>(null);
  const [pairError, setPairError] = useState<string | null>(null);
  const actionLock = useHubActionLock<string>();
  const wasOnlineRef = useRef(online);
  const linksLenRef = useRef(links.length);
  linksLenRef.current = links.length;
  const { armed, trigger, disarm } = useConfirmAction();
  const now = useNow(pair ? 1000 : links.length > 0 ? 30_000 : null);
  const left = pair ? Math.max(0, Math.round((pair.expiresAt - now) / 1000)) : 0;

  useEffect(() => {
    if (pair && left === 0) setPair(null);
  }, [pair, left]);

  // 仅在切换 Hub 或撤销断线时清空仍有效的配对码与动作锁；瞬时失去 interactive 不销毁配对码。
  useEffect(() => {
    actionLock.reset();
    setPair(null);
    setPairError(null);
  }, [hubId, actionLock.reset]);

  useEffect(() => {
    if (revoked) {
      actionLock.reset();
      setPair(null);
      setPairError(null);
    }
  }, [revoked, actionLock.reset]);

  useEffect(() => {
    disarm();
  }, [hubId, interactive, disarm]);

  // 仅在列表尚未同步或刚从离线恢复时补拉，避免直达已同步的 LinksPage 重复发送 list_links。
  useEffect(() => {
    const reconnected = !wasOnlineRef.current && online;
    wasOnlineRef.current = online;
    if (online && currentLink && (reconnected || linksLenRef.current === 0)) {
      void hubActions.refreshLinks();
    }
  }, [online, currentLink?.id]);

  const run = async <T,>(key: string, task: () => Promise<T>, onDone?: (res: T) => void) => {
    if (!online) return;
    await actionLock.run(key, task, onDone);
  };

  const { busyKey, busy } = actionLock;
  const act = (key: string, task: () => Promise<unknown>) => trigger(key, () => run(key, task));

  return (
    <>
      <Group title="配对" />
      <Card>
        {pair && left > 0 ? (
          <div className={hubStyles.pairCard}>
            <QrCode value={pair.code} label="Hub 配对二维码" />
            <div className={hubStyles.pairBody}>
              <div className={hubStyles.pairHead}>
                <span className={hubStyles.pairMeta}>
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
              <div className={hubStyles.pairCode} title={pair.code}>
                {pair.code}
              </div>
            </div>
          </div>
        ) : (
          <Row
            label="添加新 Link"
            sub={
              pairError ? (
                <span role="alert" className={hubStyles.warnText}>
                  {pairError}
                </span>
              ) : undefined
            }
          >
            <Button
              variant="primary"
              size="sm"
              disabled={!online || busy}
              onClick={() =>
                void run("pair", hubActions.createPairingCode, (res) => {
                  if (!res) return;
                  if (!Number.isFinite(res.expiresAt) || res.expiresAt <= Date.now()) {
                    setPair(null);
                    setPairError("配对码已过期，请检查本机与 Hub 时钟同步后重试");
                    return;
                  }
                  setPairError(null);
                  setPair(res);
                })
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
                  <span className={hubStyles.linkName}>{d.name}</span>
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

export function NetworkPage(props: { onDirtyChange?: (dirty: boolean) => void }) {
  const { onDirtyChange } = props;
  const { current, online, meta } = useHubStatus();
  const hubId = current?.hubId ?? null;
  const relayUrl = useMesh((s) => s.relayUrl);
  const savedRelay = online ? (relayUrl ?? "") : (current?.relayUrl ?? "");
  // null 表示用户尚未编辑，输入框实时跟随服务端/本机最新保存值，避免异步同步后误进入脏态。
  const [draftRelay, setDraftRelay] = useState<string | null>(null);
  const [relayError, setRelayError] = useState<string | null>(null);
  const saveLock = useHubActionLock<"save" | "mode">();
  const ime = useCompositionGuard();

  // 只在切换 Hub 时重置草稿。连接抖动与远端回写不覆盖未保存内容，也不作废在途保存序号。
  useEffect(() => {
    saveLock.reset();
    ime.reset();
    setDraftRelay(null);
    setRelayError(null);
  }, [hubId, saveLock.reset, ime.reset]);

  const saving = saveLock.busy;
  const inputValue = draftRelay ?? savedRelay;
  const dirty = draftRelay !== null && draftRelay.trim() !== savedRelay;

  useEffect(() => {
    onDirtyChange?.(dirty);
  }, [dirty, onDirtyChange]);

  useEffect(
    () => () => {
      onDirtyChange?.(false);
    },
    [onDirtyChange],
  );

  const saveRelay = async () => {
    if (!dirty || draftRelay === null) return;
    const next = draftRelay.trim();
    const invalid = validateRelayUrl(next);
    if (invalid) {
      setRelayError(invalid);
      return;
    }
    setRelayError(null);
    const normalized = normalizeRelayUrl(next);
    const targetHubId = hubId;
    const settleSavedDraft = () => {
      const s = useMesh.getState();
      const hub = s.hubs.find((h) => h.hubId === s.hubId);
      const latestSaved =
        s.connection.state === "connected" ? (s.relayUrl ?? "") : (hub?.relayUrl ?? "");
      setDraftRelay(
        latestSaved === normalized || normalizeRelayUrl(latestSaved) === normalized
          ? null
          : normalized,
      );
    };
    if (online) {
      await saveLock.run(
        "save",
        () => hubActions.updateHubSettings({ relayUrl: next }),
        (ok) => {
          if (ok) settleSavedDraft();
        },
      );
    } else {
      await saveLock.run(
        "save",
        async () => {
          const ok = Boolean(await hubActions.setHubNetwork({ relayUrl: next }));
          if (ok) return true;
          // 离线保存时 setHubNetwork 内部重连必然失败返 false；若本机列表已落盘则仍应清掉明文草稿。
          const hub = useMesh.getState().hubs.find((h) => h.hubId === targetHubId);
          const storedNormalized = normalizeRelayUrl(hub?.relayUrl);
          return (
            hub !== undefined &&
            storedNormalized === normalized &&
            storedNormalized !== normalizeRelayUrl(savedRelay)
          );
        },
        (ok) => {
          if (ok && useMesh.getState().hubId === targetHubId) settleSavedDraft();
        },
        { guardEpoch: false },
      );
    }
  };

  return (
    <>
      <Group title="连接" />
      <Card>
        <Row label="连接方式" sub={meta} hint="自动优先局域网直连，不通时走中继。" stacked>
          {current ? (
            <Segmented
              value={current.networkMode}
              options={NETWORK_MODE_OPTIONS}
              disabled={saveLock.busy}
              onChange={(networkMode) => {
                if (networkMode !== current.networkMode && saveLock.busyKeyRef.current === null) {
                  void saveLock.run(
                    "mode",
                    () => hubActions.setHubNetwork({ networkMode }),
                    undefined,
                    { guardEpoch: false },
                  );
                }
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
                value={inputValue}
                onChange={(e) => {
                  setDraftRelay(e.target.value);
                  if (relayError) setRelayError(null);
                }}
                onCompositionStart={ime.onCompositionStart}
                onCompositionEnd={ime.onCompositionEnd}
                onKeyDown={(e) => {
                  if (ime.shouldIgnoreKeyDown(e)) return;
                  if (e.key === "Enter" && dirty && !saving) {
                    e.preventDefault();
                    void saveRelay();
                  }
                }}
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
            {relayError ? (
              <div className={styles.row}>
                <span role="alert" className={hubStyles.relayErr}>
                  {relayError}
                </span>
              </div>
            ) : null}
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
