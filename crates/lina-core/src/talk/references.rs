//! Context references in app messages (lina#1072): `@file:<path>` and `@url:<address>`.
//! Expanded once before storage so later model requests carry the same bytes.

use std::fmt::Write;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use reqwest::{Client, header::LOCATION, redirect::Policy};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::permissions::policy::read::Grant;
use crate::permissions::policy::{self, read};
use crate::permissions::redact;
use crate::quoted::{self, Quoted};

/// `@file:` and `@url:` references without line ranges; quoted values hold no newline.
static REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"@(file|url):(`[^`\n]+`|"[^"\n]+"|'[^'\n]+'|\S+)"#).unwrap());
const TRAILING: &[char] = &[',', '.', ';', '!', '?'];
const MOST: usize = 16;
const TOKEN_BYTES: usize = 4;
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
/// The most redirects an `@url:` fetch follows.
const HOPS: usize = 10;
/// What the model reads where the person named a view.
const VIEW_NAMED: &str =
    "The person named this view of the Desk. Open it with the view tool to read or change it.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Url,
    /// A view of the Desk (lina#26), named by a part of the message and never read out of its text.
    View,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reference {
    pub raw: String,
    pub kind: Kind,
    pub target: String,
}

pub struct Scope<'a> {
    pub home: &'a Path,
    pub workdir: Option<PathBuf>,
    pub window: usize,
}

pub struct TooLarge {
    pub limit: usize,
}

enum Missed {
    Refused(String),
    TooLarge,
}

/// Extracts `@file:` and `@url:` references in order, ignoring `@` after word chars or `/`.
pub fn parse(words: &str) -> Vec<Reference> {
    let (mut refs, mut at) = (Vec::new(), 0);
    while let Some(found) = REFERENCE.captures_at(words, at) {
        let whole = found.get(0).unwrap();
        let before = words[..whole.start()].chars().next_back();
        if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '/') {
            // Advance past `@` only so a reference starting inside the skipped value still matches.
            at = whole.start() + 1;
            continue;
        }
        let value = found.get(2).unwrap();
        let typed = trimmed(value.as_str());
        let quoted =
            typed.len() >= 2 && typed.starts_with(['`', '"', '\'']) && typed.ends_with(&typed[..1]);
        let target = if quoted {
            &typed[1..typed.len() - 1]
        } else {
            typed
        };
        refs.push(Reference {
            raw: words[whole.start()..value.start() + typed.len()].to_owned(),
            kind: if &found[1] == "file" {
                Kind::File
            } else {
                Kind::Url
            },
            target: target.to_owned(),
        });
        at = whole.end();
    }
    refs
}

/// Strips trailing punctuation and unmatched closing brackets so `(see @file:notes.txt)` drops `)`.
fn trimmed(mut value: &str) -> &str {
    value = value.trim_end_matches(TRAILING);
    while let Some(closer) = value.chars().next_back() {
        let opener = match closer {
            ')' => '(',
            ']' => '[',
            '}' => '{',
            _ => break,
        };
        if value.matches(closer).count() <= value.matches(opener).count() {
            break;
        }
        value = &value[..value.len() - 1];
    }
    value
}

/// Neutralizes line breaks and backticks so a client-supplied name or target cannot end its label or forge a section
/// header.
pub fn plain(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '`' => '\'',
            // U+2028 and U+2029 end a line and are no control characters.
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => ' ',
            c => c,
        })
        .collect()
}

impl Reference {
    /// The label the words show is made plain; the target that is read stays as the client sent it.
    pub fn sent(kind: Kind, target: &str) -> Self {
        let name = match kind {
            Kind::File => "file",
            Kind::Url => "url",
            Kind::View => "view",
        };
        let shown = plain(target);
        let bare =
            !shown.is_empty() && !shown.contains(|c: char| c.is_whitespace() || "`\"'".contains(c));
        let raw = if bare {
            format!("@{name}:{shown}")
        } else {
            format!("@{name}:`{shown}`")
        };
        Self {
            raw,
            kind,
            target: target.to_owned(),
        }
    }
}

