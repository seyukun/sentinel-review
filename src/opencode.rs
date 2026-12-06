#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    env,
    ffi::OsString,
    fs,
    num::NonZeroU32,
    path::Path,
    sync::Mutex,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use subprocess::{Exec, Redirection};

use crate::{
    process::{capture, capture_with_summary},
    review::TokenUsage,
    review_tool,
};

// OpenCode実行時の制限と認証用環境変数
const PROVIDERS_LIMIT: usize = 64 * 1024;
const REVIEW_LIMIT: usize = 1024 * 1024;
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const PROVIDER_API_KEY_ENV: &str = "SENTINEL_PROVIDER_API_KEY";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Output {
    Text,
    Review,
}

#[derive(Debug)]
pub(crate) struct InvalidSubmission(pub(crate) &'static str);

impl std::fmt::Display for InvalidSubmission {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str(self.0)
    }
}

impl std::error::Error for InvalidSubmission {}

// 隔離環境でのOpenCode実行と応答取得
pub(crate) fn run(
    prompt: &str,
    config: &Config,
    timeout: Duration,
    output: Output,
    token_usage: &Mutex<Option<TokenUsage>>,
) -> Result<String> {
    // PATH内の絶対パスだけを対象とする実行ファイル探索
    let path = env::var_os("PATH").context("OpenCode requires a trusted PATH")?;
    let directories: Vec<_> = env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .collect();
    let name = format!("opencode{}", env::consts::EXE_SUFFIX);
    let binary = directories
        .iter()
        .map(|dir| dir.join(&name))
        .find(|path| {
            path.metadata().is_ok_and(|meta| {
                #[cfg(unix)]
                if meta.permissions().mode() & 0o111 == 0 {
                    return false;
                }
                meta.is_file()
            })
        })
        .context("official OpenCode v2.4.2 not found on the absolute PATH")?
        .canonicalize()
        .context("could not resolve the OpenCode executable")?;
    let path = env::join_paths(directories).map_err(|_| anyhow!("invalid OpenCode PATH"))?;

    // Git作業ツリー外での一時ワークスペースの作成
    let temp_base = env::temp_dir()
        .canonicalize()
        .context("could not resolve the system temporary directory")?;
    ensure!(
        !temp_base.ancestors().any(|dir| dir.join(".git").exists()),
        "Sentinel's temporary directory must be outside a Git checkout"
    );
    let mut builder = tempfile::Builder::new();
    builder.prefix("sentinel-");
    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(0o700));
    let scratch = builder
        .tempdir_in(temp_base)
        .context("could not create the OpenCode temporary directory")?;
    let workspace = scratch.path().join("workspace");
    fs::create_dir(&workspace).context("could not create the OpenCode workspace")?;

    // ユーザー設定を継承しない子プロセス環境の構築
    let mut environment = vec![("PATH", path)];
    for (key, name) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_STATE_HOME", "state"),
        ("TMPDIR", "tmp"),
        ("OPENCODE_CONFIG_DIR", "opencode-config"),
    ] {
        let dir = scratch.path().join(name);
        fs::create_dir(&dir).context("could not initialize the OpenCode temporary directory")?;
        environment.push((key, dir.into_os_string()));
    }
    #[cfg(windows)]
    environment.extend([
        ("USERPROFILE", scratch.path().join("home").into_os_string()),
        ("TEMP", scratch.path().join("tmp").into_os_string()),
        ("TMP", scratch.path().join("tmp").into_os_string()),
    ]);
    let command = || {
        Exec::cmd(binary.as_os_str())
            .cwd(&workspace)
            .env_clear()
            .env_extend(environment.iter().map(|(key, value)| (*key, value)))
            .env("OPENCODE_CONFIG_PROJECT_DISABLE", "1")
            .env("OPENCODE_DISABLE_CLAUDE_CODE", "1")
            .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
            .env("OPENCODE_DISABLE_FILEWATCHER", "1")
    };

    // 対応バージョンの確認
    let version = capture(
        command().arg("--version").stdin(Redirection::Null),
        "OpenCode version check",
        VERSION_TIMEOUT,
        1024,
    )?;
    ensure!(
        matches!(
            version.as_slice(),
            b"opencode v2.4.2" | b"opencode v2.4.2\n" | b"opencode v2.4.2\r\n"
        ),
        "Sentinel requires official OpenCode v2.4.2"
    );

    // 隔離設定でのレビュー実行
    let content = match output {
        Output::Text => Cow::Borrowed(config.content.as_str()),
        Output::Review => Cow::Owned(config.with_submission_tool(
            &env::current_exe().context("could not locate the Sentinel submission tool")?,
        )?),
    };
    let mut exec = command()
        .env("OPENCODE_CONFIG_CONTENT", &*content)
        .args([
            "run",
            "--standalone",
            "--format",
            "json",
            "--agent",
            "sentinel",
            "--model",
            &config.model,
            "--title",
            "Sentinel review",
        ])
        .stdin(prompt.to_owned());
    if let Some(key) = &config.api_key {
        exec = exec.env(PROVIDER_API_KEY_ENV, key);
    }
    // 異常時のCLI停止によるスタンドアロンサーバーのstdioリース解放
    capture_review(exec, timeout, output, token_usage)
}

fn capture_review(
    exec: Exec,
    timeout: Duration,
    output: Output,
    token_usage: &Mutex<Option<TokenUsage>>,
) -> Result<String> {
    let record_usage = |stdout: &[u8]| {
        let reported = reported_usage(stdout);
        if let Ok(mut usage) = token_usage.lock() {
            *usage = usage
                .zip(reported)
                .and_then(|(total, reported)| total.checked_add(reported));
        }
    };
    let stdout = capture_with_summary(exec, "OpenCode review", timeout, REVIEW_LIMIT, |stdout| {
        record_usage(stdout);
        Some(summarize_events(stdout))
    })?;
    record_usage(&stdout);
    parse_output(&stdout, output)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum ApiType {
    #[default]
    Completions,
    Responses,
    Anthropic,
}

impl ApiType {
    // API形式に対応するOpenCodeパッケージ
    fn package(self) -> &'static str {
        match self {
            Self::Completions => "@opencode/ai/providers/openai-compatible",
            Self::Responses => "@opencode/ai/providers/openai-compatible/responses",
            Self::Anthropic => "@opencode/ai/providers/anthropic-compatible",
        }
    }

    // API形式に対応するエンドポイントの末尾
    fn endpoint_suffix(self) -> &'static str {
        match self {
            Self::Completions => "/chat/completions",
            Self::Responses => "/responses",
            Self::Anthropic => "/messages",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    #[value(name = "xhigh")]
    XHigh,
    Max,
}

#[derive(Default)]
pub(crate) struct LlmOptions<'a> {
    pub(crate) url: Option<&'a str>,
    pub(crate) model_id: Option<&'a str>,
    pub(crate) api_key: Option<OsString>,
    pub(crate) api_type: Option<ApiType>,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) max_input_tokens: Option<NonZeroU32>,
    pub(crate) max_output_tokens: Option<NonZeroU32>,
}

// OpenCode実行用のモデル指定と隔離設定
pub(crate) struct Config {
    model: String,
    content: String,
    api_key: Option<OsString>,
}

