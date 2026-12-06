// 单个厂商的多账号隔离管理、出口代理/防国内直连策略与多桶额度统计卡片。

import { useEffect, useMemo, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Select, Switch, Tag, TextInput } from "../../components/controls";
import { tokens } from "../../state/format";
import { deleteAccount, refreshQuotas, saveAccount } from "../../state/hubActions";
import { customAccountsOf, defaultAccountId, proxyEntryUrl } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { AccountProfile, ProviderKind } from "../../state/types";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import styles from "./Settings.module.css";

interface DraftAccount {
  label: string;
  homeDir: string;
  apiBaseUrl: string;
  apiKey: string;
  proxyUrl: string;
  blockCnDirect: boolean;
}

const EMPTY_DRAFT: DraftAccount = {
  label: "",
  homeDir: "",
  apiBaseUrl: "",
  apiKey: "",
  proxyUrl: "",
  blockCnDirect: false,
};

export function AccountSection(props: { kind: ProviderKind; canEdit: boolean }) {
  const { kind, canEdit } = props;
  const accounts = useMesh((s) => s.accounts);
  const proxies = useMesh((s) => s.proxies);
  const allQuotas = useMesh((s) => s.quotas);
  const quotas = useMemo(() => allQuotas.filter((q) => q.provider === kind), [allQuotas, kind]);
  const online = useMesh((s) => s.connection.state === "connected");
  const [adding, setAdding] = useState(false);
  const [draft, setDraft] = useState<DraftAccount>(EMPTY_DRAFT);
  const [saving, setSaving] = useState(false);
  const [refreshingQuota, setRefreshingQuota] = useState(false);

  const defId = defaultAccountId(kind);
  const defaultProfile: AccountProfile = accounts.find((a) => a.id === defId) ?? {
    id: defId,
    provider: kind,
    label: "本机登录",
    home_dir: null,
    api_base_url: null,
    has_api_key: false,
    proxy_url: null,
    block_cn_direct: false,
  };
  const customList = customAccountsOf(accounts, kind);

  const proxyOptions = [
    { value: "", label: "直连（不走代理）" },
    ...proxies.map((p) => ({ value: proxyEntryUrl(p), label: `${p.name} (${p.scheme})` })),
  ];

  useEffect(() => {
    if (online) void refreshQuotas(kind);
  }, [online, kind]);

  const updateProfile = (profile: AccountProfile, patch: Partial<AccountProfile>) => {
    void saveAccount({ ...profile, ...patch }, null);
  };

  const submitNew = async () => {
    if (!draft.label.trim()) return;
    setSaving(true);
    const ok = await saveAccount(
      {
        id: "",
        provider: kind,
        label: draft.label.trim(),
        home_dir: draft.homeDir.trim() || null,
        api_base_url: draft.apiBaseUrl.trim() || null,
        has_api_key: false,
        proxy_url: draft.proxyUrl || null,
        block_cn_direct: draft.blockCnDirect,
      },
      draft.apiKey.trim() || null,
    );
    setSaving(false);
    if (ok) {
      setDraft(EMPTY_DRAFT);
      setAdding(false);
      void refreshQuotas(kind);
    }
  };

  const reloadQuotas = async () => {
    setRefreshingQuota(true);
    await refreshQuotas(kind);
    setRefreshingQuota(false);
  };

  return (
    <>
      <Group
        title="账号"
        extra={
          canEdit ? (
            <Button size="xs" onClick={() => setAdding((v) => !v)}>
              <Icon name={adding ? "x" : "plus"} size={13} />
              {adding ? "取消" : "添加账号"}
            </Button>
          ) : null
        }
      />
      <Card>
        <Row
          icon={
            <span className={styles.avatar} data-vendor={kind}>
              本
            </span>
          }
          label={
            <>
              本机登录
              <Tag>默认</Tag>
            </>
          }
          sub={
            defaultProfile.proxy_url
              ? `出口代理：${defaultProfile.proxy_url}`
              : "Hub 默认登录 · 直连"
          }
        >
          <Select
            value={defaultProfile.proxy_url ?? ""}
            groups={[{ options: proxyOptions }]}
            disabled={!canEdit}
            onChange={(proxy_url) =>
              updateProfile(defaultProfile, { proxy_url: proxy_url || null })
            }
          />
        </Row>
        <Row
          label="默认账号防国内直连"
          hint="开启后启动前校验代理出口非 CN，代理断线直接阻断，绝不偷偷回退直连。"
        >
          <Switch
            on={defaultProfile.block_cn_direct}
            label="默认账号防国内直连"
            disabled={!canEdit}
            onChange={(block_cn_direct) => updateProfile(defaultProfile, { block_cn_direct })}
          />
        </Row>
        {customList.map((acct) => (
          <Row
            key={acct.id}
            icon={
              <span className={styles.avatar} data-vendor={kind}>
                {acct.label.slice(0, 1)}
              </span>
            }
            label={
              <>
                {acct.label}
                {acct.has_api_key ? <Tag accent>已设密钥</Tag> : <Tag>独立目录</Tag>}
                {acct.block_cn_direct ? <Tag>防直连</Tag> : null}
              </>
            }
            sub={[
              acct.api_base_url ? `中转 ${acct.api_base_url}` : acct.home_dir,
              acct.proxy_url ? `代理 ${acct.proxy_url}` : "直连",
            ]
              .filter(Boolean)
              .join(" · ")}
          >
            <Switch
              on={acct.block_cn_direct}
              label={`${acct.label} 防国内直连`}
              disabled={!canEdit}
              onChange={(block_cn_direct) => updateProfile(acct, { block_cn_direct })}
            />
            {canEdit ? (
              <IconButton title="删除账号" onClick={() => void deleteAccount(acct.id)}>
                <Icon name="trash" size={14} />
              </IconButton>
            ) : null}
          </Row>
        ))}
        {adding && canEdit ? (
          <>
            <div className={styles.row}>
              <TextInput
                grow
                placeholder="账号名称（如 工作号 / 备用中转）"
                value={draft.label}
                onChange={(e) => setDraft((d) => ({ ...d, label: e.target.value }))}
              />
              <Select
                value={draft.proxyUrl}
                groups={[{ options: proxyOptions }]}
                onChange={(proxyUrl) => setDraft((d) => ({ ...d, proxyUrl }))}
              />
            </div>
            <div className={styles.row}>
              <TextInput
                grow
                placeholder="API 中转地址（可选，如 https://api.example.com）"
                value={draft.apiBaseUrl}
                onChange={(e) => setDraft((d) => ({ ...d, apiBaseUrl: e.target.value }))}
              />
              <TextInput
                grow
                type="password"
                placeholder="API 密钥（可选，仅加密保存于 Hub 本机）"
                value={draft.apiKey}
                onChange={(e) => setDraft((d) => ({ ...d, apiKey: e.target.value }))}
              />
            </div>
            <div className={styles.row}>
              <TextInput
                grow
                placeholder="隔离配置目录（留空自动分配 ~/.meshagent/accounts/…）"
                value={draft.homeDir}
                onChange={(e) => setDraft((d) => ({ ...d, homeDir: e.target.value }))}
              />
              <span className={styles.inline}>
                <span className={styles.switchLabel}>防国内直连</span>
                <Switch
                  on={draft.blockCnDirect}
                  label="防国内直连"
                  onChange={(blockCnDirect) => setDraft((d) => ({ ...d, blockCnDirect }))}
                />
              </span>
              <Button
                variant="primary"
                size="sm"
                disabled={saving || !draft.label.trim()}
                onClick={() => void submitNew()}
              >
                {saving ? "保存中…" : "保存"}
              </Button>
            </div>
          </>
        ) : null}
      </Card>

      <Group
        title="用量与额度"
        extra={
          <span className={styles.inline}>
            {quotas.some((q) => q.buckets.some((b) => b.source === "local_stats")) ? (
              <Tag>本地统计</Tag>
            ) : null}
            <Button
              size="xs"
              disabled={!online || refreshingQuota}
              onClick={() => void reloadQuotas()}
            >
              {refreshingQuota ? "刷新中…" : "刷新"}
            </Button>
          </span>
        }
      />
      <Card>
        {quotas.length === 0 ? (
          <EmptyRow>暂无额度数据</EmptyRow>
        ) : (
          quotas.map((q) => (
            <Row
              key={q.account_id ?? "default"}
              label={
                <>
                  {q.label}
                  {q.plan_label ? <Tag>{q.plan_label}</Tag> : null}
                </>
              }
              sub={q.buckets.map((b) => {
                const detail =
                  b.turns > 0 && !b.has_token_usage
                    ? `${b.turns} 轮 · 未上报 Token`
                    : b.cache_read_tokens > 0
                      ? `${b.turns} 轮 · ${tokens(b.input_tokens)} 入（含 ${tokens(b.cache_read_tokens)} 缓存）/ ${tokens(b.output_tokens)} 出`
                      : `${b.turns} 轮 · ${tokens(b.input_tokens)} 入 / ${tokens(b.output_tokens)} 出`;
                return (
                  <div key={b.label}>
                    {b.label}：{detail}
                  </div>
                );
              })}
            >
              <Value tone={q.logged_in ? "ok" : "off"}>{q.logged_in ? "已就绪" : "未登录"}</Value>
            </Row>
          ))
        )}
      </Card>
    </>
  );
}
