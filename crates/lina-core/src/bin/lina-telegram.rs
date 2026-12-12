//! Thin Telegram test client for the talk route (lina#1128): long-polls the test bot, posts
//! owner messages to `POST /api/lina/agents/{agent}/talk`, and sends replies back to the chat.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, SecondsFormat};
use futures_util::{StreamExt, stream};
use lina_core::large_files::{LARGEST, POINTER_LIMIT, transfer_address};
use reqwest::StatusCode;
use reqwest::header::CONTENT_LENGTH;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const USAGE: &str = "usage: lina-telegram --core <url of /api/lina> --agent <agent> \
--owner <telegram user id> --receipts <file> [--bot-api <url>]";
const DEFAULT_BOT_API: &str = "https://api.telegram.org";
const MAX_MESSAGE_UTF16: usize = 4096;
/// Bot API drops unconfirmed updates after 24h; update ids can reset after silence, so a
/// high-water mark is unsafe.
const RECEIPT_LIFE: Duration = Duration::from_secs(24 * 60 * 60);
const POLL_SECONDS: u64 = 30;
const RETRY: Duration = Duration::from_secs(1);
/// A big file has no fixed transfer time, so only a stall ends a download.
const STALL: Duration = Duration::from_secs(60);
/// Matches the one-hour expiry of the signed upload URL from the core.
const UPLOAD_LIFE: Duration = Duration::from_secs(60 * 60);
const INLINE_LIMIT: u64 = POINTER_LIMIT;
const SPOOL_CHUNK: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{USAGE}")]
    Usage,
    #[error("{0} must be set")]
    Unset(&'static str),
    /// Bot API URLs carry the bot token, so `without_url()` strips it before logging.
    #[error("{0}")]
    Http(reqwest::Error),
    #[error("the Bot API refused {method}: {description}")]
    Refused {
        method: &'static str,
        description: String,
    },
    #[error("Telegram would not hand over the file ({0})")]
    Download(reqwest::StatusCode),
    #[error("{0} took too long")]
    TimedOut(&'static str),
    #[error("the bridge could not keep the file while it downloaded: {0}")]
    Spool(std::io::Error),
    #[error("that file is larger than the 5 GiB the large-file store takes")]
    TooBig,
    #[error("the large-file store {0}")]
    Store(String),
    #[error("the core refused the message: {0}")]
    Core(String),
    #[error("receipts file: {0}")]
    Receipts(#[from] std::io::Error),
}

impl Error {
    fn http(error: reqwest::Error) -> Self {
        Self::Http(error.without_url())
    }
}

#[derive(Deserialize)]
struct Message {
    chat: Chat,
    text: Option<String>,
    caption: Option<String>,
    #[serde(default)]
    photo: Vec<PhotoSize>,
    document: Option<Document>,
    /// Kept as it came: a kind of origin this bridge does not know still marks the text as forwarded.
    forward_origin: Option<Value>,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
}

#[derive(Deserialize)]
struct PhotoSize {
    file_id: String,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
}

#[derive(Deserialize)]
struct Document {
    file_id: String,
    file_name: Option<String>,
    mime_type: Option<String>,
}

struct Inbound {
    chat: i64,
    words: Option<String>,
    forwarded: Option<Origin>,
    attachment: Option<Attachment>,
}

/// Where a forwarded message was first written, in plain words, and when.
struct Origin {
    from: String,
    date: Option<String>,
}

impl Origin {
    /// Bot API `MessageOrigin`: `user` and `hidden_user` name a person, `chat` and `channel` a place.
    fn of(origin: &Value) -> Self {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let named = |names: &[String], handle: &Value| {
            let mut name = names
                .iter()
                .filter(|n| !n.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            if let Some(handle) = handle.as_str() {
                name = format!("{name} (@{handle})");
            }
            name
        };
        let who = match origin["type"].as_str() {
            Some("user") => {
                let user = &origin["sender_user"];
                let names = [text(&user["first_name"]), text(&user["last_name"])];
                format!("user {}", named(&names, &user["username"]))
            }
            Some("hidden_user") => format!("user {}", text(&origin["sender_user_name"])),
            Some("chat") => {
                let chat = &origin["sender_chat"];
                format!("chat {}", named(&[text(&chat["title"])], &chat["username"]))
            }
            Some("channel") => {
                let chat = &origin["chat"];
                format!(
                    "channel {}",
                    named(&[text(&chat["title"])], &chat["username"])
                )
            }
            _ => String::new(),
        };
        Self {
            from: format!("telegram {who}").trim().to_owned(),
            date: origin["date"]
                .as_i64()
                .and_then(|at| DateTime::from_timestamp(at, 0))
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true)),
        }
    }
}

struct Attachment {
    file_id: String,
    shape: Shape,
}

enum Shape {
    Photo,
    Document { name: String, media_type: String },
}

impl Inbound {
    fn from_message(message: &Value) -> Option<Self> {
        let Message {
            chat,
            text,
            caption,
            photo,
            document,
            forward_origin,
        } = serde_json::from_value(message.clone()).ok()?;
        let largest = photo
            .into_iter()
            .max_by_key(|p| u64::from(p.width) * u64::from(p.height))
            .map(|p| Attachment {
                file_id: p.file_id,
                shape: Shape::Photo,
            });
        let attachment = largest.or_else(|| {
            document.map(|d| Attachment {
                file_id: d.file_id,
                shape: Shape::Document {
                    name: d.file_name.unwrap_or_else(|| "file".to_owned()),
                    media_type: d
                        .mime_type
                        .unwrap_or_else(|| "application/octet-stream".to_owned()),
                },
            })
        });
        let words = text.or(caption);
        (words.is_some() || attachment.is_some()).then_some(Self {
            chat: chat.id,
            words,
            forwarded: forward_origin.as_ref().map(Origin::of),
            attachment,
        })
    }
}

impl Attachment {
    fn inline_part(&self, path: &str, bytes: &[u8]) -> Value {
        let data = STANDARD.encode(bytes);
        let image = |media_type: &str| json!({"type": "image", "url": format!("data:{media_type};base64,{data}")});
        match &self.shape {
            Shape::Photo => image(picture_type(path)),
            Shape::Document { media_type, .. } if media_type.starts_with("image/") => {
                image(media_type)
            }
            Shape::Document { name, media_type } => {
                json!({"type": "file", "name": name, "media_type": media_type, "data": data})
            }
        }
    }

    fn stored_part(&self, path: &str, spool: &Spool) -> Value {
        let (name, media_type) = match &self.shape {
            Shape::Photo => (path.rsplit('/').next().unwrap_or(path), picture_type(path)),
            Shape::Document { name, media_type } => (name.as_str(), media_type.as_str()),
        };
        json!({
            "type": "file", "name": name, "media_type": media_type,
            "sha256": spool.sha256(), "size": spool.size,
        })
    }
}

/// Telegram sends pictures as JPEG, and says so in the extension of the path it gives.
fn picture_type(path: &str) -> &'static str {
    match path
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => "image/jpeg",
    }
}

