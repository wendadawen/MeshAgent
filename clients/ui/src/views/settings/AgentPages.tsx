// 「Agents」设置：厂商列表与单个厂商的账号、用量与额度、CLI 维护。

import { Icon, VendorMark } from "../../components/Icon";
import { Button, IconButton, PhaseTag, Switch, Tag } from "../../components/controls";
import { version, VENDOR_NAME, VENDOR_PROTOCOL } from "../../state/format";
import { refreshProviders } from "../../state/hubActions";
import { useMesh } from "../../state/store";
import type { ProviderKind } from "../../state/types";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import styles from "./Settings.module.css";

export function AgentsPage(props: { onOpen: (kind: ProviderKind) => void }) {
  const providers = useMesh((s) => s.providers);
  return (
    <Card>
      {providers.length === 0 ? <EmptyRow>正在读取 Agent 信息…</EmptyRow> : null}
      {providers.map((p) => (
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
              ? `${version(p.version)} · 1 个账号 · ${p.models.length} 个模型`
              : "未检测到 CLI"
          }
          mono
        >
          <Value tone={p.available ? "ok" : "off"}>{p.available ? "可用" : "未安装"}</Value>
          <Icon name="chevR" size={14} className={styles.rowIco} />
        </Row>
      ))}
    </Card>
  );
}

export function AgentDetail(props: { kind: string; onBack: () => void }) {
  const provider = useMesh((s) => s.providers.find((p) => p.kind === props.kind) ?? null);
  if (!provider) return null;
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
        <Row label="可用模型">
          <span className={styles.tags}>
            {provider.models.map((m) => (
              <Tag key={m.id}>{m.label}</Tag>
            ))}
          </span>
        </Row>
        <Row label="防国内直连">
          <PhaseTag phase={3} />
          <Switch on={false} label="防国内直连" disabled />
        </Row>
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
