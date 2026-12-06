use std::{collections::HashSet, env, num::NonZeroU64, path::Path, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use subprocess::{Exec, Redirection};

use crate::process::capture;

pub(crate) const API_LIMIT: usize = 1024 * 1024;
pub(crate) const API_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const SENTINEL_COMMENT_MARKER: &str = "<!-- sentinel-review:v1 -->";
pub(crate) const STICKY_SUMMARY_MARKER: &str = "<!-- sentinel-review:sticky-summary:v1 -->";
// shortcut: 更新と解決を各50件まで、超過時の分割実行
pub(crate) const THREAD_MUTATION_LIMIT: usize = 50;
const COMMENT_BODY_LIMIT: usize = 60 * 1024;
const THREAD_LOOKUP: &str = "GitHub review thread lookup";
const INVALID_THREADS: &str = "invalid response from GitHub review thread lookup";
const STICKY_SUMMARY_LOOKUP: &str = "GitHub sticky summary lookup";
const INVALID_STICKY_SUMMARY: &str = "invalid response from GitHub sticky summary lookup";

// 返信本文を取得せず、件数だけで会話の有無を判定する
const REVIEW_THREADS_QUERY: &str = r#"
query($owner: String!, $repo: String!, $number: Int!, $endCursor: String) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      state
      baseRefOid
      headRefOid
      reviewThreads(first: 100, after: $endCursor) {
        nodes { ...SentinelThread }
        pageInfo { hasNextPage endCursor }
      }
    }
  }
}
"#;

const REVIEW_THREAD_QUERY: &str = r#"
query($id: ID!) {
  node(id: $id) {
    ... on PullRequestReviewThread {
      ...SentinelThread
      pullRequest { state baseRefOid headRefOid }
    }
  }
}
"#;

const REVIEW_THREAD_FIELDS: &str = r#"
fragment SentinelThread on PullRequestReviewThread {
  id
  isResolved
  isOutdated
  subjectType
  path
  line
  startLine
  diffSide
  startDiffSide
  comments(first: 1) {
    totalCount
    nodes {
      id
      body
      originalCommit { oid }
      author { __typename login }
      viewerDidAuthor
      pullRequestReview { body }
    }
  }
}
"#;

const STICKY_SUMMARY_QUERY: &str = r#"
query($owner: String!, $repo: String!, $number: Int!, $endCursor: String) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      id
      comments(first: 100, after: $endCursor) {
        nodes { id body author { __typename login } viewerDidAuthor }
        pageInfo { hasNextPage endCursor }
      }
    }
  }
}
"#;

const ADD_COMMENT: &str = r#"
mutation($input: AddCommentInput!) {
  addComment(input: $input) { subject { id } commentEdge { node { id } } }
}
"#;

const UPDATE_ISSUE_COMMENT: &str = r#"
mutation($input: UpdateIssueCommentInput!) {
  updateIssueComment(input: $input) { issueComment { id } }
}
"#;

const UPDATE_COMMENT: &str = r#"
mutation($input: UpdatePullRequestReviewCommentInput!) {
  updatePullRequestReviewComment(input: $input) { pullRequestReviewComment { id } }
}
"#;