struct Fetched {
    path: String,
    body: Body,
}

/// Decided from the bytes that arrive, never the size Telegram announced.
enum Body {
    Inline(Vec<u8>),
    Spooled(Spool),
}

impl Body {
    fn push(&mut self, chunk: &[u8]) -> Result<(), Error> {
        match self {
            Self::Inline(bytes) if (bytes.len() + chunk.len()) as u64 <= INLINE_LIMIT => {
                bytes.extend_from_slice(chunk);
            }
            Self::Inline(bytes) => {
                let mut spool = Spool::create().map_err(Error::Spool)?;
                spool.write(bytes)?;
                spool.write(chunk)?;
                *self = Self::Spooled(spool);
            }
            Self::Spooled(spool) => spool.write(chunk)?,
        }
        Ok(())
    }
}

struct Spool {
    path: PathBuf,
    file: File,
    hasher: Sha256,
    size: u64,
}

impl Spool {
    fn create() -> std::io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = env::temp_dir().join(format!("lina-telegram-{}-{nanos}", std::process::id()));
        let mut open = fs::OpenOptions::new();
        // Another account on this machine must not read the owner's file, and `create_new` refuses a planted link.
        open.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        let file = open.open(&path)?;
        Ok(Self {
            path,
            file,
            hasher: Sha256::new(),
            size: 0,
        })
    }

    // The bridge works one message at a time, so a blocking write to the local disk stalls nothing else.
    fn write(&mut self, chunk: &[u8]) -> Result<(), Error> {
        self.size += chunk.len() as u64;
        if self.size > LARGEST {
            return Err(Error::TooBig);
        }
        self.file.write_all(chunk).map_err(Error::Spool)?;
        self.hasher.update(chunk);
        Ok(())
    }

    fn sha256(&self) -> String {
        format!("{:x}", self.hasher.clone().finalize())
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// The signed address is a credential, so nothing prints it.
#[derive(Deserialize)]
struct Upload {
    url: String,
    headers: BTreeMap<String, String>,
}

struct Config {
    agent: String,
    bot_api: String,
    core: String,
    owner: i64,
    receipts: PathBuf,
}

fn parse_config(args: &[String]) -> Result<Config, Error> {
    let (mut agent, mut bot_api, mut core, mut owner, mut receipts) =
        (None, None, None, None, None);
    for pair in args.chunks(2) {
        let [flag, val] = pair else {
            return Err(Error::Usage);
        };
        match flag.as_str() {
            "--agent" => agent = Some(val.as_str()),
            "--bot-api" => bot_api = Some(val.as_str()),
            "--core" => core = Some(val.as_str()),
            "--owner" => owner = Some(val.as_str()),
            "--receipts" => receipts = Some(val.as_str()),
            _ => return Err(Error::Usage),
        }
    }
    Ok(Config {
        agent: agent.ok_or(Error::Usage)?.to_owned(),
        bot_api: bot_api.unwrap_or(DEFAULT_BOT_API).to_owned(),
        core: core.ok_or(Error::Usage)?.trim_end_matches('/').to_owned(),
        owner: owner
            .ok_or(Error::Usage)?
            .parse()
            .map_err(|_| Error::Usage)?,
        receipts: receipts.ok_or(Error::Usage)?.into(),
    })
}

fn required(name: &'static str) -> Result<String, Error> {
    env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or(Error::Unset(name))
}

struct Receipts {
    path: PathBuf,
    taken: BTreeMap<i64, u64>,
}

impl Receipts {
    fn load(path: &Path) -> Result<Self, Error> {
        let taken = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            path: path.to_owned(),
            taken,
        })
    }

    /// Records the update before work starts so a crash loses a reply rather than doubling it.
    fn take(&mut self, update_id: i64) -> Result<bool, Error> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.taken
            .retain(|_, t| now.saturating_sub(*t) < RECEIPT_LIFE.as_secs());
        if self.taken.insert(update_id, now).is_some() {
            return Ok(false);
        }
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec(&self.taken).unwrap_or_default())?;
        fs::rename(&tmp, &self.path)?;
        Ok(true)
    }
}

