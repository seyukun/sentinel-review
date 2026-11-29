use std::{
    collections::{HashMap, HashSet},
    env,
    fmt::Write as _,
    fs,
    io::Read,
    num::NonZeroU64,
    ops::Range,
    path::Path,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use subprocess::Exec;

use crate::{
    github::{API_LIMIT, API_TIMEOUT, get_json, gh_api, valid_repository},
    process::capture,
    review::{Finding, ReviewArtifact},
};

// 成果物、API応答、投稿本文の上限
const ARTIFACT_LIMIT: u64 = 2 * 1024 * 1024;
const FILES_LIMIT: usize = 16 * 1024 * 1024;
const BODY_LIMIT: usize = 60 * 1024;
const INLINE_LIMIT: usize = 50;

// 成果物と現在のPRを照合したレビュー投稿
pub(crate) fn run(repository: &str, pr_number: NonZeroU64, review_file: &Path) -> Result<()> {
    ensure!(valid_repository(repository), "expected a GitHub owner/repo");
    if let Some(server) = env::var_os("GITHUB_SERVER_URL") {
        ensure!(
            server == "https://github.com" || server == "https://github.com/",
            "Sentinel publish only supports https://github.com"
        );
    }

    let artifact = read_artifact(review_file)?;
    if artifact.review.findings.is_empty() {
        println!("No findings to publish.");
        return Ok(());
    }
    ensure!(
        env::var_os("GH_TOKEN").is_some_and(|token| !token.is_empty()),
        "GH_TOKEN is required to publish a review"
    );

    // ghの保存済みAPIホスト設定の無効化
    let config = tempfile::tempdir().context("could not isolate the GitHub CLI configuration")?;
    let api = |endpoint: &str| gh_api(endpoint, config.path());
    let endpoint = format!("repos/{repository}/pulls/{pr_number}");
    if !is_current(api(&endpoint), &artifact)? {
        return Ok(());
    }
    let files = if artifact.review.findings.iter().any(|f| f.line.is_some()) {
        get_json(
            api(&format!("{endpoint}/files?per_page=100")).args(["--paginate", "--slurp"]),
            "GitHub pull request files lookup",
            FILES_LIMIT,
        )?
    } else {
        Vec::new()
    };

    // ペイロード構築後の再照合と単一リクエストでの投稿
    let payload = build_payload(&artifact, &files)?;
    if !is_current(api(&endpoint), &artifact)? {
        return Ok(());
    }
    capture(
        api(&format!("{endpoint}/reviews"))
            .args([
                "--method",
                "POST",
                "--header",
                "Content-Type: application/json",
                "--input",
                "-",
            ])
            .stdin(payload),
        "GitHub review publication",
        API_TIMEOUT,
        API_LIMIT,
    )?;
    println!("Published Sentinel Review.");
    Ok(())
}

// 一般ファイルからの上限付き成果物読み込み
fn read_artifact(path: &Path) -> Result<ReviewArtifact> {
    let metadata = fs::symlink_metadata(path).context("could not inspect the review artifact")?;
    ensure!(
        metadata.is_file(),
        "the review artifact must be a regular file"
    );
    ensure!(
        metadata.len() <= ARTIFACT_LIMIT,
        "the review artifact exceeds 2 MiB"
    );
    let mut data = Vec::new();
    fs::File::open(path)
        .context("could not open the review artifact")?
        .take(ARTIFACT_LIMIT + 1)
        .read_to_end(&mut data)
        .context("could not read the review artifact")?;
    ensure!(
        data.len() as u64 <= ARTIFACT_LIMIT,
        "the review artifact exceeds 2 MiB"
    );
    ReviewArtifact::parse(std::str::from_utf8(&data).context("the review artifact is not UTF-8")?)
}

#[derive(Deserialize)]
struct PullRequest {
    state: String,
    base: Commit,
    head: Commit,
}

#[derive(Deserialize)]
struct Commit {
    sha: String,
}

impl PullRequest {
    // オープン状態と両コミットの完全一致
    fn matches(&self, artifact: &ReviewArtifact) -> bool {
        self.state == "open" && self.base.sha == artifact.base && self.head.sha == artifact.head
    }
}

// 現在の状態取得と古い成果物の公開省略
fn is_current(exec: Exec, artifact: &ReviewArtifact) -> Result<bool> {
    let pull: PullRequest = get_json(exec, "GitHub pull request lookup", API_LIMIT)?;
    let matches = pull.matches(artifact);
    if !matches {
        println!(
            "Skipping Sentinel Review: the pull request is closed or the reviewed commits changed."
        );
    }
    Ok(matches)
}

#[derive(Deserialize)]
struct PullFile {
    filename: String,
    status: Option<String>,
    patch: Option<String>,
    additions: Option<u64>,
    deletions: Option<u64>,
}

impl PullFile {
    // 全ハンクの検証とhead側の行範囲の抽出
    fn right_lines(&self) -> Option<Vec<Range<u64>>> {
        if self.status.as_deref() == Some("removed") {
            return None;
        }
        let mut lines = self.patch.as_deref()?.lines().peekable();
        lines.peek()?;
        let mut ranges = Vec::new();
        let (mut old_end, mut new_end) = (1, 1);
        let (mut additions, mut deletions) = (0, 0);
        let (mut old_eof, mut new_eof) = (false, false);

        while let Some(header) = lines.next() {
            let (mut old, mut new) = hunk_ranges(header)?;
            // ハンク間にある変更なしの行数の両側一致
            if old.start.checked_sub(old_end)? != new.start.checked_sub(new_end)? {
                return None;
            }
            (old_end, new_end) = (old.end, new.end);
            let right = new.clone();
            let previous_totals = (additions, deletions);
            let mut previous_kind = None;

            // ハンク内の行数と改行なしマーカーの照合
            while let Some(&line) = lines.peek() {
                if line.starts_with("@@") {
                    break;
                }
                lines.next();
                if line == r"\ No newline at end of file" {
                    let kind = previous_kind.take()?;
                    old_eof |= kind != b'+';
                    new_eof |= kind != b'-';
                    continue;
                }
                let kind = *line.as_bytes().first()?;
                match kind {
                    b' ' if !old_eof && !new_eof => {
                        old.next()?;
                        new.next()?;
                    }
                    b'-' if !old_eof => {
                        old.next()?;
                        deletions += 1;
                    }
                    b'+' if !new_eof => {
                        new.next()?;
                        additions += 1;
                    }
                    _ => return None,
                }
                previous_kind = Some(kind);
            }
            if !old.is_empty() || !new.is_empty() || previous_totals == (additions, deletions) {
                return None;
            }
            if !right.is_empty() {
                ranges.push(right);
            }
        }

        // ハンク境界での切り捨ても検出できるファイル全体の行数検査
        if self.additions.is_some_and(|total| total != additions)
            || self.deletions.is_some_and(|total| total != deletions)
        {
            return None;
        }
        Some(ranges)
    }
}

// 前後両側の範囲を持つ完全な統合差分ヘッダーの解析
fn hunk_ranges(header: &str) -> Option<(Range<u64>, Range<u64>)> {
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

// 昇順の差分行範囲でのhead側行番号の照合
fn contains_line(ranges: &[Range<u64>], line: u64) -> bool {
    ranges
        .get(ranges.partition_point(|range| range.end <= line))
        .is_some_and(|range| range.contains(&line))
}

// 単一のコメントレビューのAPI形式
#[derive(Serialize)]
struct Submission<'a> {
    commit_id: &'a str,
    event: &'static str,
    body: String,
    comments: Vec<InlineComment<'a>>,
}

#[derive(Serialize)]
struct InlineComment<'a> {
    path: &'a str,
    body: String,
    line: NonZeroU64,
    side: &'static str,
}

