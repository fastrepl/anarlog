use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anlg_audio::{CaptureChannel, Error};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::stream::ChunkStream;

static MIC_OPENING: AtomicBool = AtomicBool::new(false);
static SPEAKER_OPENING: AtomicBool = AtomicBool::new(false);

struct OpeningPermit(&'static AtomicBool);

impl Drop for OpeningPermit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const HEALTHY_RESET: Duration = Duration::from_secs(30);
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

pub(super) struct OpenedChannel {
    pub stream: ChunkStream,
    pub device: Option<String>,
}

pub(super) enum ChannelItem {
    Ready(CaptureChannel, Option<String>),
    Failed(CaptureChannel, Error),
    Chunk(CaptureChannel, Vec<f32>),
}

pub(super) type OpenChannel =
    Arc<dyn Fn(Option<String>, &[String]) -> Result<OpenedChannel, Error> + Send + Sync>;

#[derive(Clone, Default)]
struct Attempt {
    device: Option<String>,
    failures: usize,
    excluded: Vec<String>,
}

enum Transition {
    Select(Option<String>),
    Healthy,
    Failed(Option<String>),
}

impl Attempt {
    fn apply(&mut self, transition: Transition) -> Option<Option<Duration>> {
        match transition {
            Transition::Select(device) => self.device = device,
            Transition::Healthy => {}
            Transition::Failed(lost) => {
                self.excluded.extend(lost);
                let delay = RETRY_DELAYS.get(self.failures).copied();
                self.failures += 1;
                return Some(delay);
            }
        }
        self.failures = 0;
        self.excluded.clear();
        None
    }
}

pub(super) async fn run_channel(
    channel: CaptureChannel,
    open: OpenChannel,
    device: Option<String>,
    mut retry_rx: mpsc::UnboundedReceiver<(Option<String>, bool)>,
    tx: mpsc::Sender<ChannelItem>,
    cancel: CancellationToken,
) {
    let mut attempt = Attempt::default();
    attempt.apply(Transition::Select(device));
    loop {
        let open2 = open.clone();
        let attempt2 = attempt.clone();
        let (opened_tx, mut opening) = tokio::sync::oneshot::channel();
        let cancel_for_open = cancel.clone();
        let spawned = std::thread::Builder::new()
            .name("audio-capture-startup".into())
            .spawn(move || {
                let result = (|| {
                    if cancel_for_open.is_cancelled() {
                        return Err(initialization_error(channel, "capture cancelled".into()));
                    }
                    let starting = match channel {
                        CaptureChannel::Mic => &MIC_OPENING,
                        CaptureChannel::Speaker => &SPEAKER_OPENING,
                    };
                    starting
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .map_err(|_| {
                            initialization_error(
                                channel,
                                "previous audio startup is still pending".into(),
                            )
                        })?;
                    let _permit = OpeningPermit(starting);
                    open2(attempt2.device, &attempt2.excluded)
                })();
                let _ = opened_tx.send(result);
            });
        if let Err(error) = spawned {
            tracing::error!(?channel, %error, "capture_worker_start_failed");
        }
        let mut startup_reported = false;
        let opened = tokio::select! {
            _ = cancel.cancelled() => return,
            result = &mut opening => result.unwrap_or_else(|error| Err(initialization_error(channel, error.to_string()))),
            _ = tokio::time::sleep(FRAME_TIMEOUT) => {
                if tx.send(ChannelItem::Failed(channel, initialization_error(channel, "audio startup timed out".into()))).await.is_err() { return; }
                startup_reported = true;
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    result = opening => { drop(result); }
                }
                Err(initialization_error(channel, "audio startup timed out".into()))
            }
        };
        let (transition, error) = match opened {
            Ok(mut opened) => {
                let mut healthy_since = None;
                let mut last_frame = tokio::time::Instant::now();
                loop {
                    let item = tokio::select! {
                        _ = cancel.cancelled() => return,
                        request = retry_rx.recv() => {
                            let Some((request, force_restart)) = request else { return; };
                            if healthy_since.is_some() && !force_restart && (channel == CaptureChannel::Speaker || request == attempt.device) { continue; }
                            break (Transition::Select(request), initialization_error(channel, "retry requested".into()));
                        }
                        item = tokio::time::timeout_at(last_frame + FRAME_TIMEOUT, opened.stream.next()) => item,
                    };
                    match item {
                        Ok(Some(Ok(data))) if !data.is_empty() => {
                            last_frame = tokio::time::Instant::now();
                            if healthy_since.is_none() {
                                healthy_since = Some(tokio::time::Instant::now());
                                if tx
                                    .send(ChannelItem::Ready(channel, opened.device.clone()))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            if healthy_since.is_some_and(|since| since.elapsed() >= HEALTHY_RESET) {
                                attempt.apply(Transition::Healthy);
                            }
                            if tx.send(ChannelItem::Chunk(channel, data)).await.is_err() {
                                return;
                            }
                        }
                        Ok(Some(Ok(_))) => {}
                        item => {
                            let reason = match item {
                                Ok(Some(Err(error))) => error.to_string(),
                                Ok(None) => "audio stream ended".into(),
                                _ => "audio stream stopped delivering frames".into(),
                            };
                            let error = initialization_error(channel, reason);
                            break (Transition::Failed(opened.device), error);
                        }
                    }
                }
            }
            Err(error) => (Transition::Failed(None), error),
        };
        if !startup_reported && tx.send(ChannelItem::Failed(channel, error)).await.is_err() {
            return;
        }
        if let Some(delay) = attempt.apply(transition) {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(delay.unwrap_or_default()), if delay.is_some() => {}
                request = retry_rx.recv() => {
                    let Some((request, _)) = request else { return; };
                    attempt.apply(Transition::Select(request));
                }
            }
        }
    }
}

