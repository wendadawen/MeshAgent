// 新建会话页：融合 Agent 快捷切换、工作目录卡片与最近项目一键直选，移动端底部固定输入舱。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, IconButton, StatusDot } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import { startChat } from "../../state/actions";
import { getNewChatProviderSelection, type NewChatDraft } from "../../state/drafts";
import { baseName, homePath, VENDOR_NAME } from "../../lib/format";
import type { ErrorCode } from "../../protocol";
import { toError } from "../../state/errors";
import { listDirs } from "../../state/hubActions";
import {
  filterVisibleModels,
  prefToSelection,
  resolveNewChatChoice,
  resolveProviderModel,
} from "../../state/modelPrefs";
import { resolveLastChoice, usePrefs } from "../../state/prefs";
import { useHubStatus } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { ProviderKind } from "../../state/types";
import { setNarrowView, updateNewChat } from "../../state/ui";
import { Composer } from "../composer/Composer";
import { DirPicker } from "../dialogs/DirPicker";
import { useModalBack } from "../hooks";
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
  const { key, noDir, selected, permission } = props.draft;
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
      updateNewChat(key, { noDir: false, dir: path });
    },
    [clearRetryTimer, key],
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
          updateNewChat(key, { noDir: true, dir: null });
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
          updateNewChat(key, { noDir: true, dir: null });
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
    key,
  ]);

  useEffect(
    () => () => {
      clearRetryTimer();
      dirReqRef.current += 1;
    },
    [clearRetryTimer],
  );

  useModalBack(() => setPickerOpen(false), pickerOpen);

  const availableProviders = useMemo(
    () =>
      providers
        .filter((p) => p.available)
        .map((p) => ({
          provider: p,
          models: filterVisibleModels(p.models, undefined, {
            hiddenIds: modelPrefs.hidden_models?.[p.kind],
            pinnedIds: modelPrefs.pinned_models?.[p.kind],
          }),
        }))
        .filter((entry) => entry.models.length > 0),
    [providers, modelPrefs],
  );

  const recentDirs = useMemo(
    () =>
      [...new Set(sessions.filter((s) => s.cwd && !s.parent_id).map((s) => s.cwd ?? ""))].slice(
        0,
        4,
      ),
    [sessions],
  );

  const resolved = resolveNewChatChoice(providers, modelPrefs, selected ?? null);
  const choice = resolved?.choice ?? null;
  const mode = permission ?? last.permission;
  const awaitingInitialCheck = !noDir && !initialResolved && Boolean(initial) && dir === null;
  // 校验中、待校验或已确认有效目录时均禁止视作「无项目」（避免 3s 静默重连期间误建 cwd: null）。
  const effectiveNoDir = !validatingDir && !dir && !awaitingInitialCheck;
  const activeDir = dir ?? validatingDir ?? (awaitingInitialCheck ? initial : null);
  const projectLabel = effectiveNoDir || !activeDir ? "无项目" : baseName(activeDir);
  const quickDirs = useMemo(
    () => recentDirs.filter((path) => effectiveNoDir || path !== dir),
    [recentDirs, effectiveNoDir, dir],
  );

  const handleSelectProvider = useCallback(
    (kind: ProviderKind) => {
      const target = availableProviders.find((entry) => entry.provider.kind === kind);
      if (!target) return;
      const draftPrior = getNewChatProviderSelection(props.draft, kind);
      const saved = modelPrefs.by_provider[kind];
      const prior = draftPrior ?? (saved ? prefToSelection(saved) : undefined);
      const next = resolveProviderModel(target.provider, target.models, prior);
      if (!next.model) return;
      updateNewChat(key, { selected: { provider: kind, ...next.selection } });
    },
    [availableProviders, modelPrefs, props.draft, key],
  );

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

  const statusNote = !choice
    ? "请先在设置中配置可用 Agent"
    : validatingDir
      ? "正在校验项目目录…"
      : dirCheckError && awaitingInitialCheck
        ? `无法校验「${baseName(activeDir ?? "")}」，请重试或重新选择`
        : null;

  const composerNode = choice ? (
    <Composer
      start={{
        choice: { ...choice, id: key, permission: mode },
        ready: !validatingDir && (effectiveNoDir || Boolean(dir)),
        onChoose: (next) => updateNewChat(key, { selected: next }),
        onPermission: (next) => updateNewChat(key, { permission: next }),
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
              dir: effectiveNoDir ? null : dir,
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
  );

  return (
    <section className={styles.screen} data-vendor={choice?.provider}>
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
          {hubName ? (
            <span className={styles.hubBadge} title={`${hubName} · ${hubMeta}`}>
              <StatusDot tone={hubTone} title={hubMeta} />
              <span className={styles.hubName}>{hubName}</span>
            </span>
          ) : null}
        </header>
      ) : null}

      <div className={styles.layout}>
        <div className={styles.stage}>
          <div className={styles.heroWrap}>
            <div className={styles.hero}>
              {choice ? <VendorMark kind={choice.provider} size="tile" /> : null}
              <h1 className={styles.title}>新建会话</h1>
              {statusNote ? <p className={styles.subtitle}>{statusNote}</p> : null}
            </div>

            {availableProviders.length > 1 && choice ? (
              <div
                className={styles.agentBar}
                role="radiogroup"
                aria-label="选择 Agent"
                onKeyDown={(e) => {
                  const len = availableProviders.length;
                  const curIdx = availableProviders.findIndex(
                    (entry) => entry.provider.kind === choice.provider,
                  );
                  let nextIdx = -1;
                  if (e.key === "ArrowRight" || e.key === "ArrowDown") {
                    nextIdx = (curIdx + 1) % len;
                  } else if (e.key === "ArrowLeft" || e.key === "ArrowUp") {
                    nextIdx = (curIdx - 1 + len) % len;
                  } else if (e.key === "Home") {
                    nextIdx = 0;
                  } else if (e.key === "End") {
                    nextIdx = len - 1;
                  }
                  if (nextIdx < 0) return;
                  const target = availableProviders[nextIdx];
                  if (!target) return;
                  e.preventDefault();
                  handleSelectProvider(target.provider.kind);
                  const radios =
                    e.currentTarget.querySelectorAll<HTMLButtonElement>('[role="radio"]');
                  radios[nextIdx]?.focus();
                }}
              >
                {availableProviders.map(({ provider }) => {
                  const active = choice.provider === provider.kind;
                  return (
                    <button
                      key={provider.kind}
                      type="button"
                      role="radio"
                      aria-checked={active}
                      tabIndex={active ? 0 : -1}
                      className={
                        active ? `${styles.agentSeg} ${styles.agentSegOn}` : styles.agentSeg
                      }
                      onClick={() => handleSelectProvider(provider.kind)}
                    >
                      <VendorMark kind={provider.kind} size="mark" />
                      <span>{VENDOR_NAME[provider.kind]}</span>
                    </button>
                  );
                })}
              </div>
            ) : null}

            <div className={styles.dirStrip}>
              <div className={styles.dirTrack}>
                <div
                  className={
                    effectiveNoDir ? `${styles.dirGroup} ${styles.dirGroupEmpty}` : styles.dirGroup
                  }
                >
                  <button
                    type="button"
                    className={styles.dirRow}
                    disabled={!choice}
                    title={dir ?? "选择项目目录"}
                    aria-expanded={pickerOpen}
                    onClick={() => {
                      clearRetryTimer();
                      dirReqRef.current += 1;
                      setValidatingDir(null);
                      setPickerDir(dir);
                      setPickerOpen((v) => !v);
                    }}
                  >
                    <Icon
                      name="folder"
                      size={14}
                      className={!effectiveNoDir && dir ? styles.dirIconOn : styles.dirIcon}
                    />
                    <span className={effectiveNoDir ? styles.dirNameMuted : styles.dirName}>
                      {projectLabel}
                    </span>
                    {!effectiveNoDir && dir ? (
                      <span className={styles.dirPath}>{homePath(dir)}</span>
                    ) : null}
                    <Icon name="chevD" size={12} className={styles.dirChev} />
                  </button>
                  {!effectiveNoDir ? (
                    <button
                      type="button"
                      disabled={!choice}
                      className={styles.dirClearBtn}
                      title="清除目录"
                      aria-label="无项目"
                      onClick={() => {
                        clearRetryTimer();
                        retryCountRef.current = 0;
                        dirReqRef.current += 1;
                        initialCheckedRef.current = true;
                        setInitialResolved(true);
                        setDirCheckError(null);
                        setValidatingDir(null);
                        updateNewChat(key, { noDir: true, dir: null });
                        setDir(null);
                        setPickerInitial(null);
                        setPickerDir(null);
                        setPickerOpen(false);
                      }}
                    >
                      <Icon name="x" size={12} />
                    </button>
                  ) : null}
                </div>

                {(dirCheckError && awaitingInitialCheck && connected) || quickDirs.length > 0 ? (
                  <>
                    <span className={styles.dirSep} aria-hidden="true" />
                    <div className={styles.quickBar}>
                      {dirCheckError && awaitingInitialCheck && connected ? (
                        <button
                          type="button"
                          disabled={!choice}
                          className={styles.quickChip}
                          onClick={retryInitialCheck}
                        >
                          重试校验
                        </button>
                      ) : null}
                      {quickDirs.map((path) => (
                        <button
                          key={path}
                          type="button"
                          disabled={!connected || !choice}
                          title={homePath(path)}
                          className={styles.quickChip}
                          onClick={() => void handleQuickDir(path)}
                        >
                          <span className={styles.quickChipText}>{baseName(path)}</span>
                        </button>
                      ))}
                    </div>
                  </>
                ) : null}
              </div>
            </div>
          </div>
        </div>

        {/* 单一挂载槽位通过 CSS 在宽窄屏间切换位置，避免断点翻转卸载重挂 Composer 丢失草稿与焦点。 */}
        <div className={styles.composeDock} data-toast-anchor="">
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
          <DirPicker initial={dir ?? pickerInitial} selected={pickerDir} onChange={setPickerDir} />
        </Dialog>
      ) : null}
    </section>
  );
}
