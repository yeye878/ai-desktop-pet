/**
 * AI 回复中的引用标记解析器。
 *
 * AI 被（system prompt）告知：当需要明确引用之前对话中的某段原文时，
 * 可以把原文放在 [QUOTE]...[/QUOTE] 之间。前端将标记渲染成微信式引用块。
 *
 * 解析规则：
 * - 标记大小写不敏感（[QUOTE] / [quote] 均可）
 * - 已闭合的 [QUOTE]...[/QUOTE] → quote 段
 * - 流式渲染（streaming = true）时，未闭合的 [QUOTE] 之后的内容也临时按
 *   quote 段渲染，等 [/QUOTE] 到达后自然闭合，视觉上是"引用块正在生长"
 * - 非流式渲染时，未闭合的孤立 [QUOTE] 标记直接剔除，内容按普通文本处理
 */

import { openingCodeFence, isClosingFence, inlineCodeSpans, isEscaped } from "./markdownCode";

export interface QuoteSegment {
  type: "text" | "quote";
  content: string;
}

/** Only recognize protocol markers outside fenced/inline code and escaped examples. */
function quoteTags(text: string): Array<{ start: number; end: number; close: boolean }> {
  const result: Array<{ start: number; end: number; close: boolean }> = [];
  let offset = 0;
  let fence: string | null = null;
  for (const line of text.split("\n")) {
    if (fence) {
      if (isClosingFence(line, fence)) fence = null;
    } else {
      const marker = openingCodeFence(line);
      if (marker) {
        fence = marker[1];
      } else {
        const spans = inlineCodeSpans(line);
        let spanIndex = 0;
        for (const tag of line.matchAll(/\[\/?QUOTE\]/gi)) {
          const index = tag.index!;
          while (spanIndex < spans.length && spans[spanIndex].end <= index) spanIndex++;
          const span = spans[spanIndex];
          if ((span && span.start <= index && index < span.end) || isEscaped(line, index)) continue;
          result.push({ start: offset + index, end: offset + index + tag[0].length, close: tag[0][1] === "/" });
        }
      }
    }
    offset += line.length + 1;
  }
  return result;
}

export function parseQuoteSegments(text: string, streaming = false): QuoteSegment[] {
  if (!text) return [];
  const segments: QuoteSegment[] = [];
  const append = (type: QuoteSegment["type"], content: string) => {
    if (!content) return;
    const previous = segments[segments.length - 1];
    if (type === "text" && previous?.type === "text") previous.content += content;
    else segments.push({ type, content });
  };

  let cursor = 0;
  let inQuote = false;
  for (const tag of quoteTags(text)) {
    if (!tag.close && inQuote) continue; // 引用内容中的嵌套文字保持原样。
    append(inQuote ? "quote" : "text", text.slice(cursor, tag.start));
    cursor = tag.end;
    inQuote = !tag.close;
  }
  append(inQuote && streaming ? "quote" : "text", text.slice(cursor));
  return segments;
}

/** 剔除 [QUOTE] 标记后的纯文本（用于复制、TTS 朗读等场景） */
export function stripQuoteMarkers(text: string): string {
  return parseQuoteSegments(text)
    .map((seg) => seg.content)
    .join("");
}

/** 引用内容传给 AI 时的长度上限，避免超长消息挤占上下文 */
export const QUOTE_CONTENT_MAX_LENGTH = 2000;

/** 超长引用内容截断，尾部加省略提示 */
export function truncateQuoteContent(content: string): string {
  if (content.length <= QUOTE_CONTENT_MAX_LENGTH) return content;
  let end = QUOTE_CONTENT_MAX_LENGTH;
  const last = content.charCodeAt(end - 1);
  const next = content.charCodeAt(end);
  if (last >= 0xd800 && last <= 0xdbff && next >= 0xdc00 && next <= 0xdfff) end--;
  return `${content.slice(0, end)}\n…（原文过长已截断）`;
}
