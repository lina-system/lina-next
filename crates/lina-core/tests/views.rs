//! Views (lina#26): made, opened, revised, edited, reused and removed through the core on a real forge.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

use lina_core::forge::{Author, Change, Forge, Git};
use lina_core::views::{
    self, Access, Actor, Can, Edit, FileRef, Opened, Place, Refused, Seen, Shown, Write,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const REPOS: [&str; 2] = ["inbox", "album"];

/// What the owner allowed, as Permissions would answer it at the time of a call.
#[derive(Default)]
struct Allowed(Mutex<HashSet<(String, FileRef2, bool)>>);
type FileRef2 = (String, String);

impl Allowed {
    fn allow(&self, agent: &str, file: &FileRef, can: Can) {
        let key = (file.repo.clone(), file.path.clone());
        self.0
            .lock()
            .unwrap()
            .insert((agent.to_owned(), key, can == Can::Edit));
    }
    fn revoke(&self, agent: &str, file: &FileRef) {
        self.0.lock().unwrap().retain(|(a, (repo, path), _)| {
            !(a == agent && *repo == file.repo && *path == file.path)
        });
    }
    fn count(&self, agent: &str) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(a, _, _)| a == agent)
            .count()
    }
}

impl Access for Allowed {
    async fn may(&self, agent: &str, file: &FileRef, _born: &str, can: Can) -> bool {
        let key = (file.repo.clone(), file.path.clone());
        let held = self.0.lock().unwrap();
        held.contains(&(agent.to_owned(), key.clone(), true))
            || (can == Can::Read && held.contains(&(agent.to_owned(), key, false)))
    }
    async fn made(&self, agent: &str, file: &FileRef) {
        self.allow(agent, file, Can::Edit);
    }
}

struct Desk {
    forge: Git,
    dir: PathBuf,
    allowed: Allowed,
}

fn git(dir: &PathBuf, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap()
}

impl Desk {
    fn new(name: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("views-{name}"));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("forge");
        fs::create_dir_all(&dir).unwrap();
        for repo in REPOS {
            git(&dir, &["init", "--quiet", "--bare", &format!("{repo}.git")]);
        }
        let url = format!("file://{}/{{repo}}.git", dir.display());
        Self {
            forge: Git::new(&url, &root.join("home")),
            dir,
            allowed: Allowed::default(),
        }
    }
    /// The commits that touched a file, newest first.
    fn commits(&self, file: &FileRef) -> Vec<String> {
        let repo = self.dir.join(format!("{}.git", file.repo));
        git(&repo, &["log", "--format=%H", "--", &file.path])
            .lines()
            .map(str::to_owned)
            .collect()
    }
    fn bytes(&self, file: &FileRef) -> Option<String> {
        let repo = self.dir.join(format!("{}.git", file.repo));
        let out = Command::new("git")
            .current_dir(repo)
            .args(["show", &format!("HEAD:{}", file.path)])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap())
    }
    async fn save(&self, repo: &str, path: &str, bytes: &[u8]) -> FileRef {
        let owner = Author {
            name: "owner".into(),
            email: "owner@example.com".into(),
        };
        let files = [(path.to_owned(), bytes.to_vec())];
        self.forge
            .commit(repo, Change::Write(&files), &owner, "Save")
            .await
            .unwrap();
        file(repo, path)
    }
    async fn delete(&self, at: &FileRef) {
        let owner = Author {
            name: "owner".into(),
            email: "owner@example.com".into(),
        };
        let files = [(at.path.clone(), self.bytes(at).unwrap().into_bytes())];
        self.forge
            .commit(&at.repo, Change::Remove(&files), &owner, "Remove")
            .await
            .unwrap();
    }
    async fn make(
        &self,
        agent: &str,
        place: &Place<'_>,
        definition: &Value,
    ) -> Result<Opened, Refused> {
        views::make(&self.forge, &self.allowed, agent, place, definition).await
    }
    /// The whole view, as a caller that may read its definition opens it.
    async fn open(&self, actor: Actor<'_>, id: &str) -> Result<Opened, Refused> {
        match self.seen(actor, id).await? {
            Seen::Whole(view) => Ok(view),
            Seen::Part(part) => panic!("only a part of the view was opened: {part:?}"),
        }
    }
    async fn seen(&self, actor: Actor<'_>, id: &str) -> Result<Seen, Refused> {
        views::open(&self.forge, &self.allowed, actor, &REPOS, id).await
    }
    async fn revise(
        &self,
        actor: Actor<'_>,
        view: &Opened,
        definition: &Value,
    ) -> Result<Opened, Refused> {
        let id = id_of(view);
        views::revise(
            &self.forge,
            &self.allowed,
            actor,
            &REPOS,
            &id,
            &view.version,
            definition,
        )
        .await
    }
    async fn edit(
        &self,
        actor: Actor<'_>,
        id: &str,
        source: &str,
        base: &str,
        request: &str,
        edit: Edit,
    ) -> Result<views::Saved, Refused> {
        let by = Author {
            name: "owner".into(),
            email: "owner@example.com".into(),
        };
        let write = Write {
            source,
            base,
            request,
            edit,
        };
        views::edit(&self.forge, &self.allowed, actor, &by, &REPOS, id, write).await
    }
}

fn file(repo: &str, path: &str) -> FileRef {
    FileRef {
        repo: repo.to_owned(),
        path: path.to_owned(),
    }
}
fn id_of(view: &Opened) -> String {
    view.definition["id"].as_str().unwrap().to_owned()
}
fn values(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}
fn add(v: Value) -> Edit {
    Edit::Add { values: values(v) }
}
/// The records of a source and its version, as an open returned them.
fn records(view: &Opened, source: &str) -> (String, Vec<Value>) {
    match &view.sources[source] {
        Shown::Records { version, records } => (version.clone(), records.clone()),
        other => panic!("{source} is {other:?}"),
    }
}
/// The file a definition binds a records source to.
fn bound(view: &Opened, source: &str) -> FileRef {
    serde_json::from_value(view.definition["sources"][source]["file"].clone()).unwrap()
}
fn without_ids(records: &[Value]) -> Vec<Value> {
    records
        .iter()
        .map(|r| {
            let mut r = r.as_object().unwrap().clone();
            r.remove("id");
            Value::Object(r)
        })
        .collect()
}

