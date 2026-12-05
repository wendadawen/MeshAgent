// 主对话视图：空态欢迎页或「单顶栏 + 交错式消息流 + 底部悬浮输入舱」。

import { Button } from "../components/Button";
import { Icon, VENDOR_LABELS, VendorBadge } from "../components/Icon";
import type { MeshController } from "../state/types";
import { ChatToolbar } from "./ChatToolbar";
import { ComposerBar } from "./ComposerBar";
import { MessageStream } from "./MessageStream";
import styles from "./ChatView.module.css";

export function ChatView(props: {
  store: MeshController;
  narrow: boolean;
  sidebarCollapsed: boolean;
  onBackToList: () => void;
  onExpandSidebar: () => void;
  onCreate: () => void;
}) {
  const { store } = props;
  const active = store.active;

  if (!active) {
    return (
      <section className={styles.emptyWrap}>
        {props.sidebarCollapsed ? (
          <div className={styles.emptyTop}>
            <button type="button" className={styles.expandBtn} onClick={props.onExpandSidebar}>
              <Icon name="sidebar" size={16} />
            </button>
          </div>
        ) : null}
        <div className={styles.emptyCard}>
          <div className={styles.emptyTitle}>MeshAgent</div>
          <p className={styles.emptySub}>多端稳控 Hub 上的编程 Agent</p>
          <div className={styles.providerRow}>
            {store.providers.map((item) => (
              <span key={item.kind} className={item.available ? styles.pPill : styles.pPillOff}>
                <VendorBadge kind={item.kind} size="xs" />
                <span>{VENDOR_LABELS[item.kind]}</span>
                <i className={item.available ? styles.pOk : styles.pOff} />
              </span>
            ))}
          </div>
          <Button variant="primary" onClick={props.onCreate}>
            <Icon name="plus" size={15} />
            <span>新建会话</span>
          </Button>
        </div>
      </section>
    );
  }

  const busy = active.status === "running" || active.status === "waiting_approval";
  const providerInfo = store.providers.find((item) => item.kind === active.provider) ?? null;

  return (
    <section className={styles.chat}>
      <ChatToolbar
        store={store}
        narrow={props.narrow}
        sidebarCollapsed={props.sidebarCollapsed}
        onBackToList={props.onBackToList}
        onExpandSidebar={props.onExpandSidebar}
      />
      <MessageStream
        session={active}
        entries={store.timeline}
        onDecide={(approvalId, decision) => void store.decide(approvalId, decision)}
        onAnswer={(questionId, answer) => void store.answerQuestion(questionId, answer)}
        onRetry={(text, images) => void store.send(text, images, false)}
        onCopyNotice={(msg) => store.notify(msg)}
      />
      <ComposerBar
        session={active}
        providerInfo={providerInfo}
        sendKey={store.sendKey}
        draft={store.getDraft(active.id)}
        onDraftChange={(next) => store.setDraft(active.id, next)}
        queue={store.queue}
        slash={store.slash}
        busy={busy}
        onSend={(text, images, steer) => void store.send(text, images, steer)}
        onCancel={(queueId) => void store.cancelQueued(queueId)}
        onSteerQueued={(item) => {
          void store.cancelQueued(item.id);
          void store.send(item.text, item.images, true);
        }}
        onInterrupt={() => void store.interrupt()}
        onCompact={() => void store.compact()}
        onClear={() => void store.clear()}
        onHelp={() => store.showHelp()}
        onModelChange={(model, effort, fast) => void store.setModel(model, effort, fast)}
        onPermissionChange={(perm) => void store.setPermission(perm)}
      />
    </section>
  );
}
