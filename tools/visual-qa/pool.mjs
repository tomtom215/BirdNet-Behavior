// Bounded async worker pool shared by the visual-QA gate scripts.
//
// Each script drives independent (theme, viewport) browser contexts or routes
// against the read-only screenshot_server fixture; running up to `concurrency`
// workers in parallel saturates a multi-core CI runner without weakening any
// check or changing any settle timing.

export const DEFAULT_CONCURRENCY = Math.max(
  1,
  Number.parseInt(process.env.QA_CONCURRENCY || '4', 10) || 4,
);

/**
 * Run `worker(item, index)` over `items` with at most `concurrency` active
 * tasks at a time. Preserves deterministic completion of all items and
 * propagates the first unexpected error.
 */
export async function runPool(items, concurrency, worker) {
  const limit = Math.max(1, Math.min(concurrency, items.length || 1));
  let next = 0;
  const run = async () => {
    while (true) {
      const idx = next++;
      if (idx >= items.length) return;
      await worker(items[idx], idx);
    }
  };
  await Promise.all(Array.from({ length: limit }, run));
}
