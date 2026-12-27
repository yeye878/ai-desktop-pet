//! Git 节点在独立 worktree 中工作，冻结包含用户未提交内容的基线。
//! 回写前检查本批所有路径，未授权、范围不明或无法核对时仅保留草稿。

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn git_command(base: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(base);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.args(["-c", "core.longpaths=true"]);
    }
    cmd
}

fn run_git(mut cmd: Command, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, String> {
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().map_err(|e| format!("git 不可用：{e}"))?;
    let write = if let Some(data) = input {
        child.stdin.take().unwrap().write_all(data)
    } else {
        Ok(())
    };
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} 失败：{}",
            args,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    write.map_err(|e| e.to_string())?;
    Ok(output.stdout)
}

fn git_raw(base: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    run_git(git_command(base), args, None)
}

fn git(base: &Path, args: &[&str]) -> Result<String, String> {
    String::from_utf8(git_raw(base, args)?)
        .map_err(|_| "Git 输出不是 UTF-8，无法安全识别路径".into())
}

pub fn git_repo_root(base: &Path) -> Option<PathBuf> {
    let out = git(base, &["rev-parse", "--show-toplevel"]).ok()?;
    let trimmed = out.trim_end_matches(['\r', '\n']);
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

pub fn is_git_repo(base: &Path) -> bool {
    git(base, &["rev-parse", "--is-inside-work-tree"])
        .map(|out| out.trim() == "true")
        .unwrap_or(false)
}

fn is_subpath(child: &Path, parent: &Path) -> bool {
    if let (Ok(c), Ok(p)) = (std::fs::canonicalize(child), std::fs::canonicalize(parent)) {
        return c.starts_with(&p);
    }
    child.starts_with(parent)
}

fn parse_nul_paths(bytes: &[u8]) -> Result<Vec<&str>, String> {
    std::str::from_utf8(bytes)
        .map(|s| s.split_terminator('\0').collect())
        .map_err(|_| "文件名不是 UTF-8，无法安全识别路径".into())
}

fn path_key(rel: &str) -> String {
    if cfg!(windows) {
        rel.to_lowercase()
    } else {
        rel.to_owned()
    }
}

// 文件可尚未创建，但已有父目录和文件不能是符号链接或 Windows 重解析点。
fn check_path(root: &Path, rel: &str) -> Result<(), String> {
    let mut path = root.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.eq_ignore_ascii_case(".git")
            || part.contains(['\\', ':'])
            || part.chars().any(char::is_control)
            || (cfg!(windows) && part.ends_with([' ', '.']))
        {
            return Err(format!("无法确认路径边界：{rel}"));
        }
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                #[cfg(windows)]
                let reparse = {
                    use std::os::windows::fs::MetadataExt;
                    metadata.file_attributes() & 0x400 != 0
                };
                #[cfg(not(windows))]
                let reparse = false;
                if reparse || metadata.is_symlink() {
                    return Err(format!("路径含链接或重解析点：{rel}"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("无法核对路径 {rel}：{e}")),
        }
    }
    Ok(())
}

// Git for Windows 启动 worktree 子进程时按 UTF-8 字节限制 GIT_DIR，中文路径也会超限。
fn long_git_path(path: &Path) -> bool {
    cfg!(windows) && path.to_string_lossy().len() > 200
}

// 长运行路径使用同一产物根目录下独立的短目录，仍由唯一 run_id 绑定。
pub fn worktree_path(run_dir: &Path, node_id: &str) -> PathBuf {
    let normal = run_dir.join("worktrees").join(node_id);
    if long_git_path(&normal) {
        if let (Some(run), Some(task)) = (run_dir.file_name(), run_dir.parent()) {
            if run.to_string_lossy().starts_with("run-")
                && task
                    .file_name()
                    .is_some_and(|s| s.to_string_lossy().starts_with("task-"))
            {
                if let Some(root) = task.parent() {
                    return root.join("wt").join(run).join(node_id);
                }
            }
        }
    }
    normal
}

#[derive(Clone)]
pub struct Worktree {
    pub root: PathBuf,
    pub directory: PathBuf,
    baseline: String,
}

fn project_prefix(base: &Path, repo_root: &Path) -> Result<PathBuf, String> {
    let root = repo_root.canonicalize().map_err(|e| e.to_string())?;
    base.canonicalize()
        .map_err(|e| e.to_string())?
        .strip_prefix(root)
        .map(Path::to_path_buf)
        .map_err(|_| "工作目录不在当前 Git 仓库内".into())
}

pub fn prepare_isolated(base: &Path, run_dir: &Path, node_id: &str) -> Result<Worktree, String> {
    let repo_root = git_repo_root(base).ok_or_else(|| "非 Git 仓库".to_string())?;
    let wt = worktree_path(run_dir, node_id);
    if std::fs::symlink_metadata(&wt).is_ok() {
        return Err("候选目录已存在，保留原有内容".into());
    }
    std::fs::create_dir_all(wt.parent().unwrap()).map_err(|e| e.to_string())?;
    let path = wt.to_string_lossy();
    let separate_checkout = long_git_path(&wt);
    let mut add = vec!["worktree", "add", "--detach"];
    if separate_checkout {
        add.push("--no-checkout");
    }
    add.extend([path.as_ref(), "HEAD"]);
    git(&repo_root, &add)?;
    let prepared = (|| {
        if separate_checkout {
            // 缩短后仍超限时，拆开建树和检出，避免 Git 内部子进程的 GIT_DIR 限制。
            // 仅在 add 成功后的新目录运行，显式绑定 .git，禁止向上发现主仓库或继承外部索引。
            let mut checkout = git_command(&wt);
            checkout.env_remove("GIT_INDEX_FILE");
            run_git(
                checkout,
                &[
                    "--git-dir=.git",
                    "--work-tree=.",
                    "read-tree",
                    "-m",
                    "-u",
                    "HEAD",
                ],
                None,
            )?;
        }
        initialize_baseline(base, &repo_root, run_dir, &wt)
    })();
    if prepared.is_err() {
        cleanup(base, &wt);
    }
    prepared
}

fn initialize_baseline(
    base: &Path,
    repo_root: &Path,
    run_dir: &Path,
    wt: &Path,
) -> Result<Worktree, String> {
    let diff = git_raw(
        repo_root,
        &["diff", "--no-ext-diff", "--no-textconv", "--binary", "HEAD"],
    )?;
    if !diff.is_empty() {
        run_git(
            git_command(wt),
            &["apply", "--whitespace=nowarn", "-"],
            Some(&diff),
        )?;
    }
    let untracked = git_raw(
        repo_root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    for rel in parse_nul_paths(&untracked)? {
        let src = repo_root.join(rel);
        if is_subpath(&src, run_dir) || is_subpath(&src, wt.parent().unwrap()) {
            continue;
        }
        check_path(repo_root, rel)?;
        check_path(wt, rel)?;
        if src.is_file() {
            let dst = wt.join(rel);
            std::fs::create_dir_all(dst.parent().unwrap()).map_err(|e| e.to_string())?;
            std::fs::copy(&src, &dst).map_err(|e| e.to_string())?;
        }
    }
    git(wt, &["add", "-A"])?;
    git(
        wt,
        &[
            "-c",
            "user.name=orchestration",
            "-c",
            "user.email=orchestration@local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-verify",
            "--allow-empty",
            "-m",
            "orchestration-baseline",
        ],
    )?;
    let prefix = project_prefix(base, repo_root)?;
    if !prefix.as_os_str().is_empty() {
        check_path(wt, &prefix.to_string_lossy().replace('\\', "/"))?;
    }
    let directory = wt.join(prefix);
    std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    Ok(Worktree {
        root: wt.to_owned(),
        directory,
        baseline: git(wt, &["rev-parse", "HEAD"])?.trim().to_string(),
    })
}

#[derive(Debug)]
pub struct WorktreeChanges {
    node_id: String,
    baseline: String,
    patch: Vec<u8>,
    paths: Vec<String>,
    pub summary: String,
}

impl WorktreeChanges {
    pub fn is_empty(&self) -> bool {
        self.patch.is_empty()
    }

    /// 文件统计仅用于展示。审批绑定的是完整二进制补丁，包含新增文件和删除内容。
    pub fn review_snapshot(&self) -> String {
        let hash = super::artifacts::sha256_hex(&self.patch);
        format!("{} patch_sha256={hash}\n{}", self.node_id, self.summary)
    }

    pub fn verify_current(&self, wt: &Worktree) -> Result<(), String> {
        let current = collect_changes(wt, &self.node_id)?;
        if self.baseline != current.baseline
            || self.patch != current.patch
            || self.paths != current.paths
        {
            return Err(format!("节点 {} 的候选改动已偏离审核快照", self.node_id));
        }
        Ok(())
    }

    /// 各节点的基线可能不同，并且包含用户当时的未提交文件，不能直接拿 HEAD 或真实索引比较。
    /// 用临时索引让 Git 处理换行、过滤器和文件模式。额外检查基线中不存在的新建目标。
    fn verify_base(&self, root: &Path, run_dir: &Path) -> Result<(), MergeFailure> {
        let index = run_dir.join(format!("base-{}.idx", uuid::Uuid::new_v4().simple()));
        let query = |args: &[&str]| {
            let mut cmd = git_command(root);
            cmd.env("GIT_INDEX_FILE", &index).arg("--literal-pathspecs");
            run_git(cmd, args, None)
        };
        let result = (|| {
            query(&["read-tree", "--no-sparse-checkout", &self.baseline])?;
            // 分批限制 Windows 命令行长度。ls-files 不排除忽略文件，避免覆盖同名本地文件。
            for paths in self.paths.chunks(32) {
                let mut diff = vec![
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--name-only",
                    "-z",
                    &self.baseline,
                    "--",
                ];
                diff.extend(paths.iter().map(String::as_str));
                let mut others = vec!["ls-files", "--others", "-z", "--"];
                others.extend(paths.iter().map(String::as_str));
                for args in [diff, others] {
                    let changed = query(&args)?;
                    if let Some(rel) = parse_nul_paths(&changed)?.first() {
                        return Err(MergeFailure {
                            reason: "workspace_base_changed",
                            message: format!(
                                "目标文件 {rel} 已偏离节点 {} 的原始版本，整批改动未应用",
                                self.node_id
                            ),
                        });
                    }
                }
            }
            Ok(())
        })();
        let _ = std::fs::remove_file(index);
        result
    }

    pub fn save_candidate(&self, run_dir: &Path, revision: u32) -> Result<(), String> {
        if self.is_empty() {
            return Ok(());
        }
        let dir = run_dir.join("patches");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建补丁目录失败：{e}"))?;
        std::fs::write(
            dir.join(format!("v{revision}-{}.patch", self.node_id)),
            &self.patch,
        )
        .map_err(|e| format!("保存候选补丁失败：{e}"))
    }
}

pub fn collect_changes(wt: &Worktree, node_id: &str) -> Result<WorktreeChanges, String> {
    // 临时索引同时冻结 tracked 与未跟踪文件，保留工作节点自己的暂存区。
    // 禁用 rename 检测，源路径删除与新路径创建必须分别通过范围检查。
    let index = wt.root.with_file_name(format!("{node_id}.idx"));
    let snapshot = |args: &[&str]| {
        let mut cmd = git_command(&wt.root);
        cmd.env("GIT_INDEX_FILE", &index);
        run_git(cmd, args, None)
    };
    let result = (|| {
        snapshot(&["read-tree", &wt.baseline])?;
        snapshot(&["add", "-A"])?;
        let changes = |format: &[&str]| {
            let mut args = vec![
                "diff",
                "--cached",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
            ];
            args.extend_from_slice(format);
            args.push(&wt.baseline);
            snapshot(&args)
        };
        let raw = changes(&["--name-only", "-z"])?;
        let mut paths = Vec::new();
        for path in parse_nul_paths(&raw)? {
            check_path(&wt.root, path)?;
            paths.push(path.to_string());
        }
        let patch = changes(&["--binary", "--src-prefix=a/", "--dst-prefix=b/"])?;
        if patch.is_empty() != paths.is_empty() {
            return Err("候选文件与补丁不一致，无法自动回写".into());
        }
        let summary = String::from_utf8_lossy(&changes(&["--stat"])?)
            .trim()
            .to_string();
        Ok(WorktreeChanges {
            node_id: node_id.into(),
            baseline: wt.baseline.clone(),
            patch,
            paths,
            summary,
        })
    })();
    let _ = std::fs::remove_file(index);
    result
}

#[derive(Debug)]
pub struct MergeFailure {
    pub reason: &'static str,
    pub message: String,
}

impl From<String> for MergeFailure {
    fn from(message: String) -> Self {
        Self {
            reason: "workspace_merge_failed",
            message,
        }
    }
}

fn covers_path(scopes: &[String], rel: &str) -> bool {
    let target = path_key(rel);
    scopes
        .iter()
        .filter_map(|s| super::planner::normalize_scope_path(s))
        .any(|s| {
            // 模型只写 "." 不能自动取得整个仓库的写权限。
            s != "." && Path::new(&target).starts_with(path_key(&s))
        })
}

pub fn apply_changes_to_base(
    base: &Path,
    run_dir: &Path,
    changes: &[(WorktreeChanges, &[String])],
    allow_apply: bool,
) -> Result<usize, MergeFailure> {
    let count = changes
        .iter()
        .filter(|(change, _)| !change.is_empty())
        .count();
    if count == 0 {
        return Ok(0);
    }
    let repo_root = git_repo_root(base).ok_or_else(|| "非 Git 仓库".to_string())?;
    let prefix = project_prefix(base, &repo_root)?;
    let patches = run_dir.join("patches");
    std::fs::create_dir_all(&patches).map_err(|e| format!("创建补丁目录失败：{e}"))?;
    for (node, _) in changes {
        if !node.is_empty() {
            std::fs::write(patches.join(format!("{}.patch", node.node_id)), &node.patch)
                .map_err(|e| format!("保存补丁失败：{e}"))?;
        }
    }
    let mut seen = HashMap::new();
    let mut batch = Vec::new();
    for (node, scopes) in changes {
        for rel in &node.paths {
            check_path(&repo_root, rel)?;
            let local = Path::new(rel)
                .strip_prefix(&prefix)
                .ok()
                .and_then(Path::to_str);
            if !local.is_some_and(|p| covers_path(scopes, p)) {
                return Err(MergeFailure {
                    reason: "workspace_scope_violation",
                    message: format!(
                        "节点 {} 的文件 {rel} 超出声明写入范围，整批改动未应用",
                        node.node_id
                    ),
                });
            }
            if let Some(other) = seen.insert(path_key(rel), &node.node_id) {
                return Err(format!(
                    "节点 {other} 与 {} 修改同一文件 {rel} 产生冲突",
                    node.node_id
                )
                .into());
            }
        }
        batch.extend_from_slice(&node.patch);
    }
    if !allow_apply {
        return Err(MergeFailure {
            reason: "workspace_apply_disabled",
            message: "当前未开启自动回写，已保留候选工作树与补丁".into(),
        });
    }
    // git apply --check 允许目标文件在补丁上下文之外发生变化，另行核对每个节点的完整基线。
    let check = run_git(
        git_command(&repo_root),
        &["apply", "--check", "--whitespace=nowarn", "-"],
        Some(&batch),
    );
    for (node, _) in changes {
        if !node.is_empty() {
            node.verify_base(&repo_root, run_dir)?;
        }
    }
    check?;
    // 只应用经检查的同一份内存补丁，避免再次从候选目录读取可变内容。
    run_git(
        git_command(&repo_root),
        &["apply", "--whitespace=nowarn", "-"],
        Some(&batch),
    )?;
    Ok(count)
}

/// 非 Git 任务的独立输出目录。
pub fn scratch_dir(run_dir: &Path, node_id: &str) -> PathBuf {
    run_dir.join("scratch").join(node_id)
}

pub fn cleanup(base: &Path, wt: &Path) {
    let repo_root = git_repo_root(base).unwrap_or_else(|| base.to_path_buf());
    if wt.exists() {
        let _ = git(
            &repo_root,
            &["worktree", "remove", "--force", &wt.to_string_lossy()],
        );
        if wt.exists() {
            let _ = std::fs::remove_dir_all(wt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("orch-ws-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn non_git_base_fails_isolation() {
        let dir = temp_dir("nongit");
        assert!(prepare_isolated(&dir, &dir.join("run"), "work-1").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktree_includes_uncommitted_and_untracked() {
        let base = temp_dir("git");
        let run = |args: &[&str]| git(&base, args).unwrap();
        run(&["init", "-q"]);
        run(&["config", "user.email", "qa@test"]);
        run(&["config", "user.name", "qa"]);
        std::fs::write(base.join("a.txt"), "v1").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-q", "-m", "init"]);
        // 未提交 tracked 改动 + untracked 文件。
        std::fs::write(base.join("a.txt"), "v2-uncommitted").unwrap();
        std::fs::write(base.join("new.txt"), "untracked").unwrap();
        let run_dir = base.join("run");
        let wt = prepare_isolated(&base, &run_dir, "work-1").unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.root.join("a.txt")).unwrap(),
            "v2-uncommitted"
        );
        assert_eq!(
            std::fs::read_to_string(wt.root.join("new.txt")).unwrap(),
            "untracked"
        );
        // 用户工作区不被隔离过程改动。
        assert_eq!(
            std::fs::read_to_string(base.join("a.txt")).unwrap(),
            "v2-uncommitted"
        );
        // 刚初始化完毕且无额外修改时，collect_changes 应为空（不把基线算作变更）。
        let initial = collect_changes(&wt, "work-1").unwrap();
        assert!(
            initial.is_empty(),
            "baseline should not look like changes: {:?}",
            initial.summary
        );
        cleanup(&base, &wt.root);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn collect_and_apply_changes_merges_edits_and_new_files_into_base() {
        let base = temp_dir("merge");
        let run = |args: &[&str]| git(&base, args).unwrap();
        run(&["init", "-q"]);
        run(&["config", "user.email", "qa@test"]);
        run(&["config", "user.name", "qa"]);
        std::fs::write(base.join("a.txt"), "a-v1\n").unwrap();
        std::fs::write(base.join("b.txt"), "b-v1\n").unwrap();
        run(&["add", "a.txt", "b.txt"]);
        run(&["commit", "-q", "-m", "init"]);
        // 主工作区已有未提交修改
        std::fs::write(base.join("a.txt"), "a-v2-dirty\n").unwrap();

        let run_dir = temp_dir("merge-run");
        let wt1 = prepare_isolated(&base, &run_dir, "work-1").unwrap();
        let wt2 = prepare_isolated(&base, &run_dir, "work-2").unwrap();

        // work-1 在未提交基础上继续修改 a.txt 并新增中文文件名文件
        std::fs::write(wt1.root.join("a.txt"), "a-v3-worker\n").unwrap();
        std::fs::create_dir_all(wt1.root.join("docs")).unwrap();
        std::fs::write(wt1.root.join("docs").join("说明.md"), "新增说明").unwrap();
        // work-2 修改 b.txt 并新增文件
        std::fs::write(wt2.root.join("b.txt"), "b-v2-worker\n").unwrap();
        std::fs::write(wt2.root.join("extra.txt"), "extra").unwrap();

        let c1 = collect_changes(&wt1, "work-1").unwrap();
        let c2 = collect_changes(&wt2, "work-2").unwrap();
        assert!(!c1.is_empty());
        assert!(!c2.is_empty());

        let applied = apply_changes_to_base(
            &base,
            &run_dir,
            &[
                (c1, &["a.txt".into(), "docs".into()]),
                (c2, &["b.txt".into(), "extra.txt".into()]),
            ],
            true,
        )
        .unwrap();
        assert_eq!(applied, 2);
        assert_eq!(
            std::fs::read_to_string(base.join("a.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "a-v3-worker\n"
        );
        assert_eq!(
            std::fs::read_to_string(base.join("b.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "b-v2-worker\n"
        );
        assert_eq!(
            std::fs::read_to_string(base.join("docs").join("说明.md")).unwrap(),
            "新增说明"
        );
        assert_eq!(
            std::fs::read_to_string(base.join("extra.txt")).unwrap(),
            "extra"
        );

        cleanup(&base, &wt1.root);
        cleanup(&base, &wt2.root);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&run_dir);
    }

    #[test]
    fn non_overlapping_base_edit_blocks_the_whole_batch_and_preserves_the_real_index() {
        let base = temp_dir("drift");
        let run_dir = temp_dir("drift-out");
        let run = |args: &[&str]| git(&base, args).unwrap();
        run(&["init", "-q"]);
        run(&["config", "user.email", "qa@test"]);
        run(&["config", "user.name", "qa"]);
        let tracked = base.join("note[1].txt");
        let draft = base.join("draft.txt");
        std::fs::write(&tracked, "original\n").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "init"]);
        std::fs::write(&tracked, "staged\n").unwrap();
        run(&["add", "-A"]);
        let original_index = std::fs::read(base.join(".git/index")).unwrap();
        let baseline = "first\n2\n3\n4\n5\n6\n7\n8\n9\nlast\n";
        std::fs::write(&tracked, baseline).unwrap();
        std::fs::write(&draft, "untracked\n").unwrap();
        let first = prepare_isolated(&base, &run_dir, "work-1").unwrap();
        let second = prepare_isolated(&base, &run_dir, "work-2").unwrap();
        std::fs::write(first.root.join("draft.txt"), "done\n").unwrap();
        let proposal = baseline.replace("first", "worker");
        std::fs::write(second.root.join("note[1].txt"), &proposal).unwrap();
        std::fs::write(second.root.join("new.txt"), "candidate\n").unwrap();
        let first_scope = ["draft.txt".into()];
        let second_scope = ["note[1].txt".into(), "new.txt".into()];
        let batch = [
            (collect_changes(&first, "work-1").unwrap(), &first_scope[..]),
            (
                collect_changes(&second, "work-2").unwrap(),
                &second_scope[..],
            ),
        ];
        let apply = || apply_changes_to_base(&base, &run_dir, &batch, true);
        let drift = baseline.replace("last", "user");
        std::fs::write(&tracked, &drift).unwrap();
        // 补丁本身仍能干净应用，只有整份目标文件的基线比较能发现尾行已变。
        run_git(
            git_command(&base),
            &["apply", "--check", "-"],
            Some(&batch[1].0.patch),
        )
        .unwrap();
        assert_eq!(apply().unwrap_err().reason, "workspace_base_changed");
        assert_eq!(std::fs::read_to_string(&tracked).unwrap(), drift);
        assert_eq!(std::fs::read_to_string(&draft).unwrap(), "untracked\n");
        assert!(!base.join("new.txt").exists());
        std::fs::write(&tracked, baseline).unwrap();
        std::fs::write(base.join("new.txt"), "user content").unwrap();
        assert_eq!(apply().unwrap_err().reason, "workspace_base_changed");
        assert_eq!(
            std::fs::read_to_string(base.join("new.txt")).unwrap(),
            "user content"
        );
        std::fs::remove_file(base.join("new.txt")).unwrap();
        // 存在通配符时也只检查目标文件，其他文件改动不应阻塞合并。
        std::fs::write(base.join("note1.txt"), "unrelated").unwrap();
        assert_eq!(apply().unwrap(), 2);
        assert_eq!(
            std::fs::read_to_string(&tracked)
                .unwrap()
                .replace("\r\n", "\n"),
            proposal
        );
        assert_eq!(std::fs::read_to_string(&draft).unwrap().trim(), "done");
        assert_eq!(
            std::fs::read_to_string(base.join("note1.txt")).unwrap(),
            "unrelated"
        );
        assert_eq!(
            std::fs::read(base.join(".git/index")).unwrap(),
            original_index
        );
        cleanup(&base, &first.root);
        cleanup(&base, &second.root);
        let _ = std::fs::remove_dir_all(base);
        let _ = std::fs::remove_dir_all(run_dir);
    }

    #[test]
    fn conflicting_changes_abort_without_corrupting_base_and_save_patches() {
        let base = temp_dir("conflict");
        let run = |args: &[&str]| git(&base, args).unwrap();
        run(&["init", "-q"]);
        run(&["config", "user.email", "qa@test"]);
        run(&["config", "user.name", "qa"]);
        std::fs::write(base.join("shared.txt"), "line1\nline2\n").unwrap();
        run(&["add", "shared.txt"]);
        run(&["commit", "-q", "-m", "init"]);

        let run_dir = temp_dir("conflict-run");
        let wt1 = prepare_isolated(&base, &run_dir, "work-1").unwrap();
        let wt2 = prepare_isolated(&base, &run_dir, "work-2").unwrap();

        std::fs::write(wt1.root.join("shared.txt"), "worker1\nline2\n").unwrap();
        std::fs::write(wt2.root.join("shared.txt"), "worker2\nline2\n").unwrap();

        let c1 = collect_changes(&wt1, "work-1").unwrap();
        let c2 = collect_changes(&wt2, "work-2").unwrap();

        let err = apply_changes_to_base(
            &base,
            &run_dir,
            &[(c1, &["shared.txt".into()]), (c2, &["shared.txt".into()])],
            true,
        )
        .unwrap_err();
        assert!(err.message.contains("冲突"), "unexpected error: {err:?}");
        // 主工作区未被部分破坏
        assert_eq!(
            std::fs::read_to_string(base.join("shared.txt")).unwrap(),
            "line1\nline2\n"
        );
        assert!(run_dir.join("patches").join("work-1.patch").is_file());
        assert!(run_dir.join("patches").join("work-2.patch").is_file());

        cleanup(&base, &wt1.root);
        cleanup(&base, &wt2.root);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&run_dir);
    }

    #[test]
    fn write_scope_matches_components_and_never_grants_the_root() {
        let scopes = vec!["src/app".to_owned(), "docs\\说明.md".to_owned()];
        assert!(covers_path(&scopes, "src/app/lib.rs"));
        assert!(covers_path(&scopes, "docs/说明.md"));
        assert!(!covers_path(&scopes, "src/app-old/lib.rs"));
        assert!(!covers_path(&[".".into()], "README.md"));
        assert!(!covers_path(&[], "README.md"));
        assert_eq!(covers_path(&scopes, "SRC/app/lib.rs"), cfg!(windows));
    }

    #[test]
    fn batch_rejects_rename_source_outside_scope_and_disabled_apply() {
        let base = temp_dir("bounds");
        let run_dir = temp_dir("bounds-out");
        let run = |args: &[&str]| git(&base, args).unwrap();
        run(&["init", "-q"]);
        run(&["config", "user.email", "qa@test"]);
        run(&["config", "user.name", "qa"]);
        std::fs::write(base.join("keep.txt"), "unchanged").unwrap();
        std::fs::write(base.join("move.txt"), "moved").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "init"]);

        let first = prepare_isolated(&base, &run_dir, "work-1").unwrap();
        let second = prepare_isolated(&base, &run_dir, "work-2").unwrap();
        std::fs::write(first.root.join("keep.txt"), "pending").unwrap();
        std::fs::rename(second.root.join("move.txt"), second.root.join("new.txt")).unwrap();
        let check = |enabled, scope: &[String]| {
            let c1 = collect_changes(&first, "work-1").unwrap();
            let c2 = collect_changes(&second, "work-2").unwrap();
            apply_changes_to_base(
                &base,
                &run_dir,
                &[(c1, &["keep.txt".into()]), (c2, scope)],
                enabled,
            )
        };
        let err = check(true, &["new.txt".into()]).unwrap_err();
        assert_eq!(err.reason, "workspace_scope_violation");
        let disabled = check(false, &["new.txt".into(), "move.txt".into()]).unwrap_err();
        assert_eq!(disabled.reason, "workspace_apply_disabled");
        assert_eq!(
            std::fs::read_to_string(base.join("keep.txt")).unwrap(),
            "unchanged"
        );
        assert!(base.join("move.txt").exists());
        assert!(!base.join("new.txt").exists());
        assert!(run_dir.join("patches/work-2.patch").is_file());
        cleanup(&base, &first.root);
        cleanup(&base, &second.root);
        let _ = std::fs::remove_dir_all(base);
        let _ = std::fs::remove_dir_all(run_dir);
    }

    #[test]
    fn windows_long_worktree_paths_keep_per_run_isolation() {
        let base = PathBuf::from("b".repeat(135));
        let task = base.join(format!("task-{}", "a".repeat(32)));
        let first = task.join(format!("run-{}", "b".repeat(32)));
        let second = task.join(format!("run-{}", "c".repeat(32)));
        let path = worktree_path(&first, "work-1");
        assert!(path.starts_with(&base));
        assert_ne!(path, worktree_path(&second, "work-1"));
        if cfg!(windows) {
            assert!(!long_git_path(&path));
            let chinese = PathBuf::from("测".repeat(46))
                .join(format!("task-{}", "a".repeat(32)))
                .join(format!("run-{}", "b".repeat(32)));
            assert!(!long_git_path(&worktree_path(&chinese, "work-1")));
            assert!(!worktree_path(&chinese, "work-1").starts_with(&chinese));
        }
    }

    #[cfg(windows)]
    #[test]
    fn long_unicode_worktree_checks_out_files_without_touching_the_main_index() {
        let base = temp_dir("win");
        let run = |args: &[&str]| git(&base, args).unwrap();
        run(&["init", "-q"]);
        run(&["config", "user.email", "qa@test"]);
        run(&["config", "user.name", "qa"]);
        run(&["config", "commit.gpgsign", "false"]);
        let file = base.join("a.txt");
        std::fs::write(&file, "initial\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-qm", "init"]);
        std::fs::write(&file, "staged\n").unwrap();
        run(&["add", "a.txt"]);
        let index = std::fs::read(base.join(".git/index")).unwrap();
        // 即使测试环境 TEMP 很短，也让缩短后的工作树路径超过 Git 的内部限制。
        let padding = 180usize
            .saturating_sub(base.to_string_lossy().len())
            .div_ceil(3);
        let run_dir = base
            .join("测".repeat(padding))
            .join(format!("task-{}", "a".repeat(32)))
            .join(format!("run-{}", "b".repeat(32)));
        let wt = prepare_isolated(&base, &run_dir, "work-1").unwrap();
        assert!(long_git_path(&wt.root));
        assert_eq!(
            std::fs::read_to_string(wt.root.join("a.txt"))
                .unwrap()
                .trim(),
            "staged"
        );
        assert!(collect_changes(&wt, "work-1").unwrap().is_empty());
        std::fs::write(wt.root.join("a.txt"), "proposal\n").unwrap();
        assert_eq!(collect_changes(&wt, "work-1").unwrap().paths, ["a.txt"]);
        cleanup(&base, &wt.root);
        assert!(!wt.root.exists());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "staged\n");
        assert_eq!(std::fs::read(base.join(".git/index")).unwrap(), index);
        let _ = std::fs::remove_dir_all(base);
    }
}