// 行コメントと概要の振り分けおよびJSON化
fn build_payload(artifact: &ReviewArtifact, files: &[Vec<PullFile>]) -> Result<Vec<u8>> {
    let findings = &artifact.review.findings;
    let referenced: HashSet<_> = findings
        .iter()
        .filter(|finding| finding.line.is_some())
        .map(|finding| finding.file.as_str())
        .collect();
    // 該当ファイルだけの解析と重複ファイル名の除外
    let mut right_lines = HashMap::new();
    for file in files
        .iter()
        .flatten()
        .filter(|file| referenced.contains(file.filename.as_str()))
    {
        right_lines
            .entry(file.filename.as_str())
            .and_modify(|ranges| *ranges = None)
            .or_insert_with(|| file.right_lines());
    }

    let mut submission = Submission {
        commit_id: &artifact.head,
        event: "COMMENT",
        body: "## Sentinel Review\n".to_owned(),
        comments: Vec::new(),
    };
    for finding in findings {
        let body = finding_body(finding);
        if submission.comments.len() < INLINE_LIMIT
            && let Some(line) = finding.line
            && let Some(Some(ranges)) = right_lines.get(finding.file.as_str())
            && contains_line(ranges, line.get())
        {
            ensure!(body.len() <= BODY_LIMIT, "a review comment exceeds 60 KiB");
            submission.comments.push(InlineComment {
                path: &finding.file,
                body,
                line,
                side: "RIGHT",
            });
        } else {
            ensure!(
                submission.body.len() + 1 + body.len() <= BODY_LIMIT,
                "the review summary exceeds 60 KiB"
            );
            submission.body.push('\n');
            submission.body.push_str(&body);
        }
    }
    serde_json::to_vec(&submission).map_err(|_| anyhow!("could not encode the review payload"))
}