impl Config {
    // 入力モードの選択と隔離設定の生成
    pub(crate) fn new(
        model: Option<String>,
        providers: Option<&str>,
        llm: LlmOptions<'_>,
        legacy_api_key: Option<OsString>,
    ) -> Result<Self> {
        let llm_api_key = llm.api_key.filter(|key| !key.is_empty());
        let legacy_api_key = legacy_api_key.filter(|key| !key.is_empty());
        let has_llm_settings = llm.url.is_some()
            || llm.model_id.is_some()
            || llm_api_key.is_some()
            || llm.api_type.is_some()
            || llm.reasoning_effort.is_some()
            || llm.max_input_tokens.is_some()
            || llm.max_output_tokens.is_some();
        let (model, providers, api_key) = if has_llm_settings {
            // モードの混在と互換設定のペア欠落の拒否
            ensure!(
                model.is_none() && providers.is_none() && legacy_api_key.is_none(),
                "LLM_API_URL, LLM_MODEL_ID, LLM_API_KEY, LLM_API_TYPE, LLM_REASONING_EFFORT, \
                 LLM_MAX_INPUT_TOKENS, and LLM_MAX_OUTPUT_TOKENS cannot be combined with \
                 --model (SENTINEL_MODEL), --providers (SENTINEL_PROVIDERS), or SENTINEL_PROVIDER_API_KEY"
            );
            let (url, model_id) = llm
                .url
                .zip(llm.model_id)
                .filter(|(url, id)| !url.is_empty() && !id.is_empty())
                .context("LLM_API_URL and LLM_MODEL_ID must be set together")?;

            // API形式とモデルに応じた接続設定
            let api_type = llm.api_type.unwrap_or_default();
            let mut settings = json!({ "baseURL": compatible_base_url(url, api_type)? });
            if let Some(effort) = llm.reasoning_effort {
                let field = if api_type == ApiType::Anthropic {
                    ensure!(
                        !matches!(effort, ReasoningEffort::None | ReasoningEffort::Minimal),
                        "LLM_REASONING_EFFORT must be low, medium, high, xhigh, or max when LLM_API_TYPE is anthropic"
                    );
                    "effort"
                } else {
                    "reasoningEffort"
                };
                settings[field] = json!(effort);
            }

            let mut model_config = json!({ "modelID": model_id });
            if let Some(input) = llm.max_input_tokens {
                // 指定された入力上限を入出力の共有枠にも使う
                model_config["limit"] = json!({ "input": input, "context": input });
            }
            if let Some(output) = llm.max_output_tokens {
                model_config["limit"]["output"] = json!(output);
            }

            // OpenCode内の固定モデル参照とAPI側のモデルIDの分離
            const PROVIDER: &str = "sentinel-llm";
            const MODEL: &str = "review";
            let providers = json!({
                PROVIDER: {
                    "package": api_type.package(),
                    "settings": settings,
                    "models": { MODEL: model_config },
                }
            });
            (
                format!("{PROVIDER}/{MODEL}"),
                Cow::Owned(providers.to_string()),
                llm_api_key,
            )
        } else {
            (
                model.context(
                    "Sentinel review requires --model (SENTINEL_MODEL) or both LLM_API_URL and LLM_MODEL_ID",
                )?,
                Cow::Borrowed(providers.unwrap_or("{}")),
                legacy_api_key,
            )
        };
        let content = Self::isolated(&model, &providers, api_key.is_some())?;
        Ok(Self {
            model,
            content,
            api_key,
        })
    }

    fn with_submission_tool(&self, executable: &Path) -> Result<String> {
        let command = executable
            .to_str()
            .filter(|path| !path.contains("{env:") && !path.contains("{file:"))
            .filter(|_| executable.is_absolute())
            .context("the Sentinel submission tool requires an absolute UTF-8 executable path")?;
        let mut config: Value = serde_json::from_str(&self.content)
            .map_err(|_| anyhow!("invalid generated OpenCode configuration"))?;
        config["mcp"]["servers"][review_tool::SERVER] = json!({
            "type": "local",
            "command": [command, "review-tool"],
            "protocol": "legacy",
            "codemode": false,
            "environment": { PROVIDER_API_KEY_ENV: "" },
        });
        // ツール呼び出しと短い完了応答に加え、入力の訂正を一度許す。
        config["agents"]["sentinel"]["steps"] = json!(3);
        config["agents"]["sentinel"]["permissions"]
            .as_array_mut()
            .expect("generated Sentinel agent permissions")
            .push(json!({ "action": review_tool::NAME, "resource": "*", "effect": "allow" }));
        config["policies"]
            .as_array_mut()
            .expect("generated Sentinel policies")
            .extend([
                json!({ "action": "mcp.use", "resource": review_tool::SERVER, "effect": "allow" }),
                json!({ "action": "tool.use", "resource": format!("{}:*", review_tool::NAME), "effect": "allow" }),
            ]);
        Ok(config.to_string())
    }

    // 実行用の隔離設定の生成
    fn isolated(model: &str, providers: &str, has_api_key: bool) -> Result<String> {
        ensure!(
            providers.len() <= PROVIDERS_LIMIT,
            "OpenCode providers JSON exceeds 64 KiB"
        );
        // Serdeの元エラーに含まれ得る認証情報の漏えい防止
        let mut providers: BTreeMap<String, Map<String, Value>> = serde_json::from_str(providers)
            .map_err(|_| anyhow!("invalid OpenCode providers JSON: expected an object mapping provider IDs to objects"))?;

        // プロバイダーとモデルの指定形式の検証
        let invalid = "OpenCode model must be a provider/model or provider/model#variant reference (provider ID: ASCII letters, digits, '.', '_' or '-')";
        let (provider, rest) = model.split_once('/').context(invalid)?;
        let (name, variant) = rest.split_once('#').unwrap_or((rest, ""));
        ensure!(
            !provider.is_empty()
                && provider
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && !name.is_empty()
                && (!rest.contains('#') || (!variant.is_empty() && !variant.contains('#')))
                && !rest.chars().any(|c| c.is_whitespace() || c.is_control()),
            "{invalid}"
        );

        // 選択したプロバイダーと認証用変数名への限定
        providers.retain(|id, _| id == provider);
        if has_api_key {
            providers
                .entry(provider.to_owned())
                .or_default()
                .insert("env".to_owned(), json!([PROVIDER_API_KEY_ENV]));
        }

        // 使用するプロバイダーだけを許可する固定設定
        let deny = json!([{ "action": "*", "resource": "*", "effect": "deny" }]);
        let content = json!({
            "model": model,
            "providers": providers,
            "default_agent": "sentinel",
            "agents": { "sentinel": { "mode": "primary", "permissions": deny } },
            "permissions": deny,
            "policies": [
                { "action": "tool.use", "resource": "*", "effect": "deny" },
                { "action": "mcp.use", "resource": "*", "effect": "deny" },
                { "action": "skill.use", "resource": "*", "effect": "deny" },
                { "action": "plugin.use", "resource": "*", "effect": "deny" },
                { "action": "websearch.use", "resource": "*", "effect": "deny" },
                { "action": "provider.use", "resource": "*", "effect": "deny" },
                { "action": "provider.use", "resource": provider, "effect": "allow" },
            ],
            "plugins": ["-opencode.provider.ollama", "-opencode.provider.lmstudio", "-opencode.provider.vllm"],
            "share": "disabled",
            "update": "disable",
            "automations": false,
            "snapshots": false,
        }).to_string();
        // 解析前の設定置換の拒否
        ensure!(
            !content.contains("{env:") && !content.contains("{file:"),
            "OpenCode config substitutions are not supported; use the provider's native env field for authentication"
        );
        Ok(content)
    }
}

