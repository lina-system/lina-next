//! The views of the Desk over HTTP (lina#26), on a real core and a real forge: an owner device's edit of a source,
//! told apart from a conflict, from an edit sent again, and from an edit for a file that is no longer the one read.

use std::fs;
use std::path::{Path, PathBuf};

use lina_core::forge::{Author, Change, Forge as _, Git};
use lina_core::views::access::DeskAccess;
use lina_core::views::{self, Place, Refused};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::magpie::Magpie;
use crate::server::{Core, OTHER_ADDRESS, OWNER_ADDRESS, TOKEN, owner_args};
use crate::support::Database;
use crate::{api_get, api_req, db_init, git_cmd, new_task, open_goal, plan, queue, store, tmp_dir};

fn review_queue() -> Value {
    json!({
        "title": "Review queue",
        "sources": {"items": {"kind": "records", "fields": {
            "title": {"type": "text"},
            "state": {"type": "choice", "options": [{"value": "waiting", "label": "Waiting"}, {"value": "reviewed", "label": "Reviewed"}]}}}},
        "layout": [
            {"id": "new_item", "kind": "input", "source": "items", "fields": [{"key": "title", "label": "What to review"}]},
            {"id": "queue", "kind": "collection", "source": "items", "fields": [{"key": "title", "label": "Item"}, {"key": "state", "label": "State"}]}],
        "actions": {"items": ["add", "set", "remove"]}
    })
}

/// A core that serves a Desk whose inbox holds one view of the agent alpha, made as the agent's call makes one.
struct Served {
    _db: Database,
    _m: Magpie,
    core: Core,
    forge: PathBuf,
    id: String,
    /// The file of the view's one source.
    data: String,
}

impl Served {
    async fn start(name: &str) -> Self {
        let db = db_init(name, &["alpha", "beta"]);
        let s = store(&db, 2).await;
        let root = tmp_dir(&format!("views-{name}"));
        let forge = root.join("forge");
        fs::create_dir_all(&forge).unwrap();
        git_cmd(&forge, &["init", "--quiet", "--bare", "inbox.git"]);
        let filter = ["config", "uploadpack.allowFilter", "true"];
        git_cmd(&forge.join("inbox.git"), &filter);
        let url = format!("file://{}/{{repo}}.git", forge.display());
        let git = Git::new(&url, &root.join("seed-home"));
        let access = DeskAccess {
            store: &s,
            forge: &git,
        };
        let inbox = Place {
            repo: "inbox",
            goal: None,
        };
        let made = views::make(&git, &access, "alpha", &inbox, &review_queue())
            .await
            .unwrap();
        let text = |v: &Value| v.as_str().unwrap().to_owned();
        let m = Magpie::start(Vec::new());
        let mut args = vec!["--forge".into(), url];
        args.extend(owner_args(&root));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        Self {
            core: Core::launch(&db, &m, &[], &refs),
            _db: db,
            _m: m,
            forge,
            id: text(&made.definition["id"]),
            data: text(&made.definition["sources"]["items"]["file"]["path"]),
        }
    }
    fn git(&self, args: &[&str]) -> String {
        let out = git_cmd(&self.forge.join("inbox.git"), args);
        String::from_utf8(out).unwrap().trim().to_owned()
    }
    fn commits(&self) -> String {
        self.git(&["rev-list", "--count", "HEAD"])
    }
    /// A change to the inbox that does not pass through the core: `change` edits a checkout, pushed as one commit.
    fn outside(&self, change: impl FnOnce(&Path)) {
        let tmp = self.forge.join("outside");
        let branch = self.git(&["symbolic-ref", "--short", "HEAD"]);
        git_cmd(&self.forge, &["clone", "--quiet", "inbox.git", "outside"]);
        change(&tmp);
        git_cmd(&tmp, &["add", "--all"]);
        let by = [
            "-c",
            "user.name=Someone",
            "-c",
            "user.email=someone@example.com",
        ];
        git_cmd(
            &tmp,
            &[&by[..], &["commit", "--quiet", "--message", "Outside"]].concat(),
        );
        let to = format!("HEAD:refs/heads/{branch}");
        git_cmd(&tmp, &["push", "--quiet", "origin", &to]);
        fs::remove_dir_all(&tmp).unwrap();
    }
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        let r = api_get(&self.core, path).await;
        (r.status(), r.json().await.unwrap())
    }
    /// The source as an open of the view shows it now.
    async fn items(&self) -> Value {
        let (st, view) = self.get(&format!("/desk/view?id={}", self.id)).await;
        eq! { st, StatusCode::OK, "{view}" };
        view["sources"]["items"].clone()
    }
    async fn post(&self, path: &str, from: Option<&str>, body: &Value) -> (StatusCode, Value) {
        let r = api_req(Method::POST, &self.core, path, Some(TOKEN), from)
            .json(body)
            .send()
            .await
            .unwrap();
        (r.status(), r.json().await.unwrap())
    }
    async fn edit(&self, from: Option<&str>, body: &Value) -> (StatusCode, Value) {
        self.post("/desk/view/edit", from, body).await
    }
    /// Who is allowed the view's source now, as any device with the session token reads it.
    async fn who(&self) -> Value {
        let (st, who) = self
            .get(&format!("/desk/access?repo=inbox&path={}", self.data))
            .await;
        eq! { st, StatusCode::OK, "{who}" };
        who
    }
    fn allow(&self, shown: &Value, agent: &str, can: &str) -> Value {
        json!({"repo": "inbox", "path": self.data, "file": shown["file"], "agent": agent, "can": can})
    }
    fn add(&self, base: &Value, request: &str, title: &str) -> Value {
        let values = json!({"title": title, "state": "waiting"});
        json!({"id": self.id, "source": "items", "base": base, "request_id": request, "change": {"add": {"values": values}}})
    }
}

