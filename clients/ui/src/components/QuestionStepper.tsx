// 多题提问 1/N 步进向导：单选 200ms 自动翻下一页（末题留给确认）、数字键 1–9 直选（纯展示）。

import { useCallback, useEffect, useId, useRef, useState } from "react";
import type { QuestionItem } from "../protocol";
import { Button } from "./controls";
import { Icon } from "./Icon";
import {
  hasBlockingOverlay,
  isEditableTarget,
  isNativeImeEvent,
  isPlainEnter,
  parseDigitHotkey,
  useCompositionGuard,
} from "./keys";
import styles from "./QuestionStepper.module.css";

/** 与 state/questionDrafts.ts 结构一致的局部草稿接口，保持 components 层零跨层依赖。 */
export interface QuestionDraftState {
  step: number;
  picked: Record<string, string[]>;
  customs: Record<string, string>;
  singleDraft: string;
}

const DEFAULT_AUTO_ADVANCE_MS = 200;

function readPickedIds(picked: Record<string, string[]>, id: string): string[] {
  if (!picked || typeof picked !== "object") return [];
  if (!Object.prototype.hasOwnProperty.call(picked, id)) return [];
  const raw = picked[id];
  return Array.isArray(raw) ? raw.filter((v): v is string => typeof v === "string") : [];
}

function readCustomText(customs: Record<string, string>, id: string): string {
  if (!customs || typeof customs !== "object") return "";
  if (!Object.prototype.hasOwnProperty.call(customs, id)) return "";
  const raw = customs[id];
  return typeof raw === "string" ? raw : "";
}

function hasValidLabel(label: string | undefined): label is string {
  return typeof label === "string" && label.trim().length > 0;
}

function buildItemAnswer(item: QuestionItem, draft: QuestionDraftState, key: string): string {
  const selIds = readPickedIds(draft.picked, key);
  const sel = selIds
    .map((id) => item.options.find((o) => o.id === id)?.label)
    .filter(hasValidLabel);
  const extra = readCustomText(draft.customs, key).trim();
  const parts = extra ? [...sel, extra] : sel;
  return parts.join("、");
}

/** 为重复 item.id 生成互不串扰的稳定内部键，同时对唯一 id 保持原键不变以兼容外层草稿持久化。 */
function buildItemKeys(items: QuestionItem[]): string[] {
  const seen = new Map<string, number>();
  return items.map((it) => {
    const count = seen.get(it.id) ?? 0;
    seen.set(it.id, count + 1);
    return count === 0 ? it.id : `${it.id}#${count}`;
  });
}