// 互換APIの接続先URLの基本検証と正規化
fn compatible_base_url(url: &str, api_type: ApiType) -> Result<String> {
    let invalid = "LLM_API_URL must be an HTTP(S) base URL or matching API endpoint without credentials, a query, a fragment, or substitutions";
    // URLの付加情報とOpenCodeによる環境変数展開の禁止
    ensure!(
        !url.contains(['?', '#', '\\'])
            && !url.contains("${")
            && !url.chars().any(|c| c.is_whitespace() || c.is_control()),
        "{invalid}"
    );
    let (scheme, location) = url.split_once("://").context(invalid)?;
    let (authority, path) = location.split_at(location.find('/').unwrap_or(location.len()));
    ensure!(
        (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            && !authority.is_empty()
            && !authority.contains('@'),
        "{invalid}"
    );

    // OpenCodeのパス追加に先立つ末尾の正規化
    let path = path.trim_end_matches('/');
    let path = if let Some(base_path) = path.strip_suffix(api_type.endpoint_suffix()) {
        base_path.trim_end_matches('/')
    } else {
        ensure!(
            !ApiType::value_variants()
                .iter()
                .any(|other| path.ends_with(other.endpoint_suffix())),
            "LLM_API_URL endpoint does not match LLM_API_TYPE"
        );
        path
    };
    Ok(format!("{scheme}://{authority}{path}"))
}

// OpenCodeが出力するレビューイベントの形式
#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "sessionID")]
    session_id: String,
    part: Part,
}

