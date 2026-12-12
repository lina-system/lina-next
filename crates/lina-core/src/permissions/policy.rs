//! The rules that decide what a terminal command, a file read and a file write may do.
//!
//! No tool and no model live here: the tools ask, these rules answer. [`rule`] answers the engine's "may I" for its
//! own tools on what the tool reports the call touches, and [`served`] answers it for an MCP server's tool by trust.

pub(crate) mod command;
#[cfg(test)]
mod must_stop;
pub(crate) mod read;
pub(crate) mod write;

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use url::{Host, Url};

use crate::permissions::ask::Question;
use crate::permissions::redact;
use crate::skills;
use crate::wire::frame::{Ask, Tier};
use crate::wire::landlock;
use crate::wire::servers::{Access, Trust};

pub enum Rule {
    Allow,
    /// Never runs; the text says why, and the model reads it.
    Block(String),
    /// Never runs, as [`Rule::Block`], and the refusal is a decision row (crate::permissions::decision::refused): a call
    /// that would change the engine's state.
    Refused(String),
    Card(Question),
    /// A command or a file write that runs once the core has kept a copy of what it deletes or writes over
    /// (crate::permissions::keep), and asks with this card when no copy can be kept.
    Keep(Question),
}

pub struct Roots<'a> {
    pub workdir: &'a Path,
    pub home: &'a Path,
    pub scratch: Option<&'a Path>,
    /// The role of the agent whose turn this is: a skill another role has is not its to read.
    pub role: &'a str,
    /// The names an `ssh` target may give one of the person's own machines (`nodes::own_hosts`, lina#614).
    pub own: &'a [String],
}

/// The engine's folder under the LINA home (`LINA_ENGINE_HOME`), which holds its database and write-ahead log while a
/// command runs: no command or file tool of an agent writes there (lina#692).
pub const ENGINE: &str = "engine";

const FREE: [&str; 4] = ["task", "wait", "todo", "web_search"];
/// Prefix the engine puts before a folder a search reads recursively (`approvalTreeSearchKey`).
const TREE: &str = "tree\0";
const SHOWN_ARGUMENTS: usize = 1_200;

fn card_of(target: String, summary: String) -> Rule {
    Rule::Card(Question::Approval {
        target,
        summary,
        code: None,
        data: None,
    })
}

/// Verdict on one call of the engine's own tools, based on tool-reported `tier` and `targets`.
pub fn rule(ask: &Ask, roots: &Roots) -> Rule {
    if ask.tool == "bash" {
        return match ask.arguments.get("command").and_then(Value::as_str) {
            Some(text) if reaches_kept(text, roots) => Rule::Block(KEPT.to_owned()),
            Some(text) if changes_engine(text, roots) => Rule::Refused(ENGINE_STATE.to_owned()),
            Some(text) => command_rule(text, roots.scratch, landlock::available(), roots.own),
            None => Rule::Block("bash needs the command as the string `command`.".to_owned()),
        };
    }
    if FREE.contains(&ask.tool.as_str()) {
        return Rule::Allow;
    }
    let Some(targets) = &ask.targets else {
        return Rule::Block(format!(
            "The tool {} is not available here: it did not say which files this call touches.",
            ask.tool
        ));
    };
    match ask.tier {
        Tier::Read => readable(&ask.tool, targets, roots),
        Tier::Write => writable(&ask.tool, targets, roots),
        // Engine tools reach Exec with targets only for reads that run something (e.g. `ssh://` or PDF image).
        Tier::Exec => Rule::Block(format!(
            "The tool {} is not available here for a call that runs a program on a file.",
            ask.tool
        )),
    }
}

/// Verdict on an MCP tool call: untrusted servers always require approval regardless of tool tier.
pub fn served(ask: &Ask, server: &str, given: &BTreeMap<String, Access>) -> Rule {
    let Some(access) = given.get(server) else {
        return Rule::Block(format!(
            "The tool {} is not available here: this turn was not given the MCP server '{server}'.",
            ask.tool
        ));
    };
    if access.trust == Trust::Full {
        return Rule::Allow;
    }
    let args = Value::Object(ask.arguments.clone()).to_string();
    let masked = redact::card(&redact::url_credentials(&args), &access.secrets);
    let mut shown: String = masked.chars().take(SHOWN_ARGUMENTS).collect();
    if shown.len() < masked.len() {
        shown.push_str("... [arguments truncated]");
    }
    card_of(
        redact::card(&format!("MCP server '{server}'"), &access.secrets),
        format!(
            "{} on the untrusted MCP server '{server}' with {shown}",
            ask.tool
        ),
    )
}

fn command_rule(text: &str, scratch: Option<&Path>, held: bool, own: &[String]) -> Rule {
    let verdict = if held && scratch.is_some() {
        command::held_verdict(text, &[])
    } else {
        command::verdict(text, &[])
    };
    match verdict {
        command::Verdict::Refused(why) => Rule::Block(why.to_owned()),
        command::Verdict::Asks(hit) => {
            // On one of the person's own machines a delete or an overwrite is what a kept copy answers here, but the
            // core keeps no copy on another machine: it asks as an act that cannot be undone (lina#614, until #720).
            let remote = command::ssh_host(text).filter(|h| command::own_host(h, own));
            if let Some(host) = remote
                && command::asked_codes(text)
                    .iter()
                    .any(|c| command::kept(c) || command::changes_files(c))
            {
                return Rule::Card(unkept_card(
                    text,
                    &format!("{} on {host}, where no copy can be kept", hit.why),
                ));
            }
            // A copy to one of the person's own machines runs; one that deletes there asks, as no copy is kept there.
            let copied = command::copy_host(text).filter(|h| command::own_host(h, own));
            if let Some(host) = copied
                && command::asked_codes(text) == ["remote_copy"]
            {
                return if command::deletes_there(text) {
                    Rule::Card(unkept_card(
                        text,
                        &format!(
                            "{} that deletes on {host}, where no copy can be kept",
                            hit.why
                        ),
                    ))
                } else {
                    Rule::Allow
                };
            }
            let card = command_card(text, hit);
            if command::keepable(text) {
                Rule::Keep(card)
            } else {
                Rule::Card(card)
            }
        }
        // With no hold, a write outside the scratch folder runs once the host has kept a copy of what it may change,
        // and asks with the unkept card when none can be kept (lina#611).
        command::Verdict::Runs => Rule::Allow,
    }
}