/// A request that starts with nothing: a queue of things to review.
fn queue() -> Value {
    json!({
        "title": "Review queue",
        "sources": {"items": {"kind": "records", "fields": {
            "title": {"type": "text"},
            "state": {"type": "choice", "options": [
                {"value": "waiting", "label": "Waiting"}, {"value": "reviewed", "label": "Reviewed"}]},
            "note": {"type": "text"}}}},
        "layout": [
            {"id": "new_item", "kind": "input", "source": "items",
             "fields": [{"key": "title", "label": "What to review"}, {"key": "note", "label": "Note"}]},
            {"id": "queue", "kind": "collection", "source": "items",
             "fields": [{"key": "title", "label": "Item"}, {"key": "state", "label": "State"}, {"key": "note", "label": "Note"}]}],
        "actions": {"items": ["add", "set", "remove"]}
    })
}

/// A request over files the Desk already holds: three mixes to compare, pick from and comment on.
fn compare(mixes: &[FileRef]) -> Value {
    let files: Vec<Value> = mixes
        .iter()
        .enumerate()
        .map(|(n, f)| json!({"id": format!("mix_{n}"), "repo": f.repo, "path": f.path}))
        .collect();
    json!({
        "title": "Mix comparison",
        "sources": {
            "mixes": {"kind": "files", "files": files},
            "pick": {"kind": "records", "single": true, "fields": {"chosen": {"type": "item", "of": "mixes"}}},
            "notes": {"kind": "records", "fields": {"item": {"type": "item", "of": "mixes"}, "note": {"type": "text"}}}},
        "layout": [
            {"id": "listen", "kind": "preview", "of": "mixes"},
            {"id": "pick", "kind": "choice", "of": "mixes", "one": true, "source": "pick", "key": "chosen"},
            {"id": "memo", "kind": "memo", "of": "mixes", "source": "notes", "fields": [{"key": "note", "label": "Comment"}]}],
        "actions": {"notes": ["add", "set"], "pick": ["set"]}
    })
}

const INBOX: Place<'static> = Place {
    repo: "inbox",
    goal: None,
};

#[tokio::test]
async fn a_definition_is_refused_for_what_the_toolkit_lacks_and_nothing_is_saved() {
    let desk = Desk::new("unsupported");
    let mut calendar = queue();
    calendar["layout"][1] = json!({"id": "queue", "kind": "calendar", "source": "items"});
    let mut send = queue();
    send["actions"]["items"] = json!(["add", "send"]);
    let mut script = queue();
    script["layout"][0]["script"] = json!("fetch('https://example.com')");
    let mut unbound = queue();
    unbound["layout"][1]["fields"][0]["key"] = json!("owner");
    for (definition, names) in [(calendar, "calendar"), (send, "send"), (script, "script")] {
        match desk.make("alpha", &INBOX, &definition).await {
            Err(Refused::Unsupported(what)) => assert!(what.contains(names), "{what}"),
            other => panic!("{names}: {other:?}"),
        }
    }
    // A field no source declares is a mistake in the definition, not something the toolkit lacks.
    match desk.make("alpha", &INBOX, &unbound).await {
        Err(Refused::Invalid(what)) => assert!(what.contains("owner"), "{what}"),
        other => panic!("{other:?}"),
    }
    let head = Command::new("git")
        .current_dir(desk.dir.join("inbox.git"))
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .unwrap();
    assert!(!head.status.success(), "a refused definition left a commit");
}

#[tokio::test]
async fn a_view_made_empty_takes_entries_and_a_revised_layout_keeps_every_one() {
    let desk = Desk::new("revise");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let id = id_of(&made);
    assert!(id.starts_with("view_"), "{id}");
    assert_eq!(made.definition["owner"], "alpha");
    let (empty, none) = records(&made, "items");
    assert!(none.is_empty());

    let first = desk
        .edit(
            Actor::Owner,
            &id,
            "items",
            &empty,
            "req-1",
            add(json!({"title": "Contract draft", "state": "waiting", "note": "clause 4"})),
        )
        .await
        .unwrap();
    let second = desk
        .edit(
            Actor::Owner,
            &id,
            "items",
            &first.version,
            "req-2",
            add(json!({"title": "Cover art", "state": "waiting", "note": "two options"})),
        )
        .await
        .unwrap();
    let data = bound(&made, "items");
    let before = (desk.commits(&data), desk.bytes(&data));

    // The agent hides the note, renames a choice and adds a filter: layout and labels only.
    let mut revised = made.definition.clone();
    revised["layout"][1]["fields"] =
        json!([{"key": "title", "label": "Item"}, {"key": "state", "label": "Where it stands"}]);
    revised["sources"]["items"]["fields"]["state"]["options"][0]["label"] = json!("Not looked at");
    revised["layout"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "by_state", "kind": "status", "of": "queue", "source": "items", "key": "state", "filter": true}));
    let after = desk
        .revise(Actor::Agent("alpha"), &made, &revised)
        .await
        .unwrap();
    assert_ne!(after.version, made.version);
    assert_eq!(id_of(&after), id, "the id outlives a revision");
    assert_eq!(
        (desk.commits(&data), desk.bytes(&data)),
        before,
        "a revision wrote to the entries"
    );

    // A restart holds nothing in memory: a new forge over the same repositories reads it all back.
    let again = Desk {
        forge: Git::new(&desk.forge.url, &desk.dir.join("home-2")),
        dir: desk.dir.clone(),
        allowed: Allowed::default(),
    };
    let reopened = again.open(Actor::Owner, &id).await.unwrap();
    let (version, kept) = records(&reopened, "items");
    assert_eq!(version, second.version);
    assert_eq!(
        without_ids(&kept),
        [
            json!({"title": "Contract draft", "state": "waiting", "note": "clause 4"}),
            json!({"title": "Cover art", "state": "waiting", "note": "two options"})
        ]
    );
    assert_eq!(reopened.definition, after.definition);
}

