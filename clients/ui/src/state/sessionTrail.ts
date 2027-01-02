// 宽屏的会话访问轨迹：像浏览器一样后退、前进。

import { selectSession } from "./actions";
import { sessionById } from "./sessionIndex";
import { useMesh } from "./store";

const MAX_TRAIL = 50;
let trail: string[] = [];
let at = -1;

/** 记下来到的会话；沿轨迹后退前进时到达的就是当前位置，不再追加。 */
export function recordVisit(sessionId: string | null) {
  if (!sessionId || trail[at] === sessionId) return;
  trail = [...trail.slice(0, at + 1), sessionId].slice(-MAX_TRAIL);
  at = trail.length - 1;
}

export function resetTrail() {
  trail = [];
  at = -1;
}

/** 后退（-1）或前进（1）一处，跳过已删除的会话；没有可去的地方返回 false。 */
export function stepTrail(dir: -1 | 1): boolean {
  const s = useMesh.getState();
  // 停在新建页时，后退先回到离开的那个会话。
  let i = dir < 0 && trail[at] !== s.activeId ? at : at + dir;
  for (; i >= 0 && i < trail.length; i += dir) {
    const id = trail[i];
    if (!id || id === s.activeId || !sessionById(s.sessions, id)) continue;
    at = i;
    selectSession(id);
    return true;
  }
  return false;
}
