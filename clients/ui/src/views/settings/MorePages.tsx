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
import { isInteractive } from "../../state/reconnectGrace";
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
import { formatShellArgs, parseEnvLines, parseShellArgs } from "./mcpArgs";
import { Card, EmptyRow, Group, Row, Value } from "./parts";
import moreStyles from "./MorePages.module.css";
import styles from "./Settings.module.css";

const MIRROR_MODES: { value: UpdateMirrorMode; label: string }[] = [
  { value: "auto", label: "自动" },
  { value: "direct", label: "直连 GitHub" },
  { value: "custom", label: "自定义镜像" },
];

const MCP_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/;

export function McpPage() {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const interactive = useMesh(isInteractive);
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
  const [deletingName, setDeletingName] = useState<string | null>(null);
  const savingRef = useRef(false);
  const deletingRef = useRef(false);
  const mountedRef = useRef(true);
  const { armed: delArmed, trigger: triggerDel, disarm: disarmDel } = useConfirmAction();

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    savingRef.current = false;
    deletingRef.current = false;
    setEditingName(null);
    setName("");
    setCommand("");
    setArgsText("");
    setEnvText("");
    setFormError(null);
    setOverwriteArmed(null);
    setExpandedNames([]);
    setSaving(false);
    setDeletingName(null);
    disarmDel();
  }, [hubId, interactive, disarmDel]);

  useEffect(() => {
    if (connected) {
      void loadExternalMcps();
    }
  }, [hubId, connected]);

  if (!interactive) {
    return (
      <Card>
        <EmptyRow>请先连接 Hub 后管理 MCP</EmptyRow>
      </Card>
    );
  }

  const formLocked = saving || deletingName !== null;

  const toggleExpand = (serverName: string) => {
    setExpandedNames((cur) =>
      cur.includes(serverName) ? cur.filter((n) => n !== serverName) : [...cur, serverName],
    );
  };

  const editServer = (server: ExternalMcpServer) => {
    if (formLocked) return;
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

  const removeServer = async (serverName: string) => {
    if (savingRef.current || deletingRef.current) return;
    const epoch = conn.currentHubEpoch();
    deletingRef.current = true;
    setDeletingName(serverName);
    try {
      const ok = await deleteExternalMcp(serverName);
      if (ok && mountedRef.current && conn.isHubEpoch(epoch)) {
        setEditingName((cur) => {
          if (cur === serverName) {
            setName("");
            setCommand("");
            setArgsText("");
            setEnvText("");
            setFormError(null);
            setOverwriteArmed(null);
            return null;
          }
          return cur;
        });
      }
    } finally {
      deletingRef.current = false;
      if (mountedRef.current && conn.isHubEpoch(epoch)) setDeletingName(null);
    }
  };

  const submit = async () => {
    if (savingRef.current || deletingRef.current) return;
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
    savingRef.current = true;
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
      savingRef.current = false;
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
            const deleting = deletingName === server.name;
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
                  <Button size="xs" disabled={formLocked} onClick={() => editServer(server)}>
                    编辑
                  </Button>
                  <Button
                    size="xs"
                    disabled={formLocked}
                    variant={delArmed === server.name ? "danger" : undefined}
                    onClick={() => triggerDel(server.name, () => removeServer(server.name))}
                  >
                    {deleting ? "删除中…" : delArmed === server.name ? "确认删除" : "删除"}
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
            disabled={formLocked}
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
            disabled={formLocked}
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
            disabled={formLocked}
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
            disabled={formLocked}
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
            <Button size="sm" disabled={formLocked} onClick={resetForm}>
              {editingName ? "取消编辑" : "清空"}
            </Button>
          ) : null}
          <Button
            size="sm"
            variant="primary"
            disabled={formLocked || !name.trim() || !command.trim()}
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
  const [customDraft, setCustomDraft] = useState<string | null>(null);
  const customUrl = customDraft ?? config.customUrl;
  const [savingMirror, setSavingMirror] = useState(false);
  const [startingUpdate, setStartingUpdate] = useState(false);
  const savingMirrorRef = useRef(false);
  const startingUpdateRef = useRef(false);

  useEffect(() => {
    setCustomDraft(null);
  }, [config.mode]);

  useEffect(() => {
    if (update.status !== "available") {
      startingUpdateRef.current = false;
      setStartingUpdate(false);
    }
  }, [update.status]);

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
  const dirtyCustomUrl = customUrl.trim() !== config.customUrl;
  const mirrorHint =
    config.builtinMirrors.length > 0
      ? `安装包校验签名，镜像不通自动回落直连。内置镜像：${config.builtinMirrors.join("、")}`
      : "安装包校验签名，镜像不通自动回落直连。";

  const saveMirror = (patch: Parameters<typeof saveUpdateConfig>[0]) => {
    if (savingMirrorRef.current) return;
    savingMirrorRef.current = true;
    setSavingMirror(true);
    void saveUpdateConfig(patch)
      .then((ok) => {
        if (ok && patch.customUrl !== undefined) setCustomDraft(null);
      })
      .finally(() => {
        savingMirrorRef.current = false;
        setSavingMirror(false);
      });
  };

  return (
    <>
      <Group title="版本与更新" />
      <Card>
        <Row label="MeshAgent" sub={statusText} mono={update.status === "idle"}>
          {supported ? (
            update.status === "available" ? (
              <Button
                size="sm"
                variant="primary"
                disabled={startingUpdate}
                onClick={() => {
                  if (startingUpdateRef.current) return;
                  startingUpdateRef.current = true;
                  setStartingUpdate(true);
                  void installUpdate().finally(() => {
                    startingUpdateRef.current = false;
                    setStartingUpdate(false);
                  });
                }}
              >
                {startingUpdate ? "准备中…" : "立即更新"}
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
              disabled={savingMirror}
              label="启动时自动检查更新"
              onChange={(autoCheck) => saveMirror({ autoCheck })}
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
                disabled={busy || savingMirror}
                groups={[{ options: MIRROR_MODES }]}
                onChange={(v) => saveMirror({ mode: v as UpdateMirrorMode })}
              />
            </Row>
            {config.mode === "custom" ? (
              <div className={styles.row}>
                <TextInput
                  grow
                  disabled={busy || savingMirror}
                  value={customUrl}
                  onChange={(e) => setCustomDraft(e.target.value)}
                  placeholder="https://你的加速镜像域名/"
                />
                <Button
                  size="sm"
                  variant="primary"
                  disabled={busy || savingMirror || !dirtyCustomUrl}
                  onClick={() => saveMirror({ mode: "custom", customUrl: customUrl.trim() })}
                >
                  {savingMirror ? "保存中…" : "保存"}
                </Button>
              </div>
            ) : null}
          </Card>
        </>
      ) : null}
    </>
  );
}
