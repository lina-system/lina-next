//! What Permissions allows an agent on a Desk file (lina#26), on a real store and a real forge.

mod support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use lina_core::forge::{Author, Change, Forge, Git};
use lina_core::store::Store;
use lina_core::views::access::{DeskAccess, From};
use lina_core::views::{self, Access, Actor, Can, Edit, FileRef, Place, Refused, Shown, Write};
use serde_json::json;
use support::Database;

struct Desk {
    _database: Database,
    store: Store,
    forge: Git,
}

impl Desk {
    async fn new(name: &str) -> Self {
        let database = support::database(&format!("views_access_{name}"));
        for agent in ["alpha", "beta"] {
            database.lina_core(&["agent", "set", agent, "--model", "test-model"]);
        }
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("views-access-{name}"));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("forge");
        fs::create_dir_all(&dir).unwrap();
        for repo in ["inbox", "album"] {
            let made = Command::new("git")
                .current_dir(&dir)
                .args(["init", "--quiet", "--bare", &format!("{repo}.git")])
                .status()
                .unwrap();
            assert!(made.success());
        }
        let url = format!("file://{}/{{repo}}.git", dir.display());
        Self {
            store: Store::connect(&database.app_dsn(), 2).await.unwrap(),
            forge: Git::new(&url, &root.join("home")),
            _database: database,
        }
    }
    fn access(&self) -> DeskAccess<'_> {
        DeskAccess {
            store: &self.store,
            forge: &self.forge,
        }
    }
    async fn change(&self, repo: &str, change: Change<'_>) {
        let owner = Author {
            name: "owner".into(),
            email: "owner@example.com".into(),
        };
        self.forge
            .commit(repo, change, &owner, "Save")
            .await
            .unwrap();
    }
    async fn save(&self, repo: &str, path: &str, bytes: &[u8]) -> FileRef {
        self.change(repo, Change::Write(&[(path.to_owned(), bytes.to_vec())]))
            .await;
        FileRef {
            repo: repo.to_owned(),
            path: path.to_owned(),
        }
    }
    async fn remove(&self, file: &FileRef, bytes: &[u8]) {
        self.change(
            &file.repo,
            Change::Remove(&[(file.path.clone(), bytes.to_vec())]),
        )
        .await;
    }
    /// The owner allows from a device. False when the path holds no file to allow.
    async fn allow(&self, agent: &str, file: &FileRef, can: Can) -> bool {
        let Some(born) = self.forge.born(&file.repo, &file.path).await.unwrap() else {
            return false;
        };
        let by = json!({"kind": "app", "principal": "owner@example.com", "device": "phone"});
        self.access()
            .allow(agent, file, &born, can, &by)
            .await
            .unwrap()
    }
    async fn revoke(&self, agent: &str, file: &FileRef) -> bool {
        let by = json!({"kind": "app", "principal": "owner@example.com", "device": "phone"});
        self.access().revoke(agent, file, &by).await.unwrap()
    }
    /// Every row for the agent and the path, oldest first: what was allowed, by what kind of caller, and whether it
    /// was taken back.
    async fn rows(&self, agent: &str, file: &FileRef) -> Vec<(String, String, bool)> {
        let sql =
            "SELECT can, granted_by ->> 'kind', revoked_by IS NOT NULL FROM permissions.desk_grants
            WHERE agent_id = $1 AND repo = $2 AND path = $3 ORDER BY grant_id";
        self.store
            .shared(async |tx| Ok(tx.query(sql, &[&agent, &file.repo, &file.path]).await?))
            .await
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect()
    }
    async fn may(&self, agent: &str, file: &FileRef) -> (bool, bool) {
        let access = self.access();
        let Some(born) = access.forge.born(&file.repo, &file.path).await.unwrap() else {
            return (false, false);
        };
        (
            access.may(agent, file, &born, Can::Read).await,
            access.may(agent, file, &born, Can::Edit).await,
        )
    }
}

