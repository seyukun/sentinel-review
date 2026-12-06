use std::io::{self, BufRead, Read as _, Write};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::review::{Category, Review};

pub(crate) const SERVER: &str = "sentinel";
pub(crate) const NAME: &str = "sentinel_submit_review";
const TOOL: &str = "submit_review";
const PROTOCOL_VERSION: &str = "2025-11-25";
const RECORD_LIMIT: usize = 1024 * 1024;
const SCHEMA: &str = include_str!("../prompts/review-tool.json");
const INVALID_REVIEW: &str =
    "Provide findings matching the review tool schema, with category and severity in each label.";

pub(crate) fn normalize(mut input: Value) -> Result<String> {
    let findings = input
        .get_mut("findings")
        .and_then(Value::as_array_mut)
        .context(INVALID_REVIEW)?;
    for finding in findings {
        let finding = finding.as_object_mut().context(INVALID_REVIEW)?;
        let Some(Value::Object(mut label)) = finding.remove("label") else {
            return Err(anyhow!(INVALID_REVIEW));
        };
        ensure!(label.len() == 2, INVALID_REVIEW);

        // 成果物用の旧分類名はツール入力では受理しない。
        let category = label.get("category").context(INVALID_REVIEW)?;
        ensure!(
            Category::deserialize(category)
                .and_then(serde_json::to_value)
                .is_ok_and(|canonical| &canonical == category),
            INVALID_REVIEW
        );
        for key in ["category", "severity"] {
            let value = label.remove(key).context(INVALID_REVIEW)?;
            ensure!(finding.insert(key.into(), value).is_none(), INVALID_REVIEW);
        }
    }

    let review = Review::parse(&input.to_string()).map_err(|_| anyhow!(INVALID_REVIEW))?;
    serde_json::to_string(&review).map_err(|_| anyhow!(INVALID_REVIEW))
}

pub(crate) fn serve() -> Result<()> {
    serve_records(io::stdin().lock(), io::stdout().lock())
}

fn serve_records(mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let schema =
        serde_json::from_str(SCHEMA).map_err(|_| anyhow!("Invalid review tool schema."))?;
    let mut record = Vec::new();
    loop {
        record.clear();
        // JSON本体の上限とは別に、末尾のCRLFを許容する。
        let read = input
            .by_ref()
            .take((RECORD_LIMIT + 2) as u64)
            .read_until(b'\n', &mut record)
            .map_err(|_| anyhow!("Could not read review tool input."))?;
        if read == 0 {
            return Ok(());
        }
        let payload = record
            .strip_suffix(b"\n")
            .map_or(record.as_slice(), |line| {
                line.strip_suffix(b"\r").unwrap_or(line)
            });
        let oversized = payload.len() > RECORD_LIMIT;
        let response = if oversized {
            Some(rpc_error(None, -32700, "Input record exceeds 1 MiB."))
        } else {
            match serde_json::from_slice(payload) {
                Ok(request) => respond(request, &schema),
                Err(_) => Some(rpc_error(None, -32700, "Parse error.")),
            }
        };
        if let Some(response) = response {
            writeln!(output, "{response}")
                .and_then(|_| output.flush())
                .map_err(|_| anyhow!("Could not write review tool response."))?;
        }
        if oversized {
            // 上限超過時は、残りの入力を読み込まずに終了する。
            return Ok(());
        }
    }
}

