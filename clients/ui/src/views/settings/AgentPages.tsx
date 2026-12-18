// 「Agents」设置：厂商列表与单个厂商的模型显示控制、自动压缩策略与 CLI 维护。

import { useEffect, useMemo, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { useMountedRef } from "../../components/asyncHooks";
import { Button, IconButton, Tag, TextInput } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import * as conn from "../../state/connection";
import { clock, tokens, version, VENDOR_NAME } from "../../state/format";
import {
  clearDelegatedModels,
  refreshProviders,
  setProviderAutoCompact,
  setProviderEnabledModels,
  toggleDelegatedModel,
  togglePinnedModel,
  toggleProviderModel,
} from "../../state/hubActions";
import { filterVisibleModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { AutoCompactSpec, ProviderKind } from "../../state/types";
import { Delegation } from "./Delegation";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import agentStyles from "./AgentPages.module.css";
import styles from "./Settings.module.css";

export function AgentsPage(props: { onOpen: (kind: ProviderKind) => void }) {
  const online = useMesh((s) => s.connection.state === "connected");
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const providers = useMesh((s) => s.providers);
  const enabledModels = useMesh((s) => s.enabledModels);
  const modelPrefs = useMesh((s) => s.modelPrefs);
  const delegatedModels = useMesh((s) => s.delegatedModels);
  const [delegationBusy, runDelegation] = useAgentAction(online && idleMinutes !== null);

  return (
    <>
      <Card>
        {providers.length === 0 ? <EmptyRow>正在读取 Agent 信息…</EmptyRow> : null}
        {providers.map((p) => {
          const custom = enabledModels[p.kind];
          const hidden = modelPrefs.hidden_models?.[p.kind];
          const pinned = modelPrefs.pinned_models?.[p.kind];
          const enabledCount = filterVisibleModels(p.models, custom, undefined, {
            hiddenIds: hidden,
            pinnedIds: pinned,
          }).length;
          const hasFilter = hidden !== undefined || custom !== undefined;
          const modelSummary = !hasFilter
            ? `${p.models.length} 个模型`
            : `已显示 ${enabledCount}/${p.models.length} 个模型`;
          const pinnedSummary = pinned && pinned.length > 0 ? ` · 置顶 ${pinned.length}` : "";
          const staleSummary = p.stale
            ? p.checked_at
              ? ` · 上次 ${clock(p.checked_at)}`
              : " · 上次同步"
            : "";
          return (
            <Row
              key={p.kind}
              onClick={() => props.onOpen(p.kind)}
              icon={<VendorMark kind={p.kind} size="tile" />}
              label={
                <>
                  {VENDOR_NAME[p.kind]}
                  {p.protocol ? <Tag>{p.protocol}</Tag> : null}
                </>
              }
              sub={
                p.available
                  ? `${version(p.version)} · ${modelSummary}${pinnedSummary}${staleSummary}`
                  : p.stale
                    ? "探测超时 · 待重试"
                    : "未检测到 CLI"
              }
              mono
            >
              <Value tone={p.available ? "ok" : "off"}>
                {p.available ? "可用" : p.stale ? "待重试" : "未安装"}
              </Value>
              <Icon name="chevR" size={14} className={styles.rowIco} />
            </Row>
          );
        })}
      </Card>
      <Delegation
        providers={providers}
        vendorNames={VENDOR_NAME}
        delegatedModels={delegatedModels}
        ready={idleMinutes !== null}
        canEdit={online}
        busy={delegationBusy}
        onToggle={(provider, modelId) =>
          void runDelegation(() => toggleDelegatedModel(provider, modelId))
        }
        onClear={() => void runDelegation(clearDelegatedModels)}
      />
    </>
  );
}

// 业务结果由 state 校验 Hub 代际；本地按钮只由发起请求的实例释放。
function useAgentAction(enabled: boolean) {
  const hubId = useMesh((s) => s.hubId);
  const [busy, setBusy] = useState(false);
  const owner = useRef<symbol | null>(null);
  useEffect(() => {
    setBusy(false);
    return () => {
      owner.current = null;
    };
  }, [enabled, hubId]);
  const run = async (task: () => Promise<unknown>) => {
    if (!enabled || owner.current) return;
    const id = Symbol();
    owner.current = id;
    setBusy(true);
    try {
      await task();
    } finally {
      if (owner.current === id) {
        owner.current = null;
        setBusy(false);
      }
    }
  };
  return [busy, run] as const;
}

export function AgentDetail(props: { kind: string; narrow?: boolean; onBack: () => void }) {
  const provider = useMesh((s) => s.providers.find((p) => p.kind === props.kind) ?? null);
  const enabledMap = useMesh((s) => s.enabledModels);
  const modelPrefs = useMesh((s) => s.modelPrefs);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const online = useMesh((s) => s.connection.state === "connected");
  const canEdit = online && idleMinutes !== null;
  const [query, setQuery] = useState("");
  const [refreshing, runRefresh] = useAgentAction(online);
  const [modelBusy, runModelEdit] = useAgentAction(canEdit);

  const allIds = useMemo(() => provider?.models.map((m) => m.id) ?? [], [provider]);
  if (!provider) return null;

  const custom = enabledMap[provider.kind];
  const hidden = modelPrefs.hidden_models?.[provider.kind];
  const pinned = modelPrefs.pinned_models?.[provider.kind] ?? [];
  const isEnabled = (id: string) =>
    hidden !== undefined ? !hidden.includes(id) : custom === undefined || custom.includes(id);
  const isPinned = (id: string) => pinned.includes(id);
  const hasHiddenFilter =
    hidden !== undefined ? hidden.some((id) => allIds.includes(id)) : custom !== undefined;
  const enabledCount = allIds.filter(isEnabled).length;
  const keyword = query.trim().toLowerCase();
  const pinnedOrder = new Map(pinned.map((id, idx) => [id, idx]));
  const ordered = [...provider.models].sort((a, b) => {
    const pa = pinnedOrder.get(a.id);
    const pb = pinnedOrder.get(b.id);
    if (pa !== undefined && pb !== undefined) return pa - pb;
    if (pa !== undefined) return -1;
    if (pb !== undefined) return 1;
    return 0;
  });
  const filtered = keyword
    ? ordered.filter(
        (m) => m.label.toLowerCase().includes(keyword) || m.id.toLowerCase().includes(keyword),
      )
    : ordered;

  return (
    <>
      {props.narrow ? null : (
        <div className={styles.detailHead}>
          <IconButton title="返回" onClick={props.onBack}>
            <Icon name="back" />
          </IconButton>
          <VendorMark kind={provider.kind} size="tile" />
          {VENDOR_NAME[provider.kind]}
          {provider.protocol ? <Tag>{provider.protocol}</Tag> : null}
        </div>
      )}
      <Group
        title={`模型显示（${enabledCount}/${provider.models.length}）`}
        extra={
          <>
            <Button
              size="xs"
              disabled={!online || refreshing}
              onClick={() => void runRefresh(refreshProviders)}
            >
              <Icon name="refresh" size={12} />
              {refreshing ? "刷新中…" : "刷新"}
            </Button>
            {provider.models.length > 0 ? (
              <>
                <Button
                  size="xs"
                  disabled={!canEdit || modelBusy || !hasHiddenFilter}
                  onClick={() =>
                    void runModelEdit(() => setProviderEnabledModels(provider.kind, null, allIds))
                  }
                >
                  全选
                </Button>
                <Button
                  size="xs"
                  disabled={!canEdit || modelBusy || enabledCount === 0}
                  onClick={() =>
                    void runModelEdit(() => setProviderEnabledModels(provider.kind, [], allIds))
                  }
                >
                  清空
                </Button>
              </>
            ) : null}
          </>
        }
      />
      <Card>
        {provider.models.length === 0 ? (
          <EmptyRow>未检测到可用模型</EmptyRow>
        ) : (
          <>
            {provider.models.length > 6 ? (
              <div className={agentStyles.modelSearch}>
                <TextInput
                  grow
                  value={query}
                  onChange={(e) => setQuery(e.target.value)}
                  placeholder="搜索模型…"
                />
              </div>
            ) : null}
            <div className={agentStyles.modelList}>
              {filtered.length === 0 ? (
                <EmptyRow>没有匹配的模型</EmptyRow>
              ) : (
                filtered.map((m) => {
                  const checked = isEnabled(m.id);
                  const pinnedNow = isPinned(m.id);
                  return (
                    <div
                      key={m.id}
                      className={
                        checked
                          ? agentStyles.modelRow
                          : `${agentStyles.modelRow} ${agentStyles.modelRowOff}`
                      }
                    >
                      <button
                        type="button"
                        role="checkbox"
                        aria-checked={checked}
                        disabled={!canEdit || modelBusy}
                        className={agentStyles.modelCheck}
                        onClick={() =>
                          void runModelEdit(() => toggleProviderModel(provider.kind, m.id, allIds))
                        }
                      >
                        <span
                          className={
                            checked
                              ? `${agentStyles.modelBox} ${agentStyles.modelBoxOn}`
                              : agentStyles.modelBox
                          }
                        >
                          {checked ? <Icon name="check" size={12} /> : null}
                        </span>
                        <span className={agentStyles.modelName}>{m.label}</span>
                        {m.supports_image ? null : <Tag>不收图片</Tag>}
                      </button>
                      {checked ? (
                        <button
                          type="button"
                          disabled={!canEdit || modelBusy}
                          aria-label={pinnedNow ? `取消置顶 ${m.label}` : `置顶 ${m.label}`}
                          aria-pressed={pinnedNow}
                          title={pinnedNow ? "取消置顶" : "置顶常用"}
                          className={
                            pinnedNow
                              ? `${agentStyles.pinBtn} ${agentStyles.pinBtnOn}`
                              : agentStyles.pinBtn
                          }
                          onClick={() =>
                            void runModelEdit(() => togglePinnedModel(provider.kind, m.id))
                          }
                        >
                          <Icon name="pin" size={12} />
                        </button>
                      ) : null}
                    </div>
                  );
                })
              )}
            </div>
          </>
        )}
      </Card>
      <AutoCompactSection kind={provider.kind} spec={provider.auto_compact} canEdit={canEdit} />
      <Group title="CLI" />
      <Card>
        <Row label="版本" sub={provider.available ? provider.label : "未检测到 CLI"}>
          <Value>{provider.available ? version(provider.version) : "—"}</Value>
        </Row>
        <Row label="状态检测">
          <Button
            size="xs"
            disabled={!online || refreshing}
            onClick={() => void runRefresh(refreshProviders)}
          >
            {refreshing ? "检测中…" : "重新检测"}
          </Button>
        </Row>
      </Card>
    </>
  );
}

function presetLabel(value: string): string {
  if (value === "off") return "关闭";
  if (value.endsWith("%")) return value;
  const n = Number(value);
  return Number.isFinite(n) && n > 0 ? tokens(n).toUpperCase() : value;
}

function AutoCompactSection(props: {
  kind: ProviderKind;
  spec: AutoCompactSpec;
  canEdit: boolean;
}) {
  const hubId = useMesh((s) => s.hubId);
  const saved = useMesh((s) => s.autoCompact[props.kind] ?? "");
  const [edit, setDraft] = useState<string | null>(null);
  const draft = edit ?? saved;
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  const mountedRef = useMountedRef();
  const commitSeqRef = useRef(0);
  const ime = useCompositionGuard();

  // 仅在切换 Hub 或厂商时重置草稿，避免远端同步/重连回写覆盖正在编辑的自定义阈值。
  useEffect(() => {
    commitSeqRef.current += 1;
    savingRef.current = false;
    ime.reset();
    setDraft(null);
    setSaving(false);
  }, [hubId, props.kind, ime.reset]);

  if (props.spec.mode === "fixed_default") {
    return (
      <>
        <Group title="上下文自动压缩" />
        <Card>
          <Row label="触发阈值">
            <Value tone="off">默认 · {props.spec.default_label}</Value>
          </Row>
        </Card>
      </>
    );
  }

  const { supports_off, supports_percent, presets } = props.spec;
  const chips = [
    { label: "默认", value: "" },
    ...presets.map((value) => ({ label: presetLabel(value), value })),
  ];
  const placeholder = supports_percent
    ? `如 ${supports_off ? "off / " : ""}85% / ${props.kind === "codex" ? "900K" : "800K"}`
    : `如 ${supports_off ? "off / " : ""}900K / 900000`;

  const commit = async (value: string) => {
    if (!props.canEdit || savingRef.current) return;
    const trimmed = value.trim();
    const epoch = conn.currentHubEpoch();
    const seq = (commitSeqRef.current += 1);
    savingRef.current = true;
    setSaving(true);
    try {
      const ok = await setProviderAutoCompact(props.kind, trimmed);
      if (ok && mountedRef.current && conn.isHubEpoch(epoch) && commitSeqRef.current === seq) {
        setDraft(null);
      }
    } finally {
      if (commitSeqRef.current === seq) {
        savingRef.current = false;
        if (mountedRef.current) setSaving(false);
      }
    }
  };

  const dirty = draft.trim() !== saved;
  const codexHint =
    props.kind === "codex" && supports_percent
      ? "按当前模型上下文窗口换算为 token 阈值；也支持 off 或绝对值。"
      : undefined;

  return (
    <>
      <Group title="上下文自动压缩" />
      <Card>
        <Row label="触发阈值" hint={codexHint}>
          <Value tone={saved ? undefined : "off"}>{saved ? presetLabel(saved) : "默认"}</Value>
        </Row>
        <div className={agentStyles.compactBody}>
          <div className={agentStyles.compactChips}>
            {chips.map((preset) => {
              const active = saved === preset.value;
              return (
                <button
                  key={preset.label}
                  type="button"
                  disabled={!props.canEdit || saving}
                  className={
                    active
                      ? `${agentStyles.compactChip} ${agentStyles.compactChipOn}`
                      : agentStyles.compactChip
                  }
                  onClick={() => void commit(preset.value)}
                >
                  {preset.label}
                </button>
              );
            })}
          </div>
          <div className={agentStyles.compactForm}>
            <TextInput
              grow
              value={draft}
              disabled={!props.canEdit || saving}
              placeholder={placeholder}
              onChange={(e) => setDraft(e.target.value === saved ? null : e.target.value)}
              onCompositionStart={ime.onCompositionStart}
              onCompositionEnd={ime.onCompositionEnd}
              onKeyDown={(e) => {
                if (ime.shouldIgnoreKeyDown(e)) return;
                if (e.key === "Enter" && dirty) {
                  e.preventDefault();
                  void commit(draft);
                }
              }}
            />
            <Button
              size="xs"
              variant={dirty ? "primary" : undefined}
              disabled={!props.canEdit || saving || !dirty}
              onClick={() => void commit(draft)}
            >
              保存
            </Button>
          </div>
        </div>
      </Card>
    </>
  );
}
