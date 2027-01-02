// 展开与收起共用一个冒泡事件：由所在的对话滚动容器决定怎么把内容露出来。

export const CHAT_TOGGLE_EVENT = "mesh:chat-toggle";

export interface ChatToggleDetail {
  trigger: HTMLElement;
  container: HTMLElement;
}

/** 在改变展开状态之前调用；container 是会变高或变矮的那一块。 */
export function notifyChatToggle(trigger: EventTarget | null, container?: HTMLElement | null) {
  if (!(trigger instanceof HTMLElement)) return;
  trigger.dispatchEvent(
    new CustomEvent<ChatToggleDetail>(CHAT_TOGGLE_EVENT, {
      bubbles: true,
      detail: { trigger, container: container ?? trigger },
    }),
  );
}
