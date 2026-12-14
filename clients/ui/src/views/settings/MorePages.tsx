// 外部 MCP 管理页与关于页。

import { useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, Select, Switch, TextInput } from "../../components/controls";
import * as conn from "../../state/connection";
import {
  deleteExternalMcp,
  loadExternalMcps,
  saveExternalMcp,
  updateHubSettings,
} from "../../state/hubActions";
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
import moreStyles from "./MorePages.module.css";
import styles from "./Settings.module.css";

const MIRROR_MODES: { value: UpdateMirrorMode; label: string }[] = [
  { value: "auto", label: "自动" },
  { value: "direct", label: "直连 GitHub" },
  { value: "custom", label: "自定义镜像" },
];

const MCP_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/;
const ENV_KEY_RE = /^[A-Za-z_][A-Za-z0-9_]*$/;
/** 与服务端 FORBIDDEN_ENV_KEYS 一致，提交前拦截动态链接器注入。 */
const FORBIDDEN_MCP_ENV = new Set([
  "LD_PRELOAD",
  "LD_LIBRARY_PATH",
  "LD_AUDIT",
  "DYLD_INSERT_LIBRARIES",
  "DYLD_LIBRARY_PATH",
  "DYLD_FRAMEWORK_PATH",
  "DYLD_FORCE_FLAT_NAMESPACE",
]);

