use owhisper_client::{BatchClient, OpenAIAdapter};
use tokio::net::TcpListener;

#[tokio::test]
async fn device_only_sends_recordings_only_to_local_servers_this_app_started() {
    let recording = std::env::temp_dir().join(format!("device-only-{}.wav", std::process::id()));
    std::fs::write(&recording, [0; 64]).unwrap();
    let own = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
    anlg_http::restrict_to_this_device();
    let _registered = anlg_http::own_server(own.local_addr().unwrap());

    for (listener, reached) in [(&own, true), (&other, false)] {
        let client = BatchClient::<OpenAIAdapter>::builder()
            .api_base(format!("http://{}/v1", listener.local_addr().unwrap()))
            .build();
        let connected = tokio::select! {
            accepted = listener.accept() => accepted.is_ok(),
            _ = client.transcribe_file(&recording) => false,
        };
        assert_eq!(connected, reached);
    }
    std::fs::remove_file(recording).unwrap();
}