struct Client {
    http: reqwest::Client,
    /// `<bot api>/bot<token>`; never printed.
    bot: String,
    /// `<bot api>/file/bot<token>`; never printed.
    files: String,
    app_token: String,
    config: Config,
}

impl Client {
    async fn bot_api(
        &self,
        method: &'static str,
        body: Value,
        timeout: Duration,
    ) -> Result<Value, Error> {
        loop {
            let resp = self
                .http
                .post(format!("{}/{method}", self.bot))
                .json(&body)
                .timeout(timeout)
                .send()
                .await
                .map_err(Error::http)?;
            let mut reply: Value = resp.json().await.map_err(Error::http)?;
            if reply["ok"].as_bool() == Some(true) && !reply["result"].is_null() {
                return Ok(reply["result"].take());
            }
            // Retry flood-controlled calls after `retry_after` so no reply part is lost.
            if let Some(secs) = reply["parameters"]["retry_after"].as_u64() {
                tokio::time::sleep(Duration::from_secs(secs)).await;
                continue;
            }
            return Err(Error::Refused {
                method,
                description: reply["description"].as_str().unwrap_or_default().to_owned(),
            });
        }
    }

    async fn fetch(&self, file_id: &str) -> Result<Fetched, Error> {
        let info = self
            .bot_api(
                "getFile",
                json!({"file_id": file_id}),
                Duration::from_secs(30),
            )
            .await?;
        let Some(path) = info["file_path"].as_str() else {
            return Err(Error::Refused {
                method: "getFile",
                description: "it gave no path for the file".to_owned(),
            });
        };
        let resp = within(
            STALL,
            "Telegram",
            self.http.get(format!("{}/{path}", self.files)).send(),
        )
        .await?
        .map_err(Error::http)?;
        if !resp.status().is_success() {
            return Err(Error::Download(resp.status()));
        }
        let (mut chunks, mut body) = (resp.bytes_stream(), Body::Inline(Vec::new()));
        while let Some(chunk) = within(STALL, "Telegram", chunks.next()).await? {
            body.push(&chunk.map_err(Error::http)?)?;
        }
        Ok(Fetched {
            path: path.to_owned(),
            body,
        })
    }

