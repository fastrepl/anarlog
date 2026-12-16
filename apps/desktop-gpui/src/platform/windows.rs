/// What runs once the app has quit through the drain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Restart {
    /// The app again, from the package it was launched from.
    App,
    /// A downloaded NSIS update, which replaces the install and then relaunches the app.
    Installer(std::path::PathBuf),
}

static RESTART: std::sync::Mutex<Option<Restart>> = std::sync::Mutex::new(None);
static LAUNCH: std::sync::OnceLock<(Option<std::path::PathBuf>, Vec<std::ffi::OsString>)> =
    std::sync::OnceLock::new();

pub fn request_restart(restart: Restart) {
    *RESTART.lock().unwrap_or_else(|error| error.into_inner()) = Some(restart);
}

/// A relaunch or installer is already set to run once the app has quit.
pub fn restart_requested() -> bool {
    RESTART
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .is_some()
}

/// What a restart relaunches and with which arguments, recorded at launch before an update
/// can replace the executable.
pub fn remember_launch(executable: Option<std::path::PathBuf>, arguments: Vec<std::ffi::OsString>) {
    let _ = LAUNCH.set((executable, arguments));
}

/// Matches `tauri-plugin-updater`'s `escape_nsis_current_exe_arg` so NSIS's `GetOptions` parser
/// keeps values containing `/`, spaces, or tabs intact after `/ARGS`.
#[cfg(any(windows, test))]
fn escape_nsis_arg(arg: &std::ffi::OsStr) -> String {
    let arg = arg.to_string_lossy();
    let quote = arg.is_empty() || arg.chars().any(|c| c == ' ' || c == '\t' || c == '/');
    let mut escaped = String::with_capacity(arg.len() + 2);
    if quote {
        escaped.push('"');
    }
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else {
            if ch == '"' {
                for _ in 0..=backslashes {
                    escaped.push('\\');
                }
            }
            backslashes = 0;
        }
        escaped.push(ch);
    }
    if quote {
        for _ in 0..backslashes {
            escaped.push('\\');
        }
        escaped.push('"');
    }
    escaped
}

/// Starts the requested restart, once. macOS runs it just before quitting, since quitting there
/// ends the process; Linux and Windows run it after the run loop has returned and released the
/// single-instance claim.
pub fn run_requested_restart() -> std::io::Result<()> {
    let restart = RESTART
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    let Some(restart) = restart else {
        return Ok(());
    };
    let (executable, arguments) = LAUNCH.get().cloned().unwrap_or_default();
    let mut command = match restart {
        Restart::App => {
            let mut command = super::process::command(match executable {
                Some(executable) => executable,
                None => std::env::current_exe()?,
            });
            command.args(arguments);
            command
        }
        Restart::Installer(installer) => {
            let mut command = super::process::command(installer);
            command.args(crate::platform::updater::NSIS_UPDATE_ARGS);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                for arg in &arguments {
                    command.raw_arg(escape_nsis_arg(arg));
                }
            }
            #[cfg(not(windows))]
            command.args(arguments);
            command
        }
    };
    command.spawn().map(drop)
}

use desktop_runtime::{Result, ServiceError, SessionId};
use gpui::{
    App, Bounds, Pixels, TitlebarOptions, Window, WindowBounds, WindowDecorations, WindowKind,
    WindowOptions, point, px, size,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WindowIdentity {
    Main,
    Note(SessionId),
    Composer,
    FloatingBar,
    LiveCaption,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Frame {
    fn valid(self) -> bool {
        [self.x, self.y, self.width, self.height]
            .iter()
            .all(|v| v.is_finite())
            && self.width > 0.0
            && self.height > 0.0
    }

    fn overlap(self, other: Self) -> (f32, f32) {
        (
            ((self.x + self.width).min(other.x + other.width) - self.x.max(other.x)).max(0.0),
            ((self.y + self.height).min(other.y + other.height) - self.y.max(other.y)).max(0.0),
        )
    }

    fn bounds(self) -> Bounds<Pixels> {
        Bounds::new(
            point(px(self.x), px(self.y)),
            size(px(self.width), px(self.height)),
        )
    }
}

/// Frames and work areas use physical pixels; scales describe the saved and current display.
pub fn restore(
    saved: Frame,
    old_scale: f32,
    new_scale: f32,
    work_areas: &[Frame],
) -> Result<Frame> {
    if !saved.valid()
        || !old_scale.is_finite()
        || !new_scale.is_finite()
        || old_scale <= 0.0
        || new_scale <= 0.0
        || work_areas.is_empty()
        || work_areas.iter().any(|area| !area.valid())
    {
        return Err(ServiceError::Failed(
            "Invalid saved window geometry or display configuration".into(),
        ));
    }
    let mut frame = Frame {
        width: saved.width / old_scale * new_scale,
        height: saved.height / old_scale * new_scale,
        ..saved
    };
    let titlebar = Frame {
        height: frame.height.min(32.0 * new_scale),
        ..frame
    };
    if work_areas.iter().any(|area| {
        let (width, height) = titlebar.overlap(*area);
        width >= titlebar.width.min(128.0 * new_scale)
            && height >= titlebar.height.min(16.0 * new_scale)
    }) {
        return Ok(frame);
    }
    let area = work_areas
        .iter()
        .max_by(|a, b| {
            let (aw, ah) = frame.overlap(**a);
            let (bw, bh) = frame.overlap(**b);
            (aw * ah).total_cmp(&(bw * bh))
        })
        .filter(|area| {
            let (w, h) = frame.overlap(**area);
            w * h > 0.0
        })
        .unwrap_or(&work_areas[0]);
    frame.x = area.x + (area.width - frame.width).max(0.0) / 2.0;
    frame.y = area.y + (area.height - frame.height).max(0.0) / 2.0;
    Ok(frame)
}

impl WindowIdentity {
    pub fn label(&self) -> String {
        match self {
            Self::Main => "main".into(),
            Self::Note(id) => format!("note-{}", id.0),
            Self::Composer => "composer".into(),
            Self::FloatingBar => "floating-bar".into(),
            Self::LiveCaption => "live-caption".into(),
        }
    }

    pub fn options(&self, restored_logical: Option<Frame>, cx: &App) -> Result<WindowOptions> {
        let (width, height, minimum, kind) = match self {
            Self::Main => (910.0, 600.0, (500.0, 500.0), WindowKind::Normal),
            Self::Note(_) => (720.0, 820.0, (420.0, 500.0), WindowKind::Normal),
            Self::Composer => (640.0, 180.0, (400.0, 120.0), WindowKind::Floating),
            Self::FloatingBar => (320.0, 64.0, (280.0, 64.0), WindowKind::PopUp),
            Self::LiveCaption => (640.0, 180.0, (320.0, 100.0), WindowKind::Floating),
        };
        let bounds = match restored_logical {
            Some(frame) if frame.valid() => frame.bounds(),
            Some(_) => return Err(ServiceError::Failed("Invalid window bounds".into())),
            None => Bounds::centered(None, size(px(width), px(height)), cx),
        };
        Ok(WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(minimum.0), px(minimum.1))),
            // Linux asks for the desktop's own title bar and draws one only where the desktop
            // declines (GNOME on Wayland).
            window_decorations: matches!(self, Self::Main).then_some(
                if cfg!(target_os = "linux") {
                    WindowDecorations::Server
                } else {
                    WindowDecorations::Client
                },
            ),
            kind,
            focus: !matches!(self, Self::FloatingBar | Self::LiveCaption),
            is_resizable: !matches!(self, Self::FloatingBar),
            is_minimizable: matches!(self, Self::Main | Self::Note(_)),
            titlebar: if matches!(self, Self::Main) && cfg!(target_os = "windows") {
                None
            } else {
                Some(TitlebarOptions {
                    title: (matches!(self, Self::Main) && cfg!(target_os = "linux"))
                        .then(|| "Anarlog".into()),
                    appears_transparent: cfg!(target_os = "macos"),
                    // Matches the shipping window's traffic lights (Tauri offset 12, 25).
                    traffic_light_position: matches!(self, Self::Main | Self::Note(_))
                        .then(|| point(px(12.), px(16.))),
                })
            },
            app_id: crate::platform::package::window_app_id(),
            // Their headers sit in the macOS title bar, so the app moves the window from empty
            // title-bar space (`title_area`) and AppKit leaves drags on text and controls alone.
            app_owns_titlebar_drag: cfg!(target_os = "macos")
                && matches!(self, Self::Main | Self::Note(_)),
            ..Default::default()
        })
    }
}

/// Borderless `NSWindowStyleMaskNonactivatingPanel` (`1 << 7`), omitting `NSWindowStyleMaskTitled`
/// and `FullSizeContentView` so macOS renders no titled chrome or window-level glass wrapper.
#[cfg(target_os = "macos")]
const FLOATING_PANEL_STYLE_MASK: usize = 1 << 7;
/// `CanJoinAllSpaces | Stationary | FullScreenAuxiliary` (`FloatingBarManager.swift`).
#[cfg(target_os = "macos")]
const FLOATING_PANEL_COLLECTION_BEHAVIOR: usize = (1 << 0) | (1 << 4) | (1 << 8);
/// `NSWindowSharingNone` (`0`). Legacy CoreGraphics window capture omits the panel; modern
/// ScreenCaptureKit display capture on macOS 15.4+ can still include it.
#[cfg(target_os = "macos")]
const FLOATING_PANEL_SHARING_NONE: usize = 0;

/// Removes native titled panel chrome, backdrop, and shadow on macOS (`FloatingBarManager.swift`)
/// and excludes the window from Windows screen capture (`WDA_EXCLUDEFROMCAPTURE`), while
/// preventing clicks or drags from taking focus from the active app
/// (`NSWindowStyleMaskNonactivatingPanel` on macOS, `WS_EX_NOACTIVATE` + `MA_NOACTIVATE` on
/// Windows).
///
/// On macOS, `NSWindowSharingNone` omits the panel from legacy CoreGraphics capture (such as
/// `screencapture`), though ScreenCaptureKit on macOS 15.4+ does not guarantee exclusion.
pub fn configure_floating_panel(window: &Window) {
    #[cfg(target_os = "macos")]
    macos::configure_floating_panel(window);
    #[cfg(target_os = "windows")]
    win32::configure_floating_panel(window);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = window;
}

/// Desired geometry and appearance for a floating panel's native Liquid Glass backdrop,
/// in GPUI logical pixels relative to the panel's bottom-left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloatingGlassBackdrop {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub corner_radius: f32,
    pub dark: bool,
    pub tinted: bool,
    pub interactive: bool,
}

/// Synchronizes a native macOS 26+ `NSGlassEffectView` Liquid Glass backdrop behind the window's
/// GPUI view. Returns `true` when native Liquid Glass is active for this panel, or `false` on
/// platforms or macOS versions that should fall back to GPUI's painted backdrop.
pub fn sync_floating_glass_backdrop(
    window: &Window,
    backdrop: Option<FloatingGlassBackdrop>,
    zoom: f32,
) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::sync_floating_glass_backdrop(window, backdrop, zoom)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (window, backdrop, zoom);
        false
    }
}

/// Action returned by the floating-drag controller on each Windows global pointer poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatingDragPoll {
    Wait,
    Move(i32, i32),
    Stop,
}

/// Screen-coordinate anchor captured when a left-button press starts on a floating panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloatingDragAnchor {
    pointer_x: f64,
    pointer_y: f64,
    origin_x: f64,
    origin_y: f64,
}

impl FloatingDragAnchor {
    #[cfg(test)]
    pub(crate) fn new(pointer_x: f64, pointer_y: f64, origin_x: f64, origin_y: f64) -> Self {
        Self {
            pointer_x,
            pointer_y,
            origin_x,
            origin_y,
        }
    }

    pub(crate) fn pointer(self) -> (f64, f64) {
        (self.pointer_x, self.pointer_y)
    }

    pub(crate) fn next_origin(self, pointer_x: f64, pointer_y: f64) -> (f64, f64) {
        (
            self.origin_x + (pointer_x - self.pointer_x),
            self.origin_y + (pointer_y - self.pointer_y),
        )
    }
}

/// Captures the global pointer and native window origin for dragging a borderless floating panel.
pub fn floating_drag_anchor(window: &Window) -> Option<FloatingDragAnchor> {
    #[cfg(target_os = "macos")]
    {
        appkit::floating_drag_anchor(window)
    }
    #[cfg(target_os = "windows")]
    {
        win32::floating_drag_anchor(window)
    }
    #[cfg(target_os = "linux")]
    {
        linux::floating_drag_anchor(window)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = window;
        None
    }
}

/// Repositions a floating panel relative to its drag anchor using current global pointer
/// coordinates, matching shipping's `FloatingBarView` drag behavior without activating the app.
/// Returns `false` on platforms that delegate dragging to `window.start_window_move()` (Wayland).
pub fn move_floating_panel(window: &Window, anchor: FloatingDragAnchor, cx: &App) -> bool {
    #[cfg(target_os = "macos")]
    {
        appkit::move_floating_panel(window, anchor, cx)
    }
    #[cfg(target_os = "windows")]
    {
        win32::move_floating_panel(window, anchor, cx)
    }
    #[cfg(target_os = "linux")]
    {
        linux::move_floating_panel(window, anchor, cx)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (window, anchor, cx);
        false
    }
}

