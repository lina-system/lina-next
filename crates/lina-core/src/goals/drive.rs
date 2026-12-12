//! Goal driver rules (lina#1306): reads rows, applies an ordered rule table to open/stopped goals,
//! and admits session turns and post-commit sentence requests (`phrase`, `tell`).

use std::fmt::Write;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde_json::json;
use tokio_postgres::Row;
use uuid::Uuid;

use crate::events;
use crate::goals::end;
use crate::goals::session::{self, Goal};
use crate::goals::verify;
use crate::goals::{self, GoalId, NewRun, NewTodo, OpenedBy, Reading, StartedBy, TaskId, TodoId};
use crate::memory::briefing::Briefing;
use crate::model;
use crate::permissions::ask::todo::Key;
use crate::services::Services;
use crate::store::{self, AgentId, Store, StoreError, Transaction};
use crate::talk::point;
use crate::talk::{self, Opener, Said, Turn};

const GOALS: &str = "SELECT goal_id, agent, conversation_id, title, state FROM goals.goals WHERE state IN ('open', 'stopped') ORDER BY created_at, goal_id";
const GOAL_STATE: &str = "SELECT state, wakes, title FROM goals.goals WHERE goal_id = $1";
pub(crate) const PENDING: &str = "SELECT EXISTS (SELECT FROM talk.turns WHERE conversation_id = $1 AND state IN ('queued', 'running'))";
const RUNS: &str = "SELECT count(*) FROM goals.runs r JOIN goals.tasks t USING (task_id) JOIN goals.goals g USING (goal_id) WHERE g.goal_id = $1 AND r.state_at >= g.state_at";
const LIVE: &str = "SELECT count(*) FROM goals.runs r JOIN goals.tasks t USING (task_id) WHERE t.goal_id = $1 AND r.state IN ('queued', 'running')";

/// Planned tasks whose last run was core-rejected (non-`lost`) within follow-up/attempt caps and with no open to-do.
const FOLLOW_UPS: &str = "SELECT t.task_id, t.brief, t.tool, r.cause, r.result, r.brief
    FROM goals.tasks t JOIN LATERAL (SELECT * FROM goals.runs WHERE task_id = t.task_id ORDER BY attempt DESC LIMIT 1) r ON true
    WHERE t.goal_id = $1 AND t.state = 'planned' AND r.state = 'rejected' AND r.verified_by = 'core' AND r.cause <> 'lost'
      AND (SELECT count(*) FROM goals.runs f WHERE f.task_id = t.task_id AND f.state = 'rejected' AND f.verified_by = 'core' AND f.cause <> 'lost'
             AND f.attempt >= (SELECT coalesce(max(o.attempt), 0) FROM goals.runs o WHERE o.task_id = t.task_id AND o.started_by <> 'rule')) <= $2
      AND (SELECT count(*) FROM goals.runs a WHERE a.task_id = t.task_id AND a.cause <> 'lost') < $3
      AND NOT EXISTS (SELECT FROM goals.todos w WHERE w.task_id = t.task_id AND w.state = 'open'
          AND NOT goals.went_ahead(w.todo_id)) ORDER BY t.n";

const READY: &str = "SELECT t.task_id, t.brief, t.tool FROM goals.tasks t
    WHERE t.goal_id = $1 AND t.state = 'planned' AND t.doer IS NULL AND NOT EXISTS (SELECT FROM goals.runs r WHERE r.task_id = t.task_id)
      AND t.after <@ ARRAY(SELECT d.n FROM goals.tasks d WHERE d.goal_id = t.goal_id AND d.state = 'done')
      AND NOT EXISTS (SELECT FROM goals.todos w WHERE w.task_id = t.task_id AND w.state = 'open'
          AND NOT goals.went_ahead(w.todo_id)) ORDER BY t.n";

const ANSWERED: &str = "SELECT w.state_at, (SELECT count(*) FROM talk.turns
        WHERE conversation_id = $2 AND created_at >= w.state_at AND state IN ('failed', 'interrupted')) AS tries
    FROM goals.todos w, (SELECT
        coalesce(max(created_at) FILTER (WHERE state = 'complete'), '-infinity') AS last_complete_start,
        coalesce(max(coalesce(ended_at, created_at)), '-infinity') AS last_turn_end
        FROM talk.turns WHERE conversation_id = $2) t
    WHERE w.goal_id = $1 AND w.state = 'done'
      AND (w.ended_by = 'person' AND w.state_at > t.last_complete_start
        OR w.ended_by = 'agent' AND w.state_at > t.last_turn_end)
    ORDER BY w.state_at DESC LIMIT 1";

