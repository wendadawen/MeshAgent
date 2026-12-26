// 无头 Chrome 交互盲区代理浮层：单浮层队列依次呈现 JS 弹窗（alert/confirm/prompt）、文件选择器与 <select> 下拉菜单。

import { type KeyboardEvent, useEffect, useRef, useState } from "react";
import { Button } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { registerEscapeHandler, useFocusTrap } from "../../components/overlays";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import type { WebDialogKind, WebFileChooserMode, WebSelectOption } from "../../protocol";
import styles from "./WebOverlayDialogs.module.css";
import chrome from "./workspaceChrome.module.css";

export interface ActiveWebDialog {
  tabId: string;
  dialogType: WebDialogKind;
  message: string;
  defaultPrompt: string;
}

export interface ActiveWebSelect {
  tabId: string;
  selectorId: string;
  multiple: boolean;
  options: WebSelectOption[];
}

export interface ActiveWebFileChooser {
  tabId: string;
  backendNodeId: number;
  mode: WebFileChooserMode;
  accept: string[];
}

interface WebOverlayDialogsProps {
  active?: boolean;
  busy?: boolean;
  dialog: ActiveWebDialog | null;
  selectMenu: ActiveWebSelect | null;
  fileChooser: ActiveWebFileChooser | null;
  onRespondDialog: (accept: boolean, promptText?: string) => void;
  onSubmitSelect: (indices: number[]) => void;
  onCloseSelect: () => void;
  onSubmitFiles: (paths: string[]) => void;
  onCancelFiles: () => void;
}

function parseFilePaths(raw: string, multiple: boolean): string[] {
  const trimmed = raw.trim();
  if (!trimmed) return [];
  if (!multiple) return [trimmed];
  return raw
    .split(",")
    .map((p) => p.trim())
    .filter(Boolean);
}

function isOccludedByLaterModal(el: HTMLElement | null): boolean {
  if (typeof document === "undefined") return false;
  const dialogs = document.querySelectorAll('[role="dialog"][aria-modal="true"]');
  if (dialogs.length === 0) return false;
  if (!el) return true;
  for (const dlg of dialogs) {
    if (dlg === el || dlg.contains(el)) continue;
    if (el.compareDocumentPosition(dlg) & Node.DOCUMENT_POSITION_FOLLOWING) return true;
  }
  return false;
}

const DIALOG_LABELS: Record<WebDialogKind, string> = {
  alert: "页面提示",
  confirm: "页面确认",
  prompt: "页面输入",
  beforeunload: "离开确认",
};

