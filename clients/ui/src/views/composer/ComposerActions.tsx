// 输入舱右侧动作键：运行中始终保留停止键（有草稿时并排显示发送/插话/排队键），带 500ms 防误连击保护。

import { memo, useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { capabilities } from "../../state/connection";
import type { SendKey } from "../../state/prefs";
import type { Session } from "../../state/types";
import styles from "./Composer.module.css";

export const ACTION_GUARD_MS = 500;

function sameAgentModels(a: Session["agent_models"], b: Session["agent_models"]): boolean {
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
