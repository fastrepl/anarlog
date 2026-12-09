//! What reaches past GPUI to the OS: system file dialogs and alerts, files, folders and links
//! opened in other apps, permission prompts and completion sounds. The screens harness renders
//! without a window and calls [`go_headless`] first, so no capture can show a system dialog,
//! launch an app or play a sound, whatever it clicks. GPUI's own calls (`open_url`,
//! `prompt_for_paths`, `reveal_path`, ...) already go to its test platform there.

use std::{
    ffi::OsStr,
    future::Future,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

static HEADLESS: AtomicBool = AtomicBool::new(false);

/// Turns every dialog, launch, prompt and sound above into a no-op for the rest of the process.
pub fn go_headless() {
    HEADLESS.store(true, Ordering::Relaxed);
}

pub fn headless() -> bool {
    HEADLESS.load(Ordering::Relaxed)
}

/// Opens a file, folder or URL in its default app.
pub fn open(target: impl AsRef<OsStr>) -> std::io::Result<()> {
    if headless() {
        return Ok(());
    }
    open::that(target)
}

/// Shows an `rfd` dialog; headless, it answers as if cancelled without showing anything.
pub fn dialog<T, F: Future<Output = Option<T>>>(
    show: impl FnOnce() -> F,
) -> impl Future<Output = Option<T>> {
    let shown = (!headless()).then(show);
    async move {
        match shown {
            Some(shown) => shown.await,
            None => None,
        }
    }
}

/// Resolves a starting folder for save/open dialogs, falling back to Downloads or the user's
/// home directory when the caller passed an empty or non-existent path (for example when `HOME`
/// is unset on Windows).
pub fn resolve_dialog_directory(directory: &Path) -> Option<PathBuf> {
    if !directory.as_os_str().is_empty() {
        if directory.is_dir() {
            return Some(directory.to_path_buf());
        }
        if let Some(parent) = directory.parent().filter(|parent| parent.is_dir()) {
            return Some(parent.to_path_buf());
        }
    }
    dirs::download_dir()
        .filter(|path| path.is_dir())
        .or_else(|| dirs::home_dir().filter(|path| path.is_dir()))
}

/// Keeps a live native window registered as a parent for modal OS dialogs until dropped.
pub struct DialogParentGuard(
    #[cfg_attr(not(any(target_os = "windows", target_os = "linux")), allow(dead_code))] Option<u64>,
);

impl DialogParentGuard {
    pub fn focus(&self) {
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if let Some(id) = self.0 {
            dialog_parents::focus(id);
        }
    }
}

impl Drop for DialogParentGuard {
    fn drop(&mut self) {
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if let Some(id) = self.0.take() {
            dialog_parents::unregister(id);
        }
    }
}

/// Registers an open GPUI window so `file_dialog` and `message_dialog` attach to it on Windows
/// and Linux X11. Wayland `wl_surface` handles are skipped because `ashpd` exports them using a
/// raw `wl_display` pointer that is unsafe to touch from background dialog threads.
pub fn register_dialog_parent(
    handle: Option<raw_window_handle::RawWindowHandle>,
) -> DialogParentGuard {
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        DialogParentGuard(dialog_parents::register(handle))
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = handle;
        DialogParentGuard(None)
    }
}

/// An `rfd::AsyncFileDialog` parented to the active native window on Windows and Linux X11.
pub fn file_dialog() -> rfd::AsyncFileDialog {
    let dialog = rfd::AsyncFileDialog::new();
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let dialog = match dialog_parents::current() {
        Some(parent) => dialog.set_parent(&parent),
        None => dialog,
    };
    dialog
}

/// An `rfd::AsyncMessageDialog` parented to the active native window on Windows and Linux X11.
pub fn message_dialog() -> rfd::AsyncMessageDialog {
    let dialog = rfd::AsyncMessageDialog::new();
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let dialog = match dialog_parents::current() {
        Some(parent) => dialog.set_parent(&parent),
        None => dialog,
    };
    dialog
}

