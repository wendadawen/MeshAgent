// 「Agents」设置：厂商列表与单个厂商的模型显示控制、自动压缩策略与 CLI 维护。

import { useCallback, useEffect, useMemo, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, IconButton, Tag, TextInput } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { clock, tokens, version, VENDOR_NAME } from "../../lib/format";
import {
  clearDelegatedModels,
  refreshProviders,
  setClaudeCacheTtl,
  setProviderAutoCompact,
  setProviderEnabledModels,
  toggleDelegatedModel,
  togglePinnedModel,
  toggleProviderModel,
  updateHubSettings,
} from "../../state/hubActions";
import { filterVisibleModels } from "../../state/modelPrefs";
import { useMesh } from "../../state/store";
import type { AutoCompactSpec, ClaudeCacheTtl, ProviderKind } from "../../state/types";
import { useHubActionLock } from "../hooks";
import { Delegation } from "./Delegation";
import { Card, EmptyRow, Group, ModelCheckRow, Row, Value } from "./parts";
import agentStyles from "./SettingsPages.module.css";
import styles from "./Settings.module.css";

export function AgentsPage(props: { onOpen: (kind: ProviderKind) => void }) {
  const online = useMesh((s) => s.connection.state === "connected");
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const providers = useMesh((s) => s.providers);
  const modelPrefs = useMesh((s) => s.modelPrefs);
  const delegatedModels = useMesh((s) => s.delegatedModels);
  const maxRunningChildren = useMesh((s) => s.maxRunningChildren);
  const [delegationBusy, runDelegation] = useAgentAction(online && idleMinutes !== null);

  return (
    <>
      <Card>
        {providers.length === 0 ? <EmptyRow>正在读取 Agent 信息…</EmptyRow> : null}
        {providers.map((p) => {
          const hidden = modelPrefs.hidden_models?.[p.kind];
          const pinnedIds = modelPrefs.pinned_models?.[p.kind];
          const pinned = pinnedIds?.filter((id) => p.models.some((m) => m.id === id));
          const enabledCount = filterVisibleModels(p.models, undefined, {
            hiddenIds: hidden,
            pinnedIds: pinned,
          }).length;
          const hasFilter = Boolean(
            hidden && hidden.some((id) => p.models.some((m) => m.id === id)),
          );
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
              label={VENDOR_NAME[p.kind]}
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
        maxRunningChildren={maxRunningChildren}
        ready={idleMinutes !== null}
        canEdit={online}
        busy={delegationBusy}
        onToggle={(provider, modelId) =>
          void runDelegation(() => toggleDelegatedModel(provider, modelId))
        }
        onClear={() => void runDelegation(clearDelegatedModels)}
        onChangeMaxRunningChildren={(limit) =>
          void runDelegation(() => updateHubSettings({ maxRunningChildren: limit }))
        }
      />
    </>
  );
}

// 统一复用单调 seq + hubEpoch 锁：仅在切 Hub 时重置，避免 online 抖动提前解锁导致并发重入。
function useAgentAction(enabled: boolean) {
  const hubId = useMesh((s) => s.hubId);
  const lock = useHubActionLock<"action">();
  useEffect(() => {
    lock.reset();
  }, [hubId, lock.reset]);
  const run = useCallback(
    async (task: () => Promise<unknown>) => {
      if (!enabled) return;
      await lock.run("action", task);
    },
    [enabled, lock.run],
  );
  return [lock.busy, run] as const;
}

export function AgentDetail(props: {
  kind: string;
  narrow?: boolean;
  onBack: () => void;
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const provider = useMesh((s) => s.providers.find((p) => p.kind === props.kind) ?? null);
  const modelPrefs = useMesh((s) => s.modelPrefs);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const online = useMesh((s) => s.connection.state === "connected");
  const canEdit = online && idleMinutes !== null;
  const [query, setQuery] = useState("");
  const [refreshing, runRefresh] = useAgentAction(online);
  const [modelBusy, runModelEdit] = useAgentAction(canEdit);

  const allIds = useMemo(() => provider?.models.map((m) => m.id) ?? [], [provider]);
  if (!provider) {
    return (
      <>
        {props.narrow ? null : (
          <div className={agentStyles.detailHead}>
            <IconButton title="返回" onClick={props.onBack}>
              <Icon name="back" />
            </IconButton>
            <span>{VENDOR_NAME[props.kind as ProviderKind] ?? props.kind}</span>
          </div>
        )}
        <Card>
          <EmptyRow>未找到该 Agent 配置或已下线</EmptyRow>
          <div className={styles.row}>
            <span className={styles.spacer} />
            <Button size="sm" onClick={props.onBack}>
              返回列表
            </Button>
          </div>
        </Card>
      </>
    );
  }

  const hidden = modelPrefs.hidden_models?.[provider.kind] ?? [];
  const pinned = modelPrefs.pinned_models?.[provider.kind] ?? [];
  const isEnabled = (id: string) => !hidden.includes(id);
  const isPinned = (id: string) => pinned.includes(id);
  const hasHiddenFilter = hidden.some((id) => allIds.includes(id));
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
  const filteredIds = filtered.map((m) => m.id);
  const filteredEnabledCount = filteredIds.filter(isEnabled).length;
  const clearNextIds = keyword
    ? allIds.filter((id) => isEnabled(id) && !filteredIds.includes(id))
    : [];

  return (
    <>
      {props.narrow ? null : (
        <div className={agentStyles.detailHead}>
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
              <Icon name="refresh" size={12} spin={refreshing} />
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
                  title={keyword ? "清空当前筛选模型" : "清空全部模型"}
                  disabled={
                    !canEdit ||
                    modelBusy ||
                    (keyword ? filteredEnabledCount === 0 : enabledCount === 0)
                  }
                  onClick={() =>
                    void runModelEdit(() =>
                      setProviderEnabledModels(provider.kind, clearNextIds, allIds),
                    )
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
                    <ModelCheckRow
                      key={m.id}
                      label={m.label}
                      checked={checked}
                      disabled={!canEdit || modelBusy}
                      extra={m.supports_image ? null : <Tag>不收图片</Tag>}
                      onToggle={() =>
                        void runModelEdit(() => toggleProviderModel(provider.kind, m.id))
                      }
                      trailing={
                        checked ? (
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
                        ) : undefined
                      }
                    />
                  );
                })
              )}
            </div>
          </>
        )}
      </Card>
      <AutoCompactSection
        kind={provider.kind}
        spec={provider.auto_compact}
        canEdit={canEdit}
        onDirtyChange={props.onDirtyChange}
      />
      {provider.kind === "claude" ? <ClaudeCacheTtlSection canEdit={canEdit} /> : null}
      <Group title="CLI" />
      <Card>
        <Row label="版本" sub={provider.available ? provider.label : "未检测到 CLI"}>
          <Value>{provider.available ? version(provider.version) : "—"}</Value>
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
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const { onDirtyChange } = props;
  const hubId = useMesh((s) => s.hubId);
  const saved = useMesh((s) => s.autoCompact[props.kind] ?? "");
  const [edit, setDraft] = useState<string | null>(null);
  const draft = edit ?? saved;
  const saveLock = useHubActionLock<"save">();
  const ime = useCompositionGuard();

  // 仅在切换 Hub 或厂商时重置草稿，避免远端同步/重连回写覆盖正在编辑的自定义阈值。
  useEffect(() => {
    saveLock.reset();
    ime.reset();
    setDraft(null);
  }, [hubId, props.kind, saveLock.reset, ime.reset]);

  const dirty = props.spec.mode !== "fixed_default" && draft.trim() !== saved;

  useEffect(() => {
    onDirtyChange?.(dirty);
  }, [dirty, onDirtyChange]);

  useEffect(
    () => () => {
      onDirtyChange?.(false);
    },
    [onDirtyChange],
  );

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

  const saving = saveLock.busy;

  const commit = async (value: string) => {
    if (!props.canEdit) return;
    const trimmed = value.trim();
    await saveLock.run(
      "save",
      () => setProviderAutoCompact(props.kind, trimmed),
      (ok) => {
        if (ok) setDraft(null);
      },
    );
  };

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
                  onClick={() => {
                    if (active) return;
                    void commit(preset.value);
                  }}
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

const CLAUDE_TTL_OPTIONS: Array<{ value: ClaudeCacheTtl; label: string }> = [
  { value: "auto", label: "自动" },
  { value: "5m", label: "5m" },
  { value: "1h", label: "1h" },
];

function ttlLabel(value: ClaudeCacheTtl): string {
  return value === "auto" ? "自动" : value;
}

function ClaudeCacheTtlSection(props: { canEdit: boolean }) {
  const ttl = useMesh((s) => s.claudeCacheTtl);
  const [busy, runEdit] = useAgentAction(props.canEdit);

  const renderRow = (
    label: string,
    hint: string,
    field: "main" | "subagent",
    current: ClaudeCacheTtl,
  ) => (
    <>
      <Row label={label} hint={hint}>
        <Value tone={current === "auto" ? "off" : undefined}>{ttlLabel(current)}</Value>
      </Row>
      <div className={agentStyles.compactBody}>
        <div className={agentStyles.compactChips}>
          {CLAUDE_TTL_OPTIONS.map((opt) => {
            const active = current === opt.value;
            return (
              <button
                key={opt.value}
                type="button"
                disabled={!props.canEdit || busy}
                aria-pressed={active}
                className={
                  active
                    ? `${agentStyles.compactChip} ${agentStyles.compactChipOn}`
                    : agentStyles.compactChip
                }
                onClick={() => {
                  if (!active) void runEdit(() => setClaudeCacheTtl({ [field]: opt.value }));
                }}
              >
                {opt.label}
              </button>
            );
          })}
        </div>
      </div>
    </>
  );

  return (
    <>
      <Group title="Prompt 缓存 TTL" />
      <Card>
        {renderRow("主会话", "仅进程级生效，不改写 ~/.claude/settings.json", "main", ttl.main)}
        {renderRow(
          "子代理",
          "作用于 MeshAgent 协作子会话与 Claude 内置子代理",
          "subagent",
          ttl.subagent,
        )}
      </Card>
    </>
  );
}
