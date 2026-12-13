// 新建是一份本地草稿，不借用已有会话的身份。只有发送首条消息才联系 Hub 创建会话。
import { useCallback, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { startChat } from "../../state/actions";
import { baseName, VENDOR_NAME } from "../../state/format";
import { resolveNewChatChoice } from "../../state/modelPrefs";
import { resolveLastChoice, usePrefs } from "../../state/prefs";
import { useMesh } from "../../state/store";
import type { NewChatDraft } from "../../state/drafts";
import { setNarrowView, updateNewChat } from "../../state/ui";
import { Composer } from "../composer/Composer";
import { DirPicker } from "../dialogs/DirPicker";
import styles from "./NewChat.module.css";

export function NewChat(props: {
  draft: NewChatDraft;
  narrow: boolean;
  collapsed: boolean;
  onExpand: () => void;
}) {
  const providers = useMesh((s) => s.providers);
  const enabled = useMesh((s) => s.enabledModels);
  const modelPrefs = useMesh((s) => s.modelPrefs);
  const hasLink = useMesh((s) => s.currentLink !== null);
  const [last] = useState(() => {
    const prefs = usePrefs.getState();
    const hub = useMesh.getState().hubId;
    return resolveLastChoice(hub ? prefs.lastByHub[hub] : undefined, prefs.last);
  });
  const { key, noDir, selected, permission } = props.draft;
  // 只把本次挂载后 Hub 确认过的路径交给发送逻辑，不能直接使用缓存路径。
  const [initial] = useState(props.draft.dir);
  const [dir, setDir] = useState<string | null>(null);
  const [browse, setBrowse] = useState(false);
  const onDirChange = useCallback(
    (path: string | null) => {
      setDir(path);
      if (path) updateNewChat(key, { dir: path });
    },
    [key],
  );
  const resolved = resolveNewChatChoice(providers, enabled, modelPrefs, selected ?? null);
  const choice = resolved?.choice ?? null;
  const model = resolved?.model;
  const picking = !noDir && (!dir || browse);
  const mode = hasLink ? (permission ?? last.permission) : "ask";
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
                updateNewChat(key, { noDir: false });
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
                updateNewChat(key, { noDir: true, dir: null });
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
              <DirPicker initial={initial} selected={dir} onChange={onDirChange} />
            </div>
          ) : null}
        </div>
      </div>
      <div className={styles.compose}>
        {choice ? (
          <Composer
            start={{
              choice: { ...choice, id: key, permission: mode },
              ready: noDir || Boolean(dir),
              onChoose: (selected) => updateNewChat(key, { selected }),
              onPermission: (permission) => updateNewChat(key, { permission }),
              onSend: (draft) =>
                startChat(
                  key,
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