#[tokio::test]
async fn an_edit_from_a_screen_that_is_behind_is_a_conflict_that_keeps_both_and_a_resent_edit_writes_once()
 {
    let desk = Desk::new("conflict");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let (id, data) = (id_of(&made), bound(&made, "items"));
    let (empty, _) = records(&made, "items");
    let first = add(json!({"title": "Contract draft", "state": "waiting"}));
    let saved = desk
        .edit(Actor::Owner, &id, "items", &empty, "req-1", first.clone())
        .await
        .unwrap();
    let written = desk.commits(&data).len();

    // The answer was lost on the way and the client sends the edit again.
    let resent = desk
        .edit(Actor::Owner, &id, "items", &empty, "req-1", first)
        .await
        .unwrap();
    assert_eq!(resent, saved);
    assert_eq!(
        desk.commits(&data).len(),
        written,
        "the resent edit wrote again"
    );

    // Another screen still shows the empty queue and saves from it.
    let late = add(json!({"title": "Cover art", "state": "waiting"}));
    let stored = desk.bytes(&data);
    match desk
        .edit(Actor::Owner, &id, "items", &empty, "req-2", late.clone())
        .await
    {
        Err(Refused::Conflict(c)) => {
            assert_eq!(
                (c.source.as_str(), &c.version, &c.attempted),
                ("items", &saved.version, &late)
            );
            assert_eq!(
                without_ids(&c.records),
                [json!({"title": "Contract draft", "state": "waiting"})]
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(desk.bytes(&data), stored, "a conflict wrote");
    let retried = desk
        .edit(Actor::Owner, &id, "items", &saved.version, "req-2", late)
        .await
        .unwrap();
    let (version, both) = records(&desk.open(Actor::Owner, &id).await.unwrap(), "items");
    assert_eq!((version, both.len()), (retried.version, 2));
}

#[tokio::test]
async fn an_edit_is_checked_against_the_source_and_only_offered_actions_are_taken() {
    let desk = Desk::new("checked");
    let mixes = [
        desk.save("album", "song/mix-a.wav", b"a").await,
        desk.save("album", "song/mix-b.wav", b"b").await,
        desk.save("album", "song/mix-c.wav", b"c").await,
    ];
    for mix in &mixes {
        desk.allowed.allow("alpha", mix, Can::Read);
    }
    let place = Place {
        repo: "album",
        goal: Some(Uuid::from_u128(7)),
    };
    let made = desk.make("alpha", &place, &compare(&mixes)).await.unwrap();
    let id = id_of(&made);
    assert!(
        bound(&made, "notes")
            .path
            .starts_with(&format!("{}/{id}/", Uuid::from_u128(7)))
    );
    let (base, _) = records(&made, "notes");
    let ok = add(json!({"item": "mix_1", "note": "the vocal sits better"}));
    let saved = desk
        .edit(Actor::Owner, &id, "notes", &base, "req-1", ok)
        .await
        .unwrap();
    let record = saved.record.clone().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let unknown_field = add(json!({"item": "mix_0", "rating": 5}));
    let wrong_type = add(json!({"item": "mix_0", "note": 5}));
    let no_such_item = add(json!({"item": "mix_9"}));
    for (edit, names) in [
        (unknown_field, "rating"),
        (wrong_type, "note"),
        (no_such_item, "mix_9"),
    ] {
        match desk
            .edit(Actor::Owner, &id, "notes", &saved.version, "req-x", edit)
            .await
        {
            Err(Refused::Invalid(what)) => assert!(what.contains(names), "{what}"),
            other => panic!("{names}: {other:?}"),
        }
    }
    // The definition offers add and set on the notes, and nothing on the mixes.
    let removal = Edit::Remove { record };
    assert!(matches!(
        desk.edit(Actor::Owner, &id, "notes", &saved.version, "req-3", removal)
            .await,
        Err(Refused::Unsupported(_))
    ));
    assert!(matches!(
        desk.edit(
            Actor::Owner,
            &id,
            "mixes",
            &saved.version,
            "req-4",
            add(json!({}))
        )
        .await,
        Err(Refused::Unsupported(_))
    ));
    for (mix, bytes) in mixes.iter().zip(["a", "b", "c"]) {
        assert_eq!(desk.bytes(mix).as_deref(), Some(bytes));
    }
}

#[tokio::test]
async fn a_single_choice_is_one_value_replaced_in_one_write() {
    let desk = Desk::new("choice");
    let mixes = [
        desk.save("album", "song/mix-a.wav", b"a").await,
        desk.save("album", "song/mix-b.wav", b"b").await,
    ];
    for mix in &mixes {
        desk.allowed.allow("alpha", mix, Can::Read);
    }
    let place = Place {
        repo: "album",
        goal: None,
    };
    let made = desk.make("alpha", &place, &compare(&mixes)).await.unwrap();
    let (id, pick) = (id_of(&made), bound(&made, "pick"));
    let (base, one) = records(&made, "pick");
    assert_eq!(
        one,
        [json!({"id": "one"})],
        "the one record is there from the start"
    );
    let choose = |mix: &str| Edit::Set {
        record: "one".into(),
        values: values(json!({"chosen": mix})),
    };
    let first = desk
        .edit(Actor::Owner, &id, "pick", &base, "req-1", choose("mix_0"))
        .await
        .unwrap();
    assert_eq!(first.record, Some(json!({"id": "one", "chosen": "mix_0"})));
    let written = desk.commits(&pick).len();

    // Another screen, still showing no choice, picks the other mix: the first choice stays whole.
    match desk
        .edit(Actor::Owner, &id, "pick", &base, "req-2", choose("mix_1"))
        .await
    {
        Err(Refused::Conflict(c)) => {
            assert_eq!(c.records, [json!({"id": "one", "chosen": "mix_0"})])
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(desk.commits(&pick).len(), written);
    let second = desk
        .edit(
            Actor::Owner,
            &id,
            "pick",
            &first.version,
            "req-2",
            choose("mix_1"),
        )
        .await
        .unwrap();
    assert_eq!(
        desk.commits(&pick).len(),
        written + 1,
        "the old choice went and the new one came in one commit"
    );
    let now = records(&desk.open(Actor::Owner, &id).await.unwrap(), "pick");
    assert_eq!(
        now,
        (
            second.version,
            vec![json!({"id": "one", "chosen": "mix_1"})]
        )
    );
    let more = add(json!({"chosen": "mix_0"}));
    assert!(matches!(
        desk.edit(Actor::Owner, &id, "pick", &now.0, "req-3", more)
            .await,
        Err(Refused::Unsupported(_))
    ));
}

#[tokio::test]
async fn a_collaborator_edits_only_the_source_it_was_allowed_until_that_is_taken_back() {
    let desk = Desk::new("access");
    let mixes = [desk.save("album", "song/mix-a.wav", b"a").await];
    desk.allowed.allow("alpha", &mixes[0], Can::Read);
    let place = Place {
        repo: "album",
        goal: None,
    };
    let made = desk.make("alpha", &place, &compare(&mixes)).await.unwrap();
    let (id, notes) = (id_of(&made), bound(&made, "notes"));
    assert!(made.may_revise);
    assert_eq!(made.can["notes"], ["read", "add", "set"]);
    assert_eq!(made.can["mixes"], ["read"]);

    // beta knows nothing of the view until the owner allows it the definition and the notes.
    assert!(matches!(
        desk.open(Actor::Agent("beta"), &id).await,
        Err(Refused::UnknownView)
    ));
    desk.allowed.allow("beta", &made.at, Can::Read);
    desk.allowed.allow("beta", &notes, Can::Edit);
    let seen = desk.open(Actor::Agent("beta"), &id).await.unwrap();
    assert!(!seen.may_revise);
    assert_eq!(
        seen.sources["mixes"],
        Shown::Denied,
        "the view let beta read a file it was not allowed"
    );
    assert!(!seen.can.contains_key("mixes"));
    let (base, _) = records(&seen, "notes");
    let saved = desk
        .edit(
            Actor::Agent("beta"),
            &id,
            "notes",
            &base,
            "req-1",
            add(json!({"item": "mix_0", "note": "from beta"})),
        )
        .await
        .unwrap();
    assert!(matches!(
        desk.revise(Actor::Agent("beta"), &seen, &seen.definition)
            .await,
        Err(Refused::NotAllowed { .. })
    ));
    assert!(matches!(
        desk.revise(Actor::Owner, &seen, &seen.definition).await,
        Err(Refused::NotAllowed { .. })
    ));

    desk.allowed.revoke("beta", &notes);
    let stored = desk.bytes(&notes);
    let late = add(json!({"item": "mix_0", "note": "after the revocation"}));
    match desk
        .edit(
            Actor::Agent("beta"),
            &id,
            "notes",
            &saved.version,
            "req-2",
            late,
        )
        .await
    {
        Err(Refused::NotAllowed { of }) => assert_eq!(of.as_deref(), Some("notes")),
        other => panic!("{other:?}"),
    }
    assert_eq!(desk.bytes(&notes), stored);
    assert_eq!(
        desk.open(Actor::Agent("beta"), &id).await.unwrap().sources["notes"],
        Shown::Denied
    );

    // An earlier definition put back gives nothing back: access was never in the file.
    let mut renamed = made.definition.clone();
    renamed["title"] = json!("Mixes");
    let newer = desk
        .revise(Actor::Agent("alpha"), &made, &renamed)
        .await
        .unwrap();
    assert!(matches!(
        desk.revise(Actor::Agent("alpha"), &made, &made.definition)
            .await,
        Err(Refused::Stale { .. })
    ));
    desk.revise(Actor::Agent("alpha"), &newer, &made.definition)
        .await
        .unwrap();
    assert_eq!(
        desk.open(Actor::Agent("beta"), &id).await.unwrap().sources["notes"],
        Shown::Denied
    );
}

#[tokio::test]
async fn a_revision_that_binds_a_source_elsewhere_refuses_the_edit_of_the_old_screen() {
    let desk = Desk::new("rebound");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let (id, old) = (id_of(&made), bound(&made, "items"));
    let (base, _) = records(&made, "items");
    let other = desk.save("inbox", "lists/other.json", b"[]\n").await;
    desk.allowed.allow("alpha", &other, Can::Edit);
    let mut rebound = made.definition.clone();
    rebound["sources"]["items"]["file"] = json!({"repo": "inbox", "path": "lists/other.json"});
    desk.revise(Actor::Agent("alpha"), &made, &rebound)
        .await
        .unwrap();

    // Both files hold the same bytes, an empty list, yet the old screen's version names the old file.
    let late = add(json!({"title": "Contract draft", "state": "waiting"}));
    assert!(matches!(
        desk.edit(Actor::Owner, &id, "items", &base, "req-1", late)
            .await,
        Err(Refused::Conflict(_))
    ));
    assert_eq!(desk.bytes(&other).as_deref(), Some("[]\n"));
    assert_eq!(
        desk.bytes(&old).as_deref(),
        Some("[]\n"),
        "the unbound file was written or removed"
    );
}

#[tokio::test]
async fn a_source_whose_file_is_gone_takes_no_write_until_a_revision_binds_it_again() {
    let desk = Desk::new("missing");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let (id, data) = (id_of(&made), bound(&made, "items"));
    let (base, _) = records(&made, "items");
    desk.delete(&data).await;
    let opened = desk.open(Actor::Owner, &id).await.unwrap();
    assert_eq!(opened.sources["items"], Shown::Missing);
    let edit = add(json!({"title": "Contract draft", "state": "waiting"}));
    match desk
        .edit(Actor::Owner, &id, "items", &base, "req-1", edit)
        .await
    {
        Err(Refused::SourceMissing(source)) => assert_eq!(source, "items"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        desk.bytes(&data),
        None,
        "the core made the file again by itself"
    );
}

#[tokio::test]
async fn a_reused_view_starts_with_the_behaviour_alone_and_a_removed_one_leaves_its_sources() {
    let desk = Desk::new("reuse");
    let mixes = [desk.save("album", "song/mix-a.wav", b"a").await];
    desk.allowed.allow("alpha", &mixes[0], Can::Read);
    let first_goal = Place {
        repo: "album",
        goal: Some(Uuid::from_u128(1)),
    };
    let made = desk
        .make("alpha", &first_goal, &compare(&mixes))
        .await
        .unwrap();
    let (id, notes) = (id_of(&made), bound(&made, "notes"));
    let (base, _) = records(&made, "notes");
    desk.edit(
        Actor::Owner,
        &id,
        "notes",
        &base,
        "req-1",
        add(json!({"item": "mix_0", "note": "keep this"})),
    )
    .await
    .unwrap();
    desk.allowed.allow("beta", &notes, Can::Edit);
    let held = (desk.allowed.count("alpha"), desk.allowed.count("beta"));

    let next_goal = Place {
        repo: "album",
        goal: Some(Uuid::from_u128(2)),
    };
    let reused = views::reuse(&desk.forge, &desk.allowed, "alpha", &REPOS, &id, &next_goal)
        .await
        .unwrap();
    assert_ne!(id_of(&reused), id);
    assert_eq!(reused.definition["layout"], made.definition["layout"]);
    assert_eq!(reused.definition["actions"], made.definition["actions"]);
    assert_eq!(reused.definition["goal"], json!(Uuid::from_u128(2)));
    assert_eq!(
        reused.definition["sources"]["mixes"]["files"],
        json!([]),
        "the old files came along"
    );
    let fresh = bound(&reused, "notes");
    assert_ne!(fresh, notes);
    assert!(
        records(&reused, "notes").1.is_empty(),
        "the old notes came along"
    );
    assert_eq!(
        desk.allowed.count("beta"),
        held.1,
        "beta's access came along"
    );
    assert_eq!(
        desk.allowed.count("alpha"),
        held.0 + 3,
        "alpha holds the new definition and its two new sources"
    );
    assert!(!desk.allowed.may("beta", &fresh, "", Can::Read).await);

    let now = desk.open(Actor::Agent("alpha"), &id).await.unwrap();
    let beta = Actor::Agent("beta");
    assert!(matches!(
        views::remove(&desk.forge, &desk.allowed, beta, &REPOS, &id, &now.version).await,
        Err(Refused::UnknownView)
    ));
    assert!(matches!(
        views::remove(
            &desk.forge,
            &desk.allowed,
            Actor::Owner,
            &REPOS,
            &id,
            &now.version
        )
        .await,
        Err(Refused::NotAllowed { .. })
    ));
    views::remove(
        &desk.forge,
        &desk.allowed,
        Actor::Agent("alpha"),
        &REPOS,
        &id,
        &now.version,
    )
    .await
    .unwrap();
    assert!(matches!(
        desk.open(Actor::Owner, &id).await,
        Err(Refused::UnknownView)
    ));
    assert!(desk.bytes(&notes).unwrap().contains("keep this"));
    assert_eq!(desk.bytes(&mixes[0]).as_deref(), Some("a"));
    assert!(desk.open(Actor::Owner, &id_of(&reused)).await.is_ok());
}

/// Notes whether the forge's lock for writes is held at the moment an edit's access is asked.
struct AskedInLock<'a> {
    desk: &'a Desk,
    held: std::sync::atomic::AtomicBool,
}

impl Access for AskedInLock<'_> {
    async fn may(&self, agent: &str, file: &FileRef, born: &str, can: Can) -> bool {
        if can == Can::Edit {
            let wait = std::time::Duration::from_millis(200);
            let free = tokio::time::timeout(wait, self.desk.forge.lock())
                .await
                .is_ok();
            self.held.store(!free, std::sync::atomic::Ordering::SeqCst);
        }
        self.desk.allowed.may(agent, file, born, can).await
    }
    async fn made(&self, agent: &str, file: &FileRef) {
        self.desk.allowed.made(agent, file).await;
    }
}

#[tokio::test]
async fn an_edits_access_is_asked_while_no_other_write_can_replace_the_source() {
    let desk = Desk::new("in_lock");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let (base, _) = records(&made, "items");
    let access = AskedInLock {
        desk: &desk,
        held: std::sync::atomic::AtomicBool::new(false),
    };
    let by = Author {
        name: "alpha".into(),
        email: "alpha".into(),
    };
    let write = Write {
        source: "items",
        base: &base,
        request: "req-1",
        edit: add(json!({"title": "Contract draft", "state": "waiting"})),
    };
    let id = id_of(&made);
    views::edit(
        &desk.forge,
        &access,
        Actor::Agent("alpha"),
        &by,
        &REPOS,
        &id,
        write,
    )
    .await
    .unwrap();
    assert!(
        access.held.load(std::sync::atomic::Ordering::SeqCst),
        "between the check and the write another write could put a different file at the source's path"
    );
}

#[tokio::test]
async fn another_file_with_the_same_bytes_at_a_sources_path_takes_neither_an_old_screens_edit_nor_its_resend()
 {
    let desk = Desk::new("replaced");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let (id, data) = (id_of(&made), bound(&made, "items"));
    let (empty, _) = records(&made, "items");
    let first = add(json!({"title": "Contract draft", "state": "waiting"}));
    let saved = desk
        .edit(Actor::Owner, &id, "items", &empty, "req-1", first.clone())
        .await
        .unwrap();

    // The file is removed, and another one is saved at its path with the very bytes it had.
    let bytes = desk.bytes(&data).unwrap();
    desk.delete(&data).await;
    desk.save(&data.repo, &data.path, bytes.as_bytes()).await;
    let written = desk.commits(&data).len();

    let late = add(json!({"title": "Cover art", "state": "waiting"}));
    match desk
        .edit(
            Actor::Owner,
            &id,
            "items",
            &saved.version,
            "req-2",
            late.clone(),
        )
        .await
    {
        Err(Refused::Conflict(c)) => {
            assert_ne!(c.version, saved.version, "two files passed for one");
            assert_eq!((c.records.len(), &c.attempted), (1, &late));
        }
        other => panic!("the old screen's edit went to another file: {other:?}"),
    }
    // The first edit sent again finds a record of its id, in a file it was never saved to.
    assert!(
        matches!(
            desk.edit(Actor::Owner, &id, "items", &empty, "req-1", first)
                .await,
            Err(Refused::Conflict(_))
        ),
        "the resent edit was answered as saved to the other file"
    );
    assert_eq!(desk.commits(&data).len(), written);

    // A screen that opened the file that is there now edits it.
    let (now, _) = records(&desk.open(Actor::Owner, &id).await.unwrap(), "items");
    desk.edit(Actor::Owner, &id, "items", &now, "req-3", late)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_edit_sent_again_after_its_answer_was_lost_writes_nothing_and_answers_the_source_as_it_is_now()
 {
    let desk = Desk::new("resent");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let (id, data) = (id_of(&made), bound(&made, "items"));
    let (empty, _) = records(&made, "items");
    let first = add(json!({"title": "Contract draft", "state": "waiting"}));
    let added = desk
        .edit(Actor::Owner, &id, "items", &empty, "req-1", first.clone())
        .await
        .unwrap();
    let record = added.record.as_ref().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let set = Edit::Set {
        record: record.clone(),
        values: values(json!({"state": "reviewed"})),
    };
    let reviewed = desk
        .edit(
            Actor::Owner,
            &id,
            "items",
            &added.version,
            "req-2",
            set.clone(),
        )
        .await
        .unwrap();
    // Another screen saves after it, so the source has moved on when the answers are asked again.
    let other = add(json!({"title": "Cover art", "state": "waiting"}));
    let moved = desk
        .edit(
            Actor::Owner,
            &id,
            "items",
            &reviewed.version,
            "req-3",
            other,
        )
        .await
        .unwrap();
    let written = desk.commits(&data).len();

    let again = desk
        .edit(Actor::Owner, &id, "items", &added.version, "req-2", set)
        .await
        .unwrap();
    assert_eq!(
        (&again.version, &again.record),
        (&moved.version, &reviewed.record)
    );
    let again = desk
        .edit(Actor::Owner, &id, "items", &empty, "req-1", first)
        .await
        .unwrap();
    assert_eq!(
        (&again.version, &again.record),
        (&moved.version, &reviewed.record),
        "the answer was the record as first saved, not as it is now"
    );

    let remove = Edit::Remove { record };
    let removed = desk
        .edit(
            Actor::Owner,
            &id,
            "items",
            &moved.version,
            "req-4",
            remove.clone(),
        )
        .await
        .unwrap();
    let again = desk
        .edit(Actor::Owner, &id, "items", &moved.version, "req-4", remove)
        .await
        .unwrap();
    assert_eq!(again, removed);
    assert_eq!(
        desk.commits(&data).len(),
        written + 1,
        "an edit that was sent again wrote again"
    );
}

#[tokio::test]
async fn a_saved_edit_sent_again_after_its_access_was_taken_back_answers_nothing_of_the_source() {
    let desk = Desk::new("revoked");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let (id, data) = (id_of(&made), bound(&made, "items"));
    desk.allowed.allow("beta", &made.at, Can::Read);
    desk.allowed.allow("beta", &data, Can::Edit);
    let (empty, _) = records(&made, "items");
    let first = add(json!({"title": "Contract draft", "state": "waiting"}));
    let beta = Actor::Agent("beta");
    desk.edit(beta, &id, "items", &empty, "req-1", first.clone())
        .await
        .unwrap();
    let written = desk.commits(&data).len();

    // Only reading is left: the saved edit is answered as any edit of a reader, with no record in it.
    desk.allowed.revoke("beta", &data);
    desk.allowed.allow("beta", &data, Can::Read);
    let answer = desk
        .edit(beta, &id, "items", &empty, "req-1", first.clone())
        .await;
    assert!(matches!(&answer, Err(Refused::NotAllowed { of }) if of.as_deref() == Some("items")));
    assert!(!format!("{answer:?}").contains("Contract draft"));
    let seen = desk.open(beta, &id).await.unwrap();
    assert_eq!(
        (records(&seen, "items").1.len(), &seen.can["items"]),
        (1, &vec!["read".to_owned()])
    );

    // Nothing is left: neither the saved edit sent again nor one from a stale screen says what the source holds.
    desk.allowed.revoke("beta", &data);
    for (base, request) in [(&empty, "req-1"), (&empty, "req-2")] {
        let answer = desk
            .edit(beta, &id, "items", base, request, first.clone())
            .await;
        assert!(
            matches!(&answer, Err(Refused::NotAllowed { .. })),
            "{answer:?}"
        );
        assert!(!format!("{answer:?}").contains("Contract draft"));
    }
    assert_eq!(
        desk.open(beta, &id).await.unwrap().sources["items"],
        Shown::Denied
    );
    assert_eq!(desk.commits(&data).len(), written);
}

#[tokio::test]
async fn an_agent_allowed_one_source_alone_edits_it_and_gets_nothing_else_of_the_view() {
    let desk = Desk::new("one_source");
    let mut two = queue();
    two["sources"]["log"] = json!({"kind": "records", "fields": {"line": {"type": "text"}}});
    two["layout"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "history", "kind": "collection", "source": "log", "fields": [{"key": "line", "label": "Line"}]}));
    two["actions"]["log"] = json!(["add"]);
    let made = desk.make("alpha", &INBOX, &two).await.unwrap();
    let (id, items, log) = (id_of(&made), bound(&made, "items"), bound(&made, "log"));
    let beta = Actor::Agent("beta");
    assert!(matches!(
        desk.seen(beta, &id).await,
        Err(Refused::UnknownView)
    ));

    // The owner allows beta the items, and neither the definition nor the log.
    desk.allowed.allow("beta", &items, Can::Edit);
    let Seen::Part(part) = desk.seen(beta, &id).await.unwrap() else {
        panic!("beta was given the whole view");
    };
    assert_eq!(
        (part.id.as_str(), part.title.as_str()),
        (id.as_str(), "Review queue")
    );
    assert_eq!(part.sources.keys().collect::<Vec<_>>(), ["items"]);
    assert_eq!(part.can["items"], ["read", "add", "set", "remove"]);
    let kept: Vec<&str> = part.definition["layout"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(kept, ["new_item", "queue"]);
    let told = Seen::Part(part.clone()).answer().to_string();
    for hidden in [
        "log",
        "history",
        "view.json",
        "alpha",
        "items.json",
        "views/",
        "inbox",
    ] {
        assert!(!told.contains(hidden), "beta was told of {hidden}: {told}");
    }

    let Shown::Records { version, .. } = &part.sources["items"] else {
        panic!("{part:?}");
    };
    let add = add(json!({"title": "Contract draft", "state": "waiting"}));
    desk.edit(beta, &id, "items", version, "req-1", add.clone())
        .await
        .unwrap();
    assert!(desk.bytes(&items).unwrap().contains("Contract draft"));

    // What it was not allowed stays as if it were not there: the other source and the definition itself.
    let (definition, logged) = (desk.bytes(&made.at), desk.bytes(&log));
    let line = Edit::Add {
        values: values(json!({"line": "beta was here"})),
    };
    assert!(matches!(
        desk.edit(beta, &id, "log", version, "req-2", line).await,
        Err(Refused::UnknownView)
    ));
    assert!(matches!(
        desk.revise(beta, &made, &made.definition).await,
        Err(Refused::UnknownView)
    ));
    assert!(matches!(
        views::remove(&desk.forge, &desk.allowed, beta, &REPOS, &id, &made.version).await,
        Err(Refused::UnknownView)
    ));
    assert!(matches!(
        views::reuse(&desk.forge, &desk.allowed, "beta", &REPOS, &id, &INBOX).await,
        Err(Refused::UnknownView)
    ));
    // An allowance to edit the definition's file is no way around it either: only its agent revises a view.
    desk.allowed.allow("beta", &made.at, Can::Edit);
    assert!(matches!(
        desk.revise(beta, &made, &made.definition).await,
        Err(Refused::NotAllowed { of: None })
    ));
    let mut over = queue();
    over["sources"]["items"]["file"] = json!({"repo": made.at.repo, "path": made.at.path});
    assert!(desk.make("beta", &INBOX, &over).await.is_err());
    assert_eq!(
        (desk.bytes(&made.at), desk.bytes(&log)),
        (definition, logged)
    );

    // Taken back, the view is gone for beta, also for an edit from what it read before.
    desk.allowed.revoke("beta", &made.at);
    desk.allowed.revoke("beta", &items);
    let stored = desk.bytes(&items);
    assert!(matches!(
        desk.seen(beta, &id).await,
        Err(Refused::UnknownView)
    ));
    assert!(matches!(
        desk.edit(beta, &id, "items", version, "req-1", add).await,
        Err(Refused::UnknownView)
    ));
    assert_eq!(desk.bytes(&items), stored);
}

#[tokio::test]
async fn a_part_names_a_file_and_the_source_a_field_points_into_only_for_what_its_reader_was_allowed()
 {
    let desk = Desk::new("part-files");
    let mixes = [
        desk.save("album", "song/mix-a.wav", b"a").await,
        desk.save("album", "song/mix-b.wav", b"b").await,
    ];
    for mix in &mixes {
        desk.allowed.allow("alpha", mix, Can::Read);
    }
    let place = Place {
        repo: "album",
        goal: None,
    };
    let made = desk.make("alpha", &place, &compare(&mixes)).await.unwrap();
    let (id, notes, beta) = (id_of(&made), bound(&made, "notes"), Actor::Agent("beta"));
    let part = async || match desk.seen(beta, &id).await.unwrap() {
        seen @ Seen::Part(_) => seen.answer(),
        Seen::Whole(_) => panic!("beta was given the whole view"),
    };
    let item = |part: &Value| part["part"]["sources"]["notes"]["fields"]["item"].clone();

    // The notes alone: their field takes an item, and the source the item is of has no name for beta.
    desk.allowed.allow("beta", &notes, Can::Edit);
    let alone = part().await;
    assert_eq!(item(&alone), json!({"type": "item"}));
    assert!(!alone.to_string().contains("mix"), "{alone}");

    // With one of the two files as well, the field names the source, and that file is there by its own name.
    desk.allowed.allow("beta", &mixes[0], Can::Read);
    let both = part().await;
    assert_eq!(item(&both), json!({"type": "item", "of": "mixes"}));
    assert_eq!(
        both["part"]["sources"]["mixes"],
        json!({"kind": "files", "files": [{"id": "mix_0", "name": "mix-a.wav"}]})
    );
    let files = both["sources"]["mixes"]["files"].as_array().unwrap();
    let told: Vec<(&Value, &Value)> = files.iter().map(|f| (&f["id"], &f["name"])).collect();
    assert_eq!(told, [(&json!("mix_0"), &json!("mix-a.wav"))]);
    assert!(files[0]["version"].is_string());
    let told = both.to_string();
    for hidden in [
        "song/",
        "album",
        "mix-b",
        "mix_1",
        "notes.json",
        "view.json",
        "pick",
    ] {
        assert!(!told.contains(hidden), "beta was told of {hidden}: {told}");
    }
}

/// Saves a file at `at` the first time a revision asks whether its agent may read `on`, as a save through the Desk
/// can land between a revision's checks and its write. It saves only when no write is going on, as the Desk would.
struct SavesMeanwhile<'a> {
    desk: &'a Desk,
    on: FileRef,
    at: FileRef,
    asked: std::sync::atomic::AtomicBool,
    saved: std::sync::atomic::AtomicBool,
}

impl Access for SavesMeanwhile<'_> {
    async fn may(&self, agent: &str, file: &FileRef, born: &str, can: Can) -> bool {
        let first = || !self.asked.swap(true, std::sync::atomic::Ordering::SeqCst);
        if *file == self.on && first() {
            let wait = std::time::Duration::from_millis(200);
            let free = tokio::time::timeout(wait, self.desk.forge.lock())
                .await
                .is_ok();
            if free {
                self.desk
                    .save(&self.at.repo, &self.at.path, b"the owner's own file")
                    .await;
                self.saved.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.desk.allowed.may(agent, file, born, can).await
    }
    async fn made(&self, agent: &str, file: &FileRef) {
        self.desk.allowed.made(agent, file).await;
    }
}

#[tokio::test]
async fn a_revision_never_writes_its_new_source_over_a_file_saved_while_it_was_checked() {
    let desk = Desk::new("revise-collision");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let past = desk.save("inbox", "elsewhere/past.json", b"[]\n").await;
    desk.allowed.allow("alpha", &past, Can::Read);
    let items = bound(&made, "items");
    let own = FileRef {
        repo: items.repo.clone(),
        path: items.path.replace("items.json", "extra.json"),
    };

    // The revision adds a source of its own, whose file the core makes, and binds another to a file that exists.
    let mut next = made.definition.clone();
    let line = json!({"line": {"type": "text"}});
    next["sources"]["extra"] = json!({"kind": "records", "fields": line});
    next["sources"]["past"] = json!({"kind": "records", "file": past, "fields": line});
    for (id, source) in [("extras", "extra"), ("pasts", "past")] {
        let shown = json!({"id": id, "kind": "collection", "source": source, "fields": [{"key": "line", "label": "Line"}]});
        next["layout"].as_array_mut().unwrap().push(shown);
        next["actions"][source] = json!(["add"]);
    }
    let access = SavesMeanwhile {
        desk: &desk,
        on: past,
        at: own.clone(),
        asked: std::sync::atomic::AtomicBool::new(false),
        saved: std::sync::atomic::AtomicBool::new(false),
    };
    let (alpha, id) = (Actor::Agent("alpha"), id_of(&made));
    let revised = views::revise(
        &desk.forge,
        &access,
        alpha,
        &REPOS,
        &id,
        &made.version,
        &next,
    )
    .await;
    if access.saved.load(std::sync::atomic::Ordering::SeqCst) {
        assert_eq!(
            (revised.is_err(), desk.bytes(&own).as_deref()),
            (true, Some("the owner's own file")),
            "a revision wrote its new source over a file that was saved while it was checked"
        );
    } else {
        revised.unwrap();
        assert_eq!(desk.bytes(&own).as_deref(), Some("[]\n"));
    }
}

#[tokio::test]
async fn a_revision_that_makes_a_kept_list_a_single_source_is_refused_unless_the_list_is_that_one_record()
 {
    let desk = Desk::new("revise-single");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let mut next = made.definition.clone();
    next["sources"]["items"]["single"] = json!(true);
    next["actions"]["items"] = json!(["set"]);
    let refused = desk.revise(Actor::Agent("alpha"), &made, &next).await;
    assert!(
        matches!(refused, Err(Refused::Invalid(_))),
        "an empty list was taken as a single source: {refused:?}"
    );
    let now = desk
        .open(Actor::Agent("alpha"), &id_of(&made))
        .await
        .unwrap();
    assert_eq!(now.version, made.version);
}

/// Revises the view the first time an edit asks whether its caller may read the definition, as a revision can land
/// between an edit's look at the definition and its write. It revises only when no write is going on.
struct RevisesMeanwhile<'a> {
    desk: &'a Desk,
    view: &'a Opened,
    next: Value,
    asked: std::sync::atomic::AtomicBool,
    revised: std::sync::atomic::AtomicBool,
}

impl Access for RevisesMeanwhile<'_> {
    async fn may(&self, agent: &str, file: &FileRef, born: &str, can: Can) -> bool {
        let first = || !self.asked.swap(true, std::sync::atomic::Ordering::SeqCst);
        if *file == self.view.at && first() {
            let wait = std::time::Duration::from_millis(200);
            let free = tokio::time::timeout(wait, self.desk.forge.lock())
                .await
                .is_ok();
            if free {
                let alpha = Actor::Agent("alpha");
                self.desk
                    .revise(alpha, self.view, &self.next)
                    .await
                    .unwrap();
                self.revised
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.desk.allowed.may(agent, file, born, can).await
    }
    async fn made(&self, agent: &str, file: &FileRef) {
        self.desk.allowed.made(agent, file).await;
    }
}

#[tokio::test]
async fn an_edit_does_only_what_the_definition_offers_at_the_moment_it_is_written() {
    let desk = Desk::new("edit-revised");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let (base, _) = records(&made, "items");
    let items = bound(&made, "items");
    // The revision takes adding away.
    let mut next = made.definition.clone();
    next["actions"]["items"] = json!(["set", "remove"]);
    let access = RevisesMeanwhile {
        desk: &desk,
        view: &made,
        next,
        asked: std::sync::atomic::AtomicBool::new(false),
        revised: std::sync::atomic::AtomicBool::new(false),
    };
    let by = Author {
        name: "alpha".into(),
        email: "alpha".into(),
    };
    let write = Write {
        source: "items",
        base: &base,
        request: "req-1",
        edit: add(json!({"title": "Contract draft", "state": "waiting"})),
    };
    let (alpha, id) = (Actor::Agent("alpha"), id_of(&made));
    let saved = views::edit(&desk.forge, &access, alpha, &by, &REPOS, &id, write).await;
    let added = desk.bytes(&items).unwrap().contains("Contract draft");
    if access.revised.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(
            matches!(saved, Err(Refused::Unsupported(_))) && !added,
            "an edit added a record after a revision took adding away: {saved:?}"
        );
    } else {
        saved.unwrap();
        assert!(added);
    }
}

#[tokio::test]
async fn a_definition_with_a_section_of_the_wrong_shape_is_refused_and_the_view_stays_as_it_was() {
    let desk = Desk::new("wrong-shape");
    // A section that is there and is not what it has to be is no empty section.
    for (section, wrong) in [
        (
            "layout",
            json!({"id": "queue", "kind": "collection", "source": "items"}),
        ),
        ("sources", json!([])),
        ("actions", json!([])),
    ] {
        let mut definition = queue();
        definition[section] = wrong;
        let refused = desk.make("alpha", &INBOX, &definition).await;
        assert!(
            matches!(refused, Err(Refused::Invalid(_))),
            "{section} of the wrong shape was taken: {refused:?}"
        );
    }
    // A source's name is part of the path of its file, so it is a plain name.
    let mut odd = queue();
    odd["sources"]["../escape"] = json!({"kind": "records", "fields": {"line": {"type": "text"}}});
    let refused = desk.make("alpha", &INBOX, &odd).await;
    assert!(
        matches!(refused, Err(Refused::Invalid(_))),
        "a source named ../escape was taken: {refused:?}"
    );

    // A revision that sends `actions` as a list does not take every action away: it is refused.
    let alpha = Actor::Agent("alpha");
    let made = desk.make("alpha", &INBOX, &queue()).await.unwrap();
    let mut next = made.definition.clone();
    next["actions"] = json!([]);
    assert!(matches!(
        desk.revise(alpha, &made, &next).await,
        Err(Refused::Invalid(_))
    ));
    let now = desk.open(alpha, &id_of(&made)).await.unwrap();
    assert_eq!(
        (&now.version, &now.can["items"]),
        (&made.version, &made.can["items"])
    );
}

#[tokio::test]
async fn a_file_whose_records_share_an_id_is_not_bound_as_a_source() {
    let desk = Desk::new("twice");
    let twice = br#"[{"id": "a", "line": "first"}, {"id": "a", "line": "second"}]"#;
    let log = desk.save("inbox", "elsewhere/log.json", twice).await;
    desk.allowed.allow("alpha", &log, Can::Edit);
    let mut definition = queue();
    definition["sources"]["log"] =
        json!({"kind": "records", "file": log, "fields": {"line": {"type": "text"}}});
    definition["layout"].as_array_mut().unwrap().push(
        json!({"id": "history", "kind": "collection", "source": "log", "fields": [{"key": "line", "label": "Line"}]}),
    );
    definition["actions"]["log"] = json!(["remove"]);
    let refused = desk.make("alpha", &INBOX, &definition).await;
    assert!(
        matches!(refused, Err(Refused::Invalid(_))),
        "a file with one id on two records was bound: {refused:?}"
    );
}
