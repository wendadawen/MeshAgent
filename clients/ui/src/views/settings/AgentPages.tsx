// 「Agents」设置：厂商列表与单个厂商的模型显示控制、自动压缩策略与 CLI 维护。

import { useEffect, useMemo, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, IconButton, Tag, TextInput } from "../../components/controls";
import { tokens, version, VENDOR_NAME } from "../../state/format";
import {
  refreshProviders,
  setProviderAutoCompact,
  setProviderEnabledModels,
  toggleProviderModel,
} from "../../state/hubActions";
import { filterVisibleModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { AutoCompactSpec, ProviderKind } from "../../state/types";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import agentStyles from "./AgentPages.module.css";
import styles from "./Settings.module.css";

export function AgentsPage(props: { onOpen: (kind: ProviderKind) => void }) {
  const providers = useMesh((s) => s.providers);
  const enabledModels = useMesh((s) => s.enabledModels);
  return (
    <Card>
      {providers.length === 0 ? <EmptyRow>正在读取 Agent 信息…</EmptyRow> : null}
      {providers.map((p) => {
        const custom = enabledModels[p.kind];
        const enabledCount = filterVisibleModels(p.models, custom).length;
        const modelSummary =
          custom === undefined
            ? `${p.models.length} 个模型`
            : `已启用 ${enabledCount}/${p.models.length} 个模型`;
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
            sub={p.available ? `${version(p.version)} · ${modelSummary}` : "未检测到 CLI"}
            mono
          >
            <Value tone={p.available ? "ok" : "off"}>{p.available ? "可用" : "未安装"}</Value>
            <Icon name="chevR" size={14} className={styles.rowIco} />
          </Row>
        );
      })}
    </Card>
  );
}

