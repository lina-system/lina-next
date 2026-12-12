//! secrets: lists, adds, changes, archives, deletes, and shares vault items (docs/core/secrets.md).

use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Ctx, Entry, Needs, Step, Tools, arg_str, decision, err};
use crate::goals::session;
use crate::goals::{self, Content, Origin};
use crate::permissions::ask::Question;
use crate::permissions::secrets::{Field, Secret, Secrets as _, SecretsError, Vault};
use crate::permissions::{self, SecretAction, SecretBy, SecretUse};
use crate::talk::{self, Notice};

const BUDGET: usize = 8_000;
const GENERATED: usize = 32;
const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
/// Drop bytes >= UNBIASED so rejection sampling gives a uniform alphabet distribution.
const UNBIASED: u8 = (256 - 256 % ALPHABET.len()) as u8;
const WEEK: u64 = 7 * 24 * 60 * 60;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
enum Call {
    List { title: Option<String> },
    Add { title: String, fields: Vec<Input> },
    Change { title: String, field: Input },
    Archive { title: String },
    Delete { title: String },
    Share(Share),
}

#[derive(Deserialize)]
struct Share {
    title: String,
    addresses: Vec<String>,
    #[serde(default = "week")]
    expires_in: u64,
    #[serde(default)]
    once: bool,
}
fn week() -> u64 {
    WEEK
}

#[derive(Deserialize)]
struct Input {
    label: String,
    #[serde(flatten)]
    source: Source,
}

#[derive(Deserialize)]
#[serde(tag = "source", rename_all = "lowercase")]
enum Source {
    Generate,
    File {
        path: String,
    },
    Text {
        text: String,
        #[serde(default)]
        concealed: bool,
    },
}

pub(crate) fn scratch(home: &Path, conversation: Uuid) -> PathBuf {
    home.join("scratch").join(conversation.to_string())
}

pub fn register(tools: &mut Tools, needs: &Needs) {
    let ctx = Ctx::new(needs);
    let scratch = scratch(&needs.services.home, needs.conversation);
    let vault = needs.services.secrets.clone();
    let asked = vault.clone();
    let scope = Arc::new((ctx, scratch, vault));
    tools.register(
        "secrets",
        Entry {
            description: "List, add, change, archive, delete or share one item of this install's vault. list gives the titles of the vault's items, or with a title the labels of that item's fields; nothing returns a value. Each write names one item by its exact title: add makes an item with its fields, change sets one field of an item, and archive moves an item to the vault's archive, from where the person restores it in the vault's own app. delete and share ask the person first: delete moves an item to the vault's Recently Deleted, gone after 30 days; share gives a link to a copy of the item that opens only for the addresses named, for expires_in seconds (7 days unless given), and with once true for one view; give the link to the person, who sends it. A field takes its value from a source: generate makes a new random password or key; file reads a file a command wrote in $TMPDIR, this conversation's scratch folder, such as a credential a service gave, and removes it once stored; text stores the call's text as a plain field, such as a user name or an address; text with concealed true stores a value the person typed in the conversation and asked to have stored. A write's result is data: tell the person what was done in your own words.".to_owned(),
            parameters: obj!({
                "action": {"type": "string", "enum": ["list", "add", "change", "archive", "delete", "share"], "description": "What to do"},
                "title": {"type": "string", "description": "The item's exact title; for list, leave it out to list the titles"},
                "fields": {"type": "array", "items": schema("One field of the item"), "description": "For add: the item's fields"},
                "field": schema("For change: the one field to set"),
                "addresses": {"type": "array", "items": {"type": "string"}, "description": "For share: the email addresses the link opens for, at least one"},
                "expires_in": {"type": "integer", "description": "For share: how long the link opens, in seconds; 7 days unless given"},
                "once": {"type": "boolean", "description": "For share: true for a link that opens once"}
            }, "action"),
            step: Step::Other,
            step_of: None,
            preview: Box::new(|args| {
                let action = arg_str(args, "action");
                args["title"].as_str().map_or_else(|| action.to_owned(), |t| format!("{action} {t}"))
            }),
            budget: Some(BUDGET),
            ask: Box::new(move |args| question(args, asked.as_deref()?)),
            body: Box::new(move |args, call| {
                let scope = scope.clone();
                Box::pin(async move { run(&scope.0, &scope.1, scope.2.as_deref(), args, &call).await.unwrap_or_else(|e| e) })
            }),
        },
    );
}

