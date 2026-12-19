# `desktop-gpui`

Conventions for state and async work in the native desktop app. Commands and CI checks are in the root `AGENTS.md`.

## State and async work

- A GPUI `Task` that serves a piece of state lives in that state's field or enum variant, so replacing or dropping the state cancels the work. Detach only work that must outlive its view.
- Don't detach a `Task<Result<_>>` or drop a fallible call with `let _ =` without logging the error. Only `ERROR` becomes a Sentry event (`src/telemetry/sentry.rs`), so log lost audio, lost transcript text or a failed save at `error!`.
- Log a failure you otherwise drop with `crate::log_err!(result)`, which Sentry groups by call site. GPUI's `detach_and_log_err` and gpui_util's `log_err` reach Sentry without a location, so every failure they log lands in one issue; inside a task, log with `log_err!` before it ends instead.
- Store what a worker reports and filter by phase or mode when rendering. A projection that drops data while a capture is starting loses it for good.

## Tests

- Wait on a condition or an explicit completion signal, never on a fixed number of sleeps or loop rounds. The database, sync and capture run on tokio threads that `run_until_parked` doesn't drain.
