// 新建会话页：只有一行目录和输入框；目录点开是最近项目菜单，Agent 与模型在输入框里选。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton, StatusDot } from "../../components/controls";
import { Dialog, MenuItem, MenuSep } from "../../components/overlays";
import { goBack, startChat } from "../../state/actions";
import { baseName, homePath, safeBidiText } from "../../lib/format";
import type { ErrorCode } from "../../protocol";
import { toError } from "../../state/errors";
import { listDirs } from "../../state/hubActions";
import { resolveNewChatChoice } from "../../state/modelPrefs";
import { resolveLastChoice, usePrefs } from "../../state/prefs";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { NewChatDraft } from "../../state/types";
import { openSettings, updateNewChat } from "../../state/ui";
import { Composer } from "../composer/Composer";
import { DirPicker } from "../dialogs/DirPicker";
import { useModalBack } from "../hooks";
import { PressMenu } from "../PressMenu";
import { LowQuota } from "../sidebar/QuotaStrip";
import styles from "./NewChat.module.css";

const PERMANENT_PATH_ERRORS: ReadonlySet<ErrorCode> = new Set([
  "path_not_found",
  "file_access_denied",
  "forbidden",
  "not_found",
  "invalid_input",
]);
const INITIAL_DIR_RETRY_DELAYS_MS = [1200, 3000] as const;

