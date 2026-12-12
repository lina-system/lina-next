use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use lina_core::goals::{
    self, Answer, Answered, Check, Claim, Claimed, End, EndedBy, GoalId, NewTask, NewTodo,
    OpenedBy, Reading, RunId, Source, TaskId, TaskKind, Verdict,
};
use lina_core::nodes::{self, Gpu, MachineId, Os};
use lina_core::store::{AgentId, CoreLock, Store, StoreError};
use serde_json::{Value, json};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use crate::support::Database;
use crate::{
    close_todo, db_init, facts, new_task, new_todo, open_goal, open_todo, plan, queue,
    revise_settings, set_agents, store,
};

const LEASE: Duration = Duration::from_secs(600);
const HOLD: Duration = Duration::from_secs(1800);
const HELD: &str = "judgement to-dos are at the ceiling";
const END: End<'static> = End {
    cause: "exit",
    exit_code: Some(0),
    result: Some("done"),
    head: None,
};

struct Rec {
    db: Database,
    s: Store,
    agent: AgentId,
}
impl Rec {
    async fn new(name: &str, pool: usize) -> Self {
        let db = db_init(name, &["alpha"]);
        Self {
            s: store(&db, pool).await,
            db,
            agent: AgentId::new("alpha"),
        }
    }
    async fn goal(&self, t: &str) -> GoalId {
        open_goal(&self.s, "alpha", t, None).await
    }
    async fn m(&self, n: &str) -> MachineId {
        sh! { &self.s, |tx| Ok(nodes::machine_invite(tx, n, &self.agent, n, LEASE).await?.unwrap()) }
    }
    async fn add(&self, g: GoalId, ts: &[NewTask]) -> Vec<TaskId> {
        plan(&self.s, g, ts).await
    }
    async fn t(&self, g: GoalId, n: &str) -> TaskId {
        self.add(g, &[new_task(n, &[])]).await[0]
    }
    async fn q(&self, t: TaskId, tl: Option<&str>) -> Option<RunId> {
        queue(&self.s, t, tl).await
    }
    async fn q0(&self, t: TaskId) -> RunId {
        self.q(t, None).await.unwrap()
    }
    async fn q1(&self, g: GoalId, t: &str) -> (TaskId, RunId) {
        let x = self.t(g, t).await;
        (x, self.q0(x).await)
    }
    async fn c_opt(&self, m: MachineId, t: &str, gpus: &[u32], l: Duration) -> Option<Claimed> {
        sh! { &self.s, |tx| goals::run_claim(tx, m, &[t.to_owned()], gpus, l).await }
    }
    async fn claim(&self, m: MachineId, t: &str, l: Duration) -> Claimed {
        self.c_opt(m, t, &[], l).await.expect("run")
    }
    async fn c(&self, m: MachineId, t: &str) -> Claimed {
        self.claim(m, t, LEASE).await
    }
    async fn end_q(&self, t: TaskId, m: MachineId) -> RunId {
        let (r, c) = (self.q0(t).await, self.c(m, "codex").await);
        ok! { self.end(r, c.claim).await };
        r
    }
    async fn see(&self, n: &str, os: Os, t: &str, gpus: Vec<Gpu>) -> MachineId {
        let (m, f) = (self.m(n).await, facts(os, gpus, 1, 32, 128_000));
        sh! { &self.s, |tx| nodes::machine_seen(tx, m, &[t.to_owned()], &f).await };
        m
    }
    async fn gpu(&self, n: &str, t: &str, idx: u32) -> MachineId {
        self.see(
            n,
            Os::Linux,
            t,
            vec![Gpu {
                index: idx,
                memory: 24_000,
            }],
        )
        .await
    }
    async fn end(&self, r: RunId, c: Claim) -> bool {
        sh! { &self.s, |tx| goals::run_end(tx, r, c, END).await }
    }
    async fn chk(&self, r: RunId, c: Check<'_>) -> bool {
        sh! { &self.s, |tx| goals::run_check(tx, r, c).await }
    }
    async fn verd(&self, r: RunId, v: Verdict, w: &str) -> bool {
        sh! { &self.s, |tx| goals::run_verdict(tx, r, &self.agent, v, w).await }
    }
    async fn lost(&self, r: RunId) -> bool {
        sh! { &self.s, |tx| goals::run_lost(tx, r).await }
    }
    async fn take(&self, m: MachineId, t: &str) -> Option<Claimed> {
        sh! { &self.s, |tx| goals::run_take(tx, m, &[t.into()], &[], HOLD, LEASE).await }
    }
    async fn stand(&self, g: GoalId) -> (goals::Stand, SystemTime) {
        sh! { &self.s, |tx| Ok((goals::stand(tx, g).await?.unwrap(), tx.query_one("SELECT changed_at FROM goals.goals WHERE goal_id = $1", &[&g.0]).await?.get(0))) }
    }
    async fn st(&self, g: GoalId, rd: Reading, det: &[&str]) {
        let (s, _) = self.stand(g).await;
        eq! { (s.reading, s.detail), (rd, strs(det)) };
    }
    async fn item(&self, id: Uuid, h: Duration) -> Value {
        serde_json::to_value(sh! { &self.s, |tx| goals::item(tx, id, h).await }).unwrap()
    }
    async fn one(&self, sql: &str, id: Uuid) -> String {
        q1! { &self.s, sql, id }
    }
    async fn rst(&self, r: RunId) -> String {
        self.one("SELECT state FROM goals.runs WHERE run_id = $1", r.0)
            .await
    }
    async fn tst(&self, t: TaskId) -> String {
        self.one("SELECT state FROM goals.tasks WHERE task_id = $1", t.0)
            .await
    }
    async fn age(&self, run: RunId, ran: &str, silent: &str) {
        ex! { &self.s, &format!("UPDATE goals.runs SET lease_until = now() - interval '{silent}', state_at = now() - interval '{silent}' - interval '{ran}' WHERE run_id = $1"), run.0 };
    }
    async fn evs(&self, cur: i64) -> (Vec<(String, String, String)>, i64) {
        let evs = self.s.events_after(cur).await.unwrap();
        let next = evs.last().map_or(cur, |e| e.seq);
        (
            evs.into_iter().map(|e| (e.source, e.kind, e.id)).collect(),
            next,
        )
    }
}

