use std::{
    cell::LazyCell,
    collections::{HashMap, HashSet},
    env,
    fmt::Write as _,
    fs,
    io::{self, Read, Write as _},
    num::NonZeroU64,
    ops::Range,
    path::Path,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use subprocess::Exec;

use crate::{
    diff::hunk_ranges,
    github::{
        API_LIMIT, API_TIMEOUT, ReviewThread, SENTINEL_COMMENT_MARKER, THREAD_MUTATION_LIMIT,
        current_review_thread, get_json, gh_api, resolve_thread, review_threads, update_comment,
        valid_repository,
    },
    process::capture,
    review::{Finding, ReviewArtifact, Severity, Suggestion},
};

// 成果物、API応答、投稿本文の上限
const ARTIFACT_LIMIT: u64 = 2 * 1024 * 1024;
const FILES_LIMIT: usize = 16 * 1024 * 1024;
const BODY_LIMIT: usize = 60 * 1024;
const INLINE_LIMIT: usize = 50;
const SUGGESTION_FENCE: &str = "```suggestion";
const STALE_REVIEW: &str =
    "Skipping Sentinel Review: the pull request is closed or the reviewed commits changed.";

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
    ensure!(
        env::var_os("GH_TOKEN").is_some_and(|token| !token.is_empty()),
        "GH_TOKEN is required to publish a review"
    );

    // ghの保存済みAPIホスト設定の無効化
    let config = tempfile::tempdir().context("could not isolate the GitHub CLI configuration")?;
    let api = |endpoint: &str| gh_api(endpoint, config.path());
    let endpoint = format!("repos/{repository}/pulls/{pr_number}");
    let current = || is_current(api(&endpoint), &artifact);
    if !current()? {
        return Ok(());
    }
    let threads = match review_threads(
        repository,
        pr_number,
        &artifact.base,
        &artifact.head,
        config.path(),
    ) {
        Ok(Some(threads)) => threads,
        Ok(None) => {
            println!("{STALE_REVIEW}");
            return Ok(());
        }
        Err(_)
            if !artifact.review.findings.is_empty()
                && artifact.thread_matches.is_empty()
                && artifact.thread_resolutions.is_empty() =>
        {
            let _ = writeln!(
                io::stderr().lock(),
                "Warning: GitHub review thread lookup failed; continuing without thread matching or cleanup."
            );
            Vec::new()
        }
        Err(_) => {
            return Err(anyhow!(
                "Could not verify GitHub review threads; retry publishing."
            ));
        }
    };

    let MatchPlan {
        new_findings,
        updates,
    } = plan_matches(&artifact, &threads)?;

    // 新しい指摘の投稿がなくても、現在のスレッドを解決する
    let (mut outdated, mut fixed, mut failed) = (0, 0, 0);
    for thread in plan_resolutions(&artifact, &threads) {
        let outcome =
            current_review_thread(config.path(), &thread.id, &artifact.base, &artifact.head)
                .and_then(|live| {
                    let Some(live) = live.filter(|live| {
                        live.resolve_eligible() || has_verified_fix(&artifact, live)
                    }) else {
                        return Ok(None);
                    };
                    resolve_thread(config.path(), &live.id)?;
                    Ok(Some(live.is_outdated))
                });
        match outcome {
            Ok(Some(true)) => outdated += 1,
            Ok(Some(false)) => fixed += 1,
            Ok(None) => {}
            Err(_) => failed += 1,
        }
    }
    if outdated + fixed > 0 {
        println!("Resolved Sentinel review threads: {outdated} outdated, {fixed} verified fixed.");
    }
    if failed > 0 {
        let message = format!("GitHub could not resolve {failed} Sentinel review thread(s).");
        ensure!(!artifact.review.findings.is_empty(), "{message}");
        let _ = writeln!(io::stderr().lock(), "Warning: {message}");
    }

    let files = if new_findings.iter().any(|f| f.line.is_some()) {
        get_json(
            api(&format!("{endpoint}/files?per_page=100")).args(["--paginate", "--slurp"]),
            "GitHub pull request files lookup",
            FILES_LIMIT,
        )?
    } else {
        Vec::new()
    };
    let payload = build_payload(&artifact.head, &new_findings, &files, &threads)?;

    for (id, body) in updates {
        if !current()? {
            return Ok(());
        }
        if update_comment(config.path(), id, &body).is_err() {
            let _ = writeln!(
                io::stderr().lock(),
                "Warning: GitHub could not update a Sentinel review comment."
            );
        }
    }

    if let Some(payload) = payload {
        if !current()? {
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
        )
        .map(|_| println!("Published Sentinel Review."))?;
    } else {
        println!("No findings to publish.");
    }
    Ok(())
}

fn plan_resolutions<'a>(
    artifact: &ReviewArtifact,
    threads: &'a [ReviewThread],
) -> impl Iterator<Item = &'a ReviewThread> {
    let outdated = threads.iter().filter(|thread| thread.resolve_eligible());
    let fixed = threads
        .iter()
        .filter(|thread| has_verified_fix(artifact, thread));
    outdated.chain(fixed).take(THREAD_MUTATION_LIMIT)
}

fn has_verified_fix(artifact: &ReviewArtifact, thread: &ReviewThread) -> bool {
    artifact
        .thread_resolutions
        .iter()
        .any(|resolution| resolution.matches(thread))
        && !artifact.review.has_possible_finding(thread)
}

struct MatchPlan<'a> {
    new_findings: Vec<&'a Finding>,
    updates: Vec<(&'a str, String)>,
}

