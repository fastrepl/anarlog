#![cfg(target_os = "windows")]

use std::sync::mpsc;
use std::time::Duration;

use notification_windows::{
    Notification, NotificationCountdown, NotificationLabels, dismiss_all,
    setup_notification_timeout_handler, show,
};
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetWindowRect, IsWindowVisible, SetCursorPos,
};
use windows::core::w;

fn show_countdown() -> RECT {
    let countdown = Notification::builder()
        .key("meeting-ended")
        .title("Did your meeting end?")
        .message("Anarlog will stop listening in 30 seconds.")
        .timeout(Duration::from_secs(2))
        .action_label("Stop")
        .countdown(NotificationCountdown::StopListening)
        .build();
    show(&countdown, &NotificationLabels::english());
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(10));
        let Ok(hwnd) = (unsafe { FindWindowExW(None, None, w!("AnarlogNotification"), None) })
        else {
            continue;
        };
        if unsafe { IsWindowVisible(hwnd) }.as_bool() {
            let mut rect = RECT::default();
            unsafe { GetWindowRect(hwnd, &mut rect) }.unwrap();
            return rect;
        }
    }
    panic!("the countdown did not appear");
}

#[test]
fn only_deliberate_hover_holds_the_meeting_end_countdown() {
    let (timed_out_tx, timed_out_rx) = mpsc::channel();
    setup_notification_timeout_handler(move |key| timed_out_tx.send(key).unwrap());
    let move_to = |x, y| unsafe { SetCursorPos(x, y) }.unwrap();

    let rect = show_countdown();
    let (x, y) = (rect.left + 100, rect.top + 30);
    dismiss_all();
    move_to(x, y);
    std::thread::sleep(Duration::from_millis(200));

    show_countdown();
    timed_out_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("a resting pointer held the countdown");

    show_countdown();
    for step in 1..=10 {
        std::thread::sleep(Duration::from_millis(20));
        move_to(x + step * 4, y);
    }
    assert!(
        timed_out_rx.recv_timeout(Duration::from_secs(4)).is_err(),
        "deliberate hover did not hold the countdown"
    );

    move_to(rect.left - 100, rect.bottom + 200);
    timed_out_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("the countdown did not resume after the pointer left");
}
