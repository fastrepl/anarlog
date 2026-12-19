use std::{
    io::{BufRead, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use desktop_grok_build::Runtime;
use serde_json::{Value, json};

pub const LINK: &str = "https://auth.x.ai/oauth2/authorize?response_type=code&client_id=fake&redirect_uri=http%3A%2F%2F127.0.0.1%3A56121%2Fcallback&scope=openid&state=fake-state";
pub const SESSION: &str = "01a28c3c-7a2f-79a1-9966-4e72f4bba2c4";

pub fn fake(scenario: &str) -> Runtime {
    Runtime {
        program: std::env::current_exe().unwrap(),
        args: [
            format!("fake::{scenario}"),
            "--exact".into(),
            "--nocapture".into(),
            "--quiet".into(),
            "--test-threads=1".into(),
        ]
        .to_vec(),
    }
}

fn home() -> Option<PathBuf> {
    (std::env::var_os("GROK_DISABLE_API_KEY_AUTH").as_deref() == Some("1".as_ref()))
        .then(|| std::env::var_os("GROK_HOME").map(PathBuf::from))
        .flatten()
}

#[derive(Clone, Copy, PartialEq)]
enum Turn {
    Answer,
    UseTool,
    Hold,
    ThirdPartyDefault,
    CutOff,
    NotGrok,
}

#[test]
fn fake_agent() {
    if let Some(home) = home() {
        serve(&home, Turn::Answer);
    }
}

#[test]
fn fake_agent_with_tools() {
    if let Some(home) = home() {
        serve(&home, Turn::UseTool);
    }
}

#[test]
fn fake_agent_holding_the_reply() {
    if let Some(home) = home() {
        serve(&home, Turn::Hold);
    }
}

#[test]
fn fake_agent_defaulting_to_a_third_party_model() {
    if let Some(home) = home() {
        serve(&home, Turn::ThirdPartyDefault);
    }
}

#[test]
fn fake_agent_cut_off() {
    if let Some(home) = home() {
        serve(&home, Turn::CutOff);
    }
}

#[test]
fn fake_agent_that_isnt_grok_build() {
    if let Some(home) = home() {
        serve(&home, Turn::NotGrok);
    }
}

fn send(message: Value) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{message}").unwrap();
    out.flush().unwrap();
}

fn record(home: &Path, name: &str, value: Value) {
    std::fs::write(home.join(name), value.to_string()).unwrap();
}

fn reply(id: &Value, result: Value) {
    send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

fn signed_out(id: &Value) {
    send(
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "Authentication required"}}),
    );
}

fn encoded(cwd: &str) -> String {
    let mut name = String::new();
    for byte in cwd.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            name.push(byte as char);
        } else {
            name.push_str(&format!("%{byte:02X}"));
        }
    }
    name
}

