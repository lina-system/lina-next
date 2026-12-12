//! The tools the core runs itself: one table from a tool's name to what a call of it needs.

macro_rules! ensure {
    ($cond:expr, $msg:expr) => {
        if !($cond) {
            return Err($crate::tools::err($msg).into());
        }
    };
}

macro_rules! reg {
    ($t:expr, $n:expr; $($m:ident),+) => {{ $( $m::register(&mut $t, $n); )+ }};
}

macro_rules! obj {
    ({ $($p:tt)* }) => { serde_json::json!({"type": "object", "properties": { $($p)* }}) };
    ({ $($p:tt)* }, []) => { serde_json::json!({"type": "object", "properties": { $($p)* }, "required": []}) };
    ({ $($p:tt)* }, $($r:literal),+) => { serde_json::json!({"type": "object", "properties": { $($p)* }, "required": [$($r),+]}) };
}

mod budget;
mod clarify;
mod goal_open;
mod goal_set;
mod goal_tell;
mod notice;
mod open;
mod plan;
mod remember;
mod report;
mod routine_set;
mod run_note;
mod search;
pub(crate) mod secrets;
mod skill_view;
mod skills_list;
mod todo_close;
mod todo_open;
mod todo_prepare;
mod verify;
mod view;
mod work_list;

use std::{collections::BTreeMap, future::Future, path::PathBuf, time::Duration};

use futures_util::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use uuid::Uuid;

use crate::goals::session::{self, Goal};
use crate::goals::{self, Content, Decision, GoalId, Origin, TaskId};
use crate::permissions::ask::Question;
use crate::services::{AppTools, Services};
use crate::store::{AgentId, Store, StoreError, Transaction};
use crate::talk::frames::{Frame, Step};
use crate::talk::{Kind, Turn};
pub use budget::RESULT_MAX;

pub type Body = Box<dyn Fn(Value, String) -> BoxFuture<'static, Value> + Send + Sync>;
pub type Ask = Box<dyn Fn(&Value) -> Option<Question> + Send + Sync>;

pub struct Entry {
    pub description: String,
    pub parameters: Value,
    pub step: Step,
    /// For a tool whose calls differ in what they do: the step of one call, from its arguments.
    pub step_of: Option<fn(&Value) -> Step>,
    pub preview: Box<dyn Fn(&Value) -> String + Send + Sync>,
    pub budget: Option<usize>,
    pub ask: Ask,
    pub body: Body,
}

impl Entry {
    pub fn plain(
        description: impl Into<String>,
        parameters: Value,
        step: Step,
        budget: Option<usize>,
        preview: impl Fn(&Value) -> String + Send + Sync + 'static,
        body: Body,
    ) -> Self {
        Self {
            description: description.into(),
            parameters,
            step,
            step_of: None,
            preview: Box::new(preview),
            budget,
            ask: Box::new(|_| None),
            body,
        }
    }
}

pub(super) enum ToolErr {
    Refusal(Value),
    Store(StoreError),
}
impl From<StoreError> for ToolErr {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}
impl From<tokio_postgres::Error> for ToolErr {
    fn from(e: tokio_postgres::Error) -> Self {
        Self::Store(e.into())
    }
}
impl From<Value> for ToolErr {
    fn from(v: Value) -> Self {
        Self::Refusal(v)
    }
}

pub(super) fn err(msg: impl Serialize) -> Value {
    json!({"error": msg})
}
pub(super) fn refuse<T>(msg: impl Serialize) -> Result<T, ToolErr> {
    Err(ToolErr::Refusal(err(msg)))
}
pub(super) async fn refuse_unserved<T>(
    tx: &Transaction<'_>,
    agent: &AgentId,
) -> Result<T, ToolErr> {
    let served = goals::agents(tx).await?;
    let list = served
        .into_iter()
        .filter_map(|a| a.model.map(|_| a.id))
        .collect::<Vec<_>>()
        .join(", ");
    refuse(format!(
        "the core serves no agent '{}'; it serves: {list}",
        agent.as_str()
    ))
}
pub(super) fn parse_args<T: DeserializeOwned>(name: &str, args: Value) -> Result<T, Value> {
    serde_json::from_value(args).map_err(|e| err(format!("{name} arguments: {e}")))
}
pub(super) fn store_err(error: StoreError) -> Value {
    err(crate::store::stored(error))
}

