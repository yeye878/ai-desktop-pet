/** Fixed upper bound for frame-based animations on high refresh rate screens.
 * A long pause does not trigger a burst of catch-up renders.
 */
export function createFramePacer(fps = 60) {
  const interval = 1000 / (Number.isFinite(fps) && fps > 0 ? fps : 60);
  const tolerance = Math.min(0.25, interval * 0.02);
  let lastTick: number | null = null;
  function shouldDraw(timestamp: number): boolean {
    if (!Number.isFinite(timestamp)) return false;
    if (lastTick === null || timestamp < lastTick - tolerance) {
      lastTick = timestamp;
      return true;
    }
    const elapsed = timestamp - lastTick;
    if (elapsed + tolerance < interval) return false;
    // Advance the clock by whole intervals without drawing missed frames.
    lastTick += Math.max(1, Math.floor((elapsed + tolerance) / interval)) * interval;
    return true;
  }
  function reset() { lastTick = null; }
  return { shouldDraw, reset };
}
