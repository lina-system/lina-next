use std::collections::BTreeSet;

use lina_core::nodes::{self, FailingTool, Failure, FailureKind};

use super::*;

const ROLE_SKILLS: [(&str, &str); 7] = [
    ("plan-outline", "roles: [planner]"),
    ("build-steps", "roles: [builder]"),
    ("check-list", "roles: [checker]"),
    ("shared-review", "roles: [planner, checker]"),
    ("open-notes", ""),
    ("critique-plan", "roles: []"),
    ("audit-plan", "disable-model-invocation: true"),
];

const OFFERED: [(&str, &str, &[&str]); 3] = [
    (
        "planner",
        "alpha",
        &["open-notes", "plan-outline", "shared-review"],
    ),
    ("builder", "bravo", &["build-steps", "open-notes"]),
    (
        "checker",
        "charlie",
        &["check-list", "open-notes", "shared-review"],
    ),
];

fn start_roles(db: &Database, m: &Magpie) -> Core {
    for (role, agent, _) in OFFERED {
        db.lina_core(&[
            "agent",
            "set",
            agent,
            "--model",
            "test-model",
            "--role",
            role,
        ]);
    }
    let core = Core::start(db, m);
    for (name, roles) in ROLE_SKILLS {
        write_skill(
            &core.home.join("skills").join(name),
            &format!("name: {name}\ndescription: The {name} skill.\n{roles}"),
            &format!("# {name}\n"),
        );
    }
    core
}

fn skill_notes(msgs: &[Value]) -> Vec<String> {
    msgs.iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| {
            let t = text_of(m);
            let note = &t[t.find("[LINA skills]")?..];
            Some(note[..note.find("\n\n[LINA app]").unwrap_or(note.len())].to_owned())
        })
        .collect()
}

