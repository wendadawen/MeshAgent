// 统一返回导航栈（LIFO）：供系统返回键或快捷返回逐级关闭弹层与退回上一视图。

type BackHandler = () => boolean;

const stack: Array<{ id: number; handler: BackHandler }> = [];
let seq = 0;

/** 注册一个返回拦截器，返回注销函数。后注册的优先处理（如弹层优先于子页）。 */
export function registerBackHandler(handler: BackHandler): () => void {
  const id = (seq += 1);
  stack.push({ id, handler });
  return () => {
    const idx = stack.findIndex((item) => item.id === id);
    if (idx >= 0) stack.splice(idx, 1);
  };
}

/** 依次询问栈顶拦截器；若返回 true 表示已消费本次返回，false 表示已处于最顶层。 */
export function dispatchBack(): boolean {
  // 下拉选择器与弹出浮层位于弹窗之上，系统返回优先关闭它们，不能穿透到底层页面或弹窗。
  if (
    typeof document !== "undefined" &&
    document.querySelector("[data-ss-pop], [data-mesh-popover]")
  ) {
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    return true;
  }
  for (let i = stack.length - 1; i >= 0; i -= 1) {
    if (stack[i]?.handler()) return true;
  }
  return false;
}