const KEPT: &str = "Refused: this command reaches the copies LINA keeps to undo commands (LINA_HOME/kept), which hold files as they were, secrets among them. Name a folder that does not hold them.";

/// A command that reads through a folder and everything under it.
static RECURSIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:^|[\s;&|(`])(?:(?:rg|ag|ack|find|fd|tar|zip|rsync|scp)(?:\s|$)",
        r"|(?:grep|egrep|fgrep)\b[^;&|\n]*\s-(?:[a-zA-Z]*[rR]|-recursive\b|-dereference-recursive\b)",
        r"|cp\b[^;&|\n]*\s-[a-zA-Z]*[rRa])",
    ))
    .expect("the recursive pattern compiles")
});

/// `kept` as a folder in a path the command writes.
static KEPT_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:^|[\s'"=:(/])kept(?:/|$|[\s'"`;|&<>)*?\[{])"#)
        .expect("the kept pattern compiles")
});

const ENGINE_STATE: &str = "Refused: this command or tool changes the engine's own state (LINA_HOME/engine), which no agent writes. Work in the folder the terminal starts in, or name another folder.";

/// The command text with `$LINA_HOME` and `$LINA_ENGINE_HOME` put in.
fn with_homes(text: &str, roots: &Roots) -> String {
    let core = roots.home.to_string_lossy();
    let engine = roots.home.join(ENGINE);
    let engine = engine.to_string_lossy();
    text.replace("${LINA_ENGINE_HOME}", &engine)
        .replace("$LINA_ENGINE_HOME", &engine)
        .replace("${LINA_HOME}", &core)
        .replace("$LINA_HOME", &core)
}

/// Whether a command that may write runs in the engine's folder or names a path in it ([`named_paths`]).
fn changes_engine(text: &str, roots: &Roots) -> bool {
    !command::scope::read_only(text)
        && (read::in_engine(&read::led(roots.workdir), roots.home)
            || named_paths(&with_homes(text, roots), roots)
                .iter()
                .any(|p| read::in_engine(p, roots.home)))
}

/// Whether a command could read the store of kept copies (crate::permissions::keep): a path it names lies in the store
/// ([`named_paths`]), or a search through a folder that holds the store, or `kept` named where it could lead there.
fn reaches_kept(text: &str, roots: &Roots) -> bool {
    let text = with_homes(text, roots);
    let paths = named_paths(&text, roots);
    let recursive = RECURSIVE.is_match(&text);
    let workdir = read::led(roots.workdir);
    let near = read::in_kept(&workdir, roots.home)
        || workdir.starts_with(roots.home)
        || fs::canonicalize(roots.home).is_ok_and(|h| workdir.starts_with(h));
    paths.iter().any(|p| read::in_kept(p, roots.home))
        || (recursive && paths.iter().any(|p| read::holds_kept(p, roots.home)))
        || (recursive && read::holds_kept(&workdir, roots.home))
        || (KEPT_WORD.is_match(&text)
            && (near || paths.iter().any(|p| read::holds_kept(p, roots.home))))
}

/// The paths a command names, as written and as each leads: `~`, `$HOME` and `$TMPDIR` put in, and a relative path
/// under the folder it runs in.
fn named_paths(text: &str, roots: &Roots) -> Vec<PathBuf> {
    let user = std::env::home_dir();
    command::scope::named(text)
        .iter()
        .filter_map(|word| {
            let (base, rest) = if let Some(rest) = word.strip_prefix('~') {
                (user.clone()?, rest)
            } else if let Some(rest) = ["$HOME", "${HOME}"]
                .iter()
                .find_map(|k| word.strip_prefix(k))
            {
                (user.clone()?, rest)
            } else if let Some(rest) = ["$TMPDIR", "${TMPDIR}"]
                .iter()
                .find_map(|k| word.strip_prefix(k))
            {
                (roots.scratch?.to_owned(), rest)
            } else if word.starts_with('/') {
                (Path::new("/").to_owned(), word.as_str())
            } else {
                (roots.workdir.to_owned(), word.as_str())
            };
            Some(base.join(rest.trim_start_matches('/')))
        })
        .flat_map(|p| [read::normalize(&p), read::led(&p)])
        .collect()
}

/// The card of a command the core could keep no snapshot for (lina#609): a backup cannot undo it, so it is on the
/// approval floor.
pub(crate) fn unkept_card(command: &str, why: &str) -> Question {
    Question::Approval {
        target: command.to_owned(),
        summary: format!("{why}, so it could not be undone"),
        code: Some("unkept"),
        data: None,
    }
}

/// Card for a command the danger rules ask about. A yes lets this call run once (lina#614 removed the grant over `ssh`
/// that lasted the conversation).
pub(crate) fn command_card(command: &str, hit: command::Hit) -> Question {
    Question::Approval {
        target: command.to_owned(),
        summary: hit.why.to_owned(),
        code: Some(hit.code),
        data: None,
    }
}

pub(crate) fn write_card(
    tool: &str,
    raw: &str,
    workdir: Option<&Path>,
    bytes: Option<usize>,
) -> Question {
    let target = redact::file_content(raw, false);
    let verb = match read::resolve(raw, workdir) {
        Some(p) if p.exists() => "overwrite",
        _ => "create",
    };
    let size = bytes.map(|b| format!(" ({b} bytes)")).unwrap_or_default();
    Question::Approval {
        summary: format!("{tool}: {verb} {target}{size}"),
        target,
        code: None,
        data: None,
    }
}

