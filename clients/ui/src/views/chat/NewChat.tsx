// 新建会话 Hero 页：居中极简标题 + 内联项目路径胶囊 + 悬浮输入舱合一，目录选择器按需弹出。
import { useCallback, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Icon, VendorMark } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { registerEscapeHandler } from "../../components/overlays";
import { startChat } from "../../state/actions";
import { baseName } from "../../state/format";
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
  const [dir, setDir] = useState<string | null>(null);
  const [pickerOpen, setPickerOpen] = useState(false);
  const backdropDownRef = useRef(false);

  const onDirChange = useCallback(
    (path: string | null) => {
      setDir(path);
      if (path) updateNewChat(key, { dir: path });
    },
    [key],
  );

  useModalBack(() => setPickerOpen(false), pickerOpen);

  useEffect(() => {
    if (!pickerOpen) return;
    return registerEscapeHandler(() => {
      setPickerOpen(false);
      return true;
    }, 2);
  }, [pickerOpen]);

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

      {/* 通过 body Portal 脱离 .main 裁剪层，同时保持 DirPicker 挂载以便静默向 Hub 校验初始目录。 */}
      {!noDir
        ? createPortal(
            <div
              className={pickerOpen ? styles.pickerOverlay : undefined}
              hidden={!pickerOpen}
              role={pickerOpen ? "dialog" : undefined}
              aria-modal={pickerOpen ? "true" : undefined}
              aria-label={pickerOpen ? "选择项目目录" : undefined}
              onPointerDown={
                pickerOpen
                  ? (e) => {
                      backdropDownRef.current = e.target === e.currentTarget;
                    }
                  : undefined
              }
              onPointerCancel={() => {
                backdropDownRef.current = false;
              }}
              onClick={
                pickerOpen
                  ? (e) => {
                      const fromBackdrop = backdropDownRef.current;
                      backdropDownRef.current = false;
                      if (fromBackdrop && e.target === e.currentTarget) setPickerOpen(false);
                    }
                  : undefined
              }
            >
              <div className={styles.pickerSheet}>
                <div className={styles.pickerHead}>
                  <span className={styles.pickerTitle}>选择项目目录</span>
                  <IconButton title="关闭" onClick={() => setPickerOpen(false)}>
                    <Icon name="x" size={14} />
                  </IconButton>
                </div>
                <div className={styles.pickerBody}>
                  <DirPicker initial={initial} selected={dir} onChange={onDirChange} />
                </div>
                <div className={styles.pickerFoot}>
                  <button
                    type="button"
                    className={styles.pickerDone}
                    onClick={() => setPickerOpen(false)}
                  >
                    {dir ? "使用此目录" : "完成"}
                  </button>
                </div>
              </div>
            </div>,
            document.body,
          )
        : null}
    </section>
  );
}
