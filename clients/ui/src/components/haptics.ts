// 触感反馈：只在触屏动作真正生效时轻震一下，没有马达的设备自动无效。

export function tapFeedback() {
  navigator.vibrate?.(10);
}
