// 外部 MCP 管理页与关于页。

import { useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { useMountedRef, useSubmitLock } from "../../components/asyncHooks";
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
  countActiveSessions,
  installUpdate,
  isInstallNotAppliedError,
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
  const mountedRef = useMountedRef();
  const { armed: delArmed, trigger: triggerDel, disarm: disarmDel } = useConfirmAction();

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
  const sessions = useMesh((s) => s.sessions);
  const supported = useUpdater((s) => s.supported);
  const update = useUpdater((s) => s.state);
  const config = useUpdater((s) => s.config);
  const installing = useUpdater((s) => s.installing);
  const [customDraft, setCustomDraft] = useState<string | null>(null);
  const [editingCustom, setEditingCustom] = useState(false);
  const [notesExpanded, setNotesExpanded] = useState(false);
  const [confirmRestart, setConfirmRestart] = useState(false);
  const customUrl = customDraft ?? config.customUrl;
  const displayMode: UpdateMirrorMode = editingCustom ? "custom" : config.mode;
  const mirrorLock = useSubmitLock();
  const activeCount = countActiveSessions(sessions);

  useEffect(() => {
    setCustomDraft(null);
    setEditingCustom(false);
  }, [config.mode]);

  useEffect(() => {
    if (activeCount === 0 || (update.status !== "ready" && update.status !== "available")) {
      setConfirmRestart(false);
    }
  }, [activeCount, update.status]);

  const targetVersion =
    update.status === "ready" || update.status === "available" ? update.version : "";

  useEffect(() => {
    setNotesExpanded(false);
  }, [targetVersion]);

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
      case "ready":
        return `${appVer} · v${update.version} 已就绪，重启即可生效`;
      case "downloading":
        return `正在下载 v${update.version}（${update.percent}%）`;
      case "installing":
        return `正在准备安装 v${update.version}…`;
      case "error":
        return isInstallNotAppliedError(update)
          ? `${appVer} · ${update.message}`
          : `${appVer} · 检查失败：${update.message}`;
      default:
        return appVer;
    }
  })();

  const releaseNotes =
    (update.status === "ready" || update.status === "available") && update.notes?.trim()
      ? update.notes.trim()
      : null;
  const longNotes =
    releaseNotes !== null && (releaseNotes.length > 140 || releaseNotes.split("\n").length > 3);
  const requestInstall = () => {
    if (activeCount > 0) {
      setConfirmRestart(true);
      return;
    }
    setConfirmRestart(false);
    void installUpdate();
  };

  const busy =
    update.status === "checking" ||
    update.status === "downloading" ||
    update.status === "installing";
  const trimmedCustomUrl = customUrl.trim();
  const canSaveCustom =
    trimmedCustomUrl.length > 0 &&
    (config.mode !== "custom" || trimmedCustomUrl !== config.customUrl);
  const mirrorHint = "安装包均校验官方签名，不可用时自动回落直连。";

  const saveMirror = (patch: Parameters<typeof saveUpdateConfig>[0]) => {
    mirrorLock.run(async () => {
      const ok = await saveUpdateConfig(patch);
      if (ok && mirrorLock.mountedRef.current && patch.customUrl !== undefined) {
        setCustomDraft(null);
        setEditingCustom(false);
      }
    });
  };

  return (
    <>
      <Group title="版本与更新" />
      <Card>
        <Row label="MeshAgent" sub={statusText} mono={update.status === "idle"}>
          {supported ? (
            update.status === "ready" || update.status === "available" ? (
              <Button size="sm" variant="primary" disabled={installing} onClick={requestInstall}>
                {installing ? "准备中…" : update.status === "ready" ? "立即重启更新" : "立即更新"}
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
        {confirmRestart && activeCount > 0 ? (
          <div className={styles.row}>
            <span className={moreStyles.updateWarn}>
              当前有 {activeCount} 个会话正在运行，重启将中断当前轮次
            </span>
            <span className={styles.spacer} />
            <Button size="xs" onClick={() => setConfirmRestart(false)}>
              稍后
            </Button>
            <Button
              size="xs"
              variant="primary"
              disabled={installing}
              onClick={() => {
                setConfirmRestart(false);
                void installUpdate();
              }}
            >
              {installing ? "准备中…" : "确认重启更新"}
            </Button>
          </div>
        ) : null}
        {releaseNotes ? (
          <div className={moreStyles.updateNotes}>
            <div className={moreStyles.updateNotesHead}>
              <span>更新说明</span>
              {longNotes ? (
                <Button size="xs" onClick={() => setNotesExpanded((v) => !v)}>
                  {notesExpanded ? "收起日志" : "展开日志"}
                </Button>
              ) : null}
            </div>
            <div
              className={`${moreStyles.updateNotesBody}${longNotes && !notesExpanded ? ` ${moreStyles.updateNotesClamp}` : ""}`}
            >
              {releaseNotes}
            </div>
          </div>
        ) : null}
        {supported ? (
          <Row label="启动时自动检查更新">
            <Switch
              on={config.autoCheck}
              disabled={mirrorLock.busy}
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
                title="更新源"
                value={displayMode}
                disabled={busy || mirrorLock.busy}
                groups={[{ options: MIRROR_MODES }]}
                onChange={(v) => {
                  const nextMode = v as UpdateMirrorMode;
                  if (nextMode === "custom" && !config.customUrl.trim()) {
                    setEditingCustom(true);
                    return;
                  }
                  setEditingCustom(false);
                  setCustomDraft(null);
                  if (nextMode !== config.mode) saveMirror({ mode: nextMode });
                }}
              />
            </Row>
            {displayMode === "custom" ? (
              <div className={styles.row}>
                <TextInput
                  grow
                  disabled={busy || mirrorLock.busy}
                  value={customUrl}
                  onChange={(e) => setCustomDraft(e.target.value)}
                  placeholder="https://你的加速镜像域名/"
                />
                <Button
                  size="sm"
                  variant="primary"
                  disabled={busy || mirrorLock.busy || !canSaveCustom}
                  onClick={() => saveMirror({ mode: "custom", customUrl: trimmedCustomUrl })}
                >
                  {mirrorLock.busy ? "保存中…" : "保存"}
                </Button>
              </div>
            ) : null}
          </Card>
        </>
      ) : null}
    </>
  );
}
