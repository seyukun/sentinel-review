use std::{
    collections::{BTreeMap, HashMap, HashSet},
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
        API_LIMIT, API_TIMEOUT, ReviewThread, SENTINEL_COMMENT_MARKER, STICKY_SUMMARY_MARKER,
        THREAD_MUTATION_LIMIT, current_review_thread, get_json, gh_api, resolve_thread,
        review_threads, sticky_summary, update_comment, valid_repository,
    },
    process::capture,
    review::{Category, Finding, ReviewArtifact, Severity, Suggestion, TokenUsage},
};

// 成果物、API応答、投稿本文の上限
const ARTIFACT_LIMIT: u64 = 2 * 1024 * 1024;
const FILES_LIMIT: usize = 16 * 1024 * 1024;
const BODY_LIMIT: usize = 60 * 1024;
const INLINE_LIMIT: usize = 50;
const SUGGESTION_FENCE: &str = "```suggestion";
const BADGE_URL: &str = "https://img.shields.io/badge";
const STALE_REVIEW: &str =
    "Skipping Sentinel Review: the pull request is closed or the reviewed commits changed.";

// 成果物と現在のPRを照合したレビュー投稿
pub(crate) fn run(
    repository: &str,
    pr_number: NonZeroU64,
    review_file: &Path,
    sticky: bool,
) -> Result<()> {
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
    let submission = build_payload(&artifact, &new_findings, &files, &threads)?;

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

    if sticky {
        let body = sticky_summary_body(submission.as_ref(), artifact.token_usage);
        let summary = sticky_summary(repository, pr_number, config.path())?;
        if summary.needs_write(&body) {
            if !current()? {
                return Ok(());
            }
            summary.write(config.path(), &body)?;
            println!("Published Sentinel Review summary.");
        }
    }

    if let Some(mut submission) = submission.filter(|s| !sticky || !s.comments.is_empty()) {
        if sticky {
            submission.body = "Inline findings from Sentinel Review.".to_owned();
        }
        let payload = serde_json::to_vec(&submission)
            .map_err(|_| anyhow!("could not encode the review payload"))?;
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
    } else if !sticky {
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
        if root.body != matched.original_body {
            ensure!(
                matched.update
                    && same_finding_body(
                        &root.body,
                        &finding_body(finding, native_suggestion),
                        finding,
                    ),
                "A matched review comment changed; rerun the review to refresh thread matches before publishing."
            );
        } else if matched.update
            && thread.editable()
            && updates.len() < THREAD_MUTATION_LIMIT
            // 対象範囲に合う修正案がなければ、適用可能な既存の提案を残す。
            && (native_suggestion || !root.body.lines().any(|line| line == SUGGESTION_FENCE))
        {
            let body = finding_body(finding, native_suggestion);
            if !same_finding_body(&root.body, &body, finding) {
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

// 行コメントの作成と指摘の集計
fn build_payload<'a>(
    artifact: &'a ReviewArtifact,
    findings: &[&'a Finding],
    files: &[Vec<PullFile>],
    threads: &[ReviewThread],
) -> Result<Option<Submission<'a>>> {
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

    let mut comments = Vec::new();
    let mut counts = BTreeMap::<_, [usize; SEVERITY_BADGES.len()]>::new();
    for &finding in findings {
        if let Some(line) = finding.line
            && let Some(Some(ranges)) = right_lines.get(finding.file.as_str())
            && let Some(hunk) = line_hunk(ranges, line.get())
        {
            let proposal =
                native_suggestion_range(finding).filter(|(start, _)| hunk.contains(&start.get()));
            let body = finding_body(finding, proposal.is_some());
            // 投稿ジョブ再実行時の同一本文の再投稿防止
            if threads.iter().any(|thread| {
                thread.overlaps(&finding.file, (line, line))
                    && proposal.is_none_or(|range| thread.right_range() == Some(range))
                    && thread.root().is_some_and(|root| {
                        root.sentinel_owned() && same_finding_body(&root.body, &body, finding)
                    })
            }) {
                continue;
            }
            if comments.len() < INLINE_LIMIT {
                ensure!(body.len() <= BODY_LIMIT, "a review comment exceeds 60 KiB");
                let start_line = proposal
                    .map(|(start, _)| start)
                    .filter(|&start| start < line);
                comments.push(InlineComment {
                    path: &finding.file,
                    body,
                    line,
                    side: "RIGHT",
                    start_line,
                    start_side: start_line.map(|_| "RIGHT"),
                });
            }
        }
        let severity = severity_index(&finding.severity);
        counts.entry(category_tag(&finding.category)).or_default()[severity] += 1;
    }
    if counts.is_empty() {
        return Ok(None);
    }
    Ok(Some(Submission {
        commit_id: &artifact.head,
        event: "COMMENT",
        body: overview_body(counts, artifact.token_usage),
        comments,
    }))
}

// (Label, color, legacy color) in count-column order.
const SEVERITY_BADGES: [(&str, &str, &str); 5] = [
    ("Critical", "b42318", "darkred"),
    ("High", "red", "red"),
    ("Medium", "806000", "orange"),
    ("Low", "1d4ed8", "green"),
    ("Info", "57606a", "blue"),
];

fn severity_index(severity: &Severity) -> usize {
    match severity {
        Severity::Critical => 0,
        Severity::High => 1,
        Severity::Medium => 2,
        Severity::Low => 3,
        Severity::Info => 4,
    }
}

fn category_tag(category: &Category) -> (&'static str, &'static str) {
    match category {
        Category::Bug => ("Bug", "🐛"),
        Category::Security => ("Security", "🔒"),
        Category::Performance => ("Performance", "⚡"),
        Category::Design => ("Design", "📐"),
        Category::Maintainability => ("Maintainability", "🛠️"),
        Category::Readability => ("Readability", "📖"),
        Category::Test => ("Test", "🧪"),
        Category::Style => ("Style", "🎨"),
        Category::Other => ("Other", "📎"),
    }
}

fn overview_body(
    counts: BTreeMap<(&str, &str), [usize; SEVERITY_BADGES.len()]>,
    token_usage: Option<TokenUsage>,
) -> String {
    let mut body = "## Sentinel Review\n\n| 🏷️ Tag |".to_owned();
    for (label, color, _) in SEVERITY_BADGES {
        write!(
            body,
            " ![{label}]({BADGE_URL}/{label}-{color}?style=flat-square) |"
        )
        .unwrap();
    }
    body.push_str("\n| --- |");
    for _ in SEVERITY_BADGES {
        body.push_str(" ---: |");
    }
    body.push('\n');

    let mut totals = [0; SEVERITY_BADGES.len()];
    for ((tag, emoji), row) in counts {
        for (total, count) in totals.iter_mut().zip(row) {
            *total += count;
        }
        write_count_row(&mut body, &format!("{emoji} {tag}"), row);
    }
    let total = totals.iter().sum::<usize>();
    write_count_row(&mut body, &format!("**Total ({total})**"), totals);
    if let Some(usage) = token_usage {
        writeln!(
            body,
            "\nInput: `{}`, Cache: `{}`, Output: `{}`",
            usage.input, usage.cache, usage.output
        )
        .unwrap();
    }
    body
}

fn sticky_summary_body(
    submission: Option<&Submission<'_>>,
    token_usage: Option<TokenUsage>,
) -> String {
    let mut body = format!("{STICKY_SUMMARY_MARKER}\n\n");
    match submission {
        Some(submission) => body.push_str(&submission.body),
        None => body.push_str(&overview_body(BTreeMap::new(), token_usage)),
    }
    body
}

fn write_count_row(body: &mut String, tag: &str, counts: [usize; SEVERITY_BADGES.len()]) {
    write!(body, "| {tag} |").unwrap();
    for (index, count) in counts.into_iter().enumerate() {
        match count {
            0 => body.push_str(" — |"),
            _ if index <= severity_index(&Severity::High) => {
                write!(body, " **{count}** |").unwrap()
            }
            _ => write!(body, " {count} |").unwrap(),
        }
    }
    body.push('\n');
}

// 指摘本文をMarkdownで表示する。
fn finding_body(finding: &Finding, native_suggestion: bool) -> String {
    let (tag, emoji) = category_tag(&finding.category);
    let (severity, color, _) = SEVERITY_BADGES[severity_index(&finding.severity)];
    let title = finding
        .title
        .replace("\r\n", " ")
        .replace(['\r', '\n'], " ");
    let mut body = format!(
        "{SENTINEL_COMMENT_MARKER}\n\n## {title}\n\n\
         ![{emoji} {tag} | {severity}]({BADGE_URL}/"
    );
    for byte in emoji.bytes() {
        write!(body, "%{byte:02X}").unwrap();
    }
    write!(body, "%20{tag}-{severity}-{color})\n\n").unwrap();
    write_prose(&mut body, &finding.description);
    match &finding.suggestion {
        Some(Suggestion::Legacy(text)) => {
            body.push_str("\n**Suggestion:**\n\n");
            write_prose(&mut body, text);
        }
        Some(Suggestion::Code(replacement)) => {
            write_suggestion_code(&mut body, &replacement.code, native_suggestion);
        }
        _ => {}
    }
    body
}

// 既知の表示差だけを許し、説明文と修正案はそのまま比較する。
fn same_finding_body(existing: &str, generated: &str, finding: &Finding) -> bool {
    if existing == generated {
        return true;
    }
    let mut generated = generated.splitn(4, "\n\n").skip(1);
    let (Some(heading), Some(badge), Some(prose)) =
        (generated.next(), generated.next(), generated.next())
    else {
        return false;
    };
    let mut existing = existing.splitn(4, "\n\n");
    let (Some(SENTINEL_COMMENT_MARKER), Some(first), Some(second)) =
        (existing.next(), existing.next(), existing.next())
    else {
        return false;
    };
    if existing.next() != Some(prose) {
        return false;
    }
    let h1 = heading.strip_prefix('#');
    if h1 == Some(first) {
        return second == badge;
    }

    let (tag, _) = category_tag(&finding.category);
    let (severity, _, legacy_color) = SEVERITY_BADGES[severity_index(&finding.severity)];
    (second == heading || h1 == Some(second))
        && first == format!("![{tag} | {severity}]({BADGE_URL}/{tag}-{severity}-{legacy_color})")
}

fn write_suggestion_code(body: &mut String, code: &str, native: bool) {
    if native {
        writeln!(body, "\n**Suggestion:**\n\n{SUGGESTION_FENCE}").unwrap();
        if !code.is_empty() {
            writeln!(body, "{code}").unwrap();
        }
        body.push_str("```\n");
    } else if !code.is_empty() && displayable_code(code) {
        body.push_str("\n**Suggestion:**\n\n");
        for line in code.split('\n') {
            writeln!(body, "    {line}").unwrap();
        }
    }
}

// Reserve GitHub's suggestion fence language for structured replacements.
// shortcut: Scan fence-like lines even inside literal examples; use a GFM parser if those examples must be preserved.
fn write_prose(body: &mut String, text: &str) {
    for line in text.split_inclusive(['\r', '\n']) {
        let mut fence = line;
        loop {
            fence = fence.trim_start_matches([' ', '\t']);
            if let Some(rest) = fence.strip_prefix('>') {
                fence = rest;
                continue;
            }
            let digits = fence.bytes().take_while(u8::is_ascii_digit).count();
            let rest = if (1..=9).contains(&digits) {
                fence[digits..].strip_prefix(['.', ')'])
            } else {
                fence.strip_prefix(['-', '+', '*'])
            };
            let Some(rest) = rest.filter(|rest| rest.starts_with([' ', '\t'])) else {
                break;
            };
            fence = rest;
        }

        let Some(marker @ ('`' | '~')) = fence.chars().next() else {
            body.push_str(line);
            continue;
        };
        let info = fence.trim_start_matches(marker);
        if fence.len() - info.len() < 3 || (marker == '`' && info.contains('`')) {
            body.push_str(line);
            continue;
        }
        let info = info.trim_start();
        let tag = info.split_whitespace().next().unwrap_or("");
        let name = tag.split([':', '&', '\\']).next().unwrap();
        // Encoded info can decode to the reserved language or to a separator after it.
        let ambiguous = tag[name.len()..].starts_with(['&', '\\'])
            && "suggestion"
                .get(..name.len())
                .is_some_and(|prefix| name.eq_ignore_ascii_case(prefix));
        if name.eq_ignore_ascii_case("suggestion") || ambiguous {
            body.push_str(&line[..line.len() - info.len()]);
            body.push_str("text");
            body.push_str(&info[tag.len()..]);
        } else {
            body.push_str(line);
        }
    }
    body.push('\n');
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::review::{Replacement, Review, ThreadMatch, ThreadResolution};

    const OVERVIEW_HEADER: &str = concat!(
        "## Sentinel Review\n\n",
        "| 🏷️ Tag | ![Critical](https://img.shields.io/badge/Critical-b42318?style=flat-square) |",
        " ![High](https://img.shields.io/badge/High-red?style=flat-square) |",
        " ![Medium](https://img.shields.io/badge/Medium-806000?style=flat-square) |",
        " ![Low](https://img.shields.io/badge/Low-1d4ed8?style=flat-square) |",
        " ![Info](https://img.shields.io/badge/Info-57606a?style=flat-square) |\n",
        "| --- | ---: | ---: | ---: | ---: | ---: |\n",
    );
    const BUG_HIGH_COUNTS: &str = "| 🐛 Bug | — | **1** | — | — | — |\n\
                                   | **Total (1)** | — | **1** | — | — | — |\n";
    const BUG_HIGH_BADGE: &str =
        "![🐛 Bug | High](https://img.shields.io/badge/%F0%9F%90%9B%20Bug-High-red)";

    // レビュー成果物のテストデータ
    fn artifact(findings: Vec<Finding>) -> ReviewArtifact {
        ReviewArtifact {
            base: "a".repeat(40),
            head: "b".repeat(40),
            review: Review { findings },
            thread_matches: Vec::new(),
            thread_resolutions: Vec::new(),
            token_usage: None,
        }
    }

    fn new_payload(artifact: &ReviewArtifact, files: &[Vec<PullFile>]) -> Result<Vec<u8>> {
        let plan = plan_matches(artifact, &[])?;
        let submission = build_payload(artifact, &plan.new_findings, files, &[])?.unwrap();
        Ok(serde_json::to_vec(&submission)?)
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

    // 比較済み指摘と同一本文の除外、および同じ行の別指摘の保持
    #[test]
    fn counts_only_new_findings_without_hiding_distinct_issues() {
        let mut duplicate = finding("file", Some(1));
        duplicate.category = Category::Style;
        let body = finding_body(&duplicate, false);
        let mut artifact = matched_artifact(&body, false);
        let threads = [ReviewThread::deserialize(thread(&body)).unwrap()];
        let files = [vec![pull_file("file", Some("@@ -1 +1 @@\n-old\n+new"))]];
        let plan = plan_matches(&artifact, &threads).unwrap();
        assert!(plan.updates.is_empty());
        assert!(
            build_payload(&artifact, &plan.new_findings, &files, &threads)
                .unwrap()
                .is_none()
        );

        let mut distinct = finding("file", Some(1));
        distinct.title = "A different issue".to_owned();
        artifact.review.findings.extend([distinct, duplicate]);
        let plan = plan_matches(&artifact, &threads).unwrap();
        let submission = build_payload(&artifact, &plan.new_findings, &files, &threads)
            .unwrap()
            .unwrap();
        assert_eq!(
            sticky_summary_body(Some(&submission), artifact.token_usage),
            format!("{STICKY_SUMMARY_MARKER}\n\n{OVERVIEW_HEADER}{BUG_HIGH_COUNTS}")
        );
        let payload = serde_json::to_value(submission).unwrap();
        assert_eq!(
            payload["body"],
            format!("{OVERVIEW_HEADER}{BUG_HIGH_COUNTS}")
        );
        assert_eq!(payload["comments"].as_array().unwrap().len(), 1);
        assert_eq!(
            payload["comments"][0]["body"],
            finding_body(&artifact.review.findings[1], false)
        );
    }

    // 現在の編集可否と適用済み更新の確認
    #[test]
    fn edits_only_an_eligible_root_and_skips_an_applied_edit() {
        let old_body = format!("{SENTINEL_COMMENT_MARKER}\n\nThe original report");
        let artifact = matched_artifact(&old_body, true);
        let desired = finding_body(&artifact.review.findings[0], false);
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
        for data in [resolved, replied, foreign, thread(&desired)] {
            let threads = [ReviewThread::deserialize(&data).unwrap()];
            let plan = plan_matches(&artifact, &threads).unwrap();
            assert!(plan.new_findings.is_empty());
            assert!(plan.updates.is_empty());
        }
        let h1 = desired.replacen("\n\n## ", "\n\n# ", 1);
        for body in [&desired, &h1] {
            let already_current = matched_artifact(body, true);
            let threads = [ReviewThread::deserialize(thread(body)).unwrap()];
            let plan = plan_matches(&already_current, &threads).unwrap();
            assert!(plan.new_findings.is_empty() && plan.updates.is_empty());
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
        let body = finding_body(plan.new_findings[0], false);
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
            (
                thread(&body.replace("Suggested change", "Other change")),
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
            let payload = build_payload(&artifact, &plan.new_findings, files, &threads).unwrap();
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
            assert_eq!(
                text,
                format!(
                    "{SENTINEL_COMMENT_MARKER}\n\n## Issue title\n\n{BUG_HIGH_BADGE}\n\nObserved behavior\n\n"
                )
            );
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
            assert_eq!(
                payload["body"],
                format!("{OVERVIEW_HEADER}{BUG_HIGH_COUNTS}")
            );
            let comments = payload["comments"].as_array().unwrap();
            if inline {
                let comment = &comments[0];
                assert_eq!(comment["line"], json!(line));
                assert_eq!(comment["side"], "RIGHT");
                assert!(comment.get("start_line").is_none());
                assert!(comment.get("start_side").is_none());
                let body = comment["body"].as_str().unwrap();
                assert!(!body.contains(SUGGESTION_FENCE));
                assert!(body.ends_with("\n\n        use_value();\n"));
            } else {
                assert!(comments.is_empty());
            }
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
        let files = [vec![pull_file("file", Some(TWO_HUNKS))]];
        let payload: Value =
            serde_json::from_slice(&new_payload(&artifact, &files).unwrap()).unwrap();
        let literal = "\n\n    a\n    ```\n    ```suggestion\n    <tag> @owner\n    ```\n";
        let comments = payload["comments"].as_array().unwrap();
        assert!(comments[0]["body"].as_str().unwrap().ends_with(literal));
        for comment in comments {
            assert!(comment.get("start_line").is_none());
            let body = comment["body"].as_str().unwrap();
            assert!(!body.lines().any(|line| line == SUGGESTION_FENCE));
            assert!(!body.contains(['\r', '\0']));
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
        let old_body = finding_body(&old, true);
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
    fn deduplicates_and_replays_exact_native_bodies_on_the_same_range() {
        let mut artifact = matched_artifact("The previous report", true);
        artifact.review.findings[0] = code_finding("file", Some(3), Some(1), "use_value();");
        artifact.review.findings[0].severity = Severity::Medium;
        artifact.review.findings[0].description =
            "Observed behavior\n\n## Details\nMore text".to_owned();
        let finding = &artifact.review.findings[0];
        let body = finding_body(finding, true);
        let h1 = body.replacen("\n\n## ", "\n\n# ", 1);
        let legacy_h2 = format!(
            "{SENTINEL_COMMENT_MARKER}\n\n\
             ![Bug | Medium](https://img.shields.io/badge/Bug-Medium-orange)\n\n\
             ## Issue title\n\nObserved behavior\n\n## Details\nMore text\n\n\
             **Suggestion:**\n\n```suggestion\nuse_value();\n```\n"
        );
        let legacy_h1 = legacy_h2.replacen("\n\n## ", "\n\n# ", 1);
        let changed_title = legacy_h1.replace("Issue title", "Other issue");
        let changed_description = legacy_h1.replace("## Details", "# Details");
        let changed_suggestion = legacy_h1.replace("use_value();", "use_other_value();");
        let changed_badge = legacy_h1.replace("Bug-Medium-orange", "Bug-Medium-806000");
        let changed_marker = legacy_h1.replace(SENTINEL_COMMENT_MARKER, "<!-- different -->");
        let files = [vec![pull_file("file", Some(TWO_HUNKS))]];
        for (body, start, end, posts) in [
            (&body, 1, 3, false),
            (&h1, 1, 3, false),
            (&legacy_h2, 1, 3, false),
            (&legacy_h1, 1, 3, false),
            (&changed_title, 1, 3, true),
            (&changed_description, 1, 3, true),
            (&changed_suggestion, 1, 3, true),
            (&changed_badge, 1, 3, true),
            (&changed_marker, 1, 3, true),
            (&legacy_h1, 2, 3, true),
            (&legacy_h2, 1, 4, true),
        ] {
            let threads = [ReviewThread::deserialize(ranged_thread(body, start, end)).unwrap()];
            let payload = build_payload(&artifact, &[finding], &files, &threads).unwrap();
            assert_eq!(payload.is_some(), posts, "{start}..={end}: {body}");
            let plan = plan_matches(&artifact, &threads);
            if posts {
                assert!(plan.is_err());
            } else {
                let plan = plan.unwrap();
                assert!(plan.new_findings.is_empty() && plan.updates.is_empty());
            }
        }
        for body in [legacy_h1, legacy_h2] {
            let threads = [ReviewThread::deserialize(ranged_thread(&body, 1, 3)).unwrap()];
            artifact.thread_matches[0].original_body = body;
            let plan = plan_matches(&artifact, &threads).unwrap();
            assert!(plan.new_findings.is_empty() && plan.updates.is_empty());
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

    // 行を検証できない指摘もタグと重要度で集計する
    #[test]
    fn counts_unmapped_findings_without_posting_details() {
        let mut out_of_range = finding("src/demo.rs", Some(160));
        out_of_range.category = Category::Security;
        out_of_range.severity = Severity::Critical;
        let mut unlocated = finding("src/demo.rs", None);
        unlocated.category = Category::Maintainability;
        unlocated.severity = Severity::Info;
        let artifact = artifact(vec![
            finding("src/demo.rs", Some(12)),
            out_of_range,
            unlocated,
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
            format!(
                "<!-- sentinel-review:v1 -->\n\n## Issue title\n\n{BUG_HIGH_BADGE}\n\n\
                 Observed behavior\n\n**Suggestion:**\n\nSuggested change\n"
            ),
        );
        assert_eq!(
            payload["body"],
            format!(
                "{OVERVIEW_HEADER}\
                 | 🐛 Bug | — | **7** | — | — | — |\n\
                 | 🛠️ Maintainability | — | — | — | — | 1 |\n\
                 | 🔒 Security | **1** | — | — | — | — |\n\
                 | **Total (9)** | **1** | **7** | — | — | 1 |\n"
            ),
        );
    }

    #[test]
    fn renders_reported_token_usage_below_the_overview_table() {
        let legacy = json!({
            "base": "a".repeat(40),
            "head": "b".repeat(40),
            "review": { "findings": [finding("file", None)] },
        });
        let mut artifact = ReviewArtifact::parse(&legacy.to_string()).unwrap();
        let table = format!("{OVERVIEW_HEADER}{BUG_HIGH_COUNTS}");
        let payload: Value = serde_json::from_slice(&new_payload(&artifact, &[]).unwrap()).unwrap();
        assert_eq!(payload["body"], table);

        artifact.token_usage = Some(TokenUsage {
            input: 123,
            cache: 456,
            output: 789,
        });
        let payload: Value = serde_json::from_slice(&new_payload(&artifact, &[]).unwrap()).unwrap();
        assert_eq!(
            payload["body"],
            format!("{table}\nInput: `123`, Cache: `456`, Output: `789`\n")
        );
        let submission = build_payload(&artifact, &[], &[], &[]).unwrap();
        assert!(submission.is_none());
        assert_eq!(
            sticky_summary_body(submission.as_ref(), artifact.token_usage),
            format!(
                "{STICKY_SUMMARY_MARKER}\n\n{OVERVIEW_HEADER}\
                 | **Total (0)** | — | — | — | — | — |\n\nInput: `123`, Cache: `456`, Output: `789`\n"
            )
        );
    }

    #[test]
    fn payloads_pin_the_commit_and_preserve_github_markdown() {
        let path = " src/a``\r\nb\"\\&<@owner>\t.rs";
        let description = concat!(
            "`foo` returns **an error**. See [docs][ref], #42 and @owner.  \r\n",
            "  This line belongs to the same paragraph.\r\n\r\n",
            "1. First\n   - Nested\n\n",
            "> A note with *emphasis*.\n\n",
            "    indented();\n\n",
            "```rust\n\tlet raw = \"`<&>`\";\n```\n\n",
            "[ref]: https://example.com/docs",
        );
        let legacy = "Use `foo` and **handle the error**.";
        let mut finding = finding(path, Some(1));
        finding.category = Category::Other;
        finding.severity = Severity::Low;
        finding.title =
            "Use `foo`\r\nwith *care*\r(see [docs](https://example.com))\nfor #42".to_owned();
        finding.description = description.to_owned();
        finding.suggestion = Some(Suggestion::Legacy(legacy.to_owned()));
        let artifact = artifact(vec![finding]);
        let artifact = ReviewArtifact::parse(&serde_json::to_string(&artifact).unwrap()).unwrap();
        let files = [vec![pull_file(path, Some("@@ -1 +1 @@\n-before\n+after"))]];
        let payload: Value =
            serde_json::from_slice(&new_payload(&artifact, &files).unwrap()).unwrap();
        let title = "Use `foo` with *care* (see [docs](https://example.com)) for #42";
        let badge =
            "![📎 Other | Low](https://img.shields.io/badge/%F0%9F%93%8E%20Other-Low-1d4ed8)";
        let overview = format!(
            "{OVERVIEW_HEADER}\
             | 📎 Other | — | — | — | 1 | — |\n\
             | **Total (1)** | — | — | — | 1 | — |\n"
        );
        assert_eq!(
            payload,
            json!({
                "commit_id": artifact.head,
                "event": "COMMENT",
                "body": overview,
                "comments": [{
                    "path": path, "line": 1, "side": "RIGHT",
                    "body": format!(
                        "{SENTINEL_COMMENT_MARKER}\n\n## {title}\n\n{badge}\n\n\
                         {description}\n\n**Suggestion:**\n\n{legacy}\n"
                    )
                }]
            })
        );

        let payload: Value = serde_json::from_slice(&new_payload(&artifact, &[]).unwrap()).unwrap();
        assert_eq!(payload["comments"], json!([]));
        assert_eq!(payload["body"], overview);
    }

    #[test]
    fn keeps_prose_fences_separate_from_validated_suggestions() {
        let description = concat!(
            "```suggestion``` is inline code.\n\n",
            "```suggestion\nunverified();\n```\n\n",
            "> 1. ~~~~ SuGgEsTiOn:-1+1\tmetadata\r\n>    quoted();\r\n>    ~~~~\r\n\r\n",
            "- ```sugges&#116;ion\r  entity();\r  ```",
        );
        let expected = concat!(
            "```suggestion``` is inline code.\n\n",
            "```text\nunverified();\n```\n\n",
            "> 1. ~~~~ text\tmetadata\r\n>    quoted();\r\n>    ~~~~\r\n\r\n",
            "- ```text\r  entity();\r  ```",
        );
        let mut finding = finding("file", Some(3));
        finding.title = "Issue title\r\n```suggestion\rnot_a_fence()\n```".to_owned();
        finding.description = description.to_owned();
        finding.suggestion = Some(Suggestion::Legacy(
            "```\\suggestion\nlegacy();\n```".to_owned(),
        ));
        let mut artifact = artifact(vec![finding]);
        let files = [vec![pull_file("file", Some(TWO_HUNKS))]];
        let payload: Value =
            serde_json::from_slice(&new_payload(&artifact, &files).unwrap()).unwrap();
        let comment = &payload["comments"][0];
        assert_eq!(comment["line"], 3);
        assert!(comment.get("start_line").is_none() && comment.get("start_side").is_none());
        assert!(comment["body"].as_str().unwrap().ends_with(&format!(
            "\n\n## Issue title ```suggestion not_a_fence() ```\n\n{BUG_HIGH_BADGE}\n\n{expected}\n\n\
             **Suggestion:**\n\n```text\nlegacy();\n```\n"
        )));

        artifact.review.findings[0].suggestion = Some(Suggestion::Code(Replacement {
            code: "    use_value();".to_owned(),
            start_line: NonZeroU64::new(1),
        }));
        let payload: Value =
            serde_json::from_slice(&new_payload(&artifact, &files).unwrap()).unwrap();
        let comment = &payload["comments"][0];
        assert_eq!(comment["start_line"], 1);
        assert_eq!(comment["start_side"], "RIGHT");
        assert!(comment["body"].as_str().unwrap().ends_with(&format!(
            "\n\n{expected}\n\n**Suggestion:**\n\n{SUGGESTION_FENCE}\n    use_value();\n```\n"
        )));
    }

    // 新旧の重要度バッジの表示名と配色
    #[test]
    fn renders_color_coded_severity_badges() {
        let mut finding = finding("file", None);
        finding.category = Category::Maintainability;
        for (severity, label, color, legacy_color) in [
            (Severity::Critical, "Critical", "b42318", "darkred"),
            (Severity::High, "High", "red", "red"),
            (Severity::Medium, "Medium", "806000", "orange"),
            (Severity::Low, "Low", "1d4ed8", "green"),
            (Severity::Info, "Info", "57606a", "blue"),
        ] {
            finding.severity = severity;
            let body = finding_body(&finding, false);
            assert!(body.starts_with(&format!(
                "{SENTINEL_COMMENT_MARKER}\n\n## Issue title\n\n\
                 ![🛠️ Maintainability | {label}](https://img.shields.io/badge/%F0%9F%9B%A0%EF%B8%8F%20Maintainability-{label}-{color})\n\n"
            )));
            let legacy = format!(
                "{SENTINEL_COMMENT_MARKER}\n\n\
                 ![Maintainability | {label}](https://img.shields.io/badge/Maintainability-{label}-{legacy_color})\n\n\
                 ## Issue title\n\nObserved behavior\n\n**Suggestion:**\n\nSuggested change\n"
            );
            assert!(same_finding_body(&legacy, &body, &finding));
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
        let over_limit = &mut artifact.review.findings[INLINE_LIMIT];
        over_limit.category = Category::Test;
        over_limit.severity = Severity::Medium;
        over_limit.description = "x".repeat(BODY_LIMIT);
        let overview = format!(
            "{OVERVIEW_HEADER}\
             | 🐛 Bug | — | **50** | — | — | — |\n\
             | 🧪 Test | — | — | 1 | — | — |\n\
             | **Total (51)** | — | **50** | 1 | — | — |\n"
        );
        let payload: Value =
            serde_json::from_slice(&new_payload(&artifact, &files).unwrap()).unwrap();
        assert_eq!(payload["comments"].as_array().unwrap().len(), INLINE_LIMIT);
        assert_eq!(payload["body"], overview);

        artifact.review.findings[0].description = "界".repeat(BODY_LIMIT / 3);
        assert_eq!(
            new_payload(&artifact, &files).unwrap_err().to_string(),
            "a review comment exceeds 60 KiB"
        );
        let payload: Value = serde_json::from_slice(&new_payload(&artifact, &[]).unwrap()).unwrap();
        assert_eq!(payload["comments"], json!([]));
        assert_eq!(payload["body"], overview);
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
