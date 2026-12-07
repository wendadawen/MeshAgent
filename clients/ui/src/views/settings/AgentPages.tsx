// 「Agents」设置：厂商列表与单个厂商的账号、模型显示控制、用量与额度、CLI 维护。

import { useEffect, useMemo, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, IconButton, Tag, TextInput } from "../../components/controls";
import { version, VENDOR_NAME, VENDOR_PROTOCOL } from "../../state/format";
import {
  refreshProviders,
  setProviderAutoCompact,
  setProviderEnabledModels,
  toggleProviderModel,
} from "../../state/hubActions";
import { customAccountsOf, filterVisibleModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { ProviderKind } from "../../state/types";
import { AccountSection } from "./AccountCard";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import styles from "./Settings.module.css";

export function AgentsPage(props: { onOpen: (kind: ProviderKind) => void }) {
  const providers = useMesh((s) => s.providers);
  const enabledModels = useMesh((s) => s.enabledModels);
  const accounts = useMesh((s) => s.accounts);
  return (
    <Card>
      {providers.length === 0 ? <EmptyRow>正在读取 Agent 信息…</EmptyRow> : null}
      {providers.map((p) => {
        const custom = enabledModels[p.kind];
        const enabledCount = filterVisibleModels(p.models, custom).length;
        const acctCount = 1 + customAccountsOf(accounts, p.kind).length;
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
                <Tag>{VENDOR_PROTOCOL[p.kind]}</Tag>
              </>
            }
            sub={
              p.available
                ? `${version(p.version)} · ${acctCount} 个账号 · ${modelSummary}`
                : "未检测到 CLI"
            }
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
  const canEdit = connection.state === "connected" && currentLink?.level === "admin";
  const [query, setQuery] = useState("");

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
        <Tag>{VENDOR_PROTOCOL[provider.kind]}</Tag>
      </div>
      <AccountSection kind={provider.kind} canEdit={canEdit} />
      <Group
        title={`模型显示（${enabledCount}/${provider.models.length}）`}
        extra={
          provider.models.length > 0 ? (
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
          ) : null
        }
      />
      <Card>
        {provider.models.length === 0 ? (
          <EmptyRow>未检测到可用模型</EmptyRow>
        ) : (
          <>
            {provider.models.length > 6 ? (
              <div className={styles.modelSearch}>
                <TextInput
                  grow
                  value={query}
                  onChange={(e) => setQuery(e.target.value)}
                  placeholder="搜索模型名称，勾选后在新建会话和选模型时显示…"
                />
              </div>
            ) : null}
            <div className={styles.modelList}>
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
                      className={on ? styles.modelRow : `${styles.modelRow} ${styles.modelOff}`}
                      onClick={() => void toggleProviderModel(provider.kind, m.id, allIds)}
                    >
                      <span
                        className={on ? `${styles.modelBox} ${styles.modelBoxOn}` : styles.modelBox}
                      >
                        {on ? <Icon name="check" size={12} /> : null}
                      </span>
                      <span className={styles.modelName}>{m.label}</span>
                      {m.supports_image ? null : <Tag>不收图片</Tag>}
                    </button>
                  );
                })
              )}
            </div>
          </>
        )}
      </Card>
      <AutoCompactSection kind={provider.kind} canEdit={canEdit} />
      <Group title="CLI" />
      <Card>
        <Row label="版本" sub={provider.available ? provider.label : "未检测到 CLI"}>
          <Value>{provider.available ? version(provider.version) : "—"}</Value>
        </Row>
        <Row label="状态检测">
          <Button size="xs" onClick={() => void refreshProviders()}>
            重新检测
          </Button>
        </Row>
      </Card>
    </>
  );
}

interface AutoCompactPreset {
  label: string;
  value: string;
}

interface AutoCompactMeta {
  presets: AutoCompactPreset[];
  placeholder: string;
  hint: string;
}

const AUTO_COMPACT_META: Partial<Record<ProviderKind, AutoCompactMeta>> = {
  agy: {
    presets: [
      { label: "默认 (~512K)", value: "" },
      { label: "80%", value: "80%" },
      { label: "90%", value: "90%" },
      { label: "95%", value: "95%" },
    ],
    placeholder: "如 85% / 900K / 900000",
    hint: "Agy 最高可调高至接近模型窗口上限，不支持彻底关闭；空闲会话自动生效，运行中会话休眠再唤醒后生效。",
  },
  claude: {
    presets: [
      { label: "默认", value: "" },
      { label: "关闭（仅手动）", value: "off" },
      { label: "85%", value: "85%" },
      { label: "95%", value: "95%" },
    ],
    placeholder: "如 off / 85% / 800K",
    hint: "支持关闭自动压缩（off）、百分比或具体 token 上限；空闲会话自动生效，运行中会话休眠再唤醒后生效。",
  },
  codex: {
    presets: [
      { label: "默认", value: "" },
      { label: "关闭（仅手动）", value: "off" },
      { label: "900K", value: "900000" },
    ],
    placeholder: "如 off / 900K / 900000",
    hint: "Codex 支持关闭自动压缩（off）或具体 token 上限（不支持百分比）；空闲会话自动生效。",
  },
};

function AutoCompactSection(props: { kind: ProviderKind; canEdit: boolean }) {
  const saved = useMesh((s) => s.autoCompact[props.kind] ?? "");
  const [draft, setDraft] = useState(saved);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    setDraft(saved);
  }, [saved]);

  if (props.kind === "cursor") {
    return (
      <>
        <Group title="上下文自动压缩" />
        <Card>
          <Row label="触发阈值" sub="Cursor 由云端管理上下文，不支持自定义自动压缩阈值">
            <Value tone="off">云端托管</Value>
          </Row>
        </Card>
      </>
    );
  }

  const meta = AUTO_COMPACT_META[props.kind];
  if (!meta) return null;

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
        <div className={styles.compactBody}>
          <div className={styles.compactChips}>
            {meta.presets.map((preset) => {
              const active = saved === preset.value;
              return (
                <button
                  key={preset.label}
                  type="button"
                  disabled={!props.canEdit || saving}
                  className={
                    active ? `${styles.compactChip} ${styles.compactChipOn}` : styles.compactChip
                  }
                  onClick={() => void commit(preset.value)}
                >
                  {preset.label}
                </button>
              );
            })}
          </div>
          <div className={styles.compactForm}>
            <TextInput
              grow
              value={draft}
              disabled={!props.canEdit || saving}
              placeholder={meta.placeholder}
              onChange={(e) => setDraft(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && dirty) void commit(draft);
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
          <p className={styles.compactHint}>{meta.hint}</p>
        </div>
      </Card>
    </>
  );
}