// 固定の分類見出しと指摘内容のリテラル表示
fn finding_body(finding: &Finding) -> String {
    let mut body = format!("### {:?} / {:?}\n\n", finding.severity, finding.category);
    literal(&mut body, "Title", &finding.title);
    literal(&mut body, "File", &finding.file);
    if let Some(line) = finding.line {
        writeln!(body, "    Line: {line}").unwrap();
    }
    literal(&mut body, "Description", &finding.description);
    literal(&mut body, "Evidence", &finding.evidence);
    literal(&mut body, "Suggestion", &finding.suggestion);
    body
}

// 改行正規化とインデントによるMarkdown解釈の防止
fn literal(body: &mut String, label: &str, value: &str) {
    let value = value.replace("\r\n", "\n").replace('\r', "\n");
    writeln!(body, "    {label}: {}", value.replace('\n', "\n        ")).unwrap();
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::review::{Category, Review, Severity};

    // レビュー成果物のテストデータ
    fn artifact(findings: Vec<Finding>) -> ReviewArtifact {
        ReviewArtifact {
            base: "a".repeat(40),
            head: "b".repeat(40),
            review: Review { findings },
        }
    }

    // ファイル名と行番号を指定したテスト用指摘
    fn finding(file: &str, line: Option<u64>) -> Finding {
        Finding {
            category: Category::Correctness,
            severity: Severity::High,
            file: file.to_owned(),
            line: line.and_then(NonZeroU64::new),
            title: "Issue title".to_owned(),
            description: "Observed behavior".to_owned(),
            evidence: "Relevant code".to_owned(),
            suggestion: "Suggested change".to_owned(),
        }
    }

    // PRファイル応答のテストデータ
    fn pull_file(filename: &str, patch: Option<&str>) -> PullFile {
        PullFile {
            filename: filename.to_owned(),
            status: Some("modified".to_owned()),
            patch: patch.map(str::to_owned),
            additions: None,
            deletions: None,
        }
    }

    // 改行形式、文脈、追加、削除と複数ハンクの位置照合
    #[test]
    fn maps_only_head_side_lines_across_hunks() {
        let patch = concat!(
            "@@ -3,3 +3,2 @@ section\r\n",
            " context\r\n",
            "-removed\r\n",
            "-removed too\r\n",
            "+replacement\r\n",
            "@@ -9 +8 @@\r\n",
            "-before\r\n",
            "\\ No newline at end of file\r\n",
            "+after\r\n",
            "\\ No newline at end of file",
        );
        let mut file = pull_file("src/demo.rs", Some(patch));
        file.additions = Some(2);
        file.deletions = Some(3);
        let lines = file.right_lines().unwrap();
        assert_eq!(lines, vec![3..5, 8..9]);
        for line in [3, 4, 8] {
            assert!(contains_line(&lines, line));
        }
        for line in [0, 2, 5, 7, 9, u64::MAX] {
            assert!(!contains_line(&lines, line));
        }

        file.patch = Some("@@ -0,0 +1 @@\n+new".to_owned());
        file.additions = Some(1);
        file.deletions = Some(0);
        assert!(contains_line(&file.right_lines().unwrap(), 1));
        file.patch = Some("@@ -1 +0,0 @@\n-old".to_owned());
        file.additions = Some(0);
        file.deletions = Some(1);
        assert!(file.right_lines().unwrap().is_empty());
    }

    // 不完全なハンクと無効なヘッダーからの位置付け拒否
    #[test]
    fn rejects_malformed_and_incomplete_patches() {
        for patch in [
            "",
            "Binary files differ",
            "@@ -1 +2 @@\n-a\n+b",
            "@@ -1 +1 @@\n-a\n+b\n@@ -10 +10,2 @@\n-a\n+b",
            "@@ -1,2 +1 @@\n-a\n+b",
            "@@ -1 +1 @@\n-a\n+b\n+c",
            "@@ -1 +1 @@\n-a\n+b\n@@ -1 +1 @@\n-c\n+d",
            "@@ -1 +1 @@\n-a\n+b\n@@ -10 +10 @\n-a\n+b",
            "@@ -1,+1 +1 @@\n-a\n+b",
            "@@ -0 +1 @@\n-a\n+b",
            "@@ -1 +1,18446744073709551615 @@\n-a\n+b",
            "@@ -1 +1 @@\n\\ No newline at end of file\n-a\n+b",
            "@@ -1 +1,2 @@\n-a\n+b\n\\ No newline at end of file\n+c",
        ] {
            assert!(
                pull_file("file", Some(patch)).right_lines().is_none(),
                "{patch:?}"
            );
        }
        let mut file = pull_file("file", Some("@@ -1 +1 @@\n-a\n+b"));
        file.additions = Some(2);
        assert!(file.right_lines().is_none());
    }

    // 厳密なファイル名と無効な位置の概要への集約
    #[test]
    fn sends_unmapped_findings_to_the_summary() {
        let artifact = artifact(vec![
            finding("src/demo.rs", Some(12)),
            finding("src/demo.rs", Some(160)),
            finding("src/demo.rs", None),
            finding("Src/demo.rs", Some(12)),
            finding("missing.rs", Some(12)),
            finding("binary.dat", Some(12)),
            finding("truncated.rs", Some(12)),
            finding("removed.rs", Some(12)),
            finding("duplicated.rs", Some(12)),
        ]);
        let patch = Some("@@ -12 +12 @@\n-previous\n+current");
        let mut removed = pull_file("removed.rs", patch);
        removed.status = Some("removed".to_owned());
        let files = [
            vec![pull_file("duplicated.rs", patch), removed],
            vec![
                pull_file("src/demo.rs", patch),
                pull_file("binary.dat", None),
                pull_file("truncated.rs", Some("@@ -12 +12,2 @@\n-previous\n+current")),
                pull_file("duplicated.rs", patch),
            ],
        ];
        let payload: Value =
            serde_json::from_slice(&build_payload(&artifact, &files).unwrap()).unwrap();
        assert_eq!(payload["comments"].as_array().unwrap().len(), 1);
        assert_eq!(payload["comments"][0]["path"], "src/demo.rs");
        assert_eq!(payload["comments"][0]["line"], 12);
        assert_eq!(payload["comments"][0]["side"], "RIGHT");
        let summary = payload["body"].as_str().unwrap();
        assert_eq!(summary.matches("### High / Correctness").count(), 8);
        for path in [
            "src/demo.rs",
            "Src/demo.rs",
            "missing.rs",
            "binary.dat",
            "truncated.rs",
            "removed.rs",
            "duplicated.rs",
        ] {
            assert!(summary.contains(&format!("    File: {path}\n")));
        }
        assert!(summary.contains("    Line: 160\n"));
    }

    // 改行、メンション、画像、コマンド文字列のリテラル化
    #[test]
    fn payloads_pin_the_commit_and_keep_model_text_literal() {
        let path = "a\r\nb\"\\.rs";
        let mut finding = finding(path, Some(1));
        finding.title = "```\r# fake heading\r\n@someone".to_owned();
        finding.description = "![image](https://example.test/pixel)\n<script>".to_owned();
        finding.evidence = "</pre>\n\n::error::not a command".to_owned();
        finding.suggestion = "$(echo hi)".to_owned();
        let artifact = artifact(vec![finding]);
        let files = [vec![pull_file(path, Some("@@ -1 +1 @@\n-before\n+after"))]];
        let payload: Value =
            serde_json::from_slice(&build_payload(&artifact, &files).unwrap()).unwrap();
        let literal = concat!(
            "### High / Correctness\n\n",
            "    Title: ```\n",
            "        # fake heading\n",
            "        @someone\n",
            "    File: a\n",
            "        b\"\\.rs\n",
            "    Line: 1\n",
            "    Description: ![image](https://example.test/pixel)\n",
            "        <script>\n",
            "    Evidence: </pre>\n",
            "        \n",
            "        ::error::not a command\n",
            "    Suggestion: $(echo hi)\n",
        );
        assert_eq!(
            payload,
            json!({
                "commit_id": artifact.head,
                "event": "COMMENT",
                "body": "## Sentinel Review\n",
                "comments": [{"path": path, "line": 1, "side": "RIGHT", "body": literal}]
            })
        );

        let payload: Value =
            serde_json::from_slice(&build_payload(&artifact, &[]).unwrap()).unwrap();
        assert_eq!(payload["comments"], json!([]));
        assert_eq!(payload["body"], format!("## Sentinel Review\n\n{literal}"));
    }

    // 行コメント件数とUTF-8バイト数の上限確認
    #[test]
    fn enforces_inline_count_and_body_size() {
        let file = pull_file("file", Some("@@ -0,0 +1 @@\n+new"));
        let files = [vec![file]];
        let mut artifact = artifact(
            (0..=INLINE_LIMIT)
                .map(|i| {
                    let mut finding = finding("file", Some(1));
                    finding.title = format!("Finding {i}");
                    finding
                })
                .collect(),
        );
        let payload: Value =
            serde_json::from_slice(&build_payload(&artifact, &files).unwrap()).unwrap();
        assert_eq!(payload["comments"].as_array().unwrap().len(), INLINE_LIMIT);
        assert!(
            payload["body"]
                .as_str()
                .unwrap()
                .contains(&format!("Finding {INLINE_LIMIT}\n"))
        );

        artifact.review.findings[0].description = "界".repeat(BODY_LIMIT / 3);
        assert_eq!(
            build_payload(&artifact, &files).unwrap_err().to_string(),
            "a review comment exceeds 60 KiB"
        );
        assert_eq!(
            build_payload(&artifact, &[]).unwrap_err().to_string(),
            "the review summary exceeds 60 KiB"
        );
    }

    // ベースとヘッドの不一致およびクローズ済み状態の拒否
    #[test]
    fn requires_an_open_pull_request_at_both_reviewed_shas() {
        let artifact = artifact(vec![]);
        let mut pull = PullRequest {
            state: "open".to_owned(),
            base: Commit {
                sha: artifact.base.clone(),
            },
            head: Commit {
                sha: artifact.head.clone(),
            },
        };
        assert!(pull.matches(&artifact));
        pull.state = "closed".to_owned();
        assert!(!pull.matches(&artifact));
        pull.state = "open".to_owned();
        pull.head.sha = "c".repeat(40);
        assert!(!pull.matches(&artifact));
        pull.head.sha.clone_from(&artifact.head);
        pull.base.sha = "d".repeat(40);
        assert!(!pull.matches(&artifact));
    }

    // APIパスに使えないリポジトリ名の拒否
    #[test]
    fn limits_repository_to_safe_components() {
        assert!(valid_repository("example-org/Repo_1.rs"));
        for name in [
            "owner",
            "/repo",
            "owner/",
            "owner/repo/more",
            "./repo",
            "owner/..",
            "owner/%2e",
            "owner/repo?x=1",
            "owner/repo\n",
            "owner/{repo}",
            "own\\er/repo",
        ] {
            assert!(!valid_repository(name), "{name:?}");
        }
    }

    // 通常ファイルと成果物のバイト数検査
    #[test]
    fn only_reads_bounded_regular_artifact_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_artifact(dir.path()).is_err());
        let path = dir.path().join("artifact.json");
        let artifact = artifact(vec![]);
        fs::write(&path, serde_json::to_vec(&artifact).unwrap()).unwrap();
        assert_eq!(read_artifact(&path).unwrap().head, artifact.head);

        #[cfg(unix)]
        {
            let link = dir.path().join("symlink.json");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(read_artifact(&link).is_err());
        }

        fs::File::create(&path)
            .unwrap()
            .set_len(ARTIFACT_LIMIT + 1)
            .unwrap();
        assert!(
            read_artifact(&path)
                .err()
                .unwrap()
                .to_string()
                .contains("2 MiB")
        );
    }
}