fn schema(description: &str) -> Value {
    json!({
        "type": "object",
        "description": description,
        "properties": {
            "label": {"type": "string", "description": "The field's label"},
            "source": {"type": "string", "enum": ["generate", "file", "text"], "description": "Where the value comes from"},
            "path": {"type": "string", "description": "For file: the file's name in $TMPDIR"},
            "text": {"type": "string", "description": "For text: the value"},
            "concealed": {"type": "boolean", "description": "For text: true for a value the person typed and asked to have stored"}
        },
        "required": ["label", "source"]
    })
}

fn question(args: &Value, vault: &Vault) -> Option<Question> {
    let v = vault.name();
    let (code, data) = match parse(args.clone()).ok()? {
        Call::Delete { title } => ("secret_delete", json!({"title": title, "vault": v})),
        Call::Share(s) => (
            "secret_share",
            json!({"title": s.title, "vault": v, "addresses": s.addresses, "expires_in": s.expires_in, "once": s.once}),
        ),
        _ => return None,
    };
    let target = data["title"].as_str()?.to_owned();
    Some(Question::Approval {
        target,
        summary: code.to_owned(),
        code: Some(code),
        data: Some(data),
    })
}

/// Shared by `question` and `run` so a delete or share refused here never prompts or hits the vault.
fn parse(args: Value) -> Result<Call, String> {
    let call: Call = serde_json::from_value(args).map_err(|e| format!("secrets arguments: {e}"))?;
    let (title, labels) = match &call {
        Call::List { .. } => return Ok(call),
        Call::Add { fields, .. } if fields.is_empty() => {
            return Err("add needs at least one field".into());
        }
        Call::Add { title, fields } => (title, fields.iter().collect()),
        Call::Change { title, field } => (title, vec![field]),
        Call::Archive { title } | Call::Delete { title } => (title, Vec::new()),
        Call::Share(s) => {
            if s.addresses.is_empty() || s.addresses.iter().any(|a| a.trim().is_empty()) {
                return Err("share needs at least one address, and no empty one".into());
            }
            (&s.title, Vec::new())
        }
    };
    if title.trim().is_empty() || labels.iter().any(|i| i.label.trim().is_empty()) {
        return Err("a write needs a title, and each of its fields a label".into());
    }
    Ok(call)
}

fn str_err<E: Display>(e: E) -> Value {
    err(e.to_string())
}

async fn run(
    ctx: &Ctx,
    scratch: &Path,
    vault: Option<&Vault>,
    args: Value,
    call: &str,
) -> Result<Value, Value> {
    let vault = vault.ok_or_else(|| err(SecretsError::Off.to_string()))?;
    let (mut labels, mut addresses, mut files) = (Vec::new(), Vec::new(), Vec::new());
    let (title, action, id, mut out) = match parse(args).map_err(err)? {
        Call::List { title } => {
            return match (vault.list(title.as_deref()).await.map_err(str_err)?, title) {
                (labels, Some(t)) => Ok(json!({"title": t, "fields": labels})),
                (titles, None) => Ok(json!({"titles": titles})),
            };
        }
        Call::Delete { title } => {
            let id = vault.delete(&title).await.map_err(str_err)?;
            (title, "delete", id, json!({}))
        }
        Call::Archive { title } => {
            let id = vault.archive(&title).await.map_err(str_err)?;
            (title, "archive", id, json!({"restorable": true}))
        }
        Call::Share(s) => {
            let dur = Duration::from_secs(s.expires_in);
            let (id, link) = vault
                .share(&s.title, &s.addresses, dur, s.once)
                .await
                .map_err(str_err)?;
            addresses = s.addresses;
            (s.title, "share", id, json!({"link": link}))
        }
        Call::Add { title, fields } => {
            labels = fields.iter().map(|i| i.label.clone()).collect();
            let one = |i| field(i, scratch, &mut files);
            let built: Vec<_> = fields
                .into_iter()
                .map(one)
                .collect::<Result<_, _>>()
                .map_err(err)?;
            let id = vault.add(&title, built).await.map_err(str_err)?;
            (title, "add", id, json!({"fields": labels}))
        }
        Call::Change {
            title,
            field: input,
        } => {
            labels = vec![input.label.clone()];
            let built = field(input, scratch, &mut files).map_err(err)?;
            let id = vault.change(&title, built).await.map_err(str_err)?;
            (title, "change", id, json!({"fields": labels}))
        }
    };
    for f in files {
        let _ = fs::remove_file(f);
    }
    out["action"] = json!(action);
    out["title"] = json!(title);
    if action != "share" {
        out["vault"] = json!(vault.name());
    }
    let uses: Vec<_> = match action {
        "delete" => vec![SecretAction::Delete],
        "share" => vec![SecretAction::Share(&addresses)],
        "archive" => vec![SecretAction::Archive],
        "add" => labels.iter().map(|l| SecretAction::Add(l)).collect(),
        _ => labels.iter().map(|l| SecretAction::Change(l)).collect(),
    };
    let out = ctx
        .tx(async |tx| {
            let by = SecretBy::Call {
                conversation: ctx.conv,
                call,
            };
            for action in uses {
                let u = SecretUse {
                    action,
                    title: &title,
                    item: &id,
                    vault: vault.name(),
                    by,
                };
                permissions::secret_use(tx, u).await?;
            }
            if !matches!(action, "delete" | "share")
                && let Some(g) = session::of_conversation(tx, ctx.conv).await?
            {
                let dec = decision(Content::Data(&out), Origin::Agent, Some(2), None, None);
                goals::decision_add(tx, g.id, dec).await?;
                let n = Notice::SecretWrite(&out);
                talk::notice_add(tx, &ctx.agent, n, Some(g.id.0)).await?;
            }
            Ok(out)
        })
        .await;
    Ok(out)
}

