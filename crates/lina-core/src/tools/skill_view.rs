//! skill_view: loads a skill's SKILL.md (and file list) or one linked file, prompting for unset shell variables.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use uuid::Uuid;

use super::{Entry, Needs, Step, Tools, arg_str, err};
use crate::permissions::ask::Question;
use crate::skills::{self, Found, Skill};
use crate::store::AgentId;
use crate::talk::shells::Shells;

const SKIP: &str = "Skip";

pub fn register(tools: &mut Tools, needs: &Needs) {
    let view = View {
        agent: needs.agent.clone(),
        asked: Arc::default(),
        conversation: needs.conversation,
        home: needs.services.home.clone(),
        role: needs.role.to_owned(),
        shells: needs.services.shells.clone(),
    };
    let asker = view.clone();
    tools.register(
        "skill_view",
        Entry {
            description: "Load a skill: its instructions (SKILL.md) and the list of its other files. Pass file_path to read one of those files.".into(),
            parameters: obj!({
                "name": {"type": "string", "description": "The skill's name, as skills_list gives it"},
                "file_path": {"type": "string", "description": "A file inside the skill's folder, e.g. 'references/api.md'; omit for SKILL.md"},
                "ask": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Names of this skill's variables the person skipped earlier and now wants to give: each is asked again on a card. Omit unless the person asks to give one."
                }
            }, "name"),
            step: Step::ReadingAFile,
            step_of: None,
            preview: Box::new(|args| {
                let name = arg_str(args, "name").trim();
                args["file_path"].as_str().map_or_else(|| name.to_owned(), |fp| format!("{name} {fp}"))
            }),
            budget: None,
            ask: Box::new(move |args| asker.question(args)),
            body: Box::new(move |args, _| {
                let view = view.clone();
                Box::pin(async move { view.view(&args).unwrap_or_else(|e| e) })
            }),
        },
    );
}

#[derive(Clone)]
struct View {
    agent: AgentId,
    /// Records which variable was asked per skill, since all reply questions run before any body.
    asked: Arc<Mutex<HashMap<String, String>>>,
    conversation: Uuid,
    home: PathBuf,
    role: String,
    shells: Shells,
}

impl View {
    fn skill(&self, name: &str) -> Result<Skill, Value> {
        ensure!(!name.is_empty(), "skill_view requires a skill name.");
        match skills::resolve(&self.home, &self.agent, &self.role).remove(name) {
            Some(Found::One(skill)) => Ok(skill),
            Some(Found::Many(dirs)) => {
                let list: Vec<_> = dirs.iter().map(|d| d.display().to_string()).collect();
                let (count, joined) = (dirs.len(), list.join(", "));
                Err(err(format!(
                    "Ambiguous skill name '{name}': {count} different skills share this name in the same folder tier ({joined}). Refusing to guess; rename one so each name is unique."
                )))
            }
            None => Err(err(format!(
                "Skill '{name}' not found. Use skills_list to see the skills."
            ))),
        }
    }

    fn question(&self, args: &Value) -> Option<Question> {
        if args["file_path"].as_str().is_some() {
            return None;
        }
        let skill = self.skill(arg_str(args, "name").trim()).ok()?;
        let ask = args["ask"].as_array().into_iter().flatten();
        let again: Vec<_> = ask.filter_map(Value::as_str).map(str::trim).collect();
        let has = |n: &str| self.shells.has(self.conversation, n);
        let dec = |n: &str| self.shells.declined(self.conversation, n);
        let var = skill
            .required
            .iter()
            .find(|v| !has(&v.name) && (!dec(&v.name) || again.contains(&v.name.as_str())))?;
        let raw = var
            .prompt
            .as_deref()
            .map(|p| p.trim().trim_end_matches('.'));
        let prompt = raw.filter(|p| !p.is_empty()).unwrap_or("Enter its value");
        let mut guard = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        guard.insert(skill.name.clone(), var.name.clone());
        let question = format!(
            "The skill '{}' needs {}. {prompt}. Your answer is kept for this conversation's commands only and is not stored.",
            skill.name, var.name
        );
        let (choices, secret) = (vec![SKIP.to_owned()], Some(var.name.clone()));
        Some(Question::Clarify {
            question,
            choices,
            recommend: None,
            judgement: false,
            secret,
            act: None,
        })
    }

