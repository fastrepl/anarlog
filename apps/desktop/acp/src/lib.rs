use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{Mutex as AsyncMutex, mpsc, oneshot},
};

const MAX_LINE: usize = 16 * 1024 * 1024;
const MAX_STDERR_LINE: usize = 64 * 1024;

#[derive(Debug)]
pub enum Call<E> {
    Rpc { code: i64, message: String },
    Stopped(E),
}

pub enum Incoming {
    Update(Value),
    ToolRequest,
}

pub enum Line<E> {
    Other,
    Handled,
    Close(E),
}

pub struct Options<E> {
    pub stopped: E,
    pub too_large: E,
    pub denied: &'static str,
    pub on_line: LineHandler<E>,
}

pub type LineHandler<E> = Box<dyn Fn(&str) -> Line<E> + Send + Sync>;

struct State<E> {
    pending: HashMap<u64, oneshot::Sender<Result<Value, Call<E>>>>,
    closed: Option<E>,
}

impl<E: Clone> State<E> {
    fn close(&mut self, error: E) {
        let error = self.closed.get_or_insert(error).clone();
        for (_, waiter) in self.pending.drain() {
            let _ = waiter.send(Err(Call::Stopped(error.clone())));
        }
    }
}

type Shared<E> = Arc<Mutex<State<E>>>;
type Stdin = Arc<AsyncMutex<Option<ChildStdin>>>;
type OnLine<E> = Arc<dyn Fn(&str) -> Line<E> + Send + Sync>;

pub struct Agent<E> {
    child: Child,
    stdin: Stdin,
    state: Shared<E>,
    stopped: E,
    next_id: AtomicU64,
    incoming: Option<mpsc::UnboundedReceiver<Incoming>>,
}

pub fn browser_command() -> String {
    if cfg!(windows) {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        format!(
            "{}/System32/cmd.exe /d /c exit 0 %s",
            root.replace('\\', "/")
        )
    } else {
        ["/usr/bin/true", "/bin/true"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .unwrap_or("true")
            .into()
    }
}

impl<E: Clone + Send + 'static> Agent<E> {
    pub fn spawn(mut command: Command, options: Options<E>) -> std::io::Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let broken = || std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        let stdout = child.stdout.take().ok_or_else(broken)?;
        let stderr = child.stderr.take().ok_or_else(broken)?;
        let stdin: Stdin = Arc::new(AsyncMutex::new(child.stdin.take()));
        let state: Shared<E> = Arc::new(Mutex::new(State {
            pending: HashMap::new(),
            closed: None,
        }));
        let (incoming_tx, incoming) = mpsc::unbounded_channel();
        let on_line: OnLine<E> = Arc::from(options.on_line);
        tokio::spawn(read_stdout(
            BufReader::new(stdout),
            state.clone(),
            stdin.clone(),
            incoming_tx,
            on_line.clone(),
            Ends {
                stopped: options.stopped.clone(),
                too_large: options.too_large,
                denied: options.denied,
            },
        ));
        tokio::spawn(read_stderr(BufReader::new(stderr), state.clone(), on_line));
        Ok(Self {
            child,
            stdin,
            state,
            stopped: options.stopped,
            next_id: AtomicU64::new(1),
            incoming: Some(incoming),
        })
    }

    pub fn incoming(&mut self) -> mpsc::UnboundedReceiver<Incoming> {
        self.incoming.take().expect("incoming is taken once")
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, Call<E>> {
        self.send(method, params).await?.await
    }

    pub async fn send(
        &self,
        method: &str,
        params: Value,
    ) -> Result<impl Future<Output = Result<Value, Call<E>>> + '_, Call<E>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.state.lock().expect("agent state");
            if let Some(error) = &state.closed {
                return Err(Call::Stopped(error.clone()));
            }
            state.pending.insert(id, tx);
        }
        let sent = write(
            &self.stdin,
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
        .await;
        if sent.is_err() {
            self.state.lock().expect("agent state").pending.remove(&id);
            return Err(Call::Stopped(self.closed_error()));
        }
        Ok(async move {
            rx.await
                .unwrap_or_else(|_| Err(Call::Stopped(self.closed_error())))
        })
    }

    pub async fn notify(&self, method: &str, params: Value) {
        let _ = write(
            &self.stdin,
            &json!({"jsonrpc": "2.0", "method": method, "params": params}),
        )
        .await;
    }

    fn closed_error(&self) -> E {
        self.state
            .lock()
            .expect("agent state")
            .closed
            .clone()
            .unwrap_or_else(|| self.stopped.clone())
    }

    pub async fn close(mut self) {
        self.stdin.lock().await.take();
        if tokio::time::timeout(Duration::from_secs(2), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }
}