#[tokio::test]
async fn an_allowance_is_for_one_agent_and_one_file_until_the_owner_takes_it_back() {
    let desk = Desk::new("grant").await;
    let notes = desk.save("album", "song/notes.json", b"[]\n").await;
    let other = desk.save("album", "song/budget.json", b"[]\n").await;
    assert_eq!(
        desk.may("beta", &notes).await,
        (false, false),
        "nothing is allowed until the owner says so"
    );

    assert!(desk.allow("beta", &notes, Can::Read).await);
    assert_eq!(
        desk.may("beta", &notes).await,
        (true, false),
        "reading is not editing"
    );
    assert!(desk.allow("beta", &notes, Can::Edit).await);
    assert_eq!(desk.may("beta", &notes).await, (true, true));
    assert_eq!(
        desk.may("beta", &other).await,
        (false, false),
        "another file of the same folder"
    );
    assert_eq!(
        desk.may("alpha", &notes).await,
        (false, false),
        "another agent"
    );

    // The file's content moves on: it is the same file, and the allowance holds.
    desk.save("album", "song/notes.json", b"[{\"id\": \"r_1\"}]\n")
        .await;
    assert_eq!(desk.may("beta", &notes).await, (true, true));

    assert!(desk.revoke("beta", &notes).await);
    assert_eq!(desk.may("beta", &notes).await, (false, false));
    assert!(
        !desk.revoke("beta", &notes).await,
        "nothing was left to take back"
    );
    assert!(desk.allow("beta", &notes, Can::Read).await);
    assert_eq!(desk.may("beta", &notes).await, (true, false));
}

#[tokio::test]
async fn another_file_at_the_same_path_and_a_moved_file_start_with_no_allowance() {
    let desk = Desk::new("born").await;
    let notes = desk.save("album", "song/notes.json", b"[]\n").await;
    assert!(desk.allow("beta", &notes, Can::Edit).await);

    // The file goes, and a different file takes its path and even its bytes.
    desk.remove(&notes, b"[]\n").await;
    assert_eq!(
        desk.may("beta", &notes).await,
        (false, false),
        "a file that is not there"
    );
    assert!(!desk.allow("beta", &notes, Can::Edit).await);
    desk.save("album", "song/notes.json", b"[]\n").await;
    assert_eq!(
        desk.may("beta", &notes).await,
        (false, false),
        "the old allowance passed to the new file"
    );

    // A file moved to another path or another repository is not the file that was allowed.
    assert!(desk.allow("beta", &notes, Can::Edit).await);
    desk.remove(&notes, b"[]\n").await;
    let renamed = desk.save("album", "song/comments.json", b"[]\n").await;
    let moved = desk.save("inbox", "song/notes.json", b"[]\n").await;
    assert_eq!(desk.may("beta", &renamed).await, (false, false));
    assert_eq!(desk.may("beta", &moved).await, (false, false));
}

#[tokio::test]
async fn a_file_the_core_made_for_an_agents_view_is_that_agents_to_read_and_edit() {
    let desk = Desk::new("made").await;
    let data = desk
        .save("inbox", "views/view_7c2e91a04b6d/data/items.json", b"[]\n")
        .await;
    desk.access().made("alpha", &data).await;
    assert_eq!(desk.may("alpha", &data).await, (true, true));
    assert_eq!(desk.may("beta", &data).await, (false, false));
}

