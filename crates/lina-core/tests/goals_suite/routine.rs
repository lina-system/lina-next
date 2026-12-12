use std::process::Command;

use chrono::{DateTime, Utc};
use lina_core::scheduler::cron::{RoutineError, next_slot};

fn instant(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text).unwrap().to_utc()
}

/// Zone, cron, after, the expected slot. Each instant is written in the zone's own offset.
#[rustfmt::skip]
const CASES: &[(&str, &str, &str, &str)] = &[
    ("Asia/Seoul", "0 0 * * *", "2026-12-01T23:59:00+09:00", "2026-12-02T00:00:00+09:00"),
    ("Asia/Seoul", "0 0 * * *", "2026-12-02T00:00:00+09:00", "2026-12-03T00:00:00+09:00"),
    ("America/Toronto", "0 9 * * *", "2026-03-07T09:00:00-05:00", "2026-03-08T09:00:00-04:00"),
    ("America/Toronto", "0 9 * * *", "2026-10-31T09:00:00-04:00", "2026-11-01T09:00:00-05:00"),
    ("America/New_York", "0 9 * * 1-5", "2026-10-22T10:00:00-04:00", "2026-10-23T09:00:00-04:00"),
    ("Asia/Hong_Kong", "0 9 * * 1-5", "2026-10-22T10:00:00-04:00", "2026-10-23T09:00:00+08:00"),
    ("America/New_York", "30 1 * * *", "2026-10-31T01:30:00-04:00", "2026-11-01T01:30:00-04:00"),
    ("America/New_York", "30 1 * * *", "2026-11-01T01:30:00-04:00", "2026-11-02T01:30:00-05:00"),
    ("America/New_York", "30 1 * * *", "2026-11-01T01:15:00-05:00", "2026-11-02T01:30:00-05:00"),
    ("America/New_York", "30 1,13 * * *", "2026-11-01T01:30:00-04:00", "2026-11-01T13:30:00-05:00"),
    ("America/New_York", "* * * * *", "2026-11-01T01:59:00-04:00", "2026-11-01T01:00:00-05:00"),
    ("America/New_York", "0 * * * *", "2026-11-01T01:00:00-04:00", "2026-11-01T01:00:00-05:00"),
    ("America/New_York", "30 2 * * *", "2026-03-07T02:30:00-05:00", "2026-03-08T03:00:00-04:00"),
    ("America/New_York", "0 * * * *", "2026-03-08T01:00:00-05:00", "2026-03-08T03:00:00-04:00"),
    ("UTC", "*/15 * * * *", "2026-12-01T12:07:30Z", "2026-12-01T12:15:00Z"),
    ("UTC", "0 0 13 * 5", "2026-12-01T00:00:00Z", "2026-12-04T00:00:00Z"),
    ("UTC", "0 0 * * 7", "2026-12-01T00:00:00Z", "2026-12-06T00:00:00Z"),
];

#[test]
fn fixed_cases() {
    for &(zone, cron, after, expected) in CASES {
        let slot = next_slot(cron, zone, instant(after)).unwrap();
        assert_eq!(slot, instant(expected), "{zone} {cron:?} after {after}");
    }
}

#[test]
fn bad_input_names_its_part() {
    for cron in ["0 0 * *", "0 0 0 * * *", "@daily", "61 * * * *"] {
        let err = next_slot(cron, "UTC", instant("2026-12-01T00:00:00Z")).unwrap_err();
        assert!(matches!(err, RoutineError::Cron(..)), "{cron:?}: {err}");
    }
    let err = next_slot("0 0 * * *", "Mars/Olympus", instant("2026-12-01T00:00:00Z")).unwrap_err();
    assert!(matches!(err, RoutineError::Zone(..)), "{err}");
}

#[test]
fn process_zone_does_not_move_a_slot() {
    let target = "routine::fixed_cases";
    for tz in ["UTC", "Asia/Seoul"] {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", target])
            .env("TZ", tz)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "TZ={tz}: {stdout}");
        assert!(
            stdout.contains(&format!("test {target} ... ok")),
            "TZ={tz}: {stdout}"
        );
        assert!(stdout.contains("1 passed"), "TZ={tz}: {stdout}");
    }
}
