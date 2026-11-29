use std::{
    io::ErrorKind,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use subprocess::{Exec, Redirection};

// 時間とサイズを制限した子プロセスの標準出力取得
pub(crate) fn capture(
    exec: Exec,
    operation: &str,
    timeout: Duration,
    limit: usize,
) -> Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let mut job = exec
        .stdout(Redirection::Pipe)
        // 認証情報などを含み得る標準エラーの破棄
        .stderr(Redirection::Null)
        .start()
        .map_err(|err| anyhow!("could not start {operation} ({:?})", err.kind()))?;

    // 同じ期限内での出力読み取りと子プロセス終了待ち
    let result = (|| {
        let (stdout, _) = job
            .communicate()
            .and_then(|comm| comm.limit_time(remaining()).limit_size(limit).read())
            .map_err(|error| match error.kind() {
                ErrorKind::TimedOut => anyhow!("{operation} timed out"),
                _ => anyhow!("could not communicate with {operation}"),
            })?;
        ensure!(
            stdout.len() < limit,
            "{operation} stdout reached the {limit} byte limit"
        );
        let time_left = remaining();
        ensure!(!time_left.is_zero(), "{operation} timed out");
        let status = job
            .wait_timeout(time_left)
            .map_err(|_| anyhow!("could not wait for {operation}"))?
            .with_context(|| format!("{operation} timed out"))?;
        ensure!(status.success(), "{operation} failed ({status})");
        Ok(stdout)
    })();
    // 異常時の子プロセス停止と回収
    if result.is_err() {
        let _ = job.kill();
        let _ = job.wait();
    }
    result
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // 読み取りとプロセス終了待ちに対する期限の確認
    #[test]
    fn deadline_bounds_reading_and_waiting_for_exit() {
        for script in ["exec /bin/sleep 10", "exec 1>&-; exec /bin/sleep 10"] {
            let start = Instant::now();
            let error = capture(
                Exec::cmd("/bin/sh")
                    .args(["-c", script])
                    .stdin(Redirection::Null),
                "test process",
                Duration::from_millis(100),
                1024,
            )
            .unwrap_err();
            assert!(error.to_string().contains("test process timed out"));
            assert!(start.elapsed() < Duration::from_secs(5));
        }
    }

    // 上限で切り捨てられた出力の拒否と非表示の確認
    #[test]
    fn output_cap_rejects_a_truncated_prefix_without_echoing_it() {
        let error = capture(
            Exec::cmd("/bin/sh")
                .args(["-c", "while :; do printf '%s' private-marker; done"])
                .stdin(Redirection::Null),
            "test process",
            Duration::from_secs(5),
            1024,
        )
        .unwrap_err();
        assert!(error.to_string().contains("limit"));
        assert!(!format!("{error:?}").contains("private-marker"));
    }
}
