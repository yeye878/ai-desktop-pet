export type Point = { x: number; y: number };
export type Size = { width: number; height: number };
export type Rect = Point & Size;

export function safeScale(scale: number): number {
  return Number.isFinite(scale) && scale > 0 ? scale : 1;
}

/** Use one physical-pixel coordinate space for monitor, cursor and windows. */
export function clampPanel(point: Point, size: Size, area?: Rect): Point {
  if (!area || area.width <= 0 || area.height <= 0) return { x: Math.round(point.x), y: Math.round(point.y) };
  const right = area.x + Math.max(0, area.width - size.width);
  const bottom = area.y + Math.max(0, area.height - size.height);
  return { x: Math.round(Math.max(area.x, Math.min(right, point.x))), y: Math.round(Math.max(area.y, Math.min(bottom, point.y))) };
}

export function panelBesidePet(pet: Rect, size: Size, gap: number, area?: Rect): Point {
  const right = pet.x + pet.width + gap;
  const left = pet.x - size.width - gap;
  const x = area && right + size.width > area.x + area.width && left >= area.x ? left : right;
  return clampPanel({ x, y: pet.y }, size, area);
}

export function centerWindow(size: Size, area: Rect): Point {
  return clampPanel({ x: area.x + (area.width - size.width) / 2, y: area.y + (area.height - size.height) / 2 }, size, area);
}

export function monitorWorkArea(monitor: { position: Point; size: Size; workArea?: { position: Point; size: Size } } | null | undefined): Rect | undefined {
  if (!monitor) return undefined;
  const area = monitor.workArea;
  const selected = area && area.size.width > 0 && area.size.height > 0 ? area : monitor;
  return { x: selected.position.x, y: selected.position.y, width: selected.size.width, height: selected.size.height };
}
