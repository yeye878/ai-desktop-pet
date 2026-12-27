import { defineStore } from "pinia";
import { computed, ref } from "vue";
import { invoke } from "@tauri-apps/api/core";

export interface Skill {
  id: string;
  name: string;
  description: string;
  system_prompt: string;
  allowed_tools: string[];
  /** 保留字段兼容旧数据；当前不再用于激活判定，激活完全由用户手动控制。 */
  keywords: string[];
  is_active: boolean;
  created_at: number;
  updated_at: number;
}

export const useSkillsStore = defineStore("skills", () => {
  const skills = ref<Skill[]>([]);
  const customPrompt = ref<string>("");
  const loading = ref(false);

  const activeSkill = computed(
    () => skills.value.find((s) => s.is_active) || null
  );

  let skillsRead = 0;
  let promptRead = 0;
  let activeLoads = 0;
  let pendingPromptWrites = 0;
  let skillQueue: Promise<void> = Promise.resolve();
  let promptQueue: Promise<void> = Promise.resolve();

  async function refreshSkills() {
    const revision = ++skillsRead;
    // 预览环境可能返回 null，不让整个系统设置页因列表异常而无法渲染。
    const list = await invoke<Skill[] | null>("list_skills");
    if (revision === skillsRead) skills.value = Array.isArray(list) ? list : [];
  }

  async function refreshPrompt() {
    const revision = ++promptRead;
    const prompt = await invoke<string | null>("get_custom_system_prompt");
    if (revision === promptRead && !pendingPromptWrites) customPrompt.value = prompt ?? "";
  }

  async function load() {
    activeLoads++;
    loading.value = true;
    try {
      await refreshSkills();
      await refreshPrompt();
    } finally {
      loading.value = --activeLoads > 0;
    }
  }

  function saveCustomPrompt(text: string) {
    pendingPromptWrites++;
    ++promptRead;
    const request = promptQueue.then(async () => {
      await invoke("set_custom_system_prompt", { text });
      ++promptRead;
      // 后端存储 trim 后的值，避免下一次刷新显示不同内容。
      customPrompt.value = text.trim();
    }).finally(() => { pendingPromptWrites--; });
    // 前一次写入失败不应使后续提交失效。
    promptQueue = request.catch(() => {});
    return request;
  }

  function mutateSkills(command: string, args?: Record<string, unknown>) {
    const request = skillQueue.then(async () => {
      await invoke(command, args);
      // 不读取无关提示词：否则技能已写成功却会因提示词读取失败误报。
      await refreshSkills();
    });
    skillQueue = request.catch(() => {});
    return request;
  }

  function upsert(skill: Skill) {
    return mutateSkills("save_skill", { skill });
  }

  function remove(id: string) {
    return mutateSkills("delete_skill", { id });
  }

  function setActive(id: string | null) {
    return mutateSkills("set_active_skill", { id });
  }

  /** 逃生口：恢复被删掉的所有内置技能（不动自定义技能，也不改激活状态）。 */
  function resetBuiltin() {
    return mutateSkills("reset_builtin_skills");
  }

  return {
    skills,
    customPrompt,
    loading,
    activeSkill,
    load,
    saveCustomPrompt,
    upsert,
    remove,
    setActive,
    resetBuiltin,
  };
});