export function WebOverlayDialogs(props: WebOverlayDialogsProps) {
  const {
    active = true,
    busy = false,
    dialog,
    selectMenu,
    fileChooser,
    onRespondDialog,
    onSubmitSelect,
    onCloseSelect,
    onSubmitFiles,
    onCancelFiles,
  } = props;

  const ime = useCompositionGuard();
  const [promptValue, setPromptValue] = useState("");
  const [selectedSet, setSelectedSet] = useState<number[]>([]);
  const [filePathInput, setFilePathInput] = useState("");

  useEffect(() => {
    setPromptValue(dialog?.defaultPrompt ?? "");
  }, [dialog]);

  useEffect(() => {
    setSelectedSet(
      selectMenu ? selectMenu.options.filter((o) => o.selected).map((o) => o.index) : [],
    );
  }, [selectMenu]);

  useEffect(() => {
    setFilePathInput("");
  }, [fileChooser]);

  const busyRef = useRef(busy);
  busyRef.current = busy;
  const overlayRef = useRef<HTMLDivElement | null>(null);
  const handlersRef = useRef({ onRespondDialog, onCancelFiles, onCloseSelect });
  handlersRef.current = { onRespondDialog, onCancelFiles, onCloseSelect };

  const activeKind = dialog ? "dialog" : fileChooser ? "fileChooser" : selectMenu ? "select" : null;
  const dialogType = dialog?.dialogType ?? null;
  useFocusTrap(
    overlayRef,
    Boolean(active && (activeKind === "dialog" || activeKind === "fileChooser")),
  );

  useEffect(() => {
    if (!active || !activeKind) return;
    const isModal = activeKind === "dialog" || activeKind === "fileChooser";
    const dismiss = () => {
      if (isOccludedByLaterModal(overlayRef.current)) return false;
      if (busyRef.current) return true;
      if (activeKind === "dialog") {
        handlersRef.current.onRespondDialog(dialogType === "alert");
        return true;
      }
      if (activeKind === "fileChooser") {
        handlersRef.current.onCancelFiles();
        return true;
      }
      handlersRef.current.onCloseSelect();
      return true;
    };
    // 模态弹窗高于前景普通 Dialog 的返回栈；非模态下拉菜单使用最低 Escape 优先级并检查遮挡。
    const offEscape = registerEscapeHandler(dismiss, isModal ? 2 : 0);
    const offBack = registerBackHandler(
      dismiss,
      isModal ? BACK_PRIORITY.modal : BACK_PRIORITY.overlay,
    );
    return () => {
      offEscape();
      offBack();
    };
  }, [active, activeKind, dialogType]);

  // 单浮层队列（优先级：JS 弹窗 > 文件选择 > 下拉菜单），避免三者同时叠于顶部造成视觉遮挡。
  if (dialog) {
    return (
      <div
        ref={overlayRef}
        tabIndex={-1}
        className={styles.overlayBar}
        role="dialog"
        aria-modal="true"
        aria-label={DIALOG_LABELS[dialog.dialogType]}
      >
        <div className={styles.headerRow}>
          <span className={styles.badge}>{DIALOG_LABELS[dialog.dialogType]}</span>
        </div>
        <div className={styles.message}>{dialog.message || "网页发起了交互确认"}</div>
        {dialog.dialogType === "prompt" ? (
          <input
            type="text"
            className={styles.textField}
            aria-label="弹窗输入内容"
            value={promptValue}
            onChange={(e) => setPromptValue(e.target.value)}
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={(e) => {
              if (busy || ime.shouldIgnoreKeyDown(e)) return;
              if (e.key === "Enter") {
                if (e.repeat) return;
                e.preventDefault();
                onRespondDialog(true, promptValue);
              }
            }}
          />
        ) : null}
        <div className={chrome.actionsEnd}>
          {dialog.dialogType !== "alert" ? (
            <Button
              size="sm"
              variant="ghost"
              disabled={busy}
              onClick={() => onRespondDialog(false)}
            >
              取消
            </Button>
          ) : null}
          <Button
            size="sm"
            variant="primary"
            disabled={busy}
            onClick={() =>
              onRespondDialog(true, dialog.dialogType === "prompt" ? promptValue : undefined)
            }
          >
            确定
          </Button>
        </div>
      </div>
    );
  }

  if (fileChooser) {
    const validFilePaths = parseFilePaths(filePathInput, fileChooser.mode === "multiple");
    return (
      <div
        ref={overlayRef}
        tabIndex={-1}
        className={styles.overlayBar}
        role="dialog"
        aria-modal="true"
        aria-label="文件选择"
      >
        <div className={styles.headerRow}>
          <span className={styles.badge}>
            {fileChooser.mode === "multiple" ? "多文件上传" : "文件上传"}
          </span>
        </div>
        <div className={styles.hint}>
          请输入工作区内的相对路径
          {fileChooser.mode === "multiple" ? "（多个路径用逗号分隔）" : ""}
          {fileChooser.accept.length > 0 ? ` · 类型：${fileChooser.accept.join(", ")}` : ""}
        </div>
        <input
          type="text"
          className={styles.textField}
          aria-label="上传文件路径"
          placeholder="例如 docs/report.pdf"
          value={filePathInput}
          onChange={(e) => setFilePathInput(e.target.value)}
          onCompositionStart={ime.onCompositionStart}
          onCompositionEnd={ime.onCompositionEnd}
          onKeyDown={(e) => {
            if (busy || ime.shouldIgnoreKeyDown(e)) return;
            if (e.key === "Enter" && validFilePaths.length > 0) {
              if (e.repeat) return;
              e.preventDefault();
              onSubmitFiles(validFilePaths);
            }
          }}
        />
        <div className={chrome.actionsEnd}>
          <Button size="sm" variant="ghost" disabled={busy} onClick={onCancelFiles}>
            取消
          </Button>
          <Button
            size="sm"
            variant="primary"
            disabled={busy || validFilePaths.length === 0}
            onClick={() => {
              if (validFilePaths.length > 0) onSubmitFiles(validFilePaths);
            }}
          >
            提交文件
          </Button>
        </div>
      </div>
    );
  }

  if (selectMenu) {
    const moveOptionFocus = (e: KeyboardEvent<HTMLDivElement>) => {
      const { key } = e;
      if (key !== "ArrowDown" && key !== "ArrowUp" && key !== "Home" && key !== "End") return;
      const items = Array.from(
        e.currentTarget.querySelectorAll<HTMLButtonElement>('button[role="option"]:not(:disabled)'),
      );
      if (items.length === 0) return;
      e.preventDefault();
      const curIdx = items.indexOf(document.activeElement as HTMLButtonElement);
      let nextIdx = 0;
      if (key === "ArrowDown") nextIdx = curIdx < 0 ? 0 : (curIdx + 1) % items.length;
      else if (key === "ArrowUp") nextIdx = curIdx <= 0 ? items.length - 1 : curIdx - 1;
      else if (key === "End") nextIdx = items.length - 1;
      items[nextIdx]?.focus();
    };
    return (
      <div ref={overlayRef} className={styles.overlayBar}>
        <div className={styles.headerRow}>
          <span className={styles.badge}>{selectMenu.multiple ? "多选列表" : "下拉菜单"}</span>
          <Button size="sm" variant="ghost" disabled={busy} onClick={onCloseSelect}>
            关闭
          </Button>
        </div>
        <div
          className={styles.optionList}
          role="listbox"
          aria-label="下拉选项"
          aria-multiselectable={selectMenu.multiple ? "true" : undefined}
          onKeyDown={moveOptionFocus}
        >
          {selectMenu.options.map((opt) => {
            const checked = selectedSet.includes(opt.index);
            return (
              <button
                key={opt.index}
                type="button"
                role="option"
                aria-selected={checked}
                disabled={busy || opt.disabled}
                className={`${styles.optionBtn} ${checked ? styles.optionBtnSelected : ""}`}
                onClick={() => {
                  if (busy) return;
                  if (!selectMenu.multiple) {
                    onSubmitSelect([opt.index]);
                    return;
                  }
                  setSelectedSet((prev) =>
                    prev.includes(opt.index)
                      ? prev.filter((i) => i !== opt.index)
                      : [...prev, opt.index],
                  );
                }}
              >
                <span>{opt.label}</span>
                {checked ? <span>✓</span> : null}
              </button>
            );
          })}
        </div>
        {selectMenu.multiple ? (
          <div className={chrome.actionsEnd}>
            <Button
              size="sm"
              variant="primary"
              disabled={busy}
              onClick={() => onSubmitSelect(selectedSet)}
            >
              应用选择
            </Button>
          </div>
        ) : null}
      </div>
    );
  }

  return null;
}