/** 支持单双引号与反斜杠转义的参数解析；双引号内仅转义 `\"` 与 `\\`（与 `formatShellArgs` 对称），不破坏 Windows 路径与正则。 */
export function parseShellArgs(raw: string): { args: string[]; error: string | null } {
  const args: string[] = [];
  let cur = "";
  let inToken = false;
  let quote: '"' | "'" | null = null;
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (ch === undefined) break;
    if (quote) {
      const next = raw[i + 1];
      if (ch === "\\" && quote === '"' && (next === '"' || next === "\\")) {
        cur += next;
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

export function formatShellArgs(args: string[]): string {
  return args
    .map((arg) =>
      /[\s"'\\]/.test(arg) || arg === "" ? `"${arg.replace(/([\\"])/g, "\\$1")}"` : arg,
    )
    .join(" ");
}

export function parseEnvLines(raw: string): { entries: [string, string][]; error: string | null } {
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
    if (FORBIDDEN_MCP_ENV.has(k.toUpperCase())) {
      return {
        entries: [],
        error: `第 ${idx + 1} 行不允许配置受限环境变量「${k}」`,
      };
    }
    entries.push([k, v]);
  }
  return { entries, error: null };
}

export function McpPage() {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const browserMcpEnabled = useMesh((s) => s.browserMcpEnabled);
  const servers = useMesh((s) => s.externalMcps);
  const [editingName, setEditingName] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [command, setCommand] = useState("");
  const [argsText, setArgsText] = useState("");
  const [envText, setEnvText] = useState("");
  const [formError, setFormError] = useState<string | null>(null);
  const [overwriteArmed, setOverwriteArmed] = useState<string | null>(null);
  const [expandedNames, setExpandedNames] = useState<string[]>([]);
  const [saving, setSaving] = useState(false);
  const mountedRef = useRef(true);
  const { armed: delArmed, trigger: triggerDel, disarm: disarmDel } = useConfirmAction();

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    setEditingName(null);
    setName("");
    setCommand("");
    setArgsText("");
    setEnvText("");
    setFormError(null);
    setOverwriteArmed(null);
    setExpandedNames([]);
    setSaving(false);
    disarmDel();
    if (connected) {
      void loadExternalMcps();
    }
  }, [hubId, connected, disarmDel]);

  if (!connected) {
    return (
      <Card>
        <EmptyRow>请先连接 Hub 后管理 MCP</EmptyRow>
      </Card>
    );
  }

  const toggleExpand = (serverName: string) => {
    setExpandedNames((cur) =>
      cur.includes(serverName) ? cur.filter((n) => n !== serverName) : [...cur, serverName],
    );
  };

  const editServer = (server: ExternalMcpServer) => {
    if (saving) return;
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
    if (saving) return;
    const cleanName = name.trim();
    const cleanCmd = command.trim();
    if (!cleanName || !cleanCmd) return;
    if (!MCP_NAME_RE.test(cleanName)) {
      setFormError("名称仅支持 1–64 位 ASCII 字母、数字、下划线或连字符，且须以字母或数字开头");
      return;
    }
    const lower = cleanName.toLowerCase();
    for (const prefix of ["mesh_team", "mesh_bg"] as const) {
      if (lower === prefix || lower.startsWith(`${prefix}_`) || lower.startsWith(`${prefix}-`)) {
        setFormError(`${prefix} 为内置 MCP 保留名称前缀，请更换其它名称`);
        return;
      }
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
    const epoch = conn.currentHubEpoch();
    setSaving(true);
    try {
      const ok = await saveExternalMcp({
        name: cleanName,
        command: cleanCmd,
        args: parsedArgs.args,
        env: parsedEnv.entries,
      });
      if (mountedRef.current && conn.isHubEpoch(epoch) && ok) resetForm();
    } finally {
      if (mountedRef.current && conn.isHubEpoch(epoch)) setSaving(false);
    }
  };

  return (
    <>
      <Group title="内置能力" />
      <Card>
        <Row
          label="内置浏览器"
          hint="为每个主会话自动挂载隔离浏览器，网页操作在右侧工作区实时可见。"
        >
          <Switch
            on={browserMcpEnabled}
            label="内置浏览器"
            disabled={idleMinutes === null}
            onChange={(next) => void updateHubSettings({ browserMcpEnabled: next })}
          />
        </Row>
      </Card>

      <Group title="外部 MCP" />
      <Card>
        {servers.length === 0 ? (
          <EmptyRow>暂无外部 MCP</EmptyRow>
        ) : (
          servers.map((server) => {
            const expanded = expandedNames.includes(server.name);
            const fullCmd = `${server.command}${server.args.length > 0 ? ` ${formatShellArgs(server.args)}` : ""}`;
            return (
              <div key={server.name} className={moreStyles.mcpItem}>
                <div className={styles.row}>
                  <button
                    type="button"
                    className={moreStyles.mcpToggle}
                    aria-expanded={expanded}
                    onClick={() => toggleExpand(server.name)}
                  >
                    <Icon name={expanded ? "chevD" : "chevR"} size={13} className={styles.rowIco} />
                    <span className={styles.rowText}>
                      <b>{server.name}</b>
                      <small>stdio</small>
                    </span>
                  </button>
                  <Button size="xs" disabled={saving} onClick={() => editServer(server)}>
                    编辑
                  </Button>
                  <Button
                    size="xs"
                    disabled={saving}
                    variant={delArmed === server.name ? "danger" : undefined}
                    onClick={() =>
                      triggerDel(server.name, () => void deleteExternalMcp(server.name))
                    }
                  >
                    {delArmed === server.name ? "确认删除" : "删除"}
                  </Button>
                </div>
                {expanded ? (
                  <div className={moreStyles.mcpDetail}>
                    <div className={moreStyles.mcpCmd}>{fullCmd}</div>
                    {server.env.length > 0 ? (
                      <div className={moreStyles.mcpMeta}>
                        环境变量：{server.env.map(([k]) => k).join("、")}
                      </div>
                    ) : null}
                  </div>
                ) : null}
              </div>
            );
          })
        )}
      </Card>

      <Group title={editingName ? `编辑「${editingName}」` : "添加外部 MCP"} />
      <Card>
        <div className={styles.row}>
          <TextInput
            placeholder="名称"
            disabled={saving}
            className={moreStyles.shortInput}
            value={name}
            onChange={(e) => {
              setName(e.target.value);
              setFormError(null);
              setOverwriteArmed(null);
            }}
          />
          <TextInput
            grow
            disabled={saving}
            placeholder="命令"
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
            disabled={saving}
            placeholder="参数"
            value={argsText}
            onChange={(e) => {
              setArgsText(e.target.value);
              setFormError(null);
            }}
          />
        </div>
        <div className={styles.row}>
          <textarea
            className={moreStyles.mcpEnv}
            rows={2}
            disabled={saving}
            placeholder="每行一条 KEY=VALUE"
            value={envText}
            onChange={(e) => {
              setEnvText(e.target.value);
              setFormError(null);
            }}
          />
        </div>
        {formError ? (
          <div className={styles.row}>
            <span className={moreStyles.mcpErr}>{formError}</span>
          </div>
        ) : null}
        <div className={styles.row}>
          <span className={styles.spacer} />
          {name || command || editingName ? (
            <Button size="sm" disabled={saving} onClick={resetForm}>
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
  const mirrorHint =
    config.builtinMirrors.length > 0
      ? `安装包校验签名，镜像不通自动回落直连。内置镜像：${config.builtinMirrors.join("、")}`
      : "安装包校验签名，镜像不通自动回落直连。";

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
            <Value tone="off">不支持应用内更新</Value>
          )}
        </Row>
        {supported ? (
          <Row label="启动时自动检查更新">
            <Switch
              on={config.autoCheck}
              label="启动时自动检查更新"
              onChange={(autoCheck) => void saveUpdateConfig({ autoCheck })}
            />
          </Row>
        ) : null}
      </Card>
      {supported ? (
        <>
          <Group title="下载加速" />
          <Card>
            <Row label="更新源" hint={mirrorHint}>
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