/// Polls global pointer state while dragging a `WS_EX_NOACTIVATE` floating panel on Windows so
/// drags keep moving smoothly even after the cursor leaves the panel bounds.
pub fn start_floating_drag_poll<F>(window: &Window, cx: &App, on_tick: F) -> Option<gpui::Task<()>>
where
    F: FnMut(Option<(f64, f64)>) -> FloatingDragPoll + 'static,
{
    #[cfg(target_os = "windows")]
    {
        win32::start_floating_drag_poll(window, cx, on_tick)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (window, cx, on_tick);
        None
    }
}

/// Hides only the main window like shipping's `AppWindow::Main.hide` (`orderOut:`), leaving
/// note windows open; the next tray or Dock action brings it back.
pub fn hide_main(window: &Window, cx: &App) -> Result<()> {
    if window.is_fullscreen() {
        window.toggle_fullscreen();
    }
    #[cfg(target_os = "macos")]
    {
        // AppKit reports the resulting focus change synchronously, so order out after GPUI
        // has released the window.
        let native = macos::ns_window(window)?;
        cx.foreground_executor()
            .spawn(async move { macos::order_out(&native) })
            .detach();
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        win32::hide_main(window, cx)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = cx;
        linux::set_visible(window, false)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = cx;
        Err(ServiceError::Unsupported(
            "This platform cannot hide a single window".into(),
        ))
    }
}

/// Shows a main window `hide_main` hid, before GPUI activates it: GPUI's Windows activation
/// restores minimized windows but does not show hidden ones, and its X11 activation only asks
/// the window manager for focus.
pub fn show_main(window: &Window, cx: &App) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        win32::show_main(window, cx)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = cx;
        linux::set_visible(window, true)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (window, cx);
        Ok(())
    }
}

/// Moves the window with the pointer from a mouse-down on a custom title bar or drag region.
/// GPUI's pinned Windows backend leaves `start_window_move` empty, so Windows starts the
/// system move loop itself.
pub fn start_window_move(window: &Window) {
    #[cfg(target_os = "windows")]
    if let Err(error) = win32::start_window_move(window) {
        tracing::warn!(%error, "Could not start moving the window");
    }
    #[cfg(not(target_os = "windows"))]
    #[expect(
        clippy::disallowed_methods,
        reason = "the one place a window move starts"
    )]
    window.start_window_move();
}

/// A Windows release build has no console of its own, so a command-line flag's output goes to
/// the console it was started from unless that output is already redirected.
pub fn attach_parent_console() {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
        };
        if unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }.is_err() {
            let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
        }
    }
}

/// On macOS the app draws in place of the title bar and owns its clicks. A double-click on empty
/// space does what "Double-click a window's title bar to" says; returns whether it was one.
/// Windows and Linux title rows handle their own.
pub fn title_bar_double_click(event: &gpui::MouseDownEvent, window: &Window) -> bool {
    #[cfg(target_os = "macos")]
    if event.click_count == 2 {
        window.titlebar_double_click();
        return true;
    }
    let _ = (event, window);
    false
}

/// The native mouse-down of a title-bar press, which the window move starts from.
#[cfg(target_os = "macos")]
type PressEvent = Option<objc2::rc::Retained<objc2::runtime::AnyObject>>;
#[cfg(not(target_os = "macos"))]
type PressEvent = ();

/// The window whose macOS title-bar space the left button went down in, with that mouse-down.
/// Its next move with that button held moves the window; any other press or release cancels it.
#[derive(Default)]
struct TitleBarPress(Option<(gpui::WindowId, PressEvent)>);

impl gpui::Global for TitleBarPress {}

fn title_bar_press(cx: &App) -> Option<gpui::WindowId> {
    cx.try_global::<TitleBarPress>()
        .and_then(|press| press.0.as_ref().map(|(id, _)| *id))
}

fn take_title_bar_press(cx: &mut App) -> Option<(gpui::WindowId, PressEvent)> {
    title_bar_press(cx)?;
    cx.global_mut::<TitleBarPress>().0.take()
}

/// Empty space in a row that stands in for the macOS title bar. The app owns title-bar dragging
/// there (`app_owns_titlebar_drag`): a drag that starts here moves the window, a double-click
/// does what "Double-click a window's title bar to" says, and a click still reaches what's below.
pub fn title_area() -> gpui::Div {
    use gpui::prelude::*;
    gpui::div()
        .flex_1()
        .min_w_0()
        .h_full()
        .on_mouse_down(gpui::MouseButton::Left, |event, window, cx| {
            if title_bar_double_click(event, window) {
                // Once, however many title areas overlap here.
                cx.stop_propagation();
            } else {
                #[cfg(target_os = "macos")]
                cx.set_global(TitleBarPress(Some((
                    window.window_handle().window_id(),
                    macos::left_mouse_down(),
                ))));
            }
        })
        .when(cfg!(target_os = "macos"), |area| {
            area.child(
                gpui::canvas(
                    |_, _, _| {},
                    |_, _, window, _| follow_title_bar_press(window),
                )
                .absolute()
                .size_full(),
            )
        })
}

/// Moves the window on the first held move after a press in its title-bar space, from where the
/// press was, so the window keeps up with however far the pointer has gone by then, and drops
/// the press on the window's next press or release.
fn follow_title_bar_press(window: &mut Window) {
    let id = window.window_handle().window_id();
    window.on_mouse_event(|_: &gpui::MouseDownEvent, phase, _, cx| {
        if phase.capture() {
            take_title_bar_press(cx);
        }
    });
    window.on_mouse_event(|_: &gpui::MouseUpEvent, _, _, cx| {
        take_title_bar_press(cx);
    });
    window.on_mouse_event(move |event: &gpui::MouseMoveEvent, phase, window, cx| {
        if phase.bubble()
            && event.pressed_button == Some(gpui::MouseButton::Left)
            && title_bar_press(cx) == Some(id)
            && let Some((_, press)) = take_title_bar_press(cx)
        {
            #[cfg(target_os = "macos")]
            if press.is_some_and(|press| macos::drag_window_from(window, &press)) {
                return;
            }
            #[cfg(not(target_os = "macos"))]
            let () = press;
            #[cfg(not(test))]
            start_window_move(window);
            #[cfg(test)]
            let _ = window;
        }
    });
}

/// `title_area` for a row that only needs it on macOS. None elsewhere, so the row keeps its
/// layout there.
pub fn title_bar_space() -> Option<gpui::Div> {
    cfg!(target_os = "macos").then(title_area)
}

/// Title-bar space along the top of a macOS pane whose content starts in the title bar with no
/// header row of its own, at the title bar's height. Only for static content: a press here still
/// reaches what's beneath, but a drag moves the window. None on other platforms.
pub fn title_bar_strip(cx: &App) -> Option<gpui::Div> {
    use gpui::prelude::*;
    cfg!(target_os = "macos").then(|| {
        title_area()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(crate::zoom::title_bar_height(cx))
    })
}

/// The macOS traffic lights' corner, which no row draws in, as title-bar space over everything
/// else in the window. None on other platforms.
pub fn window_controls_area(cx: &App) -> Option<gpui::Div> {
    use gpui::prelude::*;
    cfg!(target_os = "macos").then(|| {
        title_area()
            .absolute()
            .top_0()
            .left_0()
            .w(crate::zoom::window_controls_gutter(cx))
            // The corner grows as the content zooms out, but the 48px headers that leave it
            // empty (Settings, the custom sidebars) don't, and their content starts below them.
            .h(crate::zoom::title_bar_height(cx).min(px(48.)))
    })
}

/// GPUI's pinned Windows backend only maximizes; the titlebar must also restore.
pub fn toggle_maximize(window: &Window) {
    #[cfg(target_os = "windows")]
    if let Err(error) = win32::toggle_maximize(window) {
        tracing::warn!(%error, "Could not toggle window maximization");
    }
    #[cfg(not(target_os = "windows"))]
    window.zoom_window();
}

#[cfg(target_os = "linux")]
pub(crate) fn is_withdrawn(window: &Window) -> bool {
    linux::is_withdrawn(window)
}

#[cfg(target_os = "linux")]
pub(crate) fn apply_x11_theme_variant(x_window: u32, variant: Option<&str>) {
    linux::apply_theme_variant(x_window, variant);
}

#[cfg(target_os = "windows")]
pub(crate) fn is_hidden(window: &Window) -> bool {
    win32::is_hidden(window)
}

#[cfg(target_os = "windows")]
pub(crate) fn apply_dark_mode(hwnd: windows::Win32::Foundation::HWND, dark: bool) {
    win32::apply_dark_mode(hwnd, dark);
}

#[cfg(target_os = "windows")]
pub(crate) use win32::{
    prepare_floating_panel, raise_floating_panel, resize_floating_panel, show_floating_panel,
};

#[cfg(any(windows, test))]
fn fit_floating_panel(
    (x, y): (i32, i32),
    size: gpui::Size<gpui::DevicePixels>,
    [left, top, right, bottom]: [i32; 4],
) -> (i32, i32) {
    (
        x.min(right - size.width.0).max(left),
        y.min(bottom - size.height.0).max(top),
    )
}

#[cfg(target_os = "linux")]
mod linux {
    use std::cell::RefCell;

    use desktop_runtime::{Result, ServiceError};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use x11rb::{
        connection::Connection,
        properties::WmSizeHints,
        protocol::xproto::{
            AtomEnum, ConfigureWindowAux, ConnectionExt, EventMask, MapState, PropMode,
            UNMAP_NOTIFY_EVENT, UnmapNotifyEvent,
        },
        rust_connection::RustConnection,
        wrapper::ConnectionExt as _,
    };

    /// ICCCM §4.1.3.1 `WM_STATE` value for a minimized/iconified window.
    const ICONIC_STATE: u32 = 3;

    thread_local! {
        static DRAG_CONNECTION: RefCell<Option<RustConnection>> = const { RefCell::new(None) };
    }

