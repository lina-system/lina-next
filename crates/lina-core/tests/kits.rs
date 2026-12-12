use std::fs;
use std::path::{Path, PathBuf};

use lina_core::kits::{self, Error, Listed, Manifest, Name, Origin, Proof, Script, SpendLimit};
use serde_norway::{Mapping, Value};
use uuid::Uuid;

const README: &str = include_str!("../../../library/kits/README.md");
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn sample() -> &'static str {
    let (_, after) = README
        .split_once("```yaml\n")
        .expect("the readme shows a manifest");
    after.split_once("```").expect("the manifest block ends").0
}

fn edited(edit: impl FnOnce(&mut Mapping)) -> String {
    let mut manifest: Mapping = serde_norway::from_str(sample()).unwrap();
    edit(&mut manifest);
    serde_norway::to_string(&manifest).unwrap()
}

fn part<'a>(manifest: &'a mut Mapping, path: &[&str]) -> &'a mut Mapping {
    path.iter().fold(manifest, |at, key| {
        at.get_mut(*key).unwrap().as_mapping_mut().unwrap()
    })
}

fn with(path: &[&str], key: &str, yaml: &str) -> String {
    edited(|manifest| {
        part(manifest, path).insert(key.into(), serde_norway::from_str(yaml).unwrap());
    })
}

fn parse(manifest: &str) -> Result<Manifest, Error> {
    kits::parse("sample", manifest)
}

fn texts(names: &[Name]) -> Vec<&str> {
    names.iter().map(Name::as_str).collect()
}

#[test]
fn the_documented_manifest_gives_every_field() {
    let manifest = parse(sample()).unwrap();

    assert_eq!(manifest.kind.as_str(), "sample");
    assert_eq!(texts(&manifest.skills.entry), ["start"]);
    assert!(matches!(&manifest.skills.listed, Listed::Names(names) if texts(names) == ["measure"]));
    assert_eq!(texts(&manifest.skills.on_request), ["panel"]);
    assert_eq!(texts(&manifest.skills.never), ["desk-only"]);
    assert_eq!(texts(&manifest.tools), ["read", "bash"]);
    assert_eq!(manifest.machine.gpu_memory, Some(24000));
    assert_eq!(manifest.machine.memory, None);
    let hosts: Vec<&str> = manifest.outbound.iter().map(|h| h.as_str()).collect();
    assert_eq!(hosts, ["rental.example"]);
    assert_eq!(texts(&manifest.secrets), ["RENTAL_KEY"]);
    assert_eq!(manifest.spend_limit, SpendLimit::Budget);
    assert_eq!(texts(&manifest.ask_first), ["rent_gpu"]);
    assert!(matches!(
        &manifest.checks.proof[..],
        [Proof::Artifacts, Proof::Rerun(script)]
            if script.as_str() == "measure/scripts/sizes.sh" && script.skill() == "measure"
    ));
    assert_eq!(texts(&manifest.checks.judged), ["vote"]);
    assert_eq!(texts(&manifest.result.artifacts), ["images"]);
    assert_eq!(manifest.origin, Origin::Bundled);
}

#[test]
fn a_manifest_that_leaves_a_key_out_is_refused() {
    let keys: [&[&str]; 23] = [
        &["kind"],
        &["skills"],
        &["skills", "entry"],
        &["skills", "listed"],
        &["skills", "on_request"],
        &["skills", "never"],
        &["tools"],
        &["machine"],
        &["outbound"],
        &["secrets"],
        &["spend_limit"],
        &["paid_tools"],
        &["ask_first"],
        &["checks"],
        &["checks", "proof"],
        &["checks", "judged"],
        &["result"],
        &["result", "artifacts"],
        &["origin"],
        &["origin", "source"],
        &["origin", "commit"],
        &["origin", "approval"],
        &["origin", "sandbox"],
    ];
    for key in keys {
        let (last, parents) = key.split_last().unwrap();
        let without = edited(|manifest| {
            assert!(part(manifest, parents).remove(*last).is_some(), "{key:?}");
        });
        assert!(matches!(parse(&without), Err(Error::Unread(_))), "{key:?}");
    }
}