#[derive(Deserialize)]
struct Part {
    #[serde(rename = "sessionID")]
    session_id: String,
    #[serde(rename = "messageID")]
    message_id: String,
    #[serde(flatten)]
    content: PartContent,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum PartContent {
    StepStart,
    Text { text: String },
    StepFinish { reason: String },
    Tool { tool: String, state: ToolState },
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum ToolState {
    Completed { input: Value },
    Error,
}

// OpenCode v2.4.2 の再試行通知には part がない
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum RetryEvent {
    Retry {
        #[serde(rename = "sessionID")]
        session_id: String,
        #[serde(rename = "messageID")]
        message_id: String,
        attempt: u64,
        #[serde(rename = "timestamp")]
        _timestamp: u64,
        #[serde(rename = "nextRetryAt")]
        _next_retry_at: u64,
        error: Map<String, Value>,
    },
}

fn complete_events(stdout: &[u8]) -> impl Iterator<Item = Value> {
    stdout
        .split_inclusive(|&byte| byte == b'\n')
        .take_while(|line| line.ends_with(b"\n"))
        .filter_map(|line| serde_json::from_slice(line).ok())
}

// OpenCode v2.4.2の完了イベントをメッセージ単位で集計し、範囲外の総計は報告しない
fn reported_usage(stdout: &[u8]) -> Option<TokenUsage> {
    let mut total = TokenUsage::default();
    let mut seen = HashSet::new();
    for event in complete_events(stdout) {
        let part = &event["part"];
        if event["type"].as_str() != Some("step_finish")
            || part["type"].as_str() != Some("step-finish")
        {
            continue;
        }
        let (Some(session_id), Some(message_id)) =
            (event["sessionID"].as_str(), part["messageID"].as_str())
        else {
            continue;
        };
        if session_id.trim().is_empty()
            || message_id.trim().is_empty()
            || part["sessionID"].as_str() != Some(session_id)
        {
            continue;
        }
        let tokens = &part["tokens"];
        let (Some(input), Some(read), Some(write), Some(output), Some(reasoning)) = (
            tokens["input"].as_u64(),
            tokens["cache"]["read"].as_u64(),
            tokens["cache"]["write"].as_u64(),
            tokens["output"].as_u64(),
            tokens["reasoning"].as_u64(),
        ) else {
            continue;
        };
        if [input, read, write, output, reasoning] == [0; 5]
            || !seen.insert((session_id.to_owned(), message_id.to_owned()))
        {
            continue;
        }

        // OpenCodeは入力とキャッシュ、出力と推論を別々に計上する。
        total = total.checked_add(TokenUsage {
            input,
            cache: read.checked_add(write)?,
            output: output.checked_add(reasoning)?,
        })?;
    }
    Some(total)
}

// 改行まで取得したイベントから種類と許可済みのエラー分類だけを集計する
fn summarize_events(stdout: &[u8]) -> String {
    let (mut starts, mut texts, mut finishes, mut tools, mut retries, mut errors) =
        (0, 0, 0, 0, 0, 0);
    let mut last_error_class = "none";
    for event in complete_events(stdout) {
        let kind = event.get("type").and_then(Value::as_str);
        match kind {
            Some("step_start") => starts += 1,
            Some("text") => texts += 1,
            Some("step_finish") => finishes += 1,
            Some("tool_use") => tools += 1,
            Some("retry" | "error") => {
                if kind == Some("retry") {
                    retries += 1;
                } else {
                    errors += 1;
                }
                let class = event.pointer("/error/type").and_then(Value::as_str);
                last_error_class = [
                    "provider.rate-limit",
                    "provider.transport",
                    "provider.timeout",
                    "provider.internal",
                    "provider.invalid-output",
                    "provider.invalid-request",
                    "provider.auth",
                    "provider.quota",
                ]
                .into_iter()
                .find(|known| Some(*known) == class)
                .unwrap_or("other");
            }
            _ => {}
        }
    }
    format!(
        "OpenCode stdout events: step_start={starts}, text={texts}, step_finish={finishes}, \
         tool_use={tools}, retry={retries}, error={errors}; last retry/error class={last_error_class}"
    )
}

// 完了済みの応答または提出ツールの引数だけを採用する
fn parse_output(stdout: &[u8], mode: Output) -> Result<String> {
    let output =
        std::str::from_utf8(stdout).map_err(|_| anyhow!("OpenCode output is not UTF-8"))?;
    let mut turn = None;
    let mut retired_messages = HashSet::new();
    let mut completed_tool_steps = HashSet::new();
    let mut finish = None;
    let mut tool_seen = false;
    let mut submissions = Vec::<(String, Value)>::new();
    let mut last_retry = 0;
    let mut retry_needs_fresh_message = None;
    let mut text = String::new();
    let invalid = "unsupported or malformed event";
    let unexpected = "unexpected event sequence";

    // 同一ターンのIDとイベント順の検証
    for (index, line) in output.lines().enumerate() {
        let event_error = |kind: &str, reason: &'static str| {
            let kind = match kind {
                "retry" | "step_start" | "text" | "step_finish" | "tool_use" => kind,
                _ => "unknown",
            };
            anyhow!(
                "OpenCode review event at line {} ({kind}): {reason}",
                index + 1
            )
        };
        ensure!(
            line.trim_start().starts_with('{'),
            event_error("unknown", invalid)
        );
        let event: Event = match serde_json::from_str(line) {
            Ok(event) => event,
            Err(_) => {
                let RetryEvent::Retry {
                    session_id,
                    message_id,
                    attempt,
                    error,
                    ..
                } = serde_json::from_str(line).map_err(|_| {
                    let event = serde_json::from_str::<Value>(line).ok();
                    let kind = event.as_ref().and_then(|event| event.get("type"));
                    event_error(kind.and_then(Value::as_str).unwrap_or("unknown"), invalid)
                })?;
                ensure!(
                    error.get("type").is_some_and(Value::is_string)
                        && error.get("message").is_some_and(Value::is_string),
                    event_error("retry", invalid)
                );
                let (active_session, active_message) = turn
                    .as_ref()
                    .ok_or_else(|| event_error("retry", "retry before step_start"))?;
                ensure!(
                    *active_session == session_id,
                    event_error("retry", "mismatched session ID")
                );
                ensure!(
                    *active_message == message_id,
                    event_error("retry", "mismatched message ID")
                );
                ensure!(
                    finish.is_none()
                        && retry_needs_fresh_message != Some(true)
                        && attempt > last_retry,
                    event_error("retry", unexpected)
                );
                last_retry = attempt;
                // 出力が始まった試行は別のメッセージで再試行される。
                retry_needs_fresh_message = Some(!text.is_empty() || tool_seen);
                text.clear();
                tool_seen = false;
                submissions.retain(|(id, _)| *id != message_id);
                continue;
            }
        };
        let ids = (event.session_id, event.part.message_id);
        let kind = event.kind.as_str();
        ensure!(
            !ids.0.is_empty()
                && ids.0 == event.part.session_id
                && turn.as_ref().is_none_or(|turn| turn.0 == ids.0),
            event_error(kind, "mismatched session ID")
        );
        ensure!(!ids.1.is_empty(), event_error(kind, "missing message ID"));
        // v2.4.2 の reconcile は再試行で置き換えられた応答のテキストや失敗通知も補完する
        if retired_messages.contains(&ids.1) {
            match (kind, &event.part.content) {
                ("text", PartContent::Text { .. }) => continue,
                ("step_finish", PartContent::StepFinish { reason }) if reason == "error" => {
                    continue;
                }
                ("tool_use", PartContent::Tool { tool, .. })
                    if mode == Output::Review && tool == review_tool::NAME =>
                {
                    continue;
                }
                _ => bail!(event_error(kind, "mismatched message ID")),
            }
        }
        let starts_after_retry = kind == "step_start" && retry_needs_fresh_message.is_some();
        let starts_after_tool = kind == "step_start"
            && mode == Output::Review
            && (finish.as_deref() == Some("tool-calls")
                || (finish.as_deref() == Some("stop") && tool_seen));
        let completed_tool_step = completed_tool_steps.contains(&ids.1);
        if completed_tool_step
            && matches!(
                (kind, &event.part.content),
                ("text", PartContent::Text { .. })
            )
        {
            continue;
        }
        ensure!(
            turn.as_ref()
                .is_none_or(|turn| turn.1 == ids.1 || starts_after_retry || starts_after_tool)
                || (completed_tool_step && kind == "tool_use"),
            event_error(kind, "mismatched message ID")
        );
        let can_continue = turn.is_some() && retry_needs_fresh_message != Some(true);
        match (kind, event.part.content) {
            ("step_start", PartContent::StepStart)
                if turn.is_none() || starts_after_retry || starts_after_tool =>
            {
                if let Some((_, previous_message)) = turn.take() {
                    ensure!(
                        previous_message != ids.1 && !completed_tool_step,
                        event_error(kind, "duplicate step_start")
                    );
                    if starts_after_tool {
                        completed_tool_steps.insert(previous_message);
                        last_retry = 0;
                        text.clear();
                        tool_seen = false;
                    } else {
                        retired_messages.insert(previous_message);
                    }
                }
                turn = Some(ids);
                finish = None;
            }
            // step_finish後のテキスト補完への対応
            ("text", PartContent::Text { text: chunk }) if can_continue => text.push_str(&chunk),
            ("tool_use", PartContent::Tool { tool, state })
                if mode == Output::Review && (can_continue || completed_tool_step) =>
            {
                ensure!(
                    tool == review_tool::NAME,
                    event_error(kind, "unexpected tool")
                );
                if !completed_tool_step {
                    tool_seen = true;
                    retry_needs_fresh_message = None;
                }
                if let ToolState::Completed { input } = state {
                    submissions.push((ids.1, input));
                }
                continue;
            }
            ("step_finish", PartContent::StepFinish { reason })
                if can_continue && finish.is_none() =>
            {
                ensure!(
                    reason == "stop" || (mode == Output::Review && reason == "tool-calls"),
                    event_error(kind, "finish reason is not stop")
                );
                finish = Some(reason);
            }
            _ => bail!(event_error(kind, unexpected)),
        }
        retry_needs_fresh_message = None;
    }

    if mode == Output::Review {
        ensure!(
            finish.as_deref() == Some("stop"),
            "OpenCode did not finish the review"
        );
        let (_, input) = submissions.pop().ok_or(InvalidSubmission(
            "OpenCode did not submit a review through the tool",
        ))?;
        ensure!(
            submissions.is_empty(),
            InvalidSubmission("OpenCode submitted the review more than once")
        );
        return review_tool::normalize(input)
            .map_err(|_| InvalidSubmission("OpenCode submitted an invalid review").into());
    }

    ensure!(
        finish.as_deref() == Some("stop") && !text.trim().is_empty(),
        "OpenCode did not produce a completed text reply"
    );
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 互換プロバイダーの固定参照とモデルIDの保持
    #[test]
    fn builds_isolated_config_for_compatible_api() {
        let key = "private-key-marker";
        for (input_key, expected_key) in [(None, None), (Some(""), None), (Some(key), Some(key))] {
            let config = Config::new(
                None,
                None,
                LlmOptions {
                    url: Some("https://example.test/v1/chat/completions///"),
                    model_id: Some("team/reviewer#preview"),
                    api_key: input_key.map(OsString::from),
                    ..Default::default()
                },
                Some(OsString::new()),
            )
            .unwrap();
            let mut providers = json!({
                "sentinel-llm": {
                    "package": "@opencode/ai/providers/openai-compatible",
                    "settings": { "baseURL": "https://example.test/v1" },
                    "models": { "review": { "modelID": "team/reviewer#preview" } },
                }
            });
            // 認証用環境変数名だけの設定出力
            if expected_key.is_some() {
                providers["sentinel-llm"]["env"] = json!(["SENTINEL_PROVIDER_API_KEY"]);
            }
            assert_eq!(config.api_key, expected_key.map(OsString::from));
            assert!(!config.content.contains(key));
            let isolated: Value = serde_json::from_str(&config.content).unwrap();
            assert_eq!(config.model, "sentinel-llm/review");
            assert_eq!(isolated["model"], config.model);
            assert_eq!(isolated["providers"], providers);
            assert_eq!(
                isolated["policies"][6],
                json!({"action":"provider.use", "resource":"sentinel-llm", "effect":"allow"})
            );
        }
    }

    #[test]
    fn sets_only_supplied_compatible_model_limits() {
        let input = NonZeroU32::new(1_000_000);
        let output = NonZeroU32::new(128_000);
        for (max_input_tokens, max_output_tokens, expected) in [
            (
                input,
                None,
                json!({"input": 1_000_000, "context": 1_000_000}),
            ),
            (None, output, json!({"output": 128_000})),
            (
                input,
                output,
                json!({"input": 1_000_000, "context": 1_000_000, "output": 128_000}),
            ),
        ] {
            let options = || LlmOptions {
                max_input_tokens,
                max_output_tokens,
                ..Default::default()
            };
            let error = Config::new(None, None, options(), None).err().unwrap();
            assert_eq!(
                error.to_string(),
                "LLM_API_URL and LLM_MODEL_ID must be set together"
            );

            let config = Config::new(
                None,
                None,
                LlmOptions {
                    url: Some("https://example.test/v1"),
                    model_id: Some("team/reviewer"),
                    ..options()
                },
                None,
            )
            .unwrap();
            let isolated: Value = serde_json::from_str(&config.content).unwrap();
            assert_eq!(
                isolated["providers"]["sentinel-llm"]["models"]["review"],
                json!({"modelID": "team/reviewer", "limit": expected})
            );
        }
    }

    // プロトコル別のパッケージと推論強度の設定
    #[test]
    fn routes_compatible_api_and_reasoning_effort() {
        assert!(ReasoningEffort::from_str("x-high", false).is_err());
        for (api_type, endpoint, package, effort_field) in [
            (
                "completions",
                "https://example.test/v1/chat/completions/",
                "@opencode/ai/providers/openai-compatible",
                "reasoningEffort",
            ),
            (
                "responses",
                "https://example.test/v1/responses/",
                "@opencode/ai/providers/openai-compatible/responses",
                "reasoningEffort",
            ),
            (
                "anthropic",
                "https://example.test/v1/messages/",
                "@opencode/ai/providers/anthropic-compatible",
                "effort",
            ),
        ] {
            let api_type = ApiType::from_str(api_type, false).unwrap();
            assert_eq!(
                compatible_base_url("https://example.test/v1///", api_type).unwrap(),
                "https://example.test/v1"
            );
            for effort in [
                None,
                Some("none"),
                Some("minimal"),
                Some("low"),
                Some("medium"),
                Some("high"),
                Some("xhigh"),
                Some("max"),
            ] {
                let result = Config::new(
                    None,
                    None,
                    LlmOptions {
                        url: Some(endpoint),
                        model_id: Some("team/reviewer"),
                        api_type: Some(api_type),
                        reasoning_effort: effort
                            .map(|effort| ReasoningEffort::from_str(effort, false).unwrap()),
                        ..Default::default()
                    },
                    None,
                );
                if api_type == ApiType::Anthropic && matches!(effort, Some("none" | "minimal")) {
                    assert_eq!(
                        result
                            .err()
                            .expect("unsupported effort accepted")
                            .to_string(),
                        "LLM_REASONING_EFFORT must be low, medium, high, xhigh, or max when LLM_API_TYPE is anthropic"
                    );
                    continue;
                }
                let mut settings = json!({"baseURL": "https://example.test/v1"});
                if let Some(value) = effort {
                    settings[effort_field] = json!(value);
                }
                let isolated: Value = serde_json::from_str(&result.unwrap().content).unwrap();
                assert_eq!(
                    isolated["providers"],
                    json!({"sentinel-llm": {
                        "package": package,
                        "settings": settings,
                        "models": {"review": {"modelID": "team/reviewer"}},
                    }})
                );
            }
        }
    }

    // 旧モードのプロバイダー省略と認証用変数の維持
    #[test]
    fn defaults_omitted_native_providers() {
        let config = Config::new(
            Some("p/m".to_owned()),
            None,
            LlmOptions {
                api_key: Some(OsString::new()),
                ..Default::default()
            },
            Some("legacy-key-marker".into()),
        )
        .unwrap();
        let isolated: Value = serde_json::from_str(&config.content).unwrap();
        assert_eq!(isolated["model"], "p/m");
        assert_eq!(
            isolated["providers"],
            json!({"p": {"env": [PROVIDER_API_KEY_ENV]}})
        );
        assert_eq!(config.api_key, Some("legacy-key-marker".into()));
        assert!(!config.content.contains("legacy-key-marker"));
    }

    // 必須の互換入力の検証
    #[test]
    fn requires_both_compatible_api_inputs() {
        let url = Some("https://private-marker.test/v1");
        let model_id = Some("team/private-marker");
        for (url, model_id, api_key, api_type, reasoning_effort) in [
            (url, None, None, None, None),
            (None, model_id, None, None, None),
            (url, Some(""), None, None, None),
            (Some(""), model_id, None, None, None),
            (None, None, Some("private-marker"), None, None),
            (None, None, None, Some(ApiType::Completions), None),
            (None, None, None, None, Some(ReasoningEffort::None)),
        ] {
            let llm = LlmOptions {
                url,
                model_id,
                api_key: api_key.map(OsString::from),
                api_type,
                reasoning_effort,
                ..Default::default()
            };
            let error = Config::new(None, None, llm, None)
                .err()
                .expect("incomplete compatible settings accepted");
            assert_eq!(
                error.to_string(),
                "LLM_API_URL and LLM_MODEL_ID must be set together"
            );
        }
    }

    // ネイティブ設定と互換設定の混在拒否
    #[test]
    fn rejects_mixed_provider_modes() {
        let model = Some("p/private-marker");
        let key = Some("private-marker");
        let pair = || LlmOptions {
            url: Some("https://private-marker.test/v1"),
            model_id: Some("team/private-marker"),
            ..Default::default()
        };
        for (model, providers, legacy_key, llm) in [
            (model, None, None, pair()),
            (None, Some("{}"), None, pair()),
            (None, None, key, pair()),
            (
                model,
                None,
                None,
                LlmOptions {
                    api_key: key.map(OsString::from),
                    ..Default::default()
                },
            ),
            (
                model,
                None,
                None,
                LlmOptions {
                    api_type: Some(ApiType::Completions),
                    ..Default::default()
                },
            ),
            (
                model,
                None,
                None,
                LlmOptions {
                    reasoning_effort: Some(ReasoningEffort::None),
                    ..Default::default()
                },
            ),
        ] {
            let error = Config::new(
                model.map(str::to_owned),
                providers,
                llm,
                legacy_key.map(OsString::from),
            )
            .err()
            .expect("mixed provider settings accepted");
            assert_eq!(
                error.to_string(),
                "LLM_API_URL, LLM_MODEL_ID, LLM_API_KEY, LLM_API_TYPE, LLM_REASONING_EFFORT, \
                 LLM_MAX_INPUT_TOKENS, and LLM_MAX_OUTPUT_TOKENS cannot be combined with \
                 --model (SENTINEL_MODEL), --providers (SENTINEL_PROVIDERS), or SENTINEL_PROVIDER_API_KEY"
            );
        }
    }

    // 接続先URLの末尾とパスだけの正規化
    #[test]
    fn normalizes_compatible_base_urls() {
        for (url, expected) in [
            ("https://example.test/v1", "https://example.test/v1"),
            ("https://example.test/v1///", "https://example.test/v1"),
            (
                "https://example.test/v1///chat/completions///",
                "https://example.test/v1",
            ),
            ("http://[::1]:8080/chat/completions", "http://[::1]:8080"),
            ("https://chat/completions///", "https://chat/completions"),
            (
                "https://example.test/chat/completions/@team/",
                "https://example.test/chat/completions/@team",
            ),
        ] {
            assert_eq!(
                compatible_base_url(url, ApiType::Completions).unwrap(),
                expected
            );
        }
    }

    // 別プロトコルのエンドポイント末尾の拒否
    #[test]
    fn rejects_mismatched_endpoint_suffixes() {
        for (endpoint_type, endpoint) in [
            (
                ApiType::Completions,
                "https://private-marker.test/v1/chat/completions",
            ),
            (
                ApiType::Responses,
                "https://private-marker.test/v1/responses///",
            ),
            (
                ApiType::Anthropic,
                "https://private-marker.test/v1/messages/",
            ),
        ] {
            for &api_type in ApiType::value_variants() {
                if api_type != endpoint_type {
                    let error = compatible_base_url(endpoint, api_type).unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        "LLM_API_URL endpoint does not match LLM_API_TYPE"
                    );
                }
            }
        }
    }