    fn with_drag_connection<T>(
        f: impl FnOnce(&RustConnection) -> std::result::Result<T, ()>,
    ) -> Option<T> {
        DRAG_CONNECTION.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                *slot = x11rb::connect(None).ok().map(|(connection, _)| connection);
            }
            let connection = slot.as_ref()?;
            match f(connection) {
                Ok(value) => Some(value),
                Err(()) => {
                    *slot = None;
                    None
                }
            }
        })
    }

    /// X11 `WindowKind::PopUp` windows set `override_redirect`, so window managers ignore
    /// `_NET_WM_MOVERESIZE` from `window.start_window_move()`. Move them directly via X11.
    pub(super) fn floating_drag_anchor(window: &gpui::Window) -> Option<super::FloatingDragAnchor> {
        let handle = HasWindowHandle::window_handle(window).ok()?;
        let RawWindowHandle::Xcb(handle) = handle.as_raw() else {
            // Wayland panels delegate dragging to `window.start_window_move()`.
            return None;
        };
        let x_window = handle.window.get();
        with_drag_connection(|connection| {
            let root = connection
                .get_geometry(x_window)
                .map_err(|_| ())?
                .reply()
                .map_err(|_| ())?
                .root;
            let pointer = connection
                .query_pointer(root)
                .map_err(|_| ())?
                .reply()
                .map_err(|_| ())?;
            if !pointer.same_screen {
                return Ok(None);
            }
            let origin = connection
                .translate_coordinates(x_window, root, 0, 0)
                .map_err(|_| ())?
                .reply()
                .map_err(|_| ())?;
            if !origin.same_screen {
                return Ok(None);
            }
            Ok(Some(super::FloatingDragAnchor {
                pointer_x: f64::from(pointer.root_x),
                pointer_y: f64::from(pointer.root_y),
                origin_x: f64::from(origin.dst_x),
                origin_y: f64::from(origin.dst_y),
            }))
        })
        .flatten()
    }

    pub(super) fn move_floating_panel(
        window: &gpui::Window,
        anchor: super::FloatingDragAnchor,
        cx: &gpui::App,
    ) -> bool {
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return false;
        };
        let RawWindowHandle::Xcb(handle) = handle.as_raw() else {
            return false;
        };
        let x_window = handle.window.get();
        let Some(target) = with_drag_connection(|connection| {
            let root = connection
                .get_geometry(x_window)
                .map_err(|_| ())?
                .reply()
                .map_err(|_| ())?
                .root;
            let pointer = connection
                .query_pointer(root)
                .map_err(|_| ())?
                .reply()
                .map_err(|_| ())?;
            if !pointer.same_screen {
                // Skip off-screen pointer samples without disconnecting or triggering WM move.
                return Ok(None);
            }
            let (x, y) = anchor.next_origin(f64::from(pointer.root_x), f64::from(pointer.root_y));
            Ok(Some((x.round() as i32, y.round() as i32)))
        }) else {
            return false;
        };
        let Some((x, y)) = target else {
            return true;
        };
        cx.foreground_executor()
            .spawn(async move {
                let _ = with_drag_connection(|connection| {
                    let aux = ConfigureWindowAux::new().x(x).y(y);
                    connection
                        .configure_window(x_window, &aux)
                        .map_err(|_| ())?;
                    connection.flush().map_err(|_| ())?;
                    Ok(())
                });
            })
            .detach();
        true
    }

    /// What GPUI still has to do after the native visibility change.
    #[derive(Debug, PartialEq)]
    enum Followup {
        None,
        /// Wayland cannot hide a toplevel. Minimizing is the closest match to shipping's hide,
        /// and GPUI's activation asks the compositor to bring the window back.
        Minimize,
    }

    pub(super) fn set_visible(window: &gpui::Window, visible: bool) -> Result<()> {
        let handle = HasWindowHandle::window_handle(window)
            .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
        if set_handle_visible(handle.as_raw(), visible)? == Followup::Minimize {
            window.minimize_window();
        }
        Ok(())
    }

    fn set_handle_visible(handle: RawWindowHandle, visible: bool) -> Result<Followup> {
        let handle = match handle {
            RawWindowHandle::Xcb(handle) => handle,
            RawWindowHandle::Wayland(_) if !visible => return Ok(Followup::Minimize),
            // GPUI's activation shows these backends' windows.
            _ if visible => return Ok(Followup::None),
            _ => {
                return Err(ServiceError::Unsupported(
                    "Hiding a window to the tray is not supported by this display backend".into(),
                ));
            }
        };
        let failed = |error: &dyn std::fmt::Display| ServiceError::Failed(error.to_string().into());
        let (connection, screen_num) = x11rb::connect(None).map_err(|error| failed(&error))?;
        let x_window = handle.window.get();
        // GPUI's X11 activate() only asks the WM for focus; it does not map a hidden window.
        if visible {
            connection
                .map_window(x_window)
                .map_err(|error| failed(&error))?
                .check()
                .map_err(|error| failed(&error))?;
        } else {
            // ICCCM §4.1.4: withdrawing a top-level window requires UnmapWindow followed by a
            // synthetic UnmapNotify sent to the root window so reparenting WMs transition the
            // window cleanly to WithdrawnState instead of keeping an empty frame.
            connection
                .unmap_window(x_window)
                .map_err(|error| failed(&error))?
                .check()
                .map_err(|error| failed(&error))?;
            if let Some(screen) = connection.setup().roots.get(screen_num) {
                let root = screen.root;
                let event = UnmapNotifyEvent {
                    response_type: UNMAP_NOTIFY_EVENT,
                    sequence: 0,
                    event: root,
                    window: x_window,
                    from_configure: false,
                };
                connection
                    .send_event(
                        false,
                        root,
                        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                        event,
                    )
                    .map_err(|error| failed(&error))?
                    .check()
                    .map_err(|error| failed(&error))?;
            }
        }
        connection.flush().map_err(|error| failed(&error))?;
        Ok(Followup::None)
    }

    pub(super) fn set_min_size(
        window: &gpui::Window,
        minimum: gpui::Size<gpui::Pixels>,
        native_scale: f32,
    ) -> Result<()> {
        let handle = HasWindowHandle::window_handle(window)
            .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
        let RawWindowHandle::Xcb(handle) = handle.as_raw() else {
            return Err(ServiceError::Unsupported(
                "Changing minimum size after open is unsupported on this Linux display backend"
                    .into(),
            ));
        };
        let failed = |error: &dyn std::fmt::Display| ServiceError::Failed(error.to_string().into());
        let (connection, _) = x11rb::connect(None).map_err(|error| failed(&error))?;
        let x_window = handle.window.get();
        let reply = connection
            .get_property(
                false,
                x_window,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                0,
                18,
            )
            .map_err(|error| failed(&error))?
            .reply()
            .map_err(|error| failed(&error))?;
        let mut hints = WmSizeHints::from_reply(&reply)
            .ok()
            .flatten()
            .unwrap_or_default();
        let scale = if native_scale.is_finite() && native_scale > 0.0 {
            native_scale
        } else {
            1.0
        };
        let mut width = (f32::from(minimum.width) * scale).round().max(1.0) as i32;
        let mut height = (f32::from(minimum.height) * scale).round().max(1.0) as i32;
        if let Some((max_w, max_h)) = hints.max_size {
            if max_w > 0 {
                width = width.min(max_w);
            }
            if max_h > 0 {
                height = height.min(max_h);
            }
        }
        hints.min_size = Some((width, height));
        hints
            .set_normal_hints(&connection, x_window)
            .map_err(|error| failed(&error))?
            .check()
            .map_err(|error| failed(&error))?;
        connection.flush().map_err(|error| failed(&error))?;
        Ok(())
    }

    pub(super) fn is_withdrawn(window: &gpui::Window) -> bool {
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return false;
        };
        let RawWindowHandle::Xcb(handle) = handle.as_raw() else {
            return false;
        };
        let Ok((connection, _)) = x11rb::connect(None) else {
            return false;
        };
        let x_window = handle.window.get();
        let Ok(attrs) = connection
            .get_window_attributes(x_window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .ok_or(())
        else {
            return false;
        };
        if attrs.map_state != MapState::UNMAPPED {
            return false;
        }
        // Distinguish withdrawn (hidden to tray) from minimized (`WM_STATE == IconicState`).
        let wm_state_atom = connection
            .intern_atom(true, b"WM_STATE")
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.atom)
            .filter(|atom| *atom != 0);
        if let Some(atom) = wm_state_atom
            && let Some(reply) = connection
                .get_property(false, x_window, atom, atom, 0, 2)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
            && let Some(mut values) = reply.value32()
            && values.next() == Some(ICONIC_STATE)
        {
            return false;
        }
        true
    }

    pub(super) fn apply_theme_variant(x_window: u32, variant: Option<&str>) {
        let Ok((connection, _)) = x11rb::connect(None) else {
            return;
        };
        let Some(property) = connection
            .intern_atom(false, b"_GTK_THEME_VARIANT")
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        else {
            return;
        };
        match variant {
            Some(variant) => {
                let Some(utf8) = connection
                    .intern_atom(false, b"UTF8_STRING")
                    .ok()
                    .and_then(|cookie| cookie.reply().ok())
                else {
                    return;
                };
                let _ = connection.change_property8(
                    PropMode::REPLACE,
                    x_window,
                    property.atom,
                    utf8.atom,
                    variant.as_bytes(),
                );
            }
            None => {
                let _ = connection.delete_property(x_window, property.atom);
            }
        }
        let _ = connection.flush();
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn closing_a_wayland_window_minimizes_it_instead_of_failing() {
            let handle = RawWindowHandle::Wayland(raw_window_handle::WaylandWindowHandle::new(
                std::ptr::NonNull::dangling(),
            ));
            assert_eq!(
                set_handle_visible(handle, false).unwrap(),
                Followup::Minimize
            );
            assert_eq!(set_handle_visible(handle, true).unwrap(), Followup::None);
        }

        #[test]
        #[ignore = "Requires a live X11 display; https://linear.app/fastrepl-inc/issue/ANLG-320"]
        fn close_to_tray_unmaps_and_reopens_the_same_x11_window() {
            use x11rb::protocol::xproto::{CreateWindowAux, MapState, WindowClass};

            let (connection, screen) = x11rb::connect(None).unwrap();
            let root = connection.setup().roots[screen].root;
            let window = connection.generate_id().unwrap();
            connection
                .create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    window,
                    root,
                    0,
                    0,
                    32,
                    32,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new().override_redirect(1),
                )
                .unwrap()
                .check()
                .unwrap();
            let handle = RawWindowHandle::Xcb(raw_window_handle::XcbWindowHandle::new(
                std::num::NonZeroU32::new(window).unwrap(),
            ));
            let state = || {
                connection
                    .get_window_attributes(window)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .map_state
            };
            set_handle_visible(handle, true).unwrap();
            assert_eq!(state(), MapState::VIEWABLE);
            set_handle_visible(handle, false).unwrap();
            assert_eq!(state(), MapState::UNMAPPED);
            set_handle_visible(handle, true).unwrap();
            assert_eq!(state(), MapState::VIEWABLE);
            connection.destroy_window(window).unwrap().check().unwrap();
        }
    }
}