#[test]
fn a_manifest_with_a_key_the_format_lacks_is_refused() {
    let places: [&[&str]; 5] = [&[], &["skills"], &["checks"], &["result"], &["origin"]];
    for place in places {
        let extra = with(place, "extra", "1");
        assert!(matches!(parse(&extra), Err(Error::Unread(_))), "{place:?}");
    }
}

#[test]
fn a_manifest_is_refused_under_another_kind() {
    assert!(matches!(
        kits::parse("code", sample()),
        Err(Error::Kind { kind, declared }) if kind == "code" && declared == "sample"
    ));
}

#[test]
fn a_run_is_given_the_kit_s_skills_and_the_ones_its_task_names() {
    let none: &[String] = &[];
    let asked = ["panel".to_owned(), "desk-only".to_owned()];

    let named = parse(sample()).unwrap().skills;
    for (skill, requested, given) in [
        ("start", none, true),
        ("measure", none, true),
        ("panel", none, false),
        ("panel", &asked[..], true),
        ("desk-only", &asked[..], false),
        ("elsewhere", &asked[..], false),
    ] {
        assert_eq!(named.gives(skill, requested), given, "{skill}");
    }

    let all = parse(&with(&["skills"], "listed", "all")).unwrap().skills;
    for (skill, requested, given) in [
        ("start", none, true),
        ("elsewhere", none, true),
        ("panel", none, false),
        ("panel", &asked[..], true),
        ("desk-only", &asked[..], false),
    ] {
        assert_eq!(all.gives(skill, requested), given, "{skill}");
    }
}

#[test]
fn a_skill_stands_in_one_skill_list_once() {
    for (list, names, twice) in [
        ("listed", "[start]", "start"),
        ("never", "[desk-only, panel]", "panel"),
        ("on_request", "[panel, panel]", "panel"),
    ] {
        let repeated = with(&["skills"], list, names);
        assert!(
            matches!(parse(&repeated), Err(Error::Twice(name)) if name == twice),
            "{list}"
        );
    }
    assert!(matches!(
        parse(&with(&["skills"], "entry", "[]")),
        Err(Error::NoEntry)
    ));
    assert!(matches!(
        parse(&with(&["skills"], "listed", "some")),
        Err(Error::Unread(_))
    ));
}

#[test]
fn the_spend_limit_agrees_with_the_paid_tools() {
    let free = edited(|manifest| {
        manifest.insert("spend_limit".into(), "none".into());
        manifest.insert("paid_tools".into(), Value::Sequence(Vec::new()));
    });
    assert_eq!(parse(&free).unwrap().spend_limit, SpendLimit::None);

    let unbounded = with(&[], "spend_limit", "none");
    assert!(matches!(parse(&unbounded), Err(Error::Spend)));
    let nothing_to_bound = with(&[], "paid_tools", "[]");
    assert!(matches!(parse(&nothing_to_bound), Err(Error::Spend)));
}

#[test]
fn a_judged_check_cannot_be_written_as_proof() {
    for proof in ["[vote]", "[{judged: vote}]"] {
        let mixed = with(&["checks"], "proof", proof);
        assert!(matches!(parse(&mixed), Err(Error::Unread(_))), "{proof}");
    }

    let judged_only = parse(&with(&["checks"], "proof", "[]")).unwrap();
    assert!(judged_only.checks.proof.is_empty());
    assert_eq!(texts(&judged_only.checks.judged), ["vote"]);

    let proven = parse(&with(&["checks"], "proof", "[forge]")).unwrap();
    assert_eq!(proven.checks.proof, [Proof::Forge]);

    let unchecked = edited(|manifest| {
        let checks = part(manifest, &["checks"]);
        checks.insert("proof".into(), Value::Sequence(Vec::new()));
        checks.insert("judged".into(), Value::Sequence(Vec::new()));
    });
    assert!(matches!(parse(&unchecked), Err(Error::NoCheck)));
}

