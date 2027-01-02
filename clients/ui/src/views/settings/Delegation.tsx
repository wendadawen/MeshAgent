// 「协作」子页：并发上限，以及哪些模型可以被派去协作；失效或未安装的授权可单独撤销。

import { VendorMark } from "../../components/Icon";
import { Button, Select, Tag } from "../../components/controls";
import type { ProviderInfo, ProviderKind } from "../../protocol";
import { Card, EmptyRow, Group, ModelCheckRow, Row } from "./parts";
import agentStyles from "./SettingsPages.module.css";

const MAX_CHILDREN_PRESETS = [4, 8, 16, 32, 64, 128, 256] as const;

function maxChildrenOptions(current: number | null) {
  const values = [
    ...new Set([...MAX_CHILDREN_PRESETS, ...(current !== null && current >= 1 ? [current] : [])]),
  ].sort((a, b) => a - b);
  return values.map((n) => ({ value: String(n), label: String(n) }));
}

interface DelegationProps {
  providers: readonly ProviderInfo[];
  vendorNames: Readonly<Record<ProviderKind, string>>;
  delegatedModels: Readonly<Partial<Record<ProviderKind, string[]>>>;
  maxRunningChildren: number | null;
  ready: boolean;
  canEdit: boolean;
  busy: boolean;
  onToggle: (provider: ProviderKind, modelId: string) => void;
  onChangeMaxRunningChildren: (limit: number) => void;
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
      <Card>
        <Row label="并发上限">
          <Select
            title="并发上限"
            value={String(props.maxRunningChildren ?? "")}
            disabled={!editable || props.maxRunningChildren === null}
            groups={[{ options: maxChildrenOptions(props.maxRunningChildren) }]}
            onChange={(v) => props.onChangeMaxRunningChildren(Number(v))}
          />
        </Row>
      </Card>
      <Group
        title={props.ready && selectedCount > 0 ? `协作模型 · ${selectedCount}` : "协作模型"}
      />
      <Card>
        {!props.ready ? (
          <EmptyRow>等待同步 Hub 设置…</EmptyRow>
        ) : (
          <>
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
                  variant="link"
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
                  <div key={provider.kind} className={agentStyles.vendor}>
                    <div className={agentStyles.vendorHead}>
                      <VendorMark kind={provider.kind} title={vendorLabel} />
                      <span>{vendorLabel}</span>
                      {selected.length > 0 ? <Tag accent>已选 {selected.length}</Tag> : null}
                    </div>
                    <div className={agentStyles.vendorList}>
                      {provider.models.map((m) => (
                        <ModelCheckRow
                          key={m.id}
                          label={m.label}
                          checked={selected.includes(m.id)}
                          disabled={!editable}
                          onToggle={() => props.onToggle(provider.kind, m.id)}
                        />
                      ))}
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
