// 新建会话：Agent、模型、推理强度、Thinking、Fast、项目目录、权限、子会话编组；默认沿用上一次的选择。

import { useEffect, useMemo, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, Segmented, StatusDot, Switch, Tag } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import { createSession } from "../../state/actions";
import { formatContextTier, version, VENDOR_NAME } from "../../state/format";
import { resolveLastChoice, usePrefs } from "../../state/prefs";
import { useVisibleModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { ModelInfo, PermissionMode, ProviderKind, SessionRoster } from "../../state/types";
import { closeDialog, fillComposer } from "../../state/ui";
import { DirPicker } from "./DirPicker";
import { RosterEditor } from "./RosterDialogs";
import styles from "./Dialogs.module.css";

function pickModel(
  models: ModelInfo[],
  preferred: string | null,
  fallback: string | null,
): ModelInfo | null {
  return (
    models.find((m) => m.id === preferred) ??
    models.find((m) => m.id === fallback) ??
    models[0] ??
    null
  );
}

export function NewSessionDialog(props: {
  dir: string | null;
  noDir: boolean;
  initialDraft?: string;
}) {
  const hubId = useMesh((s) => s.hubId);
  const providers = useMesh((s) => s.providers);
  const recentDir = useMesh((s) => {
    const active = s.sessions.find((x) => x.id === s.activeId);
    const projectId = active?.parent_id ?? active?.id;
    return (
      s.sessions.find((x) => x.id === projectId && !x.archived)?.cwd ??
      s.sessions.find((x) => x.cwd && !x.parent_id && !x.archived)?.cwd ??
      null
    );
  });
  const hubLast = usePrefs((s) => (hubId ? s.lastByHub[hubId] : undefined));
  const fallbackLast = usePrefs((s) => s.last);
  const last = useMemo(() => resolveLastChoice(hubLast, fallbackLast), [hubLast, fallbackLast]);
  const initialProvider =
    providers.find((p) => p.kind === last.provider && p.available)?.kind ??
    providers.find((p) => p.available)?.kind ??
    last.provider;
  const [provider, setProvider] = useState<ProviderKind>(initialProvider);
  // 异步拉取 providers 完成后，若当前选中的厂商不可用则自动切到首个可用厂商。
  useEffect(() => {
    if (providers.length === 0) return;
    const cur = providers.find((p) => p.kind === provider);
    if (cur?.available) return;
    const fallback =
      providers.find((p) => p.kind === last.provider && p.available)?.kind ??
      providers.find((p) => p.available)?.kind;
    if (fallback && fallback !== provider) {
      setProvider(fallback);
      setModelId(null);
      setThinking(null);
    }
  }, [providers, provider, last.provider]);
  const info = providers.find((p) => p.kind === provider) ?? null;
  const visibleModels = useVisibleModels(provider);
  const [modelId, setModelId] = useState<string | null>(last.model);
  const model = pickModel(visibleModels, modelId, info?.default_model ?? null);
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const [effort, setEffort] = useState<string | null>(last.effort);
  const [fast, setFast] = useState(last.fast);
  const [thinking, setThinking] = useState<boolean | null>(last.thinking);
  const [contextTier, setContextTier] = useState<string | null>(last.contextTier ?? null);
  const [permission, setPermission] = useState<PermissionMode>(isAdmin ? last.permission : "ask");
  useEffect(() => {
    if (!isAdmin && permission === "auto") setPermission("ask");
  }, [isAdmin, permission]);
  const [noDir, setNoDir] = useState(props.noDir);
  const [dir, setDir] = useState<string | null>(null);
  const [roster, setRoster] = useState<SessionRoster>({ rows: [], silent_wake_minutes: 5 });
  const [busy, setBusy] = useState(false);
  // 仅在弹窗打开时锁定初始目录，避免后台会话列表刷新意外重置用户已浏览到的目录。
  const initialDirRef = useRef<string | null>(props.dir ?? last.dir ?? recentDir);
  const initialDir = initialDirRef.current;
  const effortValue =
    model && model.efforts.length > 0
      ? effort && model.efforts.includes(effort)
        ? effort
        : model.default_effort
      : null;
  const thinkingValue = model?.supports_thinking ? (thinking ?? model.default_thinking) : false;
  const modelTiers = model?.context_tiers ?? [];
  const contextTierValue =
    model && modelTiers.length > 0
      ? contextTier && modelTiers.includes(contextTier)
        ? contextTier
        : (model.default_context_tier ?? null)
      : null;

  const create = async () => {
    if (!model || (!noDir && !dir)) return;
    setBusy(true);
    const ok = await createSession({
      provider,
      model: model.id,
      effort: effortValue,
      fast: model.supports_fast && fast,
      thinking: thinkingValue,
      contextTier: contextTierValue,
      dir: noDir ? null : dir,
      permission,
      roster,
    });
    setBusy(false);
    if (ok) {
      const sessionId = useMesh.getState().activeId;
      if (sessionId && props.initialDraft) fillComposer(sessionId, props.initialDraft);
      closeDialog();
    }
  };

  return (
    <Dialog
      title="新建会话"
      onClose={closeDialog}
      footer={
        <>
          <Button onClick={closeDialog}>取消</Button>
          <Button
            variant="primary"
            disabled={busy || !model || (!noDir && !dir)}
            onClick={() => void create()}
          >
            创建
          </Button>
        </>
      }
    >
      <div className={styles.label}>Agent</div>
      <div className={styles.vgrid}>
        {providers.map((p) => (
          <button
            key={p.kind}
            type="button"
            disabled={!p.available}
            className={p.kind === provider ? `${styles.vcard} ${styles.on}` : styles.vcard}
            onClick={() => {
              setProvider(p.kind);
              setModelId(null);
              setThinking(null);
            }}
          >
            <VendorMark kind={p.kind} size="tile" />
            <span className={styles.vinfo}>
              <span className={styles.vname}>{VENDOR_NAME[p.kind]}</span>
              <span className={styles.vmeta} title={p.version ?? undefined}>
                <StatusDot tone={p.available ? "online" : "offline"} />
                {p.available ? version(p.version) : "未安装"}
              </span>
            </span>
            {p.protocol ? (
              <span className={styles.vproto}>
                <Tag>{p.protocol}</Tag>
              </span>
            ) : null}
          </button>
        ))}
      </div>

      {info && info.models.length > 0 ? (
        <>
          <div className={styles.label}>模型</div>
          <div className={styles.mlist}>
            {visibleModels.length === 0 ? (
              <div className={styles.fsEmpty}>
                已隐藏全部模型，请到「设置 → Agents」勾选常用模型
              </div>
            ) : (
              visibleModels.map((m) => (
                <button
                  key={m.id}
                  type="button"
                  className={m.id === model?.id ? `${styles.mrow} ${styles.mrowOn}` : styles.mrow}
                  onClick={() => {
                    setModelId(m.id);
                    setThinking(null);
                    setContextTier(null);
                  }}
                >
                  <span className={styles.mname}>{m.label}</span>
                  <span className={styles.spacer} />
                  {(m.context_tiers?.length ?? 0) === 1 ? (
                    <Tag>{formatContextTier(m.context_tiers?.[0])}</Tag>
                  ) : null}
                  {m.supports_image ? null : <Tag>不收图片</Tag>}
                  <span className={styles.check}>
                    {m.id === model?.id ? <Icon name="check" size={14} /> : null}
                  </span>
                </button>
              ))
            )}
          </div>
        </>
      ) : null}
      {model && modelTiers.length > 1 ? (
        <div className={styles.effortRow}>
          <span className={styles.effortTitle}>上下文窗口</span>
          <Segmented
            value={contextTierValue ?? ""}
            options={modelTiers.map((t) => [t, formatContextTier(t)] as const)}
            onChange={setContextTier}
          />
        </div>
      ) : null}
      {model && model.efforts.length > 1 ? (
        <div className={styles.effortRow}>
          <span className={styles.effortTitle}>推理强度</span>
          <Segmented
            value={effortValue ?? ""}
            options={model.efforts.map((e) => [e, e] as const)}
            onChange={setEffort}
          />
        </div>
      ) : null}
      {model?.supports_thinking ? (
        <div className={styles.label}>
          Thinking
          <span className={styles.spacer} />
          <Switch on={thinkingValue} label="Thinking" onChange={setThinking} />
        </div>
      ) : null}
      {model?.supports_fast ? (
        <div className={styles.label}>
          Fast
          <span className={styles.spacer} />
          <Switch on={fast} label="Fast" onChange={setFast} />
        </div>
      ) : null}

      <div className={styles.label}>
        项目目录
        <span className={styles.spacer} />
        <Segmented
          value={noDir ? "none" : "dir"}
          options={
            [
              ["dir", "选择"],
              ["none", "不选"],
            ] as const
          }
          onChange={(v) => {
            if (v === "none") setDir(null);
            setNoDir(v === "none");
          }}
        />
      </div>
      {noDir ? null : <DirPicker initial={initialDir} selected={dir} onChange={setDir} />}

      <div className={styles.label}>
        权限
        <span className={styles.spacer} />
        <Segmented
          value={isAdmin ? permission : "ask"}
          options={
            isAdmin
              ? ([
                  ["auto", "全自动"],
                  ["ask", "需审批"],
                ] as const)
              : ([["ask", "需审批"]] as const)
          }
          onChange={setPermission}
        />
      </div>

      <div className={styles.label}>子会话编组</div>
      <RosterEditor value={roster} onChange={setRoster} parentPermission={permission} />
    </Dialog>
  );
}