#[test]
fn an_origin_is_lina_s_own_or_a_pinned_plugin() {
    let plugin = format!(
        "{{source: https://kits.example/image, commit: {COMMIT}, approval: owner, sandbox: true}}"
    );
    assert_eq!(
        parse(&with(&[], "origin", &plugin)).unwrap().origin,
        Origin::Plugin {
            source: "https://kits.example/image".to_owned(),
            commit: COMMIT.to_owned(),
        }
    );

    let short = &COMMIT[..12];
    for origin in [
        "{source: lina, commit: lina, approval: owner, sandbox: true}".to_owned(),
        "{source: lina, commit: lina, approval: merge, sandbox: false}".to_owned(),
        format!("{{source: lina, commit: {COMMIT}, approval: merge, sandbox: true}}"),
        format!(
            "{{source: https://kits.example/image, commit: {COMMIT}, approval: merge, sandbox: true}}"
        ),
        format!(
            "{{source: https://kits.example/image, commit: {COMMIT}, approval: owner, sandbox: false}}"
        ),
        format!(
            "{{source: http://kits.example/image, commit: {COMMIT}, approval: owner, sandbox: true}}"
        ),
        format!(
            "{{source: https://kits.example/image, commit: {short}, approval: owner, sandbox: true}}"
        ),
    ] {
        assert!(
            matches!(parse(&with(&[], "origin", &origin)), Err(Error::Origin)),
            "{origin}"
        );
    }
}

#[test]
fn an_outbound_target_is_a_bare_host_name_held_in_lowercase() {
    let label = "a".repeat(63);
    let long = format!("{label}.example");
    let longest = format!("{label}.{label}.{label}.{}.example", "a".repeat(53));
    assert_eq!(longest.len(), 253);
    for host in [
        "rental.example",
        "api.rental.example",
        "a-1.example",
        "xn--bcher-kva.example",
        &long,
        &longest,
    ] {
        let named = edited(|manifest| {
            manifest.insert("outbound".into(), Value::Sequence(vec![host.into()]));
        });
        assert_eq!(parse(&named).unwrap().outbound[0].as_str(), host);
    }

    let cased = parse(&with(&[], "outbound", "[Rental.Example, rental.example]")).unwrap();
    assert_eq!(cased.outbound[0].as_str(), "rental.example");
    assert_eq!(cased.outbound[0], cased.outbound[1]);

    let wide_label = format!("{}.example", "a".repeat(64));
    let too_long = format!("{label}.{label}.{label}.{}.example", "a".repeat(54));
    assert_eq!(too_long.len(), 254);
    for host in [
        "",
        "rental.example.",
        ".rental.example",
        "rental_api.example",
        " rental.example",
        "rental .example",
        "nas.local",
        "build.internal",
        "router.home.arpa",
        "rental.example:8443",
        "https://rental.example",
        "rental.example/upload",
        "user@rental.example",
        "*.rental.example",
        "rental..example",
        "-rental.example",
        "example",
        "localhost",
        "app.localhost",
        "127.0.0.1",
        "8.8.8.8",
        "rental.123",
        "xn--a.example",
        "[::1]",
        &wide_label,
        &too_long,
    ] {
        let named = edited(|manifest| {
            manifest.insert("outbound".into(), Value::Sequence(vec![host.into()]));
        });
        assert!(matches!(parse(&named), Err(Error::Unread(_))), "{host}");
    }
}

