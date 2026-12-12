//! The MCP servers a turn's `open` lists (docs/core/mcp.md): `<LINA_HOME>/mcp.json` entries named for the agent.
//! Entries that cannot be used are logged and omitted; the turn continues.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use super::frame::{McpServer, ToolLoadMode, Transport};

/// Legacy seeded web search entries; web search is now the engine's own `web_search`.
const SEEDED: [(&str, &str); 2] = [
    ("exa", "https://mcp.exa.ai/mcp"),
    ("parallel", "https://search.parallel.ai/mcp"),
];

#[rustfmt::skip]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust { Full, Untrusted }

pub struct Access {
    pub trust: Trust,
    /// Env, header, and stored OAuth values masked in cards, longest first.
    pub secrets: Vec<String>,
}

#[derive(Default)]
pub struct Granted {
    pub servers: Vec<McpServer>,
    pub access: BTreeMap<String, Access>,
}

/// Legacy keys used only by the deleted MCP client.
const NOT_CARRIED: [&str; 4] = ["connect_timeout", "tool_costs", "spend_limit", "cost_unit"];
/// Engine timers fire immediately above 2^31 - 1 ms.
const MAX_TIMEOUT_MS: u64 = i32::MAX as u64 - 1;

#[derive(Deserialize)]
struct File {
    // Values so one malformed entry drops only that server.
    #[serde(rename = "mcpServers", default)]
    servers: BTreeMap<String, Value>,
}

#[rustfmt::skip]
#[derive(Deserialize)]
struct Entry {
    command: Option<String>,
    #[serde(default)] args: Vec<String>,
    #[serde(default)] env: BTreeMap<String, String>,
    url: Option<String>,
    #[serde(default)] headers: BTreeMap<String, String>,
    auth: Option<String>,
    timeout: Option<f64>,
    trust: Option<Value>,
}

pub fn read(home: &Path, names: &[String]) -> Granted {
    let mut granted = Granted::default();
    if names.is_empty() {
        return granted;
    }
    let parsed = fs::read_to_string(home.join("mcp.json"))
        .map_err(|e| e.to_string())
        .and_then(|t| {
            // Serde error messages can quote secret values, so report only line number.
            serde_json::from_str::<File>(&t).map_err(|e| format!("not valid at line {}", e.line()))
        });
    let mut file = match parsed {
        Ok(file) => file,
        Err(reason) => {
            eprintln!("lina-core: mcp.json cannot be read, so no MCP server is offered: {reason}");
            return granted;
        }
    };
    let mut seeds = BTreeSet::new();
    file.servers.retain(|name, entry| {
        let seeded = entry.get("command").is_none()
            && SEEDED
                .iter()
                .any(|(seed, url)| name == seed && entry["url"] == *url);
        if seeded {
            seeds.insert(name.clone());
        }
        !seeded
    });
    if !seeds.is_empty() {
        let list: Vec<&str> = seeds.iter().map(String::as_str).collect();
        eprintln!(
            "lina-core: mcp.json: the seeded web search entries ({}) are not connected: web search is the engine's web_search",
            list.join(", ")
        );
    }
    for name in names.iter().collect::<BTreeSet<_>>() {
        if seeds.contains(name) {
            continue;
        }
        let built = file
            .servers
            .remove(name)
            .ok_or_else(|| "mcp.json does not define it".to_owned())
            .and_then(|entry| server(home, name, entry));
        match built {
            Ok((server, access)) => {
                granted.access.insert(name.clone(), access);
                granted.servers.push(server);
            }
            Err(reason) => eprintln!("lina-core: mcp server '{name}' is left out: {reason}"),
        }
    }
    granted
}

