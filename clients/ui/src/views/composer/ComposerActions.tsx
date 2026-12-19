// 输入舱右侧动作区：运行中停止键常驻（有字时与插话/排队发送键并列）、500ms 防误连击保护与模式切换胶囊。

import { memo, useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import type { Session } from "../../state/types";
import styles from "./Composer.module.css";

export const ACTION_GUARD_MS = 500;

/** 按平台格式化插话/排队切换快捷键提示，绝不暴露内部占位词。 */
export function formatModeToggleHint(sendKey: "enter" | "mod", platform: string): string {
  const isMac = platform === "macos";
  return sendKey === "mod"
    ? isMac
      ? "⇧⌘Enter"
      : "Ctrl+Shift+Enter"
    : isMac
      ? "⌘Enter"
      : "Ctrl+Enter";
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
    a.archived === b.archived
  );
}

/** 停止/发送落盘后的 500ms 防误连击冷却锁（防止双击误发或停后同位误点发送）。 */
export function useActionCooldown(resetKey: string) {
  const [cooling, setCooling] = useState(false);
  const timerRef = useRef<number | null>(null);

  const clear = useCallback(() => {
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    setCooling(false);
  }, []);

  useEffect(() => {
    clear();
    return clear;
  }, [resetKey, clear]);

  const trigger = useCallback(() => {
    if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    setCooling(true);
    timerRef.current = window.setTimeout(() => {
      timerRef.current = null;
      setCooling(false);
    }, ACTION_GUARD_MS);
  }, []);

  return { cooling, trigger };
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
  steer: boolean;
  showModeToggle: boolean;
  toggleHint: string;
  hasKeyboard: boolean;
  onToggleMode: () => void;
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
    steer,
    showModeToggle,
    toggleHint,
    hasKeyboard,
    onToggleMode,
    onStop,
    onSend,
  } = props;

  const primary = steer ? "插话" : busy ? "加入排队" : "发送";
  const showStop = busy && !archived;
  const showSend = !busy || hasInput || archived;

  return (
    <div className={styles.actions}>
      {showModeToggle ? (
        <button
          type="button"
          className={steer ? `${styles.modeChip} ${styles.modeChipSteer}` : styles.modeChip}
          title={`切换插话/排队（${toggleHint}）`}
          aria-label={`当前模式：${steer ? "插话" : "排队"}，点击切换`}
          onMouseDown={(e) => {
            if (hasKeyboard) e.preventDefault();
          }}
          onClick={onToggleMode}
        >
          {steer ? "插话" : "排队"}
        </button>
      ) : null}
      {showSend ? (
        <button
          type="button"
          className={styles.send}
          disabled={!canSend || sending || sendCooling}
          title={showModeToggle ? `${primary}（${toggleHint} 切换模式）` : primary}
          aria-label={primary}
          onMouseDown={(e) => {
            if (hasKeyboard) e.preventDefault();
          }}
          onClick={onSend}
        >
          <Icon name={steer ? "inter" : busy ? "queue" : "up"} size={steer || busy ? 14 : 16} />
        </button>
      ) : null}
      {showStop ? (
        <button
          type="button"
          className={styles.stop}
          disabled={!interactive || stopCooling}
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
    </div>
  );
});
