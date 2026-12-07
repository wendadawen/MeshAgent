// 外部 MCP 管理页与关于页；用量页拆分在 UsagePage.tsx。

import { useEffect, useState } from "react";
import { Button, Select, Switch, TextInput } from "../../components/controls";
import { deleteExternalMcp, loadExternalMcps, saveExternalMcp } from "../../state/hubActions";
import { useMesh } from "../../state/store";
import type { ExternalMcpServer } from "../../state/types";
import {
  checkForUpdates,
  installUpdate,
  saveUpdateConfig,
  useUpdater,
  type UpdateMirrorMode,
} from "../../state/updater";
import { useConfirmAction } from "../hooks";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import styles from "./Settings.module.css";

export { UsagePage } from "./UsagePage";

const MIRROR_MODES: { value: UpdateMirrorMode; label: string }[] = [
  { value: "auto", label: "自动（国内加速）" },
  { value: "direct", label: "直连 GitHub" },
  { value: "custom", label: "自定义镜像" },
];

function parseEnvLines(raw: string): [string, string][] {
  const out: [string, string][] = [];
  for (const line of raw.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    const eq = trimmed.indexOf("=");
    if (eq <= 0) continue;
    const k = trimmed.slice(0, eq).trim();
    const v = trimmed.slice(eq + 1).trim();
    if (k) out.push([k, v]);
  }
  return out;
}

export function McpPage() {
  const servers = useMesh((s) => s.externalMcps);
  const [name, setName] = useState("");
  const [command, setCommand] = useState("");
  const [argsText, setArgsText] = useState("");
  const [envText, setEnvText] = useState("");
  const [saving, setSaving] = useState(false);
  const confirmDel = useConfirmAction();

  useEffect(() => {
    void loadExternalMcps();
  }, []);

  const editServer = (server: ExternalMcpServer) => {
    setName(server.name);
    setCommand(server.command);
    setArgsText(server.args.join(" "));
    setEnvText(server.env.map(([k, v]) => `${k}=${v}`).join("\n"));
  };

  const resetForm = () => {
    setName("");
    setCommand("");
    setArgsText("");
    setEnvText("");
  };

  const submit = async () => {
    const cleanName = name.trim();
    const cleanCmd = command.trim();
    if (!cleanName || !cleanCmd) return;
    setSaving(true);
    const args = argsText
      .split(/\s+/)
      .map((s) => s.trim())
      .filter(Boolean);
    const env = parseEnvLines(envText);
    const ok = await saveExternalMcp({ name: cleanName, command: cleanCmd, args, env });
    setSaving(false);
    if (ok) resetForm();
  };

  return (
    <>
      <Group title="已配置外部 MCP（stdio）" />
      <Card>
        {servers.length === 0 ? (
          <EmptyRow>暂无外部 MCP（所有会话通用，修改后空闲会话下轮自动重载）</EmptyRow>
        ) : (
          servers.map((server) => (
            <Row
              key={server.name}
              label={server.name}
              sub={
                `${server.command}${server.args.length > 0 ? ` ${server.args.join(" ")}` : ""}` +
                (server.env.length > 0 ? ` · ${server.env.length} 项环境变量` : "")
              }
              mono
            >
              <Button size="sm" onClick={() => editServer(server)}>
                编辑
              </Button>
              <Button
                size="sm"
                variant={confirmDel.armed === server.name ? "danger" : undefined}
                onClick={() =>
                  confirmDel.trigger(server.name, () => void deleteExternalMcp(server.name))
                }
              >
                {confirmDel.armed === server.name ? "确认删除" : "删除"}
              </Button>
            </Row>
          ))
        )}
      </Card>

      <Group title="添加或更新" />
      <Card>
        <div className={styles.row}>
          <TextInput
            placeholder="名称（如 playwright）"
            className={styles.shortInput}
            value={name}
            onChange={(e) => setName(e.target.value)}
          />
          <TextInput
            grow
            placeholder="可执行命令（如 npx）"
            value={command}
            onChange={(e) => setCommand(e.target.value)}
          />
        </div>
        <div className={styles.row}>
          <TextInput
            grow
            placeholder="参数（空格分隔，如 -y @playwright/mcp@latest）"
            value={argsText}
            onChange={(e) => setArgsText(e.target.value)}
          />
        </div>
        <div className={styles.row}>
          <textarea
            className={styles.mcpEnv}
            rows={2}
            placeholder="环境变量（可选，每行 KEY=VALUE）"
            value={envText}
            onChange={(e) => setEnvText(e.target.value)}
          />
        </div>
        <div className={styles.row}>
          <span className={styles.spacer} />
          {name || command ? (
            <Button size="sm" onClick={resetForm}>
              清空
            </Button>
          ) : null}
          <Button
            size="sm"
            variant="primary"
            disabled={saving || !name.trim() || !command.trim()}
            onClick={() => void submit()}
          >
            {saving ? "保存中…" : "保存"}
          </Button>
        </div>
      </Card>
    </>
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
