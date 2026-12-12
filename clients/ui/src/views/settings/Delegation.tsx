// Hub 全局协作授权展示组件：纯 props 驱动，由用户显式勾选可派工模型，与「模型显示」独立。

import { useMemo, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, Tag, TextInput } from "../../components/controls";
import type { ProviderInfo, ProviderKind } from "../../protocol";
import { Card, EmptyRow, Group } from "./parts";
import styles from "./Delegation.module.css";

export interface DelegationProps {
  providers: readonly ProviderInfo[];
  vendorNames: Readonly<Record<ProviderKind, string>>;
  delegatedModels: Readonly<Partial<Record<ProviderKind, string[]>>>;
  online: boolean;
  canEdit: boolean;
  ready: boolean;
  loading: boolean;
  saving: boolean;
  refreshing: boolean;
  loadError: string | null;
  saveError: string | null;
  onToggle: (provider: ProviderKind, modelId: string) => void;
  onClear: () => void;
  onRefresh: () => void;
  onRetry: () => void;
}

type ItemState = "active" | "uninstalled" | "missing" | "unprobed";

interface SelectedEntry {
  provider: ProviderKind;
  vendorLabel: string;
  modelId: string;
  label: string;
  state: ItemState;
  badge: string | null;
}

interface VendorTab {
  kind: ProviderKind;
  vendorLabel: string;
  provider: ProviderInfo | null;
  selectedIds: string[];
}

interface ModelRow {
  id: string;
  label: string;
  checked: boolean;
  badge: string | null;
  showId: boolean;
}

function classifyDelegated(
  provider: ProviderInfo | null,
  modelId: string,
): { label: string; state: ItemState; badge: string | null } {
  if (!provider) {
    return { label: modelId, state: "unprobed", badge: "未检测到" };
  }
  const matched = provider.models.find((m) => m.id === modelId);
  if (!provider.available) {
    return { label: matched?.label ?? modelId, state: "uninstalled", badge: "未安装" };
  }
  if (matched) {
    return { label: matched.label, state: "active", badge: null };
  }
  if (provider.models.length === 0) {
    return { label: modelId, state: "unprobed", badge: "未检测到" };
  }
  return { label: modelId, state: "missing", badge: "已失效" };
}