async fn write(stdin: &Stdin, message: &Value) -> std::io::Result<()> {
    let mut line = message.to_string();
    line.push('\n');
    let mut stdin = stdin.lock().await;
    let pipe = stdin
        .as_mut()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
    pipe.write_all(line.as_bytes()).await?;
    pipe.flush().await
}

struct Ends<E> {
    stopped: E,
    too_large: E,
    denied: &'static str,
}

async fn read_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<bool> {
    line.clear();
    let mut too_long = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if too_long {
                Err(std::io::ErrorKind::InvalidData.into())
            } else {
                Ok(!line.is_empty())
            };
        }
        let (end, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(index) => (index + 1, true),
            None => (available.len(), false),
        };
        if line.len() + end > limit {
            too_long = true;
        } else {
            line.extend_from_slice(&available[..end]);
        }
        reader.consume(end);
        if done {
            return if too_long {
                Err(std::io::ErrorKind::InvalidData.into())
            } else {
                Ok(true)
            };
        }
    }
}

fn handled<E: Clone>(text: &str, state: &Shared<E>, on_line: &OnLine<E>) -> bool {
    match on_line(text) {
        Line::Other => false,
        Line::Handled => true,
        Line::Close(error) => {
            state.lock().expect("agent state").close(error);
            true
        }
    }
}

async fn read_stdout<E: Clone>(
    mut reader: impl AsyncBufRead + Unpin,
    state: Shared<E>,
    stdin: Stdin,
    incoming: mpsc::UnboundedSender<Incoming>,
    on_line: OnLine<E>,
    ends: Ends<E>,
) {
    let mut line = Vec::new();
    let stopped = loop {
        match read_line(&mut reader, &mut line, MAX_LINE).await {
            Ok(true) => {}
            Ok(false) => break ends.stopped,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                break ends.too_large;
            }
            Err(_) => break ends.stopped,
        }
        let text = String::from_utf8_lossy(&line);
        if handled(&text, &state, &on_line) {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        dispatch(message, &state, &stdin, &incoming, ends.denied).await;
    };
    state.lock().expect("agent state").close(stopped);
}

async fn dispatch<E>(
    message: Value,
    state: &Shared<E>,
    stdin: &Stdin,
    incoming: &mpsc::UnboundedSender<Incoming>,
    denied: &str,
) {
    let method = message["method"].as_str();
    match (method, message.get("id")) {
        (None, Some(id)) => {
            let Some(id) = id.as_u64() else { return };
            let result = match message.get("error") {
                Some(error) => Err(Call::Rpc {
                    code: error["code"].as_i64().unwrap_or(0),
                    message: error["message"].as_str().unwrap_or_default().to_owned(),
                }),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            if let Some(waiter) = state.lock().expect("agent state").pending.remove(&id) {
                let _ = waiter.send(result);
            }
        }
        (Some(method), Some(id)) => {
            let reply = if method == "session/request_permission" {
                json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": {"outcome": "cancelled"}}})
            } else {
                json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": -32601,
                    "message": denied,
                }})
            };
            let _ = write(stdin, &reply).await;
            let _ = incoming.send(Incoming::ToolRequest);
        }
        (Some("session/update"), None) => {
            let _ = incoming.send(Incoming::Update(
                message.get("params").cloned().unwrap_or(Value::Null),
            ));
        }
        _ => {}
    }
}

async fn read_stderr<E: Clone>(
    mut reader: impl AsyncBufRead + Unpin,
    state: Shared<E>,
    on_line: OnLine<E>,
) {
    let mut line = Vec::new();
    loop {
        match read_line(&mut reader, &mut line, MAX_STDERR_LINE).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(_) => return,
        }
        handled(&String::from_utf8_lossy(&line), &state, &on_line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lines_over_the_limit_fail_without_reading_them_whole() {
        let data = format!("{}\nnext\n", "x".repeat(100));
        let mut reader = BufReader::with_capacity(16, data.as_bytes());
        let mut line = Vec::new();
        assert!(read_line(&mut reader, &mut line, 50).await.is_err());
        assert!(read_line(&mut reader, &mut line, 50).await.unwrap());
        assert_eq!(line, b"next\n");
        assert!(!read_line(&mut reader, &mut line, 50).await.unwrap());
    }
}