const STUCK_IF_UNCHANGED: &str = "UPDATE goals.goals SET wake_tries = $2::bigint
    WHERE goal_id = $1 AND wake_tries < $2::bigint AND changed_at <= $3";

const FAILED: &str = "SELECT error FROM talk.turns WHERE conversation_id = $1 AND state = 'failed' ORDER BY seq DESC LIMIT 1";
/// A to-do that went ahead on its recommendation (lina#112) no longer holds its task, which goes on with it.
const ANSWERS: &str = "SELECT '- ' || what || ' -> ' || coalesce(answer, recommend) FROM goals.todos w WHERE task_id = $1
    AND (state = 'done' AND answer IS NOT NULL
        OR state = 'open' AND goals.went_ahead(w.todo_id))
    ORDER BY created_at, todo_id";
const SKILLS: &str = "SELECT skills FROM goals.tasks WHERE task_id = $1";
const ZONE: &str = "SELECT timezone FROM world.agents WHERE agent_id = $1";
const OWED: &str = "SELECT DISTINCT agent FROM talk.notices WHERE sentence IS NULL ORDER BY agent";

const SAID: &str = "the person said something about this goal";
const ANSWER: &str = "a to-do of this goal, which is stopped, was answered";
const ANSWERED_OPEN: &str = "a to-do of this goal was answered";

pub(crate) struct Say {
    pub todo: TodoId,
    pub agent: AgentId,
    pub title: String,
    pub state: &'static str,
    pub cause: String,
    pub recommend: &'static str,
}

#[derive(Default)]
enum Driven {
    Turn(Turn),
    Say(Say),
    #[default]
    None,
}

pub(crate) struct Limits {
    pub live: i64,
    pub attempts: i64,
    pub follow_ups: i64,
    pub runs: i64,
    pub wakes: i32,
    pub tries: i64,
}

pub(crate) const LIMITS: Limits = Limits {
    live: 3,
    attempts: 3,
    follow_ups: 1,
    runs: 40,
    wakes: 60,
    tries: 3,
};

pub(crate) struct Rejected<'a> {
    pub cause: &'a str,
    pub result: Option<&'a str>,
}

const BRIEF_ANSWERS: &str = "\n\nThe person's answers:\n";
const BRIEF_SKILLS: &str = "\n\nSkills: ";
const BRIEF_REJECTED: &str = "\n\nThe last run was rejected: ";

pub(crate) fn or_report(res: Result<(), StoreError>) {
    if let Err(e) = res {
        store::report(&e);
    }
}

