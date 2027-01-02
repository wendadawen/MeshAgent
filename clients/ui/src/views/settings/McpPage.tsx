// 「MCP」设置页：内置浏览器开关与外部 stdio MCP 的增删改。

import { useState, type KeyboardEvent } from "react";
import { Button, Switch, TextInput } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { Dialog } from "../../components/overlays";
import { deleteExternalMcp, saveExternalMcp, updateHubSettings } from "../../state/hubActions";
import { useMesh } from "../../state/store";
import type { ExternalMcpServer } from "../../state/types";
import { useConfirmAction, useHubActionLock, useModalBack } from "../hooks";
import { formatShellArgs, parseEnvLines, parseShellArgs } from "./mcpArgs";
import { AddRow, Card, Field, Group, Row, Value } from "./parts";
import mcpStyles from "./SettingsPages.module.css";
import styles from "./Settings.module.css";

const MCP_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/;
const RESERVED_MCP_RE = /^(?:mesh_team|mesh_bg|browser)(?:[_-]|$)/i;

export function McpPage() {
  const connected = useMesh((s) => s.connection.state === "connected");
  const settingsReady = useMesh((s) => s.idleMinutes !== null);
  const browserMcpEnabled = useMesh((s) => s.browserMcpEnabled);
  const servers = useMesh((s) => s.externalMcps);
  const [editing, setEditing] = useState<ExternalMcpServer | "new" | null>(null);

  return (
    <>
      <Card>
        <Row label="内置浏览器">
          <Switch
            on={browserMcpEnabled}
            label="内置浏览器"
            disabled={!connected || !settingsReady}
            onChange={(next) => void updateHubSettings({ browserMcpEnabled: next })}
          />
        </Row>
      </Card>
      <Group title="外部 MCP" />
      <Card>
        {servers.map((server) => (
          <Row key={server.name} label={server.name} onClick={() => setEditing(server)}>
            <Value>{[server.command, formatShellArgs(server.args)].join(" ")}</Value>
          </Row>
        ))}
        <AddRow disabled={!connected} onClick={() => setEditing("new")} />
      </Card>
      {editing ? (
        <McpDialog
          server={editing === "new" ? null : editing}
          taken={servers.map((s) => s.name)}
          onClose={() => setEditing(null)}
        />
      ) : null}
    </>
  );
}

function McpDialog(props: {
  server: ExternalMcpServer | null;
  /** 已有的名称，用于重名检查。 */
  taken: string[];
  onClose: () => void;
}) {
  const { server, onClose } = props;
  const connected = useMesh((s) => s.connection.state === "connected");
  const platform = useMesh((s) =>
    s.connection.state === "connected" ? s.connection.server.platform : null,
  );
  const [name, setName] = useState(server?.name ?? "");
  const [command, setCommand] = useState(server?.command ?? "");
  const [args, setArgs] = useState(server ? formatShellArgs(server.args) : "");
  const [env, setEnv] = useState(server?.env.map(([k, v]) => `${k}=${v}`).join("\n") ?? "");
  const [error, setError] = useState<string | null>(null);
  const lock = useHubActionLock<"save" | "delete">();
  const confirm = useConfirmAction();
  const ime = useCompositionGuard();
  useModalBack(() => !lock.busy && onClose());

  const closeIf = (ok: boolean) => {
    if (ok) onClose();
  };
  const ready = connected && !lock.busy && Boolean(name.trim() && command.trim());
  const submit = () => {
    if (!ready) return;
    const nextName = name.trim();
    const parsedArgs = parseShellArgs(args);
    const parsedEnv = parseEnvLines(env, { caseInsensitive: platform === "windows" });
    const duplicate = props.taken.some(
      (n) => n !== server?.name && n.toLowerCase() === nextName.toLowerCase(),
    );
    const problem = !MCP_NAME_RE.test(nextName)
      ? "名称只能用字母、数字、下划线和连字符，且以字母或数字开头"
      : RESERVED_MCP_RE.test(nextName)
        ? "这个名称留给内置 MCP，请换一个"
        : duplicate
          ? "已有同名的 MCP"
          : (parsedArgs.error ?? parsedEnv.error);
    setError(problem);
    if (problem) return;
    void lock.run(
      "save",
      async () => {
        const saved = await saveExternalMcp({
          name: nextName,
          command: command.trim(),
          args: parsedArgs.args,
          env: parsedEnv.entries,
        });
        // 名称就是标识，改名等于新建后删旧；删旧失败会提示，旧项仍留在列表里可再删。
        if (saved && server && server.name !== nextName) await deleteExternalMcp(server.name);
        return saved;
      },
      closeIf,
    );
  };
  const field = (value: string, set: (value: string) => void) => ({
    value,
    disabled: lock.busy,
    autoCorrect: "off",
    autoCapitalize: "none",
    spellCheck: false,
    onChange: (e: { target: { value: string } }) => {
      set(e.target.value);
      setError(null);
    },
  });
  const line = (value: string, set: (value: string) => void) => ({
    ...field(value, set),
    onCompositionStart: ime.onCompositionStart,
    onCompositionEnd: ime.onCompositionEnd,
    onKeyDown: (e: KeyboardEvent<HTMLInputElement>) => {
      if (!ime.shouldIgnoreKeyDown(e) && e.key === "Enter") submit();
    },
  });

  return (
    <Dialog
      title={server ? server.name : "添加 MCP"}
      narrow
      closeDisabled={lock.busy}
      onClose={onClose}
      footer={
        <>
          {server ? (
            <>
              <Button
                variant="dangerLink"
                disabled={!connected || lock.busy}
                onClick={() =>
                  confirm.trigger("delete", () =>
                    lock.run("delete", () => deleteExternalMcp(server.name), closeIf),
                  )
                }
              >
                {confirm.armed ? "确认删除" : "删除"}
              </Button>
              <span className={styles.spacer} />
            </>
          ) : null}
          <Button disabled={lock.busy} onClick={onClose}>
            取消
          </Button>
          <Button variant="primary" disabled={!ready} onClick={submit}>
            {lock.busyKey === "save" ? "保存中…" : "保存"}
          </Button>
        </>
      }
    >
      <Field label="名称">
        <TextInput autoFocus={!server} {...line(name, setName)} />
      </Field>
      <Field label="命令">
        <TextInput placeholder="npx" {...line(command, setCommand)} />
      </Field>
      <Field label="参数">
        <TextInput {...line(args, setArgs)} />
      </Field>
      <Field label="环境变量" error={error}>
        <textarea
          className={mcpStyles.mcpEnv}
          rows={3}
          autoComplete="off"
          placeholder="KEY=VALUE"
          {...field(env, setEnv)}
        />
      </Field>
    </Dialog>
  );
}
