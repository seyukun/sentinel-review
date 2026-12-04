use std::{
    io::Read,
    ops::Range,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};

// Gitの標準出力のサイズ上限
const STDOUT_LIMIT: usize = 512 * 1024;

// 解決済みコミットと差分
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) struct Change {
    pub(crate) base: String,
    pub(crate) head: String,
    pub(crate) patch: String,
}

// マージベースから指定コミットまでの差分取得
pub(crate) fn committed_diff(repo: &Path, base: &str, head: &str) -> Result<Change> {
    let base = resolve_commit(repo, base).context("could not resolve base ref")?;
    let head = resolve_commit(repo, head).context("could not resolve head ref")?;

    let patch = git_stdout(
        diff_command(repo, &head).args(["--merge-base", &base, &head, "--"]),
        "diff --merge-base",
    )?;
    Ok(Change { base, head, patch })
}

// スレッド作成時のコミットから現在までの対象ファイルの変更だけを取得
pub(crate) fn thread_patch(repo: &Path, reviewed: &str, head: &str, path: &str) -> Result<String> {
    ensure!(
        is_commit_id(reviewed) && is_commit_id(head),
        "invalid commit ID"
    );
    ensure!(
        !path.split('/').any(|part| matches!(part, "" | "." | "..")),
        "invalid review thread path"
    );
    if reviewed == head {
        return Ok(String::new());
    }
    let ancestor = git(repo)
        .args(["merge-base", "--is-ancestor", reviewed, head])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("could not check the thread's reviewed commit")?;
    ensure!(
        ancestor.success(),
        "thread commit is not an available ancestor"
    );
    // GitHubのパスは、CLIの起動位置にかかわらずリポジトリ直下からの相対パス。
    let mut command = diff_command(repo, head);
    for name in [
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        command.env_remove(name);
    }
    let patch = git_stdout(
        command.args([
            "--diff-filter=M",
            reviewed,
            head,
            "--",
            &format!(":(top,literal){path}"),
        ]),
        "diff for review thread",
    )?;
    ensure!(
        patch
            .lines()
            .filter(|line| line.starts_with("diff --git "))
            .take(2)
            .count()
            <= 1,
        "review thread patch spans multiple files"
    );
    Ok(patch)
}

fn diff_command(repo: &Path, head: &str) -> Command {
    let mut command = git(repo);
    // `head` の属性指定による未コミットの `.gitattributes` の影響回避
    command.arg(format!("--attr-source={head}")).args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-relative",
        "--no-renames",
        "--submodule=short",
        "--ignore-submodules=none",
        "--unified=3",
        "--inter-hunk-context=0",
        "--default-prefix",
    ]);
    command
}

// 前後両側の範囲を持つ完全な統合差分ヘッダーの解析
pub(crate) fn hunk_ranges(header: &str) -> Option<(Range<u64>, Range<u64>)> {
    let (old, rest) = header.strip_prefix("@@ -")?.split_once(" +")?;
    let (new, section) = rest.split_once(" @@")?;
    if !section.is_empty() && !section.starts_with(' ') {
        return None;
    }
    Some((line_range(old)?, line_range(new)?))
}

// 省略可能な行数と空範囲の基点を考慮した行範囲の変換
fn line_range(range: &str) -> Option<Range<u64>> {
    let (start, count) = range.split_once(',').unwrap_or((range, "1"));
    if !start
        .bytes()
        .chain(count.bytes())
        .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut start: u64 = start.parse().ok()?;
    let count = count.parse().ok()?;
    if count == 0 {
        start = start.checked_add(1)?;
    }
    if start == 0 {
        return None;
    }
    Some(start..start.checked_add(count)?)
}

// Git参照の解決とコミットIDの検証
fn resolve_commit(repo: &Path, reference: &str) -> Result<String> {
    ensure!(!reference.is_empty(), "ref must not be empty");
    let output = git_stdout(
        git(repo)
            .args(["rev-parse", "--verify", "--end-of-options"])
            .arg(format!("{reference}^{{commit}}")),
        "rev-parse",
    )?;
    let oid = output.trim_end_matches(['\r', '\n']);
    ensure!(
        is_commit_id(oid),
        "git rev-parse did not return a commit ID"
    );
    Ok(oid.to_owned())
}

