// 新建会话：Agent、账号、模型、推理强度、Thinking、Fast、项目目录、权限、子会话编组；默认沿用上一次的选择。

import { useMemo, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, Segmented, StatusDot, Switch, Tag } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import { createSession } from "../../state/actions";
import { version, VENDOR_NAME, VENDOR_PROTOCOL } from "../../state/format";
import { resolveLastChoice, usePrefs } from "../../state/prefs";
import { customAccountsOf, useVisibleModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { ModelInfo, PermissionMode, ProviderKind } from "../../state/types";
import { closeDialog } from "../../state/ui";
import { DirPicker } from "./DirPicker";
import { RosterEditor } from "./RosterDialogs";
import styles from "./Dialogs.module.css";

function pickModel(
  models: ModelInfo[],
  preferred: string | null,
  fallback: string | null,
): ModelInfo | null {
  return (
    models.find((m) => m.id === preferred) ??
    models.find((m) => m.id === fallback) ??
    models[0] ??
    null
  );
}

export function NewSessionDialog(props: { dir: string | null; noDir: boolean }) {
  const hubId = useMesh((s) => s.hubId);
  const providers = useMesh((s) => s.providers);
  const accounts = useMesh((s) => s.accounts);
  const recentDir = useMesh(
    (s) =>
      s.sessions.find((x) => x.id === s.activeId)?.cwd ??
      s.sessions.find((x) => x.cwd && !x.archived)?.cwd ??
      null,
  );
  const hubLast = usePrefs((s) => (hubId ? s.lastByHub[hubId] : undefined));
  const fallbackLast = usePrefs((s) => s.last);
  const last = useMemo(() => resolveLastChoice(hubLast, fallbackLast), [hubLast, fallbackLast]);
  const [provider, setProvider] = useState<ProviderKind>(last.provider);
  const providerAccounts = useMemo(
    () => customAccountsOf(accounts, provider),
    [accounts, provider],
  );
  const [accountId, setAccountId] = useState<string | null>(last.accountId ?? null);
  const effectiveAccountId =
    accountId && providerAccounts.some((a) => a.id === accountId) ? accountId : null;
  const info = providers.find((p) => p.kind === provider) ?? null;
  const visibleModels = useVisibleModels(provider);
  const [modelId, setModelId] = useState<string | null>(last.model);
  const model = pickModel(visibleModels, modelId, info?.default_model ?? null);
  const [effort, setEffort] = useState<string | null>(last.effort);
  const [fast, setFast] = useState(last.fast);
  const [thinking, setThinking] = useState<boolean | null>(null);
  const [permission, setPermission] = useState<PermissionMode>(last.permission);
  const [noDir, setNoDir] = useState(props.noDir);
  const [dir, setDir] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // 仅在弹窗打开时锁定初始目录，避免后台会话列表刷新意外重置用户已浏览到的目录。
  const initialDirRef = useRef<string | null>(props.dir ?? last.dir ?? recentDir);
  const initialDir = initialDirRef.current;
  const effortValue =
    model && model.efforts.length > 0
      ? effort && model.efforts.includes(effort)
        ? effort
        : model.default_effort
      : null;
  const thinkingValue = model?.supports_thinking ? (thinking ?? model.default_thinking) : false;

  const create = async () => {
    if (!model) return;
    setBusy(true);
    const ok = await createSession({
      provider,
      accountId: effectiveAccountId,
      model: model.id,
      effort: effortValue,
      fast: model.supports_fast && fast,
      thinking: thinkingValue,
      dir: noDir ? null : dir,
      permission,
    });
    setBusy(false);
    if (ok) closeDialog();
  };

  return (
    <Dialog
      title="新建会话"
      onClose={closeDialog}
      footer={
        <>
          <Button onClick={closeDialog}>取消</Button>
          <Button
            variant="primary"
            disabled={busy || !model || (!noDir && !dir)}
            onClick={() => void create()}
          >
            创建
          </Button>
        </>
      }
    >
      <div className={styles.label}>Agent</div>
      <div className={styles.vgrid}>
        {providers.map((p) => (
          <button
            key={p.kind}
            type="button"
            disabled={!p.available}
            className={p.kind === provider ? `${styles.vcard} ${styles.on}` : styles.vcard}
            onClick={() => {
              setProvider(p.kind);
              setAccountId(null);
              setModelId(null);
              setThinking(null);
            }}
          >
            <VendorMark kind={p.kind} size="tile" />
            <span className={styles.vinfo}>
              <span className={styles.vname}>{VENDOR_NAME[p.kind]}</span>
              <span className={styles.vmeta} title={p.version ?? undefined}>
                <StatusDot tone={p.available ? "online" : "offline"} />
                {p.available ? version(p.version) : "未安装"}
                <span className={styles.vacct}>
                  {" "}
                  · {1 + customAccountsOf(accounts, p.kind).length} 个账号
                </span>
              </span>
            </span>
            <Tag>{VENDOR_PROTOCOL[p.kind]}</Tag>
          </button>
        ))}
      </div>

      <div className={styles.label}>账号</div>
      <div className={styles.achips}>
        <button
          type="button"
          className={effectiveAccountId === null ? `${styles.achip} ${styles.on}` : styles.achip}
          onClick={() => setAccountId(null)}
        >
          <b>本机登录</b>
          <small>Hub 上 {VENDOR_NAME[provider]} 的默认登录</small>
        </button>
        {providerAccounts.map((acct) => (
          <button
            key={acct.id}
            type="button"
            className={
              effectiveAccountId === acct.id ? `${styles.achip} ${styles.on}` : styles.achip
            }
            onClick={() => setAccountId(acct.id)}
          >
            <b>{acct.label}</b>
            <small>
              {[
                acct.api_base_url ? "API 中转" : "隔离目录",
                acct.block_cn_direct ? "防国内直连" : null,
              ]
                .filter(Boolean)
                .join(" · ")}
            </small>
          </button>
        ))}
      </div>

      {info && info.models.length > 0 ? (
        <>
          <div className={styles.label}>模型</div>
          <div className={styles.mlist}>
            {visibleModels.length === 0 ? (
              <div className={styles.fsEmpty}>
                已隐藏全部模型，请到「设置 → Agents」勾选常用模型
              </div>
            ) : (
              visibleModels.map((m) => (
                <button
                  key={m.id}
                  type="button"
                  className={m.id === model?.id ? `${styles.mrow} ${styles.mrowOn}` : styles.mrow}
                  onClick={() => {
                    setModelId(m.id);
                    setThinking(null);
                  }}
                >
                  <span className={styles.mname}>{m.label}</span>
                  <span className={styles.spacer} />
                  {m.supports_image ? null : <Tag>不收图片</Tag>}
                  <span className={styles.check}>
                    {m.id === model?.id ? <Icon name="check" size={14} /> : null}
                  </span>
                </button>
              ))
            )}
          </div>
        </>
      ) : null}
      {model && model.efforts.length > 1 ? (
        <div className={styles.effortRow}>
          <span className={styles.effortTitle}>推理强度</span>
          <Segmented
            value={effortValue ?? ""}
            options={model.efforts.map((e) => [e, e] as const)}
            onChange={setEffort}
          />
        </div>
      ) : null}
      {model?.supports_thinking ? (
        <div className={styles.label}>
          Thinking
          <span className={styles.spacer} />
          <Switch on={thinkingValue} label="Thinking" onChange={setThinking} />
        </div>
      ) : null}
      {model?.supports_fast ? (
        <div className={styles.label}>
          Fast
          <span className={styles.spacer} />
          <Switch on={fast} label="Fast" onChange={setFast} />
        </div>
      ) : null}

      <div className={styles.label}>
        项目目录
        <span className={styles.spacer} />
        <Segmented
          value={noDir ? "none" : "dir"}
          options={
            [
              ["dir", "选择"],
              ["none", "不选"],
            ] as const
          }
          onChange={(v) => setNoDir(v === "none")}
        />
      </div>
      {noDir ? null : <DirPicker initial={initialDir} onChange={setDir} />}

      <div className={styles.label}>
        权限
        <span className={styles.spacer} />
        <Segmented
          value={permission}
          options={
            [
              ["auto", "全自动"],
              ["ask", "需审批"],
            ] as const
          }
          onChange={setPermission}
        />
      </div>

      <div className={styles.label}>子会话编组</div>
      <RosterEditor />
    </Dialog>
  );
}