/// Whether a `message_dialog` can be seen: on Linux rfd shows it with zenity and, without
/// zenity, answers it as cancelled. Headless, dialogs answer without showing.
pub fn message_dialogs_available() -> bool {
    #[cfg(target_os = "linux")]
    if !headless() {
        return std::env::var_os("PATH").is_some_and(|paths| {
            std::env::split_paths(&paths).any(|dir| dir.join("zenity").is_file())
        });
    }
    true
}

#[cfg(any(target_os = "windows", target_os = "linux", test))]
mod dialog_parents {
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    use std::sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    };

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    use raw_window_handle::{
        DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
        RawWindowHandle, WindowHandle,
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Token {
        #[cfg(any(target_os = "windows", test))]
        Win32(std::num::NonZeroIsize),
        #[cfg(any(target_os = "linux", test))]
        X11(std::num::NonZeroU32),
    }

    #[derive(Default)]
    pub(super) struct Registry {
        windows: Vec<(u64, Token)>,
        active: Option<u64>,
    }

    impl Registry {
        pub(super) fn push(&mut self, id: u64, token: Token) {
            self.windows.push((id, token));
        }

        pub(super) fn focus(&mut self, id: u64) {
            if self.windows.iter().any(|(existing, _)| *existing == id) {
                self.active = Some(id);
            }
        }

        pub(super) fn remove(&mut self, id: u64) {
            self.windows.retain(|(existing, _)| *existing != id);
            if self.active == Some(id) {
                self.active = None;
            }
        }

        pub(super) fn active_token(&self) -> Option<Token> {
            self.active
                .and_then(|id| {
                    self.windows
                        .iter()
                        .find_map(|(existing, token)| (*existing == id).then_some(*token))
                })
                .or_else(|| self.windows.last().map(|(_, token)| *token))
        }
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
        windows: Vec::new(),
        active: None,
    });

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub(super) fn register(handle: Option<RawWindowHandle>) -> Option<u64> {
        let token = match handle {
            #[cfg(target_os = "windows")]
            Some(RawWindowHandle::Win32(handle)) => Token::Win32(handle.hwnd),
            #[cfg(target_os = "linux")]
            Some(RawWindowHandle::Xcb(handle)) => Token::X11(handle.window),
            _ => return None,
        };
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(id, token);
        Some(id)
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub(super) fn focus(id: u64) {
        REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .focus(id);
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub(super) fn unregister(id: u64) {
        REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(id);
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub(super) struct NativeParent(Token);

    #[cfg(target_os = "windows")]
    fn is_live(token: Token) -> bool {
        match token {
            Token::Win32(hwnd) => {
                // SAFETY: IsWindow only checks whether the HWND still refers to a live window.
                unsafe {
                    windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(
                        windows::Win32::Foundation::HWND(hwnd.get() as *mut _),
                    ))
                }
                .as_bool()
            }
            #[cfg(test)]
            Token::X11(_) => false,
        }
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub(super) fn current() -> Option<NativeParent> {
        let token = REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_token()?;
        #[cfg(target_os = "windows")]
        if !is_live(token) {
            return None;
        }
        Some(NativeParent(token))
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    impl HasWindowHandle for NativeParent {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let raw = match self.0 {
                #[cfg(target_os = "windows")]
                Token::Win32(hwnd) => {
                    RawWindowHandle::Win32(raw_window_handle::Win32WindowHandle::new(hwnd))
                }
                #[cfg(target_os = "linux")]
                Token::X11(window) => {
                    RawWindowHandle::Xcb(raw_window_handle::XcbWindowHandle::new(window))
                }
                #[cfg(all(test, not(target_os = "windows")))]
                Token::Win32(_) => return Err(HandleError::Unavailable),
                #[cfg(all(test, not(target_os = "linux")))]
                Token::X11(_) => return Err(HandleError::Unavailable),
            };
            // SAFETY: On Windows we verified `IsWindow` above; on X11 the XID is a value handle.
            Ok(unsafe { WindowHandle::borrow_raw(raw) })
        }
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    impl HasDisplayHandle for NativeParent {
        fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
            #[cfg(target_os = "windows")]
            {
                Ok(DisplayHandle::windows())
            }
            #[cfg(target_os = "linux")]
            {
                let raw = RawDisplayHandle::Xcb(raw_window_handle::XcbDisplayHandle::new(None, 0));
                // SAFETY: X11 portal WindowIdentifier only formats the XID and does not dereference
                // a null XCB connection pointer.
                Ok(unsafe { DisplayHandle::borrow_raw(raw) })
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::num::{NonZeroIsize, NonZeroU32};

        use super::*;

        #[test]
        fn dialog_parent_registry_preserves_active_window_when_auxiliary_windows_register() {
            let mut registry = Registry::default();
            let main = Token::Win32(NonZeroIsize::new(101).unwrap());
            let auxiliary = Token::X11(NonZeroU32::new(202).unwrap());
            let note = Token::Win32(NonZeroIsize::new(303).unwrap());

            // Fallback works before any activation event arrives.
            registry.push(1, main);
            assert_eq!(registry.active_token(), Some(main));

            // Registering an unfocused auxiliary window must not replace the active parent.
            registry.focus(1);
            registry.push(2, auxiliary);
            assert_eq!(registry.active_token(), Some(main));

            // Focusing another window switches the parent, and closing it falls back.
            registry.push(3, note);
            assert_eq!(registry.active_token(), Some(main));
            registry.focus(3);
            assert_eq!(registry.active_token(), Some(note));
            registry.remove(3);
            assert_eq!(registry.active_token(), Some(auxiliary));
            registry.focus(1);
            assert_eq!(registry.active_token(), Some(main));
            registry.remove(1);
            assert_eq!(registry.active_token(), Some(auxiliary));
            registry.remove(2);
            assert_eq!(registry.active_token(), None);
        }
    }
}

/// Like the shipping app, selects the file in the file manager, else opens its folder.
#[cfg(target_os = "linux")]
pub fn reveal_path(path: &std::path::Path) {
    if headless() {
        return;
    }
    let path = path.to_path_buf();
    if let Err(error) = std::thread::Builder::new()
        .name("native-reveal".into())
        .spawn(move || {
            futures::executor::block_on(async move {
                let Err(error) = select_in_file_manager(&path).await else {
                    return;
                };
                tracing::debug!(%error, "could not select file through the file manager");
                let result = async {
                    use std::os::fd::AsFd;

                    let file = std::fs::File::open(&path)?;
                    ashpd::desktop::open_uri::OpenDirectoryRequest::default()
                        .send(&file.as_fd())
                        .await?
                        .response()?;
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                if let Err(error) = result {
                    tracing::warn!(%error, "could not reveal file through desktop portal");
                    let directory = if path.is_dir() {
                        Some(path.as_path())
                    } else {
                        path.parent()
                    };
                    if let Some(directory) = directory
                        && let Err(error) = open(directory)
                    {
                        tracing::error!(%error, "could not open containing folder");
                    }
                }
            });
        })
    {
        tracing::error!(%error, "could not start native reveal thread");
    }
}

#[cfg(target_os = "linux")]
async fn select_in_file_manager(path: &std::path::Path) -> anyhow::Result<()> {
    let uri = ashpd::url::Url::from_file_path(path)
        .map_err(|()| anyhow::anyhow!("{} is not an absolute path", path.display()))?;
    ashpd::zbus::Connection::session()
        .await?
        .call_method(
            Some("org.freedesktop.FileManager1"),
            "/org/freedesktop/FileManager1",
            Some("org.freedesktop.FileManager1"),
            "ShowItems",
            &(vec![uri.as_str()], ""),
        )
        .await?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn reveal_outside_tokio_selects_the_file_before_opening_its_parent() {
        use std::{
            io::BufRead,
            os::unix::fs::PermissionsExt,
            path::{Path, PathBuf},
            process::Stdio,
            time::Duration,
        };

        const FILE: &str = "ANLG_REVEAL_TEST_FILE";
        const RESULT: &str = "ANLG_REVEAL_TEST_RESULT";
        const EXPECTED: &str = "ANLG_REVEAL_TEST_EXPECTED";
        const FILE_MANAGER: &str = "ANLG_REVEAL_TEST_FILE_MANAGER";
        // Isolate D-Bus and opener environment from parallel tests and the user's desktop.
        if let Some(file) = std::env::var_os(FILE) {
            let result = PathBuf::from(std::env::var_os(RESULT).unwrap());
            let expected = std::env::var(EXPECTED).unwrap();
            if std::env::var_os(FILE_MANAGER).is_some() {
                serve_file_manager(result.clone());
            }
            assert!(tokio::runtime::Handle::try_current().is_err());
            super::reveal_path(Path::new(&file));
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::fs::read_to_string(&result).ok().as_deref() != Some(expected.as_str()) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "reveal did not reach {expected}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("export.txt");
        std::fs::write(&file, "exported note").unwrap();
        let opener = directory.path().join("xdg-open");
        std::fs::write(
            &opener,
            "#!/bin/sh\nprintf '%s' \"$1\" > \"$ANLG_REVEAL_TEST_RESULT\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o700)).unwrap();
        let reveal = |bus: &str, expected: &str, file_manager: bool| {
            let result = directory.path().join("revealed");
            let _ = std::fs::remove_file(&result);
            let mut child = crate::platform::process::command(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "platform::os::tests::reveal_outside_tokio_selects_the_file_before_opening_its_parent",
                    "--nocapture",
                ])
                .env(FILE, &file)
                .env(RESULT, result)
                .env(EXPECTED, expected)
                .env("PATH", directory.path())
                .env("DBUS_SESSION_BUS_ADDRESS", bus);
            if file_manager {
                child.env(FILE_MANAGER, "1");
            }
            child.output().unwrap()
        };
        let succeeded = |output: std::process::Output| {
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };

        let absent = format!(
            "unix:path={}",
            directory.path().join("absent-bus").display()
        );
        succeeded(reveal(&absent, directory.path().to_str().unwrap(), false));

        // A private bus without service activation, so only the fake file manager answers.
        let config = directory.path().join("bus.conf");
        std::fs::write(
            &config,
            format!(
                "<busconfig><type>session</type><listen>unix:path={}</listen>\
                 <policy context=\"default\"><allow send_destination=\"*\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
                directory.path().join("bus").display()
            ),
        )
        .unwrap();
        let mut bus = crate::platform::process::command("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon runs the private test bus");
        let mut address = String::new();
        std::io::BufReader::new(bus.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let uri = ashpd::url::Url::from_file_path(&file).unwrap();
        let selected = reveal(address.trim(), uri.as_str(), true);
        bus.kill().unwrap();
        bus.wait().unwrap();
        succeeded(selected);
    }

    /// Answers `ShowItems` on the session bus by writing the URIs it was asked to select.
    fn serve_file_manager(result: std::path::PathBuf) {
        use ashpd::zbus::{Connection, MessageStream, message::Type};
        use futures::StreamExt;

        let (ready, serving) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            futures::executor::block_on(async move {
                let connection = Connection::session().await.unwrap();
                let mut calls = MessageStream::from(&connection);
                connection
                    .request_name("org.freedesktop.FileManager1")
                    .await
                    .unwrap();
                ready.send(()).unwrap();
                while let Some(Ok(call)) = calls.next().await {
                    let header = call.header();
                    if header.message_type() != Type::MethodCall
                        || header
                            .member()
                            .is_none_or(|member| member.as_str() != "ShowItems")
                    {
                        continue;
                    }
                    let (uris, _): (Vec<String>, String) = call.body().deserialize().unwrap();
                    std::fs::write(&result, uris.join("\n")).unwrap();
                    connection.reply(&header, &()).await.unwrap();
                }
            });
        });
        serving
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("fake file manager owns its bus name");
    }
}
