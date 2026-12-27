//! 调用级隔离（第 10.2 节）：按 invocation 保存 PID 集合、取消令牌、事件序号。
//! 保留 session → run → invocation 索引；晚到事件按 invocation 关闭状态拒收。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub struct InvocationEntry {
    pub invocation_id: String,
    pub session_id: String,
    pub run_id: String,
    pub node_id: String,
    pub cancel: CancellationToken,
    /// None 表示调用已关闭，防止取消与子进程登记之间的竞态。
    pids: Mutex<Option<Vec<u32>>>,
    tool_ids: Mutex<HashSet<String>>,
    pub event_seq: AtomicU64,
}

impl InvocationEntry {
    /// 返回 false 时调用方必须回收刚启动的子进程。
    pub fn add_pid(&self, pid: u32) -> bool {
        let mut slot = self.pids.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(pids) = slot.as_mut() {
            if !pids.contains(&pid) {
                pids.push(pid);
            }
            true
        } else {
            false
        }
    }

    /// 进程退出时移除，或由取消处理者领取一次终止权。
    pub fn take_pid(&self, pid: u32) -> bool {
        let mut slot = self.pids.lock().unwrap_or_else(|err| err.into_inner());
        let Some(pids) = slot.as_mut() else { return false };
        let Some(index) = pids.iter().position(|value| *value == pid) else { return false };
        pids.swap_remove(index);
        true
    }

    pub fn mark_tool_started(&self, id: &str) {
        if self.is_open() {
            self.tool_ids.lock().unwrap_or_else(|err| err.into_inner()).insert(id.to_owned());
        }
    }

    pub fn tool_calls(&self) -> u64 {
        self.tool_ids.lock().unwrap_or_else(|err| err.into_inner()).len() as u64
    }

    pub fn next_seq(&self) -> u64 {
        self.event_seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 关闭后晚到事件一律拒收，不得影响后续新运行。
    pub fn is_open(&self) -> bool {
        self.pids.lock().map(|slot| slot.is_some()).unwrap_or(false)
    }

    fn close(&self) -> Vec<u32> {
        self.pids.lock().unwrap_or_else(|err| err.into_inner()).take().unwrap_or_default()
    }
}

#[derive(Default)]
pub struct InvocationRegistry {
    entries: Mutex<HashMap<String, std::sync::Arc<InvocationEntry>>>,
}

impl InvocationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &self,
        invocation_id: &str,
        session_id: &str,
        run_id: &str,
        node_id: &str,
    ) -> std::sync::Arc<InvocationEntry> {
        self.register_with_token(invocation_id, session_id, run_id, node_id, CancellationToken::new())
    }

    pub fn register_with_token(
        &self,
        invocation_id: &str,
        session_id: &str,
        run_id: &str,
        node_id: &str,
        cancel: CancellationToken,
    ) -> std::sync::Arc<InvocationEntry> {
        let entry = std::sync::Arc::new(InvocationEntry {
            invocation_id: invocation_id.to_string(),
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            node_id: node_id.to_string(),
            cancel,
            pids: Mutex::new(Some(Vec::new())),
            tool_ids: Mutex::new(HashSet::new()),
            event_seq: AtomicU64::new(0),
        });
        if let Ok(mut entries) = self.entries.lock() {
            entries.insert(invocation_id.to_string(), entry.clone());
        }
        entry
    }

    pub fn get(&self, invocation_id: &str) -> Option<std::sync::Arc<InvocationEntry>> {
        self.entries.lock().ok()?.get(invocation_id).cloned()
    }

    /// 停止单个节点调用：返回需要整树回收的 PID，调用方负责 kill。
    pub fn cancel_invocation(&self, invocation_id: &str) -> Vec<u32> {
        let Some(entry) = self.remove(invocation_id) else { return Vec::new() };
        let pids = entry.close();
        entry.cancel.cancel();
        pids
    }

    /// 停止整项任务的所有进行中调用。
    pub fn cancel_run(&self, run_id: &str) -> Vec<u32> {
        self.open_invocations(run_id).iter().flat_map(|id| self.cancel_invocation(id)).collect()
    }

    fn remove(&self, invocation_id: &str) -> Option<std::sync::Arc<InvocationEntry>> {
        self.entries.lock().unwrap_or_else(|err| err.into_inner()).remove(invocation_id)
    }

    pub fn finish(&self, invocation_id: &str) {
        if let Some(entry) = self.remove(invocation_id) {
            entry.close();
        }
    }

    pub fn open_invocations(&self, run_id: &str) -> Vec<String> {
        self.entries
            .lock()
            .map(|entries| {
                entries
                    .values()
                    .filter(|entry| entry.run_id == run_id && entry.is_open())
                    .map(|entry| entry.invocation_id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_run_isolates_other_runs_and_closes_late_events() {
        let registry = InvocationRegistry::new();
        let a = registry.register("inv-a", "s1", "run-1", "work-1");
        let b = registry.register("inv-b", "s1", "run-2", "work-1");
        a.add_pid(111);
        b.add_pid(222);
        let pids = registry.cancel_run("run-1");
        assert_eq!(pids, vec![111]);
        assert!(a.cancel.is_cancelled());
        assert!(!b.cancel.is_cancelled());
        assert!(!a.is_open(), "取消后晚到事件必须拒收");
        assert!(b.is_open());
        assert_eq!(registry.open_invocations("run-1"), Vec::<String>::new());
        assert_eq!(registry.open_invocations("run-2"), vec!["inv-b".to_string()]);
    }

    #[test]
    fn cancellation_reclaims_pids_once_and_rejects_late_registration() {
        let registry = InvocationRegistry::new();
        let entry = registry.register("inv", "s", "r", "n");
        assert!(entry.add_pid(101));
        assert!(entry.add_pid(102));
        assert!(entry.take_pid(101));
        entry.mark_tool_started("cmd-1");
        entry.mark_tool_started("cmd-1");
        assert_eq!(registry.cancel_run("r"), [102]);
        assert!(registry.cancel_run("r").is_empty());
        assert!(!entry.take_pid(102));
        assert!(!entry.add_pid(103));
        entry.mark_tool_started("late");
        assert_eq!(entry.tool_calls(), 1);
        assert!(registry.get("inv").is_none());
    }

    #[test]
    fn event_seq_is_per_invocation() {
        let registry = InvocationRegistry::new();
        let a = registry.register("inv-a", "s", "r", "n");
        let b = registry.register("inv-b", "s", "r", "n2");
        assert_eq!(a.next_seq(), 1);
        assert_eq!(a.next_seq(), 2);
        assert_eq!(b.next_seq(), 1);
    }

    #[test]
    fn user_stop_then_new_task_not_polluted() {
        let registry = InvocationRegistry::new();
        let old = registry.register("inv-old", "s", "run-old", "n");
        registry.cancel_invocation("inv-old");
        let new = registry.register("inv-new", "s", "run-new", "n");
        assert!(!old.is_open());
        assert!(new.is_open());
        assert!(!new.cancel.is_cancelled());
    }
}
