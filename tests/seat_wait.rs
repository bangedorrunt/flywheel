// bd-api-wake-fixed-sleep-l2ha5: the live API-wake proof waits on a real
// signal instead of a fixed sleep; these tests pin the helper's two edges.
include!("seat_wait_helper.rs");

use std::time::Duration;

#[test]
fn the_wait_helper_returns_when_the_seat_leaves_idle() {
    let mut polls = 0;
    let status = wait_for_seat_act(
        &mut || {
            polls += 1;
            Some(if polls < 3 { "idle" } else { "working" }.to_string())
        },
        Duration::from_secs(5),
        Duration::from_millis(1),
    )
    .expect("the seat leaves idle");
    assert_eq!(status, "working");
    assert_eq!(polls, 3);
}

#[test]
fn the_wait_helper_times_out_with_the_last_status() {
    let error = wait_for_seat_act(
        &mut || Some("idle".to_string()),
        Duration::from_millis(5),
        Duration::from_millis(1),
    )
    .unwrap_err();
    assert_eq!(error, "idle");
}
