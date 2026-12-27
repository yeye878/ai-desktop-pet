/** Keep persistence ordered while a slider or other rapid setting updates occur.
 * One write can run at a time; while it runs, save only the newest full snapshot.
 * Every caller settles with the batch that contains (or supersedes) its value.
 */
export function createSettingWriter(
  write: (value: string) => Promise<unknown>,
  notify: () => void | Promise<unknown> = () => {},
) {
  type Waiter = { resolve: () => void; reject: (cause: unknown) => void };
  let waiting: { value: string; callers: Waiter[] } | null = null;
  let active = false;
  let revision = 0;

  async function drain() {
    while (waiting) {
      const batch = waiting;
      waiting = null;
      try {
        await write(batch.value);
        await notify();
        batch.callers.forEach(waiter => waiter.resolve());
      } catch (error) {
        batch.callers.forEach(waiter => waiter.reject(error));
      }
    }
    active = false;
  }

  function save(value: string): Promise<void> {
    revision++;
    const result = new Promise<void>((resolve, reject) => {
      if (!waiting) waiting = { value, callers: [] };
      waiting.value = value;
      waiting.callers.push({ resolve, reject });
    });
    if (!active) {
      active = true;
      void Promise.resolve().then(drain);
    }
    return result;
  }

  return { save, get pending() { return active; }, get revision() { return revision; } };
}
