use super::*;

const VAULT: &str = "test-vault";
const FROM_FILE: &str = "file-value-from-a-service";
const TYPED: &str = "typed-by-the-person";

fn sec(id: &str, args: Value) -> Reply {
    call1(id, "secrets", args)
}

async fn uses(db: &Database) -> Vec<Value> {
    db_col(
        db,
        "SELECT row_to_json(s) FROM permissions.secret_uses s ORDER BY use_id",
    )
    .await
}

fn core_vault(db: &Database, m: &Magpie, h: &Path, items: &Value) -> Core {
    let vault = h.join("vault.json");
    fs::write(&vault, items.to_string()).unwrap();
    Core::launch(
        db,
        m,
        &[
            ("LINA_HOME", h.to_str().unwrap()),
            ("LINA_CORE_STAND_IN", vault.to_str().unwrap()),
        ],
        &["--secrets", VAULT],
    )
}

#[tokio::test]
async fn secrets_off_crud_refusals_and_scratch_files() {
    // 1. Off without --secrets.
    {
        let r = rs! { sec("call_list", json!({"action": "list"})), says("Done.") };
        let (_db, m, _core, _) = ask("talk_secrets_off", r, "What is in the vault?").await;
        assert!(
            parsed(&m, "call_list")
                == json!({"error": "Secrets are off on this install. The operator starts the core with --secrets and LINA_SECRETS_TOKEN."})
        );
    }
    // 2. Add, list, change, archive; values never appear in results or secret_uses rows.
    {
        let db = alpha_db("talk_secrets_writes");
        let h = home("talk_secrets_writes");
        let fields = json!([
            {"label": "password", "source": "generate"}, {"label": "token", "source": "file", "path": "token.txt"},
            {"label": "username", "source": "text", "text": "person@example.com"}, {"label": "pin", "source": "text", "text": TYPED, "concealed": true}
        ]);
        let cs = rcalls! { "call_write" => bash {"command": format!(r#"printf '{FROM_FILE}\n' > "$TMPDIR/token.txt""#)}; "call_add" => secrets {"action": "add", "title": "mail", "fields": fields}; };
        let r = rs! {
            cs, sec("call_titles", json!({"action": "list"})), sec("call_labels", json!({"action": "list", "title": "mail"})),
            sec("call_change", json!({"action": "change", "title": "mail", "field": {"label": "password", "source": "generate"}})),
            sec("call_archive", json!({"action": "archive", "title": "mail"})), sec("call_after", json!({"action": "list"})), says("Done."),
        };
        let m = Magpie::start(r);
        let core = core_vault(&db, &m, &h, &json!({}));
        say(&core, "Store the mail login, then archive it.").await;
        let labels = json!(["password", "token", "username", "pin"]);
        assert!(
            parsed(&m, "call_add")
                == json!({"action": "add", "title": "mail", "fields": labels, "vault": VAULT})
        );
        assert!(
            parsed(&m, "call_titles") == json!({"titles": ["mail"]})
                && parsed(&m, "call_labels") == json!({"title": "mail", "fields": labels})
        );
        assert!(
            parsed(&m, "call_change")
                == json!({"action": "change", "title": "mail", "fields": ["password"], "vault": VAULT})
        );
        assert!(
            parsed(&m, "call_archive")
                == json!({"action": "archive", "title": "mail", "vault": VAULT, "restorable": true})
        );
        assert!(
            parsed(&m, "call_after") == json!({"titles": []})
                && !in_scratch(&h, "token.txt").unwrap().exists()
        );
        let rows = uses(&db).await;
        let done: Vec<_> = rows
            .iter()
            .map(|r| (vs(r, "action"), r["field"].as_str(), vs(r, "call_id")))
            .collect();
        let exp = [
            ("add", Some("password"), "call_add"),
            ("add", Some("token"), "call_add"),
            ("add", Some("username"), "call_add"),
            ("add", Some("pin"), "call_add"),
            ("change", Some("password"), "call_change"),
            ("archive", None, "call_archive"),
        ];
        assert!(done == exp);
        let item = vs(&rows[0], "item");
        assert!(
            !item.is_empty()
                && rows
                    .iter()
                    .all(|r| r["vault"] == VAULT && r["item"] == item)
        );
        let res_txt: String = results(&last_body(&m))
            .into_iter()
            .map(|(_, t)| t)
            .collect::<Vec<_>>()
            .join("\n");
        let row_txt: String = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for txt in [res_txt, row_txt] {
            lacks! { &txt; FROM_FILE, TYPED };
        }
    }
    // 3. Array title refused by schema; outside file refused; scratch file stored and removed.
    {
        let db = alpha_db("talk_secrets_refused");
        let (h, outside) = (
            home("talk_secrets_refused"),
            scratch("talk_secrets_refused-outside").join("key.txt"),
        );
        fs::write(&outside, "a-key-outside-the-scratch-folder\n").unwrap();
        let r = rs! {
            bash("call_shell", "true"),
            sec("call_add", json!({"action": "add", "title": "mail", "fields": [{"label": "username", "source": "text", "text": "person@example.com"}]})),
            sec("call_many", json!({"action": "archive", "title": ["mail", "bank"]})),
            sec("call_outside", json!({"action": "add", "title": "key", "fields": [{"label": "key", "source": "file", "path": outside.to_str().unwrap()}]})),
            sec("call_list", json!({"action": "list"})), says("Done."),
        };
        let m = Magpie::start(r);
        let core = core_vault(&db, &m, &h, &json!({}));
        say(&core, "Archive everything.").await;
        let many = result(&m, "call_many");
        assert!(
            many.starts_with("Validation failed for tool \"secrets\"")
                && many.contains("title: expected string, received array")
                && !many.contains("No item is titled")
        );
        has! { &parsed(&m, "call_outside")["error"].to_string(); "is not in this conversation's scratch folder" };
        assert!(outside.exists() && parsed(&m, "call_list") == json!({"titles": ["mail"]}));
        let rows = uses(&db).await;
        assert!(rows.len() == 1 && rows[0]["call_id"] == "call_add");
    }
    // 4. Scratch file stored and removed; outside file refused on engine.
    {
        let db = alpha_db("engine_secrets_file");
        let h = scratch("engine_secrets_file-home");
        let field = json!({"label": "token", "source": "file", "path": "token.txt"});
        let cmd = format!(
            r#"printf '{FROM_FILE}\n' > "$TMPDIR/token.txt" && printf 'wrote in %s' "$TMPDIR""#
        );
        let r = rs! { call1("call_lookup", "tool_search", json!({"query": "secrets"})), bash("call_write", &cmd), sec("call_add", json!({"action": "add", "title": "mail", "fields": [field]})), sec("call_labels", json!({"action": "list", "title": "mail"})), says("Stored.") };
        let m = Magpie::start(r);
        let core = core_vault(&db, &m, &h, &json!({}));
        let f = say(&core, "Get a token for the mail service and store it.").await;
        let sc = fs::canonicalize(&h)
            .unwrap()
            .join("scratch")
            .join(vs(&f[0].data, "session_id"));
        has! { &result(&m, "call_write"); &format!("wrote in {}", sc.display()) };
        assert!(
            parsed(&m, "call_add")
                == json!({"action": "add", "title": "mail", "fields": ["token"], "vault": VAULT})
        );
        assert!(
            parsed(&m, "call_labels") == json!({"title": "mail", "fields": ["token"]})
                && !sc.join("token.txt").exists()
        );
        let reqs = m.requests();
        has! { vs(&parsed(&m, "call_lookup"), "description"); "a file a command wrote in $TMPDIR, this conversation's scratch folder" };
        for (_, content) in results(&reqs.last().unwrap().body) {
            lacks! { &content; FROM_FILE };
        }
    }
    {
        let db = alpha_db("engine_secrets_file_outside");
        let (h, kept) = (
            scratch("engine_secrets_file_outside-home"),
            scratch("engine_secrets_file_outside-outside").join("key.txt"),
        );
        fs::write(&kept, "a-key-outside-the-scratch-folder\n").unwrap();
        let field = json!({"label": "key", "source": "file", "path": kept.to_str().unwrap()});
        let r = rs! { sec("call_outside", json!({"action": "add", "title": "key", "fields": [field]})), sec("call_titles", json!({"action": "list"})), says("Refused.") };
        let m = Magpie::start(r);
        let core = core_vault(&db, &m, &h, &json!({}));
        say(&core, "Store that key.").await;
        assert!(
            parsed(&m, "call_outside")["error"]
                == format!(
                    "{} is not in this conversation's scratch folder ($TMPDIR)",
                    kept.display()
                )
        );
        assert!(kept.exists() && parsed(&m, "call_titles") == json!({"titles": []}));
    }
}

#[tokio::test]
async fn secrets_share_reject_and_delete_approve_cards() {
    let items = json!({"mail": {"password": "a-password-of-some-length"}});
    // 1. Share asks with addresses; reject makes no link and no row.
    {
        let db = alpha_db("talk_secrets_share");
        let h = home("talk_secrets_share");
        let share = json!({"action": "share", "title": "mail", "addresses": ["friend@example.com"], "once": true});
        let r = rs! { sec("call_empty", json!({"action": "share", "title": "mail", "addresses": []})), sec("call_share", share), says("Done."), says("Done.") };
        let m = Magpie::start(r);
        let core = core_vault(&db, &m, &h, &items);
        say(&core, "Share the mail login with my friend.").await;
        has! { &parsed(&m, "call_empty")["error"].to_string(); "share needs at least one address" };
        has! { &parsed(&m, "call_share")["error"].to_string(); "This call did not run: it needs the person's yes." };
        let cards = on_person(&core).await;
        assert!(cards.len() == 1);
        let approval = &cards[0]["todo"]["approval"];
        assert!(
            approval["code"] == "secret_share"
                && approval["data"]
                    == json!({"title": "mail", "vault": VAULT, "addresses": ["friend@example.com"], "expires_in": 604_800, "once": true})
        );
        assert!(uses(&db).await.is_empty());
        ans_ok(&core, vs(&cards[0], "id"), json!({"option": "reject"})).await;
        until("reject turn", || async {
            (turns(&db).await == ["complete", "complete"]).then_some(())
        })
        .await;
        assert!(
            !m.requests()
                .iter()
                .any(|r| r.body.to_string().contains("share.invalid"))
                && uses(&db).await.is_empty()
        );
    }
    // 2. Delete asks with code and data, runs after approve.
    {
        let db = alpha_db("talk_secrets_delete");
        let h = home("talk_secrets_delete");
        let del = json!({"action": "delete", "title": "mail"});
        let r = rs! { sec("call_delete", del.clone()), says("Done."), sec("call_again", del), sec("call_after", json!({"action": "list"})), says("Done.") };
        let m = Magpie::start(r);
        let core = core_vault(&db, &m, &h, &items);
        say(&core, "Delete the mail login.").await;
        let cards = on_person(&core).await;
        assert!(cards.len() == 1);
        has! { &parsed(&m, "call_delete")["error"].to_string(); "This call did not run: it needs the person's yes." };
        let data = json!({"title": "mail", "vault": VAULT});
        assert!(
            cards[0]["title"] == "secret_delete"
                && cards[0]["todo"]["approval"]
                    == json!({"target": "mail", "code": "secret_delete", "data": data,
                        "words": {"action": "비밀 정보 삭제", "about": "mail", "command": false, "beside": [VAULT], "text": format!("비밀 정보 삭제 · mail · {VAULT}")}})
        );
        assert!(uses(&db).await.is_empty());
        ans_ok(&core, vs(&cards[0], "id"), json!({"option": "approve"})).await;
        until("approve turn", || async {
            (turns(&db).await == ["complete", "complete"]).then_some(())
        })
        .await;
        assert!(
            parsed(&m, "call_again")
                == json!({"action": "delete", "title": "mail", "vault": VAULT})
                && parsed(&m, "call_after") == json!({"titles": []})
        );
        let rows = uses(&db).await;
        assert!(
            rows.len() == 1
                && rows[0]["action"] == "delete"
                && rows[0]["title"] == "mail"
                && rows[0]["call_id"] == "call_again"
                && !vs(&rows[0], "item").is_empty()
        );
        let row = db_row(
            &db,
            "SELECT question, answer FROM talk.tool_calls WHERE call_id = 'call_delete'",
        )
        .await;
        let (q, a): (Value, Option<String>) = (row.get(0), row.get(1));
        assert!(
            q["code"] == "secret_delete" && q["data"] == data && a.as_deref() == Some("approve")
        );
    }
}