fn strs(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| (*s).to_owned()).collect()
}
fn ev(k: &str, id: Uuid) -> (String, String, String) {
    ("goals".into(), k.into(), id.to_string())
}

struct Walk<'a> {
    r: &'a Rec,
    goal: GoalId,
    cur: i64,
    since: SystemTime,
}
impl Walk<'_> {
    async fn step(&mut self, exp: Vec<(String, String, String)>, rd: Reading, det: &[&str]) {
        let (got, next) = self.r.evs(self.cur).await;
        eq! { got, exp };
        self.cur = next;
        let (st, ch) = self.r.stand(self.goal).await;
        eq! { (st.reading, st.detail, st.since), (rd, strs(det), ch) };
        ok! { st.since >= self.since, "since went back" };
        self.since = st.since;
    }
    async fn w(&mut self, ps: &[(&str, Uuid)], rd: Reading, det: &[&str]) {
        self.step(ps.iter().map(|(k, id)| ev(k, *id)).collect(), rd, det)
            .await;
    }
}
macro_rules! w {
    ($w:expr, $p:expr, $r:expr, $d:expr) => {
        $w.w($p, $r, $d).await
    };
    ($w:expr, $k:expr, $i:expr, $r:expr, $d:expr) => {
        $w.w(&[($k, $i)], $r, $d).await
    };
}