pub async fn expand(
    words: &str,
    refs: &[Reference],
    files: &[(&str, &str)],
    scope: &Scope<'_>,
) -> Result<String, TooLarge> {
    let limit = scope.window / 2;
    let most = limit * TOKEN_BYTES;
    let (mut missed, mut attached, mut held) = (Vec::new(), Vec::new(), 0);
    for (name, text) in files {
        held += text.len();
        if held > most {
            return Err(TooLarge { limit });
        }
        attached.push((*name, Kind::File, (*text).to_owned()));
    }
    for (i, r) in refs.iter().enumerate() {
        let read = if i >= MOST {
            refused(format!("a message expands at most {MOST} references"))
        } else {
            match r.kind {
                Kind::File => file(&r.target, scope, most),
                // The view itself is read by the agent's tool, which asks its access then.
                Kind::View => Ok(VIEW_NAMED.to_owned()),
                // One deadline for the whole fetch: every hop, each name it resolves and the body.
                Kind::Url => tokio::time::timeout(FETCH_TIMEOUT, url(&r.target, most))
                    .await
                    .unwrap_or_else(|_| {
                        refused(format!(
                            "the fetch took longer than {} seconds",
                            FETCH_TIMEOUT.as_secs()
                        ))
                    }),
            }
        };
        match read {
            Ok(text) => {
                held += text.len();
                if held > most {
                    return Err(TooLarge { limit });
                }
                attached.push((&r.raw, r.kind, text));
            }
            Err(Missed::Refused(reason)) => missed.push((&r.raw, plain(&reason))),
            Err(Missed::TooLarge) => return Err(TooLarge { limit }),
        }
    }
    let mut msg = words.to_owned();
    if !missed.is_empty() {
        msg.push_str("\n\n--- References not expanded ---");
        for (raw, reason) in missed {
            let _ = write!(msg, "\n- {raw}: {reason}");
        }
    }
    if !attached.is_empty() {
        // What a reference or an attached file brings in is not the owner's words: it goes in the quoted block,
        // every line marked.
        let date = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
            .format("%Y-%m-%d")
            .to_string();
        let items: Vec<Quoted<'_>> = attached
            .iter()
            .map(|(raw, kind, text)| Quoted {
                source: raw,
                date: &date,
                origin: match kind {
                    Kind::File => "a file",
                    Kind::Url => "the web",
                    Kind::View => "the Desk",
                },
                text,
            })
            .collect();
        msg.push_str("\n\n");
        msg.push_str(&quoted::block(&items));
    }
    Ok(msg)
}

/// The most entries, files and folders, a listing looks at, so a huge folder cannot stall the request.
const VISITED: usize = 5000;
/// The most paths a listing gives.
pub const LISTED: usize = 50;
/// Folders a listing does not enter, besides those that start with a dot.
const LEFT_OUT: [&str; 2] = ["node_modules", "target"];

/// What `@` can name in the working folder: the files whose path contains `q` (ignoring case), relative to the
/// folder, in path order, among the [`VISITED`] entries the walk reads. No link is followed or listed, and a file is
/// listed only when `@file:<path>` would read it by place.
pub fn files(workdir: &Path, home: &Path, q: &str) -> Vec<String> {
    let Ok(folder) = fs::canonicalize(workdir) else {
        return Vec::new();
    };
    let q = q.to_lowercase();
    let (mut found, mut left) = (Vec::new(), VISITED);
    let mut open = vec![(PathBuf::new(), entries(&folder, &mut left))];
    while let Some((at, children)) = open.last_mut() {
        let Some((name, kind)) = children.next() else {
            open.pop();
            continue;
        };
        let path = at.join(&name);
        if kind.is_dir() {
            let skipped = name
                .to_str()
                .is_none_or(|name| name.starts_with('.') || LEFT_OUT.contains(&name));
            if !skipped {
                let children = entries(&folder.join(&path), &mut left);
                open.push((path, children));
            }
            continue;
        }
        let Some(shown) = path.to_str().filter(|_| kind.is_file()) else {
            continue;
        };
        if shown.to_lowercase().contains(&q) && granted(shown, workdir, &folder, home).is_ok() {
            found.push(shown.to_owned());
            if found.len() == LISTED {
                break;
            }
        }
    }
    found
}

/// A folder's entries by name, so a listing visits paths in path order. A folder that cannot be read has none. It
/// reads `left` entries at most and takes what it read off `left`: the budget is spent while the folder is read, so
/// a folder of any size costs no more than the budget to read, hold and sort.
fn entries(
    folder: &Path,
    left: &mut usize,
) -> std::vec::IntoIter<(std::ffi::OsString, fs::FileType)> {
    let mut read = 0;
    let mut found: Vec<_> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .take(*left)
        .inspect(|_| read += 1)
        .flatten()
        .filter_map(|entry| Some((entry.file_name(), entry.file_type().ok()?)))
        .collect();
    *left -= read;
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.into_iter()
}

fn refused<T>(msg: impl Into<String>) -> Result<T, Missed> {
    Err(Missed::Refused(msg.into()))
}

/// The one rule for what `@file:` reads and what the listing offers: the read policy, and a place inside the working
/// folder, whose resolved path is `folder`.
fn granted(target: &str, workdir: &Path, folder: &Path, home: &Path) -> Result<Grant, Missed> {
    let grant = read::authorize(target, Some(workdir), home)
        .map_err(|r| Missed::Refused(r["error"].as_str().unwrap_or_default().to_owned()))?;
    if !grant.resolved.starts_with(folder) {
        return refused("the file is outside the agent's working folder");
    }
    Ok(grant)
}