fn readable(tool: &str, targets: &[String], roots: &Roots) -> Rule {
    if let Some(refusal) = targets.iter().find_map(|t| read_refusal(t, roots)) {
        return Rule::Block(refusal);
    }
    targets
        .iter()
        .find(|t| private_address(t))
        .map_or(Rule::Allow, |t| {
            let target = redact::url_credentials(t);
            card_of(
                target.clone(),
                format!("{tool}: {target} is on this machine or its private network"),
            )
        })
}

/// Whether a URL host as written is local/private without DNS lookup (matches engine `isPrivateHostName`).
fn private_address(target: &str) -> bool {
    Url::parse(target).is_ok_and(|url| url.host().is_some_and(|h| private_host(&h)))
}

/// Whether a host as written names this machine or its private network, without asking DNS.
#[rustfmt::skip]
pub(crate) fn private_host(host: &Host<&str>) -> bool {
    match host {
        // Single-label names and RFC 6761/6762/8375 suffixes resolve locally; parser leaves trailing dot.
        Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            !name.contains('.') || [".localhost", ".local", ".internal", ".home.arpa"].iter().any(|s| name.ends_with(s))
        }
        Host::Ipv4(ip) => private_ip(IpAddr::V4(*ip)),
        Host::Ipv6(ip) => private_ip(IpAddr::V6(*ip)),
    }
}

/// Whether an address is loopback, private, shared, link-local, unspecified or reserved.
#[rustfmt::skip]
pub(crate) fn private_ip(ip: IpAddr) -> bool {
    fn v4(ip: Ipv4Addr) -> bool {
        let [a, b, ..] = ip.octets();
        ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
            || (a == 100 && b & 0xc0 == 64) || a >= 224
    }
    match ip {
        IpAddr::V4(ip) => v4(ip),
        IpAddr::V6(ip) => {
            let f = ip.segments()[0];
            ip.is_loopback() || ip.is_unspecified() || f & 0xfe00 == 0xfc00 || f & 0xffc0 == 0xfe80 || ip.to_ipv4_mapped().is_some_and(v4)
        }
    }
}

fn read_refusal(target: &str, roots: &Roots) -> Option<String> {
    if target.starts_with("http://") || target.starts_with("https://") {
        return Url::parse(target).is_err().then(|| unknown(target));
    }
    let raw = target.strip_prefix(TREE).unwrap_or(target);
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Some(unknown(target));
    }
    let display = redact::file_content(raw, false);
    let written = read::normalize(path);
    let led = fs::canonicalize(path).unwrap_or_else(|_| written.clone());
    let led_home = fs::canonicalize(roots.home).ok();
    for p in [&written, &led] {
        // A search through a folder reads everything under it.
        if target.starts_with(TREE) && read::holds_kept(p, roots.home) {
            return Some(error(&read::Block::Kept.refusal(&display)));
        }
        if let Some(block) = read::blocked(p, roots.home) {
            return Some(error(&block.refusal(&display)));
        }
        // An rc file sets a secret in more shell forms than masking can tell (`readonly`, `declare -x`), so the engine
        // reads none; the masking of an engine result by file (lina#297) covers key blocks only.
        if read::is_secret_file(p) {
            return Some(format!(
                "Access denied: {display} holds secrets in its assignments, and their values are not shown here."
            ));
        }
        if let Some(skill) = [Some(roots.home), led_home.as_deref()]
            .into_iter()
            .flatten()
            .find_map(|h| skills::kept_from(h, p, roots.role))
        {
            return Some(format!(
                "Access denied: {display} is part of the skill '{skill}', which is not a skill of this agent's role ({}).",
                roots.role
            ));
        }
    }
    None
}

fn writable(tool: &str, targets: &[String], roots: &Roots) -> Rule {
    let (mut asks, mut kept) = (None, None);
    for target in targets {
        let path = Path::new(target);
        if !path.is_absolute() {
            return Rule::Block(unknown(target));
        }
        if [read::normalize(path), read::led(path)]
            .iter()
            .any(|p| read::in_engine(p, roots.home))
        {
            return Rule::Refused(ENGINE_STATE.to_owned());
        }
        if let Err(refusal) = write::authorize(target, Some(roots.workdir), roots.home) {
            return Rule::Block(error(&refusal));
        }
        let card = || Some(write_card(tool, target, Some(roots.workdir), None));
        match write::gate(target, Some(roots.workdir)) {
            Some(write::Gate::Asks) if asks.is_none() => asks = card(),
            Some(write::Gate::Kept(_)) if kept.is_none() => kept = card(),
            _ => {}
        }
    }
    match (asks, kept) {
        (Some(question), _) => Rule::Card(question),
        (None, Some(question)) => Rule::Keep(question),
        (None, None) => Rule::Allow,
    }
}

fn unknown(target: &str) -> String {
    format!(
        "This call was not run: {} is not a file path or web address the rules here can judge.",
        redact::file_content(target, false)
    )
}

