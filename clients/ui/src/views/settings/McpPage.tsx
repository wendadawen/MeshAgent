// 「扩展与 MCP」设置页：内置浏览器开关与外部 stdio MCP 增删改校验管理。

import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { Icon } from "../../components/Icon";
import { Button, Switch, TextInput } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import {
  deleteExternalMcp,
  loadExternalMcps,
  saveExternalMcp,
  updateHubSettings,
} from "../../state/hubActions";
import { isInteractive } from "../../state/reconnectGrace";
import { useMesh } from "../../state/store";
import type { ExternalMcpServer } from "../../state/types";
import { useConfirmAction, useHubActionLock } from "../hooks";
import { formatShellArgs, parseEnvLines, parseShellArgs } from "./mcpArgs";
import { Card, EmptyRow, Group, Row } from "./parts";
import mcpStyles from "./McpPage.module.css";
import styles from "./Settings.module.css";

const MCP_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/;
const RESERVED_MCP_PREFIXES = ["mesh_team", "mesh_bg", "browser"] as const;

export function McpPage() {
  const hubId = useMesh((s) => s.hubId);
  const connection = useMesh((s) => s.connection);
  const connected = connection.state === "connected";
  const serverPlatform = connected ? connection.server.platform : null;
  const interactive = useMesh(isInteractive);
  const idleMinutes = useMesh((s) => s.idleMinutes);
  const browserMcpEnabled = useMesh((s) => s.browserMcpEnabled);
  const servers = useMesh((s) => s.externalMcps);
  const [editingName, setEditingName] = useState<string | null>(null);
  const editingNameRef = useRef<string | null>(null);
  editingNameRef.current = editingName;
  const [name, setName] = useState("");
  const [command, setCommand] = useState("");
  const [argsText, setArgsText] = useState("");
  const [envText, setEnvText] = useState("");
  const [formError, setFormError] = useState<string | null>(null);
  const [overwriteArmed, setOverwriteArmed] = useState<string | null>(null);
  const [expandedNames, setExpandedNames] = useState<string[]>([]);
  const actionLock = useHubActionLock<string>();
  const ime = useCompositionGuard();
  const { armed: delArmed, trigger: triggerDel, disarm: disarmDel } = useConfirmAction();

  const saving = actionLock.busyKey === "save";
  const deletingName = actionLock.busyKey?.startsWith("del:") ? actionLock.busyKey.slice(4) : null;
  const formLocked = actionLock.busy;
  const writeDisabled = !connected || formLocked;

  const resetForm = () => {
    setEditingName(null);
    setName("");
    setCommand("");
    setArgsText("");
    setEnvText("");
    setFormError(null);
    setOverwriteArmed(null);
  };

  // 仅在切换 Hub 时重置动作锁，避免同 Hub 闪断重连提前解锁在途保存造成并发双写；
  // 删除二次确认态在断线/重连时仍复位，避免重连后误点确认删除。
  useEffect(() => {
    actionLock.reset();
    ime.reset();
  }, [hubId, actionLock.reset, ime.reset]);

  useEffect(() => {
    disarmDel();
  }, [hubId, connected, interactive, disarmDel]);

  // 目标 MCP 被删除或外部移除后，自动清除残留的“确认覆盖”与重名错误提示。
  useEffect(() => {
    if (overwriteArmed && !servers.some((s) => s.name === overwriteArmed)) {
      setOverwriteArmed(null);
      setFormError(null);
    }
  }, [overwriteArmed, servers]);

  useEffect(() => {
    setEditingName(null);
    setName("");
    setCommand("");
    setArgsText("");
    setEnvText("");
    setFormError(null);
    setOverwriteArmed(null);
    setExpandedNames([]);
  }, [hubId]);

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

  const removeServer = async (serverName: string) => {
    if (!connected || actionLock.busyKeyRef.current !== null) return;
    await actionLock.run(
      `del:${serverName}`,
      () => deleteExternalMcp(serverName),
      (ok) => {
        if (ok && editingNameRef.current === serverName) resetForm();
      },
    );
  };

  const submit = async () => {
    if (!connected || actionLock.busyKeyRef.current !== null) return;
    const cleanName = name.trim();
    const cleanCmd = command.trim();
    if (!cleanName || !cleanCmd) return;
    if (!MCP_NAME_RE.test(cleanName)) {
      setFormError("名称仅支持 1–64 位 ASCII 字母、数字、下划线或连字符，且须以字母或数字开头");
      return;
    }
    const lower = cleanName.toLowerCase();
    for (const prefix of RESERVED_MCP_PREFIXES) {
      if (lower === prefix || lower.startsWith(`${prefix}_`) || lower.startsWith(`${prefix}-`)) {
        setFormError(`${prefix} 为内置 MCP 保留名称前缀，请更换其它名称`);
        return;
      }
    }
    if (/[\0\r\n]/.test(cleanCmd)) {
      setFormError("启动命令不能包含空字节或换行符");
      return;
    }
    const parsedArgs = parseShellArgs(argsText);
    if (parsedArgs.error) {
      setFormError(parsedArgs.error);
      return;
    }
    const parsedEnv = parseEnvLines(envText, {
      caseInsensitive: serverPlatform === "windows",
    });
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
    const oldName = editingName;
    await actionLock.run(
      "save",
      async () => {
        const saved = await saveExternalMcp({
          name: cleanName,
          command: cleanCmd,
          args: parsedArgs.args,
          env: parsedEnv.entries,
        });
        // 编辑已有 MCP 并改名保存成功后，清理旧名配置避免残留双份重复项。
        if (saved && oldName && oldName !== cleanName) {
          await deleteExternalMcp(oldName);
        }
        return saved;
      },
      (ok) => {
        if (ok) resetForm();
      },
    );
  };

  const onInputKeyDown = (e: KeyboardEvent<HTMLInputElement>) => {
    if (ime.shouldIgnoreKeyDown(e)) return;
    if (e.key === "Enter" && !writeDisabled && name.trim() && command.trim()) {
      e.preventDefault();
      void submit();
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
            disabled={!connected || idleMinutes === null}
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
              <div key={server.name} className={mcpStyles.mcpItem}>
                <div className={styles.row}>
                  <button
                    type="button"
                    className={mcpStyles.mcpToggle}
                    aria-expanded={expanded}
                    onClick={() => toggleExpand(server.name)}
                  >
                    <Icon name={expanded ? "chevD" : "chevR"} size={13} className={styles.rowIco} />
                    <span className={styles.rowText}>
                      <b>{server.name}</b>
                    </span>
                  </button>
                  <Button size="xs" disabled={formLocked} onClick={() => editServer(server)}>
                    编辑
                  </Button>
                  <Button
                    size="xs"
                    disabled={writeDisabled}
                    variant={delArmed === server.name ? "danger" : undefined}
                    onClick={() => triggerDel(server.name, () => removeServer(server.name))}
                  >
                    {deleting ? "删除中…" : delArmed === server.name ? "确认删除" : "删除"}
                  </Button>
                </div>
                {expanded ? (
                  <div className={mcpStyles.mcpDetail}>
                    <div className={mcpStyles.mcpCmd}>{fullCmd}</div>
                    {server.env.length > 0 ? (
                      <div className={mcpStyles.mcpMeta}>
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
            className={mcpStyles.shortInput}
            value={name}
            onChange={(e) => {
              setName(e.target.value);
              setFormError(null);
              setOverwriteArmed(null);
            }}
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={onInputKeyDown}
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
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={onInputKeyDown}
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
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={onInputKeyDown}
          />
        </div>
        <div className={styles.row}>
          <textarea
            className={mcpStyles.mcpEnv}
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
            <span className={mcpStyles.mcpErr}>{formError}</span>
          </div>
        ) : null}
        <div className={styles.row}>
          <span className={styles.spacer} />
          {name || command || argsText || envText || editingName ? (
            <Button size="sm" disabled={formLocked} onClick={resetForm}>
              {editingName ? "取消编辑" : "清空"}
            </Button>
          ) : null}
          <Button
            size="sm"
            variant="primary"
            disabled={writeDisabled || !name.trim() || !command.trim()}
            onClick={() => void submit()}
          >
            {saving ? "保存中…" : overwriteArmed ? "确认覆盖" : "保存"}
          </Button>
        </div>
      </Card>
    </>
  );
}
