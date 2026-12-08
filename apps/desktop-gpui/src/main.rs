use std::path::PathBuf;

use anlg_desktop_identity::Locations;
use desktop_gpui::launch::{self, Launch, Mode, Storage};
use desktop_gpui::{application::ApplicationView, workspace::assets::Assets};
use desktop_gpui::{
    native_events::{MenuState, NativeEvents},
    platform::{
        package::{self, AppIds},
        windows::WindowIdentity,
    },
    ui::theme::UiFonts,
};
use desktop_runtime::{Profile, RuntimeHandle, Startup};
use gpui::AppContext;
use tracing_subscriber::prelude::*;

fn main() -> anyhow::Result<()> {
    desktop_gpui::startup_timing::mark("main");
    desktop_gpui::startup_timing::mark_process_start();
    let (mode, urls) = match launch::parse(
        std::env::args_os().skip(1),
        launch::COMPILED_CHANNEL,
        cfg!(debug_assertions),
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from),
    )? {
        Launch::Help => {
            println!("{}", launch::HELP);
            return Ok(());
        }
        Launch::CrashReporter => return Ok(()),
        Launch::Package => {
            println!("{}", package::report());
            return Ok(());
        }
        Launch::Run { mode, urls } => (mode, urls),
    };
    desktop_gpui::startup_timing::mark("t_parsed");
    // Before an update can replace it: a deb update leaves `/proc/self/exe` deleted.
    desktop_gpui::platform::windows::remember_launch(
        package::launch_executable().ok(),
        launch::relaunch_args(std::env::args_os().skip(1)),
    );
    let (storage, database, login_profile) = match mode {
        Mode::Sandbox(launch_profile) => {
            let pointer = launch_profile.with_extension("storage.json");
            let profile = if pointer.exists() {
                let path: PathBuf = serde_json::from_slice(&std::fs::read(&pointer)?)?;
                anyhow::ensure!(
                    path.is_absolute() && path.is_dir(),
                    "Stored native profile location is not available"
                );
                path
            } else {
                launch_profile.clone()
            };
            let database = profile.join("library.sqlite");
            let storage = Storage {
                channel: None,
                root: profile.clone(),
                database_dir: profile,
                pointer: Some(pointer),
            };
            (storage, database, launch_profile)
        }
        Mode::Channel(channel) => {
            let locations = Locations::resolve(channel.identifier())
                .ok_or_else(|| anyhow::anyhow!("The application data directory is unavailable"))?;
            let storage = Storage::channel(channel, &locations);
            let root = storage.root.clone();
            (storage, locations.database(), root)
        }
    };
    desktop_gpui::startup_timing::mark("t_storage");
    if storage.channel.is_some() {
        let (telemetry, crash) = desktop_gpui::telemetry::load_startup_consent(&database);
        desktop_gpui::telemetry::set_telemetry_enabled(telemetry);
        desktop_gpui::telemetry::set_crash_reporting_enabled(crash);
    }
    desktop_gpui::startup_timing::mark("t_consent");
    let _sentry_guard = desktop_gpui::telemetry::init_sentry(storage.channel);
    desktop_gpui::startup_timing::mark("t_sentry");
    let fmt_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let sentry_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,ort=warn,tantivy=error"));
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(desktop_gpui::telemetry::redacting_stderr())
                .with_filter(fmt_filter),
        )
        .with(desktop_gpui::telemetry::sentry_tracing_layer().with_filter(sentry_filter))
        .init();
    desktop_gpui::startup_timing::mark("t_tracing");
    desktop_gpui::telemetry::init_analytics(storage.channel, storage.shipping_store());
    desktop_gpui::startup_timing::mark("t_analytics");
    let events = NativeEvents::default();
    // Before the runtime takes the profile, which the running instance holds.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    let Some(instance) = desktop_gpui::platform::single_instance::claim(&storage.root, &urls, {
        let events = events.clone();
        move |urls| events.relaunched(urls)
    })?
    else {
        return Ok(());
    };
    #[cfg(target_os = "windows")]
    {
        desktop_gpui::platform::updater::hold_executable_lock();
        desktop_gpui::platform::updater::cleanup_stale_installers();
    }
    desktop_gpui::startup_timing::mark("t_single_instance");
    events.open_urls(urls);
    let startup = match storage.channel {
        Some(channel) => Startup {
            takeover: Some(anlg_desktop_identity::takeover::Takeover {
                version: package::VERSION.into(),
                at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                bundle: package::bundle_type().map(|kind| format!("{kind:?}")),
            }),
            ..Startup::shipping(storage.vault(), channel.identifier())
        },
        None => Startup::default(),
    };
    let (runtime, ready) = RuntimeHandle::start_with(Profile { database }, startup)?;
    desktop_gpui::startup_timing::mark("t_runtime_started");
    let lock = desktop_gpui::application::lock::StartupLock::request(&runtime);
    let note_list = desktop_gpui::workspace::StartupNoteList::request(&runtime);
    let shipping_zoom = storage
        .shipping_webview()
        .and_then(|mirror| mirror.read().ok().flatten())
        .and_then(|mirror| {
            mirror
                .get(anlg_desktop_identity::webview_storage::ZOOM_FACTOR)
                .map(str::to_owned)
        });
    let zoom = desktop_gpui::zoom::Zoom::load_or(storage.root.join("zoom.json"), shipping_zoom);
    desktop_gpui::startup_timing::mark("t_zoom");
    let application = zoom.application().with_assets(Assets);
    desktop_gpui::startup_timing::mark("t_gpui_app");
    events.install(&application);
    // A `--profile` run of a channel build leaves the installed app's link handler alone.
    if let Some(channel) = storage.channel {
        desktop_gpui::platform::deeplinks::register_handler(channel);
    }
    desktop_gpui::startup_timing::mark("t_deeplinks");
    application.run(move |cx| {
        desktop_gpui::startup_timing::mark("t_app_run");
        let ids = AppIds::current();
        cx.set_app_identity(ids.app_user_model_id, ids.name);
        cx.set_global(zoom);
        cx.set_global(desktop_gpui::i18n::LocaleState::default());
        UiFonts::init(cx);
        desktop_gpui::startup_timing::mark("t_fonts");
        use desktop_gpui::platform::system_settings::{Installed, NativeSettings};
        match NativeSettings::for_profile(storage.channel, &login_profile) {
            Ok(native) => cx.set_global(Installed(std::sync::Arc::new(native))),
            Err(error) => tracing::warn!(%error, "native setting side effects are unavailable"),
        }
        desktop_gpui::startup_timing::mark("t_native_settings");
        desktop_gpui::meeting::automation::NativePlatform::install(cx);
        cx.set_global(desktop_gpui::platform::device_auth::Installed(
            std::sync::Arc::new(desktop_gpui::platform::device_auth::NativeDeviceAuth),
        ));
        desktop_gpui::startup_timing::mark("t_native_platform");
        match desktop_gpui::meeting::schedule::apps::DetectMeetingApps::spawn() {
            Ok(apps) => cx.set_global(desktop_gpui::meeting::schedule::apps::InstalledMeetingApps(
                std::sync::Arc::new(apps),
            )),
            Err(error) => tracing::warn!(%error, "meeting app automation is unavailable"),
        }
        desktop_gpui::startup_timing::mark("t_meeting_apps");
        let (mut handles, errors) = events.attach(cx);
        for error in errors {
            tracing::warn!("{error}");
        }
        desktop_gpui::startup_timing::mark("t_events_attach");
        cx.set_global(lock);
        cx.set_global(note_list);
        let result = cx.open_window(
            WindowIdentity::Main
                .options(None, cx)
                .expect("valid default window"),
            move |window, cx| {
                let root =
                    cx.new(|cx| ApplicationView::new(runtime.clone(), ready, storage, window, cx));
                let root_weak = root.downgrade();
                // Like shipping, closing the main window hides it; the app keeps running.
                window.on_window_should_close(cx, move |window, cx| {
                    let _ = root_weak.update(cx, |root, cx| root.close_main(window, cx));
                    false
                });
                root
            },
        );
        desktop_gpui::startup_timing::mark("window_opened");
        match result {
            Ok(main) => {
                let mut dock = desktop_gpui::platform::dock::DockIndicator::default();
                cx.spawn(async move |cx| {
                    loop {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(100))
                            .await;
                        let done = cx.update(|cx| {
                            let Ok((tray, update, phase)) = main.update(cx, |view, _, cx| {
                                view.native_tick(cx);
                                (view.tray_model(), view.update_menu(), view.dock_phase())
                            }) else {
                                return true;
                            };
                            dock.sync(phase);
                            let locale = desktop_gpui::i18n::current_locale(cx);
                            let fullscreen = cx
                                .active_window()
                                .and_then(|window| {
                                    window
                                        .update(cx, |_, window, _| window.is_fullscreen())
                                        .ok()
                                })
                                .unwrap_or(false);
                            handles.set_update_menu(update.clone());
                            events.sync_menus(
                                &mut handles,
                                MenuState {
                                    update: (update.label_for(locale).into(), update.enabled()),
                                    fullscreen,
                                    locale,
                                },
                                cx,
                            );
                            events.poll(&mut handles, &tray, main, cx);
                            false
                        });
                        if done {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(error) => {
                tracing::error!(%error, "native window could not open");
                cx.quit();
            }
        }
        cx.activate(true);
    });
    // The replacement serves this profile's launches next.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    drop(instance);
    #[cfg(target_os = "windows")]
    desktop_gpui::platform::updater::release_executable_lock();
    desktop_gpui::platform::windows::run_requested_restart()?;
    Ok(())
}