fn field(input: Input, scratch: &Path, files: &mut Vec<PathBuf>) -> Result<Field, String> {
    let (value, concealed) = match input.source {
        Source::Generate => (generate(), true),
        Source::File { path } => {
            let (t, f) = read(&path, scratch)?;
            files.push(f);
            (t, true)
        }
        Source::Text { text, concealed } => (text, concealed),
    };
    Ok(Field {
        label: input.label,
        value: Secret::from(value),
        concealed,
    })
}

fn read(path: &str, scratch: &Path) -> Result<(String, PathBuf), String> {
    let unreadable = |e| format!("could not read {path}: {e}");
    let file = fs::canonicalize(scratch.join(path)).map_err(unreadable)?;
    if !fs::canonicalize(scratch).is_ok_and(|dir| file.starts_with(dir)) {
        return Err(format!(
            "{path} is not in this conversation's scratch folder ($TMPDIR)"
        ));
    }
    let bytes = fs::read(&file).map_err(unreadable)?;
    let mut text = String::from_utf8(bytes).map_err(|_| format!("{path} is not UTF-8 text"))?;
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    Ok((text, file))
}

fn generate() -> String {
    let (mut val, mut bytes) = (String::with_capacity(GENERATED), [0u8; GENERATED * 2]);
    while val.len() < GENERATED {
        getrandom::fill(&mut bytes).expect("the system random source");
        for b in bytes.iter().copied().filter(|b| *b < UNBIASED) {
            if val.len() == GENERATED {
                break;
            }
            val.push(char::from(ALPHABET[usize::from(b) % ALPHABET.len()]));
        }
    }
    val
}

#[cfg(test)]
mod tests {
    use super::{generate, read};

    #[test]
    fn a_file_that_exists_is_refused_as_outside_a_scratch_folder_that_does_not() {
        let dir = std::env::temp_dir().join(format!("lina-secrets-outside-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let kept = dir.join("key.txt");
        std::fs::write(&kept, "a-key\n").unwrap();
        let path = kept.to_str().unwrap();
        let refused = read(path, &dir.join("no-such-scratch")).unwrap_err();
        std::fs::remove_dir_all(&dir).unwrap();
        let exp = format!("{path} is not in this conversation's scratch folder ($TMPDIR)");
        assert_eq!(refused, exp);
    }

    #[test]
    fn a_generated_value_is_32_ascii_letters_and_digits() {
        let value = generate();
        assert_eq!(value.len(), 32);
        assert!(value.bytes().all(|b| b.is_ascii_alphanumeric()));
    }
}