export function AgentDetail(props: { kind: string; onBack: () => void }) {
  const provider = useMesh((s) => s.providers.find((p) => p.kind === props.kind) ?? null);
  const enabledMap = useMesh((s) => s.enabledModels);
  const currentLink = useMesh((s) => s.currentLink);
  const connection = useMesh((s) => s.connection);
  const online = connection.state === "connected";
  const canEdit = online && currentLink?.level === "admin";
  const [query, setQuery] = useState("");
  const [refreshing, setRefreshing] = useState(false);

  const handleRefresh = async () => {
    if (!online || refreshing) return;
    setRefreshing(true);
    try {
      await refreshProviders();
    } finally {
      setRefreshing(false);
    }
  };

  const allIds = useMemo(() => provider?.models.map((m) => m.id) ?? [], [provider]);
  if (!provider) return null;

  const custom = enabledMap[provider.kind];
  const isEnabled = (id: string) => custom === undefined || custom.includes(id);
  const enabledCount = allIds.filter(isEnabled).length;
  const keyword = query.trim().toLowerCase();
  const filtered = keyword
    ? provider.models.filter(
        (m) => m.label.toLowerCase().includes(keyword) || m.id.toLowerCase().includes(keyword),
      )
    : provider.models;

  return (
    <>
      <div className={styles.detailHead}>
        <IconButton title="返回" onClick={props.onBack}>
          <Icon name="back" />
        </IconButton>
        <VendorMark kind={provider.kind} size="tile" />
        {VENDOR_NAME[provider.kind]}
        {provider.protocol ? <Tag>{provider.protocol}</Tag> : null}
      </div>
      <Group
        title={`模型显示（${enabledCount}/${provider.models.length}）`}
        extra={
          <>
            <Button size="xs" disabled={!online || refreshing} onClick={() => void handleRefresh()}>
              <Icon name="refresh" size={12} />
              {refreshing ? "刷新中…" : "刷新"}
            </Button>
            {provider.models.length > 0 ? (
              <>
                <Button
                  size="xs"
                  disabled={!canEdit || custom === undefined}
                  onClick={() => void setProviderEnabledModels(provider.kind, null)}
                >
                  全选
                </Button>
                <Button
                  size="xs"
                  disabled={!canEdit || enabledCount === 0}
                  onClick={() => void setProviderEnabledModels(provider.kind, [])}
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
                  placeholder="搜索模型名称，勾选后在新建会话和选模型时显示…"
                />
              </div>
            ) : null}
            <div className={agentStyles.modelList}>
              {filtered.length === 0 ? (
                <EmptyRow>没有匹配的模型</EmptyRow>
              ) : (
                filtered.map((m) => {
                  const on = isEnabled(m.id);
                  return (
                    <button
                      key={m.id}
                      type="button"
                      disabled={!canEdit}
                      className={
                        on
                          ? agentStyles.modelRow
                          : `${agentStyles.modelRow} ${agentStyles.modelOff}`
                      }
                      onClick={() => void toggleProviderModel(provider.kind, m.id, allIds)}
                    >
                      <span
                        className={
                          on
                            ? `${agentStyles.modelBox} ${agentStyles.modelBoxOn}`
                            : agentStyles.modelBox
                        }
                      >
                        {on ? <Icon name="check" size={12} /> : null}
                      </span>
                      <span className={agentStyles.modelName}>{m.label}</span>
                      {m.supports_image ? null : <Tag>不收图片</Tag>}
                    </button>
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
          <Button size="xs" disabled={!online || refreshing} onClick={() => void handleRefresh()}>
            {refreshing ? "检测中…" : "重新检测"}
          </Button>
        </Row>
      </Card>
    </>
  );
}

function presetLabel(value: string): string {
  if (value === "off") return "关闭（仅手动）";
  if (value.endsWith("%")) return value;
  const n = Number(value);
  return Number.isFinite(n) && n > 0 ? tokens(n).toUpperCase() : value;
}

function AutoCompactSection(props: {
  kind: ProviderKind;
  spec: AutoCompactSpec;
  canEdit: boolean;
}) {
  const saved = useMesh((s) => s.autoCompact[props.kind] ?? "");
  const [draft, setDraft] = useState(saved);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    setDraft(saved);
  }, [saved]);

  if (props.spec.mode === "cloud_managed") {
    return (
      <>
        <Group title="上下文自动压缩" />
        <Card>
          <Row label="触发阈值" sub="该厂商由云端托管上下文，不支持自定义自动压缩阈值">
            <Value tone="off">云端托管</Value>
          </Row>
        </Card>
      </>
    );
  }

  if (props.spec.mode === "fixed_default") {
    return (
      <>
        <Group title="上下文自动压缩" />
        <Card>
          <Row
            label="触发阈值"
            sub="当前协议暂不支持覆盖自动压缩阈值（仅交互式终端生效），需手动整理时可在对话发送 /compact"
          >
            <Value tone="off">默认 ({props.spec.default_label})</Value>
          </Row>
        </Card>
      </>
    );
  }

  const { supports_off, supports_percent, min_tokens, presets } = props.spec;
  const chips = [
    { label: "默认", value: "" },
    ...presets.map((value) => ({ label: presetLabel(value), value })),
  ];
  const minText = tokens(min_tokens).toUpperCase();
  const caps = [
    supports_off ? "关闭（off）" : null,
    supports_percent ? "百分比" : null,
    min_tokens > 1000 ? `≥ ${minText} 的 token 上限` : "具体 token 上限",
  ]
    .filter(Boolean)
    .join("、");
  const placeholder = supports_percent
    ? `如 ${supports_off ? "off / " : ""}85% / 800K`
    : `如 ${supports_off ? "off / " : ""}900K / 900000`;
  const hint = `支持${caps}${supports_percent ? "" : "（不支持百分比）"}；空闲会话自动生效，运行中会话休眠再唤醒后生效。`;

  const commit = async (value: string) => {
    if (!props.canEdit || saving) return;
    setSaving(true);
    try {
      await setProviderAutoCompact(props.kind, value);
    } finally {
      setSaving(false);
    }
  };

  const dirty = draft.trim() !== saved;

  return (
    <>
      <Group title="上下文自动压缩" />
      <Card>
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
              onChange={(e) => setDraft(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && !e.nativeEvent.isComposing && dirty) void commit(draft);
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
          <p className={agentStyles.compactHint}>{hint}</p>
        </div>
      </Card>
    </>
  );
}
