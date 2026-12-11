// 子会话编组编辑器与弹窗，以及用配对码/扫码添加 Hub 的弹窗。

import { useEffect, useState } from "react";
import { Icon } from "../../components/Icon";
import { QrScanner } from "../../components/QrScanner";
import { SearchableSelect } from "../../components/SearchableSelect";
import { Button, IconButton, Switch, Tag, TextInput } from "../../components/controls";
import { isPlainEnter } from "../../components/keys";
import { Dialog } from "../../components/overlays";
import { setSessionRoster } from "../../state/actions";
import { registerBackHandler } from "../../state/back";
import { capabilities, requestCamera } from "../../state/connection";
import { formatContextTier, VENDOR_NAME, titleOf } from "../../state/format";
import { addHub } from "../../state/hubActions";
import { filterVisibleModels, useSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { PermissionMode, ProviderKind, RosterRow, SessionRoster } from "../../state/types";
import { closeDialog } from "../../state/ui";
import styles from "./Dialogs.module.css";

const DEFAULT_ROSTER: SessionRoster = { rows: [], silent_wake_minutes: 5 };

function nextRowId(): string {
  return `row-${Math.random().toString(36).slice(2, 8)}`;
}

export function RosterEditor(props: {
  value: SessionRoster;
  onChange: (next: SessionRoster) => void;
  parentPermission: PermissionMode;
}) {
  const providers = useMesh((s) => s.providers);
  const enabledModels = useMesh((s) => s.enabledModels);
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const available = providers.filter((p) => p.available);
  const [wakeDraft, setWakeDraft] = useState(() => String(props.value.silent_wake_minutes));
  useEffect(() => {
    setWakeDraft(String(props.value.silent_wake_minutes));
  }, [props.value.silent_wake_minutes]);

  const modelsOf = (kind: ProviderKind, keepId?: string) => {
    const info = providers.find((p) => p.kind === kind);
    return filterVisibleModels(info?.models ?? [], enabledModels[kind], keepId);
  };

  const makeRow = (kind: ProviderKind): RosterRow => {
    const info = providers.find((p) => p.kind === kind);
    const models = modelsOf(kind);
    const chosen = models.find((m) => m.id === info?.default_model) ?? models[0];
    return {
      id: nextRowId(),
      provider: kind,
      model: chosen?.id ?? info?.default_model ?? "",
      effort: chosen?.default_effort ?? null,
      fast: false,
      thinking: chosen?.default_thinking ?? false,
      context_tier: chosen?.default_context_tier ?? undefined,
      permission: !isAdmin && props.parentPermission === "auto" ? "ask" : null,
      count: 1,
    };
  };

  const addRow = () => {
    const first =
      available.find((p) => modelsOf(p.kind).length > 0)?.kind ??
      available[0]?.kind ??
      providers[0]?.kind;
    if (!first) return;
    props.onChange({
      ...props.value,
      rows: [...props.value.rows, makeRow(first)],
    });
  };

  const updateRow = (idx: number, patch: Partial<RosterRow>) => {
    const rows = props.value.rows.map((r, i) => (i === idx ? { ...r, ...patch } : r));
    props.onChange({ ...props.value, rows });
  };

  const changeProvider = (idx: number, kind: ProviderKind) => {
    const prev = props.value.rows[idx];
    if (!prev) return;
    const fresh = makeRow(kind);
    updateRow(idx, {
      provider: kind,
      model: fresh.model,
      effort: fresh.effort,
      fast: fresh.fast,
      thinking: fresh.thinking,
      context_tier: fresh.context_tier,
    });
  };

  const changeModel = (idx: number, kind: ProviderKind, modelId: string) => {
    const models = modelsOf(kind, modelId);
    const m = models.find((item) => item.id === modelId);
    const tier = props.value.rows[idx]?.context_tier;
    updateRow(idx, {
      model: modelId,
      effort: m?.default_effort ?? null,
      fast: m?.supports_fast ? (props.value.rows[idx]?.fast ?? false) : false,
      thinking: m?.supports_thinking ? m.default_thinking : false,
      context_tier:
        tier && m?.context_tiers?.includes(tier) ? tier : (m?.default_context_tier ?? undefined),
    });
  };

  const removeRow = (idx: number) => {
    props.onChange({
      ...props.value,
      rows: props.value.rows.filter((_, i) => i !== idx),
    });
  };

  const inheritLabel = props.parentPermission === "auto" ? "继承（全自动）" : "继承（需审批）";

  return (
    <div className={styles.roster}>
      {props.value.rows.length === 0 ? (
        <div className={styles.rosterEmpty}>未配置</div>
      ) : (
        props.value.rows.map((row, idx) => {
          const models = modelsOf(row.provider, row.model);
          const curModel = models.find((m) => m.id === row.model);
          const modelOptions = models.map((m) => ({ value: m.id, label: m.label }));
          if (row.model && !curModel) {
            // 厂商清单变化时仍展示实际保存值，让用户明确选择新的模型。
            modelOptions.unshift({ value: row.model, label: `${row.model}（未列出）` });
          }
          const tiers = curModel?.context_tiers ?? [];
          const baseProviders = available.length > 0 ? available : providers;
          const providerOptions = baseProviders.map((p) => ({
            value: p.kind,
            label: VENDOR_NAME[p.kind],
          }));
          if (!providerOptions.some((o) => o.value === row.provider)) {
            providerOptions.unshift({
              value: row.provider,
              label: `${VENDOR_NAME[row.provider]}（未安装）`,
            });
          }
          const allowInherit = isAdmin || props.parentPermission !== "auto";
          const permOptions = isAdmin
            ? [
                { value: "inherit", label: inheritLabel },
                { value: "ask", label: "需审批" },
                { value: "auto", label: "全自动" },
              ]
            : [
                ...(allowInherit ? [{ value: "inherit", label: inheritLabel }] : []),
                { value: "ask", label: "需审批" },
                ...(row.permission === "auto"
                  ? [{ value: "auto", label: "全自动（仅管理员可改）" }]
                  : !allowInherit && row.permission === null
                    ? [{ value: "inherit", label: "继承（全自动·仅管理员可改）" }]
                    : []),
              ];
          return (
            <div key={row.id} className={styles.rosterRow}>
              <div className={styles.rosterHead}>
                <div className={styles.rosterLine}>
                  <div className={styles.rosterChoice}>
                    <SearchableSelect
                      value={row.provider}
                      title="Agent"
                      searchThreshold={8}
                      wide
                      groups={[{ options: providerOptions }]}
                      onChange={(v) => changeProvider(idx, v as ProviderKind)}
                    />
                  </div>
                  <div className={styles.rosterModel}>
                    <SearchableSelect
                      value={row.model}
                      title="模型"
                      wide
                      searchThreshold={8}
                      searchPlaceholder="搜索模型…"
                      emptyText="无匹配模型"
                      placeholder="无可用模型"
                      disabled={modelOptions.length === 0}
                      groups={[{ options: modelOptions }]}
                      onChange={(v) => changeModel(idx, row.provider, v)}
                    />
                  </div>
                  {curModel && curModel.efforts.length > 1 ? (
                    <div className={styles.rosterChoice}>
                      <SearchableSelect
                        value={
                          row.effort && curModel.efforts.includes(row.effort)
                            ? row.effort
                            : (curModel.default_effort ?? "")
                        }
                        title="推理强度"
                        wide
                        searchThreshold={8}
                        groups={[
                          { options: curModel.efforts.map((e) => ({ value: e, label: e })) },
                        ]}
                        onChange={(v) => updateRow(idx, { effort: v })}
                      />
                    </div>
                  ) : null}
                  {tiers.length > 1 ? (
                    <div className={styles.rosterChoice}>
                      <SearchableSelect
                        value={
                          row.context_tier && tiers.includes(row.context_tier)
                            ? row.context_tier
                            : (curModel?.default_context_tier ?? "")
                        }
                        title="上下文窗口"
                        wide
                        searchThreshold={8}
                        groups={[
                          {
                            options: tiers.map((t) => ({ value: t, label: formatContextTier(t) })),
                          },
                        ]}
                        onChange={(v) => updateRow(idx, { context_tier: v })}
                      />
                    </div>
                  ) : tiers.length === 1 ? (
                    <Tag>{formatContextTier(tiers[0])}</Tag>
                  ) : null}
                </div>
                <IconButton size="sm" title="删除此行" onClick={() => removeRow(idx)}>
                  <Icon name="x" size={13} />
                </IconButton>
              </div>
              <div className={styles.rosterLine}>
                <SearchableSelect
                  value={row.permission ?? "inherit"}
                  title="子会话权限"
                  searchThreshold={8}
                  groups={[{ options: permOptions }]}
                  onChange={(v) =>
                    updateRow(idx, {
                      permission: v === "inherit" ? null : (v as PermissionMode),
                    })
                  }
                />
                {curModel?.supports_thinking ? (
                  <label className={styles.rosterStepper}>
                    Thinking
                    <Switch
                      on={row.thinking}
                      label="Thinking"
                      onChange={(on) => updateRow(idx, { thinking: on })}
                    />
                  </label>
                ) : null}
                {curModel?.supports_fast ? (
                  <label className={styles.rosterStepper}>
                    Fast
                    <Switch
                      on={row.fast}
                      label="Fast"
                      onChange={(on) => updateRow(idx, { fast: on })}
                    />
                  </label>
                ) : null}
                <div className={styles.rosterStepper}>
                  <span>并发</span>
                  <Button
                    size="xs"
                    disabled={row.count <= 1}
                    onClick={() => updateRow(idx, { count: Math.max(1, row.count - 1) })}
                  >
                    −
                  </Button>
                  <span className={styles.rosterCount}>{row.count}</span>
                  <Button
                    size="xs"
                    disabled={row.count >= 8}
                    onClick={() => updateRow(idx, { count: Math.min(8, row.count + 1) })}
                  >
                    +
                  </Button>
                </div>
              </div>
            </div>
          );
        })
      )}
      <div className={styles.rosterFoot}>
        <Button
          size="xs"
          disabled={available.length === 0 || props.value.rows.length >= 16}
          onClick={addRow}
        >
          <Icon name="plus" size={13} />
          添加
        </Button>
        {available.length === 0 ? <span className={styles.rosterEmpty}>暂无可用 Agent</span> : null}
        {props.value.rows.length > 0 ? (
          <label className={styles.rosterWake} title="填 0 表示关闭无输出唤醒">
            无输出唤醒（分，0 关闭）
            <TextInput
              type="number"
              min={0}
              max={180}
              className={styles.rosterWakeInput}
              value={wakeDraft}
              onChange={(e) => {
                const raw = e.target.value;
                setWakeDraft(raw);
                if (raw.trim() === "") return;
                const n = Number(raw);
                if (Number.isFinite(n)) {
                  props.onChange({
                    ...props.value,
                    silent_wake_minutes: Math.max(0, Math.min(180, Math.round(n))),
                  });
                }
              }}
              onBlur={() => {
                const n = Number(wakeDraft);
                const next =
                  wakeDraft.trim() !== "" && Number.isFinite(n)
                    ? Math.max(0, Math.min(180, Math.round(n)))
                    : 0;
                setWakeDraft(String(next));
                if (next !== props.value.silent_wake_minutes) {
                  props.onChange({ ...props.value, silent_wake_minutes: next });
                }
              }}
            />
          </label>
        ) : null}
      </div>
    </div>
  );
}

export function RosterDialog(props: { sessionId: string }) {
  const session = useSession(props.sessionId);
  const [draft, setDraft] = useState<SessionRoster>(() => session?.roster ?? DEFAULT_ROSTER);
  const [busy, setBusy] = useState(false);
  const isChild = Boolean(session?.parent_id);

  useEffect(() => {
    if (session) setDraft(session.roster);
  }, [session?.id]);

  const save = async () => {
    if (!session || isChild) return;
    setBusy(true);
    const ok = await setSessionRoster(session.id, draft);
    setBusy(false);
    if (ok) closeDialog();
  };

  return (
    <Dialog
      title="子会话编组"
      onClose={closeDialog}
      footer={
        <>
          <Button onClick={closeDialog}>取消</Button>
          <Button
            variant="primary"
            disabled={busy || !session || isChild}
            onClick={() => void save()}
          >
            {busy ? "保存中…" : "保存"}
          </Button>
        </>
      }
    >
      <div className={styles.label}>{titleOf(session)}</div>
      {isChild ? (
        <div className={styles.rosterEmpty}>子会话仅支持单层，不能再配置子会话编组</div>
      ) : (
        <RosterEditor
          value={draft}
          onChange={setDraft}
          parentPermission={session?.permission ?? "ask"}
        />
      )}
    </Dialog>
  );
}

export function AddHubDialog(props: { initialScan?: boolean }) {
  const canScan = capabilities().canScanQr;
  const [code, setCode] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [scanning, setScanning] = useState(Boolean(props.initialScan && canScan));

  useEffect(() => {
    if (!scanning) return;
    return registerBackHandler(() => {
      setScanning(false);
      return true;
    });
  }, [scanning]);

  const connectWith = async (raw: string) => {
    if (!raw.trim()) {
      setError("请输入配对码");
      return;
    }
    setError("");
    setBusy(true);
    const added = await addHub(raw);
    setBusy(false);
    if (added) closeDialog();
  };

  if (scanning) {
    return (
      <QrScanner
        prepareCamera={requestCamera}
        onClose={() => setScanning(false)}
        onScanned={(scanned) => {
          setScanning(false);
          setCode(scanned);
          void connectWith(scanned);
        }}
      />
    );
  }

  return (
    <Dialog
      title="添加 Hub"
      narrow
      onClose={closeDialog}
      footer={
        <>
          <Button onClick={closeDialog}>取消</Button>
          <Button variant="primary" disabled={busy} onClick={() => void connectWith(code)}>
            {busy ? "连接中…" : "连接"}
          </Button>
        </>
      }
    >
      <div className={styles.label}>配对码</div>
      <div className={styles.scanRow}>
        <TextInput
          grow
          autoFocus={!canScan}
          className={styles.full}
          value={code}
          placeholder="ma1-…（在该 Hub 的「Hub → Link」里生成）"
          onChange={(e) => {
            setCode(e.target.value);
            if (error) setError("");
          }}
          onKeyDown={(e) => {
            if (isPlainEnter(e)) void connectWith(code);
          }}
        />
        {canScan ? (
          <Button disabled={busy} onClick={() => setScanning(true)}>
            <Icon name="scan" size={14} />
            扫码
          </Button>
        ) : null}
      </div>
      {error ? (
        <div className={styles.fieldErr} role="alert">
          {error}
        </div>
      ) : null}
    </Dialog>
  );
}