    async fn ask(&self, spool: &Spool) -> Result<Option<Upload>, Error> {
        let ask = json!({"sha256": spool.sha256(), "size": spool.size});
        let resp = self
            .core_post("talk/files")
            .json(&ask)
            .send()
            .await
            .map_err(Error::http)?;
        match resp.status() {
            StatusCode::NO_CONTENT => Ok(None),
            StatusCode::ACCEPTED => resp.json().await.map(Some).map_err(Error::http),
            _ => Err(refusal(resp).await),
        }
    }

    async fn store(&self, spool: &Spool) -> Result<(), Error> {
        let Some(upload) = self.ask(spool).await? else {
            return Ok(());
        };
        let reader = File::open(&spool.path).map_err(Error::Spool)?;
        let chunks = stream::unfold(reader, |mut reader| async move {
            let mut chunk = vec![0; SPOOL_CHUNK];
            match reader.read(&mut chunk) {
                Ok(0) => None,
                Ok(n) => {
                    chunk.truncate(n);
                    Some((Ok(chunk), reader))
                }
                Err(e) => Some((Err(e), reader)),
            }
        });
        let to = transfer_address(&self.config.core, &upload.url)
            .map_err(|_| Error::Store("gave an upload address that is not a URL".to_owned()))?;
        let mut put = self
            .http
            .put(to)
            .header(CONTENT_LENGTH, spool.size)
            .body(reqwest::Body::wrap_stream(chunks));
        for (name, value) in &upload.headers {
            put = put.header(name, value);
        }
        let resp = within(UPLOAD_LIFE, "the large-file store", put.send())
            .await?
            .map_err(|e| Error::Store(format!("did not take the upload ({})", e.without_url())))?;
        if !resp.status().is_success() {
            return Err(Error::Store(format!(
                "refused the file ({})",
                resp.status()
            )));
        }
        match self.ask(spool).await? {
            None => Ok(()),
            Some(_) => Err(Error::Store(
                "does not hold the file after it took the upload".to_owned(),
            )),
        }
    }

    async fn parts(&self, inbound: &Inbound) -> Result<Vec<Value>, Error> {
        let mut parts = Vec::new();
        if let Some(words) = &inbound.words {
            parts.push(match &inbound.forwarded {
                Some(Origin { from, date }) => {
                    let mut part = json!({"type": "forwarded", "text": words, "from": from});
                    if let Some(date) = date {
                        part["date"] = json!(date);
                    }
                    part
                }
                None => json!({"type": "text", "text": words}),
            });
        }
        if let Some(file) = &inbound.attachment {
            let Fetched { path, body } = self.fetch(&file.file_id).await?;
            parts.push(match body {
                Body::Inline(bytes) => file.inline_part(&path, &bytes),
                Body::Spooled(spool) => {
                    self.store(&spool).await?;
                    file.stored_part(&path, &spool)
                }
            });
        }
        Ok(parts)
    }

    async fn replies(&self, inbound: &Inbound) -> Result<Vec<String>, Error> {
        self.talk(&self.parts(inbound).await?).await
    }

