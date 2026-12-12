use std::collections::{HashMap, HashSet};

use serde_json::Value;
use tokio_postgres::Client;

use crate::store::{AgentId, Store, StoreError};

const KNOWN: &str =
    "SELECT EXISTS (SELECT FROM world.agents WHERE agent_id = $1 AND deleted_at IS NULL)";

#[derive(Default)]
pub struct Levels {
    listed: Option<HashSet<String>>,
    efforts: HashMap<String, Vec<String>>,
}

impl Levels {
    pub fn read(listing: &Value) -> Self {
        let (mut listed, mut efforts) = (HashSet::new(), HashMap::new());
        for m in listing["data"].as_array().into_iter().flatten() {
            let Some(id) = m["id"].as_str() else { continue };
            listed.insert(id.to_owned());
            let lv: Vec<String> = m["reasoning_levels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| l.as_str().map(str::to_owned))
                .collect();
            if !lv.is_empty() {
                efforts.insert(id.to_owned(), lv);
            }
        }
        Self {
            listed: Some(listed),
            efforts,
        }
    }

    fn refusing(&self, model: &str, effort: &str) -> Option<&[String]> {
        self.efforts
            .get(model)
            .filter(|l| !l.iter().any(|x| x == effort))
            .map(Vec::as_slice)
    }

    fn unlisted(&self, model: &str) -> bool {
        self.listed.as_ref().is_some_and(|ids| !ids.contains(model))
    }
}

#[derive(Default)]
pub struct Settings<'a> {
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
    pub persona: Option<&'a str>,
    pub display_name: Option<&'a str>,
    pub specialty: Option<&'a str>,
    pub timezone: Option<&'a str>,
    pub workdir: Option<&'a str>,
    pub role: Option<&'a str>,
    pub color: Option<&'a str>,
    pub mcp_servers: Option<&'a str>,
}