export function NewChat(props: {
  draft: NewChatDraft;
  narrow: boolean;
  collapsed: boolean;
  onExpand: () => void;
}) {
  const hubId = useMesh((s) => s.hubId);
  const hubName = useMesh((s) => s.hubName);
  const connection = useMesh((s) => s.connection);
  const { meta: hubMeta, tone: hubTone } = useHubStatus();
  const connected = connection.state === "connected";
  const providers = useMesh((s) => s.providers);
  const modelPrefs = useMesh((s) => s.modelPrefs);
  const sessions = useMesh((s) => s.sessions);
  const [last] = useState(() => {
    const prefs = usePrefs.getState();
    const hub = useMesh.getState().hubId;
    return resolveLastChoice(hub ? prefs.lastByHub[hub] : undefined, prefs.last);
  });
  const { key, id, noDir, selected, permission } = props.draft;
  // 只把本次挂载后 Hub 确认过的路径交给发送逻辑，不能直接使用缓存路径。
  const [initial] = useState(props.draft.dir);
  const [pickerInitial, setPickerInitial] = useState<string | null>(props.draft.dir);
  const [dir, setDir] = useState<string | null>(null);
  const [pickerDir, setPickerDir] = useState<string | null>(null);
  const [initialResolved, setInitialResolved] = useState(false);
  const [validatingDir, setValidatingDir] = useState<string | null>(() =>
    !noDir && connected && props.draft.dir ? props.draft.dir : null,
  );
  const [dirCheckError, setDirCheckError] = useState<string | null>(null);
  const [dirCheckNonce, setDirCheckNonce] = useState(0);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const dirRef = useRef<string | null>(dir);
  dirRef.current = dir;
  const dirReqRef = useRef(0);
  const initialCheckedRef = useRef(false);
  const retryTimerRef = useRef<number | null>(null);
  const retryCountRef = useRef(0);

  const clearRetryTimer = useCallback(() => {
    if (retryTimerRef.current !== null) {
      window.clearTimeout(retryTimerRef.current);
      retryTimerRef.current = null;
    }
  }, []);

  const commitDir = useCallback(
    (path: string) => {
      clearRetryTimer();
      retryCountRef.current = 0;
      dirReqRef.current += 1;
      initialCheckedRef.current = true;
      setInitialResolved(true);
      setDirCheckError(null);
      setValidatingDir(null);
      setPickerInitial(path);
      setDir(path);
      updateNewChat(id, { noDir: false, dir: path });
    },
    [clearRetryTimer, id],
  );

  // 断线时清理挂起的退避重试并重置计数与错误态，重连后自动重新校验初始目录。
  useEffect(() => {
    if (!connected) {
      clearRetryTimer();
      retryCountRef.current = 0;
      setDirCheckError(null);
    }
  }, [connected, clearRetryTimer]);

  // 未打开目录弹窗时，静默向 Hub 校验草稿初始目录有效性；一旦已校验/已操作，关闭目录框不再用陈旧 initial 覆盖。
  useEffect(() => {
    if (
      initialCheckedRef.current ||
      noDir ||
      !connected ||
      !initial ||
      pickerOpen ||
      dirRef.current !== null ||
      dirCheckError !== null
    ) {
      setValidatingDir(null);
      return;
    }
    const reqId = ++dirReqRef.current;
    const expectedHub = hubId;
    setValidatingDir(initial);
    listDirs(initial)
      .then((next) => {
        if (dirReqRef.current !== reqId || useMesh.getState().hubId !== expectedHub) return;
        clearRetryTimer();
        retryCountRef.current = 0;
        initialCheckedRef.current = true;
        setDirCheckError(null);
        setValidatingDir(null);
        if (!next.selection_error) {
          commitDir(next.current);
        } else {
          setInitialResolved(true);
          setPickerInitial(null);
          updateNewChat(id, { noDir: true, dir: null });
        }
      })
      .catch((err: unknown) => {
        if (dirReqRef.current !== reqId || useMesh.getState().hubId !== expectedHub) return;
        const parsed = toError(err);
        // 仅明确路径不存在/无权/非法时落盘无项目；瞬时错误有限退避重试，耗尽后展示显式重试入口且不误建 cwd: null。
        if (PERMANENT_PATH_ERRORS.has(parsed.code)) {
          clearRetryTimer();
          retryCountRef.current = 0;
          initialCheckedRef.current = true;
          setInitialResolved(true);
          setDirCheckError(null);
          setValidatingDir(null);
          setPickerInitial(null);
          updateNewChat(id, { noDir: true, dir: null });
          return;
        }
        const delay = INITIAL_DIR_RETRY_DELAYS_MS[retryCountRef.current];
        if (delay !== undefined) {
          retryCountRef.current += 1;
          retryTimerRef.current = window.setTimeout(() => {
            retryTimerRef.current = null;
            if (
              !initialCheckedRef.current &&
              dirRef.current === null &&
              useMesh.getState().hubId === expectedHub &&
              useMesh.getState().connection.state === "connected"
            ) {
              setDirCheckNonce((n) => n + 1);
            }
          }, delay);
        } else {
          setValidatingDir(null);
          setDirCheckError(parsed.detail || "项目目录校验失败，请重试或重新选择");
        }
      });
    return () => {
      clearRetryTimer();
      if (dirReqRef.current === reqId) dirReqRef.current += 1;
    };
  }, [
    noDir,
    connected,
    hubId,
    initial,
    pickerOpen,
    dirCheckError,
    dirCheckNonce,
    commitDir,
    clearRetryTimer,
    id,
  ]);

  useEffect(
    () => () => {
      clearRetryTimer();
      dirReqRef.current += 1;
    },
    [clearRetryTimer],
  );

  useModalBack(() => setPickerOpen(false), pickerOpen);

  const resolved = resolveNewChatChoice(providers, modelPrefs, selected ?? null);
  const choice = resolved?.choice ?? null;
  const mode = permission ?? last.permission;
  const awaitingInitialCheck = !noDir && !initialResolved && Boolean(initial) && dir === null;
  // 校验中、待校验或已确认有效目录时均禁止视作「无项目」（避免 3s 静默重连期间误建 cwd: null）。
  const effectiveNoDir = !validatingDir && !dir && !awaitingInitialCheck;
  const activeDir = dir ?? validatingDir ?? (awaitingInitialCheck ? initial : null);
  const projectLabel = effectiveNoDir || !activeDir ? "无项目" : safeBidiText(homePath(activeDir));
  // 末段单独成块：放不下时只省略中间的上级目录，同名目录靠前缀区分。
  const leaf = effectiveNoDir || !activeDir ? "" : safeBidiText(baseName(activeDir));
  const parents =
    leaf && projectLabel.endsWith(`/${leaf}`) ? projectLabel.slice(0, -leaf.length - 1) : "";
  const menuDirs = useMemo(() => {
    const recent = new Set(sessions.flatMap((s) => (s.cwd && !s.parent_id ? [s.cwd] : [])));
    const dirs = dir && !recent.has(dir) ? [dir, ...recent] : [...recent];
    return dirs.slice(0, 6);
  }, [sessions, dir]);

  const handleQuickDir = useCallback(
    async (targetPath: string) => {
      if (!connected) return;
      clearRetryTimer();
      const reqId = ++dirReqRef.current;
      const expectedHub = hubId;
      const prevDir = dirRef.current;
      const fallbackInitial = prevDir ?? (initialResolved ? null : initial);
      // 校验期间仅标记 validatingDir 锁住发送，不提前置位 initialCheckedRef 且不清空原已确认目录，失败取消可无损恢复。
      setValidatingDir(targetPath);
      try {
        const next = await listDirs(targetPath);
        const cur = useMesh.getState();
        if (
          dirReqRef.current !== reqId ||
          cur.connection.state !== "connected" ||
          cur.hubId !== expectedHub
        ) {
          return;
        }
        if (!next.selection_error) {
          commitDir(next.current);
        } else {
          setPickerInitial(fallbackInitial);
          setPickerDir(null);
          setPickerOpen(true);
        }
      } catch {
        if (dirReqRef.current !== reqId) return;
        const cur = useMesh.getState();
        if (cur.connection.state !== "connected" || cur.hubId !== expectedHub) return;
        setPickerInitial(fallbackInitial);
        setPickerDir(null);
        setPickerOpen(true);
      } finally {
        if (dirReqRef.current === reqId) setValidatingDir(null);
      }
    },
    [connected, hubId, initial, initialResolved, commitDir, clearRetryTimer],
  );

  const retryInitialCheck = useCallback(() => {
    clearRetryTimer();
    retryCountRef.current = 0;
    setDirCheckError(null);
    setDirCheckNonce((n) => n + 1);
  }, [clearRetryTimer]);

  const clearDir = () => {
    clearRetryTimer();
    retryCountRef.current = 0;
    dirReqRef.current += 1;
    initialCheckedRef.current = true;
    setInitialResolved(true);
    setDirCheckError(null);
    setValidatingDir(null);
    updateNewChat(id, { noDir: true, dir: null });
    setDir(null);
    setPickerInitial(null);
    setPickerDir(null);
  };

  const openPicker = () => {
    clearRetryTimer();
    dirReqRef.current += 1;
    setValidatingDir(null);
    setPickerDir(dir);
    setPickerOpen(true);
  };

  const closeMenu = () => setMenuOpen(false);
  const checkFailed = Boolean(dirCheckError && awaitingInitialCheck && connected);

  const composerNode = choice ? (
    <Composer
      start={{
        choice: {
          ...choice,
          id: key,
          permission: mode,
          agent_models: props.draft.selectedByProvider,
        },
        ready: !validatingDir && (effectiveNoDir || Boolean(dir)),
        onChoose: (next) => updateNewChat(id, { selected: next }),
        onPermission: (next) => updateNewChat(id, { permission: next }),
        onSend: (draft, takeImages) =>
          startChat(
            id,
            {
              provider: choice.provider,
              model: choice.model,
              effort: choice.effort,
              fast: choice.fast,
              thinking: choice.thinking,
              contextTier: choice.context_tier,
              dir: effectiveNoDir ? null : dir,
              permission: mode,
            },
            draft,
            takeImages,
          ),
      }}
    />
  ) : providers.length ? (
    <div className={styles.status}>
      <p>没有可用的 Agent</p>
      <Button variant="primary" onClick={() => openSettings("agents")}>
        去设置
      </Button>
    </div>
  ) : (
    <p className={styles.status} role="status">
      正在读取 Agent…
    </p>
  );

  return (
    <section className={styles.screen} data-vendor={choice?.provider} data-drop-zone="">
      {props.narrow || props.collapsed ? (
        <header className={styles.header}>
          {props.narrow ? (
            <IconButton title="返回会话列表" onClick={goBack}>
              <Icon name="back" />
            </IconButton>
          ) : (
            <IconButton title="展开侧栏" onClick={props.onExpand}>
              <Icon name="sidebar" size={15} />
            </IconButton>
          )}
          {hubName ? (
            <span className={styles.hubBadge} title={`${hubName} · ${hubMeta}`}>
              <StatusDot tone={hubTone} title={hubMeta} />
              <span className={styles.hubName}>{hubName}</span>
            </span>
          ) : null}
        </header>
      ) : null}

      <div className={styles.layout} data-empty={choice ? undefined : ""}>
        <div className={styles.stage} data-toast-anchor="">
          {choice ? (
            <div className={styles.dirBar}>
              <div className={styles.dirAnchor}>
                <button
                  type="button"
                  className={styles.dirBtn}
                  title={validatingDir ? "正在校验项目目录…" : (activeDir ?? "选择项目目录")}
                  aria-label={`项目目录：${projectLabel}`}
                  aria-expanded={menuOpen}
                  aria-haspopup="menu"
                  onClick={() => setMenuOpen(true)}
                >
                  <Icon
                    name={validatingDir ? "spin" : "folder"}
                    size={15}
                    spin={Boolean(validatingDir)}
                  />
                  <span className={styles.dirName}>
                    {parents ? (
                      <>
                        <span className={styles.dirParents}>{parents}</span>
                        <span className={styles.dirLeaf}>/{leaf}</span>
                      </>
                    ) : (
                      <span className={styles.dirLeaf}>{projectLabel}</span>
                    )}
                  </span>
                  <Icon name="chevD" size={12} />
                </button>
                {menuOpen ? (
                  <PressMenu title="选择项目目录" label="选择项目目录" onClose={closeMenu}>
                    {menuDirs.map((path) => (
                      <MenuItem
                        key={path}
                        icon="folder"
                        disabled={!connected}
                        checked={!effectiveNoDir && path === activeDir}
                        label={
                          <span className={styles.dirItem} title={path}>
                            <span>{baseName(path)}</span>
                            <span className={styles.dirItemPath}>{homePath(path)}</span>
                          </span>
                        }
                        onClick={() => {
                          closeMenu();
                          if (path !== dir) void handleQuickDir(path);
                        }}
                      />
                    ))}
                    {menuDirs.length > 0 ? <MenuSep /> : null}
                    <MenuItem
                      label="无项目"
                      checked={effectiveNoDir}
                      onClick={() => {
                        closeMenu();
                        clearDir();
                      }}
                    />
                    <MenuItem
                      label="其他目录…"
                      onClick={() => {
                        closeMenu();
                        openPicker();
                      }}
                    />
                  </PressMenu>
                ) : null}
              </div>
              {checkFailed ? (
                <span className={styles.dirError} role="alert">
                  无法校验目录
                  <button type="button" onClick={retryInitialCheck}>
                    重试
                  </button>
                </span>
              ) : null}
              <LowQuota provider={choice.provider} />
            </div>
          ) : null}
          {composerNode}
        </div>
      </div>

      {pickerOpen ? (
        <Dialog
          title="选择项目目录"
          onClose={() => setPickerOpen(false)}
          footer={
            <Button
              variant="primary"
              className={styles.dialogConfirm}
              disabled={!pickerDir}
              onClick={() => {
                if (!pickerDir) return;
                commitDir(pickerDir);
                setPickerOpen(false);
              }}
            >
              <span className={styles.dialogConfirmText}>
                {pickerDir ? `使用「${baseName(pickerDir)}」` : "确定"}
              </span>
            </Button>
          }
        >
          <DirPicker initial={dir ?? pickerInitial} onChange={setPickerDir} />
        </Dialog>
      ) : null}
    </section>
  );
}