const RESOLVE_THREAD: &str = r#"
mutation($input: ResolveReviewThreadInput!) {
  resolveReviewThread(input: $input) { thread { id isResolved } }
}
"#;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReviewThread {
    pub(crate) id: String,
    pub(crate) path: String,
    pub(crate) is_outdated: bool,
    pub(crate) is_resolved: bool,
    subject_type: String,
    line: Option<i32>,
    start_line: Option<i32>,
    diff_side: Option<String>,
    start_diff_side: Option<String>,
    comments: ThreadComments,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadComments {
    total_count: u32,
    nodes: Vec<Option<ReviewComment>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReviewComment {
    pub(crate) id: String,
    pub(crate) body: String,
    original_commit: Option<CommentCommit>,
    author: Option<CommentAuthor>,
    #[serde(default)]
    viewer_did_author: bool,
    pull_request_review: Option<CommentReview>,
}

#[derive(Deserialize)]
struct CommentAuthor {
    #[serde(rename = "__typename")]
    kind: Option<String>,
    login: Option<String>,
}

impl CommentAuthor {
    fn is_actions_bot(&self) -> bool {
        self.kind.as_deref() == Some("Bot")
            && matches!(
                self.login.as_deref(),
                Some("github-actions" | "github-actions[bot]")
            )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueComment {
    id: String,
    body: String,
    // A deleted author can be null, but the query must return the field.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    author: Option<CommentAuthor>,
    viewer_did_author: bool,
}

pub(crate) struct StickySummary {
    pull_id: String,
    existing: Option<IssueComment>,
}

#[derive(Deserialize)]
struct CommentReview {
    body: Option<String>,
}

#[derive(Deserialize)]
struct CommentCommit {
    oid: String,
}

impl ReviewThread {
    pub(crate) fn root(&self) -> Option<&ReviewComment> {
        self.comments.nodes.first()?.as_ref()
    }

    pub(crate) fn right_range(&self) -> Option<(NonZeroU64, NonZeroU64)> {
        if self.is_outdated
            || self.subject_type != "LINE"
            || self.diff_side.as_deref() != Some("RIGHT")
        {
            return None;
        }
        let end = self.line?;
        // GitHubの単一行コメントは開始行がnullまたは終了行と同じ値になる
        let start = self.start_line.unwrap_or(end);
        let right_start = match self.start_diff_side.as_deref() {
            Some("RIGHT") => true,
            None => start == end,
            _ => false,
        };
        if !right_start || start > end {
            return None;
        }
        Some((
            NonZeroU64::new(start.try_into().ok()?)?,
            NonZeroU64::new(end.try_into().ok()?)?,
        ))
    }

    pub(crate) fn overlaps(&self, path: &str, (start, end): (NonZeroU64, NonZeroU64)) -> bool {
        self.path == path
            && self
                .right_range()
                .is_some_and(|(thread_start, thread_end)| {
                    start <= thread_end && thread_start <= end
                })
    }

    pub(crate) fn editable(&self) -> bool {
        !self.is_resolved
            && self.right_range().is_some()
            && self.comments.total_count == 1
            && self.comments.nodes.len() == 1
            && self.root().is_some_and(ReviewComment::sentinel_owned)
    }

    pub(crate) fn resolve_eligible(&self) -> bool {
        !self.is_resolved
            && self.is_outdated
            && self.subject_type == "LINE"
            && self.root().is_some_and(ReviewComment::sentinel_owned)
    }
}

impl ReviewComment {
    pub(crate) fn original_commit(&self) -> Option<&str> {
        self.original_commit
            .as_ref()
            .map(|commit| commit.oid.as_str())
    }

    pub(crate) fn sentinel_owned(&self) -> bool {
        let actions_bot = self
            .author
            .as_ref()
            .is_some_and(CommentAuthor::is_actions_bot);
        if self.body.lines().next() == Some(SENTINEL_COMMENT_MARKER) {
            return actions_bot || self.viewer_did_author;
        }

        // github-actionsの共有名だけでは旧版Sentinelの投稿を識別できない
        actions_bot
            && self
                .pull_request_review
                .as_ref()
                .and_then(|review| review.body.as_deref())
                .is_some_and(|body| body.starts_with("## Sentinel Review\n"))
            && legacy_finding(&self.body)
    }
}

fn legacy_finding(body: &str) -> bool {
    let mut lines = body.lines();
    let Some((severity, category)) = lines
        .next()
        .and_then(|heading| heading.strip_prefix("### "))
        .and_then(|heading| heading.split_once(" / "))
    else {
        return false;
    };
    matches!(severity, "Critical" | "High" | "Medium" | "Low" | "Info")
        && matches!(
            category,
            "Architecture"
                | "Responsibility"
                | "Duplication"
                | "Readability"
                | "Maintainability"
                | "Complexity"
                | "Consistency"
                | "Correctness"
                | "Security"
                | "Performance"
                | "Testing"
                | "Reliability"
        )
        && lines.next() == Some("")
        && lines
            .next()
            .is_some_and(|title| title.starts_with("    Title: "))
        && lines
            .find(|line| !line.starts_with("        "))
            .is_some_and(|file| file.starts_with("    File: "))
}

// 固定ホストとヘッダーでの非対話API実行
pub(crate) fn gh_api(endpoint: &str, config: &Path) -> Exec {
    Exec::cmd("gh")
        .env("GH_CONFIG_DIR", config.as_os_str())
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "api",
            "--hostname",
            "github.com",
            "--header",
            "Accept: application/vnd.github+json",
            "--header",
            "X-GitHub-Api-Version: 2022-11-28",
            endpoint,
        ])
        .stdin(Redirection::Null)
}

// API応答本文を含まないJSON解析エラー
pub(crate) fn get_json<T: DeserializeOwned>(
    exec: Exec,
    operation: &str,
    limit: usize,
) -> Result<T> {
    let response = capture(exec, operation, API_TIMEOUT, limit)?;
    serde_json::from_slice(&response).map_err(|_| anyhow!("invalid response from {operation}"))
}

// リポジトリ名の安全なAPIパスへの限定
pub(crate) fn valid_repository(repository: &str) -> bool {
    repository.split_once('/').is_some_and(|(owner, repo)| {
        [owner, repo].into_iter().all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    })
}

pub(crate) fn event_review_threads(base: &str, head: &str) -> Result<Vec<ReviewThread>> {
    if env::var_os("GITHUB_SERVER_URL")
        .is_some_and(|server| server != "https://github.com" && server != "https://github.com/")
    {
        return Ok(Vec::new());
    }
    let Some(number) = env::var_os("SENTINEL_PR_NUMBER").filter(|value| !value.is_empty()) else {
        return Ok(Vec::new());
    };
    let number = number
        .to_str()
        .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse::<NonZeroU64>().ok())
        .filter(|number| i32::try_from(number.get()).is_ok())
        .context("SENTINEL_PR_NUMBER must be a positive GraphQL Int")?;
    let repository = env::var("GITHUB_REPOSITORY").unwrap_or_default();
    ensure!(
        valid_repository(&repository),
        "expected a GitHub owner/repo in GITHUB_REPOSITORY"
    );
    ensure!(
        env::var_os("GH_TOKEN").is_some_and(|token| !token.is_empty()),
        "GH_TOKEN is required to look up review threads"
    );

    let config = tempfile::tempdir().context("could not isolate the GitHub CLI configuration")?;
    Ok(review_threads(&repository, number, base, head, config.path())?.unwrap_or_default())
}

