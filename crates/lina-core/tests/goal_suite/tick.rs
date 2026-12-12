use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use std::time::{Duration, SystemTime};

use crate::common::*;
use chrono::{DateTime, TimeDelta, Utc};
use lina_core::scheduler::cron::{self, RoutineError};
use lina_core::scheduler::tick::tick;
use lina_core::scheduler::{RoutineChange, RoutineId};

const PROMPT: &str = "Write down what changed.";

fn instant(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text).unwrap().to_utc()
}
async fn set(s: &Store, name: &str, change: RoutineChange<'_>, now: DateTime<Utc>) -> RoutineId {
    cron::set(s, &alpha(), name, change, now)
        .await
        .unwrap()
        .unwrap()
}
fn new(cron: &'static str, zone: &'static str) -> RoutineChange<'static> {
    RoutineChange {
        cron: Some(cron),
        zone: Some(zone),
        prompt: Some(PROMPT),
        on: None,
    }
}
async fn fires(s: &Store) -> BTreeMap<Uuid, Vec<(DateTime<Utc>, i32)>> {
    let mut out: BTreeMap<Uuid, Vec<_>> = BTreeMap::new();
    let sql = "SELECT routine_id, slot, missed FROM public.fires ORDER BY slot";
    for r in query(s, sql, &[]).await {
        out.entry(r.get(0))
            .or_default()
            .push((r.get::<_, SystemTime>(1).into(), r.get(2)));
    }
    out
}
async fn routine_events(s: &Store, cursor: i64) -> (Vec<Uuid>, i64) {
    let events = s.events_after(cursor).await.unwrap();
    let next = events.last().map_or(cursor, |e| e.seq);
    let ids = events
        .iter()
        .map(|e| {
            assert_eq!((e.source.as_str(), e.kind.as_str()), ("goals", "routine"));
            e.id.parse().unwrap()
        })
        .collect();
    (ids, next)
}
async fn race(s: &Store, now: DateTime<Utc>) -> usize {
    let (a, b) = tokio::join!(tick(s, now), tick(s, now));
    a.len() + b.len()
}
async fn due_routine(name: &str, prompt: &str) -> (Database, Store, Uuid) {
    let (db, s) = store(name).await;
    let set_at = DateTime::<Utc>::from(SystemTime::now()) - TimeDelta::days(3 * 366);
    let ch = RoutineChange {
        prompt: Some(prompt),
        ..new("0 0 1 1 *", "UTC")
    };
    let r = set(&s, "yearly", ch, set_at).await;
    let csql = "SELECT conversation_id FROM public.routines WHERE routine_id = $1";
    let c = q1(&s, csql, &[&r.0]).await;
    (db, s, c)
}
async fn turns(s: &Store, conv: Uuid) -> Vec<(Uuid, String)> {
    let sql = "SELECT turn_id, state FROM talk.turns WHERE conversation_id = $1 ORDER BY seq";
    srows2(s, "alpha", sql, &[&conv]).await
}
async fn fire_rows(s: &Store) -> Vec<(Uuid, i32)> {
    rows2(s, "SELECT turn_id, missed FROM public.fires", &[]).await
}
async fn wait_fire_complete(s: &Store, conv: Uuid) {
    let done = async || turns(s, conv).await.iter().any(|(_, st)| st == "complete");
    until("the fire's turn is complete", done).await;
}