    fn view(&self, args: &Value) -> Result<Value, Value> {
        let skill = self.skill(arg_str(args, "name").trim())?;
        if let Some(fp) = args["file_path"].as_str() {
            return linked(&skill, fp);
        }
        let (path, sid) = (
            skill.dir.display().to_string(),
            self.conversation.to_string(),
        );
        let content = skill
            .text
            .replace("${LINA_SKILL_DIR}", &path)
            .replace("${LINA_SESSION_ID}", &sid);
        let mut linked_files = Vec::new();
        files(&skill.dir, Path::new(""), &mut linked_files);
        linked_files.retain(|f| f != "SKILL.md");
        linked_files.sort();
        let mut result = json!({"name": skill.name, "description": skill.description, "content": content, "path": path, "linked_files": linked_files});
        let req = skill.required.iter().map(|v| v.name.as_str());
        let missing: Vec<_> = req
            .filter(|n| !self.shells.has(self.conversation, n))
            .collect();
        let mut notes = Vec::new();
        if !missing.is_empty() {
            let verb = if missing.len() == 1 { "is" } else { "are" };
            let list = missing.join(", ");
            notes.push(format!(
                "Setup needed before using this skill: {list} {verb} not set."
            ));
            result["missing_environment_variables"] = json!(missing);
        }
        let dec = |n: &&str| self.shells.declined(self.conversation, n);
        let skipped: Vec<_> = missing.iter().copied().filter(dec).collect();
        if !skipped.is_empty() {
            notes.push(format!("The person skipped {}. If they want to give the value, call skill_view again with ask set to the variable names, for example ask: [\"{}\"]; that opens its card again.", skipped.join(", "), skipped[0]));
        }
        if !skill.unsettable.is_empty() {
            notes.push(format!("This skill names {} as a variable it needs, which cannot be set here: the name is not a shell variable name, or the commands of this conversation depend on that variable.", skill.unsettable.join(", ")));
        }
        if !notes.is_empty() {
            result["note"] = json!(notes.join(" "));
        }
        Ok(result)
    }
}

fn files(dir: &Path, relative: &Path, found: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = relative.join(entry.file_name());
        if kind.is_dir() {
            files(&entry.path(), &path, found);
        } else if kind.is_file() {
            found.push(path.to_string_lossy().into_owned());
        }
    }
}

fn linked(skill: &Skill, file_path: &str) -> Result<Value, Value> {
    let leaves = || format!("'{file_path}' leaves the skill's folder; pass a path inside it.");
    let missing = || {
        err(format!(
            "File '{file_path}' not found in skill '{}'.",
            skill.name
        ))
    };
    let rel = Path::new(file_path);
    let ok_rel = !rel.is_absolute() && !rel.components().any(|c| c == Component::ParentDir);
    ensure!(ok_rel, leaves());
    let path = skill.dir.join(rel);
    if !path.is_file() {
        return Err(missing());
    }
    let (Ok(file), Ok(dir)) = (fs::canonicalize(&path), fs::canonicalize(&skill.dir)) else {
        return Err(err(leaves()));
    };
    ensure!(file.starts_with(&dir), leaves());
    let bytes = fs::read(&file).map_err(|_| missing())?;
    let bad = |_| err(format!("File '{file_path}' is not text."));
    let content = String::from_utf8(bytes).map_err(bad)?;
    Ok(json!({"name": skill.name, "file": file_path, "content": content}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skill_reads_its_own_folder_and_conversation_through_lina_placeholders() {
        let home =
            std::env::temp_dir().join(format!("lina-skill-view-{}", Uuid::new_v4().simple()));
        let folder = home.join("skills/notes");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("SKILL.md"),
            "---\nname: notes\ndescription: Writes notes.\n---\nRead ${LINA_SKILL_DIR}/t.md in ${LINA_SESSION_ID}.\n",
        )
        .unwrap();
        let conversation = Uuid::new_v4();
        let view = View {
            agent: AgentId::new("alpha"),
            asked: Arc::default(),
            conversation,
            home: home.clone(),
            role: "chat".to_owned(),
            shells: Shells::default(),
        };
        let viewed = view.view(&json!({"name": "notes"})).unwrap();
        let content = viewed["content"].as_str().unwrap();
        let dir = viewed["path"].as_str().unwrap();
        fs::remove_dir_all(&home).unwrap();
        assert!(
            content.contains(&format!("Read {dir}/t.md in {conversation}.")),
            "{content}"
        );
    }
}