pub(crate) fn review_threads(
    repository: &str,
    pr_number: NonZeroU64,
    base: &str,
    head: &str,
    config: &Path,
) -> Result<Option<Vec<ReviewThread>>> {
    let pages = pull_request_pages(
        repository,
        pr_number,
        config,
        &format!("{REVIEW_THREADS_QUERY}{REVIEW_THREAD_FIELDS}"),
        THREAD_LOOKUP,
    )?;
    collect_threads(&pages, base, head)
}

fn pull_request_pages(
    repository: &str,
    pr_number: NonZeroU64,
    config: &Path,
    query: &str,
    operation: &str,
) -> Result<Vec<Value>> {
    let (owner, repo) = repository
        .split_once('/')
        .filter(|_| valid_repository(repository))
        .context("expected a GitHub owner/repo")?;
    let number = i32::try_from(pr_number.get()).context("expected a positive GraphQL Int")?;
    get_json(
        gh_api("graphql", config).args([
            "--paginate",
            "--slurp",
            "-f",
            &format!("query={query}"),
            "-f",
            &format!("owner={owner}"),
            "-f",
            &format!("repo={repo}"),
            "-F",
            &format!("number={number}"),
        ]),
        operation,
        API_LIMIT,
    )
}

// Resolve直前に、列挙済みのスレッドと所属PRを一緒に再取得する
pub(crate) fn current_review_thread(
    config: &Path,
    id: &str,
    base: &str,
    head: &str,
) -> Result<Option<ReviewThread>> {
    let response: Value = get_json(
        gh_api("graphql", config).args([
            "-f",
            &format!("query={REVIEW_THREAD_QUERY}{REVIEW_THREAD_FIELDS}"),
            "-f",
            &format!("id={id}"),
        ]),
        THREAD_LOOKUP,
        API_LIMIT,
    )?;
    let node = graphql_result(&response, "/data/node", INVALID_THREADS)?;
    if node.is_null() {
        return Ok(None);
    }
    ensure!(node["id"].as_str() == Some(id), INVALID_THREADS);
    if !current_pull(&node["pullRequest"], base, head)? {
        return Ok(None);
    }
    let thread = ReviewThread::deserialize(node).map_err(|_| anyhow!(INVALID_THREADS))?;
    Ok(Some(thread))
}