    // 不正な接続先と環境変数展開の拒否と入力非表示
    #[test]
    fn rejects_invalid_compatible_urls_without_echoing_input() {
        for url in [
            "ftp://private-marker.test/v1",
            "private-marker.test/v1",
            "https:///private-marker",
            "https://user:private-marker@example.test/v1",
            "https://example.test/v1?private-marker",
            "https://example.test/v1#private-marker",
            "https://example.test/v1/private marker",
            "https://example.test/v1/private\u{a0}marker",
            "https://example.test/v1/private\u{7f}marker",
            "https://example.test\\private-marker/v1",
            "https://example.test/${SENTINEL_PROVIDER_API_KEY}/private-marker",
        ] {
            let error = compatible_base_url(url, ApiType::Completions).unwrap_err();
            assert_eq!(
                error.to_string(),
                "LLM_API_URL must be an HTTP(S) base URL or matching API endpoint without credentials, a query, a fragment, or substitutions"
            );
        }
    }

    // 互換設定のURLとモデルIDにも共通の設定置換禁止
    #[test]
    fn rejects_config_substitutions_in_compatible_settings() {
        for (url, id) in [
            (
                "https://example.test/{file:private-marker}",
                "team/reviewer",
            ),
            ("https://example.test/v1", "team/{env:private-marker}"),
        ] {
            let error = Config::new(
                None,
                None,
                LlmOptions {
                    url: Some(url),
                    model_id: Some(id),
                    ..Default::default()
                },
                None,
            )
            .err()
            .expect("config substitution accepted");
            assert_eq!(
                error.to_string(),
                "OpenCode config substitutions are not supported; use the provider's native env field for authentication"
            );
        }
    }