export function Delegation(props: DelegationProps) {
  const [selectedVendor, setSelectedVendor] = useState<ProviderKind | null>(null);
  const [query, setQuery] = useState("");

  const { vendorTabs, selectedEntries } = useMemo(() => {
    const providerMap = new Map<ProviderKind, ProviderInfo>();
    const order: ProviderKind[] = [];
    for (const p of props.providers) {
      providerMap.set(p.kind, p);
      order.push(p.kind);
    }
    const extraKinds = (Object.keys(props.delegatedModels) as ProviderKind[])
      .filter((k) => !providerMap.has(k) && (props.delegatedModels[k]?.length ?? 0) > 0)
      .sort();
    for (const k of extraKinds) order.push(k);

    const tabs: VendorTab[] = [];
    const entries: SelectedEntry[] = [];
    for (const kind of order) {
      const provider = providerMap.get(kind) ?? null;
      const vendorLabel = props.vendorNames[kind] ?? kind;
      const selectedIds = props.delegatedModels[kind] ?? [];
      tabs.push({ kind, vendorLabel, provider, selectedIds });
      for (const modelId of selectedIds) {
        const info = classifyDelegated(provider, modelId);
        entries.push({
          provider: kind,
          vendorLabel,
          modelId,
          label: info.label,
          state: info.state,
          badge: info.badge,
        });
      }
    }
    return { vendorTabs: tabs, selectedEntries: entries };
  }, [props.providers, props.delegatedModels, props.vendorNames]);

  const activeTab = useMemo(() => {
    if (selectedVendor) {
      const found = vendorTabs.find((t) => t.kind === selectedVendor);
      if (found) return found;
    }
    return (
      vendorTabs.find((t) => t.selectedIds.length > 0) ??
      vendorTabs.find((t) => t.provider?.available) ??
      vendorTabs[0] ??
      null
    );
  }, [vendorTabs, selectedVendor]);

  const rows = useMemo((): ModelRow[] => {
    if (!activeTab) return [];
    const selectedSet = new Set(activeTab.selectedIds);
    const provider = activeTab.provider;
    const probed = provider?.available ? provider.models : [];
    const probedIds = new Set(probed.map((m) => m.id));
    const list: ModelRow[] = [];

    // 失效、未安装或未探测到的已授权模型置顶保留，便于用户随时单独撤销。
    for (const modelId of activeTab.selectedIds) {
      if (probedIds.has(modelId)) continue;
      const info = classifyDelegated(provider, modelId);
      list.push({
        id: modelId,
        label: info.label,
        checked: true,
        badge: info.badge,
        showId: info.label !== modelId,
      });
    }
    for (const model of probed) {
      list.push({
        id: model.id,
        label: model.label,
        checked: selectedSet.has(model.id),
        badge: null,
        showId: false,
      });
    }
    return list;
  }, [activeTab]);

  const keyword = query.trim().toLowerCase();
  const filteredRows = useMemo(
    () =>
      keyword
        ? rows.filter(
            (r) => r.label.toLowerCase().includes(keyword) || r.id.toLowerCase().includes(keyword),
          )
        : rows,
    [rows, keyword],
  );

  const editable = props.canEdit && props.ready && !props.loading && !props.saving;
  const title = props.ready ? `协作允许模型（已选 ${selectedEntries.length}）` : "协作允许模型";

  const activeHint = (() => {
    if (!activeTab) return null;
    if (!activeTab.provider) {
      return "暂未探测到该 Agent，已有授权已保留；可取消勾选以撤销，不会自动清除。";
    }
    if (!activeTab.provider.available) {
      return activeTab.selectedIds.length > 0
        ? "未检测到 CLI，暂不可授权新模型；已有授权可随时撤销。"
        : "未检测到 CLI，安装并刷新后可授权模型。";
    }
    if (activeTab.provider.models.length === 0) {
      return activeTab.selectedIds.length > 0
        ? "暂未探测到可用模型，已有授权已保留；可刷新重试或取消勾选撤销。"
        : "暂未探测到可用模型，可点击刷新重试。";
    }
    return null;
  })();

  return (
    <>
      <Group
        title={title}
        extra={
          <>
            <Button
              size="xs"
              disabled={!props.online || props.refreshing || props.saving}
              onClick={props.onRefresh}
            >
              <Icon name="refresh" size={12} />
              {props.refreshing ? "刷新中…" : "刷新"}
            </Button>
            {props.ready && selectedEntries.length > 0 ? (
              <Button size="xs" disabled={!editable} onClick={props.onClear}>
                清空授权
              </Button>
            ) : null}
          </>
        }
      />
      <Card>
        {!props.ready ? (
          props.loadError ? (
            <div className={`${styles.notice} ${styles.noticeErr}`} role="alert">
              <span>读取协作授权失败：{props.loadError}</span>
              <Button size="xs" disabled={!props.online || props.loading} onClick={props.onRetry}>
                重试
              </Button>
            </div>
          ) : (
            <EmptyRow>
              {props.online ? "正在读取协作授权…" : "连接 Hub 后查看与配置协作授权"}
            </EmptyRow>
          )
        ) : (
          <>
            <div className={styles.summary}>
              <p className={styles.summaryText}>
                {selectedEntries.length === 0
                  ? "当前未授权任何模型（默认全部禁止）。仅你主动勾选的模型允许主 Agent 在协作时调度，与“模型显示”独立。"
                  : "主 Agent 仅可调度以下已勾选的模型，与“模型显示”独立。"}
                {!props.online
                  ? " 当前离线，暂不可修改。"
                  : !props.canEdit
                    ? " 仅管理员可修改。"
                    : ""}
              </p>
              {selectedEntries.length > 0 ? (
                <div className={styles.chips} aria-label="已授权模型">
                  {selectedEntries.map((item) => (
                    <span
                      key={`${item.provider}:${item.modelId}`}
                      className={
                        item.state === "active" ? styles.chip : `${styles.chip} ${styles.chipWarn}`
                      }
                    >
                      <VendorMark kind={item.provider} title={item.vendorLabel} />
                      <span className={styles.chipLabel}>
                        <span className={styles.chipVendor}>{item.vendorLabel} · </span>
                        {item.label}
                      </span>
                      {item.badge ? <Tag>{item.badge}</Tag> : null}
                      <button
                        type="button"
                        className={styles.chipRemove}
                        disabled={!editable}
                        aria-label={`撤销 ${item.vendorLabel} ${item.label}`}
                        title="撤销授权"
                        onClick={() => props.onToggle(item.provider, item.modelId)}
                      >
                        <Icon name="x" size={12} />
                      </button>
                    </span>
                  ))}
                </div>
              ) : null}
            </div>

            {props.saveError ? (
              <div className={`${styles.notice} ${styles.noticeErr}`} role="alert">
                <span>保存协作授权失败（未生效）：{props.saveError}</span>
              </div>
            ) : null}

            {vendorTabs.length === 0 ? (
              <EmptyRow>暂未检测到可用 Agent，探测恢复后可在此选择模型</EmptyRow>
            ) : (
              <>
                <div className={styles.tabs} role="tablist" aria-label="按 Agent 选择协作授权模型">
                  {vendorTabs.map((tab) => {
                    const active = activeTab?.kind === tab.kind;
                    const unavailable = tab.provider !== null && !tab.provider.available;
                    return (
                      <button
                        key={tab.kind}
                        type="button"
                        role="tab"
                        aria-selected={active}
                        className={
                          active
                            ? `${styles.tab} ${styles.tabOn}`
                            : unavailable
                              ? `${styles.tab} ${styles.tabMuted}`
                              : styles.tab
                        }
                        onClick={() => {
                          setSelectedVendor(tab.kind);
                          setQuery("");
                        }}
                      >
                        <VendorMark kind={tab.kind} title={tab.vendorLabel} />
                        <span>{tab.vendorLabel}</span>
                        {tab.selectedIds.length > 0 ? (
                          <span className={styles.tabCount}>{tab.selectedIds.length}</span>
                        ) : unavailable ? (
                          <Tag>未安装</Tag>
                        ) : null}
                      </button>
                    );
                  })}
                </div>

                {rows.length > 6 ? (
                  <div className={styles.search}>
                    <TextInput
                      grow
                      value={query}
                      placeholder="搜索可授权模型…"
                      aria-label="搜索可授权模型"
                      onChange={(e) => setQuery(e.target.value)}
                    />
                  </div>
                ) : null}

                {rows.length > 0 ? (
                  <div className={styles.list}>
                    {filteredRows.length === 0 ? (
                      <EmptyRow>没有匹配的模型</EmptyRow>
                    ) : (
                      filteredRows.map((row) => (
                        <button
                          key={row.id}
                          type="button"
                          role="checkbox"
                          aria-checked={row.checked}
                          disabled={!editable}
                          className={row.checked ? styles.item : `${styles.item} ${styles.itemOff}`}
                          onClick={() => activeTab && props.onToggle(activeTab.kind, row.id)}
                        >
                          <span
                            className={row.checked ? `${styles.box} ${styles.boxOn}` : styles.box}
                          >
                            {row.checked ? <Icon name="check" size={12} /> : null}
                          </span>
                          <span className={styles.itemText}>
                            <span className={styles.itemName}>{row.label}</span>
                            {row.showId ? <span className={styles.itemId}>{row.id}</span> : null}
                          </span>
                          {row.badge ? <Tag>{row.badge}</Tag> : null}
                        </button>
                      ))
                    )}
                  </div>
                ) : null}

                {activeHint ? <div className={styles.hintRow}>{activeHint}</div> : null}
              </>
            )}
          </>
        )}
      </Card>
    </>
  );
}