pub(crate) async fn shared_or<T: Default>(
    store: &Store,
    work: impl AsyncFnOnce(&Transaction<'_>) -> Result<T, StoreError>,
) -> T {
    store.shared(work).await.unwrap_or_else(|e| {
        store::report(&e);
        T::default()
    })
}

pub(crate) async fn scoped_or<T: Default>(
    store: &Store,
    agent: &AgentId,
    work: impl AsyncFnOnce(&Transaction<'_>) -> Result<T, StoreError>,
) -> T {
    store.scoped(agent, work).await.unwrap_or_else(|e| {
        store::report(&e);
        T::default()
    })
}

pub(crate) async fn scoped_ok(
    store: &Store,
    agent: &AgentId,
    work: impl AsyncFnOnce(&Transaction<'_>) -> Result<(), StoreError>,
) {
    or_report(store.scoped(agent, work).await);
}

pub(crate) async fn brief(
    tx: &Transaction<'_>,
    task: TaskId,
    base: &str,
    rejected: Option<Rejected<'_>>,
) -> Result<String, StoreError> {
    let mut brief = base.to_owned();
    let answers = session::texts(&tx.query(ANSWERS, &[&task.0]).await?);
    if !answers.is_empty() {
        let _ = write!(brief, "{BRIEF_ANSWERS}{}", answers.join("\n"));
    }
    let skills: Vec<String> = tx.query_one(SKILLS, &[&task.0]).await?.get(0);
    if !skills.is_empty() {
        let _ = write!(brief, "{BRIEF_SKILLS}{}", skills.join(", "));
    }
    if let Some(rej) = rejected {
        let _ = write!(brief, "{BRIEF_REJECTED}{}", rej.cause);
        if let Some(res) = rej.result {
            let _ = write!(brief, "\n\nIts result:\n{res}");
        }
    }
    Ok(brief)
}

fn follow_base<'a>(task_brief: &'a str, run_brief: &'a str) -> &'a str {
    if let Some(rest) = run_brief.strip_prefix(task_brief)
        && (rest.is_empty()
            || rest.starts_with(BRIEF_ANSWERS)
            || rest.starts_with(BRIEF_SKILLS)
            || rest.starts_with(BRIEF_REJECTED))
    {
        return task_brief;
    }
    [BRIEF_ANSWERS, BRIEF_SKILLS, BRIEF_REJECTED]
        .into_iter()
        .filter_map(|m| run_brief.find(m))
        .min()
        .map_or(run_brief, |at| &run_brief[..at])
}

pub(crate) async fn live(tx: &Transaction<'_>, goal: GoalId) -> Result<i64, StoreError> {
    Ok(tx.query_one(LIVE, &[&goal.0]).await?.get(0))
}

/// The person's time zone from their LINA agent (read under its RLS scope), or UTC.
pub(crate) async fn person_zone(store: &Store) -> Result<String, StoreError> {
    let person = store.shared(async |tx| goals::person(tx).await).await?;
    let Some(lina) = person.lina_agent.map(AgentId::new) else {
        return Ok("UTC".to_owned());
    };
    store
        .scoped(&lina, async |tx| {
            Ok(tx
                .query_opt(ZONE, &[&lina.as_str()])
                .await?
                .map_or_else(|| "UTC".to_owned(), |r| r.get(0)))
        })
        .await
}

/// Ends each question whose wait for the person is over with its recommendation (lina#112), and gives the turns that
/// go on with it. Each is ended once: a question already ended, also before a restart, is not open any more.
pub async fn go_ahead(store: &Store, now: DateTime<Utc>) -> Vec<Turn> {
    let mut turns = Vec::new();
    for todo in shared_or(store, async |tx| goals::todos_default_due(tx, now).await).await {
        // In its keeper's scope, as the keeper's own turns are: the core's own reads see no agent's row.
        let Some(keeper) = shared_or(store, async |tx| goals::todo_keeper(tx, todo).await).await
        else {
            continue;
        };
        let went = scoped_or(store, &keeper, async |tx| {
            match goals::todo_default(tx, todo, goals::Ending::Due(now)).await? {
                Some(goal) => went_on(tx, todo, goal).await,
                None => Ok(None),
            }
        });
        turns.extend(went.await);
    }
    turns
}

/// The turn that goes on with a question's recommendation: in the conversation that asked it, or in its goal's session
/// while the goal is open. A stopped goal is not resumed by silence.
async fn went_on(
    tx: &Transaction<'_>,
    todo: TodoId,
    goal: Option<GoalId>,
) -> Result<Option<Turn>, StoreError> {
    let Some(told) = goals::todo_went(tx, todo).await? else {
        return Ok(None);
    };
    let Some(row) = talk::agent(tx, &told.keeper).await? else {
        return Ok(None);
    };
    let words = format!(
        "Nobody answered \"{}\" in time, so it goes ahead with your recommendation: {}. Act on it. An answer the \
         person gives later corrects it.",
        told.what, told.answer
    );
    let native = Some(json!({"answers": todo.0}));
    if let Some(Some(Key::Question { conversation, .. })) = told.once_key.as_deref().map(Key::parse)
    {
        let turn = talk::queue(
            tx,
            &told.keeper,
            &row,
            conversation,
            Uuid::new_v4(),
            Said::Core(Opener::Note, &words),
            native,
        );
        return Ok(Some(turn.await?));
    }
    if let Some(goal) = goal {
        return match session::of_goal(tx, goal).await? {
            Some(g) if g.state == "open" => {
                Ok(Some(session::admit_wake(tx, &g, &row, &words).await?))
            }
            _ => Ok(None),
        };
    }
    let chat = talk::app_conversation(tx, &told.keeper, &row).await?;
    Ok(Some(
        talk::queue(
            tx,
            &told.keeper,
            &row,
            chat,
            Uuid::new_v4(),
            Said::Core(Opener::Note, &words),
            native,
        )
        .await?,
    ))
}

pub async fn show_held(store: &Store, at: DateTime<Utc>) {
    // Idle ones go first so none takes a place under the day's ceiling.
    for (todo, keeper) in shared_or(store, async |tx| goals::todos_idle(tx).await).await {
        show(store, &keeper, todo, None).await;
    }
    or_report(
        async {
            let zone = person_zone(store).await?;
            for (todo, keeper) in store
                .shared(async |tx| goals::todos_due(tx, at, &zone).await)
                .await?
            {
                show(store, &keeper, todo, Some((at, &zone))).await;
            }
            Ok(())
        }
        .await,
    );
}

async fn show(store: &Store, keeper: &AgentId, todo: TodoId, set: Option<(DateTime<Utc>, &str)>) {
    scoped_ok(store, keeper, async |tx| {
        let row = talk::agent(tx, keeper).await?;
        let shown = match set {
            Some((at, zone)) => goals::todo_show(tx, todo, at, zone).await?,
            None => goals::todo_release(tx, todo).await?,
        };
        if shown && let Some(row) = row {
            let chat = talk::app_conversation(tx, keeper, &row).await?;
            point::card(tx, chat, todo.0).await?;
        }
        Ok(())
    })
    .await;
}

/// `desk`: the core commits the files of runs to a forge, so a goal's end waits for them (`end::admit`).
pub async fn pass(store: &Store, desk: bool) -> (Vec<Turn>, Vec<Say>) {
    verify::drive(store).await;
    let now = SystemTime::now().into();
    let went = go_ahead(store, now).await;
    show_held(store, now).await;
    crate::memory::channel_notice::channel_notices(store, now).await;
    let goals = shared_or(store, async |tx| {
        Ok(tx
            .query(GOALS, &[])
            .await?
            .iter()
            .map(session::from_row)
            .collect::<Vec<_>>())
    })
    .await;
    let (mut turns, mut says) = (went, Vec::new());
    for goal in &goals {
        match scoped_or(store, &goal.agent, async |tx| drive(tx, goal).await).await {
            Driven::Turn(t) => turns.push(t),
            Driven::Say(s) => says.push(s),
            Driven::None => {}
        }
    }
    turns.extend(end::admit(store, desk).await);
    (turns, says)
}

async fn drive(tx: &Transaction<'_>, goal: &Goal) -> Result<Driven, StoreError> {
    // Take events::LOCK before any read so concurrent core rejections/resumes cannot race this pass.
    tx.execute(events::LOCK, &[]).await?;
    let Some(row) = talk::agent(tx, &goal.agent).await? else {
        return Ok(Driven::None);
    };
    let Some(goal_row) = tx.query_opt(GOAL_STATE, &[&goal.id.0]).await? else {
        return Ok(Driven::None);
    };
    let (state, wakes): (String, i32) = (goal_row.get(0), goal_row.get(1));
    if !matches!(state.as_str(), "open" | "stopped") {
        return Ok(Driven::None);
    }
    let goal = &Goal {
        id: goal.id,
        agent: goal.agent.clone(),
        conversation: goal.conversation,
        title: goal_row.get(2),
        state,
    };
    let pending: bool = tx.query_one(PENDING, &[&goal.conversation]).await?.get(0);
    if !pending {
        let wake = if session::untold(tx, goal).await? {
            Some(SAID)
        } else {
            answer_wake(tx, goal).await?
        };
        if let Some(why) = wake {
            return Ok(Driven::Turn(
                session::admit_wake(tx, goal, &row, why).await?,
            ));
        }
    }
    if goal.state != "open" {
        return Ok(Driven::None);
    }
    if let Some(driven) = limited(tx, goal, &row, wakes).await? {
        return Ok(driven);
    }
    let mut live = live(tx, goal.id).await?;
    for r in tx
        .query(
            FOLLOW_UPS,
            &[&goal.id.0, &LIMITS.follow_ups, &LIMITS.attempts],
        )
        .await?
    {
        if live >= LIMITS.live {
            break;
        }
        let rej = Rejected {
            cause: r.get(3),
            result: r.get(4),
        };
        live += i64::from(
            queue(
                tx,
                &r,
                follow_base(r.get(1), r.get(5)),
                StartedBy::Rule,
                Some(rej),
            )
            .await?,
        );
    }
    for r in tx.query(READY, &[&goal.id.0]).await? {
        if live >= LIMITS.live {
            break;
        }
        live += i64::from(queue(tx, &r, r.get(1), StartedBy::Plan, None).await?);
    }
    let stand = goals::stand(tx, goal.id)
        .await?
        .expect("a goal of the pass has a reading");
    match stand.reading {
        Reading::Running if !pending && goals::goal_wake(tx, goal.id).await? => Ok(Driven::Turn(
            session::admit_wake(tx, goal, &row, &stand.detail.join("; ")).await?,
        )),
        // Third wake reads stuck while running; only its end settles it, and the to-do stops further wakes.
        Reading::Stuck if !pending => Ok(stuck(tx, goal, &row)
            .await?
            .map_or(Driven::None, Driven::Say)),
        _ => Ok(Driven::None),
    }
}

async fn answer_wake(
    tx: &Transaction<'_>,
    goal: &Goal,
) -> Result<Option<&'static str>, StoreError> {
    let Some(answer) = tx
        .query_opt(ANSWERED, &[&goal.id.0, &goal.conversation])
        .await?
    else {
        return Ok(None);
    };
    if answer.get::<_, i64>("tries") < LIMITS.tries {
        return Ok(Some(if goal.state == "open" {
            ANSWERED_OPEN
        } else {
            ANSWER
        }));
    }
    if goal.state == "open" {
        let at: SystemTime = answer.get("state_at");
        goals::lock_exec_event(
            tx,
            STUCK_IF_UNCHANGED,
            &[&goal.id.0, &LIMITS.tries, &at],
            goals::Kind::Goal,
            goal.id.0,
        )
        .await?;
    }
    Ok(None)
}

async fn limited(
    tx: &Transaction<'_>,
    goal: &Goal,
    row: &Row,
    wakes: i32,
) -> Result<Option<Driven>, StoreError> {
    let runs: i64 = tx.query_one(RUNS, &[&goal.id.0]).await?.get(0);
    let cause = if runs >= LIMITS.runs {
        "runs"
    } else if wakes >= LIMITS.wakes {
        "wakes"
    } else {
        return Ok(None);
    };
    if !goals::goal_stop(tx, goal.id, cause).await? {
        return Ok(Some(Driven::None));
    }
    Ok(Some(
        ask(tx, goal, row, "stopped", cause, "continue", "limit")
            .await?
            .map_or(Driven::None, Driven::Say),
    ))
}

async fn stuck(tx: &Transaction<'_>, goal: &Goal, row: &Row) -> Result<Option<Say>, StoreError> {
    let failed: Option<String> = tx
        .query_opt(FAILED, &[&goal.conversation])
        .await?
        .and_then(|r| r.get(0));
    let cause = failed
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "no_progress".to_owned());
    ask(tx, goal, row, "stuck", &cause, "change", "stuck").await
}

async fn queue(
    tx: &Transaction<'_>,
    task: &Row,
    base: &str,
    started_by: StartedBy,
    rejected: Option<Rejected<'_>>,
) -> Result<bool, StoreError> {
    let id = TaskId(task.get(0));
    let brief = brief(tx, id, base, rejected).await?;
    Ok(goals::run_queue(
        tx,
        id,
        NewRun {
            brief: &brief,
            started_by,
            tool: task.get(2),
        },
    )
    .await?
    .is_some())
}

async fn ask(
    tx: &Transaction<'_>,
    goal: &Goal,
    row: &Row,
    state: &'static str,
    cause: &str,
    recommend: &'static str,
    key_prefix: &str,
) -> Result<Option<Say>, StoreError> {
    let key = format!("{key_prefix}:{}", goal.id.0);
    let options = [recommend.to_owned(), "stop".to_owned()];
    let new = NewTodo {
        goal: Some(goal.id),
        task: None,
        what: state,
        why: cause,
        recommend,
        material: "",
        once_key: Some(&key),
        options: &options,
        due: None,
        judgement: false,
        held: false,
        opened_by: OpenedBy::Agent,
    };
    let Some(todo) = goals::todo_open(tx, &goal.agent, new).await? else {
        return Ok(None);
    };
    let chat = talk::app_conversation(tx, &goal.agent, row).await?;
    point::card(tx, chat, todo.0).await?;
    Ok(Some(Say {
        todo,
        agent: goal.agent.clone(),
        title: goal.title.clone(),
        state,
        cause: cause.to_owned(),
        recommend,
    }))
}

type Prompt = fn(&str, &str, &str, &str, &Briefing) -> String;

const TODO_SENTENCE: &str = "Write one sentence for the person about this goal, in the language of the goal's title. Reply with that sentence alone.";
const NOTICE_SENTENCE: &str = "Write one sentence for the person about what the data says happened, in the language of the goal's title, or of the person's last words when there is no goal. Reply with that sentence alone.";

struct Sentence<'a> {
    agent: &'a AgentId,
    what: &'static str,
    id: Uuid,
    prompt: Option<Prompt>,
    instruction: &'static str,
    content: String,
    reference: &'a str,
}

