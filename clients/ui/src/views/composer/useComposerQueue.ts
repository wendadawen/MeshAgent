// 输入舱排队消息操作 Hook：接入 useKeyedLock 按 item.id 互斥锁住编辑、提权与删除，并支持搁置态续队。

import { useCallback } from "react";
import { useKeyedLock } from "../../components/asyncHooks";
import { cancelQueued, sendQueuedNow } from "../../state/actions";
import { reportError } from "../../state/errors";
import { resumeQueue, updateQueued } from "../../state/sessionOps";
import type { QueuedMessage } from "../../state/types";

export function useComposerQueue(sid: string) {
  const { busyKeys, run } = useKeyedLock(reportError);

  const lockKey = (queueId: string) => `${sid}:${queueId}`;

  const isQueueItemBusy = useCallback(
    (queueId: string) => busyKeys.has(`${sid}:${queueId}`),
    [busyKeys, sid],
  );

  const sendQueuedItem = useCallback(
    (item: QueuedMessage) => {
      run(lockKey(item.id), () => sendQueuedNow(sid, item));
    },
    [sid, run],
  );

  const editQueuedItem = useCallback(
    (queueId: string, text: string): Promise<boolean> =>
      new Promise<boolean>((resolve) => {
        let ran = false;
        run(lockKey(queueId), async () => {
          ran = true;
          try {
            const ok = await updateQueued(sid, queueId, text);
            resolve(ok);
          } catch (err) {
            resolve(false);
            throw err;
          }
        });
        if (!ran) resolve(false);
      }),
    [sid, run],
  );

  const deleteQueuedItem = useCallback(
    (item: QueuedMessage) => {
      run(lockKey(item.id), () => cancelQueued(sid, item.id));
    },
    [sid, run],
  );

  const resumeHeldQueue = useCallback(() => resumeQueue(sid), [sid]);

  return { sendQueuedItem, editQueuedItem, deleteQueuedItem, resumeHeldQueue, isQueueItemBusy };
}