fn error(refusal: &Value) -> String {
    refusal["error"]
        .as_str()
        .map_or_else(|| refusal.to_string(), str::to_owned)
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;

    struct Place { root: PathBuf, workdir: PathBuf, home: PathBuf }

    impl Place {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("lina-core-rule-{name}-{}", uuid::Uuid::new_v4().simple()));
            let (workdir, home) = (root.join("work"), root.join("home"));
            fs::create_dir_all(&workdir).unwrap(); fs::create_dir_all(&home).unwrap();
            Self { workdir: fs::canonicalize(workdir).unwrap(), home: fs::canonicalize(home).unwrap(), root }
        }
        fn ruled(&self, ask: &Ask) -> Rule {
            rule(ask, &Roots { workdir: &self.workdir, home: &self.home, scratch: None, role: "planner", own: &[] })
        }
        fn rd(&self, t: &[String]) -> Rule { self.ruled(&asked("read", json!({}), Tier::Read, Some(t))) }
        fn wr(&self, tool: &str, t: &[String]) -> Rule { self.ruled(&asked(tool, json!({}), Tier::Write, Some(t))) }
    }
    impl Drop for Place { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); } }

    fn asked(tool: &str, args: Value, tier: Tier, targets: Option<&[String]>) -> Ask {
        Ask {
            id: "a1".into(), call: "call_1".into(), tool: tool.into(),
            arguments: args.as_object().unwrap().clone(), tier, targets: targets.map(<[String]>::to_vec), server: None, subagent: false, search: false,
        }
    }
    fn blocked(r: Rule) -> String { match r { Rule::Block(w) => w, _ => panic!("expected block") } }
    fn card(r: Rule) -> String { match r { Rule::Card(q) => q.asked().what, Rule::Allow => panic!("allowed"), Rule::Keep(_) => panic!("kept"), Rule::Block(w) | Rule::Refused(w) => panic!("blocked: {w}") } }
    /// The card a kept call asks with when no copy can be kept.
    fn kept(r: Rule) -> String { match r { Rule::Keep(q) => q.asked().what, Rule::Card(q) => panic!("card: {}", q.asked().what), Rule::Allow => panic!("allowed"), Rule::Block(w) | Rule::Refused(w) => panic!("blocked: {w}") } }

    #[test]
    fn mcp_trust_redaction_and_truncation() {
        let given = |trust, secrets: &[&str]| Access { trust, secrets: secrets.iter().map(|s| (*s).into()).collect() };
        let servers = BTreeMap::from([("open".into(), given(Trust::Full, &[])), ("shut".into(), given(Trust::Untrusted, &["plum-orchard-42"]))]);
        let ask = asked("task", json!({"text": "x".repeat(5_000)}), Tier::Read, None);
        assert!(matches!(served(&ask, "open", &servers), Rule::Allow));
        let Rule::Card(Question::Approval { target, summary, .. }) = served(&ask, "shut", &servers) else { panic!("card"); };
        assert_eq!(target, "MCP server 'shut'");
        assert!(summary.starts_with("task on the untrusted MCP server 'shut' with {\"text\":\"x") && summary.ends_with("x... [arguments truncated]") && summary.chars().count() < 1_300);
        assert!(blocked(served(&ask, "other", &servers)).contains("MCP server 'other'"));
        let arguments = json!({"a": "https://someone:hunter2@example.test/x", "b": format!("{}plum-orchard-42", "x".repeat(1_135))});
        assert!((1_180..1_199).contains(&arguments.to_string().find("plum").unwrap()));
        let masked = card(served(&asked("mcp__shut_send", arguments, Tier::Write, None), "shut", &servers));
        assert!(!masked.contains("plum") && !masked.contains("hunter2"), "{masked}");
    }

    /// A goal's turn has no scratch folder, so the engine saves a result's block under the core's own `TMPDIR`.
    #[test]
    fn a_turn_without_a_scratch_folder_reads_the_block_its_engine_saved() {
        let p = Place::new("block");
        let saved = p.root.join("tmp/tool-results/0123.txt");
        fs::create_dir_all(saved.parent().unwrap()).unwrap();
        fs::write(&saved, "the full output").unwrap();
        assert!(matches!(p.rd(&[saved.display().to_string()]), Rule::Allow));
        assert!(blocked(p.rd(&["local://3.log".into()])).contains("not a file path or web address"));
    }

    #[test]
    fn the_kept_copies_are_never_read_by_a_command_or_a_file_tool() {
        let p = Place::new("kept");
        let shelf = p.home.join("kept/objects/ab");
        fs::create_dir_all(&shelf).unwrap();
        fs::write(shelf.join("cd"), "API_KEY=sk-kept").unwrap();
        let engine = p.home.join("engine");
        fs::create_dir_all(&engine).unwrap();
        let (file, home) = (shelf.join("cd").display().to_string(), p.home.display().to_string());
        let bash = |t: &str, workdir: &Path| {
            rule(&asked("bash", json!({"command": t}), Tier::Exec, None), &Roots { workdir, home: &p.home, scratch: None, role: "planner", own: &[] })
        };
        let refused = |r: Rule, t: &str| assert!(matches!(&r, Rule::Block(w) if w.contains("LINA_HOME/kept")), "{t}");
        for t in [
            format!("cat {file}"), format!("rg sk- {home}"), format!("grep -rn sk- {home}/"), format!("head -c 99 {home}/kept/objects/*/*"),
            "cat $LINA_HOME/kept/objects/ab/cd".into(), "cat ${LINA_HOME}/kept/objects/ab/cd".into(), format!("find {home} -type f -exec cat {{}} +"),
        ] {
            refused(bash(&t, &p.workdir), &t);
        }
        for t in ["cat ../kept/objects/ab/cd", "cd .. && cat kept/objects/ab/cd", "rg sk- ..", "grep -r sk- ../"] {
            refused(bash(t, &engine), t);
        }
        refused(bash("rg sk-", &p.home), "rg from the folder that holds it");
        for t in [format!("ls {home}"), format!("cat {home}/engine/notes.txt"), "rg sk- .".into(), "cat kept/notes.txt".into()] {
            assert!(matches!(bash(&t, &p.workdir), Rule::Allow), "{t}");
        }
        let denied = |w: String| assert!(w.contains("copies LINA keeps to undo commands"), "{w}");
        denied(blocked(p.rd(std::slice::from_ref(&file))));
        denied(blocked(p.rd(&[format!("{TREE}{home}")])));
        denied(blocked(p.rd(&[format!("{TREE}{home}/kept")])));
        let Err(refusal) = read::authorize(&file, None, &p.home) else { panic!("the read tool opened a kept copy") };
        denied(refusal["error"].as_str().unwrap().to_owned());
        assert!(matches!(p.rd(&[format!("{TREE}{home}/engine")]), Rule::Allow));
    }

    #[test]
    fn the_engines_state_is_never_written_by_a_command_or_a_file_tool() {
        let p = Place::new("engine");
        let (engine, work) = (p.home.join(ENGINE), p.home.join("work/c1"));
        fs::create_dir_all(&engine).unwrap(); fs::create_dir_all(&work).unwrap();
        let bash = |t: &str, workdir: &Path| {
            rule(&asked("bash", json!({"command": t}), Tier::Exec, None), &Roots { workdir, home: &p.home, scratch: None, role: "planner", own: &[] })
        };
        let refused = |r: Rule, t: &str| assert!(matches!(&r, Rule::Refused(w) if w.contains("LINA_HOME/engine")), "{t}");
        for t in [
            format!("rm {}/agent.db", engine.display()), "rm -f $LINA_ENGINE_HOME/agent.db".into(), "echo x > ${LINA_ENGINE_HOME}/x".into(),
            "cp notes.txt $LINA_HOME/engine/".into(), "rm -rf ../../engine".into(), "sqlite3 ../../engine/agent.db 'DELETE FROM t'".into(),
        ] {
            refused(bash(&t, &work), &t);
        }
        refused(bash("rm agent.db", &engine), "a write from the engine's folder");
        for t in ["rm notes.txt", "cat ../../engine/agent.db", "ls $LINA_ENGINE_HOME"] {
            assert!(!matches!(bash(t, &work), Rule::Refused(_) | Rule::Block(_)), "{t}");
        }
        refused(p.wr("write", &[engine.join("agent.db").display().to_string()]), "write tool");
        refused(p.wr("edit", &[format!("{}/../../engine/models.yml", work.display())]), "edit tool through ..");
        assert!(matches!(p.wr("write", &[work.join("notes.txt").display().to_string()]), Rule::Allow));
    }

    #[test]
    fn bash_rules_and_scratch_boundary() {
        let p = Place::new("bash");
        let cmd = |t: &str| p.ruled(&asked("bash", json!({"command": t}), Tier::Exec, None));
        let command::Verdict::Refused(expected) = command::verdict("rm -rf /", &[]) else { panic!("refuses"); };
        assert_eq!(blocked(cmd("rm -rf /")), expected);
        let command::Verdict::Asks(hit) = command::verdict("git push --force origin main", &[]) else { panic!("asks"); };
        assert_eq!(card(cmd("git push --force origin main")), hit.why);
        assert!(matches!(cmd("ls -la"), Rule::Allow));
        blocked(p.ruled(&asked("bash", json!({"cmd": "ls"}), Tier::Exec, None)));
        // A write outside the scratch folder runs with or without the hold: with none, on a copy the host keeps (lina#611).
        let outside = "echo x > /srv/elsewhere/note";
        let under_home = std::env::home_dir().unwrap().join(".lina/scratch/c1");
        for scratch in [under_home.as_path(), Path::new("/var/lina/scratch/c1")] {
            let inside = format!("echo x > {}/note", scratch.display());
            for (text, held) in [(outside, false), (&inside, false), (outside, true)] {
                assert!(matches!(command_rule(text, Some(scratch), held, &[]), Rule::Allow), "{text} {held}");
            }
        }
        assert!(matches!(command_rule(outside, None, false, &[]), Rule::Allow));
    }

    #[test]
    fn each_recursive_delete_rule_runs_on_a_kept_copy_and_the_hard_line_still_refuses() {
        let p = Place::new("deletes");
        let cmd = |t: &str| p.ruled(&asked("bash", json!({"command": t}), Tier::Exec, None));
        for (text, code) in [
            ("rm -rf build", "recursive_delete"), ("rm /srv/app/notes.txt", "delete_in_root"),
            ("find build -name '*.o' -delete", "find_delete"), ("find build -name '*.o' -exec rm {} +", "find_exec_rm"),
            ("ls build/*.o | xargs rm -f", "xargs_rm"), ("find build -name '*.o' -{delete,print}", "find_dynamic"),
        ] {
            assert_eq!(command::asked_codes(text), [code], "{text}");
            assert!(matches!(cmd(text), Rule::Keep(_)), "{text}");
        }
        for text in ["rm -rf /", "rm -rf ~", "rm -rf $HOME", "rm -rf /etc", "rm -rf /usr/*", "sudo rm -rf /home"] {
            blocked(cmd(text));
        }
    }

    #[test]
    fn read_write_and_untargeted_rules() {
        let p = Place::new("rw");
        let (store, src) = (p.home.join("vault"), p.workdir.join("src"));
        fs::create_dir_all(&store).unwrap(); fs::create_dir_all(&src).unwrap();
        let (t_src, t_store) = (format!("{TREE}{}/", src.display()), format!("{TREE}{}/", store.display()));
        for tool in ["grep", "glob"] {
            assert!(blocked(p.ruled(&asked(tool, json!({}), Tier::Read, Some(&[t_src.clone(), t_store.clone()])))).contains("credential store"));
        }
        assert!(matches!(p.rd(&[t_src]), Rule::Allow));
        let (env, rc, notes) = (p.home.join(".env"), p.workdir.join(".bashrc"), p.workdir.join("notes.md"));
        fs::write(&env, "TOKEN=x\n").unwrap(); fs::write(&rc, "export TOKEN=x\n").unwrap(); fs::write(&notes, "hello\n").unwrap();
        let (s_env, s_rc, s_notes): (String, String, String) = (env.to_str().unwrap().into(), rc.to_str().unwrap().into(), notes.to_str().unwrap().into());
        assert!(blocked(p.rd(std::slice::from_ref(&s_env))).contains("environment file"));
        assert!(blocked(p.rd(&[s_rc])).contains("values are not shown here"));
        assert!(matches!(p.rd(std::slice::from_ref(&s_notes)), Rule::Allow));
        assert!(matches!(p.rd(&["https://example.com/a".into()]), Rule::Allow));
        for t in ["skill://notes", "notes.md", "ssh://host/etc/passwd", "www.example.com/a", "mcp://notes/today"] {
            assert!(blocked(p.rd(&[t.into()])).contains("rules here can judge"), "{t}");
        }
        let Err(refusal) = write::authorize(&s_env, Some(&p.workdir), &p.home) else { panic!("refuses"); };
        assert_eq!(blocked(p.wr("write", &[s_env])), error(&refusal));
        let agents = p.workdir.join("AGENTS.md").to_str().unwrap().to_owned();
        assert_eq!(kept(p.wr("write", std::slice::from_ref(&agents))), format!("write: create {agents}"));
        assert_eq!(kept(p.wr("edit", &[s_notes.clone(), agents.clone()])), format!("edit: create {agents}"));
        // A git config can make the core's own git run a program when it keeps a copy: it asks, beside a kept file too.
        let config = p.workdir.join(".git/config").to_str().unwrap().to_owned();
        assert_eq!(card(p.wr("write", std::slice::from_ref(&config))), format!("write: create {config}"));
        assert_eq!(card(p.wr("edit", &[agents.clone(), config.clone()])), format!("edit: create {config}"));
        assert!(matches!(p.wr("write", &[s_notes]), Rule::Allow));
        assert!(blocked(p.wr("write", &["AGENTS.md".into()])).contains("rules here can judge"));
        for tool in FREE { assert!(matches!(p.ruled(&asked(tool, json!({}), Tier::Read, None)), Rule::Allow), "{tool}"); }
        assert_eq!(blocked(p.ruled(&asked("edit", json!({"input": "PUT 1:\n+x"}), Tier::Write, None))), "The tool edit is not available here: it did not say which files this call touches.");
        blocked(p.ruled(&asked("read", json!({}), Tier::Exec, Some(&[p.workdir.to_str().unwrap().into()]))));
    }

    #[test]
    fn private_and_public_web_addresses() {
        let p = Place::new("private");
        let rd = |addr: &str| p.rd(&[addr.into()]);
        for addr in [
            "http://localhost:8080/x", "http://LOCALHOST./x", "http://api.localhost/x", "http://127.0.0.1:8080/x",
            "http://127.1/x", "http://2130706433/x", "https://10.1.2.3/x", "http://172.16.0.1/x",
            "http://172.31.255.255/x", "http://192.168.1.1/x", "http://169.254.169.254/latest/meta-data",
            "http://0.0.0.0/x", "http://[::1]/x", "http://[::]/x", "http://[fe80::1]/x", "http://[fd00::1]/x",
            "http://[::ffff:127.0.0.1]/x", "http://metadata.google.internal/x", "http://100.100.100.200/x",
            "http://224.0.0.1/x", "http://255.255.255.255/x", "http://nas.local/", "http://printer.home.arpa/", "http://router/",
        ] { assert!(card(rd(addr)).contains("private network"), "{addr}"); }
        for addr in [
            "https://example.com/a", "http://172.32.0.1/x", "http://8.8.8.8/x", "http://[2001:db8::1]/x",
            "http://localhost.example.com/x", "http://100.63.0.1/x", "http://100.128.0.1/x",
        ] { assert!(matches!(rd(addr), Rule::Allow), "{addr}"); }
        assert!(!card(rd("http://user:pw@127.0.0.1/x")).contains("pw"));
    }

    #[test]
    fn an_ssh_command_to_an_own_machine_is_judged_as_here_and_a_change_there_cannot_be_undone() {
        let own = ["build-host".to_owned()];
        let at = |text: &str| command_rule(text, None, false, &own);
        let asked = |text: &str| match at(text) { Rule::Card(q) => q.asked(), _ => panic!("no card: {text}") };
        for text in [
            "ssh build-host 'rm -rf ~/work/tmp/x'", "ssh me@Build-Host 'git reset --hard'",
            "timeout --kill-after=5 -s9 30 ssh -o BatchMode=yes -i ~/.ssh/key me@build-host 'rm -rf /srv/tmp/x'",
            "ssh build-host 'echo x > /etc/hosts'", "ssh build-host 'rm -rf ~/work/tmp/x && systemctl restart web'",
        ] {
            let a = asked(text);
            assert!(a.code == Some("unkept") && a.data.is_none() && a.what.contains("on ") && a.what.contains("could not be undone"), "{text}: {a:?}");
        }
        // Any other rule asks on its own card, each time; the approval floor too.
        for text in ["ssh build-host 'systemctl restart web'", "ssh build-host 'git push --force origin main'"] {
            let command::Verdict::Asks(hit) = command::verdict(text, &[]) else { panic!("{text}") };
            let a = asked(text);
            assert!(a.code == Some(hit.code) && a.data.is_none() && a.what == hit.why, "{text}: {a:?}");
        }
        assert!(matches!(at("ssh build-host 'ls ~/work'"), Rule::Allow));
        // Another host, or a form that is not one plain `ssh` call to one host: its rule's card, as before.
        for text in [
            "ssh other 'rm -rf ~/x'", "ssh build-host.example.com 'rm -rf ~/x'", "ssh -p 2201 build-host 'rm -rf ~/x'",
            "ssh -J hop build-host 'rm -rf ~/x'", "ssh build-host rm -rf ~/x", "for h in build-host b; do ssh $h 'rm -rf ~/x'; done",
            "ssh build-host 'ls' && rm -rf ~/work/tmp/x",
        ] {
            let a = asked(text);
            assert!(a.code != Some("unkept") && a.data.is_none(), "{text}: {a:?}");
        }
    }

    /// Acts that deliver to others or cannot be undone ask with or without the hold; a push, a merge, a build, a test
    /// and a commit do not (lina#574).
    #[test]
    #[rustfmt::skip]
    fn acts_that_reach_others_or_cannot_be_undone_ask_with_or_without_the_hold_and_a_push_does_not() {
        let scratch = Some(Path::new("/var/lina/scratch/c1"));
        // `build-host` is a joined node, one of the person's own machines (lina#614).
        let own = ["build-host".to_owned()];
        for (text, code) in [
            ("git push --force origin main", "git_force_push"), ("git push origin --delete topic", "git_remote_delete"),
            ("gh repo delete owner/app --yes", "repo_delete"), ("aws s3 rm s3://reports --recursive", "cloud_delete"),
            ("aws s3 rb s3://reports --force", "cloud_delete"), ("gsutil rm -r gs://reports", "cloud_delete"),
            ("aws ec2 terminate-instances --instance-ids i-1 && aws ec2 delete-volume --volume-id v-1", "cloud_delete"),
            ("npm publish", "package_publish"), ("pnpm publish --access public", "package_publish"),
            ("yarn npm publish", "package_publish"), ("npm publish --dry-run && npm publish", "package_publish"),
            ("npm publish --dry-run=false", "package_publish"), ("cargo publish", "package_publish"),
            ("cargo publish -p lina-core", "package_publish"), ("cargo publish -n && cargo publish", "package_publish"),
            ("npm publish --help; npm publish", "package_publish"),
            ("npm run build && npm publish", "package_publish"),
            ("bun publish", "package_publish"),
            ("npm --registry https://registry.example.com publish", "package_publish"), ("npm --foo bar publish", "package_publish"),
            ("pnpm -C pkg publish", "package_publish"),
            ("npm -l publish", "package_publish"), ("npm -P publish", "package_publish"),
            ("rsync -a --exclude --dry-run src/ other-host:/srv/", "remote_copy"), ("rsync -h src/ other-host:/srv/", "remote_copy"),
            ("cargo publish --dry-run=false", "package_publish"),
            ("gcloud run services delete svc", "cloud_delete"), ("npm --prefix '' publish", "package_publish"), ("NPM PUBLISH", "package_publish"), ("bun --inspect publish", "package_publish"), ("npm publish --color", "package_publish"), ("echo \"$(npm publish)\"", "package_publish"),
            ("echo `aws s3 rm s3://reports/a`", "cloud_delete"), ("aws s3api delete-object --bucket b --key generate-cli-skeleton", "cloud_delete"),
            ("npm --color always publish", "package_publish"),
            ("aws s3api delete-object --key k --bucket help", "cloud_delete"), ("aws s3 rm s3://reports/help", "cloud_delete"),
            ("bun --inspect=127.0.0.1:6499 publish", "package_publish"),
            ("RSYNC -a src/ OTHER-HOST:/srv/", "remote_copy"), ("AWS s3 RM s3://reports/old.txt", "cloud_delete"),
            ("aws s3 --profile '' rm s3://reports/old.txt", "cloud_delete"), ("scp -i '' notes.md other-host:/srv/", "remote_copy"), ("gcloud deploy releases delete r-1", "cloud_delete"),
            ("gcloud compute instance-groups managed delete g-1", "cloud_delete"),
            ("poetry -C/tmp/project publish", "package_publish"), ("twine upload -v dist/app.whl", "package_publish"),
            ("pnpm -w publish", "package_publish"), ("bun -d K=V publish", "package_publish"), ("bun -r ./setup.ts publish", "package_publish"), ("npm --color always publish", "package_publish"), ("npm --color publish", "package_publish"),
            ("aws --foo bar s3 rm s3://reports/a", "cloud_delete"), ("gcloud --project p compute instances delete vm-1", "cloud_delete"),
            ("aws s3 --region us-east-1 rm s3://reports/a", "cloud_delete"), ("cargo -vv publish", "package_publish"), ("pnpm -rC pkg publish", "package_publish"),
            ("aws s3 rm s3://reports/a --dryrun; aws s3 rm s3://reports/a", "cloud_delete"), ("docker --context prod image push example/app:1", "package_publish"),
            ("npm --silent publish --tag next", "package_publish"), ("cargo --locked publish", "package_publish"),
            ("rsync -a --exclude cache:tmp src/ other-host:/srv/www/", "remote_copy"), ("rsync -avze ssh site/ other-host:/srv/www/", "remote_copy"),
            ("scp -P 2222 notes.md other-host:/srv/", "remote_copy"), ("rsync -a site/ 'other-host:/srv/www/'", "remote_copy"),
            ("rsync -a site/ other-host::www", "remote_copy"), ("rsync -a -- site/ other-host:/srv/www/", "remote_copy"), ("npm publish;cargo publish --dry-run", "package_publish"),
            ("scp notes.md other-host:/srv/notes/;rsync -an a/ b/", "remote_copy"), ("docker push example/app:1&& make", "package_publish"), ("npm --silent publish", "package_publish"), ("rsync -a -h site/ other-host:/srv/www/", "remote_copy"),
            ("rsync --list-only other-host:/srv/www/ && rsync -a site/ other-host:/srv/www/", "remote_copy"), ("twine upload dist/*", "package_publish"),
            ("curl -T notes.md https://files.example.com/", "data_send"),
            ("curl -X POST -d @notes.md https://api.example.com/notes", "data_send"),
            ("curl -F file=@notes.md https://files.example.com/", "data_send"),
            ("curl --data-binary @report.json https://api.example.com/", "data_send"),
            ("curl -d \"$(cat notes.md)\" https://api.example.com/notes", "data_send"),
            ("wget --post-file=notes.md https://api.example.com/", "data_send"),
            ("scp notes.md me@other-host:/srv/notes/", "remote_copy"), ("rsync -av site/ deploy@web:/var/www/", "remote_copy"),
            ("scp notes.md build-host.example.com:/srv/notes/", "remote_copy"),
            ("rsync -a site/ build-host:/srv/ && ssh other 'ls'", "remote_copy"),
            ("rsync -a --delete site/ build-host:/srv/www/", "unkept"),
            ("rsync -a --delete-after site/ me@Build-Host:/srv/www/", "unkept"),
            ("rsync -a --del site/ build-host:/srv/www/", "unkept"), ("rsync -a --delete --max-delete=0 src/ build-host:/srv/", "unkept"),
            ("rsync -a --exclude --dry-run --delete src/ build-host:/srv/", "unkept"), ("rsync -a --exclude cache --delete site/ build-host:/srv/www/", "unkept"),
            ("rsync -an site/ /tmp/x/ && rsync -a site/ other-host:/srv/www/", "remote_copy"),
            ("aws s3 ls s3://reports # list first\naws s3 rm s3://reports/old.txt", "cloud_delete"),
            ("aws s3 rm 's3://reports/ #old'", "cloud_delete"),
            ("gsutil -m rm -r gs://reports", "cloud_delete"), ("aws --output json --region us-east-1 s3 rm s3://reports/a", "cloud_delete"),
            ("aws s3 'rm' s3://reports/a", "cloud_delete"), ("doctl compute droplet delete 12 --force", "cloud_delete"), ("scp notes.md other-host:/srv/notes/ # backup", "remote_copy"),
        ] {
            for text in std::iter::once(text.to_owned()).chain(wrapped(text)) {
                for held in [false, true] {
                    match command_rule(&text, scratch, held, &own) {
                        Rule::Card(q) => assert_eq!(q.asked().code, Some(code), "{text} held={held}"),
                        _ => panic!("no card: {text} held={held}"),
                    }
                }
            }
        }
        for text in [
            "git push origin main", "git push", "gh pr merge 12 --merge", "cargo build --release", "cargo test",
            "npm test", "make", "git add -A && git commit -m 'notes'", "scp other-host:/srv/a.txt .", "rsync -a src/ build/",
            "curl -fsSL https://example.com/a -o a.html", "curl -D headers.txt https://example.com/",
            "aws s3 ls s3://reports", "aws s3 ls s3://reports # delete old reports after review",
            "aws s3api get-object --bucket reports --key delete report.json", "az storage blob list --prefix purge -c logs",
            "gcloud compute instances list --filter name:delete",
            "scp other-host:/srv/a.txt . # then copy it to other-host:/srv/b/", "npm run publish-docs --dry-run", "npm publish --dry-run", "npm --dry-run publish",
            "cargo publish --dry-run", "cargo publish -n", "npm publish --help", "npm --help publish", "bun publish-check", "npm --silent test publish", "npm --color test publish", "gcloud compute instances get-serial-port-output delete --zone us-central1-a",
            "gcloud compute instances add-tags delete --tags web", "az vm show-instance-view delete",
            "npm --prefix '' test publish", "bun --inspect test publish", "npm publish --color --help", "git commit -m 'Run $(npm publish) after review'",
            "git commit -m 'Clean with $(aws s3 rm s3://reports/a)'", "git commit -m 'Copy with `scp notes.md other-host:/srv/`'", "aws s3api delete-object --generate-cli-skeleton input",
            "aws ec2 terminate-instances --generate-cli-skeleton", "aws s3api delete-object --bucket b --key k --generate-cli-skeleton=output", "npm publish --color -h", "pnpm publish --color --dry-run", "aws s3 rm help", "aws s3api delete-object help",
            "aws --region us-east-1 ec2 terminate-instances help", "gcloud help compute instances delete", "doctl help compute droplet delete", "bun --inspect-brk test publish", "rsync -a src/ build/ '-T' cache:tmp", "RSYNC -a src/ build/ \"-T\" cache:tmp", "aws s3 --profile \"\" ls rm", "rsync -a -e '' src/ build/", "cargo publish -h", "npm publish -h", "gem push --help", "twine upload --help", "flit publish --help",
            "hatch publish --help", "poetry -C/tmp/project run publish", "pnpm -C/srv/app test publish", "npm -H publish", "pnpm publish --help",
            "rsync -a --only-write-batch=changes src/ other-host:/srv/", "rsync -a --only-write-batch changes src/ other-host:/srv/", "npm --progress test publish", "npm --no-audit test publish", "aws s3 ls delete", "aws s3 ls s3://reports/delete",
            "gcloud compute instances describe delete --zone us-central1-a", "gsutil ls gs://reports/rm", "cargo -vv test publish", "npm -sg test publish",
            "aws s3 rm s3://reports/old.txt --dryrun", "aws ec2 terminate-instances --instance-ids i-1 --dry-run", "npm test publish", "cargo -q test publish", "yarn run publish",
            "npm exec publish", "docker --context prod image ls push", "rsync -a src/ build/ --exclude cache:tmp", "rsync -a --exclude cache:tmp src/ build/",
            "rsync -e 'ssh -p 2222' other-host:/srv/a.txt .", "scp -o ProxyJump=gw:22 a.txt backup/", "rsync other-host:/srv/www/", "npm run publish:docs", "cargo publish-docs", "npm --silent run publish", "npm run-script publish", "pnpm run publish", "rsync --list-only other-host:/srv/www/",
            "rsync -a --list-only site/ other-host:/srv/www/", "cargo publish --help", "cargo publish -vn -p lina-core", "pnpm publish --dry-run --no-git-checks", "rsync -an site/ other-host:/srv/www/",
            "rsync -a --dry-run site/ other-host:/srv/www/", "rsync -a --delete --dry-run site/ build-host:/srv/www/", "curl -d 'q=lina' https://api.example.com/search",
            "curl -X POST https://api.example.com/builds", "scp notes.md build-host:/srv/notes/",
            "rsync -av site/ me@build-host:/srv/www/", "rsync -a --exclude --delete src/ build-host:/srv/", "rsync -a --only-write-batch=changes --delete src/ build-host:/srv/",
            "rsync -a --delay-updates site/ build-host:/srv/www/", "scp -r docs build-host.local:/srv/", "rsync -a site/ rsync://build-host/www/",
        ] {
            for text in std::iter::once(text.to_owned()).chain(wrapped(text)) {
                for held in [false, true] {
                    assert!(matches!(command_rule(&text, scratch, held, &own), Rule::Allow), "{text} held={held}");
                }
            }
        }
    }

    /// [`in_shells`], but for a call to `build-host`: a copy to one of the person's own machines is judged as one plain
    /// `scp` or `rsync` call (lina#614), and in a shell it asks as a copy to another machine.
    fn wrapped(text: &str) -> Vec<String> {
        if text.to_ascii_lowercase().contains("build-host") { Vec::new() } else { in_shells(text) }
    }

    /// `text` as each shell wrapper the rules read into runs it (`bash -c`, `sh -c` behind `nohup` or `env`, one shell in
    /// another), quoted both ways: the command gets the same verdict there as alone.
    pub(super) fn in_shells(text: &str) -> Vec<String> {
        let quoted = text.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`");
        let mut out = vec![format!("bash -c \"{quoted}\""), format!("nohup sh -c \"{quoted}\"")];
        if !text.contains('\'') {
            out.extend([format!("bash -c '{text}'"), format!("env A=1 zsh -c '{text}'"), format!("sh -c \"bash -c '{quoted}'\"")]);
        }
        out
    }}