// 現在の位置、先頭コメント、比較時の本文によるマッチ再検証
fn plan_matches<'a>(
    artifact: &'a ReviewArtifact,
    threads: &'a [ReviewThread],
) -> Result<MatchPlan<'a>> {
    let live_threads: HashMap<_, _> = threads
        .iter()
        .map(|thread| (thread.id.as_str(), thread))
        .collect();
    let mut seen_findings = HashSet::new();
    let mut seen_threads = HashSet::new();
    let mut seen_comments = HashSet::new();
    let mut suppressed = HashSet::new();
    let mut updates = Vec::new();
    for matched in &artifact.thread_matches {
        let (finding, range) = artifact
            .review
            .findings
            .get(matched.finding_index)
            .and_then(|finding| finding.line_range().map(|range| (finding, range)))
            .context("Invalid thread match in the review artifact")?;
        ensure!(
            !matched.thread_id.trim().is_empty()
                && !matched.comment_id.trim().is_empty()
                && !matched.original_body.trim().is_empty()
                && seen_findings.insert(matched.finding_index)
                && seen_threads.insert(matched.thread_id.as_str())
                && seen_comments.insert(matched.comment_id.as_str()),
            "Invalid or duplicate thread match in the review artifact"
        );

        let Some(thread) = live_threads
            .get(matched.thread_id.as_str())
            .filter(|thread| thread.overlaps(&finding.file, range))
        else {
            continue;
        };
        let Some(root) = thread.root().filter(|root| root.id == matched.comment_id) else {
            continue;
        };
        let native_suggestion = native_suggestion_range(finding)
            .is_some_and(|range| thread.right_range() == Some(range));
        let legacy = LazyCell::new(|| legacy_finding_body(finding, native_suggestion));
        if root.body != matched.original_body {
            ensure!(
                matched.update
                    && matches_finding_body(
                        &root.body,
                        &finding_body(finding, false, native_suggestion),
                        &legacy,
                    ),
                "A matched review comment changed; rerun the review to refresh thread matches before publishing."
            );
        } else if matched.update
            && thread.editable()
            && updates.len() < THREAD_MUTATION_LIMIT
            // 対象範囲に合う修正案がなければ、適用可能な既存の提案を残す。
            && (native_suggestion || !root.body.lines().any(|line| line == SUGGESTION_FENCE))
        {
            let body = finding_body(finding, false, native_suggestion);
            if !matches_finding_body(&root.body, &body, &legacy) {
                ensure!(body.len() <= BODY_LIMIT, "a review comment exceeds 60 KiB");
                updates.push((root.id.as_str(), body));
            }
        }
        suppressed.insert(matched.finding_index);
    }
    let new_findings = artifact
        .review
        .findings
        .iter()
        .enumerate()
        .filter_map(|(index, finding)| (!suppressed.contains(&index)).then_some(finding))
        .collect();
    Ok(MatchPlan {
        new_findings,
        updates,
    })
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
        println!("{STALE_REVIEW}");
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

// 昇順の差分行範囲からhead側の行を含むハンクを特定
fn line_hunk(ranges: &[Range<u64>], line: u64) -> Option<&Range<u64>> {
    ranges
        .get(ranges.partition_point(|range| range.end <= line))
        .filter(|range| range.contains(&line))
}

fn native_suggestion_range(finding: &Finding) -> Option<(NonZeroU64, NonZeroU64)> {
    let Some(Suggestion::Code(replacement)) = &finding.suggestion else {
        return None;
    };
    let range = replacement.range_ending_at(finding.line?)?;
    (!replacement.code.contains("```") && displayable_code(&replacement.code)).then_some(range)
}

fn displayable_code(code: &str) -> bool {
    !code
        .chars()
        .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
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
    #[serde(skip_serializing_if = "Option::is_none")]
    start_line: Option<NonZeroU64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_side: Option<&'static str>,
}

// 行コメントと概要の振り分けおよびJSON化
fn build_payload(
    head: &str,
    findings: &[&Finding],
    files: &[Vec<PullFile>],
    threads: &[ReviewThread],
) -> Result<Option<Vec<u8>>> {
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
        commit_id: head,
        event: "COMMENT",
        body: String::new(),
        comments: Vec::new(),
    };
    let mut summary = 0;
    for &finding in findings {
        if let Some(line) = finding.line
            && let Some(Some(ranges)) = right_lines.get(finding.file.as_str())
            && let Some(hunk) = line_hunk(ranges, line.get())
        {
            let proposal =
                native_suggestion_range(finding).filter(|(start, _)| hunk.contains(&start.get()));
            let body = finding_body(finding, false, proposal.is_some());
            let legacy = LazyCell::new(|| legacy_finding_body(finding, proposal.is_some()));
            // 投稿ジョブ再実行時の同一本文の再投稿防止
            if threads.iter().any(|thread| {
                thread.overlaps(&finding.file, (line, line))
                    && proposal.is_none_or(|range| thread.right_range() == Some(range))
                    && thread.root().is_some_and(|root| {
                        root.sentinel_owned() && matches_finding_body(&root.body, &body, &legacy)
                    })
            }) {
                continue;
            }
            if submission.comments.len() < INLINE_LIMIT {
                ensure!(body.len() <= BODY_LIMIT, "a review comment exceeds 60 KiB");
                let start_line = proposal
                    .map(|(start, _)| start)
                    .filter(|&start| start < line);
                submission.comments.push(InlineComment {
                    path: &finding.file,
                    body,
                    line,
                    side: "RIGHT",
                    start_line,
                    start_side: start_line.map(|_| "RIGHT"),
                });
                continue;
            }
        }
        let body = finding_body(finding, true, false);
        ensure!(
            submission.body.len() + 1 + body.len() <= BODY_LIMIT,
            "the review summary exceeds 60 KiB"
        );
        submission.body.push('\n');
        submission.body.push_str(&body);
        summary += 1;
    }
    let inline = submission.comments.len();
    let total = inline + summary;
    if total == 0 {
        return Ok(None);
    }
    let overview = format!(
        "## Sentinel Review\n\nFindings: {total} · {inline} inline · {summary} in summary\n"
    );
    ensure!(
        overview.len() + submission.body.len() <= BODY_LIMIT,
        "the review summary exceeds 60 KiB"
    );
    submission.body.insert_str(0, &overview);
    serde_json::to_vec(&submission)
        .map(Some)
        .map_err(|_| anyhow!("could not encode the review payload"))
}

fn severity_badge(severity: &Severity) -> (&'static str, &'static str) {
    match severity {
        Severity::Critical => ("Critical", "darkred"),
        Severity::High => ("High", "red"),
        Severity::Medium => ("Medium", "orange"),
        Severity::Low => ("Low", "green"),
        Severity::Info => ("Info", "blue"),
    }
}

