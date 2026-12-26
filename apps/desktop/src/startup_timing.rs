use std::{
    io::Write,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

struct Timing {
    start: Instant,
    file: Option<PathBuf>,
}

static TIMING: OnceLock<Option<Timing>> = OnceLock::new();
static REACHED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

fn timing() -> Option<&'static Timing> {
    TIMING
        .get_or_init(|| {
            let target = std::env::var_os("ANLG_STARTUP_TIMING")?;
            let file = PathBuf::from(target);
            Some(Timing {
                start: Instant::now(),
                file: (file.is_absolute() && crate::device_only::permits_launch_path(&file))
                    .then_some(file),
            })
        })
        .as_ref()
}

fn first(mark: &'static str) -> bool {
    let mut reached = REACHED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if reached.contains(&mark) {
        return false;
    }
    reached.push(mark);
    true
}

fn record(timing: &Timing, mark: &'static str) {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let line = format!(
        "anarlog-startup {mark} epoch_us={} main_ms={:.1}\n",
        epoch.as_micros(),
        timing.start.elapsed().as_secs_f64() * 1000.0
    );
    let written = timing.file.as_ref().map(|file| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .and_then(|mut file| file.write_all(line.as_bytes()))
    });
    if !matches!(written, Some(Ok(()))) {
        eprint!("{line}");
    }
}

pub fn mark(mark: &'static str) {
    if let Some(timing) = timing()
        && first(mark)
    {
        record(timing, mark);
    }
}

pub fn mark_after_frame(window: &gpui::Window, mark: &'static str) {
    if let Some(timing) = timing()
        && first(mark)
    {
        window.on_next_frame(move |_, _| record(timing, mark));
    }
}
