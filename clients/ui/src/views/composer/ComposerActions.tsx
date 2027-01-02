// 输入舱底部工具栏与动作键：图片选取、模型选择弹层、权限切换及停止/发送动作区（含 500ms 防误连击保护）。

import {
  memo,
  useCallback,
  useEffect,
  useRef,
  useState,
  type ChangeEvent,
  type RefObject,
} from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { modelLabel } from "../../lib/format";
import { capabilities } from "../../state/connection";
import type { SendKey } from "../../state/prefs";
import type { ModelInfo, PermissionMode, Session } from "../../state/types";
import { type AgentModelMemory, type AgentSelection, ModelMenu } from "./ModelMenu";
import styles from "./Composer.module.css";

export const ACTION_GUARD_MS = 500;

function sameAgentModels(a?: AgentModelMemory, b?: AgentModelMemory): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  const aKeys = Object.keys(a) as Array<keyof typeof a>;
  const bKeys = Object.keys(b) as Array<keyof typeof b>;
  if (aKeys.length !== bKeys.length) return false;
  for (const key of aKeys) {
    const x = a[key];
    const y = b[key];
    if (x === y) continue;
    if (!x || !y) return false;
    if (
      x.model !== y.model ||
      x.effort !== y.effort ||
      x.fast !== y.fast ||
      x.thinking !== y.thinking ||
      x.context_tier !== y.context_tier
    ) {
      return false;
    }
  }
  return true;
}

export function sameComposerSession(a: Session | undefined, b: Session | undefined): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return (
    a.id === b.id &&
    a.provider === b.provider &&
    a.model === b.model &&
    a.effort === b.effort &&
    a.fast === b.fast &&
    a.thinking === b.thinking &&
    a.context_tier === b.context_tier &&
    a.cwd === b.cwd &&
    a.permission === b.permission &&
    a.status === b.status &&
    a.archived === b.archived &&
    sameAgentModels(a.agent_models, b.agent_models)
  );
}

/** 停止/发送落盘后的 500ms 防误连击冷却锁（防止双击误发、发送后误点原地停止钮或停后同位误点发送）。 */
export function useActionCooldown(resetKey: string) {
  const [cooling, setCooling] = useState(false);
  const coolingRef = useRef(false);
  const timerRef = useRef<number | null>(null);

  const clear = useCallback(() => {
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    coolingRef.current = false;
    setCooling(false);
  }, []);

  useEffect(() => {
    clear();
    return clear;
  }, [resetKey, clear]);

  const trigger = useCallback(() => {
    if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    coolingRef.current = true;
    setCooling(true);
    timerRef.current = window.setTimeout(() => {
      timerRef.current = null;
      coolingRef.current = false;
      setCooling(false);
    }, ACTION_GUARD_MS);
  }, []);

  const isCooling = useCallback(() => coolingRef.current, []);

  return { cooling, isCooling, trigger };
}

export const ComposerActions = memo(function ComposerActions(props: {
  busy: boolean;
  archived: boolean;
  interactive: boolean;
  hasInput: boolean;
  canSend: boolean;
  sending: boolean;
  stopCooling: boolean;
  sendCooling: boolean;
  canSteer: boolean;
  sendKey: SendKey;
  hasKeyboard: boolean;
  onStop: () => void;
  onSend: () => void;
}) {
  const {
    busy,
    archived,
    interactive,
    hasInput,
    canSend,
    sending,
    stopCooling,
    sendCooling,
    canSteer,
    sendKey,
    hasKeyboard,
    onStop,
    onSend,
  } = props;

  const primary = canSteer ? "插话" : busy ? "加入排队" : "发送";
  const showStop = busy && !archived;
  const showSend = !busy || archived || hasInput;
  const isMac = capabilities().platform === "macos";
  const modLabel = isMac ? "⌘" : "Ctrl+";
  const shiftModLabel = isMac ? "⇧⌘" : "Ctrl+Shift+";
  const hint =
    canSteer && hasKeyboard && !archived
      ? sendKey === "enter"
        ? `Enter 插话 · ${modLabel}Enter 排队`
        : `${modLabel}Enter 插话 · ${shiftModLabel}Enter 排队`
      : null;

  return (
    <div className={styles.actions}>
      {hint ? <span className={styles.keyHint}>{hint}</span> : null}
      {showStop ? (
        <button
          type="button"
          className={styles.stop}
          disabled={!interactive || stopCooling || sendCooling}
          aria-label="停止当前执行"
          title="停止当前执行（Esc）"
          onMouseDown={(e) => {
            if (hasKeyboard) e.preventDefault();
          }}
          onClick={onStop}
        >
          <Icon name="stop" size={12} />
        </button>
      ) : null}
      {showSend ? (
        <button
          type="button"
          className={styles.send}
          disabled={!canSend || sending || sendCooling}
          title={primary}
          aria-label={primary}
          onMouseDown={(e) => {
            if (hasKeyboard) e.preventDefault();
          }}
          onClick={onSend}
        >
          <Icon name="up" size={16} />
        </button>
      ) : null}
    </div>
  );
});