    // インラインのプロバイダー指定からの隔離設定生成の確認
    #[test]
    fn builds_fixed_isolated_config_from_inline_providers() {
        let model = "acme.ai_1-test/account/model#high";
        let providers = json!({
            "ignored": {"settings": {"baseURL": "{file:ignored}"}},
            "acme.ai_1-test": {
                "env": ["ACME_API_KEY", "ACME_TOKEN"],
                "settings": {"baseURL": "https://example.test/v1"},
            },
        });
        let content = Config::isolated(model, &providers.to_string(), false).unwrap();
        let isolated: Value = serde_json::from_str(&content).unwrap();

        // 指定モデルと選択プロバイダーの保持
        assert_eq!(isolated["model"], model);
        assert_eq!(
            isolated["providers"],
            json!({"acme.ai_1-test": providers["acme.ai_1-test"]})
        );

        // 権限と機能を制限する固定設定の検証
        assert_eq!(isolated.as_object().unwrap().len(), 11);
        let deny = json!([{"action":"*", "resource":"*", "effect":"deny"}]);
        assert_eq!(isolated["permissions"], deny);
        assert_eq!(isolated["default_agent"], "sentinel");
        assert_eq!(
            isolated["agents"],
            json!({"sentinel": {"mode":"primary", "permissions": deny}})
        );
        assert_eq!(isolated["policies"].as_array().unwrap().len(), 7);
        for (index, action) in [
            "tool.use",
            "mcp.use",
            "skill.use",
            "plugin.use",
            "websearch.use",
            "provider.use",
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                isolated["policies"][index],
                json!({"action": action, "resource":"*", "effect":"deny"})
            );
        }
        assert_eq!(
            isolated["policies"][6],
            json!({"action":"provider.use", "resource":"acme.ai_1-test", "effect":"allow"})
        );
        assert_eq!(
            isolated["plugins"],
            json!([
                "-opencode.provider.ollama",
                "-opencode.provider.lmstudio",
                "-opencode.provider.vllm"
            ])
        );
        assert_eq!(isolated["share"], "disabled");
        assert_eq!(isolated["update"], "disable");
        assert_eq!(isolated["automations"], false);
        assert_eq!(isolated["snapshots"], false);
    }

    // 認証用の環境変数名の上書きと選択プロバイダー定義の補完
    #[test]
    fn adds_api_key_env_alias_only_to_the_selected_provider() {
        for (input, has_api_key, expected) in [
            (
                r#"{"p":{"env":["OLD_KEY"],"settings":{"baseURL":"https://example.test"}},"ignored":{}}"#,
                true,
                json!({"p": {"env": [PROVIDER_API_KEY_ENV], "settings": {"baseURL": "https://example.test"}}}),
            ),
            (
                r#"{"ignored":{}}"#,
                true,
                json!({"p": {"env": [PROVIDER_API_KEY_ENV]}}),
            ),
            ("{}", false, json!({})),
        ] {
            let content = Config::isolated("p/m", input, has_api_key).unwrap();
            let isolated: Value = serde_json::from_str(&content).unwrap();
            assert_eq!(isolated["providers"], expected);
        }
    }

    // 不正な設定の拒否とエラーでの入力非表示の確認
    #[test]
    fn rejects_invalid_model_and_providers_without_echoing_input() {
        for (model, providers) in [
            ("p/m", ""),
            ("p/m", "null"),
            ("p/m", "[]"),
            ("p/m", r#""private-marker""#),
            ("p/m", r#"{"p":"private-marker"}"#),
            ("p/m", r#"{"p":[]}"#),
            ("p/m", r#"{"p":{},"ignored":false}"#),
            ("p/m", "{}/* private-marker */"),
            ("p/m", r#"{"p":{},}"#),
            (
                "p/m",
                r#"{"p":{"settings":{"apiKey":"\u007benv:private-marker}"}}}"#,
            ),
            ("p/m", r#"{"p":{"{file:private-marker}":"x"}}"#),
            ("private-marker", "{}"),
            ("/m", "{}"),
            ("*/m", "{}"),
            ("p?/m", "{}"),
            ("p/", "{}"),
            ("p/m#", "{}"),
            ("p/m#one#two", "{}"),
            ("p/mo del", "{}"),
            ("p/m\0", "{}"),
            ("p/{file:private-marker}", "{}"),
        ] {
            let error = Config::isolated(model, providers, false).unwrap_err();
            assert!(!format!("{error:?}").contains("private-marker"));
        }
    }

    // プロバイダーJSONのサイズ上限の検証
    #[test]
    fn limits_inline_providers_to_64_kib() {
        let mut input = r#"{"ignored":{"name":"界"}}"#.to_owned();
        input.extend(std::iter::repeat_n(' ', PROVIDERS_LIMIT - input.len()));
        assert!(Config::isolated("p/m", &input, false).is_ok());
        input.push(' ');
        let error = Config::isolated("p/m", &input, false).unwrap_err();
        assert!(error.to_string().contains("64 KiB"));
    }

    // 一つの応答ターンを構成するイベントのテストデータ
    const START: &str = concat!(
        r#"{"type":"step_start","sessionID":"ses_1","part":{"sessionID":"ses_1","messageID":"msg_1","type":"step-start"}}"#,
        "\n"
    );
    const TEXT: &str = concat!(
        r#"{"type":"text","sessionID":"ses_1","part":{"sessionID":"ses_1","messageID":"msg_1","type":"text","text":"assistant text"}}"#,
        "\n"
    );
    const STOP: &str = concat!(
        r#"{"type":"step_finish","sessionID":"ses_1","part":{"sessionID":"ses_1","messageID":"msg_1","type":"step-finish","reason":"stop"}}"#,
        "\n"
    );
    // OpenCode v2.4.2 の Responses フィクスチャで確認した再試行通知
    const RETRY: &str = concat!(
        r#"{"type":"retry","timestamp":2,"sessionID":"ses_1","messageID":"msg_1","attempt":2,"nextRetryAt":2002,"error":{"type":"provider.rate-limit","message":"private-marker","status":429}}"#,
        "\n"
    );

    fn stop_with_tokens(tokens: Value) -> String {
        let mut event: Value = serde_json::from_str(STOP).unwrap();
        event["part"]["tokens"] = tokens;
        format!("{event}\n")
    }

    #[test]
    fn collects_usage_only_from_valid_unique_completed_steps() {
        let first = stop_with_tokens(json!({
            "input": 9, "output": 2, "reasoning": 5, "cache": {"read": 6, "write": 4},
        }));
        let second = first
            .replace("msg_1", "msg_2")
            .replace("\"stop\"", "\"error\"");
        let zero = stop_with_tokens(json!({
            "input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0},
        }));
        let malformed = stop_with_tokens(json!({
            "input": 9, "output": -1, "reasoning": 5, "cache": {"read": 6, "write": 4},
        }));
        let mismatched = first.replacen("ses_1", "unmatched", 1);
        let incomplete = first.replace("msg_1", "msg_3");
        let ignored = format!("{STOP}{zero}{malformed}{mismatched}");
        assert_eq!(
            reported_usage(ignored.as_bytes()),
            Some(TokenUsage::default())
        );
        let stdout = format!("{ignored}{first}{second}{first}{}", incomplete.trim_end());
        assert_eq!(
            reported_usage(stdout.as_bytes()),
            Some(TokenUsage {
                input: 18,
                cache: 20,
                output: 14,
            })
        );

        let stdout = format!("{START}{TEXT}{malformed}");
        assert_eq!(
            parse_output(stdout.as_bytes(), Output::Text).unwrap(),
            "assistant text"
        );

        let max_input = stop_with_tokens(json!({
            "input": u64::MAX, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0},
        }));
        assert_eq!(
            reported_usage(format!("{max_input}{second}").as_bytes()),
            None
        );
        let cache_overflow = stop_with_tokens(json!({
            "input": 0, "output": 0, "reasoning": 0, "cache": {"read": u64::MAX, "write": 1},
        }));
        assert_eq!(reported_usage(cache_overflow.as_bytes()), None);
    }

    // 通信中、終了待ち、異常終了のいずれでも応答を返さず安全な診断だけを残す
    #[cfg(unix)]
    #[test]
    fn captures_only_safe_diagnostics_on_timeout_or_failure() {
        let stop = stop_with_tokens(json!({
            "input": 7, "output": 2, "reasoning": 3, "cache": {"read": 2, "write": 1},
        }));
        let output = format!("{START}{RETRY}{TEXT}{stop}");
        for (command, cause) in [
            ("exec /bin/sleep 10", "timed out during communication"),
            (
                "exec /bin/sleep 10 >/dev/null",
                "timed out waiting for process exit",
            ),
            ("exit 7", "failed (exit code 7)"),
        ] {
            let script = format!(r#"printf '%s' "$1"; printf '%s' private-stderr >&2; {command}"#);
            let token_usage = Mutex::new(Some(TokenUsage::default()));
            let error = capture_review(
                Exec::cmd("/bin/sh")
                    .args(["-c", &script, "fixture", &output])
                    .stdin(Redirection::Null),
                Duration::from_secs(1),
                Output::Text,
                &token_usage,
            )
            .unwrap_err();
            assert_eq!(
                format!("{error:#}"),
                format!(
                    "OpenCode stdout events: step_start=1, text=1, step_finish=1, \
                     tool_use=0, retry=1, error=0; last retry/error class=provider.rate-limit: OpenCode review {cause}"
                )
            );
            assert_eq!(
                token_usage.into_inner().unwrap(),
                Some(TokenUsage {
                    input: 7,
                    cache: 3,
                    output: 5,
                })
            );
        }
    }

    // 未知の種類やエラー分類、改行前に途切れた末尾を非表示にする
    #[test]
    fn summarizes_only_complete_events_and_allow_listed_classes() {
        let unknown = r#"{"type":"private-kind","error":{"type":"provider.transport"}}"#;
        let error =
            r#"{"type":"error","error":{"type":"private-class","message":"private-marker"}}"#;
        let output = format!("{RETRY}{unknown}\n{error}\n{}", RETRY.trim_end());
        assert_eq!(
            summarize_events(output.as_bytes()),
            "OpenCode stdout events: step_start=0, text=0, step_finish=0, \
             tool_use=0, retry=1, error=1; last retry/error class=other"
        );
    }

    // 完了通知後の補完を含むテキストの結合確認
    #[test]
    fn collects_plain_text_from_one_completed_step() {
        let more = TEXT.replace("assistant text", " more");
        for output in [
            format!("{START}{TEXT}{more}{STOP}"),
            format!("{START}{TEXT}{STOP}{more}"),
        ] {
            assert_eq!(
                parse_output(output.as_bytes(), Output::Text).unwrap(),
                "assistant text more"
            );
        }
        let output = format!("{START}{STOP}{TEXT}");
        assert_eq!(
            parse_output(output.as_bytes(), Output::Text).unwrap(),
            "assistant text"
        );
    }

    fn submission_event(input: Value) -> String {
        format!(
            "{}\n",
            json!({
                "type": "tool_use", "sessionID": "ses_1",
                "part": {
                    "type": "tool", "sessionID": "ses_1", "messageID": "msg_1",
                    "tool": review_tool::NAME, "state": { "status": "completed", "input": input },
                },
            })
        )
    }

    #[cfg(unix)]
    #[test]
    fn retains_usage_from_an_invalid_submission_and_its_retry() {
        let token_usage = Mutex::new(Some(TokenUsage::default()));
        let stop = stop_with_tokens(json!({
            "input": 4, "output": 2, "reasoning": 3, "cache": {"read": 1, "write": 0},
        }));
        let run = |stdout: &str| {
            capture_review(
                Exec::cmd("/bin/sh")
                    .args(["-c", r#"printf '%s' "$1""#, "fixture", stdout])
                    .stdin(Redirection::Null),
                Duration::from_secs(5),
                Output::Review,
                &token_usage,
            )
        };
        assert!(
            run(&format!("{START}{stop}"))
                .unwrap_err()
                .is::<InvalidSubmission>()
        );

        let tool = submission_event(json!({"findings": []}));
        let retry = format!("{START}{tool}{stop}").replace("ses_1", "ses_2");
        assert_eq!(run(&retry).unwrap(), r#"{"findings":[]}"#);
        assert_eq!(
            token_usage.into_inner().unwrap(),
            Some(TokenUsage {
                input: 8,
                cache: 2,
                output: 10,
            })
        );
    }

    #[test]
    fn takes_the_review_from_the_completed_tool_and_not_the_chat_text() {
        let tool = submission_event(json!({"findings":[]}));
        let finish = STOP.replace("\"stop\"", "\"tool-calls\"");
        let followup = format!("{START}{TEXT}{STOP}").replace("msg_1", "msg_2");
        for output in [
            format!("{START}{tool}{finish}{followup}"),
            format!("{START}{finish}{followup}{tool}"),
        ] {
            assert_eq!(
                parse_output(output.as_bytes(), Output::Review).unwrap(),
                r#"{"findings":[]}"#,
            );
            assert!(parse_output(output.as_bytes(), Output::Text).is_err());
        }
    }

    #[test]
    fn discards_tool_results_from_a_retried_attempt() {
        let stale = submission_event(json!({"findings":[], "stale":true}));
        let tool = submission_event(json!({"findings":[]})).replace("msg_1", "msg_2");
        let finish = STOP.replace("\"stop\"", "\"tool-calls\"");
        let failed = STOP.replace("\"stop\"", "\"error\"");
        let start = START.replace("msg_1", "msg_2");
        let done = finish.replace("msg_1", "msg_2");
        let followup = format!("{START}{STOP}").replace("msg_1", "msg_3");
        for output in [
            format!("{START}{RETRY}{start}{stale}{failed}{tool}{done}{followup}"),
            format!("{START}{stale}{stale}{RETRY}{start}{failed}{tool}{done}{followup}"),
        ] {
            assert_eq!(
                parse_output(output.as_bytes(), Output::Review).unwrap(),
                r#"{"findings":[]}"#,
            );
        }
    }

    #[test]
    fn rejects_missing_duplicate_foreign_and_incomplete_tool_submissions() {
        let tool = submission_event(json!({"findings":[]}));
        let bad_input = submission_event(json!({"findings":[], "private-field":true}));
        let finish = STOP.replace("\"stop\"", "\"tool-calls\"");
        let followup = format!("{START}{STOP}").replace("msg_1", "msg_2");
        for output in [
            format!("{START}{TEXT}{STOP}"),
            format!("{START}{tool}{tool}{STOP}"),
            format!("{START}{bad_input}{STOP}"),
            format!(
                "{START}{}{STOP}",
                tool.replace(review_tool::NAME, "private-tool")
            ),
            format!("{START}{}{STOP}", tool.replace("msg_1", "private-id")),
            format!(
                "{START}{}{STOP}",
                tool.replace("\"completed\"", "\"error\"")
            ),
            format!("{START}{tool}{finish}"),
            format!(
                "{START}{tool}{finish}{followup}{}",
                tool.replace("msg_1", "msg_2")
            ),
        ] {
            let error = parse_output(output.as_bytes(), Output::Review).unwrap_err();
            assert!(!format!("{error:?}").contains("private-"));
        }
    }

    // 同じメッセージでの再開と別メッセージでの再試行の両方で最終応答だけを取得する
    #[test]
    fn collects_only_the_successful_attempt_after_retries() {
        let partial = TEXT.replace("assistant text", "unfinished text");
        let interrupted = RETRY
            .replace("provider.rate-limit", "provider.invalid-output")
            .replace("429", "502");
        let fresh = [START, TEXT, STOP].concat().replace("msg_1", "msg_2");
        let retry_again = interrupted.replace(r#""attempt":2"#, r#""attempt":3"#);
        for output in [
            format!("{START}{RETRY}{TEXT}{STOP}"),
            format!("{START}{RETRY}{STOP}{TEXT}"),
            format!("{START}{partial}{interrupted}{fresh}"),
            format!("{START}{RETRY}{partial}{retry_again}{fresh}"),
        ] {
            assert_eq!(
                parse_output(output.as_bytes(), Output::Text).unwrap(),
                "assistant text"
            );
        }
    }

    // OpenCode v2.4.2 の reconcile に基づく、再試行前の応答が後から届く順序
    #[test]
    fn discards_reconciled_output_from_a_retired_message() {
        let retry = RETRY
            .replace("provider.rate-limit", "provider.invalid-output")
            .replace("429", "502");
        let [start, text, stop] = [START, TEXT, STOP].map(|event| event.replace("msg_1", "msg_2"));
        let text = text.replace("assistant text", r#"{\"findings\":[]}"#);
        let failed_finish = STOP.replace(r#""reason":"stop""#, r#""reason":"error""#);
        for output in [
            format!("{START}{retry}{start}{TEXT}{failed_finish}{text}{stop}"),
            format!("{START}{retry}{start}{text}{stop}{TEXT}{failed_finish}"),
        ] {
            assert_eq!(
                parse_output(output.as_bytes(), Output::Text).unwrap(),
                r#"{"findings":[]}"#
            );
        }
    }

    // 失敗したメッセージ以外の再出力や古い stop の拒否と、診断の非表示範囲を確認する
    #[test]
    fn rejects_unrelated_replay_with_sanitized_event_details() {
        let [start, text, stop] = [START, TEXT, STOP].map(|event| event.replace("msg_1", "msg_2"));
        for (event, kind, reason) in [
            (
                TEXT.replace("msg_1", "private-message"),
                "text",
                "mismatched message ID",
            ),
            (
                TEXT.replace("ses_1", "private-session"),
                "text",
                "mismatched session ID",
            ),
            (
                TEXT.replacen("ses_1", "private-session", 1),
                "text",
                "mismatched session ID",
            ),
            (STOP.to_owned(), "step_finish", "mismatched message ID"),
            (
                TEXT.replace(r#""text":"assistant text""#, r#""text":false"#),
                "text",
                "unsupported or malformed event",
            ),
        ] {
            let output = format!("{START}{RETRY}{start}{text}{event}{stop}");
            let error = parse_output(output.as_bytes(), Output::Text).unwrap_err();
            assert_eq!(
                format!("{error:?}"),
                format!("OpenCode review event at line 5 ({kind}): {reason}")
            );
        }

        let error = parse_output(RETRY.as_bytes(), Output::Text).unwrap_err();
        assert_eq!(
            format!("{error:?}"),
            "OpenCode review event at line 1 (retry): retry before step_start"
        );

        let unknown = r#"{"type":"private-event","error":{"message":"private-payload"}}"#;
        let output = format!("{START}{unknown}\n{TEXT}{STOP}");
        let error = parse_output(output.as_bytes(), Output::Text).unwrap_err();
        assert_eq!(
            format!("{error:?}"),
            "OpenCode review event at line 2 (unknown): unsupported or malformed event"
        );
    }

    // 所属が違う再試行、再試行後の未完了、古いメッセージの混入を拒否する
    #[test]
    fn rejects_invalid_or_unfinished_retries() {
        let fresh = [START, TEXT, STOP].concat().replace("msg_1", "msg_2");
        let foreign = fresh.replace("ses_1", "ses_2");
        let new_start = START.replace("msg_1", "msg_2");
        let new_retry = RETRY
            .replace("msg_1", "msg_2")
            .replace(r#""attempt":2"#, r#""attempt":3"#);
        for output in [
            format!("{RETRY}{START}{TEXT}{STOP}"),
            format!("{START}{}{TEXT}{STOP}", RETRY.replace("ses_1", "ses_2")),
            format!("{START}{}{TEXT}{STOP}", RETRY.replace("msg_1", "msg_2")),
            format!(
                "{START}{}{TEXT}{STOP}",
                RETRY.replace(r#""attempt":2"#, r#""attempt":0"#)
            ),
            format!(
                "{START}{}{TEXT}{STOP}",
                RETRY.replace(r#""timestamp":2,"#, "")
            ),
            format!(
                "{START}{}{TEXT}{STOP}",
                RETRY.replace(r#""error":{"#, r#""part":null,"error":{"#)
            ),
            format!("{START}{RETRY}{RETRY}{TEXT}{STOP}"),
            format!("{START}{TEXT}{STOP}{RETRY}{fresh}"),
            format!("{START}{TEXT}{RETRY}{STOP}"),
            format!("{START}{RETRY}{TEXT}"),
            format!("{START}{RETRY}{foreign}"),
            format!("{START}{RETRY}{START}{TEXT}{STOP}"),
            format!(
                "{START}{RETRY}{new_start}{TEXT}{}",
                STOP.replace("msg_1", "msg_2")
            ),
            format!("{START}{RETRY}{new_start}{new_retry}{START}{TEXT}{STOP}"),
            format!("{START}{RETRY}{TEXT}{fresh}"),
        ] {
            let error = parse_output(output.as_bytes(), Output::Text).unwrap_err();
            assert!(!format!("{error:?}").contains("private-marker"));
        }
    }

    // 不正または未完了のイベント列の拒否確認
    #[test]
    fn rejects_invalid_or_incomplete_event_streams() {
        assert!(parse_output(b"\xff", Output::Text).is_err());
        for output in [
            format!("{START}{TEXT}"),
            format!("{START}{STOP}"),
            format!("{START}{}{STOP}", TEXT.replace("assistant text", " ")),
            format!("{TEXT}{STOP}"),
            format!("{START}{TEXT}{START}{STOP}"),
            format!("{START}{TEXT}{STOP}{START}{TEXT}{STOP}"),
            format!("{START}{TEXT}{STOP}{STOP}"),
            format!("{START}{TEXT}{STOP}{}", TEXT.replace("msg_1", "msg_2")),
            format!("{START}{TEXT}{}", STOP.replace("msg_1", "msg_2")),
            format!("{START}{}{STOP}", TEXT.replace("ses_1", "ses_2")),
            format!("{START}{}{STOP}", TEXT.replacen("ses_1", "ses_2", 1)),
            format!("{START}{TEXT}{}", STOP.replace("stop", "length")),
            format!(
                "{START}{}{STOP}",
                TEXT.replace("\"assistant text\"", "true")
            ),
            format!(
                "{START}{}{STOP}",
                TEXT.replacen(r#""type":"text""#, r#""type":"step_start""#, 1)
            ),
            format!(
                "[\"step_start\",\"ses_1\",{{\"sessionID\":\"ses_1\",\"messageID\":\"msg_1\",\"type\":\"step-start\"}}]\n{TEXT}{STOP}"
            ),
            format!("{START}{TEXT}private-marker\n{STOP}"),
        ] {
            let error = parse_output(output.as_bytes(), Output::Text).unwrap_err();
            assert!(!format!("{error:?}").contains("private-marker"));
        }

        // 再試行の途中でも未対応イベントを拒否し、入力内容をエラーに含めない
        for kind in [
            "tool_use",
            "error",
            "background_wait",
            "retry",
            "reasoning",
            "unknown",
        ] {
            let event = json!({"type": kind, "error": {"message": "private-marker"}});
            let output = format!("{START}{RETRY}{event}\n{TEXT}{STOP}");
            let error = parse_output(output.as_bytes(), Output::Text).unwrap_err();
            assert!(!format!("{error:?}").contains("private-marker"));
        }
    }
}
