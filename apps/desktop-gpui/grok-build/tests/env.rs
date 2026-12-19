mod fake;

use desktop_grok_build::GrokBuild;
use fake::{fake, read};
use tokio_util::sync::CancellationToken;

#[test]
fn grok_build_never_sees_api_keys_or_the_persons_own_grok_home() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let own = root.path().join("own-grok-home");
    unsafe {
        std::env::set_var("XAI_API_KEY", "xai-test");
        std::env::set_var("GROK_CODE_XAI_API_KEY", "xai-test");
        std::env::set_var("GROK_AUTH", "token");
        std::env::set_var("OPENAI_API_KEY", "sk-test");
        std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-test");
        std::env::set_var("GROK_HOME", &own);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let grok = GrokBuild::new(root.path().to_owned(), "test");
        let agent = fake("fake_agent");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("approved"), "").unwrap();
        grok.sign_in(&agent, &|_| {}, &CancellationToken::new())
            .await
            .unwrap();
    });
    let launch = read(&home.join("launch.json"));
    for key in [
        "XAI_API_KEY",
        "GROK_CODE_XAI_API_KEY",
        "GROK_AUTH",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
    ] {
        assert!(launch[key].is_null(), "{key} reached Grok Build");
    }
    assert_eq!(launch["GROK_HOME"], home.to_str().unwrap());
    assert_eq!(launch["GROK_DISABLE_API_KEY_AUTH"], "1");
    assert_eq!(launch["GROK_DISABLE_AUTOUPDATER"], "1");
    assert_eq!(launch["GROK_SESSION_SEARCH"], "0");
    assert_eq!(launch["DISABLE_TELEMETRY"], "1");
    assert_eq!(launch["BROWSER"], desktop_acp::browser_command());
    assert!(!own.exists());
}
