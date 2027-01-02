mod fake;

use std::{
    path::Path,
    sync::{Arc, Mutex},
};

use desktop_grok_build::{Error, Event, GrokBuild, Model, Runtime};
use fake::{LINK, fake, read};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

async fn generate(
    grok: &GrokBuild,
    runtime: &Runtime,
    model: &str,
) -> Result<(String, String), Error> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    grok.generate(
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

async fn sign_in(grok: &GrokBuild, runtime: &Runtime, home: &Path) -> Vec<String> {
    let links = Arc::new(Mutex::new(Vec::new()));
    let seen = links.clone();
    let approved = home.join("approved");
    let account = grok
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
        account.models,
        [
            Model {
                id: "grok-4.6".into(),
                name: "Grok 4.6".into()
            },
            Model {
                id: "grok-4.5".into(),
                name: "Grok 4.5".into()
            },
        ],
        "third-party models are never offered"
    );
    links.lock().unwrap().clone()
}

fn conversations_left(home: &Path) -> usize {
    std::fs::read_dir(home.join("sessions"))
        .map(|entries| entries.count())
        .unwrap_or(0)
}

async fn appears(path: &Path) {
    while !path.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn sign_in_offers_only_grok_models_and_replies_use_the_chosen_one_until_sign_out() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let grok = GrokBuild::new(root.path().to_owned(), "test");
    let runtime = fake("fake_agent");

    assert_eq!(
        generate(&grok, &runtime, "").await,
        Err(Error::SignInRequired)
    );
    assert_eq!(conversations_left(&home), 0);

    assert_eq!(sign_in(&grok, &runtime, &home).await, [LINK]);
    assert_eq!(
        read(&home.join("authenticate.json")),
        json!({"methodId": "grok.com", "_meta": {"use_oauth": true}})
    );
    assert_eq!(
        read(&home.join("initialize.json"))["clientCapabilities"],
        json!({"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false})
    );
    assert_eq!(
        grok.account().unwrap().default_model.as_deref(),
        Some("grok-4.6")
    );

    let (text, reasoning) = generate(&grok, &runtime, "grok-4.5").await.unwrap();
    assert_eq!(text, "Summary from grok-4.5");
    assert_eq!(reasoning, "Thinking.");
    assert_eq!(read(&home.join("session.json"))["mcpServers"], json!([]));
    let prompt = read(&home.join("prompt.json"))["prompt"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(prompt.starts_with("Use only the input below."));
    assert!(prompt.contains("Write meeting notes."));
    assert!(prompt.ends_with("Transcript: hello"));
    assert_eq!(
        conversations_left(&home),
        0,
        "Grok Build's copy of the conversation is deleted after the reply"
    );
    let cwd = read(&home.join("launch.json"))["cwd"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        !Path::new(&cwd).exists(),
        "the empty working folder is removed"
    );

    let third_party = generate(&grok, &runtime, "claude-sonnet-5").await;
    assert!(
        matches!(&third_party, Err(Error::Failed(message)) if message.contains("claude-sonnet-5")),
        "{third_party:?}"
    );
    assert_eq!(read(&home.join("set_model.json"))["modelId"], "grok-4.5");

    grok.sign_out(Some(&runtime)).await.unwrap();
    assert!(!home.exists() && grok.account().is_none());
    assert_eq!(
        generate(&grok, &runtime, "grok-4.6").await,
        Err(Error::SignInRequired)
    );
    sign_in(&grok, &runtime, &home).await;
}

#[tokio::test]
async fn a_third_party_default_model_is_switched_to_a_grok_model() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let grok = GrokBuild::new(root.path().to_owned(), "test");
    let runtime = fake("fake_agent_defaulting_to_a_third_party_model");
    sign_in(&grok, &runtime, &home).await;
    assert_eq!(grok.account().unwrap().default_model, None);

    let (text, _) = generate(&grok, &runtime, "").await.unwrap();
    assert_eq!(text, "Summary from grok-4.6");
    assert_eq!(read(&home.join("set_model.json"))["modelId"], "grok-4.6");
}

#[tokio::test]
async fn a_tool_request_is_denied_and_stops_the_reply() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let grok = GrokBuild::new(root.path().to_owned(), "test");
    let runtime = fake("fake_agent_with_tools");
    sign_in(&grok, &runtime, &home).await;

    let result = generate(&grok, &runtime, "").await;
    assert!(matches!(result, Err(Error::Failed(message)) if message.contains("tool")));
    assert_eq!(
        read(&home.join("permission.json")),
        json!({"outcome": {"outcome": "cancelled"}})
    );
    assert_eq!(conversations_left(&home), 0);
}

#[tokio::test]
async fn stop_mid_reply_cancels_it_and_deletes_the_conversation() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let grok = GrokBuild::new(root.path().to_owned(), "test");
    let runtime = fake("fake_agent_holding_the_reply");
    sign_in(&grok, &runtime, &home).await;

    let stop = CancellationToken::new();
    let (tx, _rx) = mpsc::unbounded_channel();
    let reply = grok.generate(
        &runtime,
        "",
        "Write meeting notes.",
        "Transcript: hello",
        &tx,
        &stop,
    );
    let press_stop = async {
        appears(&home.join("held.json")).await;
        stop.cancel();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(reply, press_stop)
    })
    .await
    .unwrap();
    assert_eq!(result, Err(Error::Cancelled));
    assert_eq!(conversations_left(&home), 0);
}

