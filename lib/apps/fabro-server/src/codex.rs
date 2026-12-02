//! Read-only integration with the local Codex Desktop app-server.
//!
//! Transcript text is inspected in memory and is never returned, persisted, or
//! logged. Only board metadata leaves this module.

use std::collections::HashMap;
use std::ffi::OsString;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use fabro_api::types::{
    CodexBlockedReason, CodexBlockedThread, CodexBlockedThreadSource, CodexBlockedThreadsResponse,
    CodexBlockedThreadsResponseUnavailableReason,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time;

const RECONCILE_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_THREADS: usize = 200;
const MAX_PAGES: usize = 5;

pub(crate) type BlockedThreadsResponse = CodexBlockedThreadsResponse;
pub(crate) type UnavailableReason = CodexBlockedThreadsResponseUnavailableReason;

pub(crate) fn unavailable(reason: UnavailableReason) -> BlockedThreadsResponse {
    BlockedThreadsResponse {
        available:          false,
        unavailable_reason: Some(reason),
        data:               Vec::new(),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub(crate) enabled:              bool,
    pub(crate) binary:               OsString,
    pub(crate) deep_links_supported: bool,
    child_environment:               Vec<(OsString, OsString)>,
}

impl Settings {
    pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let enabled = lookup("FABRO_CODEX_INTEGRATION").as_deref() == Some("1");
        let binary = lookup("FABRO_CODEX_BIN")
            .map(OsString::from)
            .unwrap_or_else(|| OsString::from("codex"));
        let deep_links_supported = match lookup("FABRO_CODEX_DEEP_LINKS").as_deref() {
            Some("1") => true,
            Some("0") => false,
            _ => cfg!(target_os = "macos"),
        };
        let child_environment = [
            "PATH",
            "HOME",
            "USER",
            "TMPDIR",
            "LANG",
            "LC_ALL",
            "CODEX_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
            "SYSTEMROOT",
        ]
        .into_iter()
        .filter_map(|name| lookup(name).map(|value| (OsString::from(name), OsString::from(value))))
        .collect();
        Self {
            enabled,
            binary,
            deep_links_supported,
            child_environment,
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("Codex app-server is unavailable")]
    Spawn(#[source] std::io::Error),
    #[error("Codex app-server transport failed")]
    Transport(#[source] std::io::Error),
    #[error("Codex app-server returned malformed protocol data")]
    Protocol,
}

pub(crate) async fn reconcile(settings: &Settings) -> BlockedThreadsResponse {
    match time::timeout(RECONCILE_TIMEOUT, reconcile_inner(settings)).await {
        Ok(Ok(data)) => BlockedThreadsResponse {
            available: true,
            unavailable_reason: None,
            data,
        },
        Ok(Err(_)) | Err(_) => unavailable(UnavailableReason::AppServerUnavailable),
    }
}

async fn reconcile_inner(settings: &Settings) -> Result<Vec<CodexBlockedThread>, Error> {
    let mut rpc = StdioRpc::spawn(settings).await?;
    reconcile_rpc(&mut rpc, settings.deep_links_supported).await
}

#[async_trait]
trait Rpc {
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Error>;
    async fn notify(&mut self, method: &str, params: Value) -> Result<(), Error>;
}

struct StdioRpc {
    _child:  Child,
    stdin:   ChildStdin,
    lines:   Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl StdioRpc {
    async fn spawn(settings: &Settings) -> Result<Self, Error> {
        let mut command = Command::new(&settings.binary);
        command
            .arg("app-server")
            .arg("--listen")
            .arg("stdio://")
            .env_clear()
            .envs(settings.child_environment.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(Error::Spawn)?;
        let stdin = child.stdin.take().ok_or(Error::Protocol)?;
        let stdout = child.stdout.take().ok_or(Error::Protocol)?;
        Ok(Self {
            _child: child,
            stdin,
            lines: BufReader::new(stdout).lines(),
            next_id: 1,
        })
    }

    async fn send(&mut self, message: &Value) -> Result<(), Error> {
        let mut encoded = serde_json::to_vec(message).map_err(|_| Error::Protocol)?;
        encoded.push(b'\n');
        self.stdin
            .write_all(&encoded)
            .await
            .map_err(Error::Transport)?;
        self.stdin.flush().await.map_err(Error::Transport)
    }
}

#[async_trait]
impl Rpc for StdioRpc {
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Error> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "id": id, "method": method, "params": params }))
            .await?;

        while let Some(line) = self.lines.next_line().await.map_err(Error::Transport)? {
            let message: Value = serde_json::from_str(&line).map_err(|_| Error::Protocol)?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if message.get("error").is_some() {
                return Err(Error::Protocol);
            }
            return message.get("result").cloned().ok_or(Error::Protocol);
        }
        Err(Error::Protocol)
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), Error> {
        self.send(&json!({ "method": method, "params": params }))
            .await
    }
}

async fn reconcile_rpc(
    rpc: &mut impl Rpc,
    deep_links_supported: bool,
) -> Result<Vec<CodexBlockedThread>, Error> {
    rpc.call(
        "initialize",
        json!({
            "clientInfo": {
                "name": "fabro",
                "title": "Fabro Runs board",
                "version": env!("CARGO_PKG_VERSION")
            },
            "capabilities": { "experimentalApi": true }
        }),
    )
    .await?;
    rpc.notify("initialized", json!({})).await?;

    let mut cursor = Value::Null;
    let mut threads_by_id = HashMap::<String, ThreadSummary>::new();
    for _ in 0..MAX_PAGES {
        let result = rpc
            .call(
                "thread/list",
                json!({
                    "cursor": cursor,
                    "limit": 100,
                    "archived": false,
                    "currentAccountOnly": true
                }),
            )
            .await?;
        let page = parse_thread_page(&result)?;
        for thread in page.data {
            let replace = threads_by_id
                .get(&thread.id)
                .is_none_or(|current| thread.updated > current.updated);
            if replace {
                threads_by_id.insert(thread.id.clone(), thread);
            }
            if threads_by_id.len() >= MAX_THREADS {
                break;
            }
        }
        if threads_by_id.len() >= MAX_THREADS {
            break;
        }
        let Some(next_cursor) = page.next_cursor else {
            break;
        };
        cursor = Value::String(next_cursor);
    }

    let mut threads: Vec<_> = threads_by_id.into_values().collect();
    threads.sort_by(|left, right| right.updated.cmp(&left.updated));
    let mut blocked = Vec::new();
    for thread in threads {
        let result = rpc
            .call(
                "thread/turns/list",
                json!({
                    "threadId": thread.id,
                    "cursor": null,
                    "limit": 1,
                    "sortDirection": "desc",
                    "itemsView": "full"
                }),
            )
            .await?;
        if latest_message_requests_reply(&result)? {
            let open_url = deep_links_supported
                .then(|| deep_link(&thread.id))
                .flatten();
            blocked.push(CodexBlockedThread {
                thread_id: thread.id,
                title: thread.title,
                source: CodexBlockedThreadSource::Codex,
                reasons: vec![CodexBlockedReason::ReplyRequested],
                open_url,
            });
        }
    }
    Ok(blocked)
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Updated {
    Missing,
    Text(String),
    Number(i128),
}

#[derive(Clone, Debug)]
struct ThreadSummary {
    id:      String,
    title:   String,
    updated: Updated,
}

#[derive(Debug)]
struct ThreadPage {
    data:        Vec<ThreadSummary>,
    next_cursor: Option<String>,
}

fn parse_thread_page(result: &Value) -> Result<ThreadPage, Error> {
    let data = result
        .get("data")
        .and_then(Value::as_array)
        .ok_or(Error::Protocol)?;
    let threads = data
        .iter()
        .filter_map(|value| {
            let id = value.get("id")?.as_str()?.trim();
            let title = value
                .get("name")
                .or_else(|| value.get("title"))?
                .as_str()?
                .trim();
            if id.is_empty() || title.is_empty() {
                return None;
            }
            let updated = match value.get("updatedAt") {
                Some(Value::Number(number)) => number
                    .as_i64()
                    .map(i128::from)
                    .map(Updated::Number)
                    .unwrap_or(Updated::Missing),
                Some(Value::String(text)) => Updated::Text(text.clone()),
                _ => Updated::Missing,
            };
            Some(ThreadSummary {
                id: id.to_string(),
                title: title.to_string(),
                updated,
            })
        })
        .collect();
    let next_cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(ThreadPage {
        data: threads,
        next_cursor,
    })
}

fn latest_message_requests_reply(result: &Value) -> Result<bool, Error> {
    let turns = result
        .get("data")
        .and_then(Value::as_array)
        .ok_or(Error::Protocol)?;
    let Some(turn) = turns.first() else {
        return Ok(false);
    };
    let items = turn
        .get("items")
        .and_then(Value::as_array)
        .ok_or(Error::Protocol)?;
    for item in items.iter().rev() {
        match item.get("type").and_then(Value::as_str) {
            Some("userMessage") => return Ok(false),
            Some("agentMessage") if is_final_agent_message(item) => {
                return Ok(item
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(explicitly_requests_reply));
            }
            _ => {}
        }
    }
    Ok(false)
}

fn is_final_agent_message(item: &Value) -> bool {
    matches!(
        item.get("phase").and_then(Value::as_str),
        Some("final_answer" | "finalAnswer")
    )
}

fn explicitly_requests_reply(text: &str) -> bool {
    let normalized = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    [
        "please reply",
        "please respond",
        "reply with",
        "respond with",
        "let me know",
        "tell me which",
        "tell me whether",
        "need your input",
        "need your confirmation",
        "need your decision",
        "waiting for your reply",
        "waiting for your response",
        "waiting for your input",
        "would you like me to",
        "do you want me to",
        "which option do you prefer",
        "can you confirm",
        "could you confirm",
        "can you choose",
        "could you choose",
        "can you provide",
        "could you provide",
        "can you clarify",
        "could you clarify",
    ]
    .iter()
    .any(|evidence| normalized.contains(evidence))
        || normalized
            .split_inclusive('?')
            .any(|sentence| sentence.ends_with('?') && sentence.contains("may i "))
}

fn deep_link(thread_id: &str) -> Option<String> {
    (!thread_id.is_empty()
        && thread_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then(|| format!("codex://threads/{thread_id}"))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    #[derive(Default)]
    struct FakeRpc {
        calls:         Vec<(String, Value)>,
        notifications: Vec<(String, Value)>,
        results:       VecDeque<Value>,
    }

    #[async_trait]
    impl Rpc for FakeRpc {
        async fn call(&mut self, method: &str, params: Value) -> Result<Value, Error> {
            self.calls.push((method.to_string(), params));
            self.results.pop_front().ok_or(Error::Protocol)
        }

        async fn notify(&mut self, method: &str, params: Value) -> Result<(), Error> {
            self.notifications.push((method.to_string(), params));
            Ok(())
        }
    }

    fn page(threads: Value) -> Value {
        json!({ "data": threads, "nextCursor": null })
    }

    fn turns(items: Value) -> Value {
        json!({ "data": [{ "id": "turn-sanitized", "items": items }] })
    }

    fn final_reply(text: &str) -> Value {
        json!({ "type": "agentMessage", "phase": "final_answer", "text": text })
    }

    #[tokio::test]
    async fn sends_account_scoped_exact_request_shapes_and_returns_real_title() {
        let mut rpc = FakeRpc {
            results: VecDeque::from([
                json!({}),
                page(json!([{
                    "id": "thread-sanitized",
                    "name": "Choose a release window",
                    "updatedAt": 42
                }])),
                turns(json!([final_reply(
                    "Please reply with the release window."
                )])),
            ]),
            ..FakeRpc::default()
        };

        let blocked = reconcile_rpc(&mut rpc, true)
            .await
            .expect("sanitized protocol should reconcile");

        assert_eq!(
            rpc.calls[0].1["capabilities"],
            json!({ "experimentalApi": true })
        );
        assert_eq!(
            rpc.calls[1],
            (
                "thread/list".to_string(),
                json!({
                    "cursor": null,
                    "limit": 100,
                    "archived": false,
                    "currentAccountOnly": true
                })
            )
        );
        assert_eq!(
            rpc.calls[2],
            (
                "thread/turns/list".to_string(),
                json!({
                    "threadId": "thread-sanitized",
                    "cursor": null,
                    "limit": 1,
                    "sortDirection": "desc",
                    "itemsView": "full"
                })
            )
        );
        assert_eq!(blocked[0].title, "Choose a release window");
        assert_eq!(blocked[0].source, CodexBlockedThreadSource::Codex);
        assert_eq!(
            blocked[0].open_url.as_deref(),
            Some("codex://threads/thread-sanitized")
        );
    }

    #[test]
    fn classifies_only_explicit_reply_evidence() {
        for positive in [
            "Please reply with one option.",
            "May I add the notification permission? The setting is off.",
            "Let me know which path you prefer.",
            "Could you confirm the target?",
            "I need your input before continuing.",
        ] {
            assert!(explicitly_requests_reply(positive), "{positive}");
        }
        for negative in [
            "The migration is complete.",
            "What is a database transaction?",
            "I considered whether you might reply.",
            "No action is required.",
        ] {
            assert!(!explicitly_requests_reply(negative), "{negative}");
        }
    }

    #[test]
    fn newer_user_message_clears_an_older_request() {
        let response = turns(json!([
            final_reply("Please reply with one option."),
            { "type": "userMessage", "content": [{ "type": "inputText", "text": "A" }] }
        ]));
        assert!(!latest_message_requests_reply(&response).expect("fixture is valid"));
    }

    #[tokio::test]
    async fn duplicate_stale_threads_are_deduplicated_by_newest_observation() {
        let mut rpc = FakeRpc {
            results: VecDeque::from([
                json!({}),
                page(json!([
                    { "id": "same-thread", "name": "Stale title", "updatedAt": 1 },
                    { "id": "same-thread", "name": "Current title", "updatedAt": 2 }
                ])),
                turns(json!([final_reply("Please respond with your choice.")])),
            ]),
            ..FakeRpc::default()
        };

        let blocked = reconcile_rpc(&mut rpc, false)
            .await
            .expect("sanitized protocol should reconcile");

        assert_eq!(blocked.len(), 1);
        assert_eq!(blocked[0].title, "Current title");
        assert_eq!(blocked[0].open_url, None);
        assert_eq!(
            rpc.calls
                .iter()
                .filter(|(method, _)| method == "thread/turns/list")
                .count(),
            1
        );
    }

    #[test]
    fn malformed_or_private_preview_data_is_not_used_as_a_title() {
        let parsed = parse_thread_page(&page(json!([
            { "id": "missing-title", "preview": "private transcript text", "updatedAt": 1 },
            { "id": "valid", "name": "Sanitized title", "updatedAt": 2 }
        ])))
        .expect("page envelope is valid");
        assert_eq!(parsed.data.len(), 1);
        assert_eq!(parsed.data[0].id, "valid");
    }

    #[test]
    fn settings_are_opt_in_and_scrub_child_credentials() {
        let values = HashMap::from([
            ("FABRO_CODEX_INTEGRATION", "1"),
            ("FABRO_CODEX_BIN", "/opt/codex"),
            ("FABRO_CODEX_DEEP_LINKS", "0"),
            ("PATH", "/usr/bin"),
            ("FABRO_DEV_TOKEN", "must-not-be-inherited"),
            ("OPENAI_API_KEY", "must-not-be-inherited"),
        ]);
        let settings = Settings::from_lookup(|name| values.get(name).map(ToString::to_string));
        assert!(settings.enabled);
        assert_eq!(settings.binary, OsString::from("/opt/codex"));
        assert!(!settings.deep_links_supported);
        assert_eq!(settings.child_environment, vec![(
            OsString::from("PATH"),
            OsString::from("/usr/bin")
        )]);
    }
}
