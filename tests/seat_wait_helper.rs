// bd-api-wake-fixed-sleep-l2ha5: a bounded wait on a real signal. Included by
// the live proof and by its unit test so both run one implementation.
#[allow(dead_code)]
fn wait_for_seat_act(
    source: &mut dyn FnMut() -> Option<String>,
    timeout: std::time::Duration,
    poll: std::time::Duration,
) -> Result<String, String> {
    let start = std::time::Instant::now();
    let mut last = None;
    loop {
        if let Some(status) = source() {
            last = Some(status.clone());
            let word = status.trim();
            if !word.is_empty() && !word.eq_ignore_ascii_case("idle") {
                return Ok(status);
            }
        }
        if start.elapsed() >= timeout {
            return Err(last.unwrap_or_else(|| "no status".to_string()));
        }
        std::thread::sleep(poll);
    }
}
