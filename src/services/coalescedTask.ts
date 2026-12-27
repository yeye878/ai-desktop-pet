/** Coalesce repeated polling/events while an asynchronous operation is running.
 * At most one operation is in flight and one fresh rerun is queued.
 */
export function createCoalescedTask(task: () => Promise<void>) {
  let pending = false;
  let stopped = false;
  let active: Promise<void> | null = null;

  function request(): void {
    if (stopped) return;
    pending = true;
    if (active) return;
    active = Promise.resolve().then(async () => {
      while (pending && !stopped) {
        pending = false;
        try { await task(); } catch { /* Native IPC may briefly fail; a later request can retry. */ }
      }
    }).finally(() => {
      active = null;
      // A request can arrive while the promise is settling.
      if (pending && !stopped) request();
    });
  }

  async function stop(): Promise<void> {
    stopped = true;
    pending = false;
    await active;
  }

  return { request, stop };
}