impl<'a> Settings<'a> {
    pub fn parse(flags: &[&'a str]) -> Option<Self> {
        let mut s = Settings::default();
        for pair in flags.chunks(2) {
            let &[flag, value] = pair else { return None };
            let col = match flag {
                "--model" => &mut s.model,
                "--reasoning-effort" => &mut s.reasoning_effort,
                "--persona" => &mut s.persona,
                "--display-name" => &mut s.display_name,
                "--specialty" => &mut s.specialty,
                "--timezone" => &mut s.timezone,
                "--workdir" => &mut s.workdir,
                "--role" => &mut s.role,
                "--color" => &mut s.color,
                "--mcp-servers" => &mut s.mcp_servers,
                _ => return None,
            };
            *col = Some(value);
        }
        Some(s)
    }

    pub fn sets_model_or_effort(&self) -> bool {
        self.model.is_some() || self.reasoning_effort.is_some()
    }

    fn is_empty(&self) -> bool {
        let s = self;
        s.model.is_none()
            && s.reasoning_effort.is_none()
            && s.persona.is_none()
            && s.display_name.is_none()
            && s.specialty.is_none()
            && s.timezone.is_none()
            && s.workdir.is_none()
            && s.role.is_none()
            && s.color.is_none()
            && s.mcp_servers.is_none()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Apply {
    Upsert,
    Existing,
}

#[derive(Debug, thiserror::Error)]
pub enum Fault {
    #[error("the display name must not be empty")]
    EmptyName,
    #[error("the color must be # and six hexadecimal digits, as #1a2b3c")]
    Color,
    #[error("pg_timezone_names does not list the time zone {0}")]
    TimeZone(String),
    #[error("the gateway does not list the model {0}")]
    Unlisted(String),
    #[error("the model {model} does not take the reasoning effort {effort}; it takes {levels}")]
    Effort {
        model: String,
        effort: String,
        levels: String,
    },
    #[error("reasoning_effort must be one of none, minimal, low, medium, high, xhigh, max")]
    EffortWord,
    #[error("no agent has this id")]
    Missing,
}

impl Fault {
    pub fn field(&self) -> &'static str {
        match self {
            Fault::EmptyName => "display_name",
            Fault::Color => "color",
            Fault::TimeZone(_) => "timezone",
            Fault::Unlisted(_) => "model",
            Fault::Effort { .. } | Fault::EffortWord => "reasoning_effort",
            Fault::Missing => "agent",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SetError {
    #[error(transparent)]
    Fault(#[from] Fault),
    #[error(transparent)]
    Postgres(#[from] tokio_postgres::Error),
}

/// Whether the roster holds this agent. Asked in the agent's own scope, where the row of an agent is visible.
pub async fn known(store: &Store, agent: &AgentId) -> Result<bool, StoreError> {
    store
        .scoped(agent, async |tx| {
            Ok(tx.query_one(KNOWN, &[&agent.as_str()]).await?.get(0))
        })
        .await
}

pub struct Committed {
    pub event: bool,
}

pub async fn set(
    client: &mut Client,
    agent: &str,
    s: &Settings<'_>,
    levels: &Levels,
    apply: Apply,
) -> Result<Committed, SetError> {
    if s.display_name == Some("") {
        return Err(Fault::EmptyName.into());
    }
    if s.reasoning_effort.is_some_and(|e| {
        !matches!(
            e,
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        )
    }) {
        return Err(Fault::EffortWord.into());
    }
    if s.color.is_some_and(|c| {
        c.len() != 7 || !c.starts_with('#') || !c[1..].bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        return Err(Fault::Color.into());
    }
    let event = !s.is_empty();
    let tx = client.transaction().await?;
    if event {
        tx.execute(crate::events::LOCK, &[]).await?;
    }
    if let Some(zone) = s.timezone {
        let sql = "SELECT EXISTS (SELECT FROM pg_timezone_names WHERE name = $1)";
        if !tx.query_one(sql, &[&zone]).await?.get::<_, bool>(0) {
            return Err(Fault::TimeZone(zone.to_owned()).into());
        }
    }
    let upsert = apply == Apply::Upsert;
    if upsert {
        let sql =
            "INSERT INTO world.agents (agent_id) VALUES ($1) ON CONFLICT (agent_id) DO NOTHING";
        tx.execute(sql, &[&agent]).await?;
    }
    let servers: Option<Vec<&str>> = s.mcp_servers.map(|n| {
        n.split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .collect()
    });
    let sql = "UPDATE world.agents SET model = coalesce($2, model), reasoning_effort = coalesce($3, reasoning_effort),
        persona = coalesce($4, persona), display_name = coalesce($5, display_name), specialty = coalesce($6, specialty),
        timezone = coalesce($7, timezone), workdir = coalesce($8, workdir), role = coalesce($9, role),
        color = coalesce($10, color), mcp_servers = coalesce($11, mcp_servers)
        WHERE agent_id = $1 AND ($12 OR deleted_at IS NULL)";
    let changed = tx
        .execute(
            sql,
            &[
                &agent,
                &s.model,
                &s.reasoning_effort,
                &s.persona,
                &s.display_name,
                &s.specialty,
                &s.timezone,
                &s.workdir,
                &s.role,
                &s.color,
                &servers,
                &upsert,
            ],
        )
        .await?;
    if changed == 0 {
        return Err(Fault::Missing.into());
    }
    if s.sets_model_or_effort() {
        let sql = "SELECT model, reasoning_effort FROM world.agents WHERE agent_id = $1";
        let row = tx.query_one(sql, &[&agent]).await?;
        let (model, effort): (Option<&str>, &str) = (row.get(0), row.get(1));
        if let Some(model) = model {
            if levels.unlisted(model) {
                return Err(Fault::Unlisted(model.to_owned()).into());
            }
            if let Some(taken) = levels.refusing(model, effort) {
                return Err(Fault::Effort {
                    model: model.into(),
                    effort: effort.into(),
                    levels: taken.join(", "),
                }
                .into());
            }
        }
    }
    if event {
        let sql = "INSERT INTO public.events (source, kind, id) VALUES ('agents', 'agents', $1)";
        tx.execute(sql, &[&agent]).await?;
    }
    tx.commit().await?;
    Ok(Committed { event })
}

pub async fn list(client: &Client, levels: &Levels) -> Result<(), tokio_postgres::Error> {
    let sql = "SELECT agent_id, model, reasoning_effort FROM world.agents WHERE deleted_at IS NULL ORDER BY agent_id";
    for row in client.query(sql, &[]).await? {
        let (agent, model, effort): (&str, Option<&str>, &str) =
            (row.get(0), row.get(1), row.get(2));
        let mark = match model {
            Some(m) if levels.unlisted(m) => "\tnot listed by the gateway".to_owned(),
            Some(m) => levels.refusing(m, effort).map_or(String::new(), |t| {
                format!("\tnot taken by its model, which takes {}", t.join(", "))
            }),
            None => String::new(),
        };
        println!("{agent}\t{}\t{effort}{mark}", model.unwrap_or("-"));
    }
    Ok(())
}
