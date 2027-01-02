// 「Hub」设置：Link 管理、网络与中继（Hub 服务页由 HubServicePage.tsx 承载）。

import { create as createQr } from "qrcode";
import { useEffect, useMemo, useRef, useState } from "react";
import type { HubNetworkDiagnostics } from "../../bridge/interface";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Segmented, Tag, TextInput } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { Dialog } from "../../components/overlays";
import { relAgo } from "../../lib/format";
import * as hubActions from "../../state/hubActions";
import { isInteractive } from "../../state/reconnectGrace";
import { canDiagnoseHubNetwork, diagnoseHubNetwork } from "../../state/rpc";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { copyText } from "../../state/ui";
import { useConfirmAction, useHubActionLock, useModalBack, useNow } from "../hooks";
import { Card, EmptyRow, Field, Group, NETWORK_MODE_OPTIONS, Row, Value } from "./parts";
/** 中继地址提交前校验（与服务端 crates/transport validate_relay_url 规则一致；空串允许清空）。 */
export function validateRelayUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (/[\u0000-\u0020\u007f]/.test(trimmed)) return "中继地址不能包含空白或控制字符";
  if (trimmed.includes("#")) return "中继地址不允许包含 # 片段";
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return "中继地址格式或端口非法";
  }
  if (parsed.protocol !== "wss:" && parsed.protocol !== "ws:") {
    return "中继地址必须以 wss:// 或 ws:// 开头";
  }
  if (!parsed.hostname) return "中继地址缺少有效主机名";
  if (parsed.username || parsed.password) {
    return "中继地址不允许包含 user:pass@ 凭据，请使用 ?token= 参数";
  }
  return null;
}
import hubStyles from "./HubPages.module.css";
import styles from "./Settings.module.css";

export { HubServicePage } from "./HubServicePage";

