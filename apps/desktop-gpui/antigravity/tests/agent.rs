//! Runs Anarlog's side of the Agent Client Protocol against a fake `antigravity-acp`: this test
//! binary started again with one of the `fake_agent*` tests selected. The fake recognizes it is
//! the agent by the profile environment the launcher sets.

use std::{
    io::{BufRead, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use desktop_antigravity::{Antigravity, Error, Event, Runtime, SIGN_IN_PREFIX, Source, release};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const LINK: &str = "https://accounts.google.com/o/oauth2/v2/auth?response_type=code&client_id=fake&redirect_uri=http%3A%2F%2F127.0.0.1%3A43701%2F&scope=email&state=fake-state";
const SESSION: &str = "4b0e9c1e-1d7f-4a53-9f43-9a0d4c1f2e3a";

fn fake(scenario: &str) -> Runtime {
    Runtime {
        program: std::env::current_exe().unwrap(),
        args: fake_args(scenario),
        harness: None,
        source: Source::Path,
        version: "1.5.2".into(),
    }
}

fn fake_args(scenario: &str) -> Vec<String> {
    [
        scenario,
        "--exact",
        "--nocapture",
        "--quiet",
        "--test-threads=1",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn home() -> Option<PathBuf> {
    // Set only by the launcher, never for the test run itself.
    (std::env::var_os("AGY_ACP_FORCE_FILE_STORAGE").as_deref() == Some("1".as_ref()))
        .then(|| std::env::var_os("GEMINI_HOME").map(PathBuf::from))
        .flatten()
}

/// How the fake gets through a reply.
#[derive(Clone, Copy, PartialEq)]
enum Turn {
    Answer,
    UseTool,
    /// Never answers the prompt, so the reply stays in flight.
    Hold,
    /// Never opens the session, so the reply stays in setup.
    HoldSession,
    /// Stops reading its input once the session is open, so a long prompt can't be written.
    StopReading,
    /// Never answers `initialize`.
    HoldInitialize,
    /// Ends the reply at its token limit.
    CutOff,
}

#[test]
fn fake_agent() {
    if let Some(home) = home() {
        serve(&home, Turn::Answer, "1.5.2");
    }
}

#[test]
fn fake_agent_with_tools() {
    if let Some(home) = home() {
        serve(&home, Turn::UseTool, "1.5.2");
    }
}

#[test]
fn fake_agent_holding_the_reply() {
    if let Some(home) = home() {
        serve(&home, Turn::Hold, "1.5.2");
    }
}

#[test]
fn fake_agent_holding_the_session() {
    if let Some(home) = home() {
        serve(&home, Turn::HoldSession, "1.5.2");
    }
}

#[test]
fn fake_agent_that_stops_reading() {
    if let Some(home) = home() {
        serve(&home, Turn::StopReading, "1.5.2");
    }
}

#[test]
fn fake_agent_that_never_starts() {
    if let Some(home) = home() {
        serve(&home, Turn::HoldInitialize, "1.5.2");
    }
}

#[test]
fn fake_agent_cut_off() {
    if let Some(home) = home() {
        serve(&home, Turn::CutOff, "1.5.2");
    }
}

#[test]
fn fake_agent_too_old() {
    if let Some(home) = home() {
        serve(&home, Turn::Answer, "1.4.9");
    }
}

fn send(message: Value) {
    let mut out = std::io::stdout().lock();
    if message.is_null() {
        writeln!(out).unwrap();
    } else {
        writeln!(out, "{message}").unwrap();
    }
    out.flush().unwrap();
}

fn record(home: &Path, name: &str, value: Value) {
    std::fs::write(home.join(name), value.to_string()).unwrap();
}

fn serve(home: &Path, turn: Turn, version: &str) {
    // Ends any line the test harness started, so each message is a line of its own.
    send(Value::Null);
    let token = home.join("antigravity-acp").join("acp_token.json");
    let mut model = "gemini-test-low".to_owned();
    record(
        home,
        "launch.json",
        json!({
            "browser": std::env::var("BROWSER").ok(),
            "api_key": std::env::var_os("GEMINI_API_KEY").is_some(),
            "cwd": std::env::current_dir().unwrap(),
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
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" if turn == Turn::HoldInitialize => {
                record(home, "initializing.json", json!(true));
                continue;
            }
            "initialize" => json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "auth": {"logout": {}},
                    "_meta": {"antigravity": {"systemPrompt": {"append": true}}},
                },
                "authMethods": [{"id": "oauth-personal", "name": "Log in with Google"}],
                "agentInfo": {"name": "antigravity-acp", "version": version},
            }),
            "authenticate" => {
                eprintln!("{SIGN_IN_PREFIX}{LINK}");
                // The person finishes in the browser; the test marks that with a file.
                while !home.join("approved").exists() {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                std::fs::write(&token, "{}").unwrap();
                json!({})
            }
            "session/new" => {
                if !token.exists() {
                    // Like the real agent with `auth.type` set: start a sign-in and wait for it.
                    eprintln!("{SIGN_IN_PREFIX}{LINK}");
                    continue;
                }
                if turn == Turn::HoldSession {
                    record(home, "opening.json", json!(true));
                    continue;
                }
                record(home, "session.json", params.clone());
                let conversations = home.join("antigravity-acp").join("conversations");
                std::fs::create_dir_all(&conversations).unwrap();
                std::fs::write(conversations.join(format!("{SESSION}.db")), "transcript").unwrap();
                json!({
                    "sessionId": SESSION,
                    "configOptions": [{
                        "id": "model",
                        "type": "select",
                        "currentValue": model,
                        "options": [
                            {"value": "gemini-test-low", "name": "Gemini Test (Low)"},
                            {"value": "gemini-test-high", "name": "Gemini Test (High)"},
                        ],
                    }],
                })
            }
            "session/set_config_option" => {
                model = params["value"].as_str().unwrap().to_owned();
                json!({"configOptions": []})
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
                let prompt = params["prompt"][0]["text"].as_str().unwrap_or_default();
                record(home, "prompt.json", json!(prompt));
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
                json!({"stopReason": if turn == Turn::CutOff { "max_tokens" } else { "end_turn" }})
            }
            "logout" => {
                let _ = std::fs::remove_file(&token);
                record(home, "logged-out.json", json!(true));
                json!({})
            }
            _ => continue,
        };
        send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
        if turn == Turn::StopReading && message["method"] == "session/new" && token.exists() {
            record(home, "not-reading.json", json!(true));
            while !home.join("release").exists() {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            return;
        }
    }
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

async fn generate(
    antigravity: &Antigravity,
    runtime: &Runtime,
    model: &str,
) -> Result<(String, String), Error> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    antigravity
        .generate(
            runtime,
            model,
            "Write meeting notes.",
            "Transcript: hello",
            &tx,
            &CancellationToken::new(),
        )
        .await?;
    drop(tx);
    let (mut text, mut reasoning) = (String::new(), String::new());
    while let Some(event) = rx.recv().await {
        match event {
            Event::Text(chunk) => text.push_str(&chunk),
            Event::Reasoning(chunk) => reasoning.push_str(&chunk),
        }
    }
    Ok((text, reasoning))
}

async fn sign_in(antigravity: &Antigravity, runtime: &Runtime, profile: &Path) -> Vec<String> {
    let links = Arc::new(Mutex::new(Vec::new()));
    let seen = links.clone();
    let approved = profile.join("approved");
    let account = antigravity
        .sign_in(
            runtime,
            &move |link| {
                seen.lock().unwrap().push(link);
                std::fs::write(&approved, "").unwrap();
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        account
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["gemini-test-low", "gemini-test-high"]
    );
    links.lock().unwrap().clone()
}

#[tokio::test]
async fn sign_in_lists_the_accounts_models_and_replies_use_the_chosen_one_until_sign_out() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let antigravity = Antigravity::new(root.path().to_owned(), "test");
    let runtime = fake("fake_agent");

    // Without a sign-in the agent starts one by itself; a reply fails instead of waiting on it.
    assert_eq!(
        generate(&antigravity, &runtime, "").await,
        Err(Error::SignInRequired)
    );

    assert_eq!(sign_in(&antigravity, &runtime, &profile).await, [LINK]);
    assert_eq!(
        antigravity.account().unwrap().default_model.as_deref(),
        Some("gemini-test-low")
    );
    let launch = read(&profile.join("launch.json"));
    assert_eq!(
        launch["browser"],
        json!(desktop_antigravity::browser_command())
    );
    assert_eq!(launch["api_key"], json!(false));
    assert_eq!(
        read(&profile.join("antigravity-acp").join("settings.json")),
        json!({"auth": {"type": "oauth-personal"}})
    );

    let (text, reasoning) = generate(&antigravity, &runtime, "gemini-test-high")
        .await
        .unwrap();
    assert_eq!(text, "Summary from gemini-test-high");
    assert_eq!(reasoning, "Thinking.");
    let session = read(&profile.join("session.json"));
    assert_eq!(
        session["_meta"]["antigravity"]["systemPrompt"]["append"],
        "Write meeting notes."
    );
    assert!(
        read(&profile.join("prompt.json"))
            .as_str()
            .unwrap()
            .ends_with("Transcript: hello")
    );
    assert!(
        !profile
            .join("antigravity-acp")
            .join("conversations")
            .join(format!("{SESSION}.db"))
            .exists(),
        "the agent's copy of the conversation is deleted after the reply"
    );

    // A model the account doesn't list fails instead of falling back to another.
    let missing = generate(&antigravity, &runtime, "gemini-retired").await;
    assert!(matches!(missing, Err(Error::Failed(message)) if message.contains("gemini-retired")));

    antigravity.sign_out(Some(&runtime)).await.unwrap();
    assert!(!profile.exists() && antigravity.account().is_none());
    assert_eq!(
        generate(&antigravity, &runtime, "gemini-test-high").await,
        Err(Error::SignInRequired)
    );
    // Signing in again works after a sign-out.
    sign_in(&antigravity, &runtime, &profile).await;
}

#[tokio::test]
async fn a_tool_request_is_denied_and_stops_the_reply() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let antigravity = Antigravity::new(root.path().to_owned(), "test");
    let runtime = fake("fake_agent_with_tools");
    sign_in(&antigravity, &runtime, &profile).await;

    let result = generate(&antigravity, &runtime, "").await;
    assert!(matches!(result, Err(Error::Failed(message)) if message.contains("tool")));
    assert_eq!(
        read(&profile.join("permission.json")),
        json!({"outcome": {"outcome": "cancelled"}})
    );
}

#[tokio::test]
async fn a_stop_before_the_reply_starts_keeps_the_transcript_from_the_agent() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let antigravity = Antigravity::new(root.path().to_owned(), "test");
    sign_in(&antigravity, &fake("fake_agent"), &profile).await;

    let stop = CancellationToken::new();
    let (tx, _rx) = mpsc::unbounded_channel();
    let holding = fake("fake_agent_holding_the_session");
    let reply = antigravity.generate(
        &holding,
        "",
        "Write meeting notes.",
        "Transcript: hello",
        &tx,
        &stop,
    );
    let press_stop = async {
        appears(&profile.join("opening.json")).await;
        stop.cancel();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(reply, press_stop)
    })
    .await
    .unwrap();
    assert_eq!(result, Err(Error::Cancelled));
    assert!(!profile.join("prompt.json").exists());
}

