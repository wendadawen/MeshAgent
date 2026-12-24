// 统一返回导航栈（显式优先级 + LIFO）：供系统返回键或快捷返回逐级关闭弹层与退回上一视图。

export type BackHandler = () => boolean;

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
  // 下拉选择器与弹出浮层位于弹窗之上，系统返回优先关闭它们，不能穿透到底层页面或弹窗。
  if (
    typeof document !== "undefined" &&
    document.querySelector("[data-ss-pop], [data-mesh-popover]")
  ) {
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    return true;
  }
  const ordered = [...stack].sort((a, b) => b.priority - a.priority || b.id - a.id);
  for (const item of ordered) {
    if (item.handler()) return true;
  }
  return false;
}
