mod diff;
mod github;
mod opencode;
mod process;
mod publish;
mod review;
mod review_tool;
mod worker;

use std::{
    env,
    ffi::OsStr,
    io::{self, Write},
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum, builder::TypedValueParser, error::ErrorKind};

use review::{Language, ReviewArtifact, TokenUsage};

// CLIのコマンドとオプション
#[derive(Parser)]
#[command(name = "sentinel")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Review the committed changes from the merge base to the head ref")]
    Review {
        #[arg(long, env = "SENTINEL_BASE", value_name = "REF")]
        base: String,
        #[arg(
            long,
            env = "SENTINEL_HEAD",
            value_name = "REF",
            default_value = "HEAD"
        )]
        head: String,
        #[arg(
            long,
            env = env_unless_empty("SENTINEL_LANGUAGE"),
            value_enum,
            help = "Language for review text (ja for Japanese, en for English)"
        )]
        language: Option<Language>,
        // 入力値のオプション誤認とヘルプでの表示の防止
        #[arg(
            long,
            env = env_unless_empty("SENTINEL_MODEL"),
            value_name = "PROVIDER/MODEL[#VARIANT]",
            hide_env_values = true,
            allow_hyphen_values = true
        )]
        model: Option<String>,
        #[arg(
            long,
            env = env_unless_empty("SENTINEL_PROVIDERS"),
            value_name = "JSON",
            hide_env_values = true,
            allow_hyphen_values = true,
            help = "Trusted OpenCode v2 providers map as a JSON object (max 64 KiB)"
        )]
        providers: Option<String>,
        #[arg(
            long,
            env = env_unless_empty("LLM_API_URL"),
            value_name = "URL",
            hide_env_values = true,
            allow_hyphen_values = true,
            help = "HTTP(S) base URL or full endpoint matching the API type"
        )]
        llm_api_url: Option<String>,
        #[arg(
            long,
            env = env_unless_empty("LLM_MODEL_ID"),
            value_name = "ID",
            hide_env_values = true,
            allow_hyphen_values = true,
            help = "Model ID sent to the configured API"
        )]
        llm_model_id: Option<String>,
        #[arg(
            long,
            env = env_unless_empty("LLM_API_TYPE"),
            value_enum,
            help = "API type (defaults to completions in API mode)"
        )]
        llm_api_type: Option<opencode::ApiType>,
        #[arg(
            long,
            env = env_unless_empty("LLM_REASONING_EFFORT"),
            value_enum,
            help = "Reasoning effort override for the configured API and model"
        )]
        llm_reasoning_effort: Option<opencode::ReasoningEffort>,
        #[arg(
            long,
            env = env_unless_empty("LLM_MAX_INPUT_TOKENS"),
            value_name = "TOKENS",
            value_parser = TokenLimitParser,
            hide_env_values = true,
            allow_hyphen_values = true,
            help = "API-mode input limit and shared context window (positive integer, optional decimal K or M suffix)"
        )]
        llm_max_input_tokens: Option<NonZeroU32>,
        #[arg(
            long,
            env = env_unless_empty("LLM_MAX_OUTPUT_TOKENS"),
            value_name = "TOKENS",
            value_parser = TokenLimitParser,
            hide_env_values = true,
            allow_hyphen_values = true,
            help = "API-mode output token limit (positive integer, optional decimal K or M suffix)"
        )]
        llm_max_output_tokens: Option<NonZeroU32>,
        #[arg(
            long,
            env = env_unless_empty("LLM_AGENT_CONCURRENT"),
            value_name = "N",
            default_value = "1",
            value_parser = positive_concurrency,
            help = "Maximum concurrent OpenCode review sessions (positive integer)"
        )]
        llm_agent_concurrent: NonZeroUsize,
        #[arg(
            long,
            visible_alias = "timeout-seconds",
            env = review_timeout_env(),
            value_name = "SECONDS",
            default_value = "120",
            help = "Timeout per OpenCode session (seconds, positive integer)"
        )]
        llm_agent_timeout_seconds: NonZeroU32,
        #[arg(long, env = "SENTINEL_FORMAT", value_enum, default_value = "json")]
        format: Format,
        #[arg(
            long,
            env = "SENTINEL_ARTIFACT",
            value_name = "PATH",
            help = "Write a new review artifact with resolved base and head commits"
        )]
        artifact: Option<PathBuf>,
    },
    #[command(about = "Publish a review artifact as pull request comments")]
    Publish {
        #[arg(long, env = "GITHUB_REPOSITORY", value_name = "OWNER/REPO")]
        repository: String,
        #[arg(long, env = "SENTINEL_PR_NUMBER", value_name = "N")]
        pr_number: NonZeroU64,
        #[arg(long, env = "SENTINEL_REVIEW_FILE", value_name = "PATH")]
        review_file: PathBuf,
        #[arg(
            long,
            env = env_unless_empty("SENTINEL_STICKY"),
            help = "Keep the latest summary in one pull request conversation comment"
        )]
        sticky: bool,
    },
    #[command(hide = true)]
    ReviewTool,
}

