//! Push notification for fleet-down alerts (FLEETD-LINKSTAB L4).
//!
//! Any new `infra_down` row in the events table fans out to the ntfy
//! topic `cuihairu-fleet-alert`, so a ship going dark is known the moment
//! the watch face records it — not at the next human review.
//!
//! Delivery is strictly fire-and-forget: the POST runs on a detached
//! thread and any failure only logs a warning. An alerting outage must
//! never stall the control plane (both events-table write paths hook in
//! after the row is already committed).

use std::process::Command;

/// The ntfy topic that carries fleet-down alerts.
const NTFY_URL: &str = "https://ntfy.sh/cuihairu-fleet-alert";

/// Render the alert body: machine name + wall-clock time (derived from the
/// event's own ts, so the push matches the recorded row even if delivery
/// lags).
fn body(host: &str, ts: i64) -> String {
    let time = chrono::TimeZone::timestamp_opt(&chrono::Local, ts, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| ts.to_string());
    format!("{host} down at {time}")
}

/// The curl argument list for one alert POST. Separated from execution so
/// tests can assert on the wire shape without touching the network.
fn push_args(host: &str, ts: i64) -> Vec<String> {
    [
        "-m".into(),
        "5".into(), // never hang longer than 5 s
        "-s".into(),
        "-o".into(),
        "/dev/null".into(),
        "-H".into(),
        "Title: fleet 掉线".into(),
        "-d".into(),
        body(host, ts),
        NTFY_URL.into(),
    ]
    .to_vec()
}

/// Fire the ntfy alert for one `infra_down` event. Never blocks the caller
/// and never propagates errors — notification is best effort by contract.
pub fn push_down(host: &str, ts: i64) {
    push("fleet 掉线", &body(host, ts));
}

/// Generic fire-and-forget push on the same alert topic (LOADGUARD-001
/// water-level alerts ride the identical chain — one topic, one listener).
pub fn push(title: &str, text: &str) {
    let url = NTFY_URL.to_string();
    let title = title.to_string();
    let text = text.to_string();
    std::thread::spawn(move || {
        match Command::new("curl")
            .args([
                "-m",
                "5",
                "-s",
                "-o",
                "/dev/null",
                "-H",
                &format!("Title: {title}"),
                "-d",
                &text,
                &url,
            ])
            .output()
        {
            Ok(out) if out.status.success() => {}
            Ok(out) => eprintln!("notify: ntfy push failed (status {})", out.status),
            Err(e) => eprintln!("notify: ntfy spawn failed: {e}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_names_the_host_and_wall_clock() {
        let b = body("imac", 1764400000);
        assert!(b.starts_with("imac down at "), "body: {b}");
        let tail = b.trim_start_matches("imac down at ");
        // Rendered wall clock (has colons), not a bare epoch number.
        assert!(tail.contains(':'), "expected local time in {tail}");
    }

    #[test]
    fn push_args_carry_title_body_and_url() {
        let args = push_args("imac", 1764400000);
        let title = args.iter().position(|a| a == "-H").unwrap();
        assert_eq!(args[title + 1], "Title: fleet 掉线");
        let data = args.iter().position(|a| a == "-d").unwrap();
        assert!(args[data + 1].starts_with("imac down at "));
        assert_eq!(*args.last().unwrap(), NTFY_URL);
    }

    #[test]
    fn body_falls_back_to_epoch_when_ts_is_out_of_range() {
        let b = body("imac", i64::MAX);
        assert_eq!(b, format!("imac down at {}", i64::MAX));
    }
}