#[tokio::test]
async fn every_change_appends_its_events_and_the_reading_follows_the_rows() {
    use Reading::*;
    let r = Rec::new("work_one_event", 2).await;
    let start = r.s.last_event().await.unwrap();
    let m = r.m("box").await;
    let (evs, cur) = r.evs(start).await;
    eq! { evs, [ev("machine", m.0)] };
    let goal = r.goal("ship it").await;
    let mut w = Walk {
        r: &r,
        goal,
        cur,
        since: SystemTime::UNIX_EPOCH,
    };
    w! { w, "goal", goal.0, Running, &["plan"] };
    let ts = r
        .add(goal, &[new_task("one", &[]), new_task("two", &[1])])
        .await;
    let (one, two) = (ts[0], ts[1]);
    w! { w, &[("task", one.0), ("task", two.0)], Waiting, &["to start: one"] };
    let run = r.q0(one).await;
    w! { w, "run", run.0, Waiting, &["queued: one"] };
    let cl = r.c(m, "codex").await;
    eq! { (cl.run, cl.task), (run, one) };
    w! { w, "run", run.0, Waiting, &["run on box: one"] };

    ex! { &r.s, "INSERT INTO public.events (source, kind, id) VALUES ('talk', 'message', 'alpha')" };
    ok! { r.end(run, cl.claim).await };
    w.step(
        vec![
            ("talk".into(), "message".into(), "alpha".into()),
            ev("run", run.0),
        ],
        Waiting,
        &["checks: one"],
    )
    .await;
    ok! { r.chk(run, Check::Unverified("tests are flaky")).await };
    w! { w, "run", run.0, Running, &["verify: one"] };
    for rd in [Running, Running, Stuck] {
        ok! { sh! { &r.s, |tx| goals::goal_wake(tx, goal).await } };
        w! { w, "goal", goal.0, rd, &["verify: one"] };
    }
    ok! { r.verd(run, Verdict::Accepted, "fine").await };
    w! { w, &[("run", run.0), ("task", one.0)], Waiting, &["to start: two"] };
    let wakes: (i32, i32) = sh! { &r.s, |tx| { let r = tx.query_one("SELECT wake_tries, wakes FROM goals.goals WHERE goal_id = $1", &[&goal.0]).await?; Ok((r.get(0), r.get(1))) } };
    eq! { wakes, (0, 3) };
    let opened = open_todo(&r.s, "alpha", new_todo(Some(goal), None, "pick a name"))
        .await
        .unwrap();
    w! { w, "todo", opened.0, Waiting, &["to start: two", "pick a name"] };
    ok! { close_todo(&r.s, opened, Some("lina"), EndedBy::Person).await };
    w! { w, &[("todo", opened.0), ("goal", goal.0)], Waiting, &["to start: two"] };
    ok! { sh! { &r.s, |tx| goals::goal_stop(tx, goal, "person said stop").await } };
    w! { w, "goal", goal.0, Stopped, &["person said stop"] };
    ok! { sh! { &r.s, |tx| goals::goal_resume(tx, goal).await } };
    w! { w, "goal", goal.0, Waiting, &["to start: two"] };
    ok! { sh! { &r.s, |tx| goals::plan_change(tx, goal, &[], &[(two, "not needed")]).await }.is_empty() };
    w! { w, "task", two.0, Running, &["decide what is next"] };
    ok! { sh! { &r.s, |tx| goals::goal_done(tx, goal, Some("one is done"), &["small tasks".into()], &["flaky tests".into()]).await } };
    w! { w, "goal", goal.0, Done, &[] };
    let (worked, failed, redos): (Option<Vec<String>>, Option<Vec<String>>, Value) = sh! { &r.s, |tx| {
        let r = tx.query_one("SELECT r.worked, r.failed, (SELECT jsonb_agg(jsonb_build_object('task', t.title, 'what', 'task dropped', 'cause', t.state_why)) FROM goals.tasks AS t WHERE t.goal_id = r.goal_id AND t.state = 'dropped') FROM goals.retros AS r WHERE r.goal_id = $1", &[&goal.0]).await?;
        Ok((r.get(0), r.get(1), r.get(2)))
    } };
    eq! { (worked, failed, redos), (Some(vec!["small tasks".into()]), Some(vec!["flaky tests".into()]), json!([{"task": "two", "what": "task dropped", "cause": "not needed"}])) };
}