fn refused(answer: &(StatusCode, Value), status: u16, code: &str) {
    eq! { (answer.0.as_u16(), &answer.1["error"]["code"]), (status, &json!(code)), "{}", answer.1 };
}

#[tokio::test]
async fn an_owner_device_edits_a_views_source_once_and_only_the_file_and_the_content_its_screen_showed()
 {
    let d = Served::start("views_edit").await;
    let owner = Some(OWNER_ADDRESS);
    let (st, listed) = d.get("/desk/views").await;
    eq! { (st, &listed["views"][0]["id"], &listed["views"][0]["owner"]), (StatusCode::OK, &json!(d.id), &json!("alpha")) };
    let empty = d.items().await;
    eq! { (&empty["state"], &empty["records"]), (&json!("ok"), &json!([])) };

    // A device that is not the owner's writes nothing, and the view it opens says so: what it can do with a
    // source is to read it.
    let first = d.add(&empty["version"], "req-1", "Contract draft");
    let before = d.commits();
    let can = async |from: Option<&str>| {
        let path = format!("/desk/view?id={}", d.id);
        let r = api_req(Method::GET, &d.core, &path, Some(TOKEN), from);
        r.send().await.unwrap().json::<Value>().await.unwrap()["can"]["sources"]["items"].clone()
    };
    for from in [Some(OTHER_ADDRESS), None] {
        eq! { can(from).await, json!(["read"]), "{from:?}" };
        refused(&d.edit(from, &first).await, 403, "not_owner_device");
    }
    eq! { can(owner).await, json!(["read", "add", "set", "remove"]) };
    eq! { d.commits(), before };

    // An edit is one commit by the owner's device, and its answer is the source as it then is.
    let (st, saved) = d.edit(owner, &first).await;
    eq! { st, StatusCode::OK, "{saved}" };
    eq! { saved["record"]["title"], "Contract draft" };
    let shown = d.items().await;
    eq! { (&shown["version"], &shown["records"]), (&saved["version"], &json!([saved["record"]])) };
    eq! { d.git(&["log", "-1", "--format=%ae", "--", &d.data]), "owner@example.com" };
    let written = d.commits();

    // The answer was lost and the edit is sent again: the same answer, and nothing more is written.
    eq! { d.edit(owner, &first).await, (StatusCode::OK, saved.clone()) };
    // A screen that still shows the empty queue: its edit comes back with the source as it is now.
    let late = d.add(&empty["version"], "req-2", "Cover art");
    let conflict = d.edit(owner, &late).await;
    refused(&conflict, 409, "conflict");
    eq! { (&conflict.1["source"], &conflict.1["current"]["version"], &conflict.1["attempted"]), (&json!("items"), &saved["version"], &late["change"]) };
    eq! { conflict.1["current"]["records"], json!([saved["record"]]) };
    eq! { d.commits(), written };

    // The file is removed and another one is saved at its path with the very bytes it had: the forge's version of
    // the content is the same, the file is not. What the old screen sends, new or sent again, is not for this file.
    let content = d.git(&["rev-parse", &format!("HEAD:{}", d.data)]);
    let bytes = d.git(&["cat-file", "blob", &content]) + "\n";
    d.outside(|dir| fs::remove_file(dir.join(&d.data)).unwrap());
    d.outside(|dir| {
        let file = dir.join(&d.data);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, &bytes).unwrap();
    });
    eq! { d.git(&["rev-parse", &format!("HEAD:{}", d.data)]), content };
    let written = d.commits();
    for body in [d.add(&saved["version"], "req-3", "Cover art"), first] {
        let conflict = d.edit(owner, &body).await;
        refused(&conflict, 409, "conflict");
        ne! { conflict.1["current"]["version"], saved["version"], "two files passed for one" };
        eq! { conflict.1["current"]["records"], json!([saved["record"]]) };
    }
    eq! { d.commits(), written };
    // A screen that opened the file that is there now edits it.
    let now = d.items().await;
    let (st, again) = d
        .edit(owner, &d.add(&now["version"], "req-3", "Cover art"))
        .await;
    eq! { st, StatusCode::OK, "{again}" };
    eq! { d.items().await["records"].as_array().unwrap().len(), 2 };

    // What is not an edit of this view is told apart, and a source whose file is gone takes no write.
    let mut other = d.add(&again["version"], "req-4", "Liner notes");
    other["source"] = json!("nothing");
    refused(&d.edit(owner, &other).await, 422, "unsupported");
    other["id"] = json!("view_000000000000");
    refused(&d.edit(owner, &other).await, 404, "unknown_view");
    refused(
        &d.edit(owner, &json!({"id": d.id})).await,
        400,
        "invalid_edit",
    );
    d.outside(|dir| fs::remove_file(dir.join(&d.data)).unwrap());
    eq! { d.items().await, json!({"state": "missing"}) };
    let written = d.commits();
    let gone = d
        .edit(owner, &d.add(&again["version"], "req-5", "Liner notes"))
        .await;
    refused(&gone, 409, "source_missing");
    eq! { (&gone.1["source"], d.commits()), (&json!("items"), written) };
}

