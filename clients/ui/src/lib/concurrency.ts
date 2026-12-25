// 零状态有界并发执行器：防止多会话/多目录批量 RPC 一次性打满服务端单连接并发上限。

/** 批量只读/归档扇出 RPC 的默认最大并发数，远低于服务端单连接并发限额。 */
export const RPC_FANOUT_CONCURRENCY = 6;

/** 按最大并发度依次消费任务，单任务失败不打断其余任务，整体承诺始终结束。 */
export function runWithConcurrency<T>(
  items: readonly T[],
  limit: number,
  worker: (item: T) => Promise<void>,
  shouldContinue: () => boolean = () => true,
): Promise<void> {
  if (items.length === 0) return Promise.resolve();
  let cursor = 0;
  const count = Math.min(Math.max(1, limit), items.length);
  const loop = async () => {
    while (cursor < items.length && shouldContinue()) {
      const item = items[cursor++]!;
      try {
        await worker(item);
      } catch {
        // 调用方负责记录或上报错误；此处仅防未捕获异常提前终止其余任务。
      }
    }
  };
  return Promise.all(Array.from({ length: count }, () => loop())).then(() => undefined);
}