#[tokio::test(flavor = "multi_thread")]
async fn two_writers_on_one_goal_leave_one_gapless_ordered_event_log() {
    const N: usize = 40;
    let r = Rec::new("work_two_writers", 3).await;
    let (goal, start, done) = (
        r.goal("race").await,
        r.s.last_event().await.unwrap(),
        AtomicBool::new(false),
    );
    let writer = async |repo: &'static str| {
        for i in 0..N {
            let code = NewTask {
                kind: TaskKind::Code {
                    repo: repo.into(),
                    base: None,
                },
                ..new_task(&format!("{repo} {i}"), &[])
            };
            ok! { r.q(r.add(goal, &[code]).await[0], None).await.is_some() };
        }
    };
    let writers = async {
        tokio::join!(writer("repo-a"), writer("repo-b"));
        done.store(true, Ordering::SeqCst);
    };
    let reader = async {
        let (mut seen, mut cur) = (Vec::new(), start);
        while !done.load(Ordering::SeqCst) {
            for e in r.s.events_after(cur).await.unwrap() {
                cur = e.seq;
                seen.push(e.seq);
            }
        }
        (seen, cur)
    };
    let ((), (mut seen, cur)) = tokio::join!(writers, reader);
    seen.extend(r.s.events_after(cur).await.unwrap().iter().map(|e| e.seq));
    let table: Vec<i64> = sh! { &r.s, |tx| Ok(tx.query("SELECT seq FROM public.events WHERE seq > $1 ORDER BY seq", &[&start]).await?.iter().map(|r| r.get(0)).collect()) };
    eq! { (seen, table.len()), (table.clone(), 2 * N * 2) };
    ok! { table.windows(2).all(|p| p[0] < p[1]) };
    let tasks: Vec<(String, Uuid, Option<String>, String)> = sh! { &r.s, |tx| Ok(tx.query("SELECT t.title, t.goal_id, t.repo, g.agent FROM goals.tasks t JOIN goals.goals g USING (goal_id) ORDER BY t.n", &[]).await?.iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3))).collect()) };
    eq! { tasks.len(), 2 * N };
    for (title, gid, repo, agent) in tasks {
        eq! { (gid, agent.as_str(), repo.as_deref()), (goal.0, "alpha", title.split_once(' ').map(|(r, _)| r)) };
    }
}

