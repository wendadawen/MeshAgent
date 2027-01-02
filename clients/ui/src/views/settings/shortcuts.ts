// 快捷键一览的内容。按键处理在 useShellShortcuts、ChatView 与输入框里。

/** `[动作, Mac 按键, 其他平台按键]`；没有对应按键的平台留空，不显示。 */
export const SHORTCUTS: readonly (readonly [string, string, string])[] = [
  ["切换会话", "⌘K", "Ctrl+K"],
  ["回到上一个会话", "⌃Tab", "Ctrl+Tab"],
  ["下一个待处理", "⇧⌘J", "Ctrl+Shift+J"],
  ["后退 / 前进", "⌘[  ⌘]", "Ctrl+[  Ctrl+]"],
  ["新建会话", "⌘N", "Ctrl+N"],
  ["打开文件", "⌘P", "Ctrl+P"],
  ["搜索当前会话", "⌘F", "Ctrl+F"],
  ["调出上一条消息", "↑", "↑"],
  ["停止", "Esc", "Esc"],
  ["收起侧栏", "⌘B", "Ctrl+B"],
  ["最大化工作区", "⌥⌘E", "Ctrl+Alt+E"],
  ["设置", "⌘,", "Ctrl+,"],
];
