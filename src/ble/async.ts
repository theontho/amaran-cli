export const MESH_PIPELINE_WIDTH = 6;

export async function mapBounded<T, R>(
  items: readonly T[],
  concurrency: number,
  fn: (item: T, index: number) => Promise<R>,
  signal?: AbortSignal
): Promise<R[]> {
  if (!items.length) return [];
  const results = new Array<R>(items.length);
  const width = Math.max(1, Math.min(concurrency, items.length));
  let next = 0;
  let failed: unknown;
  let hasFailed = false;
  const worker = async () => {
    while (!hasFailed) {
      if (signal?.aborted) {
        if (!hasFailed) {
          hasFailed = true;
          failed = signal.reason instanceof Error ? signal.reason : new Error(String(signal.reason ?? 'Aborted'));
        }
        return;
      }
      const index = next++;
      if (index >= items.length) return;
      try {
        results[index] = await fn(items[index], index);
      } catch (error) {
        if (!hasFailed) {
          hasFailed = true;
          failed = error;
        }
        return;
      }
    }
  };
  await Promise.all(Array.from({ length: width }, () => worker()));
  if (hasFailed) throw failed;
  return results;
}

export async function deadline<T>(operation: Promise<T>, milliseconds: number, label: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      operation,
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(new DeadlineError(label)), milliseconds);
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}
export class DeadlineError extends Error {
  constructor(readonly label: string) {
    super(`${label} timed out`);
    this.name = 'DeadlineError';
  }
}