fn listed(v: &Value) -> BTreeSet<&str> {
    v["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| vs(s, "name"))
        .collect()
}

#[tokio::test]
async fn skills_notes_incremental_adds_and_machine_isolation() {
    // 1. Model views skill named in note.
    {
        let db = alpha_db("talk_skills_read");
        let h = home("talk_skills_read");
        write_skill(
            &h.join("skills/notes/meeting-notes"),
            "name: meeting-notes\ndescription: Writes meeting notes.",
            "# Meeting notes\n\nFill in the template.\n",
        );
        let r = rs! { rcall!("call_view", skill_view {"name": "meeting-notes"}), says("Notes are ready.") };
        let m = Magpie::start(r);
        let core = core_at(&db, &m, &h);
        ev_end(
            &say(&core, "Take notes of the meeting.").await,
            "run.completed done",
        );
        let sent = m.requests();
        assert!(sent.len() == 2);
        let told = skill_notes(sent[0].body["messages"].as_array().unwrap());
        assert!(
            told[0]
                .lines()
                .any(|l| l == "- meeting-notes: Writes meeting notes.")
        );
        assert!(
            matches!(&results(&sent[1].body)[..], [(c, t)] if c == "call_view" && t.contains("Fill in the template."))
        );
    }
    // 2. First request lists skills; later skill told once; history omits [LINA skills].
    {
        let (_db, m, core) = start_alpha(
            "talk_skills_note",
            rs! { says("One."), says("Two."), says("Three.") },
        );
        write_skill(
            &core.home.join("skills/writing/release-notes"),
            "name: release-notes\ndescription: Drafts release notes.",
            "# Release notes\n",
        );
        write_skill(
            &core.home.join("agents/alpha/skills/standup"),
            "name: standup\ndescription: Runs the daily standup.",
            "# Standup\n",
        );
        let first_lines = [
            "- release-notes: Drafts release notes.",
            "- standup: Runs the daily standup.",
        ];
        say(&core, "Hello.").await;
        write_skill(
            &core.home.join("skills/triage"),
            "name: triage\ndescription: Sorts new issues.",
            "# Triage\n",
        );
        say(&core, "Again.").await;
        say(&core, "Once more.").await;
        let sent = requests(&m);
        assert!(sent.len() == 3);
        let told = skill_notes(&sent[0]);
        assert!(told.len() == 1);
        for l in first_lines {
            assert!(told[0].lines().any(|s| s == l));
        }
        assert!(
            sent[1][0] == sent[0][0]
                && sent[1][..sent[0].len()] == sent[0][..]
                && skill_notes(&sent[1]).len() == 2
        );
        let added = skill_notes(&sent[1][sent[0].len()..]);
        assert!(added.len() == 1 && added[0].lines().any(|s| s == "- triage: Sorts new issues."));
        for l in first_lines {
            assert!(!added[0].lines().any(|s| s == l));
        }
        assert!(skill_notes(&sent[2]).len() == 2);
        for (_, _, c) in said(&hist(&core).await) {
            lacks! { c.as_str().unwrap_or_default(); "[LINA skills]" };
        }
    }
    // 3. Failing machine tool adds no [LINA machines] note.
    {
        let (db, m, core) = start_alpha("talk_machines_note", rs! { says("One.") });
        store(&db)
            .await
            .shared(async |tx| {
                let mid = nodes::machine_invite(
                    tx,
                    "box",
                    &AgentId::new("alpha"),
                    "code",
                    Duration::from_secs(60),
                )
                .await?
                .unwrap();
                let fail = FailingTool {
                    tool: "claude".into(),
                    failure: Failure {
                        kind: FailureKind::NoToken,
                        exit_code: Some(1),
                        tail: "not signed in".into(),
                    },
                };
                nodes::machine_tools(tx, mid, &[fail]).await
            })
            .await
            .unwrap();
        say(&core, "Hello.").await;
        let sent = m.requests();
        assert!(sent.len() == 1);
        let msgs = sent[0].body["messages"].as_array().unwrap();
        let person: Vec<_> = msgs
            .iter()
            .filter(|m| m["role"] == "user")
            .map(text_of)
            .collect();
        assert!(
            person.len() == 1
                && person[0].contains("Hello.")
                && msgs.iter().all(|m| !text_of(m).contains("[LINA machines]"))
        );
    }
}

#[tokio::test]
async fn skill_roles_listing_viewing_notes_and_engine_file_guards() {
    // 1. Each role lists only its skills; role arg ignored; role notes match.
    {
        let db = database("talk_roles_listed");
        let r: Vec<_> = OFFERED
            .iter()
            .flat_map(|_| [rcall!("call_list", skills_list {}), says("Listed.")])
            .collect();
        let m = Magpie::start(r);
        let core = start_roles(&db, &m);
        for (role, agent, offered) in OFFERED {
            post(&core, agent, "What can you do?").await;
            assert!(
                listed(&parsed(&m, "call_list")) == offered.iter().copied().collect(),
                "{role}"
            );
        }
    }
    {
        let db = database("talk_roles_viewed");
        let r: Vec<_> = OFFERED
            .iter()
            .flat_map(|_| {
                let views: Vec<_> = ROLE_SKILLS
                    .iter()
                    .map(|(n, _)| call(&format!("call_{n}"), "skill_view", json!({"name": n})))
                    .collect();
                [Reply::Calls(views), says("Viewed.")]
            })
            .collect();
        let m = Magpie::start(r);
        let core = start_roles(&db, &m);
        for (role, agent, offered) in OFFERED {
            post(&core, agent, "Read every skill.").await;
            for (name, _) in ROLE_SKILLS {
                let viewed = parsed(&m, &format!("call_{name}"));
                if offered.contains(&name) {
                    assert!(
                        viewed.get("error").is_none() && viewed["name"] == name,
                        "{role} {name}"
                    );
                } else {
                    assert!(
                        viewed["error"]
                            .as_str()
                            .is_some_and(|e| e.starts_with(&format!("Skill '{name}' not found")))
                            && viewed.get("content").is_none()
                    );
                }
            }
        }
    }
    {
        let db = database("talk_roles_arguments");
        let m = Magpie::start(
            rs! { rcall!("call_list", skills_list {"role": "checker"}), says("Listed.") },
        );
        let core = start_roles(&db, &m);
        post(&core, OFFERED[0].1, "List the checker's skills.").await;
        assert!(listed(&parsed(&m, "call_list")) == OFFERED[0].2.iter().copied().collect());
    }
    {
        let db = database("talk_roles_told");
        let m = Magpie::start(OFFERED.iter().map(|_| says("Hello.")).collect());
        let core = start_roles(&db, &m);
        for (role, agent, offered) in OFFERED {
            let before = m.requests().len();
            post(&core, agent, "What can you do?").await;
            let got: BTreeSet<String> = m.requests()[before].body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "user")
                .flat_map(|m| {
                    let t = text_of(m);
                    t.find("[LINA skills]")
                        .map(|at| {
                            t[at..]
                                .lines()
                                .filter_map(|l| l.strip_prefix("- ")?.split_once(':'))
                                .map(|(n, _)| n.to_owned())
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default()
                })
                .collect();
            assert!(
                got == offered.iter().map(|s| (*s).into()).collect(),
                "{role}"
            );
        }
    }
    // 2. Engine read and grep respect role on skill files.
    {
        let db = database("engine_skills");
        db.lina_core(&[
            "agent",
            "set",
            "alpha",
            "--model",
            "test-model",
            "--role",
            "planner",
        ]);
        workdir(&db, "engine_skills");
        let h = scratch("engine_skills_home");
        let skills = h.join("skills");
        for (name, roles, marker) in [
            ("plan-outline", "roles: [planner]", "planner-marker-3310"),
            ("build-steps", "roles: [builder]", "builder-marker-8842"),
        ] {
            let f = skills.join(name);
            fs::create_dir_all(f.join("steps")).unwrap();
            fs::write(f.join("SKILL.md"), format!("---\nname: {name}\ndescription: The {name} skill.\n{roles}\n---\nskill-needle {marker}\n")).unwrap();
            fs::write(
                f.join("steps/first.md"),
                format!("skill-needle step of {marker}\n"),
            )
            .unwrap();
        }
        let cs = rcalls! {
            "call_other" => read {"path": skills.join("build-steps/SKILL.md")};
            "call_other_file" => read {"path": skills.join("build-steps/steps/first.md")};
            "call_own" => read {"path": skills.join("plan-outline/SKILL.md")};
            "call_search" => grep {"pattern": "skill-needle", "path": skills};
        };
        let m = Magpie::start(rs! { cs, says("Read what is mine.") });
        let core = core_at(&db, &m, &h);
        say_ok(&core, "Read the skills.").await;
        let sent = m.requests();
        for refused in ["call_other", "call_other_file"] {
            has! { &result(&m, refused); "the skill 'build-steps'", "role (planner)" };
        }
        has! { &result(&m, "call_own"); "planner-marker-3310" };
        has! { &result(&m, "call_search"); "planner-marker-3310", "2 match(es) in 2 file(s)" };
        for r in &sent {
            lacks! { &r.body.to_string(); "builder-marker-8842" };
        }
    }
}

/// A skill is the owner's. A model's write to a skill of the home or of its own agent is refused, whether the skill
/// is there or not, and the skill that was there stays as the owner wrote it.
#[tokio::test]
async fn a_model_writes_no_skill_of_the_home_or_of_its_agent() {
    let db = alpha_db("talk_skills_not_written");
    let (_workdir, home) = folders(&db, "talk_skills_not_written");
    let home = fs::canonicalize(home).unwrap();
    write_skill(
        &home.join("skills/triage"),
        "name: triage\ndescription: Sorts new issues.",
        "# Triage\n",
    );
    let there = home.join("skills/triage/SKILL.md");
    let (shared, own) = (
        home.join("skills/mine/SKILL.md"),
        home.join("agents/alpha/skills/mine/SKILL.md"),
    );
    let owners = fs::read_to_string(&there).unwrap();
    let text = "---\nname: mine\ndescription: Written by the model.\n---\n# Mine\n";
    let m = Magpie::start(rs! {
        calls(&[
            ("call_there", "write", json!({"path": there, "content": text})),
            ("call_shared", "write", json!({"path": shared, "content": text})),
            ("call_own", "write", json!({"path": own, "content": text})),
        ]),
        says("Done.")
    });
    let core = core_at(&db, &m, &home);
    say(&core, "Keep this as a skill.").await;
    let sent = m.requests();
    let answers = results(&sent[1].body);
    assert_eq!(answers.len(), 3, "{answers:?}");
    for (call, answer) in &answers {
        assert!(answer.starts_with("Write denied:"), "{call}: {answer}");
    }
    assert_eq!(fs::read_to_string(&there).unwrap(), owners);
    assert!(!shared.exists() && !own.exists());
}
