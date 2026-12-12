//! The node registry, part of the shared core platform (ARCHITECTURE.md, core domain rules): hashed invite codes and
//! tokens, polls, reported tools and facts, failing tools, sign-in and restart asks, and the node list. It owns
//! `public.nodes` and `public.node_asks`, and reaches a domain only through that domain's code. Which node a run goes
//! to is goals' dispatch (`goals::run_claim`).

use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use serde::Serialize;
use tokio_postgres::types::ToSql;

use crate::events;
use crate::goals;
use crate::store::{AgentId, StoreError, Transaction};
use crate::talk::{Notice, notice_add};

const ASKED_OF: &str =
    "SELECT m.node_id, jsonb_typeof(m.tools) = 'object' AND (m.tools ? $2 OR m.failing ? $2)
    FROM public.nodes m WHERE m.name = $1 AND m.removed_at IS NULL";
const ASK: &str =
    "INSERT INTO public.node_asks (ask_id, node_id, action, target) VALUES ($1, $2, $3, $4)
    ON CONFLICT (node_id, action, target) WHERE ended_at IS NULL DO NOTHING";
/// Invalid states match no row instead of failing a CHECK constraint, which would log raw target/state text.
const END: &str = "UPDATE public.node_asks a SET state = $4, ended_at = now()
    FROM public.nodes m
    WHERE m.node_id = a.node_id AND m.name = $1 AND a.action = $2 AND a.target = $3 AND a.ended_at IS NULL
      AND $4 ~ '^[a-z_]{1,32}$' AND $4 <> 'started'
    RETURNING a.node_id";
/// A name that never joined takes the new code in place of the old one, so pressing the button again after a code
/// ran out leaves nothing to clean up. A joined or removed node keeps its name and its row.
const INVITE: &str =
    "INSERT INTO public.nodes (node_id, name, keeper, join_code_sha256, join_until)
    VALUES ($1, $2, $3, sha256(convert_to($4, 'UTF8')), now() + make_interval(secs => $5))
    ON CONFLICT (name) DO UPDATE SET keeper = EXCLUDED.keeper,
        join_code_sha256 = EXCLUDED.join_code_sha256, join_until = EXCLUDED.join_until
    WHERE public.nodes.token_sha256 IS NULL AND public.nodes.removed_at IS NULL
    RETURNING node_id";
const PENDING: &str = "SELECT EXISTS (SELECT 1 FROM public.nodes
    WHERE join_code_sha256 = sha256(convert_to($1, 'UTF8')) AND join_until > now())";
const JOIN: &str = "UPDATE public.nodes
    SET join_code_sha256 = NULL, join_until = NULL, token_sha256 = sha256(convert_to($2, 'UTF8'))
    WHERE join_code_sha256 = sha256(convert_to($1, 'UTF8')) AND join_until > now()
    RETURNING node_id";
const SEEN: &str = "UPDATE public.nodes SET seen_at = now(),
        tools = (SELECT coalesce(jsonb_object_agg(tool, '{}'::jsonb), '{}') FROM unnest($2::text[]) AS tool)
    WHERE node_id = $1";
const FACTS: &str =
    "UPDATE public.nodes SET facts = $2 WHERE node_id = $1 AND facts IS DISTINCT FROM $2";
/// Preserves existing `since`; call before `machine_seen` so `tools` still reflects previously working tools.
const FAILING: &str = "WITH next AS (
        SELECT m.node_id, m.failing AS was, m.tools AS working, (
            SELECT coalesce(jsonb_object_agg(f->>'tool', jsonb_build_object(
                'kind', f->'kind', 'exit_code', f->'exit_code', 'tail', f->'tail',
                'since', coalesce(m.failing->(f->>'tool')->'since',
                                  to_jsonb(floor(extract(epoch FROM now()))::bigint)))), '{}')
            FROM jsonb_array_elements($2) AS f) AS failing
        FROM public.nodes m WHERE m.node_id = $1)
    UPDATE public.nodes m SET failing = next.failing FROM next
    WHERE m.node_id = next.node_id AND m.failing IS DISTINCT FROM next.failing
    RETURNING m.name, m.keeper, (
        SELECT coalesce(jsonb_agg(jsonb_build_object(
            'tool', t.key, 'kind', t.value->'kind', 'exit_code', t.value->'exit_code',
            'since', t.value->'since') ORDER BY t.key), '[]')
        FROM jsonb_each(next.failing) AS t
        WHERE NOT next.was ? t.key AND next.working ? t.key)";