// 指摘本文と概要専用の位置情報をMarkdownで表示する。
fn finding_body(finding: &Finding, include_location: bool, native_suggestion: bool) -> String {
    let category = &finding.category;
    let (severity, color) = severity_badge(&finding.severity);
    let mut body = if include_location {
        String::new()
    } else {
        format!("{SENTINEL_COMMENT_MARKER}\n\n")
    };
    write!(
        body,
        "![{category:?} | {severity}](https://img.shields.io/badge/{category:?}-{severity}-{color})"
    )
    .unwrap();
    if include_location {
        let mut location = finding
            .file
            .replace("\r\n", " ")
            .replace(char::is_control, " ");
        if let Some(line) = finding.line {
            write!(location, ":{line}").unwrap();
        }
        if location.contains(['`', '<', '>']) {
            write!(body, " · {}", markdown_text(&location)).unwrap();
        } else {
            let pad = if location.starts_with(' ') || location.ends_with(' ') {
                " "
            } else {
                ""
            };
            write!(body, " · `{pad}{location}{pad}`").unwrap();
        }
    }
    let title = finding
        .title
        .replace("\r\n", " ")
        .replace(['\r', '\n'], " ");
    writeln!(
        body,
        "\n\n# {}\n\n{}",
        markdown_text(&title),
        markdown_text(&finding.description),
    )
    .unwrap();
    match &finding.suggestion {
        Some(Suggestion::Legacy(text)) => {
            writeln!(body, "\n**Suggestion:**\n\n{}", markdown_text(text)).unwrap();
        }
        Some(Suggestion::Code(replacement)) => write_suggestion_code(
            &mut body,
            "\n**Suggestion:**",
            &replacement.code,
            !include_location && native_suggestion,
        ),
        _ => {}
    }
    body
}

fn write_suggestion_code(body: &mut String, label: &str, code: &str, native: bool) {
    if native {
        writeln!(body, "{label}\n\n{SUGGESTION_FENCE}").unwrap();
        if !code.is_empty() {
            writeln!(body, "{code}").unwrap();
        }
        body.push_str("```\n");
    } else if !code.is_empty() && displayable_code(code) {
        writeln!(body, "{label}\n").unwrap();
        for line in code.split('\n') {
            writeln!(body, "    {line}").unwrap();
        }
    }
}

// 投稿済みのHTML形式との完全一致を確認するためだけに使う。
fn legacy_finding_body(finding: &Finding, native_suggestion: bool) -> String {
    let category = &finding.category;
    let (severity, color) = severity_badge(&finding.severity);
    let mut body = format!(
        "{SENTINEL_COMMENT_MARKER}\n\n\
         <p><img alt=\"{category:?} | {severity}\" \
         src=\"https://img.shields.io/badge/{category:?}-{severity}-{color}\"></p>\n\n\
         <h1>{}</h1>\n\
         <p>{}</p>\n",
        escape_legacy_html(&finding.title),
        escape_legacy_html(&finding.description),
    );
    match &finding.suggestion {
        Some(Suggestion::Legacy(text)) => writeln!(
            body,
            "<p><strong>Suggestion:</strong><br>{}</p>",
            escape_legacy_html(text)
        )
        .unwrap(),
        Some(Suggestion::Code(replacement)) => write_suggestion_code(
            &mut body,
            "<p><strong>Suggestion:</strong></p>",
            &replacement.code,
            native_suggestion,
        ),
        _ => {}
    }
    body
}

// HTML形式の見出し2種も、修正案を含む本文全体が一致する場合だけ許容する。
fn matches_finding_body(
    existing: &str,
    rendered: &str,
    legacy: &LazyCell<String, impl FnOnce() -> String>,
) -> bool {
    if existing == rendered || existing == legacy.as_str() {
        return true;
    }
    let (prefix, heading) = legacy.split_once("\n\n<h1>").unwrap();
    existing
        .strip_prefix(prefix)
        .and_then(|legacy| legacy.strip_prefix("\n\n<p><strong>"))
        .and_then(|legacy| legacy.split_once("</strong></p>\n"))
        .is_some_and(|parts| heading.split_once("</h1>\n") == Some(parts))
}

