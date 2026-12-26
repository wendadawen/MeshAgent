// 统一返回导航栈（显式优先级 + LIFO）：供系统返回键或快捷返回逐级关闭弹层与退回上一视图。

type BackHandler = () => boolean;

export const BACK_PRIORITY = {
  shell: 0,
  view: 1,
  overlay: 2,
  modal: 3,
} as const;

const stack: Array<{ id: number; priority: number; handler: BackHandler }> = [];
let seq = 0;

/** 注册一个返回拦截器，返回注销函数。高优先级优先处理，同优先级后注册优先。 */
export function registerBackHandler(
  handler: BackHandler,
  priority: number = BACK_PRIORITY.view,
): () => void {
  const id = (seq += 1);
  stack.push({ id, priority, handler });
  return () => {
    const idx = stack.findIndex((item) => item.id === id);
    if (idx >= 0) stack.splice(idx, 1);
  };
}

/** 依次询问栈顶高优先级拦截器；若返回 true 表示已消费本次返回，false 表示已处于最顶层。 */
export function dispatchBack(): boolean {
  const ordered = [...stack].sort((a, b) => b.priority - a.priority || b.id - a.id);
  const hasModal = ordered.some((item) => item.priority >= BACK_PRIORITY.modal);
  // 仅当浮层确实位于最顶层（无模态弹窗，或浮层位于模态弹窗内部/其后方 DOM 层）时才优先用 Escape 关闭浮层。
  if (typeof document !== "undefined") {
    const popovers = [...document.querySelectorAll("[data-ss-pop], [data-mesh-popover]")];
    if (popovers.length > 0) {
      let popoverOnTop = !hasModal;
      if (hasModal) {
        const dialogs = [...document.querySelectorAll('[role="dialog"], [aria-modal="true"]')];
        const topDialog = dialogs[dialogs.length - 1];
        popoverOnTop = topDialog
          ? popovers.some(
              (pop) =>
                topDialog.contains(pop) ||
                Boolean(topDialog.compareDocumentPosition(pop) & Node.DOCUMENT_POSITION_FOLLOWING),
            )
          : popovers.some((pop) => pop.contains(document.activeElement));
      }
      if (popoverOnTop) {
        document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
        return true;
      }
    }
  }
  for (const item of ordered) {
    if (item.handler()) return true;
  }
  return false;
}