const REMOVE: &str = "UPDATE public.nodes
    SET removed_at = now(), join_code_sha256 = NULL, join_until = NULL, token_sha256 = NULL
    WHERE node_id = $1 AND removed_at IS NULL";
const OWN: &str = "SELECT name, coalesce(facts->>'hostname', '') FROM public.nodes
    WHERE token_sha256 IS NOT NULL AND removed_at IS NULL";
const BY_TOKEN: &str = "SELECT node_id FROM public.nodes
    WHERE token_sha256 = sha256(convert_to($1, 'UTF8')) AND removed_at IS NULL";

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Facts {
    pub os: Os,
    pub arch: String,
    pub cpus: u32,
    pub memory: u64,
    #[serde(default)]
    pub gpus: Vec<Gpu>,
    #[serde(default)]
    pub permissions: Permissions,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unconfined: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_setup: Vec<String>,
    pub slots: u32,
    #[serde(default = "one_slot")]
    pub gpu_slots: u32,
    pub steady: bool,
    pub fast_link: bool,
    /// The name the machine gives itself, which an `ssh` target may name it by (lina#614); empty from a node too old to
    /// say it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hostname: String,
}

fn one_slot() -> u32 {
    1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Gpu {
    pub index: u32,
    pub memory: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Grant {
    ScreenRecording,
    Accessibility,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Permissions(Vec<Grant>);

impl Permissions {
    pub fn new(screen_recording: bool, accessibility: bool) -> Self {
        let mut grants = Vec::new();
        if screen_recording {
            grants.push(Grant::ScreenRecording);
        }
        if accessibility {
            grants.push(Grant::Accessibility);
        }
        Self(grants)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Linux,
    Macos,
}

impl Os {
    pub fn as_str(self) -> &'static str {
        match self {
            Os::Linux => "linux",
            Os::Macos => "macos",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Ask<'a> {
    Restart { service: &'a str },
    SignIn { tool: &'a str },
}

impl<'a> Ask<'a> {
    fn row(self) -> (&'static str, &'a str) {
        match self {
            Ask::Restart { service } => ("restart", service),
            Ask::SignIn { tool } => ("sign-in", tool),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    Started,
    Open,
    NoMachine,
    RunActive,
    NoTool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    NoStart,
    Version,
    Timeout,
    NoToken,
    Sandbox,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Failure {
    #[serde(default)]
    pub kind: FailureKind,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub tail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct FailingTool {
    pub tool: String,
    #[serde(flatten)]
    pub failure: Failure,
}

/// How long an invite code can be used to join.
pub const INVITE_LIFE: Duration = Duration::from_secs(600);

/// A fresh single-use join code: 16 random bytes in hex.
pub fn invite_code() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the system random source");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Opens an invite for `name`, replacing the code of an invite that was never used. `None` when a node of that name
/// has already joined (or was removed), whose row the invite must not touch.
pub async fn machine_invite(
    tx: &Transaction<'_>,
    name: &str,
    keeper: &AgentId,
    code: &str,
    valid: Duration,
) -> Result<Option<MachineId>, StoreError> {
    lock(tx).await?;
    let params: [&(dyn ToSql + Sync); 5] = [
        &Uuid::new_v4(),
        &name,
        &keeper.as_str(),
        &code,
        &valid.as_secs_f64(),
    ];
    let Some(machine) = tx
        .query_opt(INVITE, &params)
        .await?
        .map(|r| r.get::<_, Uuid>(0))
    else {
        return Ok(None);
    };
    event(tx, machine).await?;
    Ok(Some(MachineId(machine)))
}

fn valid_code(code: &str) -> bool {
    (1..=64).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub async fn machine_join(
    tx: &Transaction<'_>,
    code: &str,
    token: &str,
) -> Result<Option<MachineId>, StoreError> {
    if !valid_code(code) || !tx.query_one(PENDING, &[&code]).await?.get::<_, bool>(0) {
        return Ok(None);
    }
    lock(tx).await?;
    let Some(row) = tx.query_opt(JOIN, &[&code, &token]).await? else {
        return Ok(None);
    };
    let id = row.get(0);
    event(tx, id).await?;
    Ok(Some(MachineId(id)))
}

/// The names an `ssh` target may give one of the person's own machines (lina#614): each joined node's name and the
/// hostname it reported.
pub async fn own_hosts(tx: &Transaction<'_>) -> Result<Vec<String>, StoreError> {
    let rows = tx.query(OWN, &[]).await?;
    Ok(rows
        .iter()
        .flat_map(|r| [r.get::<_, String>(0), r.get::<_, String>(1)])
        .filter(|n| !n.is_empty())
        .collect())
}

pub async fn machine_seen(
    tx: &Transaction<'_>,
    machine: MachineId,
    tools: &[String],
    facts: &Facts,
) -> Result<(), StoreError> {
    lock(tx).await?;
    tx.execute(SEEN, &[&machine.0, &tools]).await?;
    let facts = serde_json::to_value(facts).expect("facts are strings, numbers and booleans");
    if tx.execute(FACTS, &[&machine.0, &facts]).await? > 0 {
        event(tx, machine.0).await?;
    }
    Ok(())
}

/// Records failing tools for a poll; tools that just stopped working emit one keeper notice. Call before `machine_seen`.
pub async fn machine_tools(
    tx: &Transaction<'_>,
    machine: MachineId,
    failing: &[FailingTool],
) -> Result<(), StoreError> {
    lock(tx).await?;
    let failing = serde_json::to_value(failing).expect("failures are strings and numbers");
    let Some(row) = tx.query_opt(FAILING, &[&machine.0, &failing]).await? else {
        return Ok(());
    };
    event(tx, machine.0).await?;
    let (name, keeper, began): (String, String, Value) = (row.get(0), row.get(1), row.get(2));
    if began.as_array().is_some_and(|tools| !tools.is_empty()) {
        let data = json!({"machine": name, "tools": began});
        notice_add(tx, &AgentId::new(keeper), Notice::ToolFailing(&data), None).await?;
    }
    Ok(())
}

pub async fn machine_remove(tx: &Transaction<'_>, machine: MachineId) -> Result<bool, StoreError> {
    lock(tx).await?;
    if tx.execute(REMOVE, &[&machine.0]).await? == 0 {
        return Ok(false);
    }
    event(tx, machine.0).await?;
    Ok(true)
}

pub async fn machine_by_token(
    tx: &Transaction<'_>,
    token: &str,
) -> Result<Option<MachineId>, StoreError> {
    Ok(tx
        .query_opt(BY_TOKEN, &[&token])
        .await?
        .map(|r| r.get(0))
        .map(MachineId))
}

pub async fn machine_ask(
    tx: &Transaction<'_>,
    name: &str,
    ask: Ask<'_>,
) -> Result<Asked, StoreError> {
    lock(tx).await?;
    let (action, target) = ask.row();
    let Some(row) = tx.query_opt(ASKED_OF, &[&name, &target]).await? else {
        return Ok(Asked::NoMachine);
    };
    let (machine, reported): (Uuid, bool) = (row.get(0), row.get(1));
    // Read after the lock, in the same transaction: a run cannot start or end on the node meanwhile.
    let running = goals::runs_running(tx)
        .await?
        .iter()
        .any(|(node, _)| *node == machine);
    match ask {
        Ask::Restart { .. } if running => return Ok(Asked::RunActive),
        Ask::SignIn { .. } if !reported => return Ok(Asked::NoTool),
        _ => {}
    }
    if !(tx
        .execute(ASK, &[&Uuid::new_v4(), &machine, &action, &target])
        .await?
        > 0)
    {
        return Ok(Asked::Open);
    }
    event(tx, machine).await?;
    Ok(Asked::Started)
}

pub async fn machine_ask_end(
    tx: &Transaction<'_>,
    name: &str,
    ask: Ask<'_>,
    state: &str,
) -> Result<bool, StoreError> {
    lock(tx).await?;
    let (action, target) = ask.row();
    let Some(machine) = tx
        .query_opt(END, &[&name, &action, &target, &state])
        .await?
        .map(|r| r.get(0))
    else {
        return Ok(false);
    };
    event(tx, machine).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::valid_code;

    #[test]
    fn code_validators_reject_malformed_codes() {
        let long = "a".repeat(65);
        for (code, ok) in [
            ("0123456789abcdef0123456789abcdef", true),
            ("code-1", true),
            ("", false),
            (long.as_str(), false),
            ("bad code", false),
            ("bad/code", false),
            ("bad\ncode", false),
        ] {
            assert_eq!(valid_code(code), ok, "{code:?}");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MachineId(pub Uuid);

/// A node change reaches clients as before the registry left the goals domain: source `goals`, kind `machine`
/// (`ChangeEvent` in docs/api/platform.yaml).
const EVENT: &str = "INSERT INTO public.events (source, kind, id) VALUES ('goals', 'machine', $1)";

/// Writers queue on the events lock before any row write, as every domain writer does.
async fn lock(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute(events::LOCK, &[]).await?;
    Ok(())
}

async fn event(tx: &Transaction<'_>, id: Uuid) -> Result<(), StoreError> {
    tx.execute(EVENT, &[&id.to_string()]).await?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct Machine {
    pub name: String,
    pub keeper: String,
    pub joined: bool,
    #[serde(rename = "seenAt")]
    pub seen_at: Option<i64>,
    pub cap: i32,
    pub running: i64,
    pub tools: Value,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub cpus: Option<i32>,
    pub memory: Option<i64>,
    pub steady: Option<bool>,
    #[serde(rename = "fastLink")]
    pub fast_link: Option<bool>,
    pub unconfined: Vec<String>,
    #[serde(rename = "userSetup")]
    pub user_setup: Vec<String>,
    pub gpus: Value,
}

/// The nodes the person has, each with how many runs are running on it and which GPUs they hold: `$1` and `$2`
/// name the node and the GPU of each running run (`goals::runs_running`).
const MACHINES: &str = "SELECT m.name, m.keeper, m.token_sha256 IS NOT NULL,
        floor(extract(epoch FROM m.seen_at))::bigint,
        coalesce((m.facts->>'slots')::int, 0),
        (SELECT count(*) FROM unnest($1::uuid[]) AS r(node) WHERE r.node = m.node_id),
        CASE WHEN jsonb_typeof(m.tools) = 'object' THEN (
            SELECT coalesce(json_agg(json_build_object(
                'name', k,
                'state', CASE WHEN m.failing ? k THEN 'failing' ELSE 'passing' END,
                'failure', CASE WHEN m.failing ? k THEN json_build_object(
                    'kind', m.failing->k->'kind', 'exitCode', m.failing->k->'exit_code',
                    'tail', m.failing->k->'tail', 'since', m.failing->k->'since') END,
                'signIn', (SELECT a.state FROM public.node_asks a
                           WHERE a.node_id = m.node_id AND a.action = 'sign-in' AND a.target = k
                             AND a.ended_at IS NOT NULL ORDER BY a.ended_at DESC LIMIT 1),
                'signingIn', EXISTS (SELECT 1 FROM public.node_asks a
                                     WHERE a.node_id = m.node_id AND a.action = 'sign-in' AND a.target = k
                                       AND a.ended_at IS NULL))
                ORDER BY k), '[]')
            FROM (SELECT jsonb_object_keys(m.tools) UNION SELECT jsonb_object_keys(m.failing)) AS named(k))
        ELSE '[]' END,
        m.facts->>'os', m.facts->>'arch', (m.facts->>'cpus')::int, (m.facts->>'memory')::bigint,
        (m.facts->>'steady')::boolean, (m.facts->>'fast_link')::boolean,
        ARRAY(SELECT jsonb_array_elements_text(
            CASE WHEN jsonb_typeof(m.facts->'unconfined') = 'array' THEN m.facts->'unconfined' ELSE '[]' END)),
        ARRAY(SELECT jsonb_array_elements_text(
            CASE WHEN jsonb_typeof(m.facts->'user_setup') = 'array' THEN m.facts->'user_setup' ELSE '[]' END)),
        (SELECT coalesce(json_agg(json_build_object(
                'index', g->'index', 'memory', g->'memory',
                'busy', EXISTS (SELECT 1 FROM unnest($1::uuid[], $2::bigint[]) AS r(node, gpu)
                                WHERE r.node = m.node_id AND r.gpu = (g->>'index')::bigint))
                ORDER BY (g->>'index')::bigint), '[]')
            FROM jsonb_array_elements(
                CASE WHEN jsonb_typeof(m.facts->'gpus') = 'array' THEN m.facts->'gpus' ELSE '[]' END) AS g)
    FROM public.nodes m WHERE m.removed_at IS NULL ORDER BY m.name";

pub async fn machines(tx: &Transaction<'_>) -> Result<Vec<Machine>, StoreError> {
    let (nodes, gpus): (Vec<Uuid>, Vec<Option<i64>>) =
        goals::runs_running(tx).await?.into_iter().unzip();
    let rows = tx.query(MACHINES, &[&nodes, &gpus]).await?;
    Ok(rows
        .iter()
        .map(|r| Machine {
            name: r.get(0),
            keeper: r.get(1),
            joined: r.get(2),
            seen_at: r.get(3),
            cap: r.get(4),
            running: r.get(5),
            tools: r.get(6),
            os: r.get(7),
            arch: r.get(8),
            cpus: r.get(9),
            memory: r.get(10),
            steady: r.get(11),
            fast_link: r.get(12),
            unconfined: r.get(13),
            user_setup: r.get(14),
            gpus: r.get(15),
        })
        .collect())
}