#[tokio::test]
async fn a_stop_while_a_long_prompt_is_still_being_written_ends_the_reply() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let antigravity = Antigravity::new(root.path().to_owned(), "test");
    sign_in(&antigravity, &fake("fake_agent"), &profile).await;

    let stop = CancellationToken::new();
    let (tx, _rx) = mpsc::unbounded_channel();
    let not_reading = fake("fake_agent_that_stops_reading");
    // Far more than a pipe holds, so the write blocks while the agent isn't reading.
    let transcript = "Transcript: hello. ".repeat(64 * 1024);
    let reply = antigravity.generate(
        &not_reading,
        "",
        "Write meeting notes.",
        &transcript,
        &tx,
        &stop,
    );
    let press_stop = async {
        appears(&profile.join("not-reading.json")).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        stop.cancel();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(reply, press_stop)
    })
    .await
    .expect("Stop ends the reply while the prompt is still being written");
    std::fs::write(profile.join("release"), "").unwrap();
    assert_eq!(result, Err(Error::Cancelled));
    assert!(
        !profile
            .join("antigravity-acp")
            .join("conversations")
            .join(format!("{SESSION}.db"))
            .exists()
    );
}

#[tokio::test]
async fn a_reply_cut_off_at_its_token_limit_is_an_error() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let antigravity = Antigravity::new(root.path().to_owned(), "test");
    sign_in(&antigravity, &fake("fake_agent"), &profile).await;

    let result = generate(&antigravity, &fake("fake_agent_cut_off"), "").await;
    assert!(matches!(result, Err(Error::Failed(message)) if message.contains("cut off")));
}