fn serve(home: &Path, turn: Turn) {
    let auth = home.join("auth.json");
    let attempt = Arc::new(AtomicBool::new(false));
    let mut model = if turn == Turn::ThirdPartyDefault {
        "claude-sonnet-5"
    } else {
        "grok-4.6"
    }
    .to_owned();
    let env = |key: &str| std::env::var(key).ok();
    record(
        home,
        "launch.json",
        json!({
            "cwd": std::env::current_dir().unwrap(),
            "XAI_API_KEY": env("XAI_API_KEY"),
            "GROK_CODE_XAI_API_KEY": env("GROK_CODE_XAI_API_KEY"),
            "GROK_AUTH": env("GROK_AUTH"),
            "OPENAI_API_KEY": env("OPENAI_API_KEY"),
            "ANTHROPIC_API_KEY": env("ANTHROPIC_API_KEY"),
            "GROK_HOME": env("GROK_HOME"),
            "GROK_DISABLE_API_KEY_AUTH": env("GROK_DISABLE_API_KEY_AUTH"),
            "GROK_DISABLE_AUTOUPDATER": env("GROK_DISABLE_AUTOUPDATER"),
            "GROK_SESSION_SEARCH": env("GROK_SESSION_SEARCH"),
            "DISABLE_TELEMETRY": env("DISABLE_TELEMETRY"),
            "BROWSER": env("BROWSER"),
        }),
    );
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    while let Some(Ok(line)) = lines.next() {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = message["id"].clone();
        let params = &message["params"];
        match message["method"].as_str().unwrap_or_default() {
            "initialize" => {
                record(home, "initialize.json", params.clone());
                let signed_in = auth.exists();
                let mut methods = vec![json!({"id": "grok.com", "name": "Grok"})];
                if signed_in {
                    methods.insert(0, json!({"id": "cached_token", "name": "cached_token"}));
                }
                reply(
                    &id,
                    json!({
                        "protocolVersion": 1,
                        "agentCapabilities": {"auth": {}},
                        "authMethods": methods,
                        "_meta": {
                            "grokShell": turn != Turn::NotGrok,
                            "defaultAuthMethodId": signed_in.then_some("cached_token"),
                        },
                    }),
                );
            }
            "authenticate" if params["methodId"] == "grok.com" => {
                record(home, "authenticate.json", params.clone());
                attempt.store(true, Ordering::SeqCst);
                let approved = home.join("approved");
                let auth = auth.clone();
                std::thread::spawn(move || {
                    while !approved.exists() {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    std::fs::write(&auth, "{}").unwrap();
                    reply(&id, json!({}));
                });
            }
            "authenticate" if auth.exists() => reply(&id, json!({})),
            "authenticate" => signed_out(&id),
            "_x.ai/auth/get_url" => {
                let url = attempt.swap(false, Ordering::SeqCst).then_some(LINK);
                reply(
                    &id,
                    json!({"auth_url": url, "mode": url.map(|_| "loopback")}),
                );
            }
            "_x.ai/auth/logout" => {
                let _ = std::fs::remove_file(&auth);
                record(home, "logged-out.json", params.clone());
                reply(&id, json!({"ok": true}));
            }
            "session/new" => {
                let cwd = params["cwd"].as_str().unwrap_or_default();
                let dir = home.join("sessions").join(encoded(cwd)).join(SESSION);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("summary.json"), "transcript").unwrap();
                if !auth.exists() {
                    signed_out(&id);
                    continue;
                }
                record(home, "session.json", params.clone());
                reply(
                    &id,
                    json!({
                        "sessionId": SESSION,
                        "models": {
                            "currentModelId": model,
                            "availableModels": [
                                {"modelId": "grok-4.6", "name": "Grok 4.6"},
                                {"modelId": "claude-sonnet-5", "name": "Claude Sonnet 5"},
                                {"modelId": "grok-4.5", "name": "Grok 4.5"},
                                {"modelId": "gpt-6", "name": "GPT-6"},
                            ],
                        },
                    }),
                );
            }
            "session/set_model" => {
                model = params["modelId"].as_str().unwrap().to_owned();
                record(home, "set_model.json", params.clone());
                reply(&id, json!({}));
            }
            "session/prompt" => {
                if turn == Turn::Hold {
                    record(home, "held.json", json!(true));
                    continue;
                }
                if turn == Turn::UseTool {
                    send(
                        json!({"jsonrpc": "2.0", "id": "permission", "method": "session/request_permission", "params": {
                            "sessionId": SESSION,
                            "toolCall": {"toolCallId": "t1", "title": "Run command"},
                            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
                        }}),
                    );
                    let answer: Value =
                        serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
                    record(home, "permission.json", answer["result"].clone());
                }
                record(home, "prompt.json", params.clone());
                for (kind, text) in [
                    ("agent_thought_chunk", "Thinking."),
                    ("agent_message_chunk", "Summary from "),
                    ("agent_message_chunk", model.as_str()),
                ] {
                    send(
                        json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                            "sessionId": SESSION,
                            "update": {"sessionUpdate": kind, "content": {"type": "text", "text": text}},
                        }}),
                    );
                }
                let stop = if turn == Turn::CutOff {
                    "max_tokens"
                } else {
                    "end_turn"
                };
                reply(&id, json!({"stopReason": stop}));
            }
            _ => {}
        }
    }
}

pub fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
