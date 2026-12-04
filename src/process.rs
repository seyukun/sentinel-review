use std::{
    io::{ErrorKind, sink},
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
    capture_with_summary(exec, operation, timeout, limit, |_| None)
}

// 途中の出力は失敗時の診断にだけ使い、結果として返さない
pub(crate) fn capture_with_summary(
    exec: Exec,
    operation: &str,
    timeout: Duration,
    limit: usize,
    summarize: impl FnOnce(&[u8]) -> Option<String>,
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
    let mut stdout = Vec::new();
    let result = (|| -> Result<()> {
        job.communicate()
            .and_then(|comm| {
                comm.limit_time(remaining())
                    .limit_size(limit)
                    .read_to(&mut stdout, sink())
            })
            .map_err(|error| match error.kind() {
                ErrorKind::TimedOut => anyhow!("{operation} timed out during communication"),
                _ => anyhow!("could not communicate with {operation}"),
            })?;
        ensure!(
            stdout.len() < limit,
            "{operation} stdout reached the {limit} byte limit"
        );
        let exit_timeout = || format!("{operation} timed out waiting for process exit");
        let time_left = remaining();
        ensure!(!time_left.is_zero(), exit_timeout());
        let status = job
            .wait_timeout(time_left)
            .map_err(|_| anyhow!("could not wait for {operation}"))?
            .with_context(exit_timeout)?;
        ensure!(status.success(), "{operation} failed ({status})");
        Ok(())
    })();
    // 異常時の子プロセス停止と回収
    if let Err(error) = result {
        let _ = job.kill();
        let _ = job.wait();
        return Err(match summarize(&stdout) {
            Some(summary) => error.context(summary),
            None => error,
        });
    }
    Ok(stdout)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // 読み取りとプロセス終了待ちに対する期限の確認
    #[test]
    fn deadline_bounds_reading_and_waiting_for_exit() {
        for (script, phase) in [
            ("exec /bin/sleep 10", "during communication"),
            ("exec /bin/sleep 10 >/dev/null", "waiting for process exit"),
        ] {
            let start = Instant::now();
            let error = capture(
                Exec::cmd("/bin/sh")
                    .args(["-c", script])
                    .stdin(Redirection::Null),
                "test process",
                Duration::from_secs(1),
                1024,
            )
            .unwrap_err();
            assert_eq!(error.to_string(), format!("test process timed out {phase}"));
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