fn collect_threads(pages: &[Value], base: &str, head: &str) -> Result<Option<Vec<ReviewThread>>> {
    ensure!(!pages.is_empty(), INVALID_THREADS);
    let mut threads = Vec::new();
    let mut current = true;
    for page in pages {
        let pull = graphql_result(page, "/data/repository/pullRequest", INVALID_THREADS)?;
        current &= current_pull(pull, base, head)?;
        let nodes = Vec::<ReviewThread>::deserialize(&pull["reviewThreads"]["nodes"])
            .map_err(|_| anyhow!(INVALID_THREADS))?;
        threads.extend(nodes);
    }
    Ok(current.then_some(threads))
}

fn current_pull(pull: &Value, base: &str, head: &str) -> Result<bool> {
    let state = pull["state"].as_str().context(INVALID_THREADS)?;
    ensure!(
        matches!(state, "OPEN" | "CLOSED" | "MERGED"),
        INVALID_THREADS
    );
    let base_oid = pull["baseRefOid"].as_str().context(INVALID_THREADS)?;
    let head_oid = pull["headRefOid"].as_str().context(INVALID_THREADS)?;
    Ok(state == "OPEN" && base_oid == base && head_oid == head)
}

pub(crate) fn sticky_summary(
    repository: &str,
    pr_number: NonZeroU64,
    config: &Path,
) -> Result<StickySummary> {
    let pages = pull_request_pages(
        repository,
        pr_number,
        config,
        STICKY_SUMMARY_QUERY,
        STICKY_SUMMARY_LOOKUP,
    )?;
    collect_sticky_summary(&pages)
}

fn collect_sticky_summary(pages: &[Value]) -> Result<StickySummary> {
    let mut pull_id = None;
    let mut existing = None;
    let mut cursors = HashSet::new();
    for (index, page) in pages.iter().enumerate() {
        let pull = graphql_result(page, "/data/repository/pullRequest", INVALID_STICKY_SUMMARY)?;
        let id = nonempty_string(&pull["id"]).context(INVALID_STICKY_SUMMARY)?;
        ensure!(*pull_id.get_or_insert(id) == id, INVALID_STICKY_SUMMARY);

        let comments = &pull["comments"];
        let page_info = &comments["pageInfo"];
        let more = index + 1 < pages.len();
        let valid_cursor = match page_info.get("endCursor") {
            Some(Value::Null) => !more,
            Some(cursor) => nonempty_string(cursor).is_some_and(|cursor| cursors.insert(cursor)),
            None => false,
        };
        ensure!(
            page_info["hasNextPage"].as_bool() == Some(more) && valid_cursor,
            INVALID_STICKY_SUMMARY
        );

        let nodes = Vec::<IssueComment>::deserialize(&comments["nodes"])
            .map_err(|_| anyhow!(INVALID_STICKY_SUMMARY))?;
        for comment in nodes {
            ensure!(
                !comment.id.trim().is_empty()
                    && comment.author.as_ref().is_none_or(|author| {
                        author.kind.as_ref().is_some_and(|kind| !kind.is_empty())
                            && author.login.as_ref().is_some_and(|login| !login.is_empty())
                    }),
                INVALID_STICKY_SUMMARY
            );
            if existing.is_none()
                && comment.body.lines().next() == Some(STICKY_SUMMARY_MARKER)
                && (comment.viewer_did_author
                    || comment
                        .author
                        .as_ref()
                        .is_some_and(CommentAuthor::is_actions_bot))
            {
                existing = Some(comment);
            }
        }
    }
    Ok(StickySummary {
        pull_id: pull_id.context(INVALID_STICKY_SUMMARY)?.to_owned(),
        existing,
    })
}