fn escape_legacy_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '@' => escaped.push_str("<span>&#64;</span>"),
            '#' => escaped.push_str("<span>&#35;</span>"),
            '/' => escaped.push_str("<span>&#47;</span>"),
            '$' => escaped.push_str("<span>&#36;</span>"),
            '\r' => {
                chars.next_if_eq(&'\n');
                escaped.push_str("<br>");
            }
            '\n' => escaped.push_str("<br>"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

// 段落を残し、モデルの本文をMarkdownの構文やGitHubの自動変換から分離する。
fn markdown_text(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut escaped = String::with_capacity(text.len());
    let mut blank_line = false;
    for line in text.split('\n') {
        let line = line.trim_matches(|ch: char| ch.is_whitespace() || ch.is_control());
        if line.is_empty() {
            blank_line = true;
            continue;
        }
        if !escaped.is_empty() {
            escaped.push('\n');
            if blank_line {
                escaped.push('\n');
            }
        }
        blank_line = false;
        let ordered_marker = line.bytes().take_while(u8::is_ascii_digit).count();
        let mut chars = line.char_indices();
        while let Some((i, ch)) = chars.next() {
            let rest = &line[i..];
            // GitHubは通常のエスケープ後も数式やコミットSHAを解釈する。
            let code_len = match ch {
                '$' => rest.bytes().take_while(|&b| b == b'$').count(),
                ch if ch.is_ascii_hexdigit()
                    && (i == 0 || !line.as_bytes()[i - 1].is_ascii_alphanumeric()) =>
                {
                    let word_end = rest.find(|ch: char| !ch.is_ascii_alphanumeric());
                    let word = &rest[..word_end.unwrap_or(rest.len())];
                    if word.len() >= 7 && word.bytes().all(|b| b.is_ascii_hexdigit()) {
                        word.len()
                    } else {
                        0
                    }
                }
                _ => 0,
            };
            if code_len > 0 {
                if escaped.ends_with('`') {
                    escaped.push('\u{200b}');
                }
                write!(escaped, "`{}`", &rest[..code_len]).unwrap();
                for _ in 1..code_len {
                    chars.next();
                }
                continue;
            }
            match ch {
                '&' => escaped.push_str("&amp;"),
                '<' => escaped.push_str("&lt;"),
                '>' => escaped.push_str("&gt;"),
                '`' => escaped.push_str("&#96;"),
                '@' | '#' => {
                    escaped.push(ch);
                    escaped.push('\u{200b}');
                }
                ':' if rest.starts_with("://") => escaped.push_str("\\:"),
                ':' if starts_emoji(&rest[1..]) => escaped.push_str(":\u{200b}"),
                '-' if i >= 2
                    && line.as_bytes()[i - 2..i].eq_ignore_ascii_case(b"gh")
                    && line.as_bytes().get(i + 1).is_some_and(u8::is_ascii_digit) =>
                {
                    escaped.push_str("-\u{200b}");
                }
                '.' if i >= 3 && line.as_bytes()[i - 3..i].eq_ignore_ascii_case(b"www") => {
                    escaped.push_str("\\.");
                }
                ch if ch.is_control() => escaped.push(' '),
                ch => {
                    if matches!(ch, '\\' | '*' | '_' | '[' | ']' | '~' | '|')
                        || (i == 0 && matches!(ch, '-' | '+' | '='))
                        || (ordered_marker > 0 && i == ordered_marker && matches!(ch, '.' | ')'))
                    {
                        escaped.push('\\');
                    }
                    escaped.push(ch);
                }
            }
        }
    }
    escaped
}

// 絵文字の短縮名には、画像に展開されるものもある。
fn starts_emoji(after_colon: &str) -> bool {
    let name = after_colon
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || b"_+-".contains(b))
        .count();
    name > 0 && after_colon.as_bytes().get(name) == Some(&b':')
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::review::{Category, Replacement, Review, ThreadMatch, ThreadResolution};

    // レビュー成果物のテストデータ
    fn artifact(findings: Vec<Finding>) -> ReviewArtifact {
        ReviewArtifact {
            base: "a".repeat(40),
            head: "b".repeat(40),
            review: Review { findings },
            thread_matches: Vec::new(),
            thread_resolutions: Vec::new(),
        }
    }

    fn new_payload(artifact: &ReviewArtifact, files: &[Vec<PullFile>]) -> Result<Vec<u8>> {
        let plan = plan_matches(artifact, &[])?;
        Ok(build_payload(&artifact.head, &plan.new_findings, files, &[])?.unwrap())
    }

    // ファイル名と行番号を指定したテスト用指摘
    fn finding(file: &str, line: Option<u64>) -> Finding {
        Finding {
            category: Category::Bug,
            severity: Severity::High,
            file: file.to_owned(),
            line: line.and_then(NonZeroU64::new),
            title: "Issue title".to_owned(),
            description: "Observed behavior".to_owned(),
            evidence: "Relevant code".to_owned(),
            suggestion: Some(Suggestion::Legacy("Suggested change".to_owned())),
        }
    }

    fn code_finding(file: &str, line: Option<u64>, start: Option<u64>, code: &str) -> Finding {
        let mut finding = finding(file, line);
        finding.suggestion = Some(Suggestion::Code(Replacement {
            code: code.to_owned(),
            start_line: start.and_then(NonZeroU64::new),
        }));
        finding
    }

    const TWO_HUNKS: &str =
        "@@ -1,3 +1,3 @@\n-old\n+new\n context\n context\n@@ -8 +8 @@\n-old\n+new";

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

    // 行スレッドと保存済みマッチのテストデータ
    fn thread(body: &str) -> Value {
        json!({
            "id": "thread",
            "path": "file",
            "isResolved": false,
            "isOutdated": false,
            "subjectType": "LINE",
            "line": 1,
            "diffSide": "RIGHT",
            "comments": { "totalCount": 1, "nodes": [{
                "id": "root",
                "body": body,
                "author": {"__typename": "Bot", "login": "github-actions"},
                "viewerDidAuthor": true,
                "pullRequestReview": {"body": "## Sentinel Review\n"},
            }] },
        })
    }

    fn ranged_thread(body: &str, start: u64, end: u64) -> Value {
        let mut live = thread(body);
        live["startLine"] = json!(start);
        live["startDiffSide"] = json!("RIGHT");
        live["line"] = json!(end);
        live
    }

    #[test]
    fn resolves_outdated_threads_without_findings_and_revalidates_fix_decisions() {
        let body = format!("{SENTINEL_COMMENT_MARKER}\n\nA report");
        let mut artifact = artifact(Vec::new());
        let current = thread(&body);
        let mut outdated = current.clone();
        outdated["id"] = json!("stale");
        outdated["isOutdated"] = json!(true);
        outdated["line"] = Value::Null;
        outdated["comments"]["nodes"][0]["id"] = json!("stale-root");
        let threads = [
            ReviewThread::deserialize(&current).unwrap(),
            ReviewThread::deserialize(&outdated).unwrap(),
        ];
        let ids = |artifact: &ReviewArtifact| {
            plan_resolutions(artifact, &threads)
                .map(|thread| thread.id.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&artifact), ["stale"]);
        artifact.thread_resolutions.push(ThreadResolution {
            thread_id: "thread".to_owned(),
            comment_id: "root".to_owned(),
            original_body: body,
            path: "file".to_owned(),
            start_line: NonZeroU64::MIN,
            end_line: NonZeroU64::MIN,
        });
        assert_eq!(ids(&artifact), ["stale", "thread"]);

        for (field, value) in [
            ("/comments/nodes/0/body", json!("Edited report")),
            ("/comments/nodes/0/id", json!("new-root")),
            ("/comments/totalCount", json!(2)),
            ("/isResolved", json!(true)),
            ("/line", json!(2)),
            ("/path", json!("other")),
        ] {
            let mut changed = current.clone();
            *changed.pointer_mut(field).unwrap() = value;
            let changed = [ReviewThread::deserialize(changed).unwrap()];
            assert!(
                plan_resolutions(&artifact, &changed).next().is_none(),
                "{field}"
            );
        }

        artifact.review.findings.push(finding("file", Some(1)));
        assert_eq!(ids(&artifact), ["stale"]);
        artifact.review.findings[0].line = None;
        assert_eq!(ids(&artifact), ["stale"]);
    }

    fn matched_artifact(body: &str, update: bool) -> ReviewArtifact {
        let mut artifact = artifact(vec![finding("file", Some(1))]);
        artifact.thread_matches.push(ThreadMatch {
            finding_index: 0,
            thread_id: "thread".to_owned(),
            comment_id: "root".to_owned(),
            original_body: body.to_owned(),
            update,
        });
        artifact
    }

    fn with_legacy_title(body: &str) -> String {
        body.replacen(
            "\n<h1>Issue title</h1>\n",
            "\n<p><strong>Issue title</strong></p>\n",
            1,
        )
    }

    fn old_html(suggestion: &str) -> String {
        format!(
            "{SENTINEL_COMMENT_MARKER}\n\n\
             <p><img alt=\"Bug | High\" src=\"https://img.shields.io/badge/Bug-High-red\"></p>\n\n\
             <h1>Issue title</h1>\n<p>Observed behavior</p>\n{suggestion}"
        )
    }

    const OLD_PROSE: &str = "<p><strong>Suggestion:</strong><br>Suggested change</p>\n";

    // 比較済み指摘の除外と同じ行の別指摘の保持
    #[test]
    fn does_not_repost_a_match_or_hide_a_distinct_issue() {
        let body = format!("{SENTINEL_COMMENT_MARKER}\n\nThe existing report");
        let mut artifact = matched_artifact(&body, false);
        let threads = [ReviewThread::deserialize(thread(&body)).unwrap()];
        let files = [vec![pull_file("file", Some("@@ -1 +1 @@\n-old\n+new"))]];
        let plan = plan_matches(&artifact, &threads).unwrap();
        assert!(plan.updates.is_empty());
        assert!(
            build_payload(&artifact.head, &plan.new_findings, &files, &threads)
                .unwrap()
                .is_none()
        );

        let mut distinct = finding("file", Some(1));
        distinct.title = "A different issue".to_owned();
        artifact.review.findings.push(distinct);
        let plan = plan_matches(&artifact, &threads).unwrap();
        let payload = build_payload(&artifact.head, &plan.new_findings, &files, &threads)
            .unwrap()
            .unwrap();
        let payload: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(payload["comments"].as_array().unwrap().len(), 1);
        assert_eq!(
            payload["comments"][0]["body"],
            finding_body(&artifact.review.findings[1], false, false)
        );
    }

    // 現在の編集可否と適用済み更新の確認
    #[test]
    fn edits_only_an_eligible_root_and_skips_an_applied_edit() {
        let old_body = format!("{SENTINEL_COMMENT_MARKER}\n\nThe original report");
        let artifact = matched_artifact(&old_body, true);
        let desired = finding_body(&artifact.review.findings[0], false, false);
        let html = old_html(OLD_PROSE);
        let legacy_desired = with_legacy_title(&html);
        let original = thread(&old_body);
        let threads = [ReviewThread::deserialize(&original).unwrap()];
        let plan = plan_matches(&artifact, &threads).unwrap();
        assert!(plan.new_findings.is_empty());
        assert_eq!(plan.updates, [("root", desired.clone())]);

        let mut resolved = original.clone();
        resolved["isResolved"] = json!(true);
        let mut replied = original.clone();
        replied["comments"]["totalCount"] = json!(2);
        let mut foreign = original;
        foreign["comments"]["nodes"][0]["author"]["__typename"] = json!("User");
        foreign["comments"]["nodes"][0]["viewerDidAuthor"] = json!(false);
        for data in [
            resolved,
            replied,
            foreign,
            thread(&desired),
            thread(&html),
            thread(&legacy_desired),
        ] {
            let threads = [ReviewThread::deserialize(&data).unwrap()];
            let plan = plan_matches(&artifact, &threads).unwrap();
            assert!(plan.new_findings.is_empty());
            assert!(plan.updates.is_empty());
        }
        for body in [&desired, &html, &legacy_desired] {
            let already_current = matched_artifact(body, true);
            let threads = [ReviewThread::deserialize(thread(body)).unwrap()];
            assert!(
                plan_matches(&already_current, &threads)
                    .unwrap()
                    .updates
                    .is_empty()
            );
        }
    }

    // 比較後の本文変更と古い位置の区別
    #[test]
    fn revalidates_the_live_location_root_and_body_before_writes() {
        let artifact = matched_artifact("The original report", true);
        let live = thread("private-marker");
        let threads = [ReviewThread::deserialize(&live).unwrap()];
        let error = plan_matches(&artifact, &threads).err().unwrap().to_string();
        assert!(error.contains("rerun the review"));
        assert!(!error.contains("private-marker"));

        let mut new_root = live.clone();
        new_root["comments"]["nodes"][0]["id"] = json!("other-root");
        let mut stale = vec![new_root];
        for (key, value) in [
            ("id", json!("other-thread")),
            ("isOutdated", json!(true)),
            ("line", json!(2)),
            ("diffSide", json!("LEFT")),
            ("path", json!("other-file")),
        ] {
            let mut data = live.clone();
            data[key] = value;
            stale.push(data);
        }
        for data in stale {
            let threads = [ReviewThread::deserialize(data).unwrap()];
            let plan = plan_matches(&artifact, &threads).unwrap();
            assert_eq!(plan.new_findings.len(), 1);
            assert!(plan.updates.is_empty());
        }
    }

    // 行番号の欠落、不正インデックス、重複マッチの拒否
    #[test]
    fn rejects_invalid_artifact_matches_even_when_threads_are_absent() {
        let mut artifact = artifact(vec![
            finding("file", Some(1)),
            finding("file", Some(2)),
            finding("file", None),
        ]);
        let entry = |finding_index, thread_id: &str, comment_id: &str| ThreadMatch {
            finding_index,
            thread_id: thread_id.to_owned(),
            comment_id: comment_id.to_owned(),
            original_body: "Original report".to_owned(),
            update: false,
        };
        for matches in [
            vec![entry(2, "thread", "root")],
            vec![entry(3, "thread", "root")],
            vec![entry(0, "thread", "root"), entry(0, "other", "other-root")],
            vec![entry(0, "thread", "root"), entry(1, "thread", "other-root")],
            vec![entry(0, "thread", "root"), entry(1, "other", "root")],
        ] {
            artifact.thread_matches = matches;
            assert!(plan_matches(&artifact, &[]).is_err());
        }
    }

    // 再実行時の所有者と投稿可能な行の確認
    #[test]
    fn avoids_reposting_an_identical_owned_inline_comment() {
        let artifact = artifact(vec![finding("file", Some(1))]);
        let plan = plan_matches(&artifact, &[]).unwrap();
        let body = finding_body(plan.new_findings[0], false, false);
        let html = old_html(OLD_PROSE);
        let inline = [vec![pull_file("file", Some("@@ -1 +1 @@\n-old\n+new"))]];
        let owned = thread(&body);
        let mut resolved = owned.clone();
        resolved["isResolved"] = json!(true);
        let mut replied = owned.clone();
        replied["comments"]["totalCount"] = json!(2);
        let mut foreign = owned.clone();
        foreign["comments"]["nodes"][0]["author"]["__typename"] = json!("User");
        foreign["comments"]["nodes"][0]["viewerDidAuthor"] = json!(false);
        let mut other_line = owned.clone();
        other_line["line"] = json!(2);
        for (data, files, posts) in [
            (owned.clone(), inline.as_slice(), false),
            (thread(&html), inline.as_slice(), false),
            (thread(&with_legacy_title(&html)), inline.as_slice(), false),
            (
                thread(&html.replace("Suggested change", "Other change")),
                inline.as_slice(),
                true,
            ),
            (resolved, inline.as_slice(), false),
            (replied, inline.as_slice(), false),
            (foreign, inline.as_slice(), true),
            (other_line, inline.as_slice(), true),
            (owned, &[][..], true),
        ] {
            let threads = [ReviewThread::deserialize(data).unwrap()];
            let payload =
                build_payload(&artifact.head, &plan.new_findings, files, &threads).unwrap();
            assert_eq!(payload.is_some(), posts);
        }
    }

    #[test]
    fn serializes_native_suggestion_anchors_and_keeps_code_raw() {
        let files = [vec![pull_file("file", Some(TWO_HUNKS))]];
        for (start, code) in [
            (None, r#"    let tag = "<&> @owner/repo #42 $x$ `a`";"#),
            (Some(1), "\tif ready {\n\t\tprocess();\n\t}"),
            (Some(3), ""),
        ] {
            let artifact = artifact(vec![code_finding("file", Some(3), start, code)]);
            let payload: Value =
                serde_json::from_slice(&new_payload(&artifact, &files).unwrap()).unwrap();
            let comment = &payload["comments"][0];
            assert_eq!(comment["path"], "file");
            assert_eq!(comment["line"], 3);
            assert_eq!(comment["side"], "RIGHT");
            if start == Some(1) {
                assert_eq!(comment["start_line"], 1);
                assert_eq!(comment["start_side"], "RIGHT");
            } else {
                assert!(comment.get("start_line").is_none());
                assert!(comment.get("start_side").is_none());
            }
            let body = comment["body"].as_str().unwrap();
            let (text, block) = body
                .split_once("**Suggestion:**\n\n```suggestion\n")
                .unwrap();
            assert!(text.ends_with("# Issue title\n\nObserved behavior\n\n"));
            let contents = block.strip_suffix("```\n").unwrap();
            if code.is_empty() {
                assert_eq!(contents, "");
            } else {
                assert_eq!(contents.strip_suffix('\n'), Some(code));
            }
        }
    }

    #[test]
    fn downgrades_unverified_ranges_without_moving_the_inline_anchor() {
        for (patch, line, start, inline) in [
            (Some(TWO_HUNKS), Some(8), Some(2), true),  // cross-hunk
            (Some(TWO_HUNKS), Some(2), Some(3), true),  // reversed
            (Some(TWO_HUNKS), Some(8), Some(7), true),  // start outside the diff
            (Some(TWO_HUNKS), Some(5), Some(2), false), // end outside the diff
            (Some(TWO_HUNKS), None, None, false),
            (None, Some(3), Some(1), false),
            (Some("@@ -1 +1,2 @@\n-old\n+new"), Some(1), None, false),
        ] {
            let artifact = artifact(vec![code_finding("file", line, start, "    use_value();")]);
            let files = [vec![pull_file("file", patch)]];
            let payload: Value =
                serde_json::from_slice(&new_payload(&artifact, &files).unwrap()).unwrap();
            let comments = payload["comments"].as_array().unwrap();
            let body = if inline {
                let comment = &comments[0];
                assert_eq!(comment["line"], json!(line));
                assert_eq!(comment["side"], "RIGHT");
                assert!(comment.get("start_line").is_none());
                assert!(comment.get("start_side").is_none());
                &comment["body"]
            } else {
                assert!(comments.is_empty());
                &payload["body"]
            }
            .as_str()
            .unwrap();
            assert!(!body.contains(SUGGESTION_FENCE));
            assert!(body.ends_with("\n\n        use_value();\n"));
        }
    }

    #[test]
    fn keeps_fence_like_code_literal_and_omits_control_characters() {
        let artifact = artifact(vec![
            code_finding(
                "file",
                Some(2),
                Some(1),
                "a\n```\n```suggestion\n<tag> @owner\n```",
            ),
            code_finding("file", Some(2), Some(1), "a\rb"),
            code_finding("file", Some(2), Some(1), "a\0b"),
        ]);
        let inline = [vec![pull_file("file", Some(TWO_HUNKS))]];
        for files in [inline.as_slice(), &[]] {
            let payload: Value =
                serde_json::from_slice(&new_payload(&artifact, files).unwrap()).unwrap();
            let literal = "\n\n    a\n    ```\n    ```suggestion\n    <tag> @owner\n    ```\n";
            let comments = payload["comments"].as_array().unwrap();
            let summary = payload["body"].as_str().unwrap();
            if files.is_empty() {
                assert!(summary.contains(literal));
            } else {
                assert!(comments[0]["body"].as_str().unwrap().ends_with(literal));
            }
            for body in comments
                .iter()
                .map(|comment| {
                    assert!(comment.get("start_line").is_none());
                    comment["body"].as_str().unwrap()
                })
                .chain([summary])
            {
                assert!(!body.lines().any(|line| line == SUGGESTION_FENCE));
                assert!(!body.contains(['\r', '\0']));
            }
        }
    }

    #[test]
    fn reconciles_multiline_suggestions_with_single_line_threads() {
        let old_body = format!("{SENTINEL_COMMENT_MARKER}\n\nThe original report");
        let mut live = thread(&old_body);
        live["line"] = json!(326);
        let threads = [ReviewThread::deserialize(live).unwrap()];
        let mut artifact = artifact(vec![code_finding(
            "file",
            Some(332),
            Some(325),
            "use_value();",
        )]);

        for update in [false, true] {
            artifact.thread_matches = artifact
                .review
                .match_existing(&threads, |_| Ok(format!("[[0,0,{update}]]")))
                .unwrap();
            assert_eq!(artifact.thread_matches.len(), 1);

            let plan = plan_matches(&artifact, &threads).unwrap();
            assert!(plan.new_findings.is_empty());
            if update {
                let [("root", body)] = plan.updates.as_slice() else {
                    panic!("expected one comment update");
                };
                assert!(body.ends_with("\n\n    use_value();\n"));
                assert!(!body.lines().any(|line| line == SUGGESTION_FENCE));
            } else {
                assert!(plan.updates.is_empty());
            }
        }
    }

    #[test]
    fn updates_native_suggestions_only_on_exact_live_anchors() {
        let old_body = format!("{SENTINEL_COMMENT_MARKER}\n\nThe original report");
        let mut artifact = matched_artifact(&old_body, true);
        let live = ranged_thread(&old_body, 1, 3);
        for (start, end, native) in [(Some(1), 3, true), (None, 3, false), (Some(1), 2, false)] {
            artifact.review.findings[0] =
                code_finding("file", Some(end), start, "    use_value();");
            let threads = [ReviewThread::deserialize(&live).unwrap()];
            let plan = plan_matches(&artifact, &threads).unwrap();
            assert!(plan.new_findings.is_empty());
            let [("root", body)] = plan.updates.as_slice() else {
                panic!("expected one comment update");
            };
            let expected = if native {
                "\n\n```suggestion\n    use_value();\n```\n"
            } else {
                "\n\n        use_value();\n"
            };
            assert!(body.ends_with(expected));

            let mut updated = live.clone();
            updated["comments"]["nodes"][0]["body"] = json!(body);
            let threads = [ReviewThread::deserialize(updated).unwrap()];
            assert!(
                plan_matches(&artifact, &threads)
                    .unwrap()
                    .updates
                    .is_empty()
            );
        }
    }

    #[test]
    fn keeps_existing_native_suggestions_without_an_eligible_replacement() {
        let old = code_finding("file", Some(3), Some(1), "old_fix();");
        let old_body = finding_body(&old, false, true);
        let mut artifact = matched_artifact(&old_body, true);
        let threads = [ReviewThread::deserialize(ranged_thread(&old_body, 1, 3)).unwrap()];
        let mut no_proposal = finding("file", Some(3));
        no_proposal.suggestion = None;
        for finding in [
            no_proposal,
            code_finding("file", Some(3), Some(1), "```"),
            code_finding("file", Some(3), Some(2), "different_range();"),
        ] {
            artifact.review.findings[0] = finding;
            let plan = plan_matches(&artifact, &threads).unwrap();
            assert!(plan.new_findings.is_empty());
            assert!(plan.updates.is_empty());
        }
    }

    #[test]
    fn deduplicates_native_bodies_only_on_the_same_range() {
        let finding = code_finding("file", Some(3), Some(1), "<h1>Heading</h1>");
        let body = finding_body(&finding, false, true);
        let html = old_html(
            "<p><strong>Suggestion:</strong></p>\n\n```suggestion\n<h1>Heading</h1>\n```\n",
        );
        let legacy = with_legacy_title(&html);
        let changed = legacy.replace("<h1>Heading</h1>", "<p><strong>Heading</strong></p>");
        let files = [vec![pull_file("file", Some(TWO_HUNKS))]];
        for (body, start, end, posts) in [
            (&body, 1, 3, false),
            (&html, 1, 3, false),
            (&legacy, 1, 3, false),
            (&changed, 1, 3, true),
            (&legacy, 2, 3, true),
            (&body, 1, 4, true),
        ] {
            let threads = [ReviewThread::deserialize(ranged_thread(body, start, end)).unwrap()];
            let payload = build_payload("head", &[&finding], &files, &threads).unwrap();
            assert_eq!(payload.is_some(), posts);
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
            assert!(line_hunk(&lines, line).is_some());
        }
        for line in [0, 2, 5, 7, 9, u64::MAX] {
            assert!(line_hunk(&lines, line).is_none());
        }

        file.patch = Some("@@ -0,0 +1 @@\n+new".to_owned());
        file.additions = Some(1);
        file.deletions = Some(0);
        assert!(line_hunk(&file.right_lines().unwrap(), 1).is_some());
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
            serde_json::from_slice(&new_payload(&artifact, &files).unwrap()).unwrap();
        assert_eq!(payload["comments"].as_array().unwrap().len(), 1);
        assert_eq!(payload["comments"][0]["path"], "src/demo.rs");
        assert_eq!(payload["comments"][0]["line"], 12);
        assert_eq!(payload["comments"][0]["side"], "RIGHT");
        assert_eq!(
            payload["comments"][0]["body"],
            concat!(
                "<!-- sentinel-review:v1 -->\n\n",
                "![Bug | High](https://img.shields.io/badge/Bug-High-red)\n\n",
                "# Issue title\n\n",
                "Observed behavior\n\n",
                "**Suggestion:**\n\nSuggested change\n",
            ),
        );
        let summary = payload["body"].as_str().unwrap();
        assert!(
            summary.starts_with("## Sentinel Review\n\nFindings: 9 · 1 inline · 8 in summary\n\n")
        );
        assert_eq!(summary.matches("\n# Issue title\n").count(), 8);
        for location in [
            "src/demo.rs:160",
            "src/demo.rs",
            "Src/demo.rs:12",
            "missing.rs:12",
            "binary.dat:12",
            "truncated.rs:12",
            "removed.rs:12",
            "duplicated.rs:12",
        ] {
            assert!(summary.contains(&format!(" · `{location}`\n\n")));
        }
    }

    // 本文のメンション、参照、HTML、数式をリテラルとして表示する。
    #[test]
    fn payloads_pin_the_commit_and_keep_model_text_literal() {
        let path = "src/a`\r\nb\"\\&<@owner>.rs";
        let mut finding = finding(path, Some(1));
        finding.category = Category::Other;
        finding.severity = Severity::Low;
        finding.title = "```\r# fake heading\r\n@someone & </h1>".to_owned();
        finding.description =
            "![image](https://github.com/owner/repo/pull/1)\n<script>\n</details>\n\n::error::not a command"
                .to_owned();
        finding.suggestion = Some(Suggestion::Legacy("$(echo hi)\n#42 '$x$'".to_owned()));
        let artifact = artifact(vec![finding]);
        let artifact = ReviewArtifact::parse(&serde_json::to_string(&artifact).unwrap()).unwrap();
        let files = [vec![pull_file(path, Some("@@ -1 +1 @@\n-before\n+after"))]];
        let payload: Value =
            serde_json::from_slice(&new_payload(&artifact, &files).unwrap()).unwrap();
        let title = concat!(
            "&#96;&#96;&#96; #\u{200b} fake heading @\u{200b}someone",
            " &amp; &lt;/h1&gt;",
        );
        let badge = "![Other | Low](https://img.shields.io/badge/Other-Low-green)";
        let text = concat!(
            "!\\[image\\](https\\://github.com/owner/repo/pull/1)\n&lt;script&gt;",
            "\n&lt;/details&gt;\n\n::\u{200b}error::not a command\n\n",
            "**Suggestion:**\n\n`$`(echo hi)\n#\u{200b}42 '`$`x`$`'\n",
        );
        assert_eq!(
            payload,
            json!({
                "commit_id": artifact.head,
                "event": "COMMENT",
                "body": "## Sentinel Review\n\nFindings: 1 · 1 inline · 0 in summary\n",
                "comments": [{
                    "path": path, "line": 1, "side": "RIGHT",
                    "body": format!("{SENTINEL_COMMENT_MARKER}\n\n{badge}\n\n# {title}\n\n{text}")
                }]
            })
        );

        let payload: Value = serde_json::from_slice(&new_payload(&artifact, &[]).unwrap()).unwrap();
        assert_eq!(payload["comments"], json!([]));
        assert_eq!(
            payload["body"],
            format!(
                "## Sentinel Review\n\nFindings: 1 · 0 inline · 1 in summary\n\n\
                 {badge} · src/a&#96; b\"\\\\&amp;&lt;@\u{200b}owner&gt;.rs:1\n\n# {title}\n\n{text}"
            ),
        );
    }

    #[test]
    fn escapes_github_autolinks_math_and_block_syntax_in_prose() {
        assert_eq!(
            markdown_text(concat!(
                "\r\n\0\nFirst paragraph.\r\n\r\n",
                "    \tIndented, not code.\r\n1. Not a list\n> Not a quote\n---\n",
                "https://example.com www.example.com a@example.com GH-1 :octocat:\n",
                "`$x$` $$y$$ $e83c516$ &#64;octocat\n\0\r\n",
            )),
            concat!(
                "First paragraph.\n\n",
                "Indented, not code.\n1\\. Not a list\n&gt; Not a quote\n\\---\n",
                "https\\://example.com www\\.example.com a@\u{200b}example.com GH-\u{200b}1 :\u{200b}octocat:\n",
                "&#96;`$`x`$`&#96; `$$`y`$$` `$`\u{200b}`e83c516`\u{200b}`$` &amp;#\u{200b}64;octocat",
            ),
        );
    }

    // 重要度ごとの表示名と配色
    #[test]
    fn renders_color_coded_severity_badges() {
        let mut finding = finding("file", None);
        finding.category = Category::Maintainability;
        for (severity, label, color) in [
            (Severity::Critical, "Critical", "darkred"),
            (Severity::High, "High", "red"),
            (Severity::Medium, "Medium", "orange"),
            (Severity::Low, "Low", "green"),
            (Severity::Info, "Info", "blue"),
        ] {
            finding.severity = severity;
            assert!(finding_body(&finding, false, false).starts_with(&format!(
                "{SENTINEL_COMMENT_MARKER}\n\n\
                 ![Maintainability | {label}](https://img.shields.io/badge/Maintainability-{label}-{color})"
            )));
        }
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
        artifact.review.findings[0].evidence = "x".repeat(BODY_LIMIT);
        let payload: Value =
            serde_json::from_slice(&new_payload(&artifact, &files).unwrap()).unwrap();
        assert_eq!(payload["comments"].as_array().unwrap().len(), INLINE_LIMIT);
        let summary = payload["body"].as_str().unwrap();
        assert!(summary.contains(&format!(
            "Findings: {} · {INLINE_LIMIT} inline · 1 in summary",
            INLINE_LIMIT + 1
        )));
        assert!(summary.contains(&format!("\n# Finding {INLINE_LIMIT}\n")));

        artifact.review.findings[INLINE_LIMIT]
            .description
            .push_str(&"x".repeat(BODY_LIMIT - summary.len()));
        let payload: Value =
            serde_json::from_slice(&new_payload(&artifact, &files).unwrap()).unwrap();
        assert_eq!(payload["body"].as_str().unwrap().len(), BODY_LIMIT);
        artifact.review.findings[INLINE_LIMIT].description.push('x');
        assert_eq!(
            new_payload(&artifact, &files).unwrap_err().to_string(),
            "the review summary exceeds 60 KiB"
        );

        artifact.review.findings[0].description = "界".repeat(BODY_LIMIT / 3);
        assert_eq!(
            new_payload(&artifact, &files).unwrap_err().to_string(),
            "a review comment exceeds 60 KiB"
        );
        assert_eq!(
            new_payload(&artifact, &[]).unwrap_err().to_string(),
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