#[tokio::test]
async fn cancel_stops_a_sign_in_whose_agent_never_starts() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let antigravity = Antigravity::new(root.path().to_owned(), "test");

    let cancel = CancellationToken::new();
    let never_starts = fake("fake_agent_that_never_starts");
    let signing_in = antigravity.sign_in(&never_starts, &|_| {}, &cancel);
    let press_cancel = async {
        appears(&profile.join("initializing.json")).await;
        cancel.cancel();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(signing_in, press_cancel)
    })
    .await
    .expect("Cancel ends the sign-in well before the agent's start timeout");
    assert_eq!(result, Err(Error::Cancelled));
}

#[cfg(unix)]
#[tokio::test]
async fn a_stopped_reply_reports_a_conversation_it_couldnt_delete() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let antigravity = Antigravity::new(root.path().to_owned(), "test");
    let runtime = fake("fake_agent_holding_the_reply");
    sign_in(&antigravity, &runtime, &profile).await;

    let stop = CancellationToken::new();
    let (tx, _rx) = mpsc::unbounded_channel();
    let reply = antigravity.generate(
        &runtime,
        "",
        "Write meeting notes.",
        "Transcript: hello",
        &tx,
        &stop,
    );
    let conversations = profile.join("antigravity-acp").join("conversations");
    let locked = |mode| {
        std::fs::set_permissions(&conversations, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    let press_stop = async {
        appears(&profile.join("held.json")).await;
        locked(0o500);
        stop.cancel();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(reply, press_stop)
    })
    .await
    .unwrap();
    locked(0o700);
    assert!(
        matches!(&result, Err(Error::Failed(message)) if message.contains("Couldn't delete")),
        "{result:?}"
    );
}