impl Sentence<'_> {
    async fn ask(self, services: &Services) -> Option<String> {
        let row = scoped_or(&services.store, self.agent, async |tx| {
            talk::agent(tx, self.agent).await
        })
        .await?;
        let (model, effort): (String, String) = (row.get("model"), row.get("reasoning_effort"));
        let system = match self.prompt {
            Some(p) => format!(
                "{}\n\n{}",
                session::render_prompt(p, self.agent, &row, &Briefing::default()),
                self.instruction
            ),
            None => self.instruction.to_owned(),
        };
        let messages = [model::Message::User {
            content: self.content,
            parts: Vec::new(),
        }];
        let conv = self.id.to_string();
        let req = model::Request {
            purpose: model::Purpose::Sentence { agent: self.agent },
            model: &model,
            effort: &effort,
            conversation: &conv,
            system: &system,
            messages: &messages,
        };
        let text = services
            .model
            .complete(req)
            .await
            .map_err(|e| {
                eprintln!(
                    "lina-core: {} {} keeps no sentence: {}",
                    self.what,
                    self.id,
                    e.into_message()
                )
            })
            .ok()?
            .text;
        let s = text.trim();
        (crate::voice::checks::sole_sentence(s) && crate::voice::checks::keeps(self.reference, s))
            .then(|| s.to_owned())
    }
}

