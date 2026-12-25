// 侧栏列表重排防误点位移锁：后台重排或光标下插行时锁定 500ms，虚拟滚动平移不误锁可见行。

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
  /** 记录最新渲染的可见行顺序与纵向偏移；非用户触发且发生位移或光标下插行时锁定 500ms。 */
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

function hasRealLayoutCoords(
  prev: ReadonlyMap<string, { index: number; top: number }>,
  entries: readonly ShiftGuardEntry[],
): boolean {
  let first: number | null = null;
  for (const { top } of prev.values()) {
    if (top !== 0) return true;
    if (first === null) first = top;
    else if (top !== first) return true;
  }
  for (const entry of entries) {
    if (entry.top !== 0) return true;
    if (first === null) first = entry.top;
    else if (entry.top !== first) return true;
  }
  return false;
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

  const checkLocked = (id: string): boolean => {
    const until = lockedUntil.get(id);
    if (until === undefined) return false;
    if (now() >= until) {
      lockedUntil.delete(id);
      return false;
    }
    return true;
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
      if (userInitiated || prev.size === 0) {
        if (userInitiated) lockedUntil.clear();
        prev = next;
        return;
      }

      const realCoords = hasRealLayoutCoords(prev, entries);
      // 仅检查仍在窗口内的存活条目之间是否发生相对次序倒置，虚拟滚动整体平移切片不会误判换位。
      const surviving: Array<{ id: string; oldIdx: number }> = [];
      for (const entry of entries) {
        const old = prev.get(entry.id);
        if (old) surviving.push({ id: entry.id, oldIdx: old.index });
      }
      const orderInverted = new Set<string>();
      let maxOldSeen = -1;
      for (const item of surviving) {
        if (item.oldIdx < maxOldSeen) orderInverted.add(item.id);
        else maxOldSeen = item.oldIdx;
      }
      let minOldSeen = Number.POSITIVE_INFINITY;
      for (let i = surviving.length - 1; i >= 0; i -= 1) {
        const item = surviving[i]!;
        if (item.oldIdx > minOldSeen) orderInverted.add(item.id);
        else minOldSeen = item.oldIdx;
      }

      let anyExistingShifted = false;
      const prevTops: number[] = [];
      let minPrevTop = Number.POSITIVE_INFINITY;
      let maxPrevTop = Number.NEGATIVE_INFINITY;
      for (const { top } of prev.values()) {
        prevTops.push(top);
        if (top < minPrevTop) minPrevTop = top;
        if (top > maxPrevTop) maxPrevTop = top;
      }

      for (const [id, cur] of next) {
        const old = prev.get(id);
        if (!old) continue;
        const shiftedPx =
          realCoords && cur.top !== old.top && Math.abs(cur.top - old.top) >= minShiftPx;
        if (shiftedPx || orderInverted.has(id)) {
          lockedUntil.set(id, ts + lockMs);
          anyExistingShifted = true;
        }
      }

      // 锁定落入旧行坐标或挤压旧行的新插行，防止后台插入光标下方立即被误击；虚拟滚动窗外新挂载行不误锁。
      for (const [id, cur] of next) {
        if (prev.has(id)) continue;
        if (realCoords) {
          const overlapsOldSpot = prevTops.some((t) => Math.abs(cur.top - t) < minShiftPx);
          const insideShiftedSpan =
            anyExistingShifted &&
            cur.top >= minPrevTop - minShiftPx &&
            cur.top <= maxPrevTop + minShiftPx;
          if (overlapsOldSpot || insideShiftedSpan) {
            lockedUntil.set(id, ts + lockMs);
          }
        } else if (cur.index < prev.size) {
          lockedUntil.set(id, ts + lockMs);
        }
      }

      prev = next;
    },
    isLocked(id) {
      return checkLocked(id);
    },
    shouldBlockClick(id, detail = 1) {
      if (detail === 0) return false;
      return checkLocked(id);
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
