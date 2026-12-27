import type { Message } from "../stores/chat";

export function visibleMessageContent(message: Pick<Message, "role" | "content">): string {
  if (message.role !== "user") return message.content;
  const content = message.content.split("\n\n---\n[用户附加了以下本地文件]")[0];
  return content === "[用户附加了文件，但没有输入文字]" ? "(已发送文件)" : content;
}

/**
 * 数据库历史可能早于本地流式事件，也可能没有保存中断回合。
 * 按消息顺序对齐两份记录，保留本地独有回复及完整轨迹，不按正文全局去重。
 */
export function mergeSessionHistory(history: Message[], local: Message[]): Message[] {
  // 已持久化的消息以数据库 ID 对齐，不能将重复正文的不同回合当作同一消息。
  // 仍未持久化的本地负 ID 才使用正文、角色和合理时间范围匹配。
  const historyContents = history.map(visibleMessageContent);
  const localContents = local.map(visibleMessageContent);
  const persistedWeight = history.length + local.length + 1;
  const hasTime = (message: Message) => Number.isFinite(message.timestamp) && message.timestamp >= 1e12;
  const matchWeight = (h: number, l: number): number => {
    const saved = history[h], live = local[l];
    if (saved.id > 0 && live.id > 0) return saved.id === live.id ? persistedWeight : 0;
    if (saved.role !== live.role || historyContents[h] !== localContents[l]) return 0;
    if (hasTime(saved) && hasTime(live) && Math.abs(saved.timestamp - live.timestamp) > 120_000) return 0;
    return 1;
  };
  const lengths = Array.from({ length: history.length + 1 }, () => new Uint32Array(local.length + 1));
  for (let h = history.length - 1; h >= 0; h--) {
    for (let l = local.length - 1; l >= 0; l--) {
      const weight = matchWeight(h, l);
      lengths[h][l] = Math.max(lengths[h + 1][l], lengths[h][l + 1],
        weight ? weight + lengths[h + 1][l + 1] : 0);
    }
  }
  const historyFirst = (saved: Message, live: Message) => {
    if (saved.id > 0 && live.id > 0) return saved.id < live.id;
    if (hasTime(saved) && hasTime(live)) return saved.timestamp <= live.timestamp;
    return true;
  };
  const merged: Message[] = [];
  let h = 0;
  let l = 0;
  while (h < history.length && l < local.length) {
    const weight = matchWeight(h, l);
    if (weight && lengths[h][l] === weight + lengths[h + 1][l + 1]) {
      const saved = history[h++];
      const live = local[l++];
      merged.push({
        ...saved,
        ...live,
        id: saved.id,
        files: live.files ?? saved.files,
        thinking: live.thinking || saved.thinking,
        agent: live.agent ?? saved.agent,
        activity: live.activity?.length ? live.activity : saved.activity,
        toolEvents: live.toolEvents?.length ? live.toolEvents : saved.toolEvents,
        displayContent: live.displayContent ?? saved.displayContent,
      });
    } else if (lengths[h + 1][l] > lengths[h][l + 1] ||
      (lengths[h + 1][l] === lengths[h][l + 1] && historyFirst(history[h], local[l]))) {
      merged.push(history[h++]);
    } else {
      merged.push(local[l++]);
    }
  }
  return merged.concat(history.slice(h), local.slice(l));
}
