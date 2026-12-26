#![cfg(target_os = "windows")]

use std::sync::mpsc;
use std::time::{Duration, Instant};

use notification_windows::{
    Notification, NotificationAction, NotificationLabels, dismiss_all,
    setup_notification_option_selected_handler, show,
};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_DOWN, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GUI_INMENUMODE, GUITHREADINFO, GetClientRect, GetDesktopWindow,
    GetGUIThreadInfo, GetWindowThreadProcessId, IsWindow, PostMessageW, SendMessageW, WM_KEYDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_TIMER,
};
use windows::core::w;

fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn post(hwnd: HWND, message: u32, wparam: usize, lparam: isize) {
    unsafe { PostMessageW(Some(hwnd), message, WPARAM(wparam), LPARAM(lparam)) }.unwrap();
}

fn is_open(hwnd: HWND) -> bool {
    unsafe { IsWindow(Some(hwnd)) }.as_bool()
}

fn open_reminder_menu(timeout: Duration) -> HWND {
    let reminder = Notification::builder()
        .key("reminder")
        .title("Design sync")
        .message("Starting soon")
        .timeout(timeout)
        .action(NotificationAction::JoinAndRecord)
        .action_menu("Open meeting", NotificationAction::OpenMeeting)
        .build();
    show(&reminder, &NotificationLabels::english());
    let hwnd = wait_for("the reminder", || {
        unsafe {
            FindWindowExW(
                Some(GetDesktopWindow()),
                None,
                w!("AnarlogNotification"),
                None,
            )
        }
        .ok()
    });

    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client) }.unwrap();
    let caret_x = client.right - client.right * 26 / 360;
    let caret_y = client.bottom / 2;
    post(hwnd, WM_LBUTTONUP, 0, ((caret_y << 16) | caret_x) as isize);

    let thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
    wait_for("the options menu", || {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
        info.flags.contains(GUI_INMENUMODE).then_some(())
    });
    hwnd
}

#[test]
fn open_reminder_menu_handles_window_messages_commands_and_the_chosen_action() {
    let (chosen_tx, chosen_rx) = mpsc::channel();
    setup_notification_option_selected_handler(move |key, index| {
        chosen_tx.send((key, index)).unwrap();
    });

    let hwnd = open_reminder_menu(Duration::from_secs(60));
    dismiss_all();
    wait_for("the reminder to be dismissed under its menu", || {
        (!is_open(hwnd)).then_some(())
    });

    let timeout = Duration::from_secs(2);
    let hwnd = open_reminder_menu(timeout);
    for (message, wparam) in [
        (WM_PAINT, 0),
        (WM_TIMER, 1),
        (WM_MOUSEMOVE, 0),
        (WM_MOUSELEAVE, 0),
    ] {
        unsafe { SendMessageW(hwnd, message, Some(WPARAM(wparam)), Some(LPARAM(0))) };
    }
    std::thread::sleep(timeout + Duration::from_millis(500));
    assert!(is_open(hwnd), "the reminder timed out under its menu");

    post(hwnd, WM_KEYDOWN, VK_DOWN.0.into(), 0);
    post(hwnd, WM_KEYDOWN, VK_RETURN.0.into(), 0);
    assert_eq!(
        chosen_rx.recv_timeout(Duration::from_secs(5)),
        Ok(("reminder".to_string(), 0))
    );
    wait_for("the reminder to close", || (!is_open(hwnd)).then_some(()));
}