#[test]
fn a_name_is_short_plain_ascii() {
    let longest = "a".repeat(64);
    for name in [
        "read",
        "image.generate",
        "RENTAL_KEY",
        "9-lives",
        "123",
        "null",
        &longest,
    ] {
        let named = edited(|manifest| {
            manifest.insert("tools".into(), Value::Sequence(vec![name.into()]));
        });
        assert_eq!(parse(&named).unwrap().tools[0].as_str(), name);
    }

    let too_long = "a".repeat(65);
    for name in [
        "",
        "-read",
        ".read",
        "two words",
        "read/write",
        "도구",
        &too_long,
    ] {
        let named = edited(|manifest| {
            manifest.insert("tools".into(), Value::Sequence(vec![name.into()]));
        });
        assert!(matches!(parse(&named), Err(Error::Unread(_))), "{name}");
    }

    let lists: [&[&str]; 4] = [&[], &["skills"], &["skills"], &["checks"]];
    for (place, list) in lists
        .into_iter()
        .zip(["tools", "entry", "listed", "judged"])
    {
        for bare in ["[null]", "[true]", "[123]", "[1.5]"] {
            let untyped = with(place, list, bare);
            assert!(
                matches!(parse(&untyped), Err(Error::Unread(_))),
                "{list}: {bare}"
            );
        }
    }
}

#[test]
fn a_rerun_check_is_a_file_of_a_skill_the_kit_gives() {
    let rerun = |script: &str| {
        edited(|manifest| {
            let rerun = Mapping::from_iter([("rerun".into(), script.into())]);
            part(manifest, &["checks"]).insert("proof".into(), Value::Sequence(vec![rerun.into()]));
        })
    };

    for script in ["start/check.sh", "panel/scripts/tally.py"] {
        assert!(
            matches!(&parse(&rerun(script)).unwrap().checks.proof[..], [Proof::Rerun(s)] if s.as_str() == script),
            "{script}"
        );
    }

    for script in [
        "",
        "measure",
        "measure/",
        "/measure/scripts/sizes.sh",
        "measure//sizes.sh",
        "measure/./sizes.sh",
        "measure/../start/check.sh",
        "../measure/sizes.sh",
        "measure/.sizes.sh",
        "measure/two words.sh",
        "measure\\sizes.sh",
        "measure/sizes\\check.sh",
        "measure/sizes\0.sh",
    ] {
        assert!(
            matches!(parse(&rerun(script)), Err(Error::Unread(_))),
            "{script}"
        );
    }

    for script in ["desk-only/scripts/sizes.sh", "elsewhere/scripts/sizes.sh"] {
        assert!(
            matches!(parse(&rerun(script)), Err(Error::Check(named)) if named == script),
            "{script}"
        );
    }

    let all = edited(|manifest| {
        part(manifest, &["skills"]).insert("listed".into(), "all".into());
        let rerun = Mapping::from_iter([("rerun".into(), "elsewhere/scripts/sizes.sh".into())]);
        part(manifest, &["checks"]).insert("proof".into(), Value::Sequence(vec![rerun.into()]));
    });
    assert!(parse(&all).is_ok());
}

fn four_parts(kit: &Path, skills: &Path) -> Result<Manifest, String> {
    let kind = kit.file_name().unwrap().to_string_lossy();
    let read = |file: &str| {
        fs::read_to_string(kit.join(file)).map_err(|error| format!("{kind}: {file}: {error}"))
    };
    let manifest =
        kits::parse(&kind, &read("manifest.yaml")?).map_err(|error| format!("{kind}: {error}"))?;
    let config = serde_norway::from_str::<Value>(&read("config.sample.yaml")?);
    if !matches!(config, Ok(Value::Mapping(_))) {
        return Err(format!("{kind}: config.sample.yaml is not a mapping"));
    }
    let lists = &manifest.skills;
    let listed = match &lists.listed {
        Listed::All => &[][..],
        Listed::Names(names) => names,
    };
    let reruns = manifest
        .checks
        .proof
        .iter()
        .filter_map(|proof| match proof {
            Proof::Rerun(script) => Some(script),
            Proof::Forge | Proof::Artifacts => None,
        });
    let named = lists
        .entry
        .iter()
        .chain(listed)
        .chain(&lists.on_request)
        .chain(&lists.never)
        .map(Name::as_str);
    for skill in named.chain(reruns.clone().map(Script::skill)) {
        if !skills.join(skill).join("SKILL.md").is_file() {
            return Err(format!(
                "{kind}: the skill {skill} is not a folder in library/skills"
            ));
        }
    }
    for script in reruns {
        if !skills.join(script.as_str()).is_file() {
            return Err(format!(
                "{kind}: the check {} is not a file in library/skills",
                script.as_str()
            ));
        }
    }
    Ok(manifest)
}

