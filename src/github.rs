use std::{env, path::Path, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use serde::de::DeserializeOwned;
use serde_json::Value;
use subprocess::{Exec, Redirection};

use crate::{process::capture, review::ResolvedComment};

pub(crate) const API_LIMIT: usize = 1024 * 1024;
pub(crate) const API_TIMEOUT: Duration = Duration::from_secs(30);
const HISTORY_LIMIT: usize = 16 * 1024;
const COMMENT_LIMIT: usize = 4 * 1024;
const HISTORY_LOOKUP: &str = "GitHub resolved review thread lookup";
const INVALID_HISTORY: &str = "invalid response from GitHub resolved review thread lookup";

// shortcut: 先頭コメントのみ（パスと本文で1件4 KiB、合計16 KiB）、長文や返信が必要な場合の関連スレッドIDによる追加取得
const REVIEW_THREADS_QUERY: &str = r#"
query($owner: String!, $repo: String!, $number: Int!, $endCursor: String) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      baseRefOid
      headRefOid
      reviewThreads(first: 100, after: $endCursor) {
        nodes {
          isResolved
          subjectType
          path
          comments(first: 1) { nodes { body } }
        }
        pageInfo { hasNextPage endCursor }
      }
    }
  }
}
"#;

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

// GitHub.comの同一PRにある解決済み指摘の取得
pub(crate) fn resolved_comments(base: &str, head: &str) -> Result<Vec<ResolvedComment>> {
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
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|number| *number > 0)
        .context("SENTINEL_PR_NUMBER must be a positive GraphQL Int")?;
    let repository = env::var("GITHUB_REPOSITORY").unwrap_or_default();
    let (owner, repo) = repository
        .split_once('/')
        .filter(|_| valid_repository(&repository))
        .context("expected a GitHub owner/repo in GITHUB_REPOSITORY")?;
    ensure!(
        env::var_os("GH_TOKEN").is_some_and(|token| !token.is_empty()),
        "GH_TOKEN is required to look up resolved review threads"
    );

    let config = tempfile::tempdir().context("could not isolate the GitHub CLI configuration")?;
    let pages: Vec<Value> = get_json(
        gh_api("graphql", config.path()).args([
            "--paginate",
            "--slurp",
            "-f",
            &format!("query={REVIEW_THREADS_QUERY}"),
            "-f",
            &format!("owner={owner}"),
            "-f",
            &format!("repo={repo}"),
            "-F",
            &format!("number={number}"),
        ]),
        HISTORY_LOOKUP,
        API_LIMIT,
    )?;
    collect_resolved(&pages, base, head)
}

