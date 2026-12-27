import { defineStore } from "pinia";
import { ref } from "vue";

/** 草稿最多保留的会话数，避免长期使用后无限堆积。 */
const MAX_DRAFTS = 50;

/**
 * 输入框草稿仓库。
 *
 * 控制台页面在切换到「智能体 / 记忆库 / 设置」等其它页面时会被 v-if 销毁重建，
 * 组件里的 ref 随之丢失。草稿放到 store 里，页面切回来时按会话恢复未发送的内容。
 */
export const useDraftStore = defineStore("drafts", () => {
  const drafts = ref(new Map<string, string>());
  // 独立的非响应式访问顺序，读取草稿不触发额外界面重绘。
  const recent = new Set<string>();

  function touch(key: string) {
    recent.delete(key);
    recent.add(key);
  }

  function get(key: string): string {
    if (!key) return "";
    const value = drafts.value.get(key);
    if (value !== undefined) touch(key);
    return value ?? "";
  }

  function set(key: string, value: string): void {
    if (!key) return;
    if (!value) {
      remove(key);
      return;
    }
    touch(key);
    drafts.value.set(key, value);
    while (recent.size > MAX_DRAFTS) {
      const stale = recent.values().next().value;
      if (stale === undefined) break;
      remove(stale);
    }
  }

  function remove(key: string): void {
    if (!key) return;
    recent.delete(key);
    drafts.value.delete(key);
  }

  return { get, set, remove };
});
