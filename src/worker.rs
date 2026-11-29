use std::{
    collections::HashMap,
    num::NonZeroUsize,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    thread,
};

use anyhow::{Context, Result, anyhow, ensure};

use crate::review::Review;

// 成果物の上限に余裕を持たせるモデル応答の合計バイト上限
const RESPONSE_LIMIT: usize = 1024 * 1024;

// 空差分の省略と分割できない差分の一括レビュー
pub(crate) fn review_patch(
    patch: &str,
    concurrency: NonZeroUsize,
    run: impl Fn(&str) -> Result<String> + Sync,
) -> Result<Review> {
    if patch.is_empty() {
        return Ok(Review::default());
    }
    if concurrency.get() > 1
        && let Some(scopes) = group_patch(patch)
        && scopes.len() > 1
    {
        return review_scopes(&scopes, concurrency.get(), run);
    }
    Review::parse(&run(patch)?)
}

// ファイルセクションの出現順による最上位ディレクトリ別の集約
fn group_patch(patch: &str) -> Option<Vec<String>> {
    let mut scopes = Vec::<String>::new();
    let mut indices = HashMap::new();
    let mut index = None;
    for line in patch.split_inclusive('\n') {
        if let Some(header) = line.strip_prefix("diff --git ") {
            let path = file_path(header.strip_suffix('\n').unwrap_or(header))?;
            let dir = path.split_once('/').map(|(dir, _)| dir);
            index = Some(*indices.entry(dir).or_insert_with(|| {
                let index = scopes.len();
                scopes.push(String::new());
                index
            }));
        } else if line.starts_with("diff ") {
            return None;
        }
        scopes[index?].push_str(line);
    }
    Some(scopes)
}

// リネームなしの対称ヘッダーのパス照合
fn file_path(header: &str) -> Option<&str> {
    let (left, right) = header.split_at_checked(header.len() / 2)?;
    let right = right.strip_prefix(' ')?;
    let (path, other) = if left.starts_with('"') {
        (
            left.strip_prefix("\"a/")?.strip_suffix('"')?,
            right.strip_prefix("\"b/")?.strip_suffix('"')?,
        )
    } else {
        (left.strip_prefix("a/")?, right.strip_prefix("b/")?)
    };
    (!path.is_empty() && path == other).then_some(path)
}

