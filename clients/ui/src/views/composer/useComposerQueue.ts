// 输入舱排队消息操作 Hook：立即发送、原地编辑、静默删除（不覆盖草稿）与搁置态续队。

import { useCallback, useEffect, useRef } from "react";
import { cancelQueued, sendQueuedNow } from "../../state/actions";
import { resumeQueue, updateQueued } from "../../state/sessionOps";
import type { QueuedMessage } from "../../state/types";

export function useComposerQueue(sid: string) {
  const deletingIdsRef = useRef<Set<string>>(new Set());

  useEffect(() => {
    deletingIdsRef.current.clear();
  }, [sid]);

  const sendQueuedItem = useCallback(
    (item: QueuedMessage) => {
      void sendQueuedNow(sid, item);
    },
    [sid],
  );

  const editQueuedItem = useCallback(
    (queueId: string, text: string) => updateQueued(sid, queueId, text),
    [sid],
  );

  const deleteQueuedItem = useCallback(
    (item: QueuedMessage) => {
      if (deletingIdsRef.current.has(item.id)) return;
      deletingIdsRef.current.add(item.id);
      void cancelQueued(sid, item.id).finally(() => {
        deletingIdsRef.current.delete(item.id);
      });
    },
    [sid],
  );

  const resumeHeldQueue = useCallback(() => resumeQueue(sid), [sid]);

  return { sendQueuedItem, editQueuedItem, deleteQueuedItem, resumeHeldQueue };
}
