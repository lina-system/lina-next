//! Views (lina#26): a small tool an agent builds from the toolkit, kept in the Desk. A view is one definition file,
//! `<view id>/view.json`, that says which sources it shows, with which components, and which changes it offers. What
//! is entered lives in the sources, files of their own, so a revised definition never touches an entry. The core is
//! the only writer, and every open and every write asks [`Access`] anew: a definition grants nothing.

pub mod access;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::artifacts;
use crate::forge::{Author, Change, Forge, ForgeError, Git, Kept};

/// The file of a definition inside the view's folder.
pub const FILE: &str = "view.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRef {
    pub repo: String,
    pub path: String,
}

/// Who asks. An owner device reads every source and edits as the definition offers; an agent only as [`Access`] says.
#[derive(Clone, Copy, Debug)]
pub enum Actor<'a> {
    Owner,
    Agent(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Can {
    Read,
    Edit,
}

/// What Permissions allows an agent on one Desk file, asked at the time of each call. `born` is the commit that put
/// the file at its path: the answer is for that file, not for whatever is at the path.
pub trait Access: Sync {
    fn may(
        &self,
        agent: &str,
        file: &FileRef,
        born: &str,
        can: Can,
    ) -> impl Future<Output = bool> + Send;
    /// The core made this file for a view of this agent, which may read and edit it from now on.
    fn made(&self, agent: &str, file: &FileRef) -> impl Future<Output = ()> + Send;
}

/// One change to one `records` source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum Edit {
    Add {
        values: Map<String, Value>,
    },
    Set {
        record: String,
        values: Map<String, Value>,
    },
    Remove {
        record: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub version: String,
    /// The record as saved; `None` after a removal.
    pub record: Option<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Conflict {
    pub source: String,
    pub version: String,
    pub records: Vec<Value>,
    pub attempted: Edit,
}

#[derive(Debug, thiserror::Error)]
pub enum Refused {
    /// The toolkit has no such component, source, option or action.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// A definition or a value that is not well formed.
    #[error("invalid: {0}")]
    Invalid(String),
    #[error("not allowed")]
    /// `of` names the source the caller may not touch; `None` when it is the definition.
    NotAllowed { of: Option<String> },
    #[error("{} changed since it was read", .0.source)]
    Conflict(Box<Conflict>),
    #[error("the file of {0} is gone")]
    SourceMissing(String),
    /// The definition is not the one the caller read.
    #[error("the definition changed since it was read")]
    Stale { version: String },
    #[error("no view has this id")]
    UnknownView,
    #[error(transparent)]
    Forge(#[from] ForgeError),
}

/// A source as one caller may see it now.
#[derive(Clone, Debug, PartialEq)]
pub enum Shown {
    Records {
        version: String,
        records: Vec<Value>,
    },
    Files(Vec<ShownFile>),
    Denied,
    Missing,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShownFile {
    pub id: String,
    pub file: FileRef,
    /// `None` when the file is gone or the caller may not read it.
    pub version: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Opened {
    pub definition: Value,
    pub version: String,
    pub at: FileRef,
    pub sources: BTreeMap<String, Shown>,
    pub may_revise: bool,
    /// For each source, what this caller may do now: `read`, and the definition's actions when it may edit.
    pub can: BTreeMap<String, Vec<String>>,
}

/// A file's own name, the last part of its path.
fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

impl Shown {
    /// `placed` is false for a caller that was allowed files and not the view: it reads a file by its name, not by
    /// its place in the Desk.
    fn answer(&self, placed: bool) -> Value {
        match self {
            Shown::Records { version, records } => {
                json!({"state": "ok", "version": version, "records": records})
            }
            Shown::Files(files) => {
                let files: Vec<Value> = files
                    .iter()
                    .map(|f| {
                        if placed {
                            json!({"id": f.id, "repo": f.file.repo, "path": f.file.path, "version": f.version})
                        } else {
                            json!({"id": f.id, "name": file_name(&f.file.path), "version": f.version})
                        }
                    })
                    .collect();
                json!({"state": "ok", "files": files})
            }
            Shown::Denied => json!({"state": "denied"}),
            Shown::Missing => json!({"state": "missing"}),
        }
    }
}

impl Seen {
    /// What the agent's tool answers for an opened view.
    pub fn answer(&self) -> Value {
        match self {
            Seen::Whole(view) => view.answer(),
            Seen::Part(part) => {
                let sources: Map<String, Value> = part
                    .sources
                    .iter()
                    .map(|(name, source)| (name.clone(), source.answer(false)))
                    .collect();
                json!({
                    "id": part.id,
                    "title": part.title,
                    "part": part.definition,
                    "sources": sources,
                    "can": {"revise": false, "sources": part.can},
                })
            }
        }
    }
}

impl Opened {
    /// The view as `docs/api/goals.yaml` declares it, for the app and for the agent's tool alike.
    pub fn answer(&self) -> Value {
        let sources: Map<String, Value> = self
            .sources
            .iter()
            .map(|(name, source)| (name.clone(), source.answer(true)))
            .collect();
        json!({
            "definition": self.definition,
            "version": self.version,
            "at": self.at,
            "sources": sources,
            "can": {"revise": self.may_revise, "sources": self.can},
        })
    }
}

/// The view for an agent that was allowed some of its sources and not its definition: the parts of the definition
/// about those sources, and nothing of the rest.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub id: String,
    pub title: String,
    /// `sources`, `layout` and `actions`, cut down to the sources this caller may read.
    pub definition: Value,
    pub sources: BTreeMap<String, Shown>,
    pub can: BTreeMap<String, Vec<String>>,
}

/// What a caller gets of a view it opens.
#[derive(Clone, Debug, PartialEq)]
pub enum Seen {
    Whole(Opened),
    Part(Part),
}

/// Where a new view goes: the repository, and the goal whose folder holds it, if any.
#[derive(Clone, Debug)]
pub struct Place<'a> {
    pub repo: &'a str,
    pub goal: Option<Uuid>,
}

/// One edit as a screen or an agent sends it: the source, the version of it that was read, and an id made once for
/// the edit, so that sending it again writes nothing more.
#[derive(Clone, Debug)]
pub struct Write<'a> {
    pub source: &'a str,
    pub base: &'a str,
    pub request: &'a str,
    pub edit: Edit,
}

const MARK: u32 = 1;
/// The id of the one record of a `single` source.
const ONE: &str = "one";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    lina_view: u32,
    id: String,
    title: String,
    owner: String,
    goal: Option<Uuid>,
    sources: BTreeMap<String, Source>,
    layout: Vec<Component>,
    actions: BTreeMap<String, Vec<Action>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Source {
    Records {
        /// `None` only on the way in: the core gives a new source its own file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<FileRef>,
        /// Exactly one record, [`ONE`], that takes `set` alone: a choice is one value, so it is replaced in one write.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        single: bool,
        fields: BTreeMap<String, Field>,
    },
    Files {
        files: Vec<Item>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    id: String,
    repo: String,
    path: String,
}

impl Actor<'_> {
    /// The person, or the agent the view belongs to.
    fn holds(self, d: &Definition) -> bool {
        match self {
            Actor::Owner => true,
            Actor::Agent(agent) => agent == d.owner,
        }
    }
}

impl Source {
    /// The source as a caller reads it that was allowed it and not the view: what its records take, or its files by
    /// name. Not where it is kept in the Desk, and not the name of the source a field points into unless the caller
    /// reads that one too (`readable`).
    fn told(&self, readable: &BTreeMap<String, Shown>) -> Value {
        match self {
            Source::Records { single, fields, .. } => {
                let fields: Map<String, Value> = fields
                    .iter()
                    .map(|(key, field)| {
                        let mut told = json!(field);
                        if let Field::Item { of } | Field::Items { of } = field
                            && !readable.contains_key(of)
                            && let Some(told) = told.as_object_mut()
                        {
                            told.remove("of");
                        }
                        (key.clone(), told)
                    })
                    .collect();
                let mut told = json!({"kind": "records", "fields": fields});
                if *single {
                    told["single"] = json!(true);
                }
                told
            }
            Source::Files { files } => {
                let files: Vec<Value> = files
                    .iter()
                    .map(|item| json!({"id": item.id, "name": file_name(&item.path)}))
                    .collect();
                json!({"kind": "files", "files": files})
            }
        }
    }
}

impl Item {
    fn file(&self) -> FileRef {
        FileRef {
            repo: self.repo.clone(),
            path: self.path.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Field {
    Text,
    Number,
    Date,
    Bool,
    /// The value is stored, the label is shown: a renamed label keeps every stored value.
    Choice {
        options: Vec<Opt>,
    },
    /// The id of one item of a `files` source.
    Item {
        of: String,
    },
    /// Ids of items of a `files` source.
    Items {
        of: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Opt {
    value: String,
    label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Label {
    key: String,
    label: String,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Labels {
    #[default]
    Shown,
    Hidden,
}

/// The toolkit's components. A definition names nothing else: an unknown kind or option fails to parse.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Component {
    Collection {
        id: String,
        /// A name a person tells this component by, when two would look alike.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        source: String,
        fields: Vec<Label>,
        #[serde(default)]
        hide: Vec<String>,
    },
    Input {
        id: String,
        /// A name a person tells this component by, when two would look alike.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        source: String,
        fields: Vec<Label>,
    },
    Choice {
        id: String,
        /// A name a person tells this component by, when two would look alike.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        of: String,
        #[serde(default)]
        one: bool,
        source: String,
        key: String,
    },
    Preview {
        id: String,
        /// A name a person tells this component by, when two would look alike.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        of: String,
        #[serde(default)]
        labels: Labels,
    },
    Memo {
        id: String,
        /// A name a person tells this component by, when two would look alike.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        of: String,
        source: String,
        fields: Vec<Label>,
    },
    Status {
        id: String,
        /// A name a person tells this component by, when two would look alike.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        of: String,
        source: String,
        key: String,
        #[serde(default)]
        filter: bool,
    },
}

impl Component {
    /// The sources this component works on.
    fn sources(&self) -> Vec<&str> {
        match self {
            Component::Collection { source, .. }
            | Component::Input { source, .. }
            | Component::Status { source, .. } => vec![source],
            Component::Choice { of, source, .. } | Component::Memo { of, source, .. } => {
                vec![of, source]
            }
            Component::Preview { of, .. } => vec![of],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Add,
    Set,
    Remove,
}

impl Action {
    fn word(self) -> &'static str {
        match self {
            Action::Add => "add",
            Action::Set => "set",
            Action::Remove => "remove",
        }
    }
}

fn unsupported(at: &str, error: impl std::fmt::Display) -> Refused {
    Refused::Unsupported(format!("{at}: {error}"))
}

fn invalid(what: impl Into<String>) -> Refused {
    Refused::Invalid(what.into())
}

/// The entries of a section that holds one entry for each name. A section that is left out is empty, and one that
/// is there in another shape is refused: read as empty, a revision would take away what it meant to keep.
fn named<'a>(
    doc: &'a Map<String, Value>,
    section: &str,
) -> Result<Vec<(&'a String, &'a Value)>, Refused> {
    match doc.get(section) {
        None => Ok(Vec::new()),
        Some(Value::Object(entries)) => Ok(entries.iter().collect()),
        Some(_) => Err(invalid(format!(
            "{section} is an object with one entry for each name"
        ))),
    }
}

/// Reads a definition part by part, so a refusal names the part. `stored` is false for a definition on its way in,
/// which carries none of what the core sets (`lina_view`, `id`, `owner`, `goal`).
fn parse(value: &Value, stored: bool) -> Result<Definition, Refused> {
    let doc = value
        .as_object()
        .ok_or_else(|| invalid("a definition is an object"))?;
    let set_by_core = ["lina_view", "id", "owner", "goal"];
    for key in doc.keys() {
        let known = ["title", "sources", "layout", "actions"].contains(&key.as_str())
            || set_by_core.contains(&key.as_str());
        if !known {
            return Err(unsupported(key, "not a part of a view"));
        }
        if !stored && set_by_core.contains(&key.as_str()) {
            return Err(invalid(format!("{key} is set by the core")));
        }
    }
    let title = doc
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if title.is_empty() {
        return Err(invalid("a view needs a title"));
    }
    let mut sources = BTreeMap::new();
    for (name, source) in named(doc, "sources")? {
        // The name is part of the path of the file the core makes for a new source.
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if name.is_empty() || name.len() > 64 || !name.chars().all(plain) {
            return Err(invalid(format!(
                "sources.{name}: a source's name is letters, digits, - and _"
            )));
        }
        let at = format!("sources.{name}");
        sources.insert(
            name.clone(),
            serde_json::from_value(source.clone()).map_err(|e| unsupported(&at, e))?,
        );
    }
    let mut layout = Vec::new();
    let parts = match doc.get("layout") {
        None => &[][..],
        Some(Value::Array(parts)) => parts,
        Some(_) => return Err(invalid("layout is a list of components")),
    };
    for (n, part) in parts.iter().enumerate() {
        let at = format!("layout[{n}]");
        layout.push(serde_json::from_value(part.clone()).map_err(|e| unsupported(&at, e))?);
    }
    let mut actions = BTreeMap::new();
    for (name, offered) in named(doc, "actions")? {
        let at = format!("actions.{name}");
        actions.insert(
            name.clone(),
            serde_json::from_value(offered.clone()).map_err(|e| unsupported(&at, e))?,
        );
    }
    let text = |key: &str| {
        doc.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let goal = match doc.get("goal") {
        None | Some(Value::Null) => None,
        Some(goal) => {
            Some(serde_json::from_value(goal.clone()).map_err(|_| invalid("goal is not an id"))?)
        }
    };
    let definition = Definition {
        lina_view: MARK,
        id: text("id"),
        title: title.to_owned(),
        owner: text("owner"),
        goal,
        sources,
        layout,
        actions,
    };
    if stored && doc.get("lina_view") != Some(&Value::from(MARK)) {
        return Err(unsupported("lina_view", "this core reads version 1"));
    }
    check(&definition)?;
    Ok(definition)
}

impl Definition {
    fn fields(&self, source: &str) -> Option<&BTreeMap<String, Field>> {
        match self.sources.get(source)? {
            Source::Records { fields, .. } => Some(fields),
            Source::Files { .. } => None,
        }
    }
    fn items(&self, source: &str) -> Option<&[Item]> {
        match self.sources.get(source)? {
            Source::Files { files } => Some(files),
            Source::Records { .. } => None,
        }
    }
    fn folder(&self) -> String {
        match self.goal {
            Some(goal) => format!("{goal}/{}", self.id),
            None => format!("views/{}", self.id),
        }
    }
}

/// Every name a component, an action or a field uses is declared in the definition.
fn check(d: &Definition) -> Result<(), Refused> {
    let mut ids = std::collections::BTreeSet::new();
    let collections: Vec<&str> = d
        .layout
        .iter()
        .filter_map(|c| match c {
            Component::Collection { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    for part in &d.layout {
        let (id, source, keys, of): (&str, Option<&str>, Vec<&str>, Option<&str>) = match part {
            Component::Collection {
                id,
                source,
                fields,
                hide,
                ..
            } => {
                let mut keys: Vec<&str> = fields.iter().map(|f| f.key.as_str()).collect();
                keys.extend(hide.iter().map(String::as_str));
                (id, Some(source), keys, None)
            }
            Component::Input {
                id, source, fields, ..
            } => (
                id,
                Some(source),
                fields.iter().map(|f| f.key.as_str()).collect(),
                None,
            ),
            Component::Memo {
                id,
                of,
                source,
                fields,
                ..
            } => (
                id,
                Some(source),
                fields.iter().map(|f| f.key.as_str()).collect(),
                Some(of),
            ),
            Component::Choice {
                id,
                of,
                source,
                key,
                ..
            } => (id, Some(source), vec![key.as_str()], Some(of)),
            Component::Preview { id, of, .. } => (id, None, Vec::new(), Some(of)),
            Component::Status {
                id,
                of,
                source,
                key,
                ..
            } => {
                if !collections.contains(&of.as_str()) {
                    return Err(invalid(format!(
                        "{id}: {of} is not a collection of this view"
                    )));
                }
                (id, Some(source), vec![key.as_str()], None)
            }
        };
        if id.is_empty() || !ids.insert(id) {
            return Err(invalid(format!(
                "each component needs an id of its own: {id:?}"
            )));
        }
        if let Some(of) = of
            && d.items(of).is_none()
        {
            return Err(invalid(format!(
                "{id}: {of} is not a files source of this view"
            )));
        }
        if let Some(source) = source {
            let fields = d.fields(source).ok_or_else(|| {
                invalid(format!(
                    "{id}: {source} is not a records source of this view"
                ))
            })?;
            if let Some(key) = keys.iter().find(|k| !fields.contains_key(**k)) {
                return Err(invalid(format!("{id}: {source} has no field {key}")));
            }
        }
        let typed = |source: &str, key: &str| d.fields(source).and_then(|f| f.get(key)).cloned();
        match part {
            Component::Choice {
                id,
                of,
                one,
                source,
                key,
                ..
            } => {
                let fits = match typed(source, key) {
                    Some(Field::Item { of: items }) => *one && items == *of,
                    Some(Field::Items { of: items }) => !*one && items == *of,
                    _ => false,
                };
                let single = matches!(
                    d.sources.get(source),
                    Some(Source::Records { single: true, .. })
                );
                if !fits || !single {
                    return Err(invalid(format!(
                        "{id}: a choice is kept in one field of a single source, an item of {of} when one is true and items otherwise"
                    )));
                }
            }
            Component::Status {
                id, source, key, ..
            } if !matches!(typed(source, key), Some(Field::Choice { .. })) => {
                return Err(invalid(format!("{id}: {key} is not a choice field")));
            }
            _ => {}
        }
    }
    for (name, source) in &d.sources {
        match source {
            Source::Records { fields, .. } => {
                for (key, field) in fields {
                    if key == "id" {
                        return Err(invalid(format!("{name}: id is the record's own")));
                    }
                    if let Field::Item { of } | Field::Items { of } = field
                        && d.items(of).is_none()
                    {
                        return Err(invalid(format!(
                            "{name}.{key}: {of} is not a files source of this view"
                        )));
                    }
                }
            }
            Source::Files { files } => {
                let mut seen = std::collections::BTreeSet::new();
                if let Some(twice) = files
                    .iter()
                    .find(|f| f.id.is_empty() || !seen.insert(&f.id))
                {
                    return Err(invalid(format!(
                        "{name}: each file needs an id of its own: {:?}",
                        twice.id
                    )));
                }
            }
        }
    }
    for (name, offered) in &d.actions {
        match d.sources.get(name) {
            Some(Source::Records { single, .. }) => {
                if *single && offered.iter().any(|a| *a != Action::Set) {
                    return Err(unsupported(
                        &format!("actions.{name}"),
                        "a single source takes set alone",
                    ));
                }
            }
            _ => {
                return Err(unsupported(
                    &format!("actions.{name}"),
                    "only a records source takes changes",
                ));
            }
        }
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A version names the file, by its path and the commit that put it there, and then its content, by the forge's
/// version of the bytes. So the version of one file never passes for another's: not for a file elsewhere with the
/// same bytes, and not for one that later took its path with the same bytes.
fn version_of(file: &FileRef, born: &str, content: &str) -> String {
    format!("{}.{content}", file_id(file, born))
}

/// The name of a file itself, whatever its content: its path and the commit that put it there.
pub fn file_id(file: &FileRef, born: &str) -> String {
    let named = format!("{}\0{}\0{born}", file.repo, file.path);
    hex(&artifacts::sha256(named.as_bytes())[..8])
}

fn version(file: &FileRef, now: &Kept) -> String {
    version_of(file, &now.born, &now.version)
}

/// The file a version names, whatever its content.
fn file_of(version: &str) -> Option<&str> {
    version.split_once('.').map(|(file, _)| file)
}

fn pretty(value: &impl Serialize) -> Vec<u8> {
    let mut bytes =
        serde_json::to_vec_pretty(value).expect("a definition and its records are plain JSON");
    bytes.push(b'\n');
    bytes
}

fn agent_author(agent: &str) -> Author {
    Author {
        name: agent.to_owned(),
        email: agent.to_owned(),
    }
}

async fn current(forge: &Git, file: &FileRef) -> Result<Option<Kept>, ForgeError> {
    forge.kept(&file.repo, &file.path).await
}

/// Whether this is how the core writes a view's id.
pub fn valid_id(id: &str) -> bool {
    id.strip_prefix("view_")
        .is_some_and(|hex| hex.len() == 12 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

struct Held {
    at: FileRef,
    now: Kept,
    definition: Definition,
}

impl Held {
    fn version(&self) -> String {
        version(&self.at, &self.now)
    }
}

/// Finds a view by its id in the repositories of the Desk: the id stays when the folder moves between them.
async fn load(forge: &Git, repos: &[&str], id: &str) -> Result<Held, Refused> {
    if !valid_id(id) {
        return Err(Refused::UnknownView);
    }
    let suffix = format!("/{id}/{FILE}");
    for repo in repos {
        if let Some(now) = forge.kept_ending(repo, &suffix).await?.into_iter().next() {
            let value = serde_json::from_slice(&now.bytes)
                .map_err(|e| invalid(format!("{}: {e}", now.path)))?;
            let at = FileRef {
                repo: (*repo).to_owned(),
                path: now.path.clone(),
            };
            return Ok(Held {
                definition: parse(&value, true)?,
                at,
                now,
            });
        }
    }
    Err(Refused::UnknownView)
}

/// The view cut down to the sources a caller may read: those sources, the components that work on them alone, and
/// their actions. `None` when it may read none, so the view is not there for it.
fn part(d: &Definition, (mut sources, can): Sources) -> Option<Part> {
    for shown in sources.values_mut() {
        if let Shown::Files(files) = shown {
            files.retain(|file| file.version.is_some());
        }
    }
    sources.retain(|_, shown| matches!(shown, Shown::Records { .. } | Shown::Files(_)));
    if sources.is_empty() {
        return None;
    }
    let mut cut = d.clone();
    cut.sources.retain(|name, _| sources.contains_key(name));
    for (name, source) in &mut cut.sources {
        if let (Source::Files { files }, Shown::Files(shown)) = (source, &sources[name]) {
            files.retain(|item| shown.iter().any(|file| file.id == item.id));
        }
    }
    cut.actions.retain(|name, _| sources.contains_key(name));
    cut.layout
        .retain(|c| c.sources().iter().all(|name| sources.contains_key(*name)));
    let collections: Vec<String> = cut
        .layout
        .iter()
        .filter_map(|c| match c {
            Component::Collection { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    cut.layout
        .retain(|c| !matches!(c, Component::Status { of, .. } if !collections.contains(of)));
    let told: Map<String, Value> = cut
        .sources
        .iter()
        .map(|(name, source)| (name.clone(), source.told(&sources)))
        .collect();
    Some(Part {
        definition: json!({"sources": told, "layout": cut.layout, "actions": cut.actions}),
        id: cut.id,
        title: cut.title,
        sources,
        can,
    })
}

/// One view in a listing of the Desk's views.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Listed {
    pub id: String,
    pub title: String,
    pub owner: String,
    pub goal: Option<Uuid>,
    pub repo: String,
    pub path: String,
    pub version: String,
}

/// Every view the repositories hold, for an owner device. A definition this core cannot read is left out.
pub async fn list(forge: &Git, repos: &[&str]) -> Result<Vec<Listed>, ForgeError> {
    let suffix = format!("/{FILE}");
    let mut views = Vec::new();
    for repo in repos {
        for now in forge.kept_ending(repo, &suffix).await? {
            let read = serde_json::from_slice(&now.bytes)
                .ok()
                .and_then(|v| parse(&v, true).ok());
            let Some(d) = read.filter(|d| now.path.ends_with(&format!("/{}/{FILE}", d.id))) else {
                continue;
            };
            let at = FileRef {
                repo: (*repo).to_owned(),
                path: now.path.clone(),
            };
            views.push(Listed {
                version: version(&at, &now),
                id: d.id,
                title: d.title,
                owner: d.owner,
                goal: d.goal,
                repo: at.repo,
                path: at.path,
            });
        }
    }
    Ok(views)
}

fn records_of(source: &str, bytes: &[u8]) -> Result<Vec<Value>, Refused> {
    let records: Vec<Value> = serde_json::from_slice(bytes)
        .map_err(|_| invalid(format!("the file of {source} is not a list of records")))?;
    if records
        .iter()
        .any(|r| r.get("id").and_then(Value::as_str).is_none())
    {
        return Err(invalid(format!("a record of {source} has no id")));
    }
    // A change names one record by its id, so an id on two records would let one change reach both.
    let mut ids = std::collections::BTreeSet::new();
    if let Some(twice) = records
        .iter()
        .filter_map(|r| r["id"].as_str())
        .find(|id| !ids.insert(*id))
    {
        return Err(invalid(format!(
            "two records of {source} share the id {twice:?}"
        )));
    }
    Ok(records)
}

async fn may(access: &impl Access, actor: Actor<'_>, file: &FileRef, born: &str, can: Can) -> bool {
    match actor {
        Actor::Owner => true,
        Actor::Agent(agent) => access.may(agent, file, born, can).await,
    }
}

type Sources = (BTreeMap<String, Shown>, BTreeMap<String, Vec<String>>);

/// Each source as this caller may see it now, and what the caller may do with it.
async fn read_sources(
    forge: &Git,
    access: &impl Access,
    actor: Actor<'_>,
    held: &Held,
) -> Result<Sources, Refused> {
    let (mut sources, mut can) = (BTreeMap::new(), BTreeMap::new());
    // Only who the view belongs to learns that a file is gone: to anyone else it is as any file it may not read.
    let gone = if actor.holds(&held.definition) {
        Shown::Missing
    } else {
        Shown::Denied
    };
    for (name, source) in &held.definition.sources {
        match source {
            Source::Records { file, .. } => {
                let file = file
                    .as_ref()
                    .expect("a stored records source names its file");
                let Some(now) = current(forge, file).await? else {
                    sources.insert(name.clone(), gone.clone());
                    continue;
                };
                if !may(access, actor, file, &now.born, Can::Read).await {
                    sources.insert(name.clone(), Shown::Denied);
                    continue;
                }
                let mut allowed = vec!["read".to_owned()];
                if may(access, actor, file, &now.born, Can::Edit).await {
                    let offered = held.definition.actions.get(name).into_iter().flatten();
                    allowed.extend(offered.map(|a| a.word().to_owned()));
                }
                can.insert(name.clone(), allowed);
                sources.insert(
                    name.clone(),
                    Shown::Records {
                        version: version(file, &now),
                        records: records_of(name, &now.bytes)?,
                    },
                );
            }
            Source::Files { files } => {
                let mut shown = Vec::new();
                for item in files {
                    let file = item.file();
                    let now = current(forge, &file).await?;
                    let read = match &now {
                        Some(now) => may(access, actor, &file, &now.born, Can::Read).await,
                        None => gone == Shown::Missing,
                    };
                    shown.push((
                        read,
                        ShownFile {
                            id: item.id.clone(),
                            version: now.filter(|_| read).map(|now| version(&file, &now)),
                            file,
                        },
                    ));
                }
                if !shown.is_empty() && shown.iter().all(|(read, _)| !read) {
                    sources.insert(name.clone(), Shown::Denied);
                    continue;
                }
                can.insert(name.clone(), vec!["read".to_owned()]);
                sources.insert(
                    name.clone(),
                    Shown::Files(shown.into_iter().map(|(_, f)| f).collect()),
                );
            }
        }
    }
    Ok((sources, can))
}

async fn show(
    forge: &Git,
    access: &impl Access,
    actor: Actor<'_>,
    held: Held,
) -> Result<Opened, Refused> {
    let (sources, can) = read_sources(forge, access, actor, &held).await?;
    Ok(Opened {
        may_revise: matches!(actor, Actor::Agent(agent) if agent == held.definition.owner),
        definition: serde_json::to_value(&held.definition).expect("a definition is plain JSON"),
        version: held.version(),
        at: held.at,
        sources,
        can,
    })
}

/// Gives each new records source a file of its own, and checks every file the agent binds anew: the agent may read
/// it, and a file that is not there is one it may not read. Returns the files to write with the definition. The core never guesses a binding: a path
/// that is taken is refused, and a source that lost its file stays unbound until a definition names one.
async fn bind(
    forge: &Git,
    access: &impl Access,
    agent: &str,
    repo: &str,
    definition: &mut Definition,
    before: Option<&Definition>,
) -> Result<Vec<(FileRef, Vec<u8>)>, Refused> {
    let folder = definition.folder();
    let mut new = Vec::new();
    for (name, source) in &mut definition.sources {
        let was = before.and_then(|b| b.sources.get(name));
        let denied = || Refused::NotAllowed {
            of: Some(name.clone()),
        };
        match source {
            Source::Records {
                file: file @ None,
                single,
                ..
            } => {
                let own = FileRef {
                    repo: repo.to_owned(),
                    path: format!("{folder}/data/{name}.json"),
                };
                if current(forge, &own).await?.is_some() {
                    return Err(invalid(format!(
                        "{name}: {} is taken, name the file to bind",
                        own.path
                    )));
                }
                let first = if *single {
                    vec![json!({"id": ONE})]
                } else {
                    Vec::new()
                };
                new.push((own.clone(), pretty(&first)));
                *file = Some(own);
            }
            Source::Records {
                file: Some(file),
                single,
                ..
            } => {
                // A binding that stays needs no new look, unless the source becomes a single one: then what the
                // file holds must be that one record.
                let stays = |f: &FileRef, held: bool| f == file && (held || !*single);
                if matches!(was, Some(Source::Records { file: Some(f), single: held, .. }) if stays(f, *held))
                {
                    continue;
                }
                let Some(now) = current(forge, file).await? else {
                    return Err(denied());
                };
                if !access.may(agent, file, &now.born, Can::Read).await {
                    return Err(denied());
                }
                let records = records_of(name, &now.bytes)?;
                if *single && !(records.len() == 1 && records[0]["id"] == ONE) {
                    return Err(invalid(format!(
                        "{name}: a single source holds the one record {ONE:?}"
                    )));
                }
            }
            Source::Files { files } => {
                for item in files.iter() {
                    let file = item.file();
                    if matches!(was, Some(Source::Files { files }) if files.iter().any(|i| i.file() == file))
                    {
                        continue;
                    }
                    let Some(now) = current(forge, &file).await? else {
                        return Err(denied());
                    };
                    if !access.may(agent, &file, &now.born, Can::Read).await {
                        return Err(denied());
                    }
                }
            }
        }
    }
    Ok(new)
}

/// Writes a new view: its definition and the files of its new sources in one commit. The paths of the new files are
/// looked at and written under the forge's one lock for writes, so a file saved in between is never written over.
async fn create(
    forge: &Git,
    access: &impl Access,
    agent: &str,
    repo: &str,
    mut definition: Definition,
) -> Result<Opened, Refused> {
    let writes = forge.lock().await;
    let new = bind(forge, access, agent, repo, &mut definition, None).await?;
    let at = FileRef {
        repo: repo.to_owned(),
        path: format!("{}/{FILE}", definition.folder()),
    };
    let mut files = vec![(at.path.clone(), pretty(&definition))];
    files.extend(
        new.iter()
            .map(|(file, bytes)| (file.path.clone(), bytes.clone())),
    );
    let message = format!("Make the view {}", definition.title);
    let by = agent_author(agent);
    forge
        .commit_held(&writes, repo, Change::Write(&files), &by, &message)
        .await?;
    drop(writes);
    access.made(agent, &at).await;
    for (file, _) in &new {
        access.made(agent, file).await;
    }
    let now = current(forge, &at).await?.ok_or(Refused::UnknownView)?;
    let held = Held {
        at,
        now,
        definition,
    };
    show(forge, access, Actor::Agent(agent), held).await
}

fn new_id() -> String {
    format!("view_{}", &Uuid::new_v4().simple().to_string()[..12])
}

/// An agent makes a view from a definition that names components, sources and actions of the toolkit alone.
pub async fn make(
    forge: &Git,
    access: &impl Access,
    agent: &str,
    place: &Place<'_>,
    definition: &Value,
) -> Result<Opened, Refused> {
    let mut definition = parse(definition, false)?;
    definition.id = new_id();
    definition.owner = agent.to_owned();
    definition.goal = place.goal;
    create(forge, access, agent, place.repo, definition).await
}

/// The view as this caller may see it now: whole for a caller that may read its definition, and for an agent that
/// was allowed some of its sources alone, the part about those. A caller with neither learns nothing of it.
pub async fn open(
    forge: &Git,
    access: &impl Access,
    actor: Actor<'_>,
    repos: &[&str],
    id: &str,
) -> Result<Seen, Refused> {
    let held = load(forge, repos, id).await?;
    if may(access, actor, &held.at, &held.now.born, Can::Read).await {
        return show(forge, access, actor, held).await.map(Seen::Whole);
    }
    let sources = read_sources(forge, access, actor, &held).await?;
    part(&held.definition, sources)
        .map(Seen::Part)
        .ok_or(Refused::UnknownView)
}

/// The owning agent alone, when it may still read its definition.
async fn owned<'a>(
    access: &impl Access,
    actor: Actor<'a>,
    held: &Held,
) -> Result<&'a str, Refused> {
    if !may(access, actor, &held.at, &held.now.born, Can::Read).await {
        return Err(Refused::UnknownView);
    }
    match actor {
        Actor::Agent(agent) if agent == held.definition.owner => Ok(agent),
        _ => Err(Refused::NotAllowed { of: None }),
    }
}

/// The owning agent replaces the definition. No file of a source is written: what was entered stays as it is, also
/// under a field the new definition no longer shows.
pub async fn revise(
    forge: &Git,
    access: &impl Access,
    actor: Actor<'_>,
    repos: &[&str],
    id: &str,
    base: &str,
    definition: &Value,
) -> Result<Opened, Refused> {
    // The definition, the files the revision binds and the paths of its new sources are looked at under the same
    // lock the commit is made under, so nothing saved in between is bound unseen or written over.
    let writes = forge.lock().await;
    let held = load(forge, repos, id).await?;
    let agent = owned(access, actor, &held).await?;
    let mut next = parse(definition, true)?;
    let was = &held.definition;
    if (&next.id, &next.owner, next.goal) != (&was.id, &was.owner, was.goal) {
        return Err(invalid("id, owner and goal are set by the core"));
    }
    let version = held.version();
    if version != base {
        return Err(Refused::Stale { version });
    }
    let new = bind(forge, access, agent, &held.at.repo, &mut next, Some(was)).await?;
    let mut files = vec![(held.at.path.clone(), pretty(&next))];
    files.extend(
        new.iter()
            .map(|(file, bytes)| (file.path.clone(), bytes.clone())),
    );
    let message = format!("Revise the view {}", next.title);
    forge
        .commit_held(
            &writes,
            &held.at.repo,
            Change::Write(&files),
            &agent_author(agent),
            &message,
        )
        .await?;
    let now = current(forge, &held.at)
        .await?
        .ok_or(Refused::UnknownView)?;
    drop(writes);
    for (file, _) in &new {
        access.made(agent, file).await;
    }
    let held = Held {
        at: held.at,
        now,
        definition: next,
    };
    show(forge, access, actor, held).await
}

/// A value fits its field's declaration. `null` clears a field.
fn fits(
    d: &Definition,
    source: &str,
    key: &str,
    field: &Field,
    value: &Value,
) -> Result<(), Refused> {
    let item = |of: &str, id: &Value| {
        let items = d.items(of).unwrap_or_default();
        id.as_str()
            .is_some_and(|id| items.iter().any(|i| i.id == id))
    };
    let ok = match (field, value) {
        (_, Value::Null) => true,
        (Field::Text, Value::String(_))
        | (Field::Number, Value::Number(_))
        | (Field::Bool, Value::Bool(_)) => true,
        (Field::Date, Value::String(day)) => {
            chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").is_ok()
        }
        (Field::Choice { options }, Value::String(v)) => options.iter().any(|o| o.value == *v),
        (Field::Item { of }, id) => item(of, id),
        (Field::Items { of }, Value::Array(ids)) => ids.iter().all(|id| item(of, id)),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(invalid(format!("{source}.{key} does not take {value}")))
    }
}

fn record_id(request: &str) -> String {
    format!("r_{}", hex(&artifacts::sha256(request.as_bytes())[..6]))
}

/// One change to one records source, written only when the source is still the file and the content the caller
/// read. The definition and the file are read, the access asked and the change written under the forge's one lock
/// for writes, so the definition that offers the change and the file that is allowed are the ones in force when it
/// is written.
pub async fn edit(
    forge: &Git,
    access: &impl Access,
    actor: Actor<'_>,
    by: &Author,
    repos: &[&str],
    id: &str,
    write: Write<'_>,
) -> Result<Saved, Refused> {
    let writes = forge.lock().await;
    let held = load(forge, repos, id).await?;
    let (d, name) = (&held.definition, write.source);
    let whole = may(access, actor, &held.at, &held.now.born, Can::Read).await;
    let source = d.sources.get(name);
    // To a caller that may not read the definition, a source it may not read is no more there than the view.
    if !whole {
        let read = match source {
            Some(Source::Records {
                file: Some(file), ..
            }) => match current(forge, file).await? {
                Some(now) => may(access, actor, file, &now.born, Can::Read).await,
                None => false,
            },
            _ => false,
        };
        if !read {
            return Err(Refused::UnknownView);
        }
    }
    let Some(Source::Records {
        file: Some(file),
        single,
        fields,
    }) = source
    else {
        return Err(unsupported(name, "not a records source of this view"));
    };
    let (action, values) = match &write.edit {
        Edit::Add { values } => (Action::Add, Some(values)),
        Edit::Set { values, .. } => (Action::Set, Some(values)),
        Edit::Remove { .. } => (Action::Remove, None),
    };
    if !d
        .actions
        .get(name)
        .is_some_and(|offered| offered.contains(&action))
    {
        return Err(unsupported(
            name,
            format!("the view offers no {}", action.word()),
        ));
    }
    for (key, value) in values.into_iter().flatten() {
        let field = fields
            .get(key)
            .ok_or_else(|| invalid(format!("{name} has no field {key}")))?;
        fits(d, name, key, field, value)?;
    }

    let denied = || Refused::NotAllowed {
        of: Some(name.to_owned()),
    };
    let Some(read) = current(forge, file).await? else {
        return Err(if actor.holds(d) {
            Refused::SourceMissing(name.to_owned())
        } else {
            denied()
        });
    };
    if !may(access, actor, file, &read.born, Can::Edit).await {
        return Err(denied());
    }
    let mut records = records_of(name, &read.bytes)?;
    let now = version(file, &read);
    // Another file took the path: nothing an old screen sends is for it, neither a new edit nor one sent again.
    if file_of(write.base) != file_of(&now) {
        return Err(Refused::Conflict(Box::new(Conflict {
            source: name.to_owned(),
            version: now,
            records,
            attempted: write.edit,
        })));
    }
    let at = |records: &[Value], id: &str| records.iter().position(|r| r["id"] == id);
    let applied = |values: &Map<String, Value>, record: &Value| {
        values.iter().all(|(k, v)| record.get(k) == Some(v))
    };
    // An edit that is sent again finds itself applied and writes nothing more.
    let (target, done) = match &write.edit {
        Edit::Add { .. } => {
            let id = record_id(write.request);
            let found = at(&records, &id);
            (id, found.map(|n| Some(records[n].clone())))
        }
        Edit::Set { record, values } => {
            let found = at(&records, record).filter(|n| applied(values, &records[*n]));
            (record.clone(), found.map(|n| Some(records[n].clone())))
        }
        Edit::Remove { record } => (
            record.clone(),
            at(&records, record).is_none().then_some(None),
        ),
    };
    if let Some(record) = done {
        return Ok(Saved {
            version: now,
            record,
        });
    }
    if now != write.base {
        return Err(Refused::Conflict(Box::new(Conflict {
            source: name.to_owned(),
            version: now,
            records,
            attempted: write.edit,
        })));
    }
    let record = match &write.edit {
        Edit::Add { values } => {
            let mut record = values.clone();
            record.insert("id".to_owned(), Value::from(target));
            records.push(Value::Object(record));
            records.last().cloned()
        }
        Edit::Set { values, .. } => {
            let n = at(&records, &target)
                .ok_or_else(|| invalid(format!("{name} has no record {target}")))?;
            let record = records[n].as_object_mut().expect("a record is an object");
            record.extend(values.clone());
            Some(records[n].clone())
        }
        Edit::Remove { .. } => {
            records.retain(|r| r["id"] != *target);
            None
        }
    };
    debug_assert!(!*single || records.len() == 1);
    let message = format!("{}: {} {name}", d.title, action.word());
    let (repo, path, was) = (&file.repo, &file.path, Some(read.version.as_str()));
    let (_, content) = forge
        .replace_held(&writes, repo, path, pretty(&records), was, by, &message)
        .await?;
    Ok(Saved {
        version: version_of(file, &read.born, &content),
        record,
    })
}

/// A new view with the behaviour of another: its layout, fields and actions. Its records sources start as new empty
/// files, its files sources start empty, and nothing the old view could reach comes along.
pub async fn reuse(
    forge: &Git,
    access: &impl Access,
    agent: &str,
    repos: &[&str],
    id: &str,
    place: &Place<'_>,
) -> Result<Opened, Refused> {
    let held = load(forge, repos, id).await?;
    if !access.may(agent, &held.at, &held.now.born, Can::Read).await {
        return Err(Refused::UnknownView);
    }
    let mut definition = held.definition;
    definition.id = new_id();
    definition.owner = agent.to_owned();
    definition.goal = place.goal;
    for source in definition.sources.values_mut() {
        match source {
            Source::Records { file, .. } => *file = None,
            Source::Files { files } => files.clear(),
        }
    }
    create(forge, access, agent, place.repo, definition).await
}

/// The owning agent removes the definition. Its sources stay where they are.
pub async fn remove(
    forge: &Git,
    access: &impl Access,
    actor: Actor<'_>,
    repos: &[&str],
    id: &str,
    base: &str,
) -> Result<(), Refused> {
    let writes = forge.lock().await;
    let held = load(forge, repos, id).await?;
    let agent = owned(access, actor, &held).await?;
    let version = held.version();
    if version != base {
        return Err(Refused::Stale { version });
    }
    let files = [(held.at.path.clone(), held.now.bytes)];
    let message = format!("Remove the view {}", held.definition.title);
    let by = agent_author(agent);
    forge
        .commit_held(
            &writes,
            &held.at.repo,
            Change::Remove(&files),
            &by,
            &message,
        )
        .await?;
    Ok(())
}