fn file(target: &str, scope: &Scope<'_>, most: usize) -> Result<String, Missed> {
    let workdir = scope.workdir.as_ref().ok_or_else(|| {
        Missed::Refused("this agent has no working folder, so it reads no file".into())
    })?;
    let folder = fs::canonicalize(workdir)
        .map_err(|e| Missed::Refused(format!("the working folder cannot be resolved: {e}")))?;
    let grant = granted(target, workdir, &folder, scope.home)?;
    if grant.identity.size > most as u64 {
        return Err(Missed::TooLarge);
    }
    let bytes =
        fs::read(&grant.resolved).map_err(|e| Missed::Refused(format!("cannot be read: {e}")))?;
    let text =
        String::from_utf8(bytes).map_err(|_| Missed::Refused("the file is not text".to_owned()))?;
    Ok(redact::file_content(
        &text,
        read::is_secret_file(&grant.resolved),
    ))
}

async fn url(target: &str, most: usize) -> Result<String, Missed> {
    let mut address =
        Url::parse(target).map_err(|e| Missed::Refused(format!("not an address: {e}")))?;
    // The owner named the first host; any other a redirect leads to is fetched only at public addresses.
    let asked = address.host_str().map(str::to_owned);
    let show =
        |e: reqwest::Error| Missed::Refused(format!("the fetch failed: {}", e.without_url()));
    for _ in 0..=HOPS {
        if !matches!(address.scheme(), "http" | "https") {
            return refused("only http and https addresses are fetched");
        }
        let mut client = Client::builder().redirect(Policy::none());
        if address.host_str() != asked.as_deref() {
            let (domain, at) = public(&address).await?;
            // The connection goes to the addresses judged, so the name cannot lead elsewhere in between.
            if let Some(domain) = domain {
                client = client.resolve_to_addrs(&domain, &at);
            }
        }
        let mut resp = client
            .build()
            .map_err(show)?
            .get(address.clone())
            .send()
            .await
            .map_err(show)?;
        let status = resp.status();
        if status.is_redirection() {
            let next = resp
                .headers()
                .get(LOCATION)
                .and_then(|l| l.to_str().ok())
                .ok_or_else(|| Missed::Refused(format!("the server answered {status}")))?;
            address = address.join(next).map_err(|e| {
                Missed::Refused(format!("the server redirected to no address: {e}"))
            })?;
            continue;
        }
        if !status.is_success() {
            return refused(format!("the server answered {status}"));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(show)? {
            body.extend_from_slice(&chunk);
            if body.len() > most {
                return Err(Missed::TooLarge);
            }
        }
        return String::from_utf8(body)
            .map_err(|_| Missed::Refused("the body is not text".to_owned()));
    }
    refused(format!("the address redirects more than {HOPS} times"))
}

/// A redirect's host when it is public by name and by every address it resolves to: its name, if it has one, and
/// those addresses.
async fn public(address: &Url) -> Result<(Option<String>, Vec<SocketAddr>), Missed> {
    let host = address
        .host()
        .ok_or_else(|| Missed::Refused("the server redirected to no host".into()))?;
    let shown = address.host_str().unwrap_or_default();
    if policy::private_host(&host) {
        return refused(format!(
            "it redirects to {shown}, on this machine or its private network"
        ));
    }
    let Host::Domain(domain) = host else {
        return Ok((None, Vec::new()));
    };
    let port = address.port_or_known_default().unwrap_or(80);
    let at: Vec<SocketAddr> = tokio::net::lookup_host((domain, port))
        .await
        .map_err(|e| Missed::Refused(format!("{shown} does not resolve: {e}")))?
        .collect();
    if at.iter().any(|a| policy::private_ip(a.ip())) {
        return refused(format!(
            "it redirects to {shown}, whose name leads to this machine or its private network"
        ));
    }
    Ok((Some(domain.to_owned()), at))
}

#[cfg(test)]
mod listing_tests {
    use super::*;

    #[test]
    fn a_folder_is_read_only_as_far_as_the_budget_goes() {
        let folder =
            std::env::temp_dir().join(format!("lina-listing-budget-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        for n in 0..40 {
            fs::write(folder.join(format!("f{n:02}.txt")), "").unwrap();
        }
        let mut left = 15;
        let read: Vec<_> = entries(&folder, &mut left).collect();
        assert_eq!((read.len(), left), (15, 0));
        assert!(read.is_sorted_by(|a, b| a.0 <= b.0));
        assert_eq!(
            entries(&folder, &mut left).count(),
            0,
            "a spent budget reads nothing"
        );

        let mut left = 100;
        assert_eq!(entries(&folder, &mut left).count(), 40);
        assert_eq!(left, 60);
        fs::remove_dir_all(&folder).unwrap();
    }
}