async fn appears(path: &Path) {
    while !path.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn quitting_stops_a_reply_and_deletes_its_conversation_before_returning() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let antigravity = Antigravity::new(root.path().to_owned(), "test");
    let runtime = fake("fake_agent_holding_the_reply");
    sign_in(&antigravity, &runtime, &profile).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    let not_stopped = CancellationToken::new();
    let reply = antigravity.generate(
        &runtime,
        "",
        "Write meeting notes.",
        "Transcript: hello",
        &tx,
        &not_stopped,
    );
    let conversation = profile
        .join("antigravity-acp")
        .join("conversations")
        .join(format!("{SESSION}.db"));
    let quit = async {
        appears(&profile.join("held.json")).await;
        antigravity.close().await;
        conversation.exists()
    };
    let (result, left_behind) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(reply, quit)
    })
    .await
    .unwrap();
    assert_eq!(result, Err(Error::Cancelled));
    assert!(
        !left_behind,
        "the conversation is deleted before quit goes on"
    );
}

fn archive(dir: &Path, executable: &str, harness: &str) -> PathBuf {
    let path = dir.join("agent.zip");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .unix_permissions(0o644);
    zip.start_file(executable, options).unwrap();
    zip.write_all(&std::fs::read(std::env::current_exe().unwrap()).unwrap())
        .unwrap();
    zip.start_file(harness, options).unwrap();
    zip.write_all(b"harness").unwrap();
    zip.finish().unwrap();
    path
}