fn respond(request: Value, schema: &Value) -> Option<Value> {
    let invalid = || Some(rpc_error(None, -32600, "Invalid request."));
    let Value::Object(mut request) = request else {
        return invalid();
    };
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return invalid();
    }
    if request.contains_key("result") || request.contains_key("error") {
        return None;
    }
    let Some(Value::String(method)) = request.remove("method") else {
        return invalid();
    };
    let id = request.remove("id")?;
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return invalid();
    }
    let mut params = match request.remove("params") {
        Some(Value::Object(params)) => params,
        None => Map::new(),
        _ => {
            return Some(rpc_error(
                Some(id),
                -32602,
                "Expected request parameters as an object.",
            ));
        }
    };

    let result = match method.as_str() {
        "initialize" => {
            if !params.get("protocolVersion").is_some_and(Value::is_string) {
                return Some(rpc_error(
                    Some(id),
                    -32602,
                    "Expected an initialize protocolVersion.",
                ));
            }
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER, "version": env!("CARGO_PKG_VERSION")},
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({
            "tools": [{
                "name": TOOL,
                "description": "Submit the completed review of the supplied patch. Submit an empty findings array if there are no findings.",
                "inputSchema": schema,
            }],
        }),
        "tools/call" => {
            if params.get("name").and_then(Value::as_str) != Some(TOOL) {
                return Some(rpc_error(
                    Some(id),
                    -32602,
                    "Expected the submit_review tool.",
                ));
            }
            let input = params.remove("arguments").unwrap_or(Value::Null);
            let (text, is_error) = if normalize(input).is_ok() {
                ("Review received.", false)
            } else {
                (INVALID_REVIEW, true)
            };
            json!({"content": [{"type": "text", "text": text}], "isError": is_error})
        }
        _ => return Some(rpc_error(Some(id), -32601, "Method not found.")),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn rpc_error(id: Option<Value>, code: i32, message: &str) -> Value {
    let mut response = json!({"jsonrpc": "2.0", "error": {"code": code, "message": message}});
    if let Some(id) = id {
        response["id"] = id;
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submission() -> Value {
        json!({"findings": [{
            "label": {"category": "bug", "severity": "medium"},
            "file": "src/cache.rs",
            "line": 7,
            "title": "Cache hits skip validation.",
            "description": "The new early return on a cache hit skips validation, so callers can get stale data.",
            "evidence": "The hit branch returns before validate().",
            "suggestion": {"code": "    validate(&entry)?;\n    return Ok(entry);", "start_line": 6},
        }]})
    }

    #[test]
    fn flattens_labels_and_preserves_code_and_prose_fields() {
        let input = submission();
        let original = &input["findings"][0];
        let review: Value = serde_json::from_str(&normalize(input.clone()).unwrap()).unwrap();
        assert_eq!(
            review,
            json!({"findings": [{
                "category": "bug", "severity": "medium", "file": original["file"],
                "line": original["line"], "title": original["title"],
                "description": original["description"], "evidence": original["evidence"],
                "suggestion": original["suggestion"],
            }]})
        );
        assert!(normalize(review).is_err());
        assert_eq!(
            normalize(json!({"findings": []})).unwrap(),
            r#"{"findings":[]}"#
        );
    }

    #[test]
    fn rejects_invalid_labels_and_required_fields() {
        for label in [
            Value::Null,
            json!({"category": "bug"}),
            json!({"category": "bug", "severity": "medium", "extra": true}),
            json!({"category": "correctness", "severity": "medium"}),
            json!({"category": "bug", "severity": "Medium"}),
        ] {
            let mut input = submission();
            input["findings"][0]["label"] = label;
            assert!(normalize(input).is_err());
        }
        for (key, value) in [
            ("severity", json!("medium")),
            ("line", json!(0)),
            ("description", json!(" ")),
            ("extra", json!(true)),
        ] {
            let mut input = submission();
            input["findings"][0][key] = value;
            assert!(normalize(input).is_err());
        }
    }

    #[test]
    fn drops_invalid_or_prose_suggestions() {
        for suggestion in [
            json!("Validate the cache hit."),
            json!({"code": "", "start_line": 0}),
        ] {
            let mut input = submission();
            input["findings"][0]["suggestion"] = suggestion;
            let review: Value = serde_json::from_str(&normalize(input).unwrap()).unwrap();
            assert!(review["findings"][0].get("suggestion").is_none());
        }
    }

    #[test]
    fn serves_only_the_review_tool_and_returns_redacted_receipts() {
        let requests = [
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"},
            }}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": TOOL, "arguments": submission()}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": TOOL, "arguments": submission()}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": TOOL, "arguments": {"private": "payload"}}}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "unsupported/private"}),
            json!({"jsonrpc": "2.0", "id": "ping", "method": "ping"}),
        ];
        let input = requests.map(|request| request.to_string()).join("\n");
        let mut output = Vec::new();
        serve_records(input.as_bytes(), &mut output).unwrap();
        let output = std::str::from_utf8(&output).unwrap();
        assert!(!output.contains("private") && !output.contains("src/cache.rs"));
        let replies: Vec<Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 6);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
        let tools = replies[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(
            format!("{SERVER}_{}", tools[0]["name"].as_str().unwrap()),
            NAME
        );
        assert_eq!(
            tools[0]["inputSchema"]["properties"]["findings"]["type"],
            "array"
        );
        assert_eq!(
            replies[2]["result"],
            json!({"content": [{"type": "text", "text": "Review received."}], "isError": false})
        );
        assert_eq!(replies[3]["result"]["isError"], true);
        assert_eq!(replies[4]["error"]["code"], -32601);
        assert_eq!(
            replies[5],
            json!({"jsonrpc": "2.0", "id": "ping", "result": {}})
        );
    }

    #[test]
    fn accepts_the_limit_and_stops_on_an_oversized_record() {
        let ping = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let mut input = ping.to_vec();
        input.resize(RECORD_LIMIT, b' ');
        input.extend_from_slice(b"\r\n");
        input.resize(input.len() + RECORD_LIMIT + 3, b'x');
        input.extend_from_slice(b"\n");
        input.extend_from_slice(ping);

        let mut output = Vec::new();
        serve_records(input.as_slice(), &mut output).unwrap();
        let mut replies = std::str::from_utf8(&output).unwrap().lines();
        assert_eq!(
            serde_json::from_str::<Value>(replies.next().unwrap()).unwrap()["result"],
            json!({})
        );
        assert_eq!(
            serde_json::from_str::<Value>(replies.next().unwrap()).unwrap(),
            json!({"jsonrpc": "2.0", "error": {"code": -32700, "message": "Input record exceeds 1 MiB."}})
        );
        assert!(replies.next().is_none());
    }
}