#[derive(Clone, ValueEnum)]
enum Format {
    Json,
}

// 空の環境変数を未指定とする引数定義
fn env_unless_empty(name: &'static str) -> Option<&'static str> {
    env::var_os(name)
        .is_none_or(|value| !value.is_empty())
        .then_some(name)
}

fn review_timeout_env() -> Option<&'static str> {
    const CURRENT: &str = "LLM_AGENT_TIMEOUT_SECONDS";
    const LEGACY: &str = "SENTINEL_TIMEOUT_SECONDS";

    if env::var_os(CURRENT).is_none_or(|value| value.is_empty())
        && env::var_os(LEGACY).is_some_and(|value| !value.is_empty())
    {
        Some(LEGACY)
    } else {
        env_unless_empty(CURRENT)
    }
}

// 並行数の十進数字と正の範囲の検証
fn positive_concurrency(value: &str) -> Result<NonZeroUsize, &'static str> {
    const INVALID: &str = "expected a positive integer";
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(INVALID);
    }
    value.parse().map_err(|_| INVALID)
}

fn positive_token_limit(value: &str) -> Option<NonZeroU32> {
    let (digits, scale) = if let Some(digits) = value.strip_suffix(['K', 'k']) {
        (digits, 1_000)
    } else if let Some(digits) = value.strip_suffix(['M', 'm']) {
        (digits, 1_000_000)
    } else {
        (value, 1)
    };
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    NonZeroU32::new(digits.parse::<u32>().ok()?.checked_mul(scale)?)
}

// トークン上限のエラーには入力値を表示しない
#[derive(Clone)]
struct TokenLimitParser;

impl TypedValueParser for TokenLimitParser {
    type Value = NonZeroU32;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<Self::Value, clap::Error> {
        value.to_str().and_then(positive_token_limit).ok_or_else(|| {
            let arg = arg.map_or_else(|| "token limit".to_owned(), ToString::to_string);
            clap::Error::raw(
                ErrorKind::ValueValidation,
                format!(
                    "invalid value for '{arg}': expected a positive decimal integer with an optional K or M suffix, up to 4,294,967,295 tokens"
                ),
            )
            .with_cmd(cmd)
        })
    }
}

// レビューと公開コマンドの振り分け
fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Review {
            base,
            head,
            language,
            model,
            providers,
            llm_api_url,
            llm_model_id,
            llm_api_type,
            llm_reasoning_effort,
            llm_max_input_tokens,
            llm_max_output_tokens,
            llm_agent_concurrent,
            llm_agent_timeout_seconds,
            format: Format::Json,
            artifact,
        } => run_review(
            &base,
            &head,
            language,
            opencode::Config::new(
                model,
                providers.as_deref(),
                opencode::LlmOptions {
                    url: llm_api_url.as_deref(),
                    model_id: llm_model_id.as_deref(),
                    api_key: env::var_os("LLM_API_KEY"),
                    api_type: llm_api_type,
                    reasoning_effort: llm_reasoning_effort,
                    max_input_tokens: llm_max_input_tokens,
                    max_output_tokens: llm_max_output_tokens,
                },
                env::var_os(opencode::PROVIDER_API_KEY_ENV),
            )?,
            llm_agent_concurrent,
            Duration::from_secs(u64::from(llm_agent_timeout_seconds.get())),
            artifact.as_deref(),
        ),
        Command::Publish {
            repository,
            pr_number,
            review_file,
            sticky,
        } => publish::run(&repository, pr_number, &review_file, sticky),
        Command::ReviewTool => review_tool::serve(),
    }
}

// コミット差分のレビューと結果の出力
fn run_review(
    base: &str,
    head: &str,
    language: Option<Language>,
    config: opencode::Config,
    concurrency: NonZeroUsize,
    timeout: Duration,
    artifact_path: Option<&Path>,
) -> Result<()> {
    let repository = env::current_dir()?;
    let change = diff::committed_diff(&repository, base, head)?;
    let token_usage = Mutex::new(Some(TokenUsage::default()));
    let run = |prompt: &str| {
        opencode::run(
            prompt,
            &config,
            timeout,
            opencode::Output::Text,
            &token_usage,
        )
    };

    // 差分のみの独立レビューの集約
    let review = worker::review_patch(&change.patch, concurrency, run, |patch, _, retry| {
        let mut prompt = review::prompt(patch, language)?;
        if retry {
            prompt.insert_str(
                0,
                "Call `sentinel_submit_review` once with all findings, even if there are none. \
                 Do not write the report in chat.\n\n",
            );
        }
        opencode::run(
            &prompt,
            &config,
            timeout,
            opencode::Output::Review,
            &token_usage,
        )
    })?;

    // 履歴は全レビュー完了後の投稿計画にだけ使う
    let (thread_matches, thread_resolutions) = if artifact_path.is_some() {
        let threads =
            github::event_review_threads(&change.base, &change.head).unwrap_or_else(|_| {
                let _ = writeln!(
                    io::stderr().lock(),
                    "Warning: review thread lookup failed; continuing without history."
                );
                Vec::new()
            });
        let matches = review
            .match_existing(&threads, run)
            .unwrap_or_else(|error| {
                let _ = writeln!(
                    io::stderr().lock(),
                    "Warning: review thread comparison skipped: {error}; keeping all findings."
                );
                Vec::new()
            });
        let resolutions = review
            .fixed_threads(
                &threads,
                |reviewed, path| diff::thread_patch(&repository, reviewed, &change.head, path),
                run,
            )
            .unwrap_or_else(|error| {
                let _ = writeln!(
                    io::stderr().lock(),
                    "Warning: review thread fix verification skipped: {error}."
                );
                Vec::new()
            });
        (matches, resolutions)
    } else {
        (Vec::new(), Vec::new())
    };

    // 成果物の任意出力とレビュー結果の標準出力
    let artifact = ReviewArtifact {
        base: change.base,
        head: change.head,
        review,
        thread_matches,
        thread_resolutions,
        token_usage: token_usage
            .into_inner()
            .ok()
            .flatten()
            .filter(|usage| *usage != TokenUsage::default()),
    };
    if let Some(path) = artifact_path {
        write_artifact(path, &artifact)?;
    }
    writeln!(
        io::stdout().lock(),
        "{}",
        serde_json::to_string(&artifact.review)?
    )?;
    Ok(())
}

