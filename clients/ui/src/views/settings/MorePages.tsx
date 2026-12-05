// 用量（第 5 期）、外部 MCP（第 4 期）与关于页。

import { VendorMark } from "../../components/Icon";
import { Button, PhaseTag, Switch, TextInput } from "../../components/controls";
import { VENDOR_NAME } from "../../state/format";
import { useMesh } from "../../state/store";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import styles from "./Settings.module.css";

export function UsagePage() {
  const providers = useMesh((s) => s.providers);
  const count = useMesh((s) => s.sessions.length);
  return (
    <>
      <div className={styles.kpis}>
        <div className={styles.kpi}>
          <small>本月花费</small>
          <b>—</b>
          <span>暂无用量数据</span>
        </div>
        <div className={styles.kpi}>
          <small>Tokens</small>
          <b>—</b>
          <span>输入 + 输出</span>
        </div>
        <div className={styles.kpi}>
          <small>会话</small>
          <b>{count}</b>
          <span>当前 Hub</span>
        </div>
      </div>
      <Group title="近 14 天" />
      <Card>
        <EmptyRow>暂无用量数据</EmptyRow>
      </Card>
      <Group title="按 Agent" />
      <Card>
        {providers.map((p) => (
          <Row key={p.kind} icon={<VendorMark kind={p.kind} />} label={VENDOR_NAME[p.kind]}>
            <Value tone="off">—</Value>
          </Row>
        ))}
      </Card>
      <Group title="会话花费排行" />
      <Card>
        <EmptyRow>暂无</EmptyRow>
      </Card>
      <Group title="按账号" />
      <Card>
        <EmptyRow>暂无</EmptyRow>
      </Card>
    </>
  );
}

export function McpPage() {
  return (
    <Card>
      <EmptyRow>暂无外部 MCP</EmptyRow>
      <div className={styles.row}>
        <TextInput placeholder="名称" className={styles.nameInput} disabled />
        <TextInput grow placeholder="命令或 URL" disabled />
        <PhaseTag phase={4} />
        <Button size="sm" disabled>
          添加
        </Button>
      </div>
    </Card>
  );
}

export function AboutPage() {
  const connection = useMesh((s) => s.connection);
  const ver = connection.state === "connected" ? `v${connection.server.version}` : "—";
  return (
    <Card>
      <Row label="MeshAgent" sub={ver} mono>
        <PhaseTag phase={5} />
        <Button size="sm" disabled>
          检查更新
        </Button>
      </Row>
      <Row label="自动更新">
        <PhaseTag phase={5} />
        <Switch on={false} label="自动更新" disabled />
      </Row>
      <Row label="项目主页" sub="github.com/wendadawen/MeshAgent" mono />
    </Card>
  );
}
