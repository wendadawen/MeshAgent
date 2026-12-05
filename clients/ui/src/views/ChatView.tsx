// 主对话：操作条、消息流与底部输入。

import type { MeshController } from "../state/types";
import { ChatToolbar } from "./ChatToolbar";
import { ComposerBar } from "./ComposerBar";
import { MessageStream } from "./MessageStream";
import styles from "./ChatView.module.css";

export function ChatView(props: { store: MeshController }) {
  const { store } = props;
  if (!store.active) {
    return <section className={styles.empty}>选择或新建会话</section>;
  }
  const busy = store.active.status === "running" || store.active.status === "waiting_approval";
  return (
    <section className={styles.chat}>
      <ChatToolbar store={store} />
      <MessageStream entries={store.timeline} onDecide={(approvalId, decision) => void store.decide(approvalId, decision)} />
      <ComposerBar
        queue={store.queue}
        slash={store.slash}
        busy={busy}
        onSend={(text, steer) => void store.send(text, steer)}
        onCancel={(queueId) => void store.cancelQueued(queueId)}
        onInterrupt={() => void store.interrupt()}
      />
    </section>
  );
}
