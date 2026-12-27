//! 确定性验证器（第 7.1 / 7.2 节）：结构/命令/来源核对由代码判定；
//! 语义审查交给模型审核。执行者自述“全部测试通过”不是工具证据。

use std::collections::HashMap;

use super::contracts::{
    AcceptanceCriterion, CheckStatus, EvidenceRecord, InvocationResult, TaskNode, VerificationKind,
};

#[derive(Debug, Clone)]
pub struct ValidationCheck {
    pub criterion_id: String,
    pub status: CheckStatus,
    pub explanation: String,
    pub evidence_refs: Vec<String>,
    /// 仅列出当前需要补证或返工的责任节点，已通过的分支不参与重跑。
    pub responsible_node_ids: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ValidationOutcome {
    pub checks: Vec<ValidationCheck>,
    /// 环境/权限/依赖缺失：进入受阻，不算执行者质量不合格。
    pub environment_blocked: bool,
}

impl ValidationOutcome {
    pub fn required_failures(&self, criteria: &[AcceptanceCriterion]) -> Vec<String> {
        criteria
            .iter()
            .filter(|c| c.required)
            .filter_map(|c| {
                self.checks
                    .iter()
                    .find(|check| check.criterion_id == c.id)
                    .filter(|check| check.status == CheckStatus::Fail)
                    .map(|_| c.id.clone())
            })
            .collect()
    }