/// The standard Close Window item (`performClose:`): runs the window's own close handler.
pub fn perform_close(window: &Window, cx: &App) {
    #[cfg(target_os = "macos")]
    if let Ok(native) = macos::ns_window(window) {
        cx.foreground_executor()
            .spawn(async move { macos::perform_close(&native) })
            .detach();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (window, cx);
}

/// Changes a window's minimum content size after it opened, as shipping's zoom does
/// (`setMinSize`); GPUI only sets it when the window opens.
pub fn set_min_size(window: &Window, minimum: gpui::Size<Pixels>, native_scale: f32) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let _ = native_scale;
        appkit::set_content_min_size(&*macos::ns_window(window)?, minimum);
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let _ = native_scale;
        win32::set_min_size(window, minimum)
    }
    #[cfg(target_os = "linux")]
    {
        linux::set_min_size(window, minimum, native_scale)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (window, minimum, native_scale);
        Err(ServiceError::Unsupported(
            "This platform cannot change a window's minimum size".into(),
        ))
    }
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::{
        collections::HashMap,
        sync::{Mutex, OnceLock},
        time::Duration,
    };

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
            Graphics::{
                Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
                Gdi::{
                    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
                    MonitorFromWindow, UpdateWindow,
                },
            },
            UI::{
                HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI},
                Input::KeyboardAndMouse::{
                    GetAsyncKeyState, ReleaseCapture, VK_LBUTTON, VK_RBUTTON,
                },
                Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
                WindowsAndMessaging::{
                    GWL_EXSTYLE, GWL_STYLE, GetClientRect, GetCursorPos, GetSystemMetrics,
                    GetWindowLongPtrW, GetWindowRect, HTCAPTION, HWND_TOPMOST, IsIconic, IsWindow,
                    IsWindowVisible, IsZoomed, MA_NOACTIVATE, MINMAXINFO, PostMessageW, SC_MOVE,
                    SHOW_WINDOW_CMD, SM_SWAPBUTTON, SW_HIDE, SW_MAXIMIZE, SW_RESTORE, SW_SHOW,
                    SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
                    SWP_NOZORDER, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos,
                    ShowWindow, ShowWindowAsync, WDA_EXCLUDEFROMCAPTURE, WM_GETMINMAXINFO,
                    WM_MOUSEACTIVATE, WM_NCDESTROY, WM_SYSCOMMAND, WS_CAPTION, WS_EX_NOACTIVATE,
                    WS_POPUP,
                },
            },
        },
        core::BOOL,
    };

    use super::{App, FloatingDragAnchor, FloatingDragPoll, Pixels, Result, ServiceError, Window};

    const MIN_SIZE_SUBCLASS_ID: usize = 0x414E_4C47;
    const FLOATING_NOACTIVATE_SUBCLASS_ID: usize = 0x414E_4C48;

    fn min_sizes() -> &'static Mutex<HashMap<isize, (f32, f32)>> {
        static MIN_SIZES: OnceLock<Mutex<HashMap<isize, (f32, f32)>>> = OnceLock::new();
        MIN_SIZES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn hwnd(window: &Window) -> Result<HWND> {
        let unavailable = || ServiceError::Unsupported("The native window is unavailable".into());
        let handle = HasWindowHandle::window_handle(window).map_err(|_| unavailable())?;
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return Err(unavailable());
        };
        Ok(HWND(handle.hwnd.get() as *mut _))
    }

    fn panel_origin(
        monitor: HMONITOR,
        origin: (i32, i32),
        size: gpui::Size<gpui::DevicePixels>,
    ) -> (i32, i32) {
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return origin;
        }
        let work = info.rcWork;
        super::fit_floating_panel(origin, size, [work.left, work.top, work.right, work.bottom])
    }

    pub(crate) fn prepare_floating_panel(
        native: HWND,
        bounds: gpui::Bounds<Pixels>,
        display: Option<gpui::DisplayId>,
    ) -> windows::core::Result<()> {
        unsafe {
            let mut dpi = GetDpiForWindow(native);
            let monitor = if let Some(display) = display {
                let monitor = HMONITOR(u64::from(display) as _);
                let mut dpi_y = 0;
                GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y)?;
                monitor
            } else {
                MonitorFromWindow(native, MONITOR_DEFAULTTONEAREST)
            };
            let bounds = bounds.to_device_pixels(dpi as f32 / 96.);
            let (left, top) =
                panel_origin(monitor, (bounds.origin.x.0, bounds.origin.y.0), bounds.size);
            let style = GetWindowLongPtrW(native, GWL_STYLE);
            SetWindowLongPtrW(
                native,
                GWL_STYLE,
                (style & !(WS_CAPTION.0 as isize)) | WS_POPUP.0 as isize,
            );
            SetWindowPos(
                native,
                Some(HWND_TOPMOST),
                left,
                top,
                bounds.size.width.0,
                bounds.size.height.0,
                SWP_FRAMECHANGED | SWP_NOACTIVATE,
            )
        }
    }

    pub(crate) fn show_floating_panel(native: HWND) {
        unsafe {
            let _ = ShowWindow(native, SW_SHOWNOACTIVATE);
            let _ = UpdateWindow(native);
        }
    }

    pub(crate) fn raise_floating_panel(native: HWND) {
        if let Err(error) = unsafe {
            SetWindowPos(
                native,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        } {
            tracing::warn!(%error, "Could not raise floating panel");
        }
    }

    pub(crate) fn resize_floating_panel(native: HWND, size: gpui::Size<gpui::DevicePixels>) {
        let mut rect = RECT::default();
        unsafe {
            if GetWindowRect(native, &mut rect).is_err() {
                return;
            }
            let left = rect.left + (rect.right - rect.left - size.width.0) / 2;
            let top = rect.bottom - size.height.0;
            let monitor = MonitorFromWindow(native, MONITOR_DEFAULTTONEAREST);
            let (left, top) = panel_origin(monitor, (left, top), size);
            if let Err(error) = SetWindowPos(
                native,
                None,
                left,
                top,
                size.width.0,
                size.height.0,
                SWP_NOACTIVATE | SWP_NOZORDER,
            ) {
                tracing::warn!(%error, "Could not resize floating panel");
            }
        }
    }

    pub fn configure_floating_panel(window: &Window) {
        exclude_from_capture(window);
        keep_focus_elsewhere(window);
    }

    pub fn exclude_from_capture(window: &Window) {
        let Ok(native) = hwnd(window) else {
            return;
        };
        // SAFETY: GPUI owns this open HWND on its UI thread.
        if let Err(error) = unsafe { SetWindowDisplayAffinity(native, WDA_EXCLUDEFROMCAPTURE) } {
            tracing::warn!(%error, "Could not exclude floating panel from screen capture");
        }
    }

    pub fn keep_focus_elsewhere(window: &Window) {
        let Ok(native) = hwnd(window) else {
            return;
        };
        // SAFETY: GPUI owns this live HWND on its UI thread. Preserve existing extended styles
        // and install an idempotent subclass so clicks and drags do not steal focus.
        unsafe {
            let style = GetWindowLongPtrW(native, GWL_EXSTYLE);
            SetWindowLongPtrW(native, GWL_EXSTYLE, style | WS_EX_NOACTIVATE.0 as isize);
            if !SetWindowSubclass(
                native,
                Some(floating_noactivate_subclass_proc),
                FLOATING_NOACTIVATE_SUBCLASS_ID,
                0,
            )
            .as_bool()
            {
                tracing::warn!("Could not prevent floating panel clicks from taking focus");
            }
        }
    }

    unsafe extern "system" fn floating_noactivate_subclass_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        id: usize,
        _: usize,
    ) -> LRESULT {
        // GPUI otherwise returns MA_ACTIVATE even on a WS_EX_NOACTIVATE window.
        // MA_NOACTIVATE preserves the external app's focus while delivering pointer events.
        if message == WM_MOUSEACTIVATE {
            return LRESULT(MA_NOACTIVATE as isize);
        }
        // SAFETY: comctl32 invokes this subclass proc on the window's UI thread.
        unsafe {
            if message == WM_NCDESTROY {
                let _ = RemoveWindowSubclass(hwnd, Some(floating_noactivate_subclass_proc), id);
            }
            DefSubclassProc(hwnd, message, wparam, lparam)
        }
    }

    pub fn floating_drag_anchor(window: &Window) -> Option<FloatingDragAnchor> {
        let native = hwnd(window).ok()?;
        let mut pointer = POINT::default();
        let mut rect = RECT::default();
        // SAFETY: Read-only Win32 cursor and window rect queries on a live HWND.
        unsafe {
            GetCursorPos(&mut pointer).ok()?;
            GetWindowRect(native, &mut rect).ok()?;
        }
        Some(FloatingDragAnchor {
            pointer_x: f64::from(pointer.x),
            pointer_y: f64::from(pointer.y),
            origin_x: f64::from(rect.left),
            origin_y: f64::from(rect.top),
        })
    }

    pub fn move_floating_panel(window: &Window, anchor: FloatingDragAnchor, cx: &App) -> bool {
        let Ok(native) = hwnd(window) else {
            return false;
        };
        let mut pointer = POINT::default();
        // SAFETY: Read-only cursor query on the UI thread.
        if unsafe { GetCursorPos(&mut pointer) }.is_err() {
            return false;
        }
        let (x, y) = anchor.next_origin(f64::from(pointer.x), f64::from(pointer.y));
        let (x, y) = (x.round() as i32, y.round() as i32);
        cx.foreground_executor()
            .spawn(async move {
                // SAFETY: Deferring `SetWindowPos` avoids reentering GPUI's wndproc while `App`
                // is borrowed, and `SWP_NOACTIVATE` keeps the floating panel from stealing focus.
                if unsafe { IsWindow(Some(native)) }.as_bool() {
                    let _ = unsafe {
                        SetWindowPos(
                            native,
                            None,
                            x,
                            y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        )
                    };
                }
            })
            .detach();
        true
    }

    pub fn start_floating_drag_poll<F>(
        window: &Window,
        cx: &App,
        mut on_tick: F,
    ) -> Option<gpui::Task<()>>
    where
        F: FnMut(Option<(f64, f64)>) -> FloatingDragPoll + 'static,
    {
        let native = hwnd(window).ok()?;
        let background = cx.background_executor().clone();
        Some(cx.foreground_executor().spawn(async move {
            let mut last_origin: Option<(i32, i32)> = None;
            loop {
                background.timer(Duration::from_millis(8)).await;
                if !unsafe { IsWindow(Some(native)) }.as_bool() {
                    on_tick(None);
                    break;
                }
                // `GetAsyncKeyState` reads physical buttons, so honor Windows' button-swap setting.
                let primary = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 {
                    VK_RBUTTON
                } else {
                    VK_LBUTTON
                };
                let pressed = unsafe { GetAsyncKeyState(i32::from(primary.0)) } < 0;
                if !pressed {
                    on_tick(None);
                    break;
                }
                let mut pointer = POINT::default();
                if unsafe { GetCursorPos(&mut pointer) }.is_err() {
                    continue;
                }
                match on_tick(Some((f64::from(pointer.x), f64::from(pointer.y)))) {
                    FloatingDragPoll::Wait => {}
                    FloatingDragPoll::Move(x, y) => {
                        if last_origin != Some((x, y)) {
                            last_origin = Some((x, y));
                            let _ = unsafe {
                                SetWindowPos(
                                    native,
                                    None,
                                    x,
                                    y,
                                    0,
                                    0,
                                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                                )
                            };
                        }
                    }
                    FloatingDragPoll::Stop => break,
                }
            }
        }))
    }

    pub fn hide_main(window: &Window, cx: &App) -> Result<()> {
        let native = hwnd(window)?;
        cx.foreground_executor()
            .spawn(async move {
                // SAFETY: Deferring `ShowWindow` avoids reentering GPUI's wndproc while the view
                // is borrowed, and FIFO ordering keeps hide/show/activate strictly serialized.
                if unsafe { IsWindow(Some(native)) }.as_bool() {
                    unsafe {
                        let _ = ShowWindow(native, SW_HIDE);
                    }
                }
            })
            .detach();
        Ok(())
    }

    pub fn show_main(window: &Window, cx: &App) -> Result<()> {
        let native = hwnd(window)?;
        cx.foreground_executor()
            .spawn(async move {
                // SAFETY: Runs synchronously on the UI thread ahead of GPUI's deferred
                // `activate()` task, preventing `SetForegroundWindow` from racing `ShowWindowAsync`.
                if unsafe { IsWindow(Some(native)) }.as_bool() {
                    let command = if unsafe { GetWindowLongPtrW(native, GWL_EXSTYLE) }
                        & WS_EX_NOACTIVATE.0 as isize
                        != 0
                    {
                        SW_SHOWNOACTIVATE
                    } else if unsafe { IsIconic(native) }.as_bool() {
                        SW_RESTORE
                    } else {
                        SW_SHOW
                    };
                    unsafe {
                        let _ = ShowWindow(native, command);
                    }
                }
            })
            .detach();
        Ok(())
    }

    pub fn is_hidden(window: &Window) -> bool {
        let Ok(native) = hwnd(window) else {
            return false;
        };
        // SAFETY: Read-only Win32 visibility queries on a live HWND.
        unsafe { !IsWindowVisible(native).as_bool() && !IsIconic(native).as_bool() }
    }

    pub fn apply_dark_mode(hwnd: HWND, dark: bool) {
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return;
        }
        let enabled: BOOL = dark.into();
        // SAFETY: `DWMWA_USE_IMMERSIVE_DARK_MODE` takes a `BOOL` on a live top-level HWND.
        if let Err(error) = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &enabled as *const BOOL as *const _,
                std::mem::size_of::<BOOL>() as u32,
            )
        } {
            tracing::debug!(%error, "Could not update DWM dark mode attribute");
        }
    }

    pub fn set_min_size(window: &Window, minimum: gpui::Size<Pixels>) -> Result<()> {
        let native = hwnd(window)?;
        min_sizes()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                native.0 as isize,
                (f32::from(minimum.width), f32::from(minimum.height)),
            );
        // SAFETY: `SetWindowSubclass` is idempotent for `(proc, MIN_SIZE_SUBCLASS_ID)` and does
        // not disturb GPUI's `GWLP_USERDATA` slot.
        if !unsafe {
            SetWindowSubclass(
                native,
                Some(min_size_subclass_proc),
                MIN_SIZE_SUBCLASS_ID,
                0,
            )
        }
        .as_bool()
        {
            return Err(ServiceError::Failed(
                "Could not install minimum-size window subclass".into(),
            ));
        }
        Ok(())
    }

    unsafe extern "system" fn min_size_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        uid_subclass: usize,
        _dw_ref_data: usize,
    ) -> LRESULT {
        if msg == WM_NCDESTROY {
            min_sizes()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&(hwnd.0 as isize));
            // SAFETY: Removes our own subclass before the HWND finishes tearing down.
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(min_size_subclass_proc), uid_subclass);
            }
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }
        if msg == WM_GETMINMAXINFO {
            let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            let target = min_sizes()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&(hwnd.0 as isize))
                .copied();
            if let Some((min_w, min_h)) = target
                && lparam.0 != 0
                && !unsafe { IsIconic(hwnd) }.as_bool()
            {
                let dpi = unsafe { GetDpiForWindow(hwnd) };
                let scale = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };
                let (mut border_w, mut border_h) = (0, 0);
                let mut window_rect = RECT::default();
                let mut client_rect = RECT::default();
                if unsafe { GetWindowRect(hwnd, &mut window_rect) }.is_ok()
                    && unsafe { GetClientRect(hwnd, &mut client_rect) }.is_ok()
                {
                    border_w = ((window_rect.right - window_rect.left)
                        - (client_rect.right - client_rect.left))
                        .max(0);
                    border_h = ((window_rect.bottom - window_rect.top)
                        - (client_rect.bottom - client_rect.top))
                        .max(0);
                }
                // SAFETY: Windows passes a valid `*mut MINMAXINFO` in `lparam` for WM_GETMINMAXINFO.
                unsafe {
                    let info = &mut *(lparam.0 as *mut MINMAXINFO);
                    info.ptMinTrackSize.x = (min_w * scale).round() as i32 + border_w;
                    info.ptMinTrackSize.y = (min_h * scale).round() as i32 + border_h;
                }
            }
            return result;
        }
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    pub fn show(window: &Window, command: SHOW_WINDOW_CMD) -> Result<()> {
        let native = hwnd(window)?;
        // SAFETY: GPUI owns this open HWND. Post the visibility change to avoid reentering
        // its window callbacks while the application view is borrowed.
        if !unsafe { ShowWindowAsync(native, command) }.as_bool() {
            return Err(ServiceError::Failed(
                "Could not change native window visibility".into(),
            ));
        }
        Ok(())
    }

    pub fn start_window_move(window: &Window) -> Result<()> {
        let native = hwnd(window)?;
        // SAFETY: GPUI owns this open HWND. The mouse-down handler that called this still has the
        // application view borrowed, so the move loop starts from a posted message after it
        // returns. `SC_MOVE | HTCAPTION` moves with the held button, as dragging a caption does.
        unsafe {
            let _ = ReleaseCapture();
            PostMessageW(
                Some(native),
                WM_SYSCOMMAND,
                WPARAM((SC_MOVE | HTCAPTION) as usize),
                LPARAM(0),
            )
        }
        .map_err(|error| ServiceError::Failed(error.to_string().into()))
    }

    pub fn toggle_maximize(window: &Window) -> Result<()> {
        // SAFETY: GPUI owns the open HWND; IsZoomed only reads its maximized state.
        let maximized = unsafe { IsZoomed(hwnd(window)?) }.as_bool();
        show(window, if maximized { SW_RESTORE } else { SW_MAXIMIZE })
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::CStr;

    use desktop_runtime::{Result, ServiceError};
    use objc2::{
        class, msg_send,
        rc::{Allocated, Retained},
        runtime::{AnyClass, AnyObject, Bool},
        sel,
    };
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    use super::{
        FLOATING_PANEL_COLLECTION_BEHAVIOR, FLOATING_PANEL_SHARING_NONE, FLOATING_PANEL_STYLE_MASK,
        FloatingGlassBackdrop,
        appkit::{CGPoint, CGRect, CGSize},
    };

    const FLOATING_GLASS_BACKDROP_ID: &CStr = c"AnarlogFloatingGlassBackdrop";
    const NS_APPEARANCE_AQUA: &CStr = c"NSAppearanceNameAqua";
    const NS_APPEARANCE_DARK_AQUA: &CStr = c"NSAppearanceNameDarkAqua";
    const NS_GLASS_STYLE_REGULAR: isize = 0;
    const NS_WINDOW_BELOW: isize = -1;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) struct GlassGeometry {
        pub x: f64,
        pub y: f64,
        pub width: f64,
        pub height: f64,
        pub corner_radius: f64,
    }

    pub(super) fn fit_floating_glass_frame(
        backdrop: FloatingGlassBackdrop,
        zoom: f32,
        content_width: f64,
        content_height: f64,
        flipped: bool,
    ) -> GlassGeometry {
        let scale = if zoom.is_finite() && zoom > 0.0 {
            f64::from(zoom)
        } else {
            1.0
        };
        let x = (f64::from(backdrop.x) * scale).clamp(0.0, content_width.max(0.0));
        let bottom_y = (f64::from(backdrop.y) * scale).clamp(0.0, content_height.max(0.0));
        let width = (f64::from(backdrop.width) * scale)
            .max(0.0)
            .min((content_width - x).max(0.0));
        let height = (f64::from(backdrop.height) * scale)
            .max(0.0)
            .min((content_height - bottom_y).max(0.0));
        let y = if flipped {
            (content_height - bottom_y - height).max(0.0)
        } else {
            bottom_y
        };
        let corner_radius = (f64::from(backdrop.corner_radius) * scale)
            .max(0.0)
            .min(width / 2.0)
            .min(height / 2.0);
        GlassGeometry {
            x,
            y,
            width,
            height,
            corner_radius,
        }
    }

    /// The left mouse-down AppKit is handling, if that is the event being handled.
    pub fn left_mouse_down() -> Option<Retained<AnyObject>> {
        /// `NSEventTypeLeftMouseDown`.
        const LEFT_MOUSE_DOWN: usize = 1;
        // SAFETY: `currentEvent` and `type` are plain getters, called on the main thread.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let event: *mut AnyObject = msg_send![app, currentEvent];
            let event = Retained::retain(event)?;
            let kind: usize = msg_send![&*event, type];
            (kind == LEFT_MOUSE_DOWN).then_some(event)
        }
    }

    /// Starts moving the window from `press`, the mouse-down that began the drag, so the window
    /// keeps the offset the pointer had then. GPUI starts from the event being handled, which
    /// would leave the first move's distance behind. False when the window has no native one.
    pub fn drag_window_from(window: &gpui::Window, press: &AnyObject) -> bool {
        let Ok(native) = ns_window(window) else {
            return false;
        };
        // SAFETY: `press` is a retained left mouse-down in this window, as the method expects.
        unsafe {
            let _: () = msg_send![&*native, performWindowDragWithEvent: press];
        }
        true
    }

    pub fn ns_window(window: &gpui::Window) -> Result<Retained<AnyObject>> {
        let unavailable = || ServiceError::Unsupported("The native window is unavailable".into());
        let handle = HasWindowHandle::window_handle(window).map_err(|_| unavailable())?;
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return Err(unavailable());
        };
        let view = handle.ns_view.as_ptr().cast::<AnyObject>();
        // SAFETY: the view belongs to this open window; retaining keeps its NSWindow alive.
        unsafe {
            let native: *mut AnyObject = msg_send![view, window];
            Retained::retain(native).ok_or_else(unavailable)
        }
    }

    pub fn configure_floating_panel(window: &gpui::Window) {
        let Ok(panel) = ns_window(window) else {
            return;
        };
        configure_native_floating_panel(&panel, true);
    }

    pub(super) fn configure_native_floating_panel(panel: &AnyObject, order_front: bool) {
        // SAFETY: AppKit runs panel updates on the main thread on a live NSWindow/NSPanel.
        // Changing `styleMask` strips `NSWindowStyleMaskTitled` and `FullSizeContentView` (which
        // cause macOS 26 Tahoe to paint a rounded window-level glass wrapper around the whole
        // container, including the empty hover-handle reserve) and can reset window level and
        // movability, so restore both before setting `NSWindowSharingNone` and ordering front.
        unsafe {
            let level: isize = msg_send![panel, level];
            let movable: Bool = msg_send![panel, isMovable];
            let _: () = msg_send![panel, setStyleMask: FLOATING_PANEL_STYLE_MASK];
            let _: () = msg_send![panel, setLevel: level];
            let _: () = msg_send![panel, setMovable: movable];
            let _: () = msg_send![panel, setOpaque: Bool::NO];
            let clear: *mut AnyObject = msg_send![class!(NSColor), clearColor];
            let _: () = msg_send![panel, setBackgroundColor: clear];
            let _: () = msg_send![panel, setHasShadow: Bool::NO];
            let _: () = msg_send![panel, invalidateShadow];
            let _: () = msg_send![panel, setHidesOnDeactivate: Bool::NO];
            let _: () = msg_send![panel, setSharingType: FLOATING_PANEL_SHARING_NONE];
            let _: () = msg_send![panel, setCollectionBehavior: FLOATING_PANEL_COLLECTION_BEHAVIOR];
            let is_panel: Bool = msg_send![panel, respondsToSelector: sel!(setFloatingPanel:)];
            if is_panel.as_bool() {
                let _: () = msg_send![panel, setFloatingPanel: Bool::YES];
            }
            if order_front {
                let _: () = msg_send![panel, orderFrontRegardless];
            }
        }
    }

    pub fn sync_floating_glass_backdrop(
        window: &gpui::Window,
        backdrop: Option<FloatingGlassBackdrop>,
        zoom: f32,
    ) -> bool {
        let Some(glass_class) = AnyClass::get(c"NSGlassEffectView") else {
            return false;
        };
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return false;
        };
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return false;
        };
        let native_view = handle.ns_view.as_ptr().cast::<AnyObject>();
        // SAFETY: `native_view` is GPUI's live NSView on the main thread.
        unsafe {
            let superview: *mut AnyObject = msg_send![native_view, superview];
            if superview.is_null() {
                return false;
            }
            sync_native_floating_glass_backdrop(
                &*superview,
                &*native_view,
                glass_class,
                backdrop,
                zoom,
            )
        }
    }

    pub(super) fn sync_native_floating_glass_backdrop(
        superview: &AnyObject,
        native_view: &AnyObject,
        glass_class: &AnyClass,
        backdrop: Option<FloatingGlassBackdrop>,
        zoom: f32,
    ) -> bool {
        // SAFETY: Caller supplies a live AppKit container view, its GPUI child view, and an
        // `NSGlassEffectView`-compatible class on the main thread (or an ObjC test probe).
        unsafe {
            let target_id: *mut AnyObject = msg_send![
                class!(NSString),
                stringWithUTF8String: FLOATING_GLASS_BACKDROP_ID.as_ptr()
            ];
            let subviews: *mut AnyObject = msg_send![superview, subviews];
            let mut existing: *mut AnyObject = std::ptr::null_mut();
            if !subviews.is_null() {
                let count: usize = msg_send![subviews, count];
                for index in 0..count {
                    let subview: *mut AnyObject = msg_send![subviews, objectAtIndex: index];
                    if subview.is_null() {
                        continue;
                    }
                    let id: *mut AnyObject = msg_send![subview, identifier];
                    if !id.is_null() {
                        let matched: Bool = msg_send![id, isEqualToString: target_id];
                        if matched.as_bool() {
                            existing = subview;
                            break;
                        }
                    }
                }
            }

            let Some(spec) = backdrop else {
                if !existing.is_null() {
                    let hidden: Bool = msg_send![existing, isHidden];
                    if !hidden.as_bool() {
                        let _: () = msg_send![existing, setHidden: Bool::YES];
                    }
                }
                return true;
            };

            let bounds: CGRect = msg_send![superview, bounds];
            let flipped: Bool = msg_send![superview, isFlipped];
            let geom = fit_floating_glass_frame(
                spec,
                zoom,
                bounds.size.width,
                bounds.size.height,
                flipped.as_bool(),
            );
            let target_frame = CGRect {
                origin: CGPoint {
                    x: geom.x,
                    y: geom.y,
                },
                size: CGSize {
                    width: geom.width,
                    height: geom.height,
                },
            };

            let mut created_handle: Option<Retained<AnyObject>> = None;
            let (glass, created) = if existing.is_null() {
                let allocated: Allocated<AnyObject> = msg_send![glass_class, alloc];
                let Some(view): Option<Retained<AnyObject>> =
                    msg_send![allocated, initWithFrame: target_frame]
                else {
                    return false;
                };
                let _: () = msg_send![&*view, setIdentifier: target_id];
                let _: () = msg_send![&*view, setWantsLayer: Bool::YES];
                let _: () = msg_send![
                    superview,
                    addSubview: &*view,
                    positioned: NS_WINDOW_BELOW,
                    relativeTo: native_view
                ];
                let raw = Retained::as_ptr(&view) as *mut AnyObject;
                created_handle = Some(view);
                (raw, true)
            } else {
                (existing, false)
            };

            let appearance_cstr = if spec.dark {
                NS_APPEARANCE_DARK_AQUA
            } else {
                NS_APPEARANCE_AQUA
            };
            let appearance_name: *mut AnyObject = msg_send![
                class!(NSString),
                stringWithUTF8String: appearance_cstr.as_ptr()
            ];

            let was_hidden: Bool = msg_send![glass, isHidden];
            let current_frame: CGRect = msg_send![glass, frame];
            let current_radius: f64 = msg_send![glass, cornerRadius];
            let current_style: isize = msg_send![glass, style];
            let current_appearance: *mut AnyObject = msg_send![glass, appearance];
            let appearance_matches = if current_appearance.is_null() {
                false
            } else {
                let name: *mut AnyObject = msg_send![current_appearance, name];
                !name.is_null() && {
                    let eq: Bool = msg_send![name, isEqualToString: appearance_name];
                    eq.as_bool()
                }
            };
            let current_tint: *mut AnyObject = msg_send![glass, tintColor];
            let tint_matches = current_tint.is_null() == !spec.tinted;
            let supports_interactive = {
                let has_setter: Bool =
                    msg_send![glass, respondsToSelector: sel!(setEffectIsInteractive:)];
                let has_getter: Bool =
                    msg_send![glass, respondsToSelector: sel!(effectIsInteractive)];
                has_setter.as_bool() && has_getter.as_bool()
            };
            let interactive_matches = if supports_interactive {
                let current_interactive: Bool = msg_send![glass, effectIsInteractive];
                current_interactive.as_bool() == spec.interactive
            } else {
                true
            };

            let frame_changed = (current_frame.origin.x - target_frame.origin.x).abs() > 0.01
                || (current_frame.origin.y - target_frame.origin.y).abs() > 0.01
                || (current_frame.size.width - target_frame.size.width).abs() > 0.01
                || (current_frame.size.height - target_frame.size.height).abs() > 0.01;
            let radius_changed = (current_radius - geom.corner_radius).abs() > 0.01;
            let style_changed = current_style != NS_GLASS_STYLE_REGULAR;

            if created
                || was_hidden.as_bool()
                || frame_changed
                || radius_changed
                || style_changed
                || !appearance_matches
                || !tint_matches
                || !interactive_matches
            {
                // Disable implicit CoreAnimation actions so the glass frame stays locked to
                // GPUI's Metal draw on hover/expand transitions instead of lagging behind it.
                let ca_tx = AnyClass::get(c"CATransaction");
                if let Some(ca_tx) = ca_tx {
                    let _: () = msg_send![ca_tx, begin];
                    let _: () = msg_send![ca_tx, setDisableActions: Bool::YES];
                }
                if was_hidden.as_bool() {
                    let _: () = msg_send![glass, setHidden: Bool::NO];
                }
                if created || frame_changed {
                    let _: () = msg_send![glass, setFrame: target_frame];
                }
                if created || radius_changed {
                    let _: () = msg_send![glass, setCornerRadius: geom.corner_radius];
                }
                if created || style_changed {
                    let _: () = msg_send![glass, setStyle: NS_GLASS_STYLE_REGULAR];
                }
                if created || !appearance_matches {
                    let appearance: *mut AnyObject =
                        msg_send![class!(NSAppearance), appearanceNamed: appearance_name];
                    let _: () = msg_send![glass, setAppearance: appearance];
                }
                if created || !tint_matches {
                    let tint: *mut AnyObject = if spec.tinted {
                        msg_send![
                            class!(NSColor),
                            colorWithSRGBRed: 0.08_f64,
                            green: 0.08_f64,
                            blue: 0.09_f64,
                            alpha: 0.26_f64
                        ]
                    } else {
                        std::ptr::null_mut()
                    };
                    let _: () = msg_send![glass, setTintColor: tint];
                }
                if supports_interactive && (created || !interactive_matches) {
                    let _: () =
                        msg_send![glass, setEffectIsInteractive: Bool::new(spec.interactive)];
                }
                if let Some(ca_tx) = ca_tx {
                    let _: () = msg_send![ca_tx, commit];
                }
            }

            drop(created_handle);
            true
        }
    }

    pub fn order_out(window: &AnyObject) {
        // SAFETY: any NSWindow accepts orderOut: with a nil sender.
        unsafe {
            let _: () = msg_send![window, orderOut: std::ptr::null_mut::<AnyObject>()];
        }
    }

    pub fn perform_close(window: &AnyObject) {
        // SAFETY: any NSWindow accepts performClose: with a nil sender.
        unsafe {
            let _: () = msg_send![window, performClose: std::ptr::null_mut::<AnyObject>()];
        }
    }
}