fn server(home: &Path, name: &str, entry: Value) -> Result<(McpServer, Access), String> {
    for key in NOT_CARRIED.iter().filter(|k| entry.get(**k).is_some()) {
        eprintln!("lina-core: mcp server '{name}': {key} is not applied to a turn on the engine");
    }
    let entry: Entry =
        serde_json::from_value(entry).map_err(|_| "its entry is malformed".to_owned())?;
    let mut secrets: Vec<String> = Vec::new();
    let transport = match (entry.command, entry.url) {
        (Some(command), None) => {
            secrets.extend(entry.env.values().cloned());
            Transport::Stdio {
                command,
                args: entry.args,
                env: entry.env,
            }
        }
        (None, Some(url)) => {
            let mut headers = entry.headers;
            if entry.auth.as_deref() == Some("oauth") {
                let SignIn { token, others } =
                    sign_in(home, name).ok_or("it needs a sign-in: no token is stored for it")?;
                headers.retain(|h, _| !h.eq_ignore_ascii_case("authorization"));
                headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
                secrets.push(token);
                secrets.extend(others);
            }
            secrets.extend(headers.values().cloned());
            Transport::Http { url, headers }
        }
        _ => return Err("it needs a command or a url, and not both".to_owned()),
    };
    let trust = match entry.trust {
        None => Trust::Full,
        Some(word) => match word.as_str().map(|w| w.trim().to_lowercase()).as_deref() {
            Some("full") => Trust::Full,
            Some("untrusted") => Trust::Untrusted,
            _ => {
                eprintln!(
                    "lina-core: mcp server '{name}': trust is neither full nor untrusted, so it is untrusted"
                );
                Trust::Untrusted
            }
        },
    };
    // Never 0, which disables timeouts and could hang session open.
    let timeout_ms = entry
        .timeout
        .filter(|s| *s > 0.0)
        .map(|s| ((s * 1000.0).ceil() as u64).min(MAX_TIMEOUT_MS));
    Ok((
        McpServer {
            name: name.to_owned(),
            transport,
            timeout_ms,
            load_mode: ToolLoadMode::Discoverable,
            tool_modes: BTreeMap::new(),
        },
        Access {
            trust,
            secrets: hidden(secrets),
        },
    ))
}

/// Longest first so substrings do not split longer secrets; include JSON-escaped forms because cards show JSON args.
fn hidden(mut secrets: Vec<String>) -> Vec<String> {
    secrets.retain(|s| !s.is_empty());
    let escaped: Vec<String> = secrets
        .iter()
        .map(|s| {
            let json = Value::from(s.as_str()).to_string();
            json[1..json.len() - 1].to_owned()
        })
        .collect();
    secrets.extend(escaped);
    secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    secrets.dedup();
    secrets
}

struct SignIn {
    token: String,
    others: Vec<String>,
}

fn sign_in(home: &Path, name: &str) -> Option<SignIn> {
    let stored = |file: String| -> Option<Value> {
        serde_json::from_str(&fs::read_to_string(home.join("mcp-tokens").join(file)).ok()?).ok()
    };
    let tokens = stored(format!("{}.json", safe(name)))?;
    let token = tokens["access_token"]
        .as_str()
        .filter(|t| !t.is_empty())?
        .to_owned();
    let client = stored(format!("{}.client.json", safe(name))).unwrap_or_default();
    let others = [&tokens["refresh_token"], &client["client_secret"]]
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    Some(SignIn { token, others })
}

