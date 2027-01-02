//! 构建期 commit 的解析：`build.rs` 编进构建脚本，lib 侧只在测试里编译
//! （`src/lib.rs` 的 `#[path]` 引入）—— 三档顺序与取舍因此能被 `cargo test` 覆盖，
//! 而构建脚本本身不在测试与覆盖率面内。
//!
//! 三档来源按**显式程度**排序：CI 注入的 `WING_COMMIT_HASH` → 有 git 的构建
//! （`git rev-parse`）→ `build_commit` 文件。文件档只为 manylinux 存在：maturin 在
//! Docker 里构建，宿主 step 的 env 不进容器、镜像也不带 git，另两条路会同时断。
//! 它排在 git **之后**：一份陈旧的、被 gitignore 藏起来的输入绝不能盖住仓库真实的
//! HEAD（静默的假 hash 比 `unknown` 危险）。

use std::path::{Path, PathBuf};

/// 构建输入文件名（`crates/wing/build_commit`，gitignore；发布 workflow 在构建前写入）。
pub(crate) const COMMIT_FILE: &str = "build_commit";

/// 三档全断时的哨兵。与 `cmd::status::NO_HASH` 同值但不同层：本模块也编进构建脚本
/// （不链接本 crate），共享不了常量。
pub(crate) const NO_COMMIT: &str = "unknown";

/// 一行 commit 的读取（缺失、不可读、空白都算没有）。
pub(crate) fn read_commit_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    non_empty(&text)
}

/// Git 目录中应由 Cargo 监听的路径，无法确认布局时保留目录级监听。
/// 精确结果始终包含当前 worktree 的 HEAD，保守回退可能暂时保留更多监听开销。
pub(crate) fn git_watch_paths(git_dir: Option<&Path>, common_dir: Option<&Path>) -> Vec<PathBuf> {
    let fallback_dirs = unique_dirs(git_dir, common_dir);
    let Some(git_dir) = git_dir else {
        return directory_watch_paths(&fallback_dirs);
    };

    let head = git_dir.join("HEAD");
    let Some(head_contents) = regular_file_contents(&head) else {
        return directory_watch_paths(&fallback_dirs);
    };
    let head_contents = head_contents.trim();

    if is_object_id(head_contents) {
        return vec![head];
    }

    let Some(reference) = direct_branch_ref(head_contents) else {
        return directory_watch_paths(&fallback_dirs);
    };
    let Some(common_dir) = common_dir else {
        return directory_watch_paths(&fallback_dirs);
    };
    let reference_path = common_dir.join(reference);
    let Some(reference_contents) = regular_file_contents(&reference_path) else {
        return directory_watch_paths(&fallback_dirs);
    };
    if !is_object_id(reference_contents.trim()) {
        return directory_watch_paths(&fallback_dirs);
    }

    vec![head, reference_path]
}

fn unique_dirs(git_dir: Option<&Path>, common_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in [git_dir, common_dir].into_iter().flatten() {
        if !dirs.iter().any(|existing| existing == dir) {
            dirs.push(dir.to_path_buf());
        }
    }
    dirs
}

