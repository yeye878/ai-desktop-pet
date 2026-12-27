/** Shared code delimiters for Markdown rendering and quote-marker extraction. */
export function openingCodeFence(line: string): RegExpExecArray | null {
  return /^\s{0,3}(`{3,}|~{3,})\s*([^\s`]*)\s*$/.exec(line);
}

export function isClosingFence(line: string, opener: string): boolean {
  const match = /^\s{0,3}(`{3,}|~{3,})\s*$/.exec(line);
  return !!match && match[1][0] === opener[0] && match[1].length >= opener.length;
}

export function isEscaped(text: string, position: number): boolean {
  let count = 0;
  for (let i = position - 1; i >= 0 && text[i] === "\\"; i--) count++;
  return count % 2 === 1;
}

/** Exact-length backtick runs, rather than a single-backtick regex, preserve code
 * that itself contains backticks. Scan each line in linear time. */
export function inlineCodeSpans(line: string): Array<{ start: number; end: number; content: string }> {
  const runs = [...line.matchAll(/`+/g)];
  const next = new Map<number, number>();
  const closing = new Array<number | undefined>(runs.length);
  for (let index = runs.length - 1; index >= 0; index--) {
    const length = runs[index][0].length;
    closing[index] = next.get(length);
    next.set(length, index);
  }
  const spans: Array<{ start: number; end: number; content: string }> = [];
  for (let index = 0; index < runs.length; index++) {
    const start = runs[index].index!;
    const closeIndex = closing[index];
    if (closeIndex === undefined || isEscaped(line, start)) continue;
    const close = runs[closeIndex].index!;
    spans.push({
      start,
      end: close + runs[closeIndex][0].length,
      content: line.slice(start + runs[index][0].length, close),
    });
    index = closeIndex;
  }
  return spans;
}