export function ComposerToolbar(props: {
  session: AgentSelection &
    Pick<Session, "id" | "permission"> & { agent_models?: AgentModelMemory };
  models: ModelInfo[];
  activeModel: string;
  activeEffort: string | null;
  activeFast: boolean;
  activeThinking: boolean;
  activeContextTier: string | null;
  shortModelName: string;
  modelDisplayName: string;
  imagesOk: boolean;
  picking: boolean;
  archived: boolean;
  busy: boolean;
  interactive: boolean;
  hasInput: boolean;
  canSend: boolean;
  sending: boolean;
  stopCooling: boolean;
  sendCooling: boolean;
  canSteer: boolean;
  sendKey: SendKey;
  hasKeyboard: boolean;
  permDisabled: boolean;
  modelOpen: boolean;
  inputRef: RefObject<HTMLTextAreaElement | null>;
  fileRef: RefObject<HTMLInputElement | null>;
  modelRef: RefObject<HTMLDivElement | null>;
  modelBtnRef: RefObject<HTMLButtonElement | null>;
  onOpenPicker: () => void;
  onInputChange: (e: ChangeEvent<HTMLInputElement>) => void;
  onToggleModel: () => void;
  onCloseModel: () => void;
  onChooseModel?: (choice: AgentSelection) => void;
  onTogglePermission: (next: PermissionMode) => void;
  onStop: () => void;
  onSend: () => void;
}) {
  const { session, archived, imagesOk, picking, modelOpen } = props;
  return (
    <div className={styles.ctl}>
      <div className={styles.tools}>
        <IconButton
          disabled={archived || !imagesOk || picking}
          title={
            archived ? "已归档会话" : imagesOk ? "添加图片" : `${props.modelDisplayName} 不支持图片`
          }
          onClick={props.onOpenPicker}
        >
          <Icon name="image" size={16} />
        </IconButton>
        <input
          ref={props.fileRef}
          type="file"
          accept="image/*"
          multiple
          hidden
          onChange={props.onInputChange}
        />
        <div className={styles.modelAnchor} ref={props.modelRef}>
          <button
            ref={props.modelBtnRef}
            type="button"
            disabled={archived}
            aria-expanded={modelOpen}
            aria-haspopup="dialog"
            className={modelOpen ? `${styles.chip} ${styles.chipOn}` : styles.chip}
            onClick={props.onToggleModel}
          >
            <VendorMark kind={session.provider} size="mark" />
            <span className={styles.chipLabel}>
              {modelLabel(
                props.models,
                props.activeModel,
                props.activeEffort,
                props.activeFast,
                props.activeThinking,
                props.activeContextTier,
              )}
            </span>
            <span className={styles.chipLabelShort}>{props.shortModelName}</span>
            <Icon name="chevD" size={12} />
          </button>
          {modelOpen && !archived ? (
            <ModelMenu
              session={session}
              busy={props.busy}
              onChoose={props.onChooseModel}
              onClose={props.onCloseModel}
              ask={session.permission === "ask"}
              askDisabled={props.permDisabled}
              onAskChange={(ask) => props.onTogglePermission(ask ? "ask" : "auto")}
            />
          ) : null}
        </div>
        <button
          type="button"
          disabled={props.permDisabled}
          className={
            session.permission === "ask"
              ? `${styles.chip} ${styles.perm} ${styles.chipAsk}`
              : `${styles.chip} ${styles.perm} ${styles.permAuto}`
          }
          aria-label={
            session.permission === "ask"
              ? "当前权限：需审批，点击切换全自动"
              : "当前权限：全自动，点击切换需审批"
          }
          title={session.permission === "ask" ? "需审批" : "全自动"}
          onMouseDown={(e) => {
            if (props.hasKeyboard || document.activeElement === props.inputRef.current) {
              e.preventDefault();
            }
          }}
          onClick={() => props.onTogglePermission(session.permission === "ask" ? "auto" : "ask")}
        >
          <Icon name={session.permission === "ask" ? "shield" : "bolt"} size={14} />
          <span className={styles.permLabel}>
            {session.permission === "ask" ? "需审批" : "全自动"}
          </span>
        </button>
      </div>
      <ComposerActions
        busy={props.busy}
        archived={archived}
        interactive={props.interactive}
        hasInput={props.hasInput}
        canSend={props.canSend}
        sending={props.sending}
        stopCooling={props.stopCooling}
        sendCooling={props.sendCooling}
        canSteer={props.canSteer}
        sendKey={props.sendKey}
        hasKeyboard={props.hasKeyboard}
        onStop={props.onStop}
        onSend={props.onSend}
      />
    </div>
  );
}