#[tokio::test]
async fn an_agent_binds_a_file_of_a_goal_it_keeps_once_the_run_is_accepted_and_no_other_agent_does()
{
    let db = db_init("views_kept", &["alpha", "beta"]);
    let s = store(&db, 2).await;
    let root = tmp_dir("views-kept");
    let forge = root.join("forge");
    fs::create_dir_all(&forge).unwrap();
    git_cmd(&forge, &["init", "--quiet", "--bare", "inbox.git"]);
    let git = Git::new(
        &format!("file://{}/{{repo}}.git", forge.display()),
        &root.join("home"),
    );
    let access = DeskAccess {
        store: &s,
        forge: &git,
    };
    let goal = open_goal(&s, "alpha", "write", None).await;
    let task = plan(&s, goal, &[new_task("Write the notes", &[])]).await[0];
    let run = queue(&s, task, None).await.unwrap();
    let notes = format!("{}/notes.md", goal.0);
    let by = Author {
        name: "LINA".into(),
        email: "lina@localhost".into(),
    };
    let files = [(notes.clone(), b"The notes.\n".to_vec())];
    let commit = git
        .commit("inbox", Change::Write(&files), &by, "Notes")
        .await
        .unwrap();
    ex! { &s, "INSERT INTO goals.artifacts (run_id, name, sha256, bytes, repo, commit) VALUES ($1, 'notes.md', '\\x00', 1, 'inbox', $2)", run.0, commit };
    let shows = json!({
        "title": "Notes",
        "sources": {"notes": {"kind": "files", "files": [{"id": "f_notes", "repo": "inbox", "path": notes}]}},
        "layout": [{"id": "shown", "kind": "preview", "of": "notes"}],
        "actions": {}
    });
    let inbox = Place {
        repo: "inbox",
        goal: Some(goal.0),
    };
    let make = async |agent: &str| views::make(&git, &access, agent, &inbox, &shows).await;
    let denied = |made: Result<views::Opened, Refused>| matches!(made, Err(Refused::NotAllowed { of }) if of.as_deref() == Some("notes"));

    // A file of a run that is not accepted yet is no result of the goal.
    ok! { denied(make("alpha").await) };
    ex! { &s, "UPDATE goals.runs SET state = 'accepted', verified_by = 'alpha' WHERE run_id = $1", run.0 };
    ok! { denied(make("beta").await), "an agent bound a file of a goal it does not keep" };
    let made = make("alpha").await.unwrap();
    eq! { made.can["notes"], ["read"] };
}