fn initialization_error(channel: CaptureChannel, message: String) -> Error {
    match channel {
        CaptureChannel::Mic => Error::MicStreamInitializationFailed(message),
        CaptureChannel::Speaker => Error::SpeakerStreamInitializationFailed(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_capture_exhausts_automatic_retries_and_manual_retry_recovers_silent_frames() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let open: OpenChannel = Arc::new(move |_, _| {
            if counter.fetch_add(1, Ordering::Relaxed) < 4 {
                return Err(Error::MicOpenFailed);
            }
            Ok(OpenedChannel {
                stream: Box::pin(stream::iter([Ok(vec![0.0; 32])]).chain(stream::pending())),
                device: Some("working mic".into()),
            })
        });
        let (retry, retry_rx) = mpsc::unbounded_channel();
        let (tx, mut rx) = mpsc::channel(32);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_channel(
            CaptureChannel::Mic,
            open,
            None,
            retry_rx,
            tx,
            cancel.clone(),
        ));
        for _ in 0..4 {
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(6), rx.recv())
                    .await
                    .unwrap(),
                Some(ChannelItem::Failed(CaptureChannel::Mic, _))
            ));
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err()
        );
        retry.send((None, false)).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap(),
            Some(ChannelItem::Ready(CaptureChannel::Mic, _))
        ));
        match rx.recv().await.unwrap() {
            ChannelItem::Chunk(CaptureChannel::Mic, samples) => assert_eq!(samples, vec![0.0; 32]),
            _ => panic!("expected silent but live capture"),
        }
        retry.send((None, false)).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err()
        );
        retry.send((None, true)).unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(ChannelItem::Failed(CaptureChannel::Mic, _))
        ));
        assert!(matches!(
            rx.recv().await,
            Some(ChannelItem::Ready(CaptureChannel::Mic, _))
        ));
        assert!(matches!(
            rx.recv().await,
            Some(ChannelItem::Chunk(CaptureChannel::Mic, _))
        ));
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn healthy_speaker_ignores_user_retry_but_reopens_for_an_output_change() {
        let open: OpenChannel = Arc::new(|_, _| {
            Ok(OpenedChannel {
                stream: Box::pin(stream::iter([Ok(vec![0.25; 32])]).chain(stream::pending())),
                device: None,
            })
        });
        let (retry, retry_rx) = mpsc::unbounded_channel();
        let (tx, mut rx) = mpsc::channel(32);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_channel(
            CaptureChannel::Speaker,
            open,
            None,
            retry_rx,
            tx,
            cancel.clone(),
        ));
        assert!(matches!(
            rx.recv().await,
            Some(ChannelItem::Ready(CaptureChannel::Speaker, _))
        ));
        assert!(matches!(
            rx.recv().await,
            Some(ChannelItem::Chunk(CaptureChannel::Speaker, _))
        ));
        retry.send((Some("new microphone".into()), false)).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err()
        );
        retry.send((None, true)).unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(ChannelItem::Failed(CaptureChannel::Speaker, _))
        ));
        assert!(matches!(
            rx.recv().await,
            Some(ChannelItem::Ready(CaptureChannel::Speaker, _))
        ));
        assert!(matches!(
            rx.recv().await,
            Some(ChannelItem::Chunk(CaptureChannel::Speaker, _))
        ));
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_timed_out_native_startup_stays_owned_until_it_returns() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let open: OpenChannel = Arc::new(move |_, _| {
            started_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
            Err(Error::MicOpenFailed)
        });
        let (retry, retry_rx) = mpsc::unbounded_channel();
        let (tx, mut rx) = mpsc::channel(32);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_channel(
            CaptureChannel::Mic,
            open,
            None,
            retry_rx,
            tx,
            cancel.clone(),
        ));
        started_rx.recv().await.unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(6), rx.recv())
                .await
                .unwrap(),
            Some(ChannelItem::Failed(CaptureChannel::Mic, _))
        ));
        retry.send((None, false)).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), started_rx.recv())
                .await
                .is_err()
        );
        cancel.cancel();
        task.await.unwrap();
        let open: OpenChannel = Arc::new(|_, _| {
            Ok(OpenedChannel {
                stream: Box::pin(stream::iter([Ok(vec![0.5; 32])]).chain(stream::pending())),
                device: Some("new microphone".into()),
            })
        });
        let (next_retry, next_retry_rx) = mpsc::unbounded_channel();
        let (next_tx, mut next_rx) = mpsc::channel(32);
        let next_cancel = CancellationToken::new();
        let next_task = tokio::spawn(run_channel(
            CaptureChannel::Mic,
            open,
            None,
            next_retry_rx,
            next_tx,
            next_cancel.clone(),
        ));
        assert!(matches!(
            next_rx.recv().await,
            Some(ChannelItem::Failed(CaptureChannel::Mic, _))
        ));
        let open: OpenChannel = Arc::new(|_, _| {
            Ok(OpenedChannel {
                stream: Box::pin(stream::iter([Ok(vec![0.25; 32])]).chain(stream::pending())),
                device: None,
            })
        });
        let (_speaker_retry, speaker_retry_rx) = mpsc::unbounded_channel();
        let (speaker_tx, mut speaker_rx) = mpsc::channel(32);
        let speaker_task = tokio::spawn(run_channel(
            CaptureChannel::Speaker,
            open,
            None,
            speaker_retry_rx,
            speaker_tx,
            next_cancel.clone(),
        ));
        assert!(matches!(
            speaker_rx.recv().await,
            Some(ChannelItem::Ready(CaptureChannel::Speaker, _))
        ));
        match speaker_rx.recv().await.unwrap() {
            ChannelItem::Chunk(CaptureChannel::Speaker, samples) => {
                assert_eq!(samples, vec![0.25; 32])
            }
            _ => panic!("next recording must retain healthy system audio"),
        }
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while MIC_OPENING.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        next_retry.send((None, true)).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), next_rx.recv())
                .await
                .unwrap(),
            Some(ChannelItem::Ready(CaptureChannel::Mic, _))
        ));
        match next_rx.recv().await.unwrap() {
            ChannelItem::Chunk(CaptureChannel::Mic, samples) => assert_eq!(samples, vec![0.5; 32]),
            _ => panic!("microphone must recover after the old startup returns"),
        }
        next_cancel.cancel();
        next_task.await.unwrap();
        speaker_task.await.unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_lost_device_stays_excluded_until_the_user_selects_a_device() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let open: OpenChannel = Arc::new(move |device, excluded: &[String]| {
            let mut calls = recorded.lock().unwrap();
            calls.push((device, excluded.to_vec()));
            let chunks = stream::iter([Ok(vec![0.1; 32])]);
            Ok(match calls.len() {
                1 => OpenedChannel {
                    stream: Box::pin(chunks),
                    device: Some("usb mic".into()),
                },
                _ => OpenedChannel {
                    stream: Box::pin(chunks.chain(stream::pending())),
                    device: Some("built-in mic".into()),
                },
            })
        });
        let (retry, retry_rx) = mpsc::unbounded_channel();
        let (tx, mut rx) = mpsc::channel(32);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_channel(
            CaptureChannel::Mic,
            open,
            None,
            retry_rx,
            tx,
            cancel.clone(),
        ));
        let mut expect = async |kinds: &[&str]| {
            for kind in kinds {
                let item = match rx.recv().await.unwrap() {
                    ChannelItem::Ready(..) => "ready",
                    ChannelItem::Chunk(..) => "chunk",
                    ChannelItem::Failed(..) => "failed",
                };
                assert_eq!(item, *kind);
            }
        };
        expect(&["ready", "chunk", "failed", "ready", "chunk"]).await;
        retry.send((Some("usb mic".into()), false)).unwrap();
        expect(&["failed", "ready"]).await;
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                (None, vec![]),
                (None, vec!["usb mic".to_string()]),
                (Some("usb mic".to_string()), vec![]),
            ]
        );
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn exhausted_retries_wait_for_a_retry_request_however_far_time_advances() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let open: OpenChannel = Arc::new(move |_, _| {
            if counter.fetch_add(1, Ordering::Relaxed) <= RETRY_DELAYS.len() {
                return Err(Error::MicOpenFailed);
            }
            Ok(OpenedChannel {
                stream: Box::pin(stream::iter([Ok(vec![0.5; 32])]).chain(stream::pending())),
                device: None,
            })
        });
        let (retry, retry_rx) = mpsc::unbounded_channel();
        let (tx, mut rx) = mpsc::channel(32);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_channel(
            CaptureChannel::Mic,
            open,
            None,
            retry_rx,
            tx,
            cancel.clone(),
        ));
        async fn next_item(rx: &mut mpsc::Receiver<ChannelItem>, expected: &str) -> ChannelItem {
            for _ in 0..1_000_000 {
                match rx.try_recv() {
                    Ok(item) => return item,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        panic!("channel closed while waiting for {expected}")
                    }
                    Err(mpsc::error::TryRecvError::Empty) => tokio::task::yield_now().await,
                }
            }
            panic!("no {expected} item arrived")
        }
        for delay in RETRY_DELAYS.iter().map(Some).chain([None]) {
            assert!(matches!(
                next_item(&mut rx, "Failed").await,
                ChannelItem::Failed(CaptureChannel::Mic, _)
            ));
            if let Some(delay) = delay {
                tokio::time::advance(*delay).await;
            }
        }
        assert_eq!(attempts.load(Ordering::Relaxed), RETRY_DELAYS.len() + 1);
        let forever = Duration::from_secs(100 * 365 * 24 * 60 * 60);
        assert!(tokio::time::timeout(forever, rx.recv()).await.is_err());
        assert_eq!(attempts.load(Ordering::Relaxed), RETRY_DELAYS.len() + 1);
        retry.send((None, false)).unwrap();
        assert!(matches!(
            next_item(&mut rx, "Ready").await,
            ChannelItem::Ready(CaptureChannel::Mic, _)
        ));
        cancel.cancel();
        task.await.unwrap();
    }
}