// 取得結果の末尾からの本文とパスの上限付き抽出
fn collect_resolved(pages: &[Value], base: &str, head: &str) -> Result<Vec<ResolvedComment>> {
    ensure!(!pages.is_empty(), INVALID_HISTORY);
    let mut comments = Vec::new();
    let mut remaining = HISTORY_LIMIT;
    for page in pages.iter().rev() {
        ensure!(page.get("errors").is_none(), INVALID_HISTORY);
        let pull = page
            .pointer("/data/repository/pullRequest")
            .context(INVALID_HISTORY)?;
        let base_oid = pull["baseRefOid"].as_str().context(INVALID_HISTORY)?;
        let head_oid = pull["headRefOid"].as_str().context(INVALID_HISTORY)?;
        if base_oid != base || head_oid != head {
            return Ok(Vec::new());
        }
        let threads = pull["reviewThreads"]["nodes"]
            .as_array()
            .context(INVALID_HISTORY)?;
        for thread in threads.iter().rev() {
            if !thread["isResolved"].as_bool().context(INVALID_HISTORY)?
                || thread["subjectType"].as_str().context(INVALID_HISTORY)? != "LINE"
            {
                continue;
            }
            let path = thread["path"].as_str().context(INVALID_HISTORY)?;
            let nodes = thread["comments"]["nodes"]
                .as_array()
                .context(INVALID_HISTORY)?;
            let Some(first) = nodes.first() else {
                continue;
            };
            let body = first["body"].as_str().context(INVALID_HISTORY)?;
            let size = path.len() + body.len();
            if !path.is_empty() && !body.is_empty() && size <= remaining.min(COMMENT_LIMIT) {
                comments.push(ResolvedComment {
                    path: path.to_owned(),
                    body: body.to_owned(),
                });
                remaining -= size;
            }
        }
    }
    Ok(comments)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    // レビュースレッドのページのテストデータ
    fn page(base: &str, head: &str, nodes: Vec<Value>) -> Value {
        json!({"data": {"repository": {"pullRequest": {
            "baseRefOid": base,
            "headRefOid": head,
            "reviewThreads": {"nodes": nodes},
        }}}})
    }

    // 行スレッドのテストデータ
    fn thread(path: &str, resolved: bool, body: &str) -> Value {
        json!({
            "path": path,
            "isResolved": resolved,
            "subjectType": "LINE",
            "comments": {"nodes": [{"body": body}]},
        })
    }

    // 複数ページからの解決済み行コメントの抽出確認
    #[test]
    fn keeps_only_resolved_line_threads_across_pages() {
        let mut outdated = thread("src/old.rs", true, "Original comment");
        outdated["isOutdated"] = json!(true);
        outdated["comments"]["nodes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"body": "Reply"}));
        let mut file = thread("src/file.rs", true, "Whole file comment");
        file["subjectType"] = json!("FILE");
        let pages = [
            page(
                "base",
                "head",
                vec![outdated, thread("src/open.rs", false, "Open")],
            ),
            page(
                "base",
                "head",
                vec![
                    thread("src/reopened.rs", false, "Reopened"),
                    file,
                    thread("src/new.rs", true, "Newest comment"),
                ],
            ),
        ];
        let comments = collect_resolved(&pages, "base", "head").unwrap();
        let data: Vec<_> = comments
            .iter()
            .map(|comment| (comment.path.as_str(), comment.body.as_str()))
            .collect();
        assert_eq!(
            data,
            [
                ("src/new.rs", "Newest comment"),
                ("src/old.rs", "Original comment")
            ]
        );
    }

    // レビュー対象と異なるコミットの履歴の除外確認
    #[test]
    fn discards_history_if_either_commit_differs_on_a_page() {
        let nodes = vec![thread("src/file.rs", true, "Comment")];
        for (base, head) in [("other", "head"), ("base", "other")] {
            let pages = [
                page(base, head, nodes.clone()),
                page("base", "head", nodes.clone()),
            ];
            assert!(collect_resolved(&pages, "base", "head").unwrap().is_empty());
        }
    }

    // 個別上限と合計上限による長文の除外確認
    #[test]
    fn keeps_only_full_comments_that_fit_the_byte_limits() {
        let path = "a\nrs";
        let body = "界".repeat((COMMENT_LIMIT - path.len()) / "界".len());
        let shorter = body.strip_suffix('界').unwrap();
        let mut threads = vec![thread(path, true, shorter)];
        threads.extend(vec![thread(path, true, &body); 4]);
        threads.extend([
            thread("x", true, "ab"),
            thread(path, true, &format!("{body}x")),
            thread("", true, "Missing path"),
            thread("x", true, ""),
        ]);
        let pages = [page("base", "head", threads)];
        let comments = collect_resolved(&pages, "base", "head").unwrap();
        let total: usize = comments.iter().map(|c| c.path.len() + c.body.len()).sum();
        assert_eq!(total, HISTORY_LIMIT);
        assert_eq!(
            comments
                .iter()
                .map(|c| (c.path.as_str(), c.body.as_str()))
                .collect::<Vec<_>>(),
            [
                ("x", "ab"),
                (path, &body),
                (path, &body),
                (path, &body),
                (path, shorter),
            ]
        );
    }

    // 不正な履歴の拒否と応答本文の非表示確認
    #[test]
    fn rejects_invalid_history_without_echoing_response_data() {
        let mut bad_body = thread("src/file.rs", true, "Comment");
        bad_body["comments"]["nodes"][0]["body"] = json!({"private-marker": "invalid type"});
        let mut bad_path = thread("src/file.rs", true, "Comment");
        bad_path["path"] = json!({"private-marker": "invalid type"});
        for invalid in [
            json!({"errors": [{"message": "private-marker"}]}),
            page("base", "head", vec![bad_body]),
            page("base", "head", vec![bad_path]),
        ] {
            let error = collect_resolved(&[invalid], "base", "head").err().unwrap();
            assert_eq!(format!("{error:#}"), INVALID_HISTORY);
        }
    }

    // 不正なJSONと標準エラーの非表示確認
    #[cfg(unix)]
    #[test]
    fn rejects_malformed_json_without_echoing_response_or_stderr() {
        let exec = Exec::cmd("/bin/sh").args([
            "-c",
            "printf '%s' '{private-marker'; printf '%s' 'token-marker' >&2",
        ]);
        let error = get_json::<Vec<Value>>(exec, HISTORY_LOOKUP, API_LIMIT).unwrap_err();
        assert_eq!(format!("{error:#}"), INVALID_HISTORY);
    }
}