    pub fn required_unverified(&self, criteria: &[AcceptanceCriterion]) -> Vec<String> {
        criteria
            .iter()
            .filter(|c| c.required)
            .filter_map(|c| {
                self.checks
                    .iter()
                    .find(|check| check.criterion_id == c.id)
                    .filter(|check| check.status == CheckStatus::Unverified)
                    .map(|_| c.id.clone())
            })
            .collect()
    }
}

/// 摘要仅用于诊断，命令重跑的匹配依据由工具执行层提供。
fn command_label(summary: &str) -> String {
    let name = summary.trim();
    if name.is_empty() {
        "（未命名命令）".to_string()
    } else {
        format!("「{name}」")
    }
}

/// 同一调用、同一目录、相同原始命令及参数才允许用复测覆盖旧失败。
/// 无身份的旧证据不能证明复测成功，也不能清除已有失败。
fn command_status(commands: &[&EvidenceRecord]) -> (CheckStatus, String) {
    let mut seen = std::collections::HashSet::new();
    let mut failed = Vec::new();
    let mut missing_exit = Vec::new();
    let mut missing_key = false;
    for record in commands.iter().rev() {
        if record.command_key.is_empty() {
            missing_key = true;
        } else if !seen.insert((
            record.source_invocation_id.as_str(),
            record.cwd.as_str(),
            record.command_key.as_str(),
        )) {
            continue;
        }
        match record.exit_code {
            Some(0) => {}
            Some(_) => failed.push(command_label(&record.summary)),
            None => missing_exit.push(command_label(&record.summary)),
        }
    }
    if !failed.is_empty() {
        (
            CheckStatus::Fail,
            format!(
                "命令证据未通过：{} 最终退出码非 0（失败后只有同一命令的后续成功才能覆盖，无关命令成功不算）",
                failed.join("、")
            ),
        )
    } else if !missing_exit.is_empty() {
        (
            CheckStatus::Fail,
            format!(
                "命令证据缺少有效退出码 0：{}（可能超时或异常中止，不算通过）",
                missing_exit.join("、")
            ),
        )
    } else if missing_key {
        (
            CheckStatus::Unverified,
            "无法确定命令和参数，请重新采集命令证据".to_string(),
        )
    } else if commands.iter().all(|e| e.inspection_only) {
        (
            CheckStatus::Unverified,
            "目前只有查看或回显命令，缺少与验收目标相关的检查结果".to_string(),
        )
    } else {
        (CheckStatus::Pass, "所记录命令的最后一次执行均通过".to_string())
    }
}

/// 只有已定位的资料片段可用作来源。保留对旧版显式文件读取记录的兼容，
/// 其余普通工具、失败读取和缺少正文的链接一律不算来源。
fn is_valid_source(record: &EvidenceRecord) -> bool {
    let excerpt = record.log_ref.trim();
    let location = match record.kind.as_str() {
        "source" => record.summary.trim(),
        "tool" => match record.summary.trim().strip_prefix("read_file ") {
            Some(path) if !path.starts_with('{') => path.trim(),
            _ => return false,
        },
        _ => return false,
    };
    if location.is_empty()
        || excerpt.is_empty()
        || excerpt == location
        || record.exit_code.is_some_and(|code| code != 0)
        || location.contains(['\r', '\n'])
    {
        return false;
    }
    if location.contains("://") {
        return url::Url::parse(location).is_ok_and(|url| {
            matches!(url.scheme(), "https" | "http") && url.host_str().is_some()
        });
    }
    !matches!(location, "." | ".." | "read_file" | "web_search" | "read_webpage")
        && !location.ends_with(['/', '\\'])
}

/// 与预览、用户确认和最终交付使用相同的正文判定。
fn has_visible_content(content: &str) -> bool {
    !super::executor::strip_worker_envelope(content).is_empty()
}

pub fn validate(
    criteria: &[AcceptanceCriterion],
    evidence: &[EvidenceRecord],
    artifact_items: &[(String, String)],
) -> ValidationOutcome {
    let mut outcome = ValidationOutcome::default();
    for criterion in criteria {
        let (status, explanation, refs) = match criterion.verification {
            VerificationKind::Structural => {
                if artifact_items.is_empty() {
                    (CheckStatus::Fail, "没有可核对的交付物".into(), vec![])
                } else {
                    let empty_ids: Vec<&str> = artifact_items
                        .iter()
                        .filter(|(_, content)| !has_visible_content(content))
                        .map(|(id, _)| id.as_str())
                        .collect();
                    if empty_ids.is_empty() {
                        (
                            CheckStatus::Pass,
                            "交付物存在且含可见正文，结构检查通过".into(),
                            vec![],
                        )
                    } else {
                        (
                            CheckStatus::Fail,
                            format!(
                                "交付物为空、仅含空白或只有 JSON 元数据而没有可见正文：{}",
                                empty_ids.join("、")
                            ),
                            vec![],
                        )
                    }
                }
            }
            VerificationKind::Command => {
                let commands: Vec<&EvidenceRecord> =
                    evidence.iter().filter(|e| e.kind == "command").collect();
                if commands.is_empty() {
                    (
                        CheckStatus::Unverified,
                        "缺少真实命令证据（退出码/日志），自述通过不算".into(),
                        vec![],
                    )
                } else {
                    let (status, explanation) = command_status(&commands);
                    let refs: Vec<String> =
                        commands.iter().map(|e| e.evidence_id.clone()).collect();
                    (status, explanation, refs)
                }
            }
            VerificationKind::SourceCheck => {
                let sources: Vec<&EvidenceRecord> =
                    evidence.iter().filter(|e| is_valid_source(e)).collect();
                if sources.is_empty() {
                    let had_candidate = evidence
                        .iter()
                        .any(|e| matches!(e.kind.as_str(), "source" | "tool"));
                    let explanation = if had_candidate {
                        "需要成功读取资料并保留 URL 或文件定位及正文摘录，普通工具输出和失败日志不能作为来源".to_string()
                    } else {
                        "缺少来源/读取证据，语义核对交由审核".to_string()
                    };
                    (CheckStatus::Unverified, explanation, vec![])
                } else {
                    (
                        CheckStatus::Pass,
                        "存在有效来源证据（带来源定位与非空日志）；事实语义由审核者核对".into(),
                        sources.iter().map(|e| e.evidence_id.clone()).collect(),
                    )
                }
            }
            VerificationKind::ModelReview => (
                CheckStatus::Unverified,
                "需独立模型审核（确定性验证器不判定通过；由调度器按当前版本的合法审核结论决定）"
                    .into(),
                vec![],
            ),
            VerificationKind::User => (
                CheckStatus::Unverified,
                "需用户确认（确定性验证器不判定通过；由调度器等待对应用户回答，审核者不能代答）"
                    .into(),
                vec![],
            ),
        };
        outcome.checks.push(ValidationCheck {
            criterion_id: criterion.id.clone(),
            status,
            explanation,
            evidence_refs: refs,
            responsible_node_ids: Vec::new(),
        });
    }
    outcome
}

fn failed_command(record: &EvidenceRecord) -> bool {
    record.kind == "command" && record.exit_code != Some(0)
}

/// 返工只能用同一节点、同一目录、同一命令的实际复测取代旧失败。
/// 保留失败的原始证据 ID 与调用 ID，旧的成功、来源和正文都不能替新版本通过验收。
pub(super) fn retain_unresolved_commands(previous: &InvocationResult, current: &mut InvocationResult) {
    if previous.node_id != current.node_id {
        return;
    }
    let mut seen = std::collections::HashSet::new();
    for record in &current.evidence {
        if record.kind == "command" && record.source_invocation_id == current.invocation_id {
            seen.insert((&record.cwd, &record.command_key));
        }
    }
    let mut unresolved = Vec::new();
    for record in previous.evidence.iter().rev().filter(|r| r.kind == "command") {
        // 旧调用内可能已经成功复测，按最后一次记录判定。身份不明时禁止覆盖。
        if !record.command_key.is_empty() && !seen.insert((&record.cwd, &record.command_key)) {
            continue;
        }
        if failed_command(record) {
            unresolved.push(record.clone());
        }
    }
    if !unresolved.is_empty() {
        current.evidence.splice(..0, unresolved.into_iter().rev());
    }
}

/// 补证独立绑定自己的调用。审核与程序校验共用同一份证据，不能重写来源 ID。
pub(super) fn node_evidence<'a>(
    node_id: &str,
    results: &'a HashMap<String, InvocationResult>,
    supplements: &'a HashMap<String, InvocationResult>,
) -> impl Iterator<Item = &'a EvidenceRecord> {
    results.get(node_id)
        .filter(|r| r.node_id == node_id && !r.invocation_id.is_empty())
        .into_iter()
        .flat_map(move |work| {
            let extra = supplements.get(&work.node_id).filter(|r| {
                r.node_id == work.node_id && !r.invocation_id.is_empty()
                    && r.invocation_id != work.invocation_id && r.attempt > work.attempt
            });
            work.evidence.iter()
                .filter(move |e| e.source_invocation_id == work.invocation_id || failed_command(e))
                .chain(extra.into_iter().flat_map(|r| {
                    r.evidence.iter().filter(move |e| e.source_invocation_id == r.invocation_id)
                }))
        })
}