#[tokio::test]
async fn racing_ticks_fire_each_slot_once_across_a_fold_and_catch_up_once() {
    let db = crate::support::database(&format!("tick_fold_{}", std::process::id()));
    db.lina_core(&["agent", "set", "alpha", "--model", "test-model"]);
    let s = Store::connect(&db.app_dsn(), 4).await.unwrap();
    let set_at = instant("2026-11-01T03:00:00Z");
    let night = set(&s, "night", new("30 1 * * *", "America/New_York"), set_at).await;
    let hourly = set(&s, "hourly", new("0 * * * *", "America/New_York"), set_at).await;
    let seoul = set(&s, "seoul", new("0 14 * * *", "Asia/Seoul"), set_at).await;
    let cursor = s.last_event().await.unwrap();

    let mut turns_count = 0;
    let mut now = set_at;
    while now <= instant("2026-11-01T09:00:00Z") {
        turns_count += race(&s, now).await;
        now += TimeDelta::minutes(30);
    }
    let slots = |xs: &[(&str, i32)]| xs.iter().map(|(t, m)| (instant(t), *m)).collect::<Vec<_>>();
    let hs = slots(&[
        ("2026-11-01T04:00:00Z", 0),
        ("2026-11-01T05:00:00Z", 0),
        ("2026-11-01T06:00:00Z", 0),
        ("2026-11-01T07:00:00Z", 0),
        ("2026-11-01T08:00:00Z", 0),
        ("2026-11-01T09:00:00Z", 0),
    ]);
    let mut expected = BTreeMap::from([
        (night.0, slots(&[("2026-11-01T05:30:00Z", 0)])),
        (hourly.0, hs),
        (seoul.0, slots(&[("2026-11-01T05:00:00Z", 0)])),
    ]);
    assert_eq!(fires(&s).await, expected);

    turns_count += race(&s, instant("2026-11-04T09:10:00Z")).await;
    for (r, slot, missed) in [
        (night, "2026-11-04T06:30:00Z", 2),
        (hourly, "2026-11-04T09:00:00Z", 71),
        (seoul, "2026-11-04T05:00:00Z", 2),
    ] {
        expected
            .get_mut(&r.0)
            .unwrap()
            .push((instant(slot), missed));
    }
    let fired = fires(&s).await;
    assert_eq!(fired, expected);
    assert_eq!(race(&s, instant("2026-11-04T09:10:00Z")).await, 0);

    let nd_sql = "SELECT routine_id, next_due FROM public.routines WHERE job IS NULL";
    let nd_rows = rows2::<Uuid, SystemTime>(&s, nd_sql, &[]).await;
    let next_due: BTreeMap<Uuid, DateTime<Utc>> =
        nd_rows.into_iter().map(|(id, t)| (id, t.into())).collect();
    let exp_due = BTreeMap::from([
        (night.0, instant("2026-11-05T06:30:00Z")),
        (hourly.0, instant("2026-11-04T10:00:00Z")),
        (seoul.0, instant("2026-11-05T05:00:00Z")),
    ]);
    assert_eq!(next_due, exp_due);

    let count: usize = fired.values().map(Vec::len).sum();
    assert_eq!(turns_count, count);
    let sql = "SELECT count(*) FROM public.fires f JOIN public.routines s USING (routine_id) JOIN talk.turns t ON t.turn_id = f.turn_id WHERE t.conversation_id = s.conversation_id AND t.state = 'queued'";
    assert_eq!(
        sq1::<i64>(&s, "alpha", sql, &[]).await,
        i64::try_from(count).unwrap()
    );
    let (mut events, _) = routine_events(&s, cursor).await;
    events.sort();
    let mut fired_ids: Vec<Uuid> = fired
        .iter()
        .flat_map(|(r, sl)| sl.iter().map(|_| *r))
        .collect();
    fired_ids.sort();
    assert_eq!(events, fired_ids);
}

#[test]
fn process_zone_does_not_move_a_fire() {
    let test = "tick::racing_ticks_fire_each_slot_once_across_a_fold_and_catch_up_once";
    for tz in ["UTC", "Asia/Seoul"] {
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .args(["--exact", test])
            .env("TZ", tz)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let ok = out.status.success()
            && stdout.contains(&format!("test {test} ... ok"))
            && stdout.contains("1 passed");
        assert!(ok, "TZ={tz}: {stdout}");
    }
}