fn nonempty_string(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.trim().is_empty())
}

impl StickySummary {
    pub(crate) fn needs_write(&self, body: &str) -> bool {
        self.existing
            .as_ref()
            .is_none_or(|comment| comment.body != body)
    }

    pub(crate) fn write(&self, config: &Path, body: &str) -> Result<()> {
        ensure!(
            body.len() <= COMMENT_BODY_LIMIT,
            "a review comment exceeds 60 KiB"
        );
        if let Some(comment) = &self.existing {
            let response = graphql_mutation(
                config,
                "GitHub sticky summary update",
                UPDATE_ISSUE_COMMENT,
                json!({"id": comment.id, "body": body}),
            )?;
            let invalid = "invalid response from GitHub sticky summary update";
            let updated =
                graphql_result(&response, "/data/updateIssueComment/issueComment", invalid)?;
            ensure!(updated["id"].as_str() == Some(comment.id.as_str()), invalid);
        } else {
            let response = graphql_mutation(
                config,
                "GitHub sticky summary creation",
                ADD_COMMENT,
                json!({"subjectId": self.pull_id, "body": body}),
            )?;
            let invalid = "invalid response from GitHub sticky summary creation";
            let created = graphql_result(&response, "/data/addComment", invalid)?;
            ensure!(
                created["subject"]["id"].as_str() == Some(self.pull_id.as_str())
                    && nonempty_string(&created["commentEdge"]["node"]["id"]).is_some(),
                invalid
            );
        }
        Ok(())
    }
}

pub(crate) fn update_comment(config: &Path, comment_id: &str, body: &str) -> Result<()> {
    ensure!(!comment_id.is_empty(), "missing GitHub review comment ID");
    ensure!(
        body.len() <= COMMENT_BODY_LIMIT,
        "a review comment exceeds 60 KiB"
    );
    let response = graphql_mutation(
        config,
        "GitHub review comment update",
        UPDATE_COMMENT,
        json!({"pullRequestReviewCommentId": comment_id, "body": body}),
    )?;
    let invalid = "invalid response from GitHub review comment update";
    let comment = graphql_result(
        &response,
        "/data/updatePullRequestReviewComment/pullRequestReviewComment",
        invalid,
    )?;
    ensure!(comment["id"].as_str() == Some(comment_id), invalid);
    Ok(())
}

// viewerCanResolveは更新可能なトークンでもfalseになるため、権限はAPIの結果に従う
pub(crate) fn resolve_thread(config: &Path, id: &str) -> Result<()> {
    ensure!(!id.is_empty(), "missing GitHub review thread ID");
    let response = graphql_mutation(
        config,
        "GitHub review thread resolution",
        RESOLVE_THREAD,
        json!({"threadId": id}),
    )?;
    let invalid = "invalid response from GitHub review thread resolution";
    let thread = graphql_result(&response, "/data/resolveReviewThread/thread", invalid)?;
    ensure!(
        thread["id"].as_str() == Some(id) && thread["isResolved"].as_bool() == Some(true),
        invalid
    );
    Ok(())
}

fn graphql_mutation(config: &Path, operation: &str, query: &str, input: Value) -> Result<Value> {
    let payload = serde_json::to_vec(&json!({"query": query, "variables": {"input": input}}))
        .map_err(|_| anyhow!("could not encode {operation}"))?;
    get_json(
        gh_api("graphql", config)
            .args([
                "--method",
                "POST",
                "--header",
                "Content-Type: application/json",
                "--input",
                "-",
            ])
            .stdin(payload),
        operation,
        API_LIMIT,
    )
}

