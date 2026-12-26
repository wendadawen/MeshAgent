// 输入舱底部工具栏：图片选取、模型选择弹层、权限模式切换与右侧停止/发送动作区。

import type { ChangeEvent, RefObject } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { modelLabel } from "../../lib/format";
import type { SendKey } from "../../state/prefs";
import type { ModelInfo, PermissionMode, Session } from "../../state/types";
import { ComposerActions } from "./ComposerActions";
import { type AgentSelection, ModelMenu } from "./ModelMenu";
import styles from "./Composer.module.css";

export function ComposerToolbar(props: {
  session: AgentSelection &
    Pick<Session, "id" | "permission"> & { agent_models?: Session["agent_models"] };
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
            />
          ) : null}
        </div>
        <button
          type="button"
          disabled={props.permDisabled}
          className={
            session.permission === "ask"
              ? `${styles.chip} ${styles.perm} ${styles.chipAsk}`
              : `${styles.chip} ${styles.perm}`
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