#[tokio::test]
async fn a_routine_created_off_never_fires_and_a_pause_is_one_change() {
    let (db, s) = store("tick_pause").await;
    let args = [
        "routine",
        "set",
        "alpha",
        "nightly",
        "--cron",
        "0 * * * *",
        "--zone",
        "UTC",
        "--prompt",
        PROMPT,
        "--state",
        "off",
    ];
    db.lina_core(&args);
    let st_sql = "SELECT state FROM public.routines WHERE name = 'nightly' AND job IS NULL";
    let state = async || q1::<String>(&s, st_sql, &[]).await;
    assert_eq!(state().await, "off");
    let far = instant("2100-01-01T00:00:00Z");
    assert_eq!(tick(&s, far).await.len(), 0);
    assert!(fires(&s).await.is_empty());

    let cursor = s.last_event().await.unwrap();
    let resumed_at = instant("2030-01-01T00:00:00Z");
    let on = RoutineChange {
        on: Some(true),
        ..Default::default()
    };
    let nightly = set(&s, "nightly", on, resumed_at).await;
    let (events, cursor) = routine_events(&s, cursor).await;
    assert_eq!((events, state().await), (vec![nightly.0], "on".into()));

    let day_after = resumed_at + TimeDelta::days(1);
    assert_eq!(tick(&s, day_after).await.len(), 1);
    let fired = BTreeMap::from([(nightly.0, vec![(day_after, 23)])]);
    assert_eq!(fires(&s).await, fired);
    let (_, cursor) = routine_events(&s, cursor).await;

    let off = RoutineChange {
        on: Some(false),
        ..Default::default()
    };
    set(&s, "nightly", off, day_after).await;
    assert_eq!(routine_events(&s, cursor).await.0, [nightly.0]);
    assert_eq!(tick(&s, far).await.len(), 0);
    assert_eq!(fires(&s).await, fired);
}

#[tokio::test]
async fn a_refused_set_leaves_no_conversation() {
    let (_db, s) = store("tick_refused").await;
    let at = instant("2030-01-01T00:00:00Z");
    let refused = cron::set(&s, &alpha(), "nightly", new("0 0 * *", "UTC"), at)
        .await
        .unwrap();
    assert!(
        matches!(refused, Err(RoutineError::Cron(..))),
        "{refused:?}"
    );
    assert_eq!(
        sq1::<i64>(&s, "alpha", "SELECT count(*) FROM talk.conversations", &[]).await,
        0
    );
}

#[tokio::test]
async fn a_due_routine_runs_as_one_turn_in_its_conversation() {
    let (db, s, conv) = due_routine("tick_turn", PROMPT).await;
    let m = Magpie::start(vec![text("Nothing changed.")]);
    let _core = Core::start(&db, &m);
    wait_fire_complete(&s, conv).await;

    let fires = fire_rows(&s).await;
    let [(turn, missed)] = fires[..] else {
        panic!("{fires:?} is not one fire")
    };
    assert!(missed >= 1, "missed {missed}");
    assert_eq!(turns(&s, conv).await, [(turn, "complete".into())]);
    let msql = "SELECT turn_id, role, speaker, content FROM talk.messages JOIN talk.turns USING (turn_id) WHERE turns.conversation_id = $1 ORDER BY message_id";
    let msgs: Vec<(Uuid, String, Option<String>, String)> = squery(&s, "alpha", msql, &[&conv])
        .await
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
    let [(ut, user, spk, prompt), (rt, asst, _, reply)] = &msgs[..] else {
        panic!("{msgs:?} is not two messages")
    };
    assert_eq!((*ut, *rt), (turn, turn));
    assert_eq!((user.as_str(), spk.as_deref()), ("user", Some("gateway")));
    assert!(
        prompt.starts_with("[LINA routine] ") && prompt.ends_with(PROMPT),
        "{prompt:?}"
    );
    assert_eq!(
        (asst.as_str(), reply.as_str()),
        ("assistant", "Nothing changed.")
    );
    assert_eq!(m.requests().len(), 1);
}