#[tokio::test]
async fn quitting_stops_a_reply_and_deletes_its_conversation_before_returning() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let grok = GrokBuild::new(root.path().to_owned(), "test");
    let runtime = fake("fake_agent_holding_the_reply");
    sign_in(&grok, &runtime, &home).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    let not_stopped = CancellationToken::new();
    let reply = grok.generate(
        &runtime,
        "",
        "Write meeting notes.",
        "Transcript: hello",
        &tx,
        &not_stopped,
    );
    let quit = async {
        appears(&home.join("held.json")).await;
        grok.close().await;
        conversations_left(&home)
    };
    let (result, left_behind) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(reply, quit)
    })
    .await
    .unwrap();
    assert_eq!(result, Err(Error::Cancelled));
    assert_eq!(
        left_behind, 0,
        "the conversation is deleted before quit goes on"
    );
    assert_eq!(grok.runtime(), Err(Error::Cancelled));
}

#[tokio::test]
async fn a_reply_cut_off_at_its_token_limit_is_an_error() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let grok = GrokBuild::new(root.path().to_owned(), "test");
    sign_in(&grok, &fake("fake_agent"), &home).await;

    let result = generate(&grok, &fake("fake_agent_cut_off"), "").await;
    assert!(matches!(result, Err(Error::Failed(message)) if message.contains("cut off")));
}

#[tokio::test]
async fn a_missing_grok_program_means_grok_build_isnt_installed() {
    let root = tempfile::tempdir().unwrap();
    let grok = GrokBuild::new(root.path().to_owned(), "test");
    let missing = Runtime {
        program: root.path().join("no-such-grok"),
        args: Vec::new(),
    };
    assert_eq!(
        generate(&grok, &missing, "").await,
        Err(Error::NotInstalled)
    );
    assert_eq!(
        grok.sign_in(&missing, &|_| {}, &CancellationToken::new())
            .await,
        Err(Error::NotInstalled)
    );
}

#[tokio::test]
async fn a_grok_program_that_isnt_grok_build_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let grok = GrokBuild::new(root.path().to_owned(), "test");
    let result = generate(&grok, &fake("fake_agent_that_isnt_grok_build"), "").await;
    assert!(
        matches!(&result, Err(Error::Failed(message)) if message.contains("isn't xAI's Grok Build")),
        "{result:?}"
    );
}
