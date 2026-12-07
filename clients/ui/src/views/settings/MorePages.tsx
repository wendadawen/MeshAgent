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

const MCP_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/;
const ENV_KEY_RE = /^[A-Za-z_][A-Za-z0-9_]*$/;

/** 支持单双引号与反斜杠转义的参数解析，保留含空格路径与 JSON 参数完整性。 */
function parseShellArgs(raw: string): { args: string[]; error: string | null } {
  const args: string[] = [];
  let cur = "";
  let inToken = false;
  let quote: '"' | "'" | null = null;
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (ch === undefined) break;
    if (quote) {
      if (ch === "\\" && quote === '"' && i + 1 < raw.length) {
        cur += raw[i + 1];
        i += 1;
      } else if (ch === quote) {
        quote = null;
      } else {
        cur += ch;
      }
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      inToken = true;
    } else if (ch === "\\" && i + 1 < raw.length) {
      cur += raw[i + 1];
      i += 1;
      inToken = true;
    } else if (/\s/.test(ch)) {
      if (inToken) {
        args.push(cur);
        cur = "";
        inToken = false;
      }
    } else {
      cur += ch;
      inToken = true;
    }
  }
  if (quote) return { args: [], error: "参数存在未闭合的引号" };
  if (inToken) args.push(cur);
  return { args, error: null };
}

function formatShellArgs(args: string[]): string {
  return args
    .map((arg) =>
      /[\s"'\\]/.test(arg) || arg === "" ? `"${arg.replace(/([\\"])/g, "\\$1")}"` : arg,
    )
    .join(" ");
}

function parseEnvLines(raw: string): { entries: [string, string][]; error: string | null } {
  const entries: [string, string][] = [];
  const lines = raw.split("\n");
  for (let idx = 0; idx < lines.length; idx += 1) {
    const line = lines[idx] ?? "";
    if (!line.trim()) continue;
    const eq = line.indexOf("=");
    if (eq <= 0) {
      return { entries: [], error: `第 ${idx + 1} 行环境变量格式错误，请使用 KEY=VALUE` };
    }
    const k = line.slice(0, eq).trim();
    const v = line.slice(eq + 1);
    if (!ENV_KEY_RE.test(k)) {
      return { entries: [], error: `第 ${idx + 1} 行环境变量名「${k}」无效` };
    }
    entries.push([k, v]);
  }
  return { entries, error: null };
}

export function McpPage() {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const servers = useMesh((s) => s.externalMcps);
  const [editingName, setEditingName] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [command, setCommand] = useState("");
  const [argsText, setArgsText] = useState("");
  const [envText, setEnvText] = useState("");
  const [formError, setFormError] = useState<string | null>(null);
  const [overwriteArmed, setOverwriteArmed] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const confirmDel = useConfirmAction();

  useEffect(() => {
    setEditingName(null);
    setName("");
    setCommand("");
    setArgsText("");
    setEnvText("");
    setFormError(null);
    setOverwriteArmed(null);
    if (isAdmin && connected) {
      void loadExternalMcps();
    }
  }, [hubId, isAdmin, connected]);

  if (!isAdmin) {
    return (
      <Card>
        <EmptyRow>仅管理级 Link 可查看和修改 Hub 外部 MCP 配置</EmptyRow>
      </Card>
    );
  }

  const editServer = (server: ExternalMcpServer) => {
    setEditingName(server.name);
    setName(server.name);
    setCommand(server.command);
    setArgsText(formatShellArgs(server.args));
    setEnvText(server.env.map(([k, v]) => `${k}=${v}`).join("\n"));
    setFormError(null);
    setOverwriteArmed(null);
  };

  const resetForm = () => {
    setEditingName(null);
    setName("");
    setCommand("");
    setArgsText("");
    setEnvText("");
    setFormError(null);
    setOverwriteArmed(null);
  };

  const submit = async () => {
    const cleanName = name.trim();
    const cleanCmd = command.trim();
    if (!cleanName || !cleanCmd) return;
    if (!MCP_NAME_RE.test(cleanName)) {
      setFormError("名称仅支持 1–64 位 ASCII 字母、数字、下划线或连字符，且须以字母或数字开头");
      return;
    }
    const lower = cleanName.toLowerCase();
    if (lower === "mesh_team" || lower.startsWith("mesh_team_") || lower.startsWith("mesh_team-")) {
      setFormError("mesh_team 为内置总控 MCP 保留名称前缀，请更换其它名称");
      return;
    }
    const parsedArgs = parseShellArgs(argsText);
    if (parsedArgs.error) {
      setFormError(parsedArgs.error);
      return;
    }
    const parsedEnv = parseEnvLines(envText);
    if (parsedEnv.error) {
      setFormError(parsedEnv.error);
      return;
    }
    const willOverwriteOther =
      servers.some((s) => s.name === cleanName) && editingName !== cleanName;
    if (willOverwriteOther && overwriteArmed !== cleanName) {
      setOverwriteArmed(cleanName);
      setFormError(`已存在同名配置「${cleanName}」，再次点击保存将覆盖原配置`);
      return;
    }
    setFormError(null);
    setOverwriteArmed(null);
    setSaving(true);
    const ok = await saveExternalMcp({
      name: cleanName,
      command: cleanCmd,
      args: parsedArgs.args,
      env: parsedEnv.entries,
    });
    setSaving(false);
    if (ok) resetForm();
  };

  return (
    <>
      <Group title="已配置外部 MCP（stdio）" />
      <Card>
        {servers.length === 0 ? (
          <EmptyRow>暂无外部 MCP（所有会话通用，修改后空闲会话立即卸载重载）</EmptyRow>
        ) : (
          servers.map((server) => (
            <Row
              key={server.name}
              label={server.name}
              sub={
                `${server.command}${server.args.length > 0 ? ` ${formatShellArgs(server.args)}` : ""}` +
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

      <Group title={editingName ? `编辑「${editingName}」` : "添加外部 MCP"} />
      <Card>
        <div className={styles.row}>
          <TextInput
            placeholder="名称（如 playwright）"
            className={styles.shortInput}
            value={name}
            onChange={(e) => {
              setName(e.target.value);
              setFormError(null);
              setOverwriteArmed(null);
            }}
          />
          <TextInput
            grow
            placeholder="可执行命令（如 npx）"
            value={command}
            onChange={(e) => {
              setCommand(e.target.value);
              setFormError(null);
            }}
          />
        </div>
        <div className={styles.row}>
          <TextInput
            grow
            placeholder="参数（支持引号包裹含空格参数，如 -y @playwright/mcp@latest）"
            value={argsText}
            onChange={(e) => {
              setArgsText(e.target.value);
              setFormError(null);
            }}
          />
        </div>
        <div className={styles.row}>
          <textarea
            className={styles.mcpEnv}
            rows={2}
            placeholder="环境变量（可选，每行 KEY=VALUE）"
            value={envText}
            onChange={(e) => {
              setEnvText(e.target.value);
              setFormError(null);
            }}
          />
        </div>
        {formError ? (
          <div className={styles.row}>
            <span className={styles.mcpErr}>{formError}</span>
          </div>
        ) : null}
        <div className={styles.row}>
          <span className={styles.spacer} />
          {name || command || editingName ? (
            <Button size="sm" onClick={resetForm}>
              {editingName ? "取消编辑" : "清空"}
            </Button>
          ) : null}
          <Button
            size="sm"
            variant="primary"
            disabled={saving || !name.trim() || !command.trim()}
            onClick={() => void submit()}
          >
            {saving ? "保存中…" : overwriteArmed ? "确认覆盖" : "保存"}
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