function QrCode(props: { value: string; label?: string }) {
  const qr = useMemo(() => {
    if (!props.value) return null;
    for (const errorCorrectionLevel of ["M", "L"] as const) {
      try {
        const m = createQr(props.value, { errorCorrectionLevel }).modules;
        const cmds: string[] = [];
        for (let y = 0; y < m.size; y += 1) {
          for (let x = 0; x < m.size; x += 1) {
            if (m.data[y * m.size + x]) cmds.push(`M${x} ${y}h1v1h-1z`);
          }
        }
        return { size: m.size, path: cmds.join("") };
      } catch {
        // 超容量时降级为较低纠错等级 L 重试；仍超限则交由下方文字占位提示。
      }
    }
    return null;
  }, [props.value]);
  if (!props.value) return null;
  if (!qr) {
    return (
      <div className={hubStyles.qrFallback} role="note">
        配对码过长，请直接复制
      </div>
    );
  }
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

export function LinksPage() {
  const hubId = useMesh((s) => s.hubId);
  const links = useMesh((s) => s.links);
  const currentLink = useMesh((s) => s.currentLink);
  const connection = useMesh((s) => s.connection);
  const online = connection.state === "connected";
  const revoked = connection.state === "disconnected" && connection.reason?.code === "unauthorized";
  const interactive = useMesh(isInteractive);
  const [pair, setPair] = useState<{ code: string; expiresAt: number; known: Set<string> } | null>(
    null,
  );
  const [pairError, setPairError] = useState<string | null>(null);
  const actionLock = useHubActionLock<string>();
  const wasOnlineRef = useRef(online);
  const linksLenRef = useRef(links.length);
  linksLenRef.current = links.length;
  const { armed, trigger, disarm } = useConfirmAction();
  const now = useNow(pair ? 1000 : links.length > 0 ? 30_000 : null);
  const left = pair ? Math.max(0, Math.round((pair.expiresAt - now) / 1000)) : 0;

  useEffect(() => {
    if (pair && (left === 0 || links.some((link) => !pair.known.has(link.id)))) setPair(null);
  }, [pair, left, links]);

  // 短暂断线时保留配对码。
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
                  setPair({ ...res, known: new Set(links.map((link) => link.id)) });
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

export function NetworkPage() {
  const { current, online, meta } = useHubStatus();
  const hubId = current?.hubId ?? null;
  const relayUrl = useMesh((s) => s.relayUrl);
  const savedRelay = (online ? relayUrl : current?.relayUrl) ?? "";
  const [editingRelay, setEditingRelay] = useState(false);
  const [diag, setDiag] = useState<HubNetworkDiagnostics | null>(null);
  const modeLock = useHubActionLock<"mode">();
  const diagLock = useHubActionLock<"diagnose">();

  // 诊断结果只属于当时那台 Hub。
  useEffect(() => {
    diagLock.reset();
    modeLock.reset();
    setDiag(null);
    setEditingRelay(false);
  }, [hubId, diagLock.reset, modeLock.reset]);

  return (
    <>
      <Group title="连接" />
      <Card>
        <Row label="连接方式" sub={meta} hint="优先局域网，不通走中继" stacked>
          {current ? (
            <Segmented
              value={current.networkMode}
              options={NETWORK_MODE_OPTIONS}
              disabled={modeLock.busy}
              onChange={(networkMode) => {
                if (networkMode !== current.networkMode) {
                  void modeLock.run(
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
        {current ? (
          <>
            <Row label="中继地址" onClick={() => setEditingRelay(true)}>
              <Value tone={savedRelay ? undefined : "off"}>{savedRelay || "未配置"}</Value>
            </Row>
            {canDiagnoseHubNetwork() ? (
              <>
                <Row
                  label="连接诊断"
                  sub={diag ? diag.summary : "检测同网段发现、局域网直连与中继连通性"}
                >
                  <Button
                    size="sm"
                    disabled={diagLock.busy}
                    onClick={() =>
                      void diagLock.run(
                        "diagnose",
                        () => diagnoseHubNetwork(current.hubId),
                        (report) => {
                          if (report) setDiag(report);
                        },
                      )
                    }
                  >
                    {diagLock.busy ? "诊断中…" : diag ? "重新诊断" : "开始诊断"}
                  </Button>
                </Row>
                {diag ? (
                  <div className={hubStyles.diagList} role="region" aria-label="网络连接诊断结果">
                    <div className={hubStyles.diagRow}>
                      <span className={hubStyles.diagKind}>同网段发现</span>
                      <span
                        className={
                          diag.udpDiscovered.length > 0 ? hubStyles.diagOk : hubStyles.diagMuted
                        }
                      >
                        {diag.udpDiscovered.length > 0
                          ? `已发现 ${diag.udpDiscovered.join("、")}`
                          : "未收到广播回应"}
                      </span>
                    </div>
                    {diag.routes.map((route) => (
                      <div key={`${route.via}:${route.target}`} className={hubStyles.diagRow}>
                        <span className={hubStyles.diagKind}>
                          {route.via === "lan" ? "局域网" : "中继"}
                        </span>
                        <span className={hubStyles.diagTarget}>{route.target}</span>
                        <span
                          className={route.status === "ok" ? hubStyles.diagOk : hubStyles.diagFail}
                        >
                          {route.status === "ok"
                            ? `正常 · ${route.latencyMs ?? 0} ms`
                            : (route.detail ?? "不可达")}
                        </span>
                      </div>
                    ))}
                  </div>
                ) : null}
              </>
            ) : null}
          </>
        ) : null}
      </Card>
      {editingRelay ? (
        <RelayDialog saved={savedRelay} online={online} onClose={() => setEditingRelay(false)} />
      ) : null}
    </>
  );
}

/** 在线时改的是 Hub 的中继；离线时只能改本 Link 用来连接的地址。 */
function RelayDialog(props: { saved: string; online: boolean; onClose: () => void }) {
  const { saved, online, onClose } = props;
  const [url, setUrl] = useState(saved);
  const [error, setError] = useState<string | null>(null);
  const lock = useHubActionLock<"save">();
  const ime = useCompositionGuard();
  useModalBack(() => !lock.busy && onClose());
  const submit = () => {
    const next = url.trim();
    if (next === saved) return onClose();
    // 口令由 Hub 保存，离线时存不进去，不能悄悄丢掉。
    const invalid =
      validateRelayUrl(next) ??
      (!online && /[?&]token=/i.test(next) ? "连上 Hub 后才能保存 token" : null);
    setError(invalid);
    if (invalid) return;
    void lock.run(
      "save",
      () =>
        online
          ? hubActions.updateHubSettings({ relayUrl: next })
          : hubActions.setHubNetwork({ relayUrl: next }),
      (ok) => {
        if (ok) onClose();
      },
      { guardEpoch: false },
    );
  };
  return (
    <Dialog
      title={online ? "中继地址" : "中继地址（仅本 Link）"}
      narrow
      closeDisabled={lock.busy}
      onClose={onClose}
      footer={
        <>
          <Button disabled={lock.busy} onClick={onClose}>
            取消
          </Button>
          <Button variant="primary" disabled={lock.busy} onClick={submit}>
            {lock.busy ? "保存中…" : "保存"}
          </Button>
        </>
      }
    >
      <Field error={error}>
        <TextInput
          autoFocus
          aria-label="中继地址"
          value={url}
          disabled={lock.busy}
          placeholder="wss://relay.example.com?token=…"
          onChange={(e) => {
            setUrl(e.target.value);
            setError(null);
          }}
          onCompositionStart={ime.onCompositionStart}
          onCompositionEnd={ime.onCompositionEnd}
          onKeyDown={(e) => {
            if (!ime.shouldIgnoreKeyDown(e) && e.key === "Enter") submit();
          }}
        />
      </Field>
    </Dialog>
  );
}