#[tokio::test]
async fn the_owner_allows_the_file_its_screen_showed_to_one_agent_and_nothing_else() {
    let d = Served::start("views_allow").await;
    let owner = Some(OWNER_ADDRESS);
    let to = "/desk/access/allow";
    let shown = d.who().await;
    let held = |who: &Value| -> Vec<(Value, Value, Value)> {
        let agents = who["agents"].as_array().unwrap();
        agents
            .iter()
            .map(|a| (a["agent"].clone(), a["can"].clone(), a["by"].clone()))
            .collect()
    };
    eq! { held(&shown), [(json!("alpha"), json!("edit"), json!("core"))] };

    // What is no file of the Desk, no agent, or no way to allow is refused, and so is any device but the owner's.
    let mut brain = d.allow(&shown, "beta", "read");
    brain["repo"] = json!("brain");
    refused(&d.post(to, owner, &brain).await, 404, "unknown_repo");
    let mut absent = d.allow(&shown, "beta", "read");
    absent["path"] = json!("views/none.json");
    refused(&d.post(to, owner, &absent).await, 404, "unknown_file");
    refused(
        &d.post(to, owner, &d.allow(&shown, "nobody", "read")).await,
        404,
        "unknown_agent",
    );
    refused(
        &d.post(to, owner, &d.allow(&shown, "beta", "own")).await,
        400,
        "invalid_access",
    );
    for from in [Some(OTHER_ADDRESS), None] {
        refused(
            &d.post(to, from, &d.allow(&shown, "beta", "edit")).await,
            403,
            "not_owner_device",
        );
        let taken = json!({"repo": "inbox", "path": d.data, "agent": "alpha"});
        refused(
            &d.post("/desk/access/revoke", from, &taken).await,
            403,
            "not_owner_device",
        );
    }
    eq! { d.who().await, shown };

    // The request waits while the file is removed and another one is saved at its path with the same bytes: the
    // owner allowed the file its screen showed, so nothing is allowed for the one that is there now. That file
    // is also not the one the core made for alpha's view.
    let bytes = d.git(&["show", &format!("HEAD:{}", d.data)]) + "\n";
    d.outside(|dir| fs::remove_file(dir.join(&d.data)).unwrap());
    d.outside(|dir| {
        let file = dir.join(&d.data);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, &bytes).unwrap();
    });
    let late = d.post(to, owner, &d.allow(&shown, "beta", "edit")).await;
    refused(&late, 409, "file_replaced");
    let now = d.who().await;
    ne! { now["file"], shown["file"] };
    eq! { (&late.1["file"], held(&now)), (&now["file"], Vec::new()) };

    // Asked for the file that is there now, the allowance holds; asked again it is still one; wider, it is wider.
    for can in ["read", "read", "edit"] {
        let (st, allowed) = d.post(to, owner, &d.allow(&now, "beta", can)).await;
        eq! { (st, allowed), (StatusCode::OK, json!({"agent": "beta", "can": can})) };
        eq! { held(&d.who().await), [(json!("beta"), json!(can), json!("owner"))] };
    }
    let entry = d.who().await["agents"][0].clone();
    let mut told: Vec<&String> = entry.as_object().unwrap().keys().collect();
    told.sort();
    eq! { told, ["agent", "by", "can", "granted_at"] };
}
