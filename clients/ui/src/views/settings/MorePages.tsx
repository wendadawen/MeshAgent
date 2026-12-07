// 外部 MCP（第 4 期）与关于页；用量页拆分在 UsagePage.tsx。

import { useEffect, useState } from "react";
import type { UpdateMirrorMode } from "../../bridge/interface";
import { Button, PhaseTag, Select, Switch, TextInput } from "../../components/controls";
import { useMesh } from "../../state/store";
import { checkForUpdates, installUpdate, saveUpdateConfig, useUpdater } from "../../state/updater";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import styles from "./Settings.module.css";

export { UsagePage } from "./UsagePage";

const MIRROR_MODES: { value: UpdateMirrorMode; label: string }[] = [
  { value: "auto", label: "自动（国内加速）" },
  { value: "direct", label: "直连 GitHub" },
  { value: "custom", label: "自定义镜像" },
];

export function McpPage() {
  return (
    <Card>
      <EmptyRow>暂无外部 MCP</EmptyRow>
      <div className={styles.row}>
        <TextInput placeholder="名称" className={styles.shortInput} disabled />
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
  const supported = useUpdater((s) => s.supported);
  const update = useUpdater((s) => s.state);
  const config = useUpdater((s) => s.config);
  const [customUrl, setCustomUrl] = useState(config.customUrl);

  useEffect(() => {
    setCustomUrl(config.customUrl);
  }, [config.customUrl]);

  const appVer = update.current
    ? `v${update.current}`
    : connection.state === "connected"
      ? `v${connection.server.version}`
      : "—";

  const statusText = (() => {
    switch (update.status) {
      case "checking":
        return "正在检查更新…";
      case "up_to_date":
        return `${appVer} · 已是最新版本`;
      case "available":
        return `${appVer} · 发现新版本 v${update.version}`;
      case "downloading":
        return `正在下载 v${update.version}（${update.percent}%）`;
      case "installing":
        return `正在准备安装 v${update.version}…`;
      case "error":
        return `${appVer} · 检查失败：${update.message}`;
      default:
        return appVer;
    }
  })();

  const busy =
    update.status === "checking" ||
    update.status === "downloading" ||
    update.status === "installing";

  return (
    <>
      <Group title="版本与更新" />
      <Card>
        <Row label="MeshAgent" sub={statusText} mono={update.status === "idle"}>
          {supported ? (
            update.status === "available" ? (
              <Button size="sm" variant="primary" onClick={() => void installUpdate()}>
                立即更新
              </Button>
            ) : (
              <Button size="sm" disabled={busy} onClick={() => void checkForUpdates()}>
                {update.status === "checking" ? "检查中…" : "检查更新"}
              </Button>
            )
          ) : (
            <Value tone="off">当前平台暂不支持应用内更新</Value>
          )}
        </Row>
        {supported ? (
          <Row label="启动时自动检查更新" hint="发现新版本后在顶部提示，需要你确认才会下载安装。">
            <Switch
              on={config.autoCheck}
              label="启动时自动检查更新"
              onChange={(autoCheck) => void saveUpdateConfig({ autoCheck })}
            />
          </Row>
        ) : null}
        <Row label="项目主页" sub="github.com/wendadawen/MeshAgent" mono />
      </Card>
      {supported ? (
        <>
          <Group title="下载加速" />
          <Card>
            <Row
              label="更新源"
              sub={`内置国内镜像：${config.builtinMirrors.join("、")}`}
              hint="安装包强制校验证书签名，走加速镜像不会影响安全性；镜像不通时自动回落直连。"
            >
              <Select
                value={config.mode}
                groups={[{ options: MIRROR_MODES }]}
                onChange={(v) => void saveUpdateConfig({ mode: v as UpdateMirrorMode })}
              />
            </Row>
            {config.mode === "custom" ? (
              <div className={styles.row}>
                <TextInput
                  grow
                  value={customUrl}
                  onChange={(e) => setCustomUrl(e.target.value)}
                  placeholder="https://你的加速镜像域名/"
                />
                <Button
                  size="sm"
                  variant="primary"
                  onClick={() => void saveUpdateConfig({ mode: "custom", customUrl })}
                >
                  保存
                </Button>
              </div>
            ) : null}
          </Card>
        </>
      ) : null}
    </>
  );
}
