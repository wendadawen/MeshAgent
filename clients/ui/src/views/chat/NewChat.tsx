// 新建是一份本地草稿，不借用已有会话的身份。只有发送首条消息才联系 Hub 创建会话。
import { useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { startChat } from "../../state/actions";
import { baseName, VENDOR_NAME } from "../../state/format";
import { resolveLastChoice, usePrefs } from "../../state/prefs";
import { filterVisibleModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { PermissionMode } from "../../state/types";
import { setNarrowView } from "../../state/ui";
import { Composer } from "../composer/Composer";
import { type AgentSelection, selectModel } from "../composer/ModelMenu";
import { DirPicker } from "../dialogs/DirPicker";
import styles from "./NewChat.module.css";

export function NewChat(props: {
  draftKey: string;
  dir: string | null;
  noDir: boolean;
  narrow: boolean;
  collapsed: boolean;
  onExpand: () => void;
}) {
  const providers = useMesh((s) => s.providers);
  const enabled = useMesh((s) => s.enabledModels);
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
  const [last] = useState(() => {
    const prefs = usePrefs.getState();
    const hub = useMesh.getState().hubId;
    return resolveLastChoice(hub ? prefs.lastByHub[hub] : undefined, prefs.last);
  });
  const [selected, setSelected] = useState<AgentSelection | null>(null);
  const [permission, setPermission] = useState<PermissionMode>(isAdmin ? last.permission : "ask");
  const [noDir, setNoDir] = useState(props.noDir);
  const [dir, setDir] = useState<string | null>(null);
  const [browse, setBrowse] = useState(false);
  const [initial] = useState(props.dir);
  const choices = providers
    .filter((p) => p.available)
    .map((p) => ({ provider: p, models: filterVisibleModels(p.models, enabled[p.kind]) }))
    .filter((c) => c.models.length);
  const preferred = selected?.provider ?? last.provider;
  const available = choices.find((c) => c.provider.kind === preferred) ?? choices[0];
  const info = available?.provider;
  const model =
    available?.models.find((m) => m.id === (selected?.model ?? last.model)) ??
    available?.models.find((m) => m.id === info?.default_model) ??
    available?.models[0];
  const prior =
    selected ??
    (info?.kind === last.provider && model?.id === last.model
      ? { ...last, model: model.id, context_tier: last.contextTier ?? null }
      : undefined);
  const choice =
    info && model
      ? {
          provider: info.kind,
          ...selectModel(model, prior?.model === model.id ? prior : undefined),
        }
      : null;
  const picking = !noDir && (!dir || browse);
  const mode = isAdmin ? permission : "ask";
  return (
    <section className={styles.screen}>
      <header className={styles.header}>
        {props.narrow ? (
          <IconButton title="返回会话列表" onClick={() => setNarrowView("list")}>
            <Icon name="back" />
          </IconButton>
        ) : props.collapsed ? (
          <IconButton title="展开侧栏" onClick={props.onExpand}>
            <Icon name="sidebar" />
          </IconButton>
        ) : null}
        新建会话
      </header>
      <div className={styles.body}>
        <div className={styles.content}>
          {!picking && choice ? (
            <div className={styles.agent}>
              <VendorMark kind={choice.provider} size="tile" />
              <h2>{VENDOR_NAME[choice.provider]}</h2>
              <span>{model?.label}</span>
            </div>
          ) : null}
          <div className={styles.project}>
            <button
              type="button"
              className={styles.path}
              title={dir ?? "选择项目"}
              aria-expanded={picking}
              onClick={() => {
                setNoDir(false);
                setBrowse(!picking);
              }}
            >
              <Icon name="folder" size={16} />
              <span>{noDir ? "选择项目" : dir ? baseName(dir) : "项目目录"}</span>
              <Icon name={picking ? "chevD" : "chevR"} size={14} />
            </button>
            <button
              type="button"
              className={styles.none}
              aria-pressed={noDir}
              onClick={() => {
                setNoDir(true);
                setDir(null);
                setBrowse(false);
              }}
            >
              无项目
            </button>
          </div>
          {/* 目录列表不铺满空白聊天，初始目录也必须先经过 Hub 校验。 */}
          {!noDir ? (
            <div hidden={!picking} className={styles.picker}>
              <DirPicker initial={initial} selected={dir} onChange={setDir} />
            </div>
          ) : null}
        </div>
      </div>
      <div className={styles.compose}>
        {choice ? (
          <Composer
            start={{
              choice: { ...choice, id: props.draftKey, permission: mode },
              ready: noDir || Boolean(dir),
              onChoose: setSelected,
              onPermission: setPermission,
              onSend: (draft) =>
                startChat(
                  props.draftKey,
                  {
                    provider: choice.provider,
                    model: choice.model,
                    effort: choice.effort,
                    fast: choice.fast,
                    thinking: choice.thinking,
                    contextTier: choice.context_tier,
                    dir: noDir ? null : dir,
                    permission: mode,
                  },
                  draft,
                ),
            }}
          />
        ) : (
          <p role="status">
            {providers.length ? "没有可用模型，请在设置中检查 Agent。" : "正在读取 Agent…"}
          </p>
        )}
      </div>
    </section>
  );
}