pub(super) async fn scoped_tx(
    store: &Store,
    agent: &AgentId,
    work: impl AsyncFnOnce(&Transaction<'_>) -> Result<Value, ToolErr>,
) -> Value {
    let mut refusal = None;
    let res = store
        .scoped(agent, async |tx| match work(tx).await {
            Ok(v) => Ok(v),
            Err(ToolErr::Refusal(v)) => {
                refusal = Some(v);
                Ok(Value::Null)
            }
            Err(ToolErr::Store(e)) => Err(e),
        })
        .await;
    match (res, refusal) {
        (_, Some(v)) | (Ok(v), None) => v,
        (Err(e), None) => store_err(e),
    }
}

pub(super) async fn conv_goal(tx: &Transaction<'_>, conversation: Uuid) -> Result<Goal, ToolErr> {
    session::of_conversation(tx, conversation)
        .await?
        .ok_or_else(|| err("this conversation holds no goal").into())
}

pub(super) async fn goal_task(
    tx: &Transaction<'_>,
    goal: GoalId,
    n: i32,
) -> Result<TaskId, ToolErr> {
    session::task(tx, goal, n)
        .await?
        .ok_or_else(|| err(format!("the goal has no task {n}")).into())
}

pub(super) async fn goal_chat(tx: &Transaction<'_>, agent: &AgentId) -> Result<Uuid, ToolErr> {
    session::chat(tx, agent)
        .await?
        .ok_or_else(|| err(session::UNSERVED).into())
}

pub(super) fn decision<'a>(
    content: Content<'a>,
    origin: Origin,
    tier: Option<i16>,
    message: Option<i64>,
    why: Option<&'a str>,
) -> Decision<'a> {
    Decision {
        content,
        origin,
        tier,
        todo: None,
        message,
        why,
        turn: None,
    }
}

pub(super) fn arg_str<'a>(args: &'a Value, key: &str) -> &'a str {
    args[key].as_str().unwrap_or_default()
}
pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Clone)]
pub(super) struct Ctx {
    pub store: Store,
    pub agent: AgentId,
    pub conv: Uuid,
    pub turn: Uuid,
    pub frames: UnboundedSender<Frame>,
}
impl Ctx {
    pub(super) fn new(n: &Needs<'_>) -> Self {
        Self {
            store: n.services.store.clone(),
            agent: n.agent.clone(),
            conv: n.conversation,
            turn: n.turn.id,
            frames: n.frames.clone(),
        }
    }
    pub(super) async fn tx(
        &self,
        work: impl AsyncFnOnce(&Transaction<'_>) -> Result<Value, ToolErr>,
    ) -> Value {
        scoped_tx(&self.store, &self.agent, work).await
    }
}

pub struct Needs<'a> {
    pub agent: &'a AgentId,
    pub conversation: Uuid,
    pub frames: &'a UnboundedSender<Frame>,
    pub kind: Kind,
    pub role: &'a str,
    pub services: &'a Services,
    pub turn: &'a Turn,
}

pub struct Tools {
    home: PathBuf,
    /// Timeout excludes any pre-call person question wait.
    limit: Duration,
    /// Ordered by name for deterministic request definitions.
    entries: BTreeMap<String, Entry>,
}

impl Tools {
    pub fn new(home: PathBuf, limit: Duration) -> Self {
        Self {
            entries: BTreeMap::new(),
            home,
            limit,
        }
    }

    pub fn host(needs: &Needs<'_>) -> Self {
        let mut t = Self::new(needs.services.home.clone(), needs.services.tool_limit);
        reg!(t, needs; open, search, todo_open);
        if needs.kind == Kind::Goal
            || needs.services.app_tools == AppTools::All
            || needs.services.secrets.is_some()
        {
            secrets::register(&mut t, needs);
        }
        match (needs.kind, needs.services.app_tools) {
            (Kind::Goal, _) => {
                reg!(t, needs; goal_set, notice, plan, report, run_note, todo_close, todo_prepare, verify, work_list)
            }
            (Kind::App, app) => {
                clarify::register(&mut t);
                reg!(t, needs; goal_open, remember);
                if app == AppTools::All {
                    reg!(t, needs; goal_tell, report, routine_set, skill_view, skills_list, todo_close, todo_prepare, view, work_list);
                }
            }
        }
        t
    }

    /// Every tool the core offers in either kind of turn, to name the step and preview of calls already made
    /// (crate::talk::history). Nothing runs them.
    pub fn described(services: &Services, agent: &AgentId) -> Self {
        let (frames, _) = tokio::sync::mpsc::unbounded_channel();
        let turn = Turn {
            agent: agent.clone(),
            conversation: Uuid::nil(),
            id: Uuid::nil(),
            message: String::new(),
            content: String::new(),
        };
        let needs = |kind| Needs {
            agent,
            conversation: Uuid::nil(),
            frames: &frames,
            kind,
            role: "",
            services,
            turn: &turn,
        };
        let mut tools = Self::host(&needs(Kind::Goal));
        tools.entries.extend(Self::host(&needs(Kind::App)).entries);
        tools
    }