#[tokio::test]
async fn a_due_routine_runs_on_the_engine_with_serve_engine() {
    let answer = json!({"type": "message", "id": "e1", "message": {"role": "assistant", "timestamp": 1, "content": [{"type": "text", "text": "Nothing changed."}]}});
    let frames = json!([{"type": "line", "line": answer.to_string()}, {"type": "settled", "says": 1, "outcome": "completed"}]);
    let (db, s, conv) = due_routine("tick_engine", &format!("send:{frames}")).await;
    let dir = temp_dir("tick-engine");
    let engine = stand_in_engine(&dir);
    let m = Magpie::start(Vec::new());
    let _core = Core::start_with_args(&db, &m, &["--engine", engine.to_str().unwrap()]);
    wait_fire_complete(&s, conv).await;

    let [(turn, _)] = fire_rows(&s).await[..] else {
        panic!("not one fire")
    };
    let sql = "SELECT content FROM talk.messages WHERE turn_id = $1 AND role = 'assistant'";
    assert_eq!(
        scol1::<String>(&s, "alpha", sql, &[&turn]).await,
        ["Nothing changed."]
    );
    assert!(m.requests().is_empty(), "the core's own loop ran it");
    let sent = fs::read_to_string(dir.join("record.sent")).unwrap();
    assert!(
        sent.lines().any(|l| l.contains(r#""type":"say""#)),
        "{sent}"
    );
}

#[tokio::test]
async fn a_fire_cut_off_by_a_restart_is_not_fired_again() {
    let (db, s, conv) = due_routine("tick_restart", PROMPT).await;
    let m = Magpie::start(vec![Reply::Hold(vec!["Half of ".into()]), text("Here.")]);
    let core = Core::start(&db, &m);
    until("magpie has the fire's request", async || {
        !m.requests().is_empty()
    })
    .await;
    drop(core);

    let core = Core::start(&db, &m);
    talk(&core, "Hello.").await;
    assert_eq!(fire_rows(&s).await.len(), 1);
    let states: Vec<_> = turns(&s, conv)
        .await
        .into_iter()
        .map(|(_, st)| st)
        .collect();
    assert_eq!(states, ["interrupted", "complete"]);
    let sql = "SELECT state FROM public.routines WHERE job IS NULL";
    assert_eq!(q1::<String>(&s, sql, &[]).await, "on");
}

#[tokio::test]
async fn a_fire_that_completed_is_not_replayed_by_the_next_core() {
    let (db, s, conv) = due_routine("tick_completed", PROMPT).await;
    let m = Magpie::start(vec![text("Nothing changed.")]);
    let core = Core::start(&db, &m);
    wait_fire_complete(&s, conv).await;
    drop(core);

    let _core = Core::start(&db, &m);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let sql = "SELECT count(*) FROM talk.messages JOIN talk.turns USING (turn_id) WHERE turns.conversation_id = $1 AND role = 'assistant' AND content = 'Nothing changed.'";
    assert_eq!(sq1::<i64>(&s, "alpha", sql, &[&conv]).await, 1);
    assert_eq!(fire_rows(&s).await.len(), 1);
    assert_eq!(turns(&s, conv).await.len(), 1);
    assert_eq!(m.requests().len(), 1);
}

#[tokio::test]
async fn a_routine_set_in_a_conversation_fires_there_at_its_due_time() {
    let (db, s) = store("tick_from_talk").await;
    let set_args =
        json!({"name": "morning", "cron": "0 8 * * *", "zone": "Asia/Seoul", "prompt": PROMPT});
    let r = [
        call_id("call_set", "routine_set", set_args),
        text("Every morning at 8."),
    ];
    let m = Magpie::start(r.into());
    let core = Core::start(&db, &m);
    let frames = talk(&core, "Write down what changed, every morning at 8.").await;
    assert!(
        frames.iter().any(|(e, _)| e == "tool.completed"),
        "{frames:?}"
    );
    drop(core);

    let sql = "SELECT t.conversation_id, s.routine_id, s.next_due FROM talk.turns t, public.routines s WHERE s.name = 'morning' AND s.cron = '0 8 * * *' AND s.zone = 'Asia/Seoul' AND s.prompt = $1 AND s.state = 'on'";
    let r = &squery(&s, "alpha", sql, &[&PROMPT]).await[0];
    let (talk_conv, routine, next_due) = (
        r.get::<_, Uuid>(0),
        r.get::<_, Uuid>(1),
        DateTime::<Utc>::from(r.get::<_, SystemTime>(2)),
    );
    assert!(tick(&s, next_due - TimeDelta::minutes(1)).await.is_empty());
    let fired = tick(&s, next_due).await;
    let [turn] = &fired[..] else {
        panic!("{} turns fired", fired.len())
    };
    assert_eq!(turn.conversation, talk_conv);
    assert_eq!(
        fires(&s).await,
        BTreeMap::from([(routine, vec![(next_due, 0)])])
    );
    assert_eq!(
        turns(&s, talk_conv).await.last().unwrap(),
        &(turn.id, "queued".into())
    );
}
