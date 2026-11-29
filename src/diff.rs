use std::{
    io::Read,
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

    // `head` の属性指定による未コミットの `.gitattributes` の影響回避
    let patch = git_stdout(
        git(repo).arg(format!("--attr-source={head}")).args([
            "diff",
            "--merge-base",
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
            &base,
            &head,
            "--",
        ]),
        "diff --merge-base",
    )?;
    Ok(Change { base, head, patch })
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
