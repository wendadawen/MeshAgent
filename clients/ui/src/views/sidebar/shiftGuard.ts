// 侧栏列表重排防误点位移锁：后台事件触发行换位或纵向跳动时，500ms 内抑制误击。

export const SHIFT_GUARD_MS = 500;
const DEFAULT_MIN_SHIFT_PX = 12;

interface ShiftGuardEntry {
  id: string;
  top: number;
}

/** 采集滚动容器内各会话行相对内容顶部的纵向坐标，剔除用户正常滚动造成的视口偏移。 */
export function collectShiftGuardEntries(container: HTMLElement): ShiftGuardEntry[] {
  const containerTop = container.getBoundingClientRect().top;
  const scrollTop = container.scrollTop;
  const nodes = container.querySelectorAll<HTMLElement>("[data-session-id]");
  const entries: ShiftGuardEntry[] = [];
  for (const el of nodes) {
    const id = el.dataset.sessionId;
    if (!id) continue;
    entries.push({
      id,
      top: el.getBoundingClientRect().top - containerTop + scrollTop,
    });
  }
  return entries;
}

interface SidebarShiftGuardOptions {
  lockMs?: number;
  minShiftPx?: number;
  now?: () => number;
}

interface SidebarShiftGuard {
  /** 记录最新渲染的可见行顺序与纵向偏移；非用户触发且发生位移的行锁定 500ms。 */
  record: (entries: readonly ShiftGuardEntry[], userInitiated?: boolean) => void;
  /** 判断指定行当前是否处于位移防误点锁定期内。 */
  isLocked: (id: string) => boolean;
  /** 仅拦截真实指针误击（detail !== 0），放行键盘 Enter/Space 主动激活。 */
  shouldBlockClick: (id: string, detail?: number) => boolean;
  /** 立刻解除所有锁定（用于用户主动切换筛选、折叠分组或切 Hub）。 */
  clearLocks: () => void;
  /** 清空快照与锁定。 */
  reset: () => void;
}

export function createSidebarShiftGuard(options: SidebarShiftGuardOptions = {}): SidebarShiftGuard {
  const lockMs = options.lockMs ?? SHIFT_GUARD_MS;
  const minShiftPx = options.minShiftPx ?? DEFAULT_MIN_SHIFT_PX;
  const now = options.now ?? (() => Date.now());

  let prev = new Map<string, { index: number; top: number }>();
  const lockedUntil = new Map<string, number>();

  const prune = (ts: number) => {
    for (const [id, until] of lockedUntil) {
      if (ts >= until) lockedUntil.delete(id);
    }
  };

  return {
    record(entries, userInitiated = false) {
      const ts = now();
      prune(ts);
      const next = new Map<string, { index: number; top: number }>();
      for (let i = 0; i < entries.length; i += 1) {
        const entry = entries[i]!;
        next.set(entry.id, { index: i, top: entry.top });
      }
      if (userInitiated) {
        lockedUntil.clear();
        prev = next;
        return;
      }
      for (const [id, cur] of next) {
        const old = prev.get(id);
        if (!old) continue;
        const shiftedPx = cur.top !== old.top && Math.abs(cur.top - old.top) >= minShiftPx;
        const shiftedIndex = cur.index !== old.index;
        if (shiftedPx || shiftedIndex) {
          lockedUntil.set(id, ts + lockMs);
        }
      }
      prev = next;
    },
    isLocked(id) {
      const until = lockedUntil.get(id);
      if (until === undefined) return false;
      if (now() >= until) {
        lockedUntil.delete(id);
        return false;
      }
      return true;
    },
    shouldBlockClick(id, detail = 1) {
      if (detail === 0) return false;
      const until = lockedUntil.get(id);
      if (until === undefined) return false;
      if (now() >= until) {
        lockedUntil.delete(id);
        return false;
      }
      return true;
    },
    clearLocks() {
      lockedUntil.clear();
    },
    reset() {
      prev = new Map();
      lockedUntil.clear();
    },
  };
}