#[tokio::test]
async fn an_interrupted_hand_off_resumes_without_a_second_run() {
    let r = Rec::new("work_hand_off", 2).await;
    let dsn = r.db.app_dsn();
    let (lock, m, goal) = (
        CoreLock::take(&dsn).await.unwrap(),
        r.m("box").await,
        r.goal("hand off").await,
    );
    let task = r.t(goal, "one").await;
    let runs = "SELECT count(*)::text FROM goals.runs WHERE task_id = $1";
    let cur = r.s.last_event().await.unwrap();
    let failed = r.s.shared(async |tx| {
        ok! { goals::run_queue(tx, task, goals::NewRun { brief: "go", started_by: goals::StartedBy::Plan, tool: None }).await?.is_some() };
        tx.execute("SELECT 1 / 0", &[]).await?;
        Ok(())
    }).await;
    ok! { failed.is_err() && r.one(runs, task.0).await == "0" && r.evs(cur).await.0.is_empty() };
    let run = r.q0(task).await;
    let Rec { db, s, .. } = r;
    drop(s);
    drop(lock);
    let mut lock = CoreLock::take(&dsn).await;
    for _ in 0..50 {
        if !matches!(lock, Err(StoreError::Locked)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        lock = CoreLock::take(&dsn).await;
    }
    let _lock = lock.unwrap();
    let r = Rec {
        s: Store::connect(&dsn, 2).await.unwrap(),
        db,
        agent: AgentId::new("alpha"),
    };
    eq! { (r.q(task, None).await, r.c(m, "codex").await.run), (None, run) };
    eq! { (r.one(runs, task.0).await, r.one("SELECT count(*)::text FROM public.events WHERE source = 'goals' AND id = $1::uuid::text", run.0).await), ("1".into(), "2".into()) };
}

#[tokio::test]
async fn reading_the_record_changes_no_row() {
    let r = Rec::new("work_reads", 2).await;
    let (m, goal) = (r.m("box").await, r.goal("read me").await);
    let ts = r
        .add(goal, &[new_task("one", &[]), new_task("two", &[])])
        .await;
    r.q0(ts[0]).await;
    r.c(m, "codex").await;
    open_todo(&r.s, "alpha", new_todo(None, Some(ts[1]), "which one"))
        .await
        .unwrap();
    let tables = [
        "public.nodes",
        "goals.goals",
        "goals.tasks",
        "goals.runs",
        "goals.artifacts",
        "goals.todos",
        "goals.retros",
        "public.routines",
        "public.fires",
        "public.events",
    ];
    let fp = async || {
        sh! { &r.s, |tx| {
            let mut prints: Vec<String> = Vec::new();
            for t in tables { prints.push(tx.query_one(&format!("SELECT md5(coalesce(string_agg(t::text, '|' ORDER BY t::text), '')) FROM {t} t"), &[]).await?.get(0)); }
            Ok(prints)
        } }
    };
    let before = fp().await;
    for _ in 0..3 {
        eq! { r.stand(goal).await.0.reading, Reading::Waiting };
    }
    eq! { fp().await, before };
}

#[derive(Clone, Copy, Debug)]
enum Case {
    Queued,
    Running,
    Checking,
    Unverified,
    Proven,
    Accepted,
    RejectedByCheck,
    RejectedByVerdict,
    Lost,
    Cancelled,
}

#[tokio::test]
async fn each_run_state_either_holds_its_tasks_one_run_or_frees_it() {
    use Case::*;
    let r = Rec::new("work_run_states", 2).await;
    let m = r.m("box").await;
    #[rustfmt::skip]
    let cases = [(Queued, "queued", false), (Running, "running", false), (Checking, "checking", false), (Unverified, "unverified", false), (Proven, "proven", false), (Accepted, "accepted", false), (RejectedByCheck, "rejected", true), (RejectedByVerdict, "rejected", true), (Lost, "rejected", true), (Cancelled, "cancelled", true)];
    for (case, state, frees) in cases {
        let tool = format!("{case:?}");
        let goal = r.goal(&tool).await;
        let task = r.t(goal, "one").await;
        let run = r.q(task, Some(&tool)).await.unwrap();
        if !matches!(case, Queued | Cancelled) {
            let cl = r
                .claim(
                    m,
                    &tool,
                    if matches!(case, Lost) {
                        Duration::ZERO
                    } else {
                        LEASE
                    },
                )
                .await;
            eq! { cl.run, run, "{case:?}" };
            ok! { match case { Lost => r.lost(run).await, Running => true, _ => r.end(run, cl.claim).await }, "{case:?}" };
        }
        let ok_chk = match case {
            Proven => r.chk(run, Check::Proven).await,
            Unverified | Accepted | RejectedByVerdict => {
                r.chk(run, Check::Unverified("unclear")).await
            }
            RejectedByCheck => r.chk(run, Check::Rejected("tests fail")).await,
            Cancelled => {
                sh! { &r.s, |tx| Ok(goals::goal_stop(tx, goal, "pause").await? && goals::goal_resume(tx, goal).await?) }
            }
            _ => true,
        };
        ok! { ok_chk, "{case:?}" };
        if let Accepted | RejectedByVerdict = case {
            let v = if matches!(case, Accepted) {
                Verdict::Accepted
            } else {
                Verdict::Rejected
            };
            ok! { r.verd(run, v, "seen").await, "{case:?}" };
        }
        eq! { (r.rst(run).await, r.q(task, Some(&tool)).await.is_some()), (state.into(), frees), "{case:?}" };
    }
}

#[tokio::test]
async fn a_result_closes_its_task_only_while_the_condition_holds() {
    let r = Rec::new("work_evaluate", 2).await;
    let (m, goal) = (r.m("box").await, r.goal("evaluate").await);
    let ts = r
        .add(
            goal,
            &["proven", "lost", "dropped", "parked"].map(|t| new_task(t, &[])),
        )
        .await;
    let (proven, lost, dropped, parked) = (ts[0], ts[1], ts[2], ts[3]);

    let run = r.end_q(proven, m).await;
    let cur = r.s.last_event().await.unwrap();
    ok! { r.chk(run, Check::Proven).await };
    eq! { (r.evs(cur).await.0, r.tst(proven).await), (vec![ev("run", run.0), ev("task", proven.0)], "done".into()) };

    let first = r.q0(lost).await;
    let stale = r.claim(m, "codex", Duration::ZERO).await;
    ok! { r.lost(first).await };
    let second = r.q0(lost).await;
    r.c(m, "codex").await;
    let cur = r.s.last_event().await.unwrap();
    for run in [first, second] {
        ok! { !r.end(run, stale.claim).await };
    }
    ok! { r.evs(cur).await.0.is_empty() };
    eq! { (r.rst(first).await, r.rst(second).await), ("rejected".into(), "running".into()) };

    let run = r.end_q(dropped, m).await;
    ok! { r.chk(run, Check::Unverified("unclear")).await };
    sh! { &r.s, |tx| goals::plan_change(tx, goal, &[], &[(dropped, "not needed")]).await };
    let cur = r.s.last_event().await.unwrap();
    r.verd(run, Verdict::Accepted, "late").await;
    eq! { (r.evs(cur).await.0, r.tst(dropped).await), (vec![ev("run", run.0)], "dropped".into()) };

    let other = r.goal("other").await;
    let opened = open_todo(
        &r.s,
        "alpha",
        new_todo(Some(other), Some(parked), "which colour"),
    )
    .await
    .unwrap();
    r.st(
        goal,
        Reading::Waiting,
        &["run on box: lost", "which colour"],
    )
    .await;
    close_todo(&r.s, opened, Some("red"), EndedBy::Person).await;
    r.st(
        goal,
        Reading::Waiting,
        &["run on box: lost", "to start: parked"],
    )
    .await;
}

#[tokio::test]
async fn a_to_do_of_the_person_stays_open_until_its_agent_or_the_person_ends_it() {
    let r = Rec::new("work_person_todos", 2).await;
    set_agents(&r.db, &["beta"]);
    let open = |k: &'static str, what: &'static str, key: Option<&'static str>| {
        open_todo(
            &r.s,
            k,
            NewTodo {
                once_key: key,
                ..new_todo(None, None, what)
            },
        )
    };
    let tables: (bool, bool) = sh! { &r.s, |tx| { let r = tx.query_one("SELECT to_regclass('goals.todos') IS NOT NULL, to_regclass('work.waits') IS NULL", &[]).await?; Ok((r.get(0), r.get(1))) } };
    eq! { tables, (true, true) };
    let (by_beta, by_alpha) = (
        open("beta", "call the bank", Some("bank")).await.unwrap(),
        open("alpha", "buy milk", None).await.unwrap(),
    );
    eq! { open("beta", "call the bank again", Some("bank")).await, None };
    let open_todos = async || -> Vec<(Uuid, String, String, Option<Uuid>)> {
        sh! { &r.s, |tx| Ok(tx.query("SELECT todo_id, keeper, what, goal_id FROM goals.todos WHERE state = 'open' ORDER BY keeper, created_at", &[]).await?.iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3))).collect()) }
    };
    eq! { open_todos().await, [(by_alpha.0, "alpha".into(), "buy milk".into(), None), (by_beta.0, "beta".into(), "call the bank".into(), None)] };
    ok! { close_todo(&r.s, by_alpha, Some("done"), EndedBy::Agent(Source::Evidence)).await };
    eq! { sh! { &r.s, |tx| goals::todo_answer(tx, by_beta, Answer::Text("done")).await }, Answered::Ended(vec![by_beta]) };
    let ended: Vec<String> = sh! { &r.s, |tx| Ok(tx.query("SELECT ended_by FROM goals.todos WHERE todo_id = ANY ($1) ORDER BY keeper", &[&vec![by_alpha.0, by_beta.0]]).await?.iter().map(|r| r.get(0)).collect()) };
    eq! { ended, ["agent", "person"] };
    ok! { open_todos().await.is_empty() };
}