    fn core_post(&self, route: &str) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}/{route}", self.config.core))
            .header("x-lina-token", &self.app_token)
            .header("x-lina-client", "telegram")
    }

    async fn talk(&self, parts: &[Value]) -> Result<Vec<String>, Error> {
        let resp = self
            .core_post(&format!("agents/{}/talk", self.config.agent))
            .json(&json!({"parts": parts}))
            .send()
            .await
            .map_err(Error::http)?;
        if !resp.status().is_success() {
            return Err(refusal(resp).await);
        }
        Ok(answers(&resp.text().await.map_err(Error::http)?))
    }

    async fn take(&self, receipts: &mut Receipts, update: &Value) -> Result<(), Error> {
        let Some(id) = update["update_id"].as_i64() else {
            return Ok(());
        };
        let msg = &update["message"];
        if msg["from"]["id"].as_i64() != Some(self.config.owner) {
            return Ok(());
        }
        let Some(inbound) = Inbound::from_message(msg) else {
            return Ok(());
        };
        if !receipts.take(id)? {
            return Ok(());
        }
        let replies = self
            .replies(&inbound)
            .await
            .unwrap_or_else(|e| vec![e.to_string()]);
        for reply in replies {
            for part in split(&reply) {
                let body = json!({"chat_id": inbound.chat, "text": part});
                self.bot_api("sendMessage", body, Duration::from_secs(30))
                    .await?;
            }
        }
        Ok(())
    }
}

async fn refusal(resp: reqwest::Response) -> Error {
    let body: Value = resp.json().await.unwrap_or_default();
    let msg = body["error"]["message"]
        .as_str()
        .unwrap_or("no reason given");
    Error::Core(msg.to_owned())
}

async fn within<T>(
    limit: Duration,
    who: &'static str,
    step: impl Future<Output = T>,
) -> Result<T, Error> {
    tokio::time::timeout(limit, step)
        .await
        .map_err(|_| Error::TimedOut(who))
}

fn answers(body: &str) -> Vec<String> {
    body.split("\n\n")
        .filter_map(|block| {
            let field = |name: &str| block.lines().find_map(|l| l.strip_prefix(name));
            let key = match field("event: ")? {
                "assistant.completed" => "content",
                "error" => "message",
                _ => return None,
            };
            let data: Value = serde_json::from_str(field("data: ")?).unwrap_or_default();
            data[key]
                .as_str()
                .filter(|t| !t.trim().is_empty())
                .map(str::to_owned)
        })
        .collect()
}

fn split(text: &str) -> Vec<&str> {
    let (mut parts, mut start, mut units) = (Vec::new(), 0, 0);
    for (idx, ch) in text.char_indices() {
        if units + ch.len_utf16() > MAX_MESSAGE_UTF16 {
            parts.push(&text[start..idx]);
            (start, units) = (idx, 0);
        }
        units += ch.len_utf16();
    }
    parts.push(&text[start..]);
    parts
}

async fn run(config: Config) -> Result<Infallible, Error> {
    let bot_token = required("TELEGRAM_BOT_TOKEN")?;
    let api = config.bot_api.trim_end_matches('/').to_owned();
    let client = Client {
        http: reqwest::Client::builder().build().map_err(Error::http)?,
        bot: format!("{api}/bot{bot_token}"),
        files: format!("{api}/file/bot{bot_token}"),
        app_token: required("LINA_APP_TOKEN")?,
        config,
    };
    let mut receipts = Receipts::load(&client.config.receipts)?;
    eprintln!("lina-telegram: polling");
    let mut offset = None;
    loop {
        let poll = json!({
            "offset": offset, "timeout": POLL_SECONDS, "allowed_updates": ["message"],
        });
        let timeout = Duration::from_secs(POLL_SECONDS + 10);
        let updates = match client.bot_api("getUpdates", poll, timeout).await {
            Ok(Value::Array(list)) => list,
            Ok(_) => Vec::new(),
            Err(error) => {
                eprintln!("lina-telegram: {error}");
                tokio::time::sleep(RETRY).await;
                continue;
            }
        };
        for update in &updates {
            if let Some(id) = update["update_id"].as_i64() {
                offset = Some(id + 1);
            }
            match client.take(&mut receipts, update).await {
                // Next poll would confirm an update that ran no turn, so stop before polling again.
                Err(error @ Error::Receipts(_)) => return Err(error),
                Err(error) => eprintln!("lina-telegram: {error}"),
                Ok(()) => {}
            }
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args == ["--version"] {
        println!("lina-telegram {}", lina_core::VERSION);
        return ExitCode::SUCCESS;
    }
    let err = match parse_config(&args) {
        Ok(cfg) => {
            let Err(err) = run(cfg).await;
            err
        }
        Err(error) => error,
    };
    eprintln!("lina-telegram: {err}");
    ExitCode::FAILURE
}