fn directory_watch_paths(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for dir in dirs {
        for name in ["HEAD", "refs", "packed-refs", "reftable"] {
            let path = dir.join(name);
            if path.exists() && !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}

fn regular_file_contents(path: &Path) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn direct_branch_ref(value: &str) -> Option<&str> {
    let reference = value.strip_prefix("ref: ")?;
    let mut components = reference.split('/');
    if components.next()? != "refs" || components.next()? != "heads" {
        return None;
    }
    let branch_components: Vec<_> = components.collect();
    if branch_components.is_empty()
        || branch_components
            .iter()
            .any(|component| component.is_empty() || *component == "." || *component == "..")
    {
        return None;
    }
    Some(reference)
}

/// 三档来源的决策：`env` → `git` → `file`，全空时 [`NO_COMMIT`]；结果截到 7 位。
pub(crate) fn resolve(env: Option<&str>, git: Option<&str>, file: Option<&str>) -> String {
    [env, git, file]
        .into_iter()
        .flatten()
        .find_map(non_empty)
        .map(|commit| commit.chars().take(7).collect())
        .unwrap_or_else(|| NO_COMMIT.to_string())
}

fn non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "wing-build-meta-{}-{}-{label}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn env_wins_over_git_and_file() {
        assert_eq!(
            resolve(Some("envc0de"), Some("git0c0d"), Some("file000")),
            "envc0de"
        );
    }

    #[test]
    fn a_stale_file_never_shadows_the_repository_head() {
        // 文件被 gitignore 藏着：若它排在 git 之前，一次误写的残留会让二进制永久
        // 报那个 hash，且 `git status` 看不见。
        assert_eq!(resolve(None, Some("git0c0d"), Some("file000")), "git0c0d");
    }

    #[test]
    fn the_file_is_the_last_resort_for_builds_without_git() {
        assert_eq!(resolve(None, None, Some("file000")), "file000");
    }

    #[test]
    fn blank_sources_are_skipped() {
        assert_eq!(resolve(Some("   "), None, Some(" file01 ")), "file01");
        assert_eq!(resolve(Some(""), Some("\t"), Some("\n")), NO_COMMIT);
    }

    #[test]
    fn commits_are_truncated_to_seven_chars() {
        assert_eq!(resolve(Some("0123456789abcdef"), None, None), "0123456");
        assert_eq!(resolve(Some("abc"), None, None), "abc");
    }

    #[test]
    fn non_ascii_input_does_not_split_a_character() {
        assert_eq!(resolve(Some("发版构建abcdef"), None, None), "发版构建abc");
    }

    #[test]
    fn nothing_resolved_reports_unknown() {
        assert_eq!(resolve(None, None, None), NO_COMMIT);
    }

    #[test]
    fn the_commit_file_is_read_trimmed_and_blank_means_absent() {
        let dir = test_dir("commit-file");
        let path = dir.join(COMMIT_FILE);

        std::fs::write(&path, "a1b2c3d4e5f6\n").unwrap();
        assert_eq!(read_commit_file(&path).as_deref(), Some("a1b2c3d4e5f6"));

        std::fs::write(&path, "  \n").unwrap();
        assert_eq!(read_commit_file(&path), None);

        std::fs::remove_file(&path).unwrap();
        assert_eq!(read_commit_file(&path), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn detached_head_uses_only_the_worktree_head() {
        let dir = test_dir("detached");
        let head = dir.join("HEAD");
        std::fs::write(&head, "0123456789abcdef0123456789abcdef01234567\n").unwrap();

        assert_eq!(git_watch_paths(Some(&dir), Some(&dir)), vec![head.clone()]);

        std::fs::write(
            &head,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n",
        )
        .unwrap();
        assert_eq!(git_watch_paths(Some(&dir), Some(&dir)), vec![head]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn loose_branch_uses_the_complete_nested_reference_path() {
        let worktree = test_dir("loose-worktree");
        let common = test_dir("loose common");
        let head = worktree.join("HEAD");
        let reference = common.join("refs/heads/team/feature");
        std::fs::create_dir_all(reference.parent().unwrap()).unwrap();
        std::fs::write(&head, "ref: refs/heads/team/feature\n").unwrap();
        std::fs::write(&reference, "0123456789abcdef0123456789abcdef01234567\n").unwrap();

        assert_eq!(
            git_watch_paths(Some(&worktree), Some(&common)),
            vec![head, reference]
        );
        std::fs::remove_dir_all(worktree).unwrap();
        std::fs::remove_dir_all(common).unwrap();
    }

    #[test]
    fn uncertain_layout_falls_back_and_recovers_after_a_loose_ref_returns() {
        let worktree = test_dir("round-trip-worktree");
        let common = test_dir("round-trip-common");
        let head = worktree.join("HEAD");
        let refs = common.join("refs");
        let reference = common.join("refs/heads/feature");
        let packed_refs = common.join("packed-refs");
        std::fs::create_dir_all(reference.parent().unwrap()).unwrap();
        std::fs::write(&head, "ref: refs/heads/feature\n").unwrap();
        std::fs::write(
            &packed_refs,
            "# packed-refs with: peeled\n0123456789abcdef0123456789abcdef01234567 refs/heads/feature\n",
        )
        .unwrap();

        assert_eq!(
            git_watch_paths(Some(&worktree), Some(&common)),
            vec![head.clone(), refs, packed_refs.clone()]
        );

        std::fs::write(&reference, "fedcba9876543210fedcba9876543210fedcba98\n").unwrap();
        assert_eq!(
            git_watch_paths(Some(&worktree), Some(&common)),
            vec![head, reference]
        );
        std::fs::remove_dir_all(worktree).unwrap();
        std::fs::remove_dir_all(common).unwrap();
    }

    #[test]
    fn reftable_storage_is_kept_in_the_conservative_fallback() {
        let worktree = test_dir("reftable-worktree");
        let common = test_dir("reftable-common");
        let head = worktree.join("HEAD");
        let refs = common.join("refs");
        let reftable = common.join("reftable");
        std::fs::create_dir_all(&refs).unwrap();
        std::fs::create_dir_all(&reftable).unwrap();
        std::fs::write(&head, "ref: refs/heads/feature\n").unwrap();
        std::fs::write(reftable.join("tables.list"), "000000000001-0.ref\n").unwrap();

        assert_eq!(
            git_watch_paths(Some(&worktree), Some(&common)),
            vec![head, refs, reftable]
        );
        std::fs::remove_dir_all(worktree).unwrap();
        std::fs::remove_dir_all(common).unwrap();
    }

    #[test]
    fn invalid_inputs_fall_back_to_directory_listeners() {
        let worktree = test_dir("fallback-worktree");
        let common = test_dir("fallback-common");
        let head = worktree.join("HEAD");
        let refs = common.join("refs");
        let packed_refs = common.join("packed-refs");
        std::fs::create_dir_all(&refs).unwrap();
        std::fs::write(&head, "ref: refs/heads/feature\n").unwrap();
        std::fs::write(&packed_refs, "# packed\n").unwrap();
        let reference = common.join("refs/heads/feature");
        std::fs::create_dir_all(reference.parent().unwrap()).unwrap();
        std::fs::write(&reference, "ref: refs/heads/other\n").unwrap();

        assert_eq!(
            git_watch_paths(Some(&worktree), Some(&common)),
            vec![head.clone(), refs.clone(), packed_refs.clone()]
        );

        std::fs::write(&reference, "not-an-object-id\n").unwrap();
        std::fs::remove_file(&head).unwrap();
        std::fs::write(&head, "not-an-object-id\n").unwrap();
        assert_eq!(
            git_watch_paths(Some(&worktree), Some(&common)),
            vec![head.clone(), refs.clone(), packed_refs.clone()]
        );

        for contents in [
            "ref: refs/heads/../../etc/passwd\n",
            "ref: refs/heads/a//b\n",
            "ref: refs/tags/v1\n",
        ] {
            std::fs::write(&head, contents).unwrap();
            assert_eq!(
                git_watch_paths(Some(&worktree), Some(&common)),
                vec![head.clone(), refs.clone(), packed_refs.clone()]
            );
        }

        let directory_ref = common.join("refs/heads/directory");
        std::fs::create_dir(&directory_ref).unwrap();
        std::fs::write(&head, "ref: refs/heads/directory\n").unwrap();
        assert_eq!(
            git_watch_paths(Some(&worktree), Some(&common)),
            vec![head, refs, packed_refs]
        );
        std::fs::remove_dir_all(worktree).unwrap();
        std::fs::remove_dir_all(common).unwrap();
    }

    #[test]
    fn missing_git_directories_have_no_watch_paths() {
        assert!(git_watch_paths(None, None).is_empty());
    }
}