fn leak(value: String) -> &'static str {
    Box::leak(value.into_boxed_str())
}

const HARNESS: &str = if cfg!(windows) {
    "localharness_external.exe"
} else {
    "localharness_external"
};

fn asset(url: String, bytes: &[u8], scenario: &str) -> release::Asset {
    use sha2::Digest;
    release::Asset {
        version: "1.5.2",
        url: leak(url),
        sha256: leak(
            sha2::Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        ),
        bytes: bytes.len() as u64,
        unpacked_bytes: bytes.len() as u64,
        executable: if cfg!(windows) {
            "agy_acp_server.exe"
        } else {
            "agy_acp_server.par"
        },
        harness: HARNESS,
        args: Box::leak(
            fake_args(scenario)
                .into_iter()
                .map(leak)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        ),
    }
}

#[tokio::test]
async fn the_download_is_used_only_when_its_size_hash_and_initialize_check_out() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let root = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let executable = if cfg!(windows) {
        "agy_acp_server.exe"
    } else {
        "agy_acp_server.par"
    };
    let bytes = std::fs::read(archive(scratch.path(), executable, HARNESS)).unwrap();
    let server = MockServer::start().await;
    Mock::given(path("/agent.zip"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
        .mount(&server)
        .await;
    let url = format!("{}/agent.zip", server.uri());
    let antigravity = Antigravity::new(root.path().to_owned(), "test");
    let client = reqwest::Client::new();
    let cancel = CancellationToken::new();
    let progress = |_: u64, _: u64| {};

    let mut tampered = asset(url.clone(), &bytes, "fake_agent");
    tampered.sha256 = "0000000000000000000000000000000000000000000000000000000000000000";
    assert!(matches!(
        antigravity.install(&tampered, &client, &progress, &cancel).await,
        Err(Error::Failed(message)) if message.contains("checksum")
    ));
    assert!(!antigravity.downloaded());

    let old = asset(url.clone(), &bytes, "fake_agent_too_old");
    assert!(matches!(
        antigravity.install(&old, &client, &progress, &cancel).await,
        Err(Error::Failed(message)) if message.contains("too old")
    ));
    assert!(!antigravity.downloaded());

    let received = Arc::new(Mutex::new(0));
    let seen = received.clone();
    let installed = antigravity
        .install(
            &asset(url, &bytes, "fake_agent"),
            &client,
            &move |done, _| *seen.lock().unwrap() = done,
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(installed.source, Source::Managed);
    assert_eq!(*received.lock().unwrap(), bytes.len() as u64);
    assert!(antigravity.downloaded());
    let profile = root.path().join("profile");
    sign_in(&antigravity, &installed, &profile).await;

    antigravity.remove_runtime().await.unwrap();
    assert!(!antigravity.downloaded());
    assert!(
        antigravity.account().is_some(),
        "removing the runtime keeps the sign-in"
    );
}

/// Python's `webbrowser` splits the command on whitespace and puts the sign-in link where
/// `%s` is. It must report success, so no browser opens, and run nothing from the link.
#[test]
fn the_browser_command_succeeds_without_running_anything_in_the_link() {
    let marker = tempfile::tempdir().unwrap();
    let flag = marker.path().join("ran");
    let link = format!("{LINK}&x=%PATH%&echo>{}", flag.display());
    let command = desktop_antigravity::browser_command();
    let mut parts = command.split_whitespace();
    let program = parts.next().unwrap();
    let args: Vec<String> = parts.map(|part| part.replace("%s", &link)).collect();
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs the browser command directly"
    )]
    let status = std::process::Command::new(program)
        .args(&args)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!flag.exists());
}