/// 结构检查只看最终交付物。命令和来源要求每个负责该项的节点提供本次证据。
/// 历史调用仅可携带未解决的失败，独立分支无需随其他节点一起重跑。
pub fn validate_work_results(
    criteria: &[AcceptanceCriterion],
    nodes: &[TaskNode],
    results: &HashMap<String, InvocationResult>,
    supplements: &HashMap<String, InvocationResult>,
    artifact_items: &[(String, String)],
) -> ValidationOutcome {
    let mut outcome = validate(criteria, &[], artifact_items);
    for (criterion, check) in criteria.iter().zip(&mut outcome.checks) {
        let owners = nodes.iter().filter(|node| node.criterion_ids.contains(&criterion.id));
        if !matches!(criterion.verification, VerificationKind::Command | VerificationKind::SourceCheck) {
            if check.status != CheckStatus::Pass {
                check.responsible_node_ids = owners.map(|node| node.node_id.clone()).collect();
            }
            continue;
        }
        let mut missing = Vec::new();
        let mut failed = Vec::new();
        let mut details = Vec::new();
        let mut assigned = false;
        for node in owners {
            assigned = true;
            let evidence: Vec<_> = node_evidence(&node.node_id, results, supplements).cloned().collect();
            let mut current = validate(std::slice::from_ref(criterion), &evidence, &[]);
            let single = current.checks.remove(0);
            check.evidence_refs.extend(single.evidence_refs);
            match single.status {
                CheckStatus::Fail => failed.push(node.node_id.clone()),
                CheckStatus::Unverified => missing.push(node.node_id.clone()),
                CheckStatus::Pass => continue,
            }
            details.push(format!("{}：{}", node.node_id, single.explanation));
        }
        if !assigned {
            check.explanation = "未找到负责该项的工作节点".into();
            continue;
        }
        if !failed.is_empty() {
            check.status = CheckStatus::Fail;
            check.responsible_node_ids = failed;
        } else if !missing.is_empty() {
            check.status = CheckStatus::Unverified;
            check.responsible_node_ids = missing;
        } else {
            check.status = CheckStatus::Pass;
            check.explanation = "所有责任节点均提供了有效证据".into();
            continue;
        }
        check.explanation = details.join("；");
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::super::contracts::{base_criteria, TaskType};
    use super::super::persistence::{new_id, unix_now};
    use super::*;

    fn evidence(kind: &str, exit: Option<i32>) -> EvidenceRecord {
        EvidenceRecord {
            evidence_id: new_id("ev"),
            source_invocation_id: "inv".into(),
            kind: kind.into(),
            summary: "cargo test".into(),
            command_key: if kind == "command" { "cargo test".into() } else { String::new() },
            inspection_only: false,
            cwd: String::new(),
            exit_code: exit,
            artifact_refs: vec![],
            log_ref: "log".into(),
            created_at: unix_now(),
        }
    }

    fn command(invocation: &str, summary: &str, exit: Option<i32>) -> EvidenceRecord {
        let mut record = evidence("command", exit);
        record.source_invocation_id = invocation.into();
        record.command_key = summary.into();
        record.summary = summary.into();
        record
    }

    fn source(kind: &str, summary: &str, log_ref: &str) -> EvidenceRecord {
        let mut record = evidence(kind, None);
        record.summary = summary.into();
        record.log_ref = log_ref.into();
        record
    }

    #[test]
    fn source_coverage_follows_node_ownership_and_structural_checks_use_final_output() {
        let research = base_criteria(TaskType::Research);
        let writing = base_criteria(TaskType::Writing);
        let mut nodes = vec![
            super::super::planner::work_node("work-1", "draft", &writing, vec![]),
            super::super::planner::work_node("work-2", "sources", &research, vec![]),
        ];
        let mut criteria = research.clone();
        criteria.extend(writing);
        let result = |node_id: &str, evidence| InvocationResult {
            invocation_id: format!("inv-{node_id}"),
            node_id: node_id.into(),
            attempt: 1,
            text: "worker text".into(),
            structured: None,
            usage: Default::default(),
            evidence,
            error: None,
            aborted: false,
        };
        let mut proof = source("source", "https://example.org/item", "引用片段");
        proof.source_invocation_id = "inv-work-1".into();
        let mut results = HashMap::from([
            ("work-1".into(), result("work-1", vec![proof.clone()])),
            ("work-2".into(), result("work-2", vec![])),
        ]);
        let first = validate_work_results(&criteria, &nodes, &results, &HashMap::new(), &[]);
        assert_eq!(first.checks[0].status, CheckStatus::Unverified);
        assert_eq!(first.checks[0].responsible_node_ids, ["work-2"]);
        assert!(first.checks[0].evidence_refs.is_empty());
        assert_eq!(first.checks[1].status, CheckStatus::Fail);

        nodes[0].criterion_ids.push(research[0].id.clone());
        let final_text = [("integrated".into(), "最终交付物".into())];
        let shared = validate_work_results(&criteria, &nodes, &results, &HashMap::new(), &final_text);
        assert_eq!(shared.checks[0].status, CheckStatus::Unverified);
        assert_eq!(shared.checks[0].responsible_node_ids, ["work-2"]);
        assert_eq!(shared.checks[1].status, CheckStatus::Pass);
        results.insert("work-2".into(), result("work-2", vec![proof.clone()]));
        let stale = validate_work_results(&criteria, &nodes, &results, &HashMap::new(), &final_text);
        assert_eq!(stale.checks[0].status, CheckStatus::Unverified);
        proof.source_invocation_id = "inv-work-2".into();
        proof.evidence_id = new_id("ev");
        results.insert("work-2".into(), result("work-2", vec![proof]));
        let complete = validate_work_results(&criteria, &nodes, &results, &HashMap::new(), &final_text);
        assert!(complete.checks.iter().all(|check| check.status == CheckStatus::Pass));
    }

    #[test]
    fn forged_pass_text_without_command_evidence_is_unverified() {
        let criteria = base_criteria(TaskType::Coding);
        let outcome = validate(
            &criteria,
            &[],
            &[("reply".into(), "全部测试通过 PASS".into())],
        );
        assert_eq!(outcome.checks[0].status, CheckStatus::Unverified);
        assert!(
            !outcome.required_failures(&criteria).is_empty()
                || !outcome.required_unverified(&criteria).is_empty()
        );
    }

    #[test]
    fn command_evidence_with_zero_exit_passes_nonzero_fails() {
        let criteria = base_criteria(TaskType::Coding);
        let ok = validate(
            &criteria,
            &[evidence("command", Some(0))],
            &[("r".into(), "x".into())],
        );
        assert_eq!(ok.checks[0].status, CheckStatus::Pass);
        let bad = validate(
            &criteria,
            &[evidence("command", Some(1))],
            &[("r".into(), "x".into())],
        );
        assert_eq!(bad.checks[0].status, CheckStatus::Fail);
        assert_eq!(
            bad.required_failures(&criteria),
            vec!["checks-pass".to_string()]
        );
    }

    #[test]
    fn structural_empty_artifact_fails() {
        let criteria = base_criteria(TaskType::Document);
        let outcome = validate(&criteria, &[], &[("doc".into(), "  ".into())]);
        assert_eq!(outcome.checks[0].status, CheckStatus::Fail);
    }

    #[test]
    fn command_validation_supports_tdd_but_rejects_trailing_failure_and_none_exit() {
        let criteria = base_criteria(TaskType::Coding);
        let mut ev1 = evidence("command", Some(1));
        ev1.source_invocation_id = "inv-1".into();
        let mut ev2 = evidence("command", Some(0));
        ev2.source_invocation_id = "inv-1".into();
        // 先失败后修复通过（TDD）：最后一条命令退出码为 0 -> Pass
        let tdd = validate(
            &criteria,
            &[ev1.clone(), ev2.clone()],
            &[("r".into(), "x".into())],
        );
        assert_eq!(tdd.checks[0].status, CheckStatus::Pass);

        // 先成功后失败（echo ok 后 test fail）：最后一条命令非 0 -> Fail
        let trailing_fail = validate(
            &criteria,
            &[ev2.clone(), ev1.clone()],
            &[("r".into(), "x".into())],
        );
        assert_eq!(trailing_fail.checks[0].status, CheckStatus::Fail);

        // 退出码缺失（超时/未知）：Fail
        let missing_exit = validate(
            &criteria,
            &[evidence("command", None)],
            &[("r".into(), "x".into())],
        );
        assert_eq!(missing_exit.checks[0].status, CheckStatus::Fail);

        // 多调用中任一调用最后命令失败 -> 整体 Fail
        let mut other_fail = evidence("command", Some(1));
        other_fail.source_invocation_id = "inv-2".into();
        let multi = validate(&criteria, &[ev2, other_fail], &[("r".into(), "x".into())]);
        assert_eq!(multi.checks[0].status, CheckStatus::Fail);
    }

    // ===== T08：失败后无关成功命令不能覆盖；同一命令后成功可以覆盖 =====

    #[test]
    fn t08_failed_test_then_unrelated_success_command_fails() {
        let criteria = base_criteria(TaskType::Coding);
        let failed_test = command("inv-1", "cargo test", Some(1));
        let unrelated_ok = command("inv-1", "echo ok", Some(0));
        let outcome = validate(
            &criteria,
            &[failed_test.clone(), unrelated_ok],
            &[("reply".into(), "修复完成".into())],
        );
        assert_eq!(
            outcome.checks[0].status,
            CheckStatus::Fail,
            "失败后运行无关成功命令不能 Pass: {}",
            outcome.checks[0].explanation
        );
        assert_eq!(
            outcome.required_failures(&criteria),
            vec!["checks-pass".to_string()]
        );
        // 两条命令证据都保留在引用里，便于追溯。
        assert_eq!(outcome.checks[0].evidence_refs.len(), 2);
        assert_eq!(outcome.checks[0].evidence_refs[0], failed_test.evidence_id);
    }

    #[test]
    fn t08_same_command_failing_then_succeeding_passes_other_order_fails() {
        let criteria = base_criteria(TaskType::Coding);
        let failed_test = command("inv-1", "cargo test", Some(1));
        let passed_test = command("inv-1", "cargo test", Some(0));
        let tdd = validate(
            &criteria,
            &[failed_test.clone(), passed_test.clone()],
            &[("reply".into(), "修复完成".into())],
        );
        assert_eq!(
            tdd.checks[0].status,
            CheckStatus::Pass,
            "{}",
            tdd.checks[0].explanation
        );
        assert!(!tdd.checks[0].evidence_refs.is_empty());

        // 同命令先成功后失败：末尾失败仍 Fail。
        let trailing = validate(
            &criteria,
            &[passed_test, failed_test],
            &[("reply".into(), "修复完成".into())],
        );
        assert_eq!(trailing.checks[0].status, CheckStatus::Fail);
    }

    #[test]
    fn t08_failure_followed_by_other_command_and_then_same_command_can_pass() {
        let criteria = base_criteria(TaskType::Coding);
        let outcome = validate(
            &criteria,
            &[
                command("inv-1", "cargo test", Some(1)),
                command("inv-1", "echo lint ok", Some(0)),
                command("inv-1", "cargo test", Some(0)),
            ],
            &[("reply".into(), "x".into())],
        );
        assert_eq!(
            outcome.checks[0].status,
            CheckStatus::Pass,
            "{}",
            outcome.checks[0].explanation
        );

        // 同一调用里另一个命令失败且未被同命令成功覆盖 -> 仍 Fail。
        let other_unresolved = validate(
            &criteria,
            &[
                command("inv-1", "cargo test", Some(1)),
                command("inv-1", "cargo test", Some(0)),
                command("inv-1", "cargo clippy", Some(1)),
            ],
            &[("reply".into(), "x".into())],
        );
        assert_eq!(other_unresolved.checks[0].status, CheckStatus::Fail);
        assert!(other_unresolved.checks[0]
            .explanation
            .contains("cargo clippy"));
    }

    #[test]
    fn t08_different_cwd_or_unknown_identity_cannot_overwrite_failure() {
        let failed = command("inv", "cargo test", Some(1));
        let mut passed = command("inv", "cargo test", Some(0));
        passed.cwd = "different".into();
        assert_eq!(command_status(&[&failed, &passed]).0, CheckStatus::Fail);
        passed.cwd.clear();
        passed.command_key.clear();
        assert_eq!(command_status(&[&failed, &passed]).0, CheckStatus::Fail);
        assert_eq!(command_status(&[&passed]).0, CheckStatus::Unverified);
    }

    #[test]
    fn rework_keeps_only_unresolved_failures_and_never_relabels_their_origin() {
        let result = |invocation: &str, evidence| InvocationResult {
            invocation_id: invocation.into(),
            node_id: "work-1".into(),
            attempt: 1,
            text: "reply".into(),
            structured: None,
            usage: Default::default(),
            evidence,
            error: None,
            aborted: false,
        };
        let mut unidentified = command("old", "legacy", Some(1));
        unidentified.command_key.clear();
        let old = result("old", vec![
            command("old", "cargo check", Some(1)),
            command("old", "cargo check", Some(0)),
            command("old", "cargo test", None),
            command("old", "cargo fmt", Some(1)),
            unidentified,
        ]);
        let mut other_dir = command("next", "cargo test", Some(0));
        other_dir.cwd = "another".into();
        let mut next = result("next", vec![
            other_dir,
            command("next", "cargo fmt", Some(0)),
            command("next", "legacy", Some(0)),
        ]);
        retain_unresolved_commands(&old, &mut next);
        assert_eq!(next.evidence.len(), 5);
        assert_eq!(next.evidence[0].source_invocation_id, "old");
        assert_eq!(next.evidence[0].summary, "cargo test");
        assert_eq!(next.evidence[0].exit_code, None);
        assert_eq!(next.evidence[1].summary, "legacy");
        assert!(next.evidence[1].command_key.is_empty());

        let mut empty = result("latest", vec![]);
        retain_unresolved_commands(&next, &mut empty);
        assert_eq!(empty.evidence.len(), 2);
        let criteria = base_criteria(TaskType::Coding);
        let nodes = [super::super::planner::work_node("work-1", "fix", &criteria, vec![])];
        let results = HashMap::from([("work-1".into(), empty)]);
        let validation = validate_work_results(&criteria, &nodes, &results, &HashMap::new(), &[]);
        assert_eq!(validation.checks[0].status, CheckStatus::Fail);
        assert_eq!(validation.checks[0].responsible_node_ids, ["work-1"]);
    }

    #[test]
    fn t08_cross_invocation_unrelated_success_cannot_cover_failed_invocation() {
        let criteria = base_criteria(TaskType::Coding);
        let outcome = validate(
            &criteria,
            &[
                command("inv-1", "cargo test", Some(1)),
                command("inv-2", "echo deploy ok", Some(0)),
            ],
            &[("reply".into(), "x".into())],
        );
        assert_eq!(outcome.checks[0].status, CheckStatus::Fail);
        assert!(outcome.checks[0].explanation.contains("cargo test"));
    }

    #[test]
    fn t08_trailing_missing_exit_is_fail_and_same_command_success_can_recover() {
        let criteria = base_criteria(TaskType::Coding);
        // 先成功后同一命令缺退出码（超时/中止）：末尾缺退出码 -> Fail。
        let outcome = validate(
            &criteria,
            &[
                command("inv-1", "cargo test", Some(0)),
                command("inv-1", "cargo test", None),
            ],
            &[("reply".into(), "x".into())],
        );
        assert_eq!(outcome.checks[0].status, CheckStatus::Fail);
        assert!(outcome.checks[0].explanation.contains("缺少有效退出码"));

        // 缺退出码后同一命令真实成功 -> 可由成功覆盖。
        let recovered = validate(
            &criteria,
            &[
                command("inv-1", "cargo test", None),
                command("inv-1", "cargo test", Some(0)),
            ],
            &[("reply".into(), "x".into())],
        );
        assert_eq!(
            recovered.checks[0].status,
            CheckStatus::Pass,
            "{}",
            recovered.checks[0].explanation
        );
    }

    #[test]
    fn t08_missing_source_is_unverified_and_blank_log_or_summary_tool_is_not_source() {
        let criteria = base_criteria(TaskType::Research);
        assert_eq!(criteria[0].verification, VerificationKind::SourceCheck);

        // 完全没有来源证据（即使回复自称有来源、有其它工具证据）=> Unverified。
        let no_source = validate(
            &criteria,
            &[evidence("command", Some(0))],
            &[("reply".into(), "来源：某网页，结论可靠".into())],
        );
        assert_eq!(no_source.checks[0].status, CheckStatus::Unverified);
        assert_eq!(
            no_source.required_unverified(&criteria),
            vec!["sources-mapped".to_string()]
        );
        assert_eq!(no_source.required_failures(&criteria), Vec::<String>::new());

        // tool 证据空白 log_ref、空 log_ref、空白 summary 均不算来源。
        for bad in [
            source("tool", "read_file", "   "),
            source("tool", "read_file", ""),
            source("tool", "  ", "段落 3：原文摘录"),
            source("tool", "", ""),
            source("tool", "read_file", "没有路径"),
            source("tool", "list_scheduled_tasks {}", "无计划任务"),
            source("tool", "get_weather 北京", "晴"),
            source("tool_failed", "read_file src/lib.rs", "读取失败"),
            source("source", "https://", "网址无效"),
            source("source", "https://example.com/", "https://example.com/"),
        ] {
            let outcome = validate(
                &criteria,
                std::slice::from_ref(&bad),
                &[("reply".into(), "x".into())],
            );
            assert_eq!(
                outcome.checks[0].status,
                CheckStatus::Unverified,
                "无效来源不应满足 SourceCheck: kind={} summary={:?} log_ref={:?}",
                bad.kind,
                bad.summary,
                bad.log_ref
            );
            assert!(outcome.checks[0].evidence_refs.is_empty());
        }

        // source 证据同样要求定位与日志非空。
        assert_eq!(
            validate(
                &criteria,
                &[source("source", "https://example.com", "  ")],
                &[("reply".into(), "x".into())]
            )
            .checks[0]
                .status,
            CheckStatus::Unverified
        );

        // 带非空 summary 与 log_ref 的 tool / source 才算来源证据。
        let tool_ok = validate(
            &criteria,
            &[source(
                "tool",
                "read_file src/lib.rs",
                "第 10-20 行：原文摘录",
            )],
            &[("reply".into(), "x".into())],
        );
        assert_eq!(tool_ok.checks[0].status, CheckStatus::Pass);
        assert_eq!(tool_ok.checks[0].evidence_refs.len(), 1);
        let source_ok = validate(
            &criteria,
            &[source(
                "source",
                "https://example.com/a",
                "摘录：支持结论的原文",
            )],
            &[("reply".into(), "x".into())],
        );
        assert_eq!(source_ok.checks[0].status, CheckStatus::Pass);
    }

    #[test]
    fn model_review_and_user_are_only_unverified_by_deterministic_validator() {
        let mut criteria = base_criteria(TaskType::Writing);
        criteria[0].verification = VerificationKind::ModelReview;
        criteria.push(AcceptanceCriterion {
            id: "confirm-send".into(),
            requirement: "用户确认发送".into(),
            required: true,
            verification: VerificationKind::User,
            evidence_requirements: vec![],
        });
        let outcome = validate(
            &criteria,
            &[evidence("command", Some(0))],
            &[("reply".into(), "正文".into())],
        );
        assert_eq!(outcome.checks.len(), 2);
        assert!(outcome
            .checks
            .iter()
            .all(|check| check.status == CheckStatus::Unverified));
        assert_eq!(
            outcome.required_unverified(&criteria),
            vec!["cover-request".to_string(), "confirm-send".to_string()]
        );
        assert!(outcome.required_failures(&criteria).is_empty());
        // 解释清楚：确定性验证器不代替模型审核 / 用户确认。
        assert!(outcome.checks[0].explanation.contains("审核"));
        assert!(outcome.checks[1].explanation.contains("用户"));
    }

    #[test]
    fn structural_metadata_only_or_empty_json_artifacts_fail() {
        let criteria = base_criteria(TaskType::Writing);
        for bad in [
            "   \n\t",
            "{}",
            "```json\n{}\n```",
            "```JSON\n[]\n```",
            "```json\n{\"summary\":\"x\"}\n```\n```json\n{\"status\":\"ok\"}\n```",
            "[]",
            "{\"summary\":\"已完成改写\",\"artifacts\":[],\"evidence_notes\":[],\"limitations\":[]}",
            "{\"status\":\"ok\"}",
            "{\"ok\":true,\"success\":true}",
            "```json\n{\"summary\":\"已完成改写\",\"artifacts\":[],\"evidence_notes\":[],\"limitations\":[]}\n```",
            "```json\n{\"status\":\"ok\",\"ok\":true}\n```",
        ] {
            let outcome = validate(&criteria, &[], &[("reply".into(), bad.into())]);
            assert_eq!(
                outcome.checks[0].status, CheckStatus::Fail,
                "仅元数据/空白交付物不应通过结构检查: {bad:?}"
            );
        }

        // 普通正文、带说明文字再附 JSON、含业务字段的 JSON 数据交付物仍算有可见内容。
        for good in [
            "改写后的正文，直接面向用户。",
            "推荐如下：\n```json\n{\"summary\":\"x\",\"artifacts\":[]}\n```",
            "状态说明：\n```json\n{\"status\":\"ok\"}\n```",
            "{\"conclusion\":\"采用方案 A\",\"rows\":[1,2,3]}",
        ] {
            let outcome = validate(&criteria, &[], &[("reply".into(), good.into())]);
            assert_eq!(
                outcome.checks[0].status,
                CheckStatus::Pass,
                "正常正文/数据交付物不应被误判为空: {good:?}"
            );
        }

        // 多交付物中任一为空/仅元数据 -> Fail（沿用“每个交付物都要可核对”的严格语义）。
        let outcome = validate(
            &criteria,
            &[],
            &[
                ("reply".into(), "正文".into()),
                ("appendix".into(), "{\"summary\":\"x\"}".into()),
            ],
        );
        assert_eq!(outcome.checks[0].status, CheckStatus::Fail);
        assert!(outcome.checks[0].explanation.contains("appendix"));
    }
}
