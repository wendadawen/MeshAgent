// 新建会话 Hero 页：居中极简标题 + 内联项目路径胶囊 + 悬浮输入舱合一，目录选择器按需经 Dialog 弹出。
import { useCallback, useEffect, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import { startChat } from "../../state/actions";
import { baseName } from "../../state/format";
import { listDirs } from "../../state/hubActions";
import { resolveNewChatChoice } from "../../state/modelPrefs";
import { resolveLastChoice, usePrefs } from "../../state/prefs";
import { useMesh } from "../../state/store";
import type { NewChatDraft } from "../../state/drafts";
import { setNarrowView, updateNewChat } from "../../state/ui";
import { Composer } from "../composer/Composer";
import { DirPicker } from "../dialogs/DirPicker";
import { useModalBack } from "../hooks";
import styles from "./NewChat.module.css";

export function NewChat(props: {
  draft: NewChatDraft;
  narrow: boolean;
  collapsed: boolean;
  onExpand: () => void;
}) {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const providers = useMesh((s) => s.providers);
  const modelPrefs = useMesh((s) => s.modelPrefs);
  const [last] = useState(() => {
    const prefs = usePrefs.getState();
    const hub = useMesh.getState().hubId;
    return resolveLastChoice(hub ? prefs.lastByHub[hub] : undefined, prefs.last);
  });
  const { key, noDir, selected, permission } = props.draft;
  // 只把本次挂载后 Hub 确认过的路径交给发送逻辑，不能直接使用缓存路径。
  const [initial] = useState(props.draft.dir);
  const [pickerInitial, setPickerInitial] = useState<string | null>(props.draft.dir);
  const [dir, setDir] = useState<string | null>(null);
  const [pickerOpen, setPickerOpen] = useState(false);
  const dirRef = useRef<string | null>(dir);
  dirRef.current = dir;

  const onDirChange = useCallback(
    (path: string | null) => {
      setDir(path);
      if (path) updateNewChat(key, { dir: path });
    },
    [key],
  );

  // 未打开目录弹窗时，静默向 Hub 校验草稿初始目录有效性，避免保留隐藏的 DirPicker 实例。
  useEffect(() => {
    if (noDir || !connected || !initial || pickerOpen || dirRef.current !== null) return;
    let stale = false;
    listDirs(initial)
      .then((next) => {
        if (stale) return;
        if (!next.selection_error) {
          setPickerInitial(next.current);
          onDirChange(next.current);
        } else {
          setPickerInitial(null);
        }
      })
      .catch(() => {
        if (!stale) setPickerInitial(null);
      });
    return () => {
      stale = true;
    };
  }, [noDir, connected, hubId, initial, pickerOpen, onDirChange]);

  useModalBack(() => setPickerOpen(false), pickerOpen);

  const resolved = resolveNewChatChoice(providers, modelPrefs, selected ?? null);
  const choice = resolved?.choice ?? null;
  const mode = permission ?? last.permission;
  const projectLabel = noDir ? "选择项目" : dir ? baseName(dir) : "选择项目";

  return (
    <section className={styles.screen}>
      {props.narrow || props.collapsed ? (
        <header className={styles.header}>
          {props.narrow ? (
            <IconButton title="返回会话列表" onClick={() => setNarrowView("list")}>
              <Icon name="back" />
            </IconButton>
          ) : (
            <IconButton title="展开侧栏" onClick={props.onExpand}>
              <Icon name="sidebar" size={15} />
            </IconButton>
          )}
        </header>
      ) : null}

      <div className={styles.stage}>
        <div className={styles.heroWrap}>
          <div className={styles.hero}>
            {choice ? <VendorMark kind={choice.provider} size="tile" /> : null}
            <h1 className={styles.title}>新建会话</h1>
          </div>

          <div className={styles.projectBar}>
            <button
              type="button"
              className={styles.pathPill}
              title={dir ?? "选择项目目录"}
              aria-expanded={pickerOpen}
              onClick={() => {
                updateNewChat(key, { noDir: false });
                setPickerOpen((v) => !v);
              }}
            >
              <Icon name="folder" size={14} className={styles.pathIco} />
              <span>{projectLabel}</span>
              <Icon name={pickerOpen ? "chevD" : "chevR"} size={13} className={styles.pathChev} />
            </button>
            <button
              type="button"
              className={styles.noneBtn}
              aria-pressed={noDir}
              onClick={() => {
                updateNewChat(key, { noDir: true, dir: null });
                setDir(null);
                setPickerOpen(false);
              }}
            >
              无项目
            </button>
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
              <p className={styles.status} role="status">
                {providers.length ? "没有可用模型，请在设置中检查 Agent。" : "正在读取 Agent…"}
              </p>
            )}
          </div>
        </div>
      </div>

      {!noDir && pickerOpen ? (
        <Dialog
          title="选择项目目录"
          onClose={() => setPickerOpen(false)}
          footer={
            <Button variant="primary" onClick={() => setPickerOpen(false)}>
              {dir ? "使用此目录" : "完成"}
            </Button>
          }
        >
          <DirPicker initial={dir ?? pickerInitial} selected={dir} onChange={onDirChange} />
        </Dialog>
      ) : null}
    </section>
  );
}
