// 输入舱排队消息操作 Hook：立即发送与安全撤回回填（隔离跨会话/跨 Hub 竞态）。

import { useCallback, useEffect, useRef, type RefObject } from "react";
import { cancelQueued, sendQueuedNow } from "../../state/actions";
import { currentHubEpoch, currentHubGen, isHubEpoch, isHubGen } from "../../state/connection";
import { useMesh } from "../../state/store";
import type { QueuedMessage } from "../../state/types";
import { prependDraftForHub } from "../../state/ui";
import { MAX_IMAGES } from "./composerImages";

export function useComposerQueue(opts: {
  sid: string;
  hubId: string | null;
  inputRef: RefObject<HTMLTextAreaElement | null>;
  textRef: RefObject<string>;
  flushText: (sid?: string, text?: string, expectedHub?: string | null) => void;
}) {
  const { sid, hubId, inputRef, textRef, flushText } = opts;
  const recallingIdsRef = useRef<Set<string>>(new Set());
  const activeScopeRef = useRef({ sid, hubId });
  activeScopeRef.current = { sid, hubId };

  useEffect(() => {
    recallingIdsRef.current.clear();
  }, [sid]);

  const sendQueuedItem = useCallback(
    (item: QueuedMessage) => {
      void sendQueuedNow(sid, item);
    },
    [sid],
  );

  const onQueueRemove = useCallback(
    (item: QueuedMessage) => {
      if (recallingIdsRef.current.has(item.id)) return;
      recallingIdsRef.current.add(item.id);
      const epoch = currentHubEpoch();
      const targetHubId = useMesh.getState().hubId;
      const gen = currentHubGen(targetHubId);
      void (async () => {
        try {
          const recalled = await cancelQueued(sid, item.id);
          if (!recalled || !isHubGen(targetHubId, gen)) return;
          const source = recalled === true ? item : recalled;
          const images = source.images.filter((img) => img.data_base64.trim().length > 0);
          if (activeScopeRef.current.sid === sid && activeScopeRef.current.hubId === targetHubId) {
            flushText(sid, inputRef.current?.value ?? textRef.current, targetHubId);
          }
          prependDraftForHub(targetHubId, sid, { text: source.text, images }, MAX_IMAGES);
          if (isHubEpoch(epoch)) inputRef.current?.focus({ preventScroll: true });
        } finally {
          recallingIdsRef.current.delete(item.id);
        }
      })();
    },
    [sid, flushText, inputRef, textRef],
  );

  return { sendQueuedItem, onQueueRemove };
}
