// 统一返回导航栈（显式优先级 + LIFO）：供系统返回键或快捷返回逐级关闭弹层与退回上一视图。

type BackHandler = () => boolean;

export const BACK_PRIORITY = {
  shell: 0,
  view: 1,
  overlay: 2,
  modal: 3,
  lightbox: 4,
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

/** 返回时是否先在当前页内退一层（文件预览、差异、设置子页、搜索栏等），而不是切页。 */
export const hasInnerBack = () => stack.some((item) => item.priority > BACK_PRIORITY.shell);

/** 只退当前页内的一层，不关浮层也不切页。 */
export function dispatchViewBack(): boolean {
  return stack
    .filter((item) => item.priority === BACK_PRIORITY.view)
    .sort((a, b) => b.id - a.id)
    .some((item) => item.handler());
}

function isPopoverAboveDialog(pop: Element, topDialog: Element): boolean {
  // 兼容 mobileSheet 等外层挂载 data-mesh-popover 包裹 role="dialog" 的结构（V50-337），以及弹窗内嵌浮层。
  if (topDialog.contains(pop) || pop.contains(topDialog)) return true;
  // 同容器兄弟节点按 DOM 顺序判定层叠；跨容器（如 body Portal vs #root 弹窗）避免被 DOCUMENT_POSITION_FOLLOWING 误判。
  if (topDialog.parentElement && topDialog.parentElement === pop.parentElement) {
    return Boolean(topDialog.compareDocumentPosition(pop) & Node.DOCUMENT_POSITION_FOLLOWING);
  }
  return false;
}

/** 依次询问栈顶高优先级拦截器；若返回 true 表示已消费本次返回，false 表示已处于最顶层。 */
export function dispatchBack(): boolean {
  const ordered = [...stack].sort((a, b) => b.priority - a.priority || b.id - a.id);
  const hasModal = ordered.some((item) => item.priority >= BACK_PRIORITY.modal);
  // 仅当浮层确实位于最顶层且 Escape 真正被消费或关闭浮层时才拦截返回，杜绝死锁与穿透。
  if (typeof document !== "undefined") {
    const popovers = [...document.querySelectorAll("[data-ss-pop], [data-mesh-popover]")];
    if (popovers.length > 0) {
      let popoverOnTop = !hasModal;
      if (hasModal) {
        const dialogs = [...document.querySelectorAll('[role="dialog"], [aria-modal="true"]')];
        const topDialog = dialogs[dialogs.length - 1];
        if (topDialog) {
          popoverOnTop = popovers.some((pop) => isPopoverAboveDialog(pop, topDialog));
        } else {
          // 存在未激活 modal 处理器且触摸端失焦无 dialog DOM 时，不应跳过可见浮层直退视图。
          popoverOnTop = true;
        }
      }
      if (popoverOnTop) {
        const beforeCount = popovers.length;
        const ev = new KeyboardEvent("keydown", {
          key: "Escape",
          bubbles: true,
          cancelable: true,
        });
        document.dispatchEvent(ev);
        const afterPopovers = document.querySelectorAll("[data-ss-pop], [data-mesh-popover]");
        const closedAny =
          afterPopovers.length < beforeCount || popovers.some((pop) => !pop.isConnected);
        if (ev.defaultPrevented || closedAny) return true;
      }
    }
  }
  for (const item of ordered) {
    if (item.handler()) return true;
  }
  return false;
}