fn graphql_result<'a>(response: &'a Value, path: &str, invalid: &'static str) -> Result<&'a Value> {
    ensure!(response.get("errors").is_none(), invalid);
    response.pointer(path).context(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEGACY_BODY: &str = concat!(
        "### Medium / Correctness\n\n",
        "    Title: The first line can panic\n",
        "    File: src/example.rs\n",
        "    Line: 2\n",
        "    Description: An empty list reaches this index.\n",
        "    Evidence: values[0]\n",
        "    Suggestion: Check the list first.\n",
    );

    fn page(state: &str, base: &str, head: &str, nodes: Vec<Value>) -> Value {
        json!({"data": {"repository": {"pullRequest": {
            "state": state,
            "baseRefOid": base,
            "headRefOid": head,
            "reviewThreads": {"nodes": nodes},
        }}}})
    }

    fn thread() -> Value {
        json!({
            "id": "PRRT_example",
            "path": "src/example.rs",
            "isResolved": false,
            "isOutdated": false,
            "subjectType": "LINE",
            "line": 2,
            "startLine": 2,
            "diffSide": "RIGHT",
            "startDiffSide": null,
            "comments": {
                "totalCount": 1,
                "nodes": [{
                    "id": "PRRC_example",
                    "body": format!("{SENTINEL_COMMENT_MARKER}\n\nA comment"),
                    "author": {"__typename": "Bot", "login": "github-actions"},
                    "viewerDidAuthor": false,
                    "pullRequestReview": {"body": "## Sentinel Review\n"},
                }],
            },
        })
    }

    fn parse_thread(value: &Value) -> ReviewThread {
        ReviewThread::deserialize(value).unwrap()
    }

    #[test]
    fn overlaps_single_and_multiline_right_ranges() {
        let line = |value| NonZeroU64::new(value).unwrap();
        let mut data = thread();
        for start in [json!(2), Value::Null] {
            data["startLine"] = start;
            let thread = parse_thread(&data);
            assert_eq!(thread.right_range(), Some((line(2), line(2))));
            assert!(thread.overlaps("src/example.rs", (line(1), line(3))));
            assert!(!thread.overlaps("src/example.rs", (line(3), line(4))));
            assert!(!thread.overlaps("src/Example.rs", (line(1), line(3))));
        }

        data["startLine"] = json!(1);
        data["line"] = json!(3);
        data["startDiffSide"] = json!("RIGHT");
        let thread = parse_thread(&data);
        assert_eq!(thread.right_range(), Some((line(1), line(3))));
        for value in 1..=3 {
            assert!(thread.overlaps("src/example.rs", (line(value), line(value))));
        }
        assert!(thread.overlaps("src/example.rs", (line(3), line(4))));
        assert!(!thread.overlaps("src/example.rs", (line(4), line(5))));
    }

    #[test]
    fn excludes_outdated_file_left_mixed_and_invalid_ranges() {
        for (field, value) in [
            ("isOutdated", json!(true)),
            ("subjectType", json!("FILE")),
            ("diffSide", json!("LEFT")),
            ("startDiffSide", json!("LEFT")),
            ("diffSide", Value::Null),
            ("line", Value::Null),
            ("line", json!(0)),
            ("startLine", json!(0)),
            ("startLine", json!(-1)),
            ("startLine", json!(1)),
            ("startLine", json!(3)),
        ] {
            let mut data = thread();
            data[field] = value;
            assert!(parse_thread(&data).right_range().is_none(), "{field}");
        }
    }

    #[test]
    fn requires_attested_ownership_and_marker_or_legacy_shape() {
        let mut data = thread();
        assert!(parse_thread(&data).editable());

        data["comments"]["nodes"][0]["author"]["__typename"] = json!("User");
        assert!(!parse_thread(&data).editable());
        data["comments"]["nodes"][0]["viewerDidAuthor"] = json!(true);
        assert!(parse_thread(&data).editable());

        data["comments"]["nodes"][0]["body"] = json!(LEGACY_BODY);
        assert!(!parse_thread(&data).editable());
        data["comments"]["nodes"][0]["author"]["__typename"] = json!("Bot");
        data["comments"]["nodes"][0]["viewerDidAuthor"] = json!(false);
        assert!(parse_thread(&data).editable());

        for (key, value) in [
            ("author", Value::Null),
            ("author", json!({"__typename": "Bot", "login": "other"})),
            ("pullRequestReview", Value::Null),
            (
                "pullRequestReview",
                json!({"body": "## Sentinel Review elsewhere\n"}),
            ),
            (
                "body",
                json!("### Medium / Correctness\n\n    Title: No file field"),
            ),
            ("body", json!("Unmarked Actions comment")),
        ] {
            let mut unowned = data.clone();
            unowned["comments"]["nodes"][0][key] = value;
            assert!(!parse_thread(&unowned).editable(), "{key}");
        }
    }

    #[test]
    fn marker_does_not_grant_ownership_to_an_unrelated_bot() {
        let mut data = thread();
        data["comments"]["nodes"][0]["author"]["login"] = json!("unrelated-bot");
        assert!(!parse_thread(&data).editable());
        data["isOutdated"] = json!(true);
        assert!(!parse_thread(&data).resolve_eligible());

        let mut data = thread();
        data["isOutdated"] = json!(true);
        data["comments"]["nodes"][0]["body"] = json!(format!(
            "Example output:\n```\n{SENTINEL_COMMENT_MARKER}\n```"
        ));
        assert!(!parse_thread(&data).resolve_eligible());
    }

    fn sticky_page(nodes: Vec<Value>, has_next_page: bool, end_cursor: Option<&str>) -> Value {
        json!({"data": {"repository": {"pullRequest": {
            "id": "PR_example",
            "comments": {"nodes": nodes, "pageInfo": {
                "hasNextPage": has_next_page,
                "endCursor": end_cursor,
            }},
        }}}})
    }

    fn issue_comment(id: &str, body: &str, kind: &str, login: &str, viewer: bool) -> Value {
        json!({
            "id": id,
            "body": body,
            "author": {"__typename": kind, "login": login},
            "viewerDidAuthor": viewer,
        })
    }

    #[test]
    fn sticky_summary_reuses_first_owned_exact_marker_across_pages() {
        let body = format!("{STICKY_SUMMARY_MARKER}\n\n## Sentinel Review\n");
        let empty = sticky_page(Vec::new(), false, None);
        assert!(collect_sticky_summary(&[empty]).unwrap().needs_write(&body));

        let quoted = format!("Example:\n{body}");
        let suffix = format!("{STICKY_SUMMARY_MARKER} extra");
        let first = sticky_page(
            vec![
                issue_comment("old", "## Sentinel Review\n", "Bot", "github-actions", true),
                issue_comment(
                    "inline",
                    SENTINEL_COMMENT_MARKER,
                    "Bot",
                    "github-actions",
                    true,
                ),
                issue_comment("quoted", &quoted, "Bot", "github-actions", false),
                issue_comment("suffix", &suffix, "Bot", "github-actions", false),
                issue_comment("foreign-bot", &body, "Bot", "unrelated-bot", false),
                issue_comment("spoof", &body, "User", "github-actions", false),
            ],
            true,
            Some("first"),
        );
        for (kind, login, viewer) in [
            ("Bot", "github-actions", false),
            ("Bot", "github-actions[bot]", false),
            ("User", "reviewer", true),
        ] {
            let last = sticky_page(
                vec![
                    issue_comment("owned", &body, kind, login, viewer),
                    issue_comment("duplicate", &body, "Bot", "github-actions", false),
                ],
                false,
                Some("last"),
            );
            let summary = collect_sticky_summary(&[first.clone(), last]).unwrap();
            assert_eq!(summary.existing.as_ref().unwrap().id, "owned");
            assert!(!summary.needs_write(&body));
            assert!(summary.needs_write(&format!("{body}\nNew overview")));
        }
    }

    #[test]
    fn sticky_summary_fails_closed_on_incomplete_or_invalid_pages() {
        let first = sticky_page(Vec::new(), true, Some("first"));
        assert!(collect_sticky_summary(&[]).is_err());
        assert!(collect_sticky_summary(std::slice::from_ref(&first)).is_err());

        let last = sticky_page(
            vec![issue_comment(
                "foreign", "Comment", "User", "reviewer", false,
            )],
            false,
            Some("last"),
        );
        let mut partial = last.clone();
        partial["errors"] = json!([{"message": "private-marker"}]);
        let error = collect_sticky_summary(&[first.clone(), partial])
            .err()
            .unwrap();
        assert_eq!(error.to_string(), INVALID_STICKY_SUMMARY);
        for (field, value) in [
            ("/id", json!("other-pr")),
            ("/id", json!("")),
            ("/comments/pageInfo/endCursor", json!("first")),
            ("/comments/nodes/0/id", json!("")),
            ("/comments/nodes/0/author", json!({})),
            ("/comments/nodes/0/viewerDidAuthor", Value::Null),
        ] {
            let mut invalid = last.clone();
            *invalid["data"]["repository"]["pullRequest"]
                .pointer_mut(field)
                .unwrap() = value;
            assert!(
                collect_sticky_summary(&[first.clone(), invalid]).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn protects_replies_while_allowing_resolution_of_outdated_threads() {
        let mut data = thread();
        data["comments"]["totalCount"] = json!(2);
        let thread = parse_thread(&data);
        assert_eq!(thread.root().unwrap().id, "PRRC_example");
        assert!(!thread.editable());
        assert!(!thread.resolve_eligible());

        data["isOutdated"] = json!(true);
        data["line"] = Value::Null;
        assert!(parse_thread(&data).resolve_eligible());

        for (field, value) in [("isResolved", json!(true)), ("subjectType", json!("FILE"))] {
            let mut excluded = data.clone();
            excluded[field] = value;
            assert!(!parse_thread(&excluded).resolve_eligible());
        }
        data["comments"]["nodes"][0]["author"] = Value::Null;
        assert!(!parse_thread(&data).resolve_eligible());
        data["comments"]["nodes"] = json!([null]);
        assert!(parse_thread(&data).root().is_none());
    }

    #[test]
    fn requires_open_pull_request_and_matching_shas_on_every_page() {
        let first = page("OPEN", "base", "head", vec![thread()]);
        let mut next_thread = thread();
        next_thread["id"] = json!("PRRT_next");
        let next = page("OPEN", "base", "head", vec![next_thread]);
        let threads = collect_threads(&[first.clone(), next], "base", "head")
            .unwrap()
            .unwrap();
        assert_eq!(threads[0].id, "PRRT_example");
        assert_eq!(threads[1].id, "PRRT_next");

        for (state, base, head) in [
            ("OPEN", "changed", "head"),
            ("OPEN", "base", "changed"),
            ("CLOSED", "base", "head"),
            ("MERGED", "base", "head"),
        ] {
            let stale = page(state, base, head, Vec::new());
            assert!(
                collect_threads(&[first.clone(), stale.clone()], "base", "head")
                    .unwrap()
                    .is_none()
            );
            assert!(
                collect_threads(&[stale, first.clone()], "base", "head")
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn rejects_invalid_threads_and_graphql_errors_without_echoing_response_data() {
        let mut bad = thread();
        bad["comments"]["nodes"][0]["body"] = json!({"private-marker": "invalid type"});
        let mut partial = page("OPEN", "base", "head", vec![thread()]);
        partial["errors"] = json!([{"message": "private-marker"}]);
        for invalid in [partial, page("OPEN", "base", "head", vec![bad])] {
            let error = collect_threads(&[invalid], "base", "head").err().unwrap();
            assert_eq!(format!("{error:#}"), INVALID_THREADS);
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_malformed_json_without_echoing_response_or_stderr() {
        let exec = Exec::cmd("/bin/sh").args([
            "-c",
            "printf '%s' '{private-marker'; printf '%s' 'token-marker' >&2",
        ]);
        let error = get_json::<Vec<Value>>(exec, THREAD_LOOKUP, API_LIMIT).unwrap_err();
        assert_eq!(format!("{error:#}"), INVALID_THREADS);
    }
}