// 上書きと書きかけの公開を防ぐ成果物の保存
fn write_artifact(path: &Path, artifact: &ReviewArtifact) -> Result<()> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(directory)
        .context("could not create a temporary review artifact")?;
    serde_json::to_writer(&mut file, artifact).context("could not write the review artifact")?;
    file.persist_noclobber(path)
        .context("could not save the review artifact")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use review::Review;

    // 並行数ゼロのCLI入力拒否
    #[test]
    fn rejects_zero_review_concurrency() {
        let error = Cli::try_parse_from([
            "sentinel",
            "review",
            "--base=HEAD",
            "--llm-agent-concurrent=0",
        ])
        .err()
        .unwrap();
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn accepts_current_and_legacy_review_timeout_flags() {
        for flag in ["--llm-agent-timeout-seconds", "--timeout-seconds"] {
            let cli =
                Cli::try_parse_from(["sentinel", "review", "--base=HEAD", flag, "600"]).unwrap();
            let Command::Review {
                llm_agent_timeout_seconds,
                ..
            } = cli.command
            else {
                panic!("expected the review command");
            };
            assert_eq!(llm_agent_timeout_seconds.get(), 600);

            let error = Cli::try_parse_from(["sentinel", "review", "--base=HEAD", flag, "0"])
                .err()
                .unwrap();
            assert_eq!(error.kind(), ErrorKind::ValueValidation);
        }
    }

    #[test]
    fn parses_decimal_token_limits() {
        for (value, expected) in [
            ("1", 1),
            ("32k", 32_000),
            ("2K", 2_000),
            ("1M", 1_000_000),
            ("2m", 2_000_000),
            ("4294967295", u32::MAX),
        ] {
            assert_eq!(positive_token_limit(value), NonZeroU32::new(expected));
        }
        for value in [
            "",
            "0",
            "0K",
            "1 ",
            "+1",
            "-1",
            "1 K",
            "1.5M",
            "1_000",
            "1e3",
            "K",
            "1KM",
            "1KB",
            "\u{ff11}",
            "4294967296",
            "4294968K",
            "4295M",
        ] {
            assert_eq!(positive_token_limit(value), None, "accepted {value:?}");
        }
    }

    #[test]
    fn rejects_invalid_token_limits_without_echoing_input() {
        for flag in ["--llm-max-input-tokens", "--llm-max-output-tokens"] {
            let error =
                Cli::try_parse_from(["sentinel", "review", "--base=HEAD", flag, "-private-marker"])
                    .err()
                    .unwrap();
            assert_eq!(error.kind(), ErrorKind::ValueValidation);
            let message = error.to_string();
            assert!(message.contains(flag));
            assert!(!message.contains("private-marker"));
        }
    }

    // 言語コードの完全一致の検証
    #[test]
    fn rejects_unsupported_review_languages() {
        for language in ["", "JA", "fr"] {
            let error =
                Cli::try_parse_from(["sentinel", "review", "--base=HEAD", "--language", language])
                    .err()
                    .unwrap();
            assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
        }
    }

    // 成果物の新規作成と上書き拒否の確認
    #[test]
    fn writes_only_new_artifact_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review.json");
        let mut artifact = ReviewArtifact {
            base: "a".repeat(40),
            head: "b".repeat(40),
            review: Review::default(),
            thread_matches: Vec::new(),
            thread_resolutions: Vec::new(),
            token_usage: None,
        };
        write_artifact(&path, &artifact).unwrap();
        let input = fs::read_to_string(&path).unwrap();
        assert_eq!(ReviewArtifact::parse(&input).unwrap().head, artifact.head);

        artifact.head = "c".repeat(40);
        assert!(write_artifact(&path, &artifact).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), input);
    }
}