/// The main window's geometry for the browser hand-off (shipping's `windowSaveFrame`,
/// `windowSetFrameAnimated` and `windowRestoreFrameAnimated`), in the platform's screen
/// coordinates.
pub trait FrameWindow {
    fn frame(&self) -> Result<Frame>;
    /// The screen's usable area, without the menu bar and Dock.
    fn visible_frame(&self) -> Result<Frame>;
    fn is_maximized(&self) -> bool;
    fn set_maximized(&self, maximized: bool);
    fn set_frame_animated(&self, frame: Frame);
    fn set_always_on_top(&self, on_top: bool);
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SavedFrame {
    pub frame: Frame,
    pub maximized: bool,
}

const ANCHOR_MARGIN: f32 = 8.0;

/// Saves the frame to restore; a maximized window is un-maximized first, as shipping does.
pub fn save_frame(window: &dyn FrameWindow) -> Result<SavedFrame> {
    let maximized = window.is_maximized();
    if maximized {
        window.set_maximized(false);
    }
    let frame = window.frame().and_then(|frame| {
        frame
            .valid()
            .then_some(frame)
            .ok_or_else(|| ServiceError::Failed("Invalid window frame".into()))
    });
    if frame.is_err() && maximized {
        window.set_maximized(true);
    }
    Ok(SavedFrame {
        frame: frame?,
        maximized,
    })
}

/// Animates the window to a `width`×`height` card in the screen's top-right corner, above
/// other windows.
pub fn show_top_right(window: &dyn FrameWindow, width: f32, height: f32) -> Result<()> {
    if window.is_maximized() {
        window.set_maximized(false);
    }
    window.set_always_on_top(true);
    let screen = window.visible_frame()?;
    window.set_frame_animated(Frame {
        x: screen.x + screen.width - width - ANCHOR_MARGIN,
        // AppKit measures y from the bottom of the screen.
        y: if cfg!(target_os = "macos") {
            screen.y + screen.height - height - ANCHOR_MARGIN
        } else {
            screen.y + ANCHOR_MARGIN
        },
        width,
        height,
    });
    Ok(())
}

/// Animates back to the saved frame. Without one only the window level is reset, as in
/// shipping.
pub fn restore_frame(window: &dyn FrameWindow, saved: Option<SavedFrame>) {
    if let Some(saved) = saved {
        if window.is_maximized() {
            window.set_maximized(false);
        }
        window.set_frame_animated(saved.frame);
        if saved.maximized {
            window.set_maximized(true);
        }
    }
    window.set_always_on_top(false);
}

/// The window's native frame, retained so callers can drive it outside GPUI's window update:
/// AppKit reports resizes synchronously, and GPUI drops them while the app is borrowed.
/// Other platforms have no adapter, so the hand-off keeps the window as it is.
pub fn frame_window(window: &Window) -> Option<Box<dyn FrameWindow>> {
    #[cfg(target_os = "macos")]
    {
        appkit::AppKitWindow::of(window).map(|window| Box::new(window) as Box<dyn FrameWindow>)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = window;
        None
    }
}

#[cfg(target_os = "macos")]
pub(crate) mod appkit {
    use objc2::{
        encode::{Encode, Encoding},
        msg_send,
        rc::Retained,
        runtime::{AnyObject, Bool},
    };
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    use super::{FrameWindow, Result, ServiceError};

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct CGPoint {
        pub(crate) x: f64,
        pub(crate) y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct CGSize {
        pub(crate) width: f64,
        pub(crate) height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct CGRect {
        pub(crate) origin: CGPoint,
        pub(crate) size: CGSize,
    }

    // SAFETY: these match CoreGraphics' 64-bit layouts and encodings.
    unsafe impl Encode for CGPoint {
        const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }
    unsafe impl Encode for CGSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }
    unsafe impl Encode for CGRect {
        const ENCODING: Encoding =
            Encoding::Struct("CGRect", &[CGPoint::ENCODING, CGSize::ENCODING]);
    }

    impl From<CGRect> for super::Frame {
        fn from(rect: CGRect) -> Self {
            Self {
                x: rect.origin.x as f32,
                y: rect.origin.y as f32,
                width: rect.size.width as f32,
                height: rect.size.height as f32,
            }
        }
    }

    const FULL_SCREEN: usize = 1 << 14;
    const NORMAL_LEVEL: isize = 0;
    const FLOATING_LEVEL: isize = 3;

    pub fn set_content_min_size(window: &AnyObject, minimum: gpui::Size<gpui::Pixels>) {
        let size = CGSize {
            width: f32::from(minimum.width).into(),
            height: f32::from(minimum.height).into(),
        };
        // SAFETY: any NSWindow accepts setContentMinSize: on the main thread, where GPUI runs.
        unsafe {
            let _: () = msg_send![window, setContentMinSize: size];
        }
    }

    pub fn floating_drag_anchor(window: &gpui::Window) -> Option<super::FloatingDragAnchor> {
        let panel = AppKitWindow::of(window)?;
        // SAFETY: AppKit runs on the main thread; `mouseLocation` is a class method on `NSEvent`
        // and `frame` is a plain getter on the retained `NSWindow`.
        unsafe {
            let pointer: CGPoint = msg_send![objc2::class!(NSEvent), mouseLocation];
            let frame: CGRect = msg_send![&*panel.0, frame];
            Some(super::FloatingDragAnchor {
                pointer_x: pointer.x,
                pointer_y: pointer.y,
                origin_x: frame.origin.x,
                origin_y: frame.origin.y,
            })
        }
    }

    pub fn move_floating_panel(
        window: &gpui::Window,
        anchor: super::FloatingDragAnchor,
        cx: &gpui::App,
    ) -> bool {
        let Some(panel) = AppKitWindow::of(window) else {
            return false;
        };
        // SAFETY: `NSEvent.mouseLocation` reads global pointer coordinates on the main thread.
        let pointer: CGPoint = unsafe { msg_send![objc2::class!(NSEvent), mouseLocation] };
        let (x, y) = anchor.next_origin(pointer.x, pointer.y);
        let origin = CGPoint { x, y };
        cx.foreground_executor()
            .spawn(async move {
                // SAFETY: Deferred until GPUI releases its `App` borrow because `setFrameOrigin:`
                // notifies `windowDidMove:` synchronously on the main thread.
                unsafe {
                    let _: () = msg_send![&*panel.0, setFrameOrigin: origin];
                }
            })
            .detach();
        true
    }

    pub struct AppKitWindow(Retained<AnyObject>);

    impl AppKitWindow {
        pub fn of(window: &gpui::Window) -> Option<Self> {
            let RawWindowHandle::AppKit(handle) =
                HasWindowHandle::window_handle(window).ok()?.as_raw()
            else {
                return None;
            };
            let view = handle.ns_view.as_ptr().cast::<AnyObject>();
            // SAFETY: the view belongs to this open window; retaining keeps its NSWindow alive.
            unsafe {
                let ns_window: *mut AnyObject = msg_send![view, window];
                Retained::retain(ns_window).map(Self)
            }
        }
    }

    impl FrameWindow for AppKitWindow {
        fn frame(&self) -> Result<super::Frame> {
            // SAFETY: plain NSWindow getters on a retained window, on the main thread.
            unsafe {
                let style: usize = msg_send![&*self.0, styleMask];
                if style & FULL_SCREEN != 0 {
                    return Err(ServiceError::Unsupported(
                        "A full-screen window keeps its frame".into(),
                    ));
                }
                let frame: CGRect = msg_send![&*self.0, frame];
                Ok(frame.into())
            }
        }

        fn visible_frame(&self) -> Result<super::Frame> {
            // SAFETY: NSWindow/NSScreen getters on the main thread; nil screens are checked.
            unsafe {
                let mut screen: *mut AnyObject = msg_send![&*self.0, screen];
                if screen.is_null() {
                    screen = msg_send![objc2::class!(NSScreen), mainScreen];
                }
                if screen.is_null() {
                    return Err(ServiceError::Unsupported("No screen".into()));
                }
                let frame: CGRect = msg_send![screen, visibleFrame];
                Ok(frame.into())
            }
        }

        fn is_maximized(&self) -> bool {
            // SAFETY: NSWindow getter on the main thread.
            let zoomed: Bool = unsafe { msg_send![&*self.0, isZoomed] };
            zoomed.as_bool()
        }

        fn set_maximized(&self, maximized: bool) {
            if self.is_maximized() != maximized {
                // SAFETY: `zoom:` toggles the zoomed state and accepts a nil sender.
                unsafe {
                    let _: () = msg_send![&*self.0, zoom: std::ptr::null::<AnyObject>()];
                }
            }
        }

        fn set_frame_animated(&self, frame: super::Frame) {
            let rect = CGRect {
                origin: CGPoint {
                    x: f64::from(frame.x),
                    y: f64::from(frame.y),
                },
                size: CGSize {
                    width: f64::from(frame.width),
                    height: f64::from(frame.height),
                },
            };
            // SAFETY: NSWindow setter on the main thread. Unlike user resizing, this frame
            // change is not held to the window's minimum size, so the card can be narrower.
            unsafe {
                let _: () =
                    msg_send![&*self.0, setFrame: rect, display: Bool::YES, animate: Bool::YES];
            }
        }

        fn set_always_on_top(&self, on_top: bool) {
            let level = if on_top { FLOATING_LEVEL } else { NORMAL_LEVEL };
            // SAFETY: NSWindow setter on the main thread.
            unsafe {
                let _: () = msg_send![&*self.0, setLevel: level];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_respects_titlebar_scale_and_offscreen_recovery() {
        let screen = Frame {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1050.0,
        };
        let saved = Frame {
            x: 4000.0,
            y: 300.0,
            width: 1800.0,
            height: 1200.0,
        };
        assert_eq!(
            restore(saved, 2.0, 1.0, &[screen]).unwrap(),
            Frame {
                x: 510.0,
                y: 225.0,
                width: 900.0,
                height: 600.0
            }
        );
        let visible = Frame {
            x: 1792.0,
            y: 100.0,
            width: 900.0,
            height: 600.0,
        };
        assert_eq!(restore(visible, 1.0, 1.0, &[screen]).unwrap(), visible);
        assert_ne!(
            restore(
                Frame {
                    x: 1800.0,
                    ..visible
                },
                1.0,
                1.0,
                &[screen]
            )
            .unwrap()
            .x,
            1800.0
        );
        assert!(restore(saved, 0.0, 1.0, &[screen]).is_err());
    }

    #[test]
    fn nsis_relaunch_args_quote_forward_slashes_spaces_and_quotes() {
        use std::ffi::OsStr;

        assert_eq!(escape_nsis_arg(OsStr::new("--profile")), "--profile");
        assert_eq!(
            escape_nsis_arg(OsStr::new("C:/qa/profile")),
            "\"C:/qa/profile\""
        );
        assert_eq!(
            escape_nsis_arg(OsStr::new(r"C:\qa dir\")),
            r#""C:\qa dir\\""#
        );
        assert_eq!(escape_nsis_arg(OsStr::new(r#"a / "b""#)), r#""a / \"b\"""#);
        assert_eq!(escape_nsis_arg(OsStr::new(r#"a"b"#)), r#"a\"b"#);
        assert_eq!(escape_nsis_arg(OsStr::new("")), r#""""#);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn floating_panel_configuration_strips_titled_chrome_and_orders_front() {
        use std::{ffi::c_void, sync::OnceLock};

        use objc2::{
            class, msg_send,
            rc::Retained,
            runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel},
            sel,
        };

        #[derive(Clone, Copy)]
        struct OrderFrontSnapshot {
            style_mask: usize,
            level: isize,
            movable: bool,
            opaque: bool,
            background_alpha: f64,
            has_shadow: bool,
            shadow_invalidated: bool,
            hides_on_deactivate: bool,
            sharing_type: usize,
            collection_behavior: usize,
            floating_panel: bool,
        }

        struct PanelProbe {
            style_mask: usize,
            level: isize,
            movable: bool,
            opaque: bool,
            background_alpha: f64,
            has_shadow: bool,
            shadow_invalidated: bool,
            hides_on_deactivate: bool,
            sharing_type: usize,
            collection_behavior: usize,
            floating_panel: bool,
            at_order_front: Option<OrderFrontSnapshot>,
        }

        unsafe fn state(obj: *mut AnyObject) -> &'static mut PanelProbe {
            unsafe {
                let obj = &*obj;
                let ptr = *obj
                    .class()
                    .instance_variable(c"probe")
                    .expect("probe ivar")
                    .load_ptr::<*mut c_void>(obj);
                &mut *ptr.cast::<PanelProbe>()
            }
        }

        extern "C" fn level(obj: *mut AnyObject, _: Sel) -> isize {
            unsafe { state(obj).level }
        }
        extern "C" fn is_movable(obj: *mut AnyObject, _: Sel) -> Bool {
            Bool::new(unsafe { state(obj).movable })
        }
        extern "C" fn set_style_mask(obj: *mut AnyObject, _: Sel, mask: usize) {
            let probe = unsafe { state(obj) };
            probe.style_mask = mask;
            // Mirror AppKit resetting level and movability when styleMask changes.
            probe.level = 0;
            probe.movable = false;
        }
        extern "C" fn set_level(obj: *mut AnyObject, _: Sel, level: isize) {
            unsafe { state(obj).level = level };
        }
        extern "C" fn set_movable(obj: *mut AnyObject, _: Sel, movable: Bool) {
            unsafe { state(obj).movable = movable.as_bool() };
        }
        extern "C" fn set_opaque(obj: *mut AnyObject, _: Sel, opaque: Bool) {
            unsafe { state(obj).opaque = opaque.as_bool() };
        }
        extern "C" fn set_background_color(obj: *mut AnyObject, _: Sel, color: *mut AnyObject) {
            let alpha: f64 = unsafe { msg_send![color, alphaComponent] };
            unsafe { state(obj).background_alpha = alpha };
        }
        extern "C" fn set_has_shadow(obj: *mut AnyObject, _: Sel, shadow: Bool) {
            unsafe { state(obj).has_shadow = shadow.as_bool() };
        }
        extern "C" fn invalidate_shadow(obj: *mut AnyObject, _: Sel) {
            unsafe { state(obj).shadow_invalidated = true };
        }
        extern "C" fn set_hides_on_deactivate(obj: *mut AnyObject, _: Sel, hides: Bool) {
            unsafe { state(obj).hides_on_deactivate = hides.as_bool() };
        }
        extern "C" fn set_sharing_type(obj: *mut AnyObject, _: Sel, sharing_type: usize) {
            unsafe { state(obj).sharing_type = sharing_type };
        }
        extern "C" fn set_collection_behavior(obj: *mut AnyObject, _: Sel, behavior: usize) {
            unsafe { state(obj).collection_behavior = behavior };
        }
        extern "C" fn set_floating_panel(obj: *mut AnyObject, _: Sel, floating: Bool) {
            unsafe { state(obj).floating_panel = floating.as_bool() };
        }
        extern "C" fn order_front_regardless(obj: *mut AnyObject, _: Sel) {
            let probe = unsafe { state(obj) };
            probe.at_order_front = Some(OrderFrontSnapshot {
                style_mask: probe.style_mask,
                level: probe.level,
                movable: probe.movable,
                opaque: probe.opaque,
                background_alpha: probe.background_alpha,
                has_shadow: probe.has_shadow,
                shadow_invalidated: probe.shadow_invalidated,
                hides_on_deactivate: probe.hides_on_deactivate,
                sharing_type: probe.sharing_type,
                collection_behavior: probe.collection_behavior,
                floating_panel: probe.floating_panel,
            });
        }

        static PANEL_CLASS: OnceLock<usize> = OnceLock::new();
        let class = *PANEL_CLASS.get_or_init(|| {
            let mut decl = ClassBuilder::new(c"AnarlogFloatingPanelProbe", class!(NSObject))
                .expect("unique Objective-C test class");
            decl.add_ivar::<*mut c_void>(c"probe");
            unsafe {
                decl.add_method(
                    sel!(level),
                    level as extern "C" fn(*mut AnyObject, Sel) -> isize,
                );
                decl.add_method(
                    sel!(isMovable),
                    is_movable as extern "C" fn(*mut AnyObject, Sel) -> Bool,
                );
                decl.add_method(
                    sel!(setStyleMask:),
                    set_style_mask as extern "C" fn(*mut AnyObject, Sel, usize),
                );
                decl.add_method(
                    sel!(setLevel:),
                    set_level as extern "C" fn(*mut AnyObject, Sel, isize),
                );
                decl.add_method(
                    sel!(setMovable:),
                    set_movable as extern "C" fn(*mut AnyObject, Sel, Bool),
                );
                decl.add_method(
                    sel!(setOpaque:),
                    set_opaque as extern "C" fn(*mut AnyObject, Sel, Bool),
                );
                decl.add_method(
                    sel!(setBackgroundColor:),
                    set_background_color as extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
                decl.add_method(
                    sel!(setHasShadow:),
                    set_has_shadow as extern "C" fn(*mut AnyObject, Sel, Bool),
                );
                decl.add_method(
                    sel!(invalidateShadow),
                    invalidate_shadow as extern "C" fn(*mut AnyObject, Sel),
                );
                decl.add_method(
                    sel!(setHidesOnDeactivate:),
                    set_hides_on_deactivate as extern "C" fn(*mut AnyObject, Sel, Bool),
                );
                decl.add_method(
                    sel!(setSharingType:),
                    set_sharing_type as extern "C" fn(*mut AnyObject, Sel, usize),
                );
                decl.add_method(
                    sel!(setCollectionBehavior:),
                    set_collection_behavior as extern "C" fn(*mut AnyObject, Sel, usize),
                );
                decl.add_method(
                    sel!(setFloatingPanel:),
                    set_floating_panel as extern "C" fn(*mut AnyObject, Sel, Bool),
                );
                decl.add_method(
                    sel!(orderFrontRegardless),
                    order_front_regardless as extern "C" fn(*mut AnyObject, Sel),
                );
            }
            decl.register() as *const AnyClass as usize
        });

        let mut probe = PanelProbe {
            style_mask: (1 << 0) | (1 << 15) | (1 << 7),
            level: 101,
            movable: true,
            opaque: true,
            background_alpha: 1.0,
            has_shadow: true,
            shadow_invalidated: false,
            hides_on_deactivate: true,
            sharing_type: 1,
            collection_behavior: 0,
            floating_panel: false,
            at_order_front: None,
        };
        let panel: Retained<AnyObject> = unsafe {
            let class = &*(class as *const AnyClass);
            let obj: Retained<AnyObject> = msg_send![class, new];
            obj.class()
                .instance_variable(c"probe")
                .unwrap()
                .load_ptr::<*mut c_void>(&obj)
                .write((&raw mut probe).cast());
            obj
        };
        macos::configure_native_floating_panel(&panel, true);
        drop(panel);

        let at_order_front = probe.at_order_front.expect("orderFrontRegardless called");
        assert_eq!(at_order_front.style_mask, FLOATING_PANEL_STYLE_MASK);
        assert_eq!(at_order_front.level, 101);
        assert!(at_order_front.movable);
        assert!(!at_order_front.opaque);
        assert_eq!(at_order_front.background_alpha, 0.0);
        assert!(!at_order_front.has_shadow);
        assert!(at_order_front.shadow_invalidated);
        assert!(!at_order_front.hides_on_deactivate);
        assert_eq!(at_order_front.sharing_type, FLOATING_PANEL_SHARING_NONE);
        assert_eq!(
            at_order_front.collection_behavior,
            FLOATING_PANEL_COLLECTION_BEHAVIOR
        );
        assert!(at_order_front.floating_panel);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn floating_glass_backdrop_inserts_below_gpui_view_syncs_and_hides() {
        use std::{ffi::c_void, sync::OnceLock};

        use objc2::{
            class, msg_send,
            rc::Retained,
            runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel},
            sel,
        };

        use super::appkit::{CGPoint, CGRect, CGSize};

        // Pure geometry fitting: zoom scaling, pre-resize clamping, and flipped coordinates.
        let compact = FloatingGlassBackdrop {
            x: 4.0,
            y: 4.0,
            width: 100.0,
            height: 38.0,
            corner_radius: 19.0,
            dark: false,
            tinted: false,
            interactive: true,
        };
        assert_eq!(
            macos::fit_floating_glass_frame(compact, 1.25, 135.0, 84.0, false),
            macos::GlassGeometry {
                x: 5.0,
                y: 5.0,
                width: 125.0,
                height: 47.5,
                corner_radius: 23.75,
            }
        );
        assert_eq!(
            macos::fit_floating_glass_frame(compact, 1.0, 108.0, 67.0, true),
            macos::GlassGeometry {
                x: 4.0,
                y: 25.0,
                width: 100.0,
                height: 38.0,
                corner_radius: 19.0,
            }
        );
        let expanding = FloatingGlassBackdrop {
            width: 360.0,
            height: 430.0,
            corner_radius: 16.0,
            interactive: false,
            ..compact
        };
        assert_eq!(
            macos::fit_floating_glass_frame(expanding, 1.0, 108.0, 67.0, false),
            macos::GlassGeometry {
                x: 4.0,
                y: 4.0,
                width: 104.0,
                height: 63.0,
                corner_radius: 16.0,
            }
        );

        struct GlassViewState {
            identifier: Option<Retained<AnyObject>>,
            wants_layer: bool,
            hidden: bool,
            frame: CGRect,
            corner_radius: f64,
            style: isize,
            appearance: Option<Retained<AnyObject>>,
            tint_color: Option<Retained<AnyObject>>,
            interactive: bool,
            frame_writes: usize,
        }

        struct SuperviewState {
            bounds: CGRect,
            subviews: Vec<Retained<AnyObject>>,
            last_positioned: Option<(isize, *const AnyObject)>,
        }

        unsafe fn super_state(obj: *mut AnyObject) -> &'static mut SuperviewState {
            unsafe {
                let obj = &*obj;
                let ptr = *obj
                    .class()
                    .instance_variable(c"probe")
                    .expect("superview probe ivar")
                    .load_ptr::<*mut c_void>(obj);
                &mut *ptr.cast::<SuperviewState>()
            }
        }

        unsafe fn glass_state(obj: *mut AnyObject) -> &'static mut GlassViewState {
            unsafe {
                let obj = &*obj;
                let ptr = *obj
                    .class()
                    .instance_variable(c"probe")
                    .expect("glass probe ivar")
                    .load_ptr::<*mut c_void>(obj);
                &mut *ptr.cast::<GlassViewState>()
            }
        }

        extern "C" fn super_bounds(obj: *mut AnyObject, _: Sel) -> CGRect {
            unsafe { super_state(obj).bounds }
        }
        extern "C" fn super_is_flipped(_: *mut AnyObject, _: Sel) -> Bool {
            Bool::NO
        }
        extern "C" fn super_subviews(obj: *mut AnyObject, _: Sel) -> *mut AnyObject {
            unsafe {
                let array: *mut AnyObject = msg_send![class!(NSMutableArray), array];
                for subview in &super_state(obj).subviews {
                    let _: () = msg_send![array, addObject: &**subview];
                }
                array
            }
        }
        extern "C" fn super_add_subview(
            obj: *mut AnyObject,
            _: Sel,
            view: *mut AnyObject,
            positioned: isize,
            relative_to: *mut AnyObject,
        ) {
            unsafe {
                let state = super_state(obj);
                state.last_positioned = Some((positioned, relative_to.cast_const()));
                if let Some(retained) = Retained::retain(view) {
                    state.subviews.insert(0, retained);
                }
            }
        }

        extern "C" fn glass_init_with_frame(
            obj: *mut AnyObject,
            _: Sel,
            frame: CGRect,
        ) -> *mut AnyObject {
            unsafe {
                let state = Box::new(GlassViewState {
                    identifier: None,
                    wants_layer: false,
                    hidden: false,
                    frame,
                    corner_radius: 0.0,
                    style: -1,
                    appearance: None,
                    tint_color: None,
                    interactive: false,
                    frame_writes: 0,
                });
                (*obj)
                    .class()
                    .instance_variable(c"probe")
                    .unwrap()
                    .load_ptr::<*mut c_void>(&*obj)
                    .write(Box::into_raw(state).cast());
                obj
            }
        }
        extern "C" fn glass_identifier(obj: *mut AnyObject, _: Sel) -> *mut AnyObject {
            unsafe {
                glass_state(obj)
                    .identifier
                    .as_ref()
                    .map_or(std::ptr::null_mut(), |id| {
                        Retained::as_ptr(id) as *mut AnyObject
                    })
            }
        }
        extern "C" fn glass_set_identifier(obj: *mut AnyObject, _: Sel, id: *mut AnyObject) {
            unsafe { glass_state(obj).identifier = Retained::retain(id) };
        }
        extern "C" fn glass_set_wants_layer(obj: *mut AnyObject, _: Sel, wants: Bool) {
            unsafe { glass_state(obj).wants_layer = wants.as_bool() };
        }
        extern "C" fn glass_is_hidden(obj: *mut AnyObject, _: Sel) -> Bool {
            Bool::new(unsafe { glass_state(obj).hidden })
        }
        extern "C" fn glass_set_hidden(obj: *mut AnyObject, _: Sel, hidden: Bool) {
            unsafe { glass_state(obj).hidden = hidden.as_bool() };
        }
        extern "C" fn glass_frame(obj: *mut AnyObject, _: Sel) -> CGRect {
            unsafe { glass_state(obj).frame }
        }
        extern "C" fn glass_set_frame(obj: *mut AnyObject, _: Sel, frame: CGRect) {
            let state = unsafe { glass_state(obj) };
            state.frame = frame;
            state.frame_writes += 1;
        }
        extern "C" fn glass_corner_radius(obj: *mut AnyObject, _: Sel) -> f64 {
            unsafe { glass_state(obj).corner_radius }
        }
        extern "C" fn glass_set_corner_radius(obj: *mut AnyObject, _: Sel, radius: f64) {
            unsafe { glass_state(obj).corner_radius = radius };
        }
        extern "C" fn glass_style(obj: *mut AnyObject, _: Sel) -> isize {
            unsafe { glass_state(obj).style }
        }
        extern "C" fn glass_set_style(obj: *mut AnyObject, _: Sel, style: isize) {
            unsafe { glass_state(obj).style = style };
        }
        extern "C" fn glass_appearance(obj: *mut AnyObject, _: Sel) -> *mut AnyObject {
            unsafe {
                glass_state(obj)
                    .appearance
                    .as_ref()
                    .map_or(std::ptr::null_mut(), |a| {
                        Retained::as_ptr(a) as *mut AnyObject
                    })
            }
        }
        extern "C" fn glass_set_appearance(
            obj: *mut AnyObject,
            _: Sel,
            appearance: *mut AnyObject,
        ) {
            unsafe { glass_state(obj).appearance = Retained::retain(appearance) };
        }
        extern "C" fn glass_tint_color(obj: *mut AnyObject, _: Sel) -> *mut AnyObject {
            unsafe {
                glass_state(obj)
                    .tint_color
                    .as_ref()
                    .map_or(std::ptr::null_mut(), |c| {
                        Retained::as_ptr(c) as *mut AnyObject
                    })
            }
        }
        extern "C" fn glass_set_tint_color(obj: *mut AnyObject, _: Sel, color: *mut AnyObject) {
            unsafe { glass_state(obj).tint_color = Retained::retain(color) };
        }
        extern "C" fn glass_effect_is_interactive(obj: *mut AnyObject, _: Sel) -> Bool {
            Bool::new(unsafe { glass_state(obj).interactive })
        }
        extern "C" fn glass_set_effect_is_interactive(
            obj: *mut AnyObject,
            _: Sel,
            interactive: Bool,
        ) {
            unsafe { glass_state(obj).interactive = interactive.as_bool() };
        }
        extern "C" fn native_identifier(_: *mut AnyObject, _: Sel) -> *mut AnyObject {
            std::ptr::null_mut()
        }

        static CLASSES: OnceLock<(usize, usize, usize)> = OnceLock::new();
        let (super_cls_ptr, glass_cls_ptr, native_cls_ptr) = *CLASSES.get_or_init(|| {
            let mut super_decl = ClassBuilder::new(c"AnarlogGlassSuperviewProbe", class!(NSObject))
                .expect("unique superview test class");
            super_decl.add_ivar::<*mut c_void>(c"probe");
            unsafe {
                super_decl.add_method(
                    sel!(bounds),
                    super_bounds as extern "C" fn(*mut AnyObject, Sel) -> CGRect,
                );
                super_decl.add_method(
                    sel!(isFlipped),
                    super_is_flipped as extern "C" fn(*mut AnyObject, Sel) -> Bool,
                );
                super_decl.add_method(
                    sel!(subviews),
                    super_subviews as extern "C" fn(*mut AnyObject, Sel) -> *mut AnyObject,
                );
                super_decl.add_method(
                    sel!(addSubview:positioned:relativeTo:),
                    super_add_subview
                        as extern "C" fn(
                            *mut AnyObject,
                            Sel,
                            *mut AnyObject,
                            isize,
                            *mut AnyObject,
                        ),
                );
            }
            let super_cls = super_decl.register() as *const AnyClass as usize;

            let mut glass_decl = ClassBuilder::new(c"AnarlogGlassViewProbe", class!(NSObject))
                .expect("unique glass view test class");
            glass_decl.add_ivar::<*mut c_void>(c"probe");
            unsafe {
                glass_decl.add_method(
                    sel!(initWithFrame:),
                    glass_init_with_frame
                        as extern "C" fn(*mut AnyObject, Sel, CGRect) -> *mut AnyObject,
                );
                glass_decl.add_method(
                    sel!(identifier),
                    glass_identifier as extern "C" fn(*mut AnyObject, Sel) -> *mut AnyObject,
                );
                glass_decl.add_method(
                    sel!(setIdentifier:),
                    glass_set_identifier as extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
                glass_decl.add_method(
                    sel!(setWantsLayer:),
                    glass_set_wants_layer as extern "C" fn(*mut AnyObject, Sel, Bool),
                );
                glass_decl.add_method(
                    sel!(isHidden),
                    glass_is_hidden as extern "C" fn(*mut AnyObject, Sel) -> Bool,
                );
                glass_decl.add_method(
                    sel!(setHidden:),
                    glass_set_hidden as extern "C" fn(*mut AnyObject, Sel, Bool),
                );
                glass_decl.add_method(
                    sel!(frame),
                    glass_frame as extern "C" fn(*mut AnyObject, Sel) -> CGRect,
                );
                glass_decl.add_method(
                    sel!(setFrame:),
                    glass_set_frame as extern "C" fn(*mut AnyObject, Sel, CGRect),
                );
                glass_decl.add_method(
                    sel!(cornerRadius),
                    glass_corner_radius as extern "C" fn(*mut AnyObject, Sel) -> f64,
                );
                glass_decl.add_method(
                    sel!(setCornerRadius:),
                    glass_set_corner_radius as extern "C" fn(*mut AnyObject, Sel, f64),
                );
                glass_decl.add_method(
                    sel!(style),
                    glass_style as extern "C" fn(*mut AnyObject, Sel) -> isize,
                );
                glass_decl.add_method(
                    sel!(setStyle:),
                    glass_set_style as extern "C" fn(*mut AnyObject, Sel, isize),
                );
                glass_decl.add_method(
                    sel!(appearance),
                    glass_appearance as extern "C" fn(*mut AnyObject, Sel) -> *mut AnyObject,
                );
                glass_decl.add_method(
                    sel!(setAppearance:),
                    glass_set_appearance as extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
                glass_decl.add_method(
                    sel!(tintColor),
                    glass_tint_color as extern "C" fn(*mut AnyObject, Sel) -> *mut AnyObject,
                );
                glass_decl.add_method(
                    sel!(setTintColor:),
                    glass_set_tint_color as extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
                );
                glass_decl.add_method(
                    sel!(effectIsInteractive),
                    glass_effect_is_interactive as extern "C" fn(*mut AnyObject, Sel) -> Bool,
                );
                glass_decl.add_method(
                    sel!(setEffectIsInteractive:),
                    glass_set_effect_is_interactive as extern "C" fn(*mut AnyObject, Sel, Bool),
                );
            }
            let glass_cls = glass_decl.register() as *const AnyClass as usize;

            let mut native_decl = ClassBuilder::new(c"AnarlogNativeViewProbe", class!(NSObject))
                .expect("unique native view test class");
            unsafe {
                native_decl.add_method(
                    sel!(identifier),
                    native_identifier as extern "C" fn(*mut AnyObject, Sel) -> *mut AnyObject,
                );
            }
            let native_cls = native_decl.register() as *const AnyClass as usize;

            (super_cls, glass_cls, native_cls)
        });

        let (super_cls, glass_cls, native_cls) = unsafe {
            (
                &*(super_cls_ptr as *const AnyClass),
                &*(glass_cls_ptr as *const AnyClass),
                &*(native_cls_ptr as *const AnyClass),
            )
        };
        let native_view: Retained<AnyObject> = unsafe { msg_send![native_cls, new] };
        let mut s_state = SuperviewState {
            bounds: CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width: 108.0,
                    height: 67.0,
                },
            },
            subviews: vec![native_view.clone()],
            last_positioned: None,
        };
        let superview: Retained<AnyObject> = unsafe {
            let obj: Retained<AnyObject> = msg_send![super_cls, new];
            obj.class()
                .instance_variable(c"probe")
                .unwrap()
                .load_ptr::<*mut c_void>(&obj)
                .write((&raw mut s_state).cast());
            obj
        };

        // First sync inserts a single glass view below GPUI's native view.
        assert!(macos::sync_native_floating_glass_backdrop(
            &superview,
            &native_view,
            glass_cls,
            Some(compact),
            1.0,
        ));
        assert_eq!(s_state.subviews.len(), 2);
        assert_eq!(
            s_state.last_positioned,
            Some((-1, Retained::as_ptr(&native_view)))
        );
        let glass_ptr = Retained::as_ptr(&s_state.subviews[0]) as *mut AnyObject;
        {
            let gs = unsafe { glass_state(glass_ptr) };
            assert!(gs.wants_layer);
            assert!(!gs.hidden);
            assert_eq!(gs.frame.origin.x, 4.0);
            assert_eq!(gs.frame.origin.y, 4.0);
            assert_eq!(gs.frame.size.width, 100.0);
            assert_eq!(gs.frame.size.height, 38.0);
            assert_eq!(gs.corner_radius, 19.0);
            assert_eq!(gs.style, 0);
            assert!(gs.tint_color.is_none());
            assert!(gs.interactive);
            assert_eq!(gs.frame_writes, 1);
        }

        // Identical steady-state sync reuses the view without duplicating or rewriting frame.
        assert!(macos::sync_native_floating_glass_backdrop(
            &superview,
            &native_view,
            glass_cls,
            Some(compact),
            1.0,
        ));
        assert_eq!(s_state.subviews.len(), 2);
        assert_eq!(unsafe { glass_state(glass_ptr).frame_writes }, 1);

        // Hover + dark + tinted (dictation) updates the same subview in place.
        let hovered_dark = FloatingGlassBackdrop {
            height: 59.0,
            corner_radius: 16.0,
            dark: true,
            tinted: true,
            interactive: false,
            ..compact
        };
        assert!(macos::sync_native_floating_glass_backdrop(
            &superview,
            &native_view,
            glass_cls,
            Some(hovered_dark),
            1.0,
        ));
        assert_eq!(s_state.subviews.len(), 2);
        {
            let gs = unsafe { glass_state(glass_ptr) };
            assert_eq!(gs.frame.size.height, 59.0);
            assert_eq!(gs.corner_radius, 16.0);
            assert!(gs.tint_color.is_some());
            assert!(!gs.interactive);
            assert_eq!(gs.frame_writes, 2);
        }

        // Passing None hides the glass view; passing Some un-hides it.
        assert!(macos::sync_native_floating_glass_backdrop(
            &superview,
            &native_view,
            glass_cls,
            None,
            1.0,
        ));
        assert!(unsafe { glass_state(glass_ptr).hidden });

        assert!(macos::sync_native_floating_glass_backdrop(
            &superview,
            &native_view,
            glass_cls,
            Some(compact),
            1.0,
        ));
        assert!(!unsafe { glass_state(glass_ptr).hidden });

        // Clean up boxed probe state attached to the test ObjC instance.
        unsafe {
            let ptr = *(*glass_ptr)
                .class()
                .instance_variable(c"probe")
                .unwrap()
                .load_ptr::<*mut c_void>(&*glass_ptr);
            drop(Box::from_raw(ptr.cast::<GlassViewState>()));
        }
        drop(superview);
        drop(s_state);
    }

    #[test]
    fn restored_recording_controls_stay_visible_after_a_display_shrinks() {
        let bar = size(px(108.), px(67.)).to_device_pixels(1.25);
        let saved = (1852, 2045);
        assert_eq!(fit_floating_panel(saved, bar, [0, 0, 3840, 2140]), saved);
        assert_eq!(
            fit_floating_panel(saved, bar, [0, 0, 1920, 1040]),
            (1785, 956)
        );
    }

    #[test]
    fn floating_drag_anchor_computes_origin_from_pointer_delta() {
        let anchor = FloatingDragAnchor {
            pointer_x: 500.0,
            pointer_y: 300.0,
            origin_x: 450.0,
            origin_y: 280.0,
        };
        assert_eq!(anchor.next_origin(560.0, 255.0), (510.0, 235.0));
        assert_eq!(anchor.next_origin(500.0, 300.0), (450.0, 280.0));
    }
}
