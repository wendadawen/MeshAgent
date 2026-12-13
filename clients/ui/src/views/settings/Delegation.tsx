// Hub 全局协作授权展示组件：纯 props 驱动，分 Agent 勾选并支持撤销失效/未安装项。

import { Icon, VendorMark } from "../../components/Icon";
import { Button, Tag } from "../../components/controls";
import type { ProviderInfo, ProviderKind } from "../../protocol";
import { Card, EmptyRow, Group, Row } from "./parts";
import styles from "./Delegation.module.css";

export interface DelegationProps {
  providers: readonly ProviderInfo[];
  vendorNames: Readonly<Record<ProviderKind, string>>;
  delegatedModels: Readonly<Partial<Record<ProviderKind, string[]>>>;
  ready: boolean;
  canEdit: boolean;
  busy: boolean;
  onToggle: (provider: ProviderKind, modelId: string) => void;
  onClear: () => void;
}

interface StaleItem {
  provider: ProviderKind;
  vendorLabel: string;
  modelId: string;
  label: string;
  badge: string;
}

export function Delegation(props: DelegationProps) {
  const providerMap = new Map(props.providers.map((p) => [p.kind, p]));
  const availableProviders = props.providers.filter((p) => p.available && p.models.length > 0);
  const staleItems: StaleItem[] = [];
  let selectedCount = 0;

  for (const kind of Object.keys(props.delegatedModels) as ProviderKind[]) {
    const ids = props.delegatedModels[kind];
    if (!ids?.length) continue;
    const provider = providerMap.get(kind);
    const vendorLabel = props.vendorNames[kind] ?? kind;
    for (const modelId of ids) {
      selectedCount += 1;
      const matched = provider?.models.find((m) => m.id === modelId);
      if (provider?.available && matched) continue;
      const badge = !provider
        ? "未检测到"
        : !provider.available
          ? "未安装"
          : provider.models.length === 0
            ? "未检测到"
            : "已失效";
      staleItems.push({
        provider: kind,
        vendorLabel,
        modelId,
        label: matched?.label ?? modelId,
        badge,
      });
    }
  }

  const editable = props.ready && props.canEdit && !props.busy;

  return (
    <>
      <Group
        title={props.ready ? `协作允许模型（已选 ${selectedCount}）` : "协作允许模型"}
        extra={
          props.ready && selectedCount > 0 ? (
            <Button size="xs" disabled={!editable} onClick={props.onClear}>
              清空
            </Button>
          ) : null
        }
      />
      <Card>
        {!props.ready ? (
          <EmptyRow>等待同步 Hub 设置…</EmptyRow>
        ) : (
          <>
            <Row
              label={selectedCount === 0 ? "默认全部禁止" : `已授权 ${selectedCount} 个模型`}
              hint="仅主动勾选的模型允许主 Agent 在协作时调度，与“模型显示”独立。"
            />
            {staleItems.map((item) => (
              <Row
                key={`stale:${item.provider}:${item.modelId}`}
                icon={<VendorMark kind={item.provider} title={item.vendorLabel} />}
                label={
                  <>
                    {item.label}
                    <Tag>{item.badge}</Tag>
                  </>
                }
                sub={item.vendorLabel}
              >
                <Button
                  size="xs"
                  disabled={!editable}
                  aria-label={`撤销 ${item.vendorLabel} ${item.label}`}
                  onClick={() => props.onToggle(item.provider, item.modelId)}
                >
                  撤销
                </Button>
              </Row>
            ))}
            {availableProviders.length === 0 && staleItems.length === 0 ? (
              <EmptyRow>暂未检测到可用模型</EmptyRow>
            ) : (
              availableProviders.map((provider) => {
                const selected = props.delegatedModels[provider.kind] ?? [];
                const vendorLabel = props.vendorNames[provider.kind] ?? provider.kind;
                return (
                  <div key={provider.kind} className={styles.vendor}>
                    <div className={styles.vendorHead}>
                      <VendorMark kind={provider.kind} title={vendorLabel} />
                      <span>{vendorLabel}</span>
                      {selected.length > 0 ? <Tag accent>已选 {selected.length}</Tag> : null}
                    </div>
                    <div className={styles.list}>
                      {provider.models.map((m) => {
                        const on = selected.includes(m.id);
                        return (
                          <button
                            key={m.id}
                            type="button"
                            role="checkbox"
                            aria-checked={on}
                            disabled={!editable}
                            className={on ? styles.item : `${styles.item} ${styles.itemOff}`}
                            onClick={() => props.onToggle(provider.kind, m.id)}
                          >
                            <span className={on ? `${styles.box} ${styles.boxOn}` : styles.box}>
                              {on ? <Icon name="check" size={12} /> : null}
                            </span>
                            <span className={styles.name}>{m.label}</span>
                          </button>
                        );
                      })}
                    </div>
                  </div>
                );
              })
            )}
          </>
        )}
      </Card>
    </>
  );
}
