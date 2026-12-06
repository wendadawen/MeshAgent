// 「Agents」设置：厂商列表与单个厂商的账号、模型显示控制、用量与额度、CLI 维护。

import { useMemo, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, IconButton, PhaseTag, Switch, Tag, TextInput } from "../../components/controls";
import { version, VENDOR_NAME, VENDOR_PROTOCOL } from "../../state/format";
import {
  refreshProviders,
  setProviderEnabledModels,
  toggleProviderModel,
} from "../../state/hubActions";
import { filterVisibleModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { ProviderKind } from "../../state/types";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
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
                <Tag>{VENDOR_PROTOCOL[p.kind]}</Tag>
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
      <Group
        title="账号"
        extra={
          <>
            <PhaseTag phase={3} />
            <Button size="xs" disabled>
              <Icon name="plus" size={13} />
              添加账号
            </Button>
          </>
        }
      />
      <Card>
        <Row
          icon={
            <span className={styles.avatar} data-vendor={provider.kind}>
              本
            </span>
          }
          label={
            <>
              本机登录
              <Tag>官方登录</Tag>
            </>
          }
          sub="Hub 上的默认登录 · 直连"
        />
        <Row label="防国内直连">
          <PhaseTag phase={3} />
          <Switch on={false} label="防国内直连" disabled />
        </Row>
      </Card>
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
      <Group title="用量与额度" extra={<PhaseTag phase={3} />} />
      <Card>
        <EmptyRow>暂无额度数据</EmptyRow>
      </Card>
      <Group title="CLI" />
      <Card>
        <Row label="版本" sub={provider.available ? provider.label : "未检测到 CLI"}>
          <Value>{provider.available ? version(provider.version) : "—"}</Value>
        </Row>
        <Row label="自动升级">
          <PhaseTag phase={3} />
          <Switch on={false} label="自动升级" disabled />
        </Row>
        <Row label="维护">
          <Button size="xs" onClick={() => void refreshProviders()}>
            重新检测
          </Button>
          <PhaseTag phase={3} />
          <Button variant="danger" size="xs" disabled>
            卸载
          </Button>
        </Row>
      </Card>
    </>
  );
}