export function QuestionStepper(props: {
  items: QuestionItem[];
  draft: QuestionDraftState;
  onDraftChange: (patch: Partial<QuestionDraftState>) => void;
  submitting: boolean;
  onSubmit: (answer: string) => void;
  autoAdvanceMs?: number;
  /** 仅当为当前活跃待处理卡（如停靠或独立挂载）时绑定数字快捷键 1–9。 */
  enableHotkeys?: boolean;
  /** 聚焦输入框时数字快捷键的修饰键文案（按平台传 "⌥" 或 "Alt+"，默认 "Alt+"）。 */
  altKeyLabel?: string;
  /** 单题单选直提模式：点击选项或按 1–9 立即提交，自定义输入保留“回答”按钮。 */
  instantSingle?: boolean;
}) {
  const {
    items,
    draft,
    onDraftChange,
    submitting,
    onSubmit,
    enableHotkeys = true,
    instantSingle = false,
  } = props;
  const altKeyLabel = props.altKeyLabel ?? "Alt+";
  const autoAdvanceMs = props.autoAdvanceMs ?? DEFAULT_AUTO_ADVANCE_MS;
  const total = items.length;
  const itemKeys = buildItemKeys(items);
  const rawStep = Number.isFinite(draft.step) ? Math.trunc(draft.step) : 0;
  const safeStep = Math.min(Math.max(0, rawStep), Math.max(0, total - 1));
  const item = items[safeStep];
  const currentItemKey = item ? (itemKeys[safeStep] ?? item.id) : "";
  const itemsKey = itemKeys.join("\0");
  const baseId = useId();
  const panelId = `${baseId}-panel`;
  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);
  tabRefs.current.length = total;
  const advanceTimerRef = useRef<number | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const onDraftChangeRef = useRef(onDraftChange);
  onDraftChangeRef.current = onDraftChange;
  // 同步追踪最新 picked 引用，避免同一渲染帧连按多个数字键时读取闭包旧草稿相互覆盖。
  const safePicked = draft.picked && typeof draft.picked === "object" ? draft.picked : {};
  const latestPickedRef = useRef<Record<string, string[]>>(safePicked);
  const prevDraftPickedRef = useRef<Record<string, string[]>>(safePicked);
  const prevItemsKeyRef = useRef(itemsKey);
  if (safePicked !== prevDraftPickedRef.current || prevItemsKeyRef.current !== itemsKey) {
    prevDraftPickedRef.current = safePicked;
    latestPickedRef.current = safePicked;
  }
  const [customFocused, setCustomFocused] = useState(false);
  const ime = useCompositionGuard();

  const clearAdvanceTimer = useCallback(() => {
    if (advanceTimerRef.current !== null) {
      window.clearTimeout(advanceTimerRef.current);
      advanceTimerRef.current = null;
    }
  }, []);

  useEffect(() => clearAdvanceTimer, [clearAdvanceTimer]);

  useEffect(() => {
    if (submitting) clearAdvanceTimer();
  }, [submitting, clearAdvanceTimer]);

  useEffect(() => {
    if (prevItemsKeyRef.current !== itemsKey) {
      prevItemsKeyRef.current = itemsKey;
      clearAdvanceTimer();
    }
  }, [itemsKey, clearAdvanceTimer]);

  useEffect(() => {
    clearAdvanceTimer();
  }, [safeStep, clearAdvanceTimer]);

  const goStep = useCallback(
    (nextStep: number) => {
      if (submitting) return;
      clearAdvanceTimer();
      const finiteNext = Number.isFinite(nextStep) ? Math.trunc(nextStep) : 0;
      const clamped = Math.min(Math.max(0, finiteNext), Math.max(0, total - 1));
      if (clamped !== safeStep) onDraftChange({ step: clamped });
    },
    [submitting, clearAdvanceTimer, total, safeStep, onDraftChange],
  );

  const selectOption = useCallback(
    (targetItem: QuestionItem, targetKey: string, optionId: string, skipAutoAdvance = false) => {
      if (submitting) return;
      const option = targetItem.options.find((o) => o.id === optionId);
      if (!option || !hasValidLabel(option.label)) return;
      if (instantSingle) {
        onSubmit(option.label);
        return;
      }
      clearAdvanceTimer();
      const basePicked = latestPickedRef.current;
      const cur = readPickedIds(basePicked, targetKey);
      if (targetItem.multi_select) {
        const nextIds = cur.includes(optionId)
          ? cur.filter((x) => x !== optionId)
          : [...cur, optionId];
        const nextPicked = { ...basePicked, [targetKey]: nextIds };
        latestPickedRef.current = nextPicked;
        onDraftChange({ picked: nextPicked });
        return;
      }
      // 多题单选模式下再次点击已选选项可取消选中，且不触发自动翻页。
      if (cur.includes(optionId)) {
        const nextPicked = { ...basePicked, [targetKey]: [] };
        latestPickedRef.current = nextPicked;
        onDraftChange({ picked: nextPicked });
        return;
      }
      // 单选选中后保留已有补充文字（不默默清空手打内容）。
      const nextPicked = { ...basePicked, [targetKey]: [optionId] };
      latestPickedRef.current = nextPicked;
      onDraftChange({ picked: nextPicked });
      // 从自定义输入框内通过修饰键选择时不自动翻页抢焦；非末题常规点击 200ms 自动翻下一页。
      if (!skipAutoAdvance && safeStep < total - 1) {
        advanceTimerRef.current = window.setTimeout(() => {
          advanceTimerRef.current = null;
          onDraftChangeRef.current({ step: safeStep + 1 });
        }, autoAdvanceMs);
      }
    },
    [
      submitting,
      instantSingle,
      onSubmit,
      clearAdvanceTimer,
      onDraftChange,
      safeStep,
      total,
      autoAdvanceMs,
    ],
  );

  const hasAnyAnswer = items.some(
    (it, idx) => buildItemAnswer(it, draft, itemKeys[idx]!).length > 0,
  );
  const currentAnswered = item ? buildItemAnswer(item, draft, currentItemKey).length > 0 : false;
  const isLast = safeStep >= total - 1;
  const singleDraftText = typeof draft.singleDraft === "string" ? draft.singleDraft : "";

  const submitSingle = useCallback(() => {
    const text = singleDraftText.trim();
    if (text && !submitting) onSubmit(text);
  }, [singleDraftText, submitting, onSubmit]);

  const submitAll = useCallback(() => {
    if (!hasAnyAnswer || submitting) return;
    clearAdvanceTimer();
    if (total === 1 && items[0]) {
      const only = buildItemAnswer(items[0], draft, itemKeys[0]!);
      if (only) onSubmit(only);
      return;
    }
    const lines = items
      .map((it, idx) => {
        const ans = buildItemAnswer(it, draft, itemKeys[idx]!);
        return ans ? `${idx + 1}. ${ans}` : null;
      })
      .filter((line): line is string => line !== null);
    if (lines.length > 0) onSubmit(lines.join("\n"));
  }, [hasAnyAnswer, submitting, clearAdvanceTimer, total, items, draft, itemKeys, onSubmit]);

  useEffect(() => {
    if (!enableHotkeys || !item || submitting) return;
    const inIgnoredZone = (node: EventTarget | null) => {
      const el = node instanceof Element ? node : node instanceof Node ? node.parentElement : null;
      return Boolean(el?.closest("aside, [data-sidebar], [data-workspace-panel], [inert]"));
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (
        e.repeat ||
        e.defaultPrevented ||
        isNativeImeEvent(e) ||
        hasBlockingOverlay(rootRef.current)
      ) {
        return;
      }
      if (
        rootRef.current?.closest("[inert]") ||
        inIgnoredZone(e.target) ||
        inIgnoredZone(document.activeElement)
      ) {
        return;
      }
      // 排除 AltGr（Windows/Linux 组合输入字符，如 @），避免在 instantSingle 下误提交选项。
      const isAltGr =
        (typeof e.getModifierState === "function" && e.getModifierState("AltGraph")) ||
        (e.ctrlKey && e.altKey);
      if (isAltGr) return;
      const num = parseDigitHotkey(e);
      if (num === null) return;
      const option = item.options[num - 1];
      if (!option || !hasValidLabel(option.label)) return;
      const target = e.target;
      const inEditable = isEditableTarget(target);
      const insideCard =
        target instanceof Node && rootRef.current ? rootRef.current.contains(target) : false;
      // 焦点在卡片外输入舱时绝不劫持数字键；焦点在卡片内自定义输入框时需配合 Alt/Ctrl。
      if (inEditable) {
        if (!insideCard || (!e.altKey && !e.ctrlKey) || e.metaKey) return;
      } else if (e.metaKey || e.ctrlKey || e.altKey) {
        return;
      }
      e.preventDefault();
      selectOption(item, currentItemKey, option.id, inEditable);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [enableHotkeys, item, currentItemKey, submitting, selectOption]);

  if (!item) return null;
  const sel = readPickedIds(draft.picked, currentItemKey);
  const hintPrefix = customFocused ? altKeyLabel : "";

  const handleTabKeyDown = (e: React.KeyboardEvent<HTMLButtonElement>, idx: number) => {
    if (submitting) return;
    let next: number | null = null;
    if (e.key === "ArrowRight") next = (idx + 1) % total;
    else if (e.key === "ArrowLeft") next = (idx - 1 + total) % total;
    else if (e.key === "Home") next = 0;
    else if (e.key === "End") next = total - 1;
    if (next === null) return;
    e.preventDefault();
    goStep(next);
    tabRefs.current[next]?.focus({ preventScroll: true });
  };

  return (
    <div ref={rootRef} className={styles.wrap} data-question-stepper="true">
      {total > 1 ? (
        <div className={styles.stepperHead}>
          <span className={styles.counter} aria-live="polite">
            {safeStep + 1} / {total}
          </span>
          <div className={styles.dots} role="tablist" aria-label="问题进度">
            {items.map((it, idx) => {
              const answered = buildItemAnswer(it, draft, itemKeys[idx]!).length > 0;
              const cls = [
                styles.dot,
                idx === safeStep ? styles.dotActive : "",
                answered ? styles.dotDone : "",
              ]
                .filter(Boolean)
                .join(" ");
              return (
                <button
                  key={itemKeys[idx]}
                  ref={(el) => {
                    tabRefs.current[idx] = el;
                  }}
                  id={`${baseId}-tab-${idx}`}
                  type="button"
                  role="tab"
                  disabled={submitting}
                  tabIndex={idx === safeStep ? 0 : -1}
                  aria-selected={idx === safeStep}
                  aria-controls={panelId}
                  aria-label={`第 ${idx + 1} 题`}
                  className={cls}
                  onClick={() => goStep(idx)}
                  onKeyDown={(e) => handleTabKeyDown(e, idx)}
                />
              );
            })}
          </div>
        </div>
      ) : null}

      <div
        id={total > 1 ? panelId : undefined}
        role={total > 1 ? "tabpanel" : undefined}
        aria-labelledby={total > 1 ? `${baseId}-tab-${safeStep}` : undefined}
        className={styles.panel}
      >
        <div className={styles.question}>
          {item.prompt}
          {item.multi_select ? <span className={styles.multiTag}>多选</span> : null}
        </div>

        {item.options.length > 0 ? (
          <div className={styles.options}>
            {item.options.map((o, idx) => {
              const on = sel.includes(o.id);
              const hotkey = enableHotkeys && idx < 9 ? `${hintPrefix}${idx + 1}` : null;
              return (
                <button
                  key={o.id}
                  type="button"
                  disabled={submitting || !hasValidLabel(o.label)}
                  aria-label={o.label}
                  aria-pressed={instantSingle ? undefined : on}
                  className={
                    !instantSingle && on ? `${styles.option} ${styles.optionOn}` : styles.option
                  }
                  onClick={() => selectOption(item, currentItemKey, o.id)}
                >
                  {instantSingle ? null : (
                    <span className={item.multi_select ? styles.optCheck : styles.optRadio}>
                      {on ? <Icon name="check" size={11} /> : null}
                    </span>
                  )}
                  <span className={styles.optLabel}>{o.label}</span>
                  {hotkey ? (
                    <kbd className={styles.kbd} aria-hidden="true">
                      {hotkey}
                    </kbd>
                  ) : null}
                </button>
              );
            })}
          </div>
        ) : null}

        {instantSingle ? (
          <div className={styles.customRow}>
            <input
              className={styles.input}
              value={singleDraftText}
              disabled={submitting}
              placeholder="其他回答"
              onFocus={() => {
                clearAdvanceTimer();
                setCustomFocused(true);
              }}
              onBlur={() => setCustomFocused(false)}
              onChange={(e) => onDraftChange({ singleDraft: e.target.value })}
              onCompositionStart={ime.onCompositionStart}
              onCompositionEnd={ime.onCompositionEnd}
              onKeyDown={(e) => {
                if (ime.shouldIgnoreKeyDown(e)) return;
                if (isPlainEnter(e)) {
                  e.preventDefault();
                  submitSingle();
                }
              }}
            />
            <Button
              size="sm"
              disabled={submitting || !singleDraftText.trim()}
              onClick={submitSingle}
            >
              回答
            </Button>
          </div>
        ) : (
          <input
            className={styles.input}
            value={readCustomText(draft.customs, currentItemKey)}
            disabled={submitting}
            placeholder="补充说明"
            onFocus={() => {
              clearAdvanceTimer();
              setCustomFocused(true);
            }}
            onBlur={() => setCustomFocused(false)}
            onChange={(e) => {
              clearAdvanceTimer();
              const baseCustoms =
                draft.customs && typeof draft.customs === "object" ? draft.customs : {};
              onDraftChange({ customs: { ...baseCustoms, [currentItemKey]: e.target.value } });
            }}
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={(e) => {
              if (ime.shouldIgnoreKeyDown(e)) return;
              if (isPlainEnter(e) && isLast && hasAnyAnswer) {
                e.preventDefault();
                submitAll();
              }
            }}
          />
        )}
      </div>

      {instantSingle ? null : (
        <div className={styles.footer}>
          {total > 1 ? (
            <Button
              size="sm"
              disabled={submitting || safeStep === 0}
              onClick={() => goStep(safeStep - 1)}
            >
              上一题
            </Button>
          ) : null}
          <span className={styles.spacer} />
          {!isLast ? (
            <Button
              size="sm"
              variant={currentAnswered ? "primary" : undefined}
              disabled={submitting}
              onClick={() => goStep(safeStep + 1)}
            >
              下一题
            </Button>
          ) : (
            <Button
              variant="primary"
              size="sm"
              disabled={submitting || !hasAnyAnswer}
              onClick={submitAll}
            >
              提交回答
            </Button>
          )}
        </div>
      )}
    </div>
  );
}