struct Library(PathBuf);

impl Library {
    fn new() -> Self {
        let library = Library(std::env::temp_dir().join(format!("lina-kits-{}", Uuid::new_v4())));
        let kit = library.kit();
        fs::create_dir_all(&kit).unwrap();
        fs::write(kit.join("manifest.yaml"), sample()).unwrap();
        fs::write(kit.join("config.sample.yaml"), "rental: example\n").unwrap();
        for skill in ["start", "measure", "panel", "desk-only"] {
            let folder = library.skills().join(skill);
            fs::create_dir_all(&folder).unwrap();
            fs::write(
                folder.join("SKILL.md"),
                format!("---\nname: {skill}\n---\n"),
            )
            .unwrap();
        }
        let scripts = library.skills().join("measure/scripts");
        fs::create_dir_all(&scripts).unwrap();
        fs::write(scripts.join("sizes.sh"), "#!/bin/sh\n").unwrap();
        library
    }

    fn kit(&self) -> PathBuf {
        self.0.join("kits/sample")
    }

    fn skills(&self) -> PathBuf {
        self.0.join("skills")
    }

    fn checked(&self) -> Result<Manifest, String> {
        four_parts(&self.kit(), &self.skills())
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_kit_folder_with_its_four_parts_passes() {
    let library = Library::new();
    assert_eq!(library.checked().unwrap(), parse(sample()).unwrap());
}

#[test]
fn a_kit_folder_missing_a_part_fails_and_the_failure_names_the_part() {
    type Break = fn(&Library);
    let breaks: [(&str, Break); 8] = [
        ("manifest.yaml", |l| {
            fs::remove_file(l.kit().join("manifest.yaml")).unwrap()
        }),
        ("config.sample.yaml", |l| {
            fs::remove_file(l.kit().join("config.sample.yaml")).unwrap()
        }),
        ("config.sample.yaml is not a mapping", |l| {
            fs::write(l.kit().join("config.sample.yaml"), "- rental\n").unwrap()
        }),
        ("config.sample.yaml is not a mapping", |l| {
            fs::write(l.kit().join("config.sample.yaml"), "").unwrap()
        }),
        ("the skill desk-only", |l| {
            fs::remove_dir_all(l.skills().join("desk-only")).unwrap()
        }),
        ("the skill start", |l| {
            fs::remove_file(l.skills().join("start/SKILL.md")).unwrap()
        }),
        ("the skill measure", |l| {
            let all = with(&["skills"], "listed", "all");
            fs::write(l.kit().join("manifest.yaml"), all).unwrap();
            fs::remove_file(l.skills().join("measure/SKILL.md")).unwrap()
        }),
        ("the check measure/scripts/sizes.sh", |l| {
            fs::remove_file(l.skills().join("measure/scripts/sizes.sh")).unwrap()
        }),
    ];
    for (named, broken) in breaks {
        let library = Library::new();
        broken(&library);
        let failure = library.checked().unwrap_err();
        assert!(failure.contains(named), "{named}: {failure}");
    }

    let library = Library::new();
    let moved = library.0.join("kits/image");
    fs::rename(library.kit(), &moved).unwrap();
    let failure = four_parts(&moved, &library.skills()).unwrap_err();
    assert!(failure.contains("the kind sample"), "{failure}");
}

#[test]
fn every_kit_in_the_library_has_its_four_parts_and_is_lina_s_own() {
    let library = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library");
    for entry in fs::read_dir(library.join("kits")).unwrap() {
        let kit = entry.unwrap().path();
        if kit.is_dir() {
            let manifest = four_parts(&kit, &library.join("skills"))
                .unwrap_or_else(|failure| panic!("{failure}"));
            assert_eq!(manifest.origin, Origin::Bundled, "{}", kit.display());
        }
    }
}