#[tokio::test]
async fn a_views_source_made_again_at_its_path_takes_no_edit_on_what_the_agent_was_allowed_before()
{
    let desk = Desk::new("remade").await;
    let access = desk.access();
    let inbox = Place {
        repo: "inbox",
        goal: None,
    };
    let definition = json!({
        "title": "Review queue",
        "sources": {"items": {"kind": "records", "fields": {"title": {"type": "text"}}}},
        "layout": [{"id": "queue", "kind": "collection", "source": "items", "fields": [{"key": "title", "label": "Item"}]}],
        "actions": {"items": ["add"]}
    });
    let made = views::make(&desk.forge, &access, "alpha", &inbox, &definition)
        .await
        .unwrap();
    let id = made.definition["id"].as_str().unwrap();
    let data: FileRef =
        serde_json::from_value(made.definition["sources"]["items"]["file"].clone()).unwrap();
    let alpha = Actor::Agent("alpha");
    let by = Author {
        name: "alpha".into(),
        email: "alpha".into(),
    };
    let add = async |base: &str, request: &str| {
        let values = json!({"title": request});
        let write = Write {
            source: "items",
            base,
            request,
            edit: Edit::Add {
                values: values.as_object().unwrap().clone(),
            },
        };
        views::edit(&desk.forge, &access, alpha, &by, &["inbox"], id, write).await
    };
    let version = |view: &views::Opened| match &view.sources["items"] {
        Shown::Records { version, .. } => version.clone(),
        other => panic!("{other:?}"),
    };

    // The file's content moves on, and what alpha was allowed stays with the file.
    let first = add(&version(&made), "req-1").await.unwrap();
    let second = add(&first.version, "req-2").await.unwrap();

    let bytes = desk.forge.read("inbox", None, &data.path).await.unwrap();
    desk.remove(&data, &bytes).await;
    desk.save("inbox", &data.path, &bytes).await;
    // Neither a new edit nor a saved one sent again reaches the file that took the path, or says what it holds.
    for (base, request) in [(&second.version, "req-3"), (&first.version, "req-2")] {
        let answer = add(base, request).await;
        assert!(
            matches!(&answer, Err(Refused::NotAllowed { of }) if of.as_deref() == Some("items")),
            "{answer:?}"
        );
    }
    let open = async || match views::open(&desk.forge, &access, alpha, &["inbox"], id)
        .await
        .unwrap()
    {
        views::Seen::Whole(view) => view,
        views::Seen::Part(part) => panic!("{part:?}"),
    };
    assert_eq!(open().await.sources["items"], Shown::Denied);
    assert_eq!(
        desk.forge.read("inbox", None, &data.path).await.unwrap(),
        bytes
    );

    // The owner allows the file that is there now, and alpha edits it from a new read.
    assert!(desk.allow("alpha", &data, Can::Edit).await);
    add(&version(&open().await), "req-3").await.unwrap();
}

#[tokio::test]
async fn every_allowance_and_revocation_stays_a_row_and_asking_twice_adds_none() {
    let desk = Desk::new("ledger").await;
    let notes = desk.save("album", "song/notes.json", b"[]\n").await;
    let row = |can: &str, by: &str, back: bool| (can.to_owned(), by.to_owned(), back);

    // The same allowance asked twice is one row. A wider one ends the first and is the next row.
    assert!(desk.allow("beta", &notes, Can::Read).await);
    assert!(desk.allow("beta", &notes, Can::Read).await);
    assert_eq!(desk.rows("beta", &notes).await, [row("read", "app", false)]);
    assert!(desk.allow("beta", &notes, Can::Edit).await);
    assert!(desk.revoke("beta", &notes).await);
    assert!(desk.allow("beta", &notes, Can::Edit).await);
    assert_eq!(
        desk.rows("beta", &notes).await,
        [
            row("read", "app", true),
            row("edit", "app", true),
            row("edit", "app", false)
        ]
    );

    // What the core gave an agent for its own view is not written over by the owner allowing the same.
    desk.access().made("alpha", &notes).await;
    assert!(desk.allow("alpha", &notes, Can::Edit).await);
    assert_eq!(
        desk.rows("alpha", &notes).await,
        [row("edit", "core", false)]
    );
    let born = desk
        .forge
        .born("album", "song/notes.json")
        .await
        .unwrap()
        .unwrap();
    let now: Vec<(String, Can, From)> = desk
        .access()
        .allowed(&notes, &born)
        .await
        .unwrap()
        .into_iter()
        .map(|a| (a.agent, a.can, a.from))
        .collect();
    assert_eq!(
        now,
        [
            ("alpha".to_owned(), Can::Edit, From::Core),
            ("beta".to_owned(), Can::Edit, From::Owner)
        ]
    );

    // No agent of that name is allowed nothing, and no row.
    assert!(!desk.allow("nobody", &notes, Can::Read).await);
    assert!(desk.rows("nobody", &notes).await.is_empty());
}