#[tokio::test]
async fn the_store_refuses_a_state_outside_the_table() {
    let r = Rec::new("work_bad_state", 2).await;
    let (task, run) = r.q1(r.goal("guarded").await, "one").await;
    let goal = GoalId(q1! { &r.s, "SELECT goal_id FROM goals.tasks WHERE task_id = $1", task.0 });
    let todo = open_todo(&r.s, "alpha", new_todo(Some(goal), None, "ok?"))
        .await
        .unwrap();
    for (table, col, id) in [
        ("goals", "goal_id", goal.0),
        ("tasks", "task_id", task.0),
        ("runs", "run_id", run.0),
        ("todos", "todo_id", todo.0),
    ] {
        let sql = format!("UPDATE goals.{table} SET state = 'paused' WHERE {col} = $1");
        match r
            .s
            .shared(async |tx| tx.execute(&sql, &[&id]).await.map_err(Into::into))
            .await
        {
            Err(StoreError::Postgres(e)) => {
                eq! { e.code(), Some(&SqlState::CHECK_VIOLATION), "{table}" }
            }
            other => panic!("goals.{table} took paused: {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_silent_machine_s_run_is_held_until_its_hold_is_over() {
    let r = Rec::new("work_hold", 2).await;
    let (first, second, goal) = (r.m("box").await, r.m("spare").await, r.goal("hold").await);
    let ts = r
        .add(goal, &[new_task("one", &[]), new_task("two", &[])])
        .await;
    let (run, cl) = (r.q0(ts[0]).await, r.c(first, "codex").await);
    r.age(run, "1 minute", "20 minutes").await;
    eq! { r.take(second, "codex").await, None };
    r.age(run, "5 hours", "40 minutes").await;
    eq! { r.take(second, "codex").await, None, "hold grew with runtime" };
    ok! { r.end(run, cl.claim).await };

    let (run, cl) = (r.q0(ts[1]).await, r.c(first, "codex").await);
    r.age(run, "30 hours", "13 hours").await;
    let taken = r.take(second, "codex").await.expect("hold is over");
    ne! { taken.run, run };
    eq! { r.one("SELECT state || ' ' || cause FROM goals.runs WHERE run_id = $1", run.0).await, "rejected lost" };
    eq! { r.one("SELECT state || ' ' || node_id FROM goals.runs WHERE run_id = $1", taken.run.0).await, format!("running {}", second.0) };
    ok! { !r.end(run, cl.claim).await };
}

#[tokio::test]
async fn a_silent_run_is_taken_only_by_a_machine_that_has_the_task_s_needs() {
    let r = Rec::new("work_take_needs", 2).await;
    let first = r.see("mac", Os::Macos, "codex", vec![]).await;
    let linux = r.see("box", Os::Linux, "codex", vec![]).await;
    let second = r.see("spare-mac", Os::Macos, "codex", vec![]).await;
    let goal = r.goal("needs").await;
    let mut on_mac = new_task("one", &[]);
    on_mac.needs = goals::TaskNeeds::own(goals::Needs {
        os: Some(Os::Macos),
        ..Default::default()
    });
    let task = r.add(goal, &[on_mac]).await[0];
    let (run, cl) = (r.q0(task).await, r.c(first, "codex").await);
    r.age(run, "1 minute", "40 minutes").await;
    eq! { (r.take(linux, "codex").await, r.rst(run).await), (None, "running".into()) };
    ok! { sh! { &r.s, |tx| goals::run_renew(tx, run, cl.claim, Duration::ZERO).await } };
    r.age(run, "1 minute", "40 minutes").await;
    let taken = r.take(second, "codex").await.expect("machine with needs");
    eq! { (taken.task, r.rst(run).await), (task, "rejected".into()) };
    ne! { taken.run, run };
}

#[tokio::test]
async fn the_person_cancels_only_a_silent_run_and_its_next_attempt_is_queued() {
    let r = Rec::new("work_cancel_silent", 2).await;
    let (task, run) = r.q1(r.goal("cancel").await, "one").await;
    let m = r.see("box", Os::Linux, "codex", vec![]).await;
    let cl = r.claim(m, "codex", Duration::ZERO).await;
    let ss = async |h: Duration| r.item(task.0, h).await["task"]["runs"][0]["silent_since"].clone();
    let cancel = async |h: Duration| sh! { &r.s, |tx| goals::run_cancel_silent(tx, run, h).await };
    eq! { (ss(HOLD).await, cancel(HOLD).await, r.rst(run).await), (Value::Null, false, "running".into()) };
    let seen = r.one("SELECT floor(extract(epoch FROM seen_at))::bigint::text FROM public.nodes WHERE node_id = $1", m.0).await;
    eq! { ss(Duration::ZERO).await.to_string(), seen };
    ok! { cancel(Duration::ZERO).await };
    eq! { r.one("SELECT state || ' ' || cause FROM goals.runs WHERE run_id = $1", run.0).await, "cancelled lost" };
    eq! { r.one("SELECT state || ' ' || started_by FROM goals.runs WHERE task_id = $1 AND attempt = 2", task.0).await, "queued rule" };
    ok! { !r.end(run, cl.claim).await };
}

#[tokio::test]
async fn a_new_goal_stays_not_started_while_judgement_to_dos_are_at_the_ceiling() {
    use Reading::*;
    let r = Rec::new("work_ceiling", 2).await;
    revise_settings(&r.s, &json!({"todos": {"ceiling": 2}})).await;
    let early = r.goal("early").await;
    ok! { sh! { &r.s, |tx| goals::goal_wake(tx, early).await } };
    r.st(early, Running, &["plan"]).await;
    let j = |what: &'static str, held: bool| NewTodo {
        why: "The work waits on it.",
        judgement: true,
        held,
        opened_by: OpenedBy::Agent,
        ..new_todo(None, None, what)
    };
    let shown = open_todo(&r.s, "alpha", j("Which wood?", false))
        .await
        .unwrap();
    let below = r.goal("below").await;
    r.st(below, Running, &["plan"]).await;
    let held = open_todo(&r.s, "alpha", j("Which finish?", true))
        .await
        .unwrap();
    r.st(early, Running, &["plan"]).await;
    let late = r.goal("late").await;
    r.st(late, NotStarted, &[HELD]).await;
    let item = r.item(late.0, LEASE).await;
    eq! { (&item["state"], &item["detail"]), (&json!("not_started"), &json!([HELD])) };
    let busy = r.goal("busy").await;
    r.t(busy, "sand").await;
    r.st(busy, Waiting, &["to start: sand"]).await;
    close_todo(&r.s, shown, Some("oak"), EndedBy::Person).await;
    r.st(late, Running, &["plan"]).await;
    close_todo(&r.s, held, Some("oil"), EndedBy::Person).await;
    revise_settings(&r.s, &json!({"todos": {"ceiling": 1}})).await;
    open_todo(&r.s, "alpha", new_todo(None, None, "Buy the stain"))
        .await
        .unwrap();
    let plain = r.goal("plain").await;
    r.st(plain, Running, &["plan"]).await;
}

#[tokio::test]
async fn a_waiting_run_clears_machine_gpu_and_chosen_tool_for_failover() {
    let r = Rec::new("work_run_waits_reset", 2).await;
    let (one, two, goal) = (
        r.gpu("one", "claude", 0).await,
        r.gpu("two", "codex", 1).await,
        r.goal("failover").await,
    );
    let mut untyped = new_task("untyped", &[]);
    untyped.needs = goals::TaskNeeds::own(goals::Needs {
        gpu_memory: Some(16_000),
        ..Default::default()
    });
    let mut pinned = new_task("explicit", &[]);
    pinned.tool = Some("claude".into());
    let ts = r.add(goal, &[untyped, pinned]).await;

    let run = r.q0(ts[0]).await;
    let cl = r
        .c_opt(one, "claude", &[0], LEASE)
        .await
        .expect("one claims untyped");
    eq! { (cl.run, cl.tool.as_deref(), cl.gpu), (run, Some("claude"), Some(0)) };
    // The wait ends far ahead, so the first claim cannot pass it; the test then moves its end into the past.
    let until = SystemTime::now() + Duration::from_secs(3600);
    ok! { sh! { &r.s, |tx| goals::run_waits(tx, run, cl.claim, until, "usage limit").await } };
    let item = r.item(ts[0].0, LEASE).await;
    let row = r.one("SELECT coalesce(tool, '<null>') || ' ' || coalesce(node_id::text, '<null>') || ' ' || coalesce(gpu::text, '<null>') FROM goals.runs WHERE run_id = $1", run.0).await;
    eq! { (&item["task"]["runs"][0]["state"], &item["task"]["runs"][0]["node"], row.as_str()), (&json!("queued"), &Value::Null, "<null> <null> <null>") };
    eq! { r.c_opt(two, "codex", &[1], LEASE).await, None, "not_before not passed" };
    ex! { &r.s, "UPDATE goals.runs SET not_before = now() - interval '1 second' WHERE run_id = $1", run.0 };
    let fo = r
        .c_opt(two, "codex", &[1], LEASE)
        .await
        .expect("two claims untyped");
    eq! { (fo.run, fo.tool.as_deref(), fo.gpu), (run, Some("codex"), Some(1)) };

    let er = r.q(ts[1], Some("claude")).await.unwrap();
    let ec = r
        .c_opt(one, "claude", &[0], LEASE)
        .await
        .expect("one claims explicit");
    eq! { ec.run, er };
    ok! { sh! { &r.s, |tx| goals::run_waits(tx, er, ec.claim, SystemTime::now(), "usage limit").await } };
    eq! { r.c_opt(two, "codex", &[1], LEASE).await, None, "explicit keeps tool" };
    let res = r
        .c_opt(one, "claude", &[0], LEASE)
        .await
        .expect("one reclaims explicit");
    eq! { (res.run, res.tool.as_deref()), (er, Some("claude")) };
}