// SHA-1とSHA-256のコミットIDの形式検証
pub(crate) fn is_commit_id(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

// 環境の影響を抑えたGitコマンドの構築
fn git(repo: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(repo)
        .args([
            "--no-pager",
            "--no-replace-objects",
            "--no-lazy-fetch",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotePath=true",
        ])
        .env_remove("GIT_DIFF_OPTS");
    command
}

// Gitの実行と上限付きのUTF-8出力取得
fn git_stdout(command: &mut Command, operation: &str) -> Result<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // shortcut: Gitの標準エラーの破棄、診断拡張時の取得上限とエスケープ
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("could not start git {operation}"))?;

    // 標準出力の上限付き読み取りと異常時の停止
    let mut output = Vec::with_capacity(STDOUT_LIMIT);
    let result = child
        .stdout
        .take()
        .expect("Git stdout was piped")
        .take(STDOUT_LIMIT as u64)
        .read_to_end(&mut output);
    let at_limit = output.len() == STDOUT_LIMIT;
    if at_limit || result.is_err() {
        let _ = child.kill();
    }

    // 子プロセスの回収と出力の検証
    let status = child
        .wait()
        .with_context(|| format!("could not wait for git {operation}"))?;
    result.with_context(|| format!("could not read git {operation} stdout"))?;
    ensure!(
        !at_limit,
        "git {operation} stdout reached the {} KiB limit",
        STDOUT_LIMIT / 1024
    );
    ensure!(status.success(), "git {operation} failed ({status})");

    String::from_utf8(output).with_context(|| format!("git {operation} stdout is not UTF-8"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    // 設定を固定したテスト用Gitコマンドの実行
    fn run_git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", repo.join("no-global-config"))
            .args([
                "-c",
                "user.name=Sentinel Test",
                "-c",
                "user.email=sentinel@example.test",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    // 初期コミット付きの一時リポジトリ作成
    fn repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        run_git(repo.path(), &["init", "--template=", "-b", "base"]);
        run_git(repo.path(), &["commit", "--allow-empty", "-m", "root"]);
        repo
    }

    // テストファイルの書き込みとコミット
    fn commit_file(repo: &Path, name: &str, contents: &[u8]) {
        fs::write(repo.join(name), contents).unwrap();
        run_git(repo, &["add", "--", name]);
        run_git(repo, &["commit", "-m", name]);
    }

    // 解決済みコミットIDとマージベースからの差分の確認
    #[test]
    fn reviews_only_committed_changes_since_the_merge_base() {
        let dir = repo();
        let repo = dir.path();
        commit_file(repo, "tracked.txt", b"common\n");
        run_git(repo, &["branch", "feature"]);
        commit_file(repo, "base-only.txt", b"base only\n");
        run_git(repo, &["switch", "feature"]);
        commit_file(repo, "tracked.txt", b"committed head\n");

        let clean = committed_diff(repo, "base", "HEAD").unwrap();
        assert_eq!(clean.base, run_git(repo, &["rev-parse", "base"]));
        assert_eq!(clean.head, run_git(repo, &["rev-parse", "HEAD"]));
        assert!(clean.patch.contains("\n-common\n+committed head\n"));
        assert!(!clean.patch.contains("base-only.txt"));

        // ファイル内容と属性の未コミット変更の除外確認
        fs::write(repo.join("tracked.txt"), b"staged only\n").unwrap();
        fs::write(repo.join(".gitattributes"), b"tracked.txt -diff\n").unwrap();
        run_git(repo, &["add", "--", "tracked.txt", ".gitattributes"]);
        fs::write(repo.join("tracked.txt"), b"worktree only\n").unwrap();
        assert_eq!(committed_diff(repo, "base", "HEAD").unwrap(), clean);

        fs::remove_file(repo.join(".gitattributes")).unwrap();
        assert_eq!(committed_diff(repo, "base", "HEAD").unwrap(), clean);
    }

    #[test]
    fn checks_thread_changes_between_exact_commits_and_for_a_literal_path() {
        let dir = repo();
        let repo = dir.path();
        let unrelated_head = run_git(repo, &["rev-parse", "HEAD"]);
        commit_file(repo, "file[1].rs", b"broken\n");
        commit_file(repo, "file1.rs", b"unrelated\n");
        fs::create_dir(repo.join("nested")).unwrap();
        commit_file(repo, "nested/file[1].rs", b"unrelated nested\n");
        let reviewed = run_git(repo, &["rev-parse", "HEAD"]);
        commit_file(repo, "file[1].rs", b"fixed\n");
        commit_file(repo, "file1.rs", b"unrelated change\n");
        commit_file(repo, "nested/file[1].rs", b"unrelated nested change\n");
        commit_file(repo, "added.rs", b"new file\n");
        let head = run_git(repo, &["rev-parse", "HEAD"]);

        let patch = thread_patch(repo, &reviewed, &head, "file[1].rs").unwrap();
        assert!(patch.contains("\n-broken\n+fixed\n"));
        assert!(!patch.contains("file1.rs"));
        assert_eq!(
            thread_patch(&repo.join("nested"), &reviewed, &head, "file[1].rs").unwrap(),
            patch
        );
        assert!(
            thread_patch(repo, &reviewed, &head, "added.rs")
                .unwrap()
                .is_empty()
        );
        assert!(
            thread_patch(repo, &head, &head, "file[1].rs")
                .unwrap()
                .is_empty()
        );
        assert!(thread_patch(repo, &head, &reviewed, "file[1].rs").is_err());
        assert!(thread_patch(repo, &unrelated_head, &head, ".").is_err());
    }

    // 空差分の受理と不正なrefの拒否確認
    #[test]
    fn handles_empty_diffs_and_rejects_invalid_refs() {
        let dir = repo();
        let repo = dir.path();
        let empty = committed_diff(repo, "base", "HEAD").unwrap();
        assert!(empty.patch.is_empty());
        assert_eq!(empty.base, empty.head);
        for bad in ["", "--help", "missing-ref", "HEAD^{tree}", "^HEAD"] {
            assert!(committed_diff(repo, bad, "HEAD").is_err(), "{bad:?}");
            assert!(committed_diff(repo, "base", bad).is_err(), "{bad:?}");
        }
    }

    // マージベースが一意に定まらない場合の拒否確認
    #[test]
    fn requires_a_unique_merge_base() {
        let dir = repo();
        let repo = dir.path();
        let tree = run_git(repo, &["rev-parse", "HEAD^{tree}"]);
        let a = run_git(repo, &["commit-tree", &tree, "-m", "A"]);
        let b = run_git(repo, &["commit-tree", &tree, "-m", "B"]);
        assert!(committed_diff(repo, &a, &b).is_err());

        // AとBがともにマージベースとなる履歴の作成
        let left = run_git(repo, &["commit-tree", &tree, "-p", &a, "-p", &b, "-m", "L"]);
        let right = run_git(repo, &["commit-tree", &tree, "-p", &b, "-p", &a, "-m", "R"]);
        assert!(committed_diff(repo, &left, &right).is_err());
    }

    // 旧上限を超えたPRと同等以上の差分が末尾まで保持されることの確認
    #[test]
    fn preserves_large_text_patches() {
        let dir = repo();
        let repo = dir.path();
        run_git(repo, &["switch", "-c", "feature"]);
        let line = "This line of text must be preserved in the Git patch without truncation.\n";
        let line_count = 3_650;
        let contents = line.repeat(line_count) + "last line\n";
        commit_file(repo, "large.txt", contents.as_bytes());

        let change = committed_diff(repo, "base", "HEAD").unwrap();
        assert!(change.patch.len() >= 270_085);
        assert!(change.patch.ends_with("+last line\n"));
        assert_eq!(
            change.patch.matches(&format!("+{line}")).count(),
            line_count
        );
    }

    // サイズ上限を超える差分の拒否確認
    #[test]
    fn rejects_oversize_patches() {
        let dir = repo();
        let repo = dir.path();
        run_git(repo, &["switch", "-c", "feature"]);
        commit_file(repo, "large.txt", &vec![b'x'; STDOUT_LIMIT * 2]);
        let error = committed_diff(repo, "base", "HEAD").unwrap_err();
        assert!(error.to_string().contains("512 KiB"), "{error:#}");
    }

    // UTF-8でない差分の拒否確認
    #[test]
    fn rejects_non_utf8_patches() {
        let dir = repo();
        let repo = dir.path();
        run_git(repo, &["switch", "-c", "feature"]);
        commit_file(repo, "not-utf8.txt", b"text with \xff\n");
        let error = committed_diff(repo, "base", "HEAD").unwrap_err();
        assert!(error.to_string().contains("not UTF-8"), "{error:#}");
    }
}