// 固定数のワーカーでのレビューとスコープ順の結合
fn review_scopes(
    scopes: &[String],
    cap: usize,
    run: impl Fn(&str) -> Result<String> + Sync,
) -> Result<Review> {
    let next = AtomicUsize::new(0);
    let remaining = Mutex::new(RESPONSE_LIMIT);
    // 異常時の未処理スコープの割り当て停止
    let stop = |_: &anyhow::Error| {
        next.fetch_max(scopes.len(), Relaxed);
    };

    // 次の未処理スコープの取得と合計応答バイト数の予約
    let work = || {
        let mut reports = Vec::new();
        loop {
            let index = next.fetch_add(1, Relaxed);
            let Some(patch) = scopes.get(index) else {
                return Ok::<_, anyhow::Error>(reports);
            };
            let response = run(patch)?;
            {
                let mut left = remaining.lock().unwrap();
                ensure!(
                    response.len() <= *left,
                    "OpenCode review responses exceed 1 MiB in total"
                );
                *left -= response.len();
            }
            reports.push((index, Review::parse(&response)?));
        }
    };

    // 全ワーカーの成功確認後のみレビュー結果を返却
    let mut reports = thread::scope(|scope| {
        let workers = (0..scopes.len().min(cap))
            .map(|_| thread::Builder::new().spawn_scoped(scope, || work().inspect_err(stop)))
            .collect::<std::io::Result<Vec<_>>>()
            .context("could not start an OpenCode review worker")
            .inspect_err(stop)?;
        let mut reports = Vec::new();
        for worker in workers {
            reports.extend(
                worker
                    .join()
                    .map_err(|_| anyhow!("OpenCode review worker panicked"))
                    .inspect_err(stop)??,
            );
        }
        Ok::<_, anyhow::Error>(reports)
    })?;
    reports.sort_unstable_by_key(|(index, _)| *index);
    Ok(Review {
        findings: reports
            .into_iter()
            .flat_map(|(_, report)| report.findings)
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{atomic::Ordering::SeqCst, mpsc},
        time::Duration,
    };

    use serde_json::json;

    use super::*;

    // 三つの独立スコープと空の応答
    const PATCH: &str = concat!(
        "diff --git a/first/file b/first/file\n",
        "diff --git a/second/file b/second/file\n",
        "diff --git a/third/file b/third/file\n",
    );
    const EMPTY_REVIEW: &str = r#"{"findings":[]}"#;

    // 空白、C形式の引用、ルート直下、型変更を含む全セクションの集約確認
    #[test]
    fn keeps_all_file_sections_in_their_top_level_scope() {
        let space = concat!(
            "diff --git a/dir b/old b/dir b/old\n",
            "@@ -1,2 +1,2 @@\n",
            " diff --git a/context b/context\n",
            "-diff --git a/deleted b/deleted\n",
            "+diff --git a/added b/added\n",
        );
        let quote = "diff --git \"a/dir b/\\346\\227\\245\" \"b/dir b/\\346\\227\\245\"\n";
        let jp_first = "diff --git \"a/\\346\\227\\245\\346\\234\\254/x\" \"b/\\346\\227\\245\\346\\234\\254/x\"\n";
        let jp_second = "diff --git \"a/\\346\\227\\245\\346\\234\\254/y\" \"b/\\346\\227\\245\\346\\234\\254/y\"\n";
        let root_first = "diff --git a/README.md b/README.md\n";
        let root_second = "diff --git \"a/root\\tfile\" \"b/root\\tfile\"\n";
        let old = "diff --git a/types/link b/types/link\ndeleted file mode 100644\n";
        let new = "diff --git a/types/link b/types/link\nnew file mode 120000\n";
        let patch = [
            space,
            root_first,
            jp_first,
            old,
            new,
            quote,
            jp_second,
            root_second,
        ]
        .concat();
        assert_eq!(
            group_patch(&patch).unwrap(),
            [
                [space, quote].concat(),
                [root_first, root_second].concat(),
                [jp_first, jp_second].concat(),
                [old, new].concat(),
            ]
        );
    }

    // 不明なプリアンブル、区切り、ファイルパスでの分割拒否
    #[test]
    fn declines_unrecognized_headers() {
        for extra in [
            "diff --cc b/y\n",
            "diff --git a/b/y b/b/z\n",
            "diff --git a/界界\n",
        ] {
            assert!(group_patch(&format!("{PATCH}{extra}")).is_none());
        }
        assert!(group_patch(&format!("prefix\n{PATCH}")).is_none());
    }

    // 空差分の省略と未対応形式での全差分レビュー確認
    #[test]
    fn preserves_empty_and_single_session_behavior() {
        let two = NonZeroUsize::new(2).unwrap();
        assert!(
            review_patch("", two, |_| unreachable!())
                .unwrap()
                .findings
                .is_empty()
        );
        for (patch, cap) in [
            (PATCH, NonZeroUsize::MIN),
            ("diff --git a/root b/root\n", two),
            (
                concat!(
                    "diff --git a/a/x b/a/x\n",
                    "diff --git a/b/y b/b/y\n",
                    "diff --git a/b/z b/c/z\n",
                ),
                two,
            ),
        ] {
            let calls = AtomicUsize::new(0);
            review_patch(patch, cap, |scope| {
                assert_eq!(scope, patch);
                calls.fetch_add(1, Relaxed);
                Ok(EMPTY_REVIEW.to_owned())
            })
            .unwrap();
            assert_eq!(calls.load(Relaxed), 1);
        }
    }

    // ワーカー別の処理順と異なる全スコープの結果順と並行上限の確認
    #[test]
    fn runs_scopes_within_cap_and_merges_in_patch_order() {
        let (second_started, wait_second) = mpsc::channel();
        let (third_started, wait_third) = mpsc::channel();
        let wait_second = Mutex::new(wait_second);
        let wait_third = Mutex::new(wait_third);
        let wait = Duration::from_secs(5);
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);

        let review = review_patch(PATCH, NonZeroUsize::new(2).unwrap(), |scope| {
            let file = scope.split_ascii_whitespace().nth(2).unwrap();
            peak.fetch_max(active.fetch_add(1, SeqCst) + 1, SeqCst);
            // 第一と第三を同じワーカーに割り当てる完了待ち
            match file {
                "a/first/file" => wait_second.lock().unwrap().recv_timeout(wait)?,
                "a/second/file" => {
                    second_started.send(())?;
                    wait_third.lock().unwrap().recv_timeout(wait)?;
                }
                "a/third/file" => third_started.send(())?,
                _ => unreachable!(),
            }
            let response = json!({"findings": [{
                "category": "testing", "severity": "low", "file": &file[2..],
                "title": "Title", "description": "Description", "evidence": "Evidence",
                "suggestion": "Suggestion"
            }]})
            .to_string();
            active.fetch_sub(1, SeqCst);
            Ok(response)
        })
        .unwrap();

        assert_eq!(peak.load(SeqCst), 2);
        let files: Vec<_> = review
            .findings
            .iter()
            .map(|finding| finding.file.as_str())
            .collect();
        assert_eq!(files, ["first/file", "second/file", "third/file"]);
    }

    // スコープ個別ではなく全応答合計での上限超過の拒否
    #[test]
    fn bounds_combined_response_bytes() {
        let response = format!("{EMPTY_REVIEW}{}", " ".repeat(RESPONSE_LIMIT / 2));
        let error = review_patch(PATCH, NonZeroUsize::new(2).unwrap(), |_| {
            Ok(response.clone())
        })
        .err()
        .unwrap();
        assert!(error.to_string().contains("1 MiB"));
    }
}
