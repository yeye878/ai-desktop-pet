/** Preserve the existing white-edge transparency rule without square roots.
 * The center is never modified, including white pixels inside the character.
 */
export function clearNearWhiteEdges(data: Uint8ClampedArray, width: number, height: number) {
  for (let y = 0; y < height; y++) {
    const edgeRow = y < 20 || y >= height - 20;
    for (let x = 0; x < width; x++) {
      if (!edgeRow && x >= 20 && x < width - 20) {
        // Skip the entire untouched center of this row.
        x = width - 21;
        continue;
      }
      const i = (y * width + x) * 4;
      const r = 255 - data[i], g = 255 - data[i + 1], b = 255 - data[i + 2];
      if (r * r + g * g + b * b < 225) data[i + 3] = 0;
    }
  }
}