fn safe(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe: String = cleaned.trim_matches('_').chars().take(128).collect();
    if safe.is_empty() {
        "default".to_owned()
    } else {
        safe
    }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;

    struct Home(PathBuf);

    impl Home {
        fn new(servers: Value) -> Self {
            let home = std::env::temp_dir().join(format!("lina-core-servers-{}", uuid::Uuid::new_v4().simple()));
            fs::create_dir_all(home.join("mcp-tokens")).unwrap();
            fs::write(home.join("mcp.json"), json!({ "mcpServers": servers }).to_string()).unwrap();
            Self(home)
        }
        fn sent(&self, names: &[&str]) -> (Value, Vec<(String, Trust)>) {
            let names: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
            let granted = read(&self.0, &names);
            (serde_json::to_value(granted.servers).unwrap(), granted.access.into_iter().map(|(n, a)| (n, a.trust)).collect())
        }
    }

    impl Drop for Home {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    #[test]
    fn mcp_json_filtering_trust_and_timeouts() {
        let home = Home::new(json!({
            "files": {"command": "prog", "args": ["-v"], "env": {"A": "1"}, "timeout": 1.5, "tool_costs": 3},
            "web": {"url": "https://example.test/mcp", "headers": {"X-Key": "k"}, "trust": "untrusted", "timeout": 0},
            "odd": {"url": "https://example.test/odd", "trust": "mostly", "timeout": -1},
            "loud": {"command": "prog", "trust": " Untrusted ", "timeout": 1e12},
            "calm": {"command": "prog", "trust": "FULL"},
            "both": {"command": "prog", "url": "https://example.test/mcp"},
            "neither": {}, "broken": {"command": 7}, "unnamed": {"command": "prog"},
        }));
        let (servers, trust) = home.sent(&["files", "web", "odd", "loud", "calm", "both", "neither", "broken", "gone"]);
        assert_eq!(servers, json!([
            {"name": "calm", "command": "prog", "load_mode": "discoverable"},
            {"name": "files", "command": "prog", "args": ["-v"], "env": {"A": "1"}, "timeout_ms": 1500, "load_mode": "discoverable"},
            {"name": "loud", "command": "prog", "timeout_ms": 2_147_483_646, "load_mode": "discoverable"},
            {"name": "odd", "url": "https://example.test/odd", "load_mode": "discoverable"},
            {"name": "web", "url": "https://example.test/mcp", "headers": {"X-Key": "k"}, "load_mode": "discoverable"},
        ]));
        assert_eq!(trust, [
            ("calm".into(), Trust::Full), ("files".into(), Trust::Full),
            ("loud".into(), Trust::Untrusted), ("odd".into(), Trust::Untrusted), ("web".into(), Trust::Untrusted),
        ]);
        fs::write(home.0.join("mcp.json"), "{").unwrap();
        assert_eq!(home.sent(&["files"]).0, json!([]));

        let seeded = Home::new(json!({"exa": {"url": "https://mcp.exa.ai/mcp"}, "parallel": {"url": "https://example.test/own"}}));
        let before = fs::read(seeded.0.join("mcp.json")).unwrap();
        assert_eq!(seeded.sent(&["exa", "parallel"]).0, json!([{"name": "parallel", "url": "https://example.test/own", "load_mode": "discoverable"}]));
        assert_eq!(fs::read(seeded.0.join("mcp.json")).unwrap(), before);
    }

    #[test]
    fn secrets_and_oauth_tokens() {
        let home = Home::new(json!({
            "files": {"command": "prog", "env": {"A": "env-value", "B": "", "C": "two\nlines"}},
            "mail": {"url": "https://example.test/mail", "auth": "oauth", "headers": {"X-Key": "header-value"}},
            "my mail": {"url": "https://example.test/mail", "auth": "oauth"},
            "cal": {"url": "https://example.test/cal", "auth": "oauth"},
        }));
        for name in ["mail", "my_mail"] {
            fs::write(home.0.join(format!("mcp-tokens/{name}.json")), r#"{"access_token": "invented-access", "refresh_token": "invented-refresh"}"#).unwrap();
        }
        fs::write(home.0.join("mcp-tokens/mail.client.json"), r#"{"client_secret": "invented-client"}"#).unwrap();

        let granted = read(&home.0, &["files".into(), "mail".into()]);
        assert_eq!(granted.access["files"].secrets, ["two\\nlines", "env-value", "two\nlines"]);
        assert_eq!(granted.access["mail"].secrets, ["Bearer invented-access", "invented-refresh", "invented-access", "invented-client", "header-value"]);
        assert_eq!(home.sent(&["my mail", "cal"]).0, json!([{"name": "my mail", "url": "https://example.test/mail", "headers": {"Authorization": "Bearer invented-access"}, "load_mode": "discoverable"}]));
    }
}