pub(crate) async fn phrase(services: &Services, say: Say) {
    let content = format!(
        "goal: {}\nstate: {}\ncause: {}\nrecommend: {}",
        say.title, say.state, say.cause, say.recommend
    );
    let asked = Sentence {
        agent: &say.agent,
        what: "to-do",
        id: say.todo.0,
        prompt: Some(crate::prompt::goal_system),
        instruction: TODO_SENTENCE,
        content,
        reference: &say.title,
    };
    if let Some(s) = asked.ask(services).await {
        scoped_ok(&services.store, &say.agent, async |tx| {
            goals::todo_line(tx, say.todo, &s).await?;
            Ok(())
        })
        .await;
    }
}

pub(crate) async fn owed(store: &Store) -> Vec<talk::NoticeOwed> {
    let agents = shared_or(store, async |tx| {
        Ok(session::texts(&tx.query(OWED, &[]).await?))
    })
    .await;
    let mut owed = Vec::new();
    for id in &agents {
        let agent = AgentId::new(id.as_str());
        owed.extend(
            scoped_or(store, &agent, async |tx| {
                talk::notices_owed(tx, &agent).await
            })
            .await,
        );
    }
    owed
}

pub(crate) async fn tell(services: &Services, owed: talk::NoticeOwed) {
    let (label, reference) = match &owed.reference {
        talk::Reference::Title(t) => ("goal", t.as_str()),
        talk::Reference::Words(w) => ("the person's last words", w.as_str()),
    };
    let (content, instruction, prompt) =
        if let Some(speech) = crate::talk::speech::speech(&owed.kind) {
            ((speech.request)(&owed.data, reference), speech.asking, None)
        } else {
            (
                format!(
                    "{label}: {reference}\nkind: {}\ndata: {}",
                    owed.kind, owed.data
                ),
                NOTICE_SENTENCE,
                Some(crate::prompt::system as Prompt),
            )
        };
    let asked = Sentence {
        agent: &owed.agent,
        what: "notice",
        id: owed.notice.0,
        prompt,
        instruction,
        content,
        reference,
    };
    if let Some(s) = asked.ask(services).await {
        scoped_ok(&services.store, &owed.agent, async |tx| {
            talk::notice_say(tx, owed.notice, &s).await?;
            Ok(())
        })
        .await;
    }
}