    pub fn register(&mut self, name: impl Into<String>, entry: Entry) {
        self.entries.insert(name.into(), entry);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn add<C, F, Fut>(
        &mut self,
        name: &str,
        desc: impl Into<String>,
        params: Value,
        step: Step,
        budget: Option<usize>,
        preview: impl Fn(&Value) -> String + Send + Sync + 'static,
        ctx: C,
        f: F,
    ) where
        C: Clone + Send + Sync + 'static,
        F: Fn(C, Value, String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, Value>> + Send + 'static,
    {
        let body: Body = Box::new(move |a, c| {
            let fut = f(ctx.clone(), a, c);
            Box::pin(async move { fut.await.unwrap_or_else(|e| e) })
        });
        self.register(
            name,
            Entry::plain(desc, params, step, budget, preview, body),
        );
    }

    /// Names the step of each call of a registered tool from the call's arguments.
    pub(super) fn step_by(&mut self, name: &str, of: fn(&Value) -> Step) {
        if let Some(entry) = self.entries.get_mut(name) {
            entry.step_of = Some(of);
        }
    }

    pub(crate) fn engine_tools(&self, kind: Kind) -> Vec<crate::wire::frame::Tool> {
        use crate::wire::frame::ToolPackage;
        let package = match kind {
            Kind::App => ToolPackage::Conversation,
            Kind::Goal => ToolPackage::Goal,
        };
        self.entries
            .iter()
            .map(|(n, e)| crate::wire::frame::Tool {
                name: n.clone(),
                description: e.description.clone(),
                parameters: e.parameters.clone(),
                load_mode: package.load_mode(n),
            })
            .collect()
    }

    /// Whether the core runs this tool itself. Every other tool is the engine's, and the engine asks the core before it
    /// runs one.
    pub fn hosts(&self, name: &str) -> bool {
        self.entries.contains_key(name)
    }

    pub fn step(&self, name: &str, arguments: &Value) -> Step {
        self.entries.get(name).map_or(Step::Other, |e| {
            e.step_of.map_or(e.step, |of| of(arguments))
        })
    }
    pub fn preview(&self, name: &str, arguments: &Value) -> String {
        self.entries
            .get(name)
            .map_or_else(String::new, |e| (e.preview)(arguments))
    }
    pub fn question(&self, name: &str, arguments: &Value) -> Option<Question> {
        (self.check(name, arguments).ok()?.ask)(arguments)
    }

    pub async fn run(&self, name: &str, arguments: &Value, call_id: &str) -> Value {
        let entry = match self.check(name, arguments) {
            Ok(e) => e,
            Err(r) => return r,
        };
        let call = (entry.body)(arguments.clone(), call_id.to_owned());
        let secs = self.limit.as_secs();
        let msg = format!(
            "Timed out: the call ran past the limit of {secs} s and was ended. Long work is handed on, not run here: a conversation session hands it to the goal session, and a goal session to a worker."
        );
        tokio::time::timeout(self.limit, call)
            .await
            .unwrap_or_else(|_| err(msg))
    }

    fn check(&self, name: &str, arguments: &Value) -> Result<&Entry, Value> {
        let Some(entry) = self.entries.get(name) else {
            let avail: Vec<_> = self.entries.keys().map(String::as_str).collect();
            return Err(err(format!(
                "Tool '{name}' does not exist. Available tools: {}",
                avail.join(", ")
            )));
        };
        ensure!(
            arguments.is_object(),
            format!("{name} arguments must be a JSON object")
        );
        Ok(entry)
    }

    pub fn fit(&self, name: &str, text: String) -> String {
        budget::fit(
            &self.home,
            self.entries.get(name).and_then(|e| e.budget),
            text,
        )
    }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::future;

    use super::*;
    use crate::talk::shells::Shells;

    const LIMIT: Duration = Duration::from_secs(60);

    fn tmp() -> PathBuf { std::env::temp_dir().join(format!("lina-core-tools-{}", Uuid::new_v4().simple())) }
    fn saved(note: &str) -> String {
        std::fs::read_to_string(note.lines().find_map(|s| s.strip_prefix("LINA saved all of it to: ")).unwrap()).unwrap()
    }

    #[test]
    fn results_over_budget_or_the_bound_are_saved_and_shortened() {
        let mut tools = Tools::new(tmp(), LIMIT);
        let b: Body = Box::new(|a, _| Box::pin(future::ready(a)));
        tools.register("big", Entry::plain("", json!({"type": "object"}), Step::Other, Some(1_000), |_| String::new(), b));
        let text = "é line\n".repeat(300);
        let fitted = tools.fit("big", text.clone());
        assert!(fitted.starts_with("<lina-saved-result>\nThis tool result was too large to show whole (2100 characters)."));
        assert!(fitted.contains("That file is yours to read: page through it with `read`") && fitted.chars().count() < 2_000);
        assert_eq!(saved(&fitted), text);
        let small = "x".repeat(32_000);
        assert_eq!(tools.fit("search", small.clone()), small);
        // 33,000 bytes in 11,000 characters: the bound counts bytes, as the route's own swap cannot count fewer.
        let wide = "가".repeat(11_000);
        let capped = tools.fit("search", wide.clone());
        assert!(capped.starts_with("<lina-saved-result>") && saved(&capped) == wide);
    }

    fn openapi_nullable(node: &mut Value) {
        match node {
            Value::Array(items) => items.iter_mut().for_each(openapi_nullable),
            Value::Object(map) => {
                if map.remove("nullable") == Some(json!(true)) && let Some(ty) = map.get("type").cloned() {
                    map.insert("type".into(), json!([ty, "null"]));
                }
                map.values_mut().for_each(openapi_nullable);
            }
            _ => {}
        }
    }

    #[tokio::test]
    async fn every_tool_the_core_offers_has_a_step_of_the_set() {
        let home = tmp();
        std::fs::create_dir_all(&home).unwrap();
        let m = || crate::model::Magpie::new("http://127.0.0.1:9", "test-key").unwrap();
        let services = Services {
            app_tools: AppTools::All, embed: m().embedding(), forge: None, home, model: m(),
            refine: tokio::sync::Notify::new(), running: crate::talk::running::Running::default(), secrets: None, shells: Shells::default(),
            steers: crate::talk::steer::Steers::default(), store: crate::store::Store::unconnected(), tool_limit: LIMIT,
        };
        let (agent, conv, id) = (AgentId::new("alpha"), Uuid::new_v4(), Uuid::new_v4());
        let turn = Turn { agent: agent.clone(), conversation: conv, id, message: String::new(), content: String::new() };
        let (frames, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut found = BTreeMap::new();
        for kind in [Kind::App, Kind::Goal] {
            let needs = Needs { agent: &agent, conversation: conv, frames: &frames, kind, role: "", services: &services, turn: &turn };
            let tools = Tools::host(&needs);
            if kind == Kind::App { assert_eq!(tools.step("not_a_tool", &Value::Null), Step::Other); }
            assert_eq!(tools.hosts("view"), kind == Kind::App, "a goal session has no tool for views");
            for tool in tools.engine_tools(kind) {
                let step = tools.step(&tool.name, &Value::Null).as_str().to_owned();
                if let Some(prev) = found.insert(tool.name, step.clone()) { assert_eq!(prev, step); }
            }
        }
        let yaml: Value = serde_norway::from_str(include_str!("../../../docs/api/talk.yaml")).unwrap();
        let contract: BTreeSet<_> = yaml["components"]["schemas"]["ToolStep"]["enum"].as_array().unwrap().iter().map(|i| i.as_str().unwrap().to_owned()).collect();
        let coded: BTreeSet<_> = Step::ALL.iter().map(|s| s.as_str().to_owned()).collect();
        assert_eq!(contract, coded);
        let pairs = "clarify=asking_the_person goal_open=goal goal_set=goal goal_tell=goal notice=other open=memory plan=goal remember=memory report=report routine_set=other run_note=goal search=memory secrets=other skill_view=reading_a_file skills_list=other todo_close=todo_list todo_open=todo_list todo_prepare=todo_list verify=goal view=other work_list=other";
        assert_eq!(found.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" "), pairs);
        assert_eq!(found.keys().filter(|k| found[*k] == "todo_list").collect::<Vec<_>>(), ["todo_close", "todo_open", "todo_prepare"]);
        assert!(found.values().all(|s| contract.contains(s)));
        let mut schema = json!({"$ref": "#/components/schemas/AgentTalkEvent", "components": yaml["components"]});
        openapi_nullable(&mut schema);
        let validator = jsonschema::draft7::new(&schema).unwrap();
        let ok = |ev, step: Option<&str>| {
            let mut d = json!({"session_id": "s", "run_id": "r", "seq": 1, "ts": 1.0, "call_id": "c", "tool_name": "terminal", "preview": "pwd"});
            if let Some(step) = step { d["step"] = json!(step); }
            validator.validate(&json!({"event": ev, "data": d})).is_ok()
        };
        assert!(contract.iter().all(|s| ok("tool.completed", Some(s))) && !ok("tool.started", None) && !ok("tool.started", Some("searching the web")));
    }
}
