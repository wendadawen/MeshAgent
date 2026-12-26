// 无头 Chrome 弹窗/<select>/文件选择代理与 AI 光标波纹状态钩子（FIFO 队列防并发覆盖）。

import { type RefObject, useCallback, useEffect, useRef, useState } from "react";
import type { EventEnvelope } from "../../protocol";
import { reportError } from "../../state/errors";
import { handleCdpDialog, selectCdpOption, setCdpFileInput } from "../../state/workspace";
import type { AiCursorPulse } from "./webFrameDecoder";
import type { ActiveWebDialog, ActiveWebFileChooser, ActiveWebSelect } from "./WebOverlayDialogs";

export function useWebOverlays(opts: {
  sessionId: string;
  rootOwnerId: string;
  connected: boolean;
  hubId: string | null;
  attachedTabRef: RefObject<string | null>;
  pendingTabIdRef?: RefObject<string | null>;
  targetId: string | null;
  agentPointerSinkRef: RefObject<((pulse: AiCursorPulse) => void) | null>;
}) {
  const {
    sessionId,
    rootOwnerId,
    connected,
    hubId,
    attachedTabRef,
    pendingTabIdRef,
    targetId,
    agentPointerSinkRef,
  } = opts;
  const [dialogQueue, setDialogQueue] = useState<ActiveWebDialog[]>([]);
  const [selectQueue, setSelectQueue] = useState<ActiveWebSelect[]>([]);
  const [fileChooserQueue, setFileChooserQueue] = useState<ActiveWebFileChooser[]>([]);
  const [busy, setBusy] = useState(false);

  const dialog = dialogQueue[0] ?? null;
  const selectMenu = selectQueue[0] ?? null;
  const fileChooser = fileChooserQueue[0] ?? null;

  const mountedRef = useRef(true);
  const overlayGenRef = useRef(0);
  const busyRef = useRef(false);
  const dialogRef = useRef(dialog);
  dialogRef.current = dialog;
  const selectMenuRef = useRef(selectMenu);
  selectMenuRef.current = selectMenu;
  const fileChooserRef = useRef(fileChooser);
  fileChooserRef.current = fileChooser;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      overlayGenRef.current += 1;
    };
  }, []);

  const resetOverlays = useCallback(() => {
    overlayGenRef.current += 1;
    busyRef.current = false;
    setBusy(false);
    setDialogQueue([]);
    setSelectQueue([]);
    setFileChooserQueue([]);
  }, []);

  useEffect(() => {
    if (!hubId || !connected) resetOverlays();
  }, [hubId, connected, resetOverlays]);

  const handleOverlayEvent = useCallback(
    (env: EventEnvelope): boolean => {
      const ev = env.event;
      if (ev.type === "web_agent_pointer") {
        // 严格要求会话与目标 ID 双双命中，防止缺字段事件跨会话/跨标签串台绘制波纹。
        const sameSession =
          Boolean(env.session_id) &&
          (env.session_id === rootOwnerId || env.session_id === sessionId);
        const sameTarget = Boolean(targetId) && Boolean(ev.target_id) && ev.target_id === targetId;
        if (sameSession && sameTarget) {
          agentPointerSinkRef.current?.({
            x: ev.x,
            y: ev.y,
            action: ev.action,
            startedAt: performance.now(),
          });
        }
        return true;
      }
      const curTab = attachedTabRef.current || pendingTabIdRef?.current || null;
      const matchesTab = (tabId: string) =>
        Boolean(tabId) &&
        (tabId === curTab ||
          tabId === attachedTabRef.current ||
          tabId === pendingTabIdRef?.current);
      if (ev.type === "web_dialog_opening") {
        if (matchesTab(ev.tab_id)) {
          setDialogQueue((prev) => [
            ...prev,
            {
              tabId: ev.tab_id,
              dialogType: ev.dialog_type,
              message: ev.message,
              defaultPrompt: ev.default_prompt ?? "",
            },
          ]);
        }
        return true;
      }
      if (ev.type === "web_select_menu") {
        if (matchesTab(ev.tab_id)) {
          setSelectQueue((prev) => [
            ...prev,
            {
              tabId: ev.tab_id,
              selectorId: ev.selector_id,
              multiple: ev.multiple,
              options: ev.options,
            },
          ]);
        }
        return true;
      }
      if (ev.type === "web_file_chooser") {
        if (matchesTab(ev.tab_id)) {
          setFileChooserQueue((prev) => [
            ...prev,
            {
              tabId: ev.tab_id,
              backendNodeId: ev.backend_node_id,
              mode: ev.mode,
              accept: ev.accept,
            },
          ]);
        }
        return true;
      }
      return false;
    },
    [rootOwnerId, sessionId, targetId, attachedTabRef, pendingTabIdRef, agentPointerSinkRef],
  );

  // 浮层 RPC 失败时保留浮层与用户输入状态不闪关，待后端成功响应后再收起队头。
  const runOverlayRpc = useCallback(async (task: () => Promise<void>, onSuccess: () => void) => {
    if (busyRef.current) return;
    const gen = overlayGenRef.current;
    busyRef.current = true;
    setBusy(true);
    try {
      await task();
      if (mountedRef.current && overlayGenRef.current === gen) onSuccess();
    } catch (err) {
      if (mountedRef.current && overlayGenRef.current === gen) reportError(err);
    } finally {
      if (overlayGenRef.current === gen) busyRef.current = false;
      if (mountedRef.current && overlayGenRef.current === gen) setBusy(false);
    }
  }, []);

  const respondDialog = useCallback(
    (accept: boolean, promptText?: string) => {
      const cur = dialogRef.current;
      if (!cur) return;
      void runOverlayRpc(
        () => handleCdpDialog(cur.tabId, accept, promptText),
        () => setDialogQueue((prev) => prev.filter((item) => item !== cur)),
      );
    },
    [runOverlayRpc],
  );

  const submitSelect = useCallback(
    (indices: number[]) => {
      const cur = selectMenuRef.current;
      if (!cur) return;
      void runOverlayRpc(
        () => selectCdpOption(cur.tabId, cur.selectorId, indices),
        () => setSelectQueue((prev) => prev.filter((item) => item !== cur)),
      );
    },
    [runOverlayRpc],
  );

  const submitFiles = useCallback(
    (paths: string[]) => {
      const cur = fileChooserRef.current;
      if (!cur) return;
      void runOverlayRpc(
        () => setCdpFileInput(cur.tabId, sessionId, cur.backendNodeId, paths),
        () => setFileChooserQueue((prev) => prev.filter((item) => item !== cur)),
      );
    },
    [runOverlayRpc, sessionId],
  );

  const closeSelect = useCallback(() => {
    if (busyRef.current) return;
    const cur = selectMenuRef.current;
    if (!cur) return;
    setSelectQueue((prev) => prev.filter((item) => item !== cur));
  }, []);

  const cancelFiles = useCallback(() => {
    if (busyRef.current) return;
    const cur = fileChooserRef.current;
    if (!cur) return;
    setFileChooserQueue((prev) => prev.filter((item) => item !== cur));
  }, []);

  return {
    dialog,
    selectMenu,
    fileChooser,
    busy,
    resetOverlays,
    handleOverlayEvent,
    respondDialog,
    submitSelect,
    closeSelect,
    submitFiles,
    cancelFiles,
  };
}
