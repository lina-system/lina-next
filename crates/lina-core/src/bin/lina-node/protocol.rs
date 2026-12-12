//! Node protocol client (docs/api/platform-node.yaml) and direct large-file store transfers.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::stream;
use lina_core::artifacts;
use lina_core::large_files::{POINTER_LIMIT, Sha256};
use lina_core::nodes::{Facts, Failure};
use reqwest::header::CONTENT_LENGTH;
use reqwest::{Body, Method, RequestBuilder, Response, StatusCode, Url};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256 as Hasher};
use tokio::fs::File;
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Polls wait longer: the core reads up to 2 minutes of `after` task files before answering.
const POLL_TIMEOUT: Duration = Duration::from_secs(300);
/// Upload timeout grows by 1s per 64 KiB so slow links do not cut off retries.
const SLOWEST_UPLOAD: u64 = 64 * 1024;
const CHUNK: usize = 1024 * 1024;

#[derive(Clone, Copy, Serialize)]
pub struct Held {
    pub run: Uuid,
    pub claim: Uuid,
}

#[derive(PartialEq, Serialize)]
pub struct Failing {
    pub tool: &'static str,
    #[serde(flatten)]
    pub failure: Failure,
}

#[derive(Deserialize)]
pub struct Answer {
    pub run: Option<Given>,
    pub stop: Vec<Uuid>,
    pub lease: f64,
    #[serde(default)]
    pub notes: Vec<Noted>,
}

#[derive(Deserialize)]
pub struct Noted {
    pub run: Uuid,
    pub words: String,
}

#[derive(Deserialize)]
pub struct Given {
    pub run: Uuid,
    pub claim: Uuid,
    pub task: Uuid,
    pub tool: Option<String>,
    pub brief: String,
    pub repo: Option<String>,
    pub base: Option<String>,
    #[serde(default)]
    pub skills: Option<lina_core::goals::run_skills::Skills>,
    #[serde(default)]
    pub after: Vec<lina_core::goals::run_after::AfterFile>,
    #[serde(default)]
    pub secrets: Vec<Handed>,
    #[serde(default)]
    pub gpu: Option<u32>,
}

/// Vault secret handed to a run. No Debug, Clone, or Serialize so values never leak via formatting.
#[derive(Deserialize)]
pub struct Handed {
    pub item: String,
    pub env: String,
    pub file: bool,
    #[serde(deserialize_with = "decode_b64")]
    pub value: Vec<u8>,
}

fn decode_b64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    STANDARD
        .decode(String::deserialize(deserializer)?)
        .map_err(serde::de::Error::custom)
}

#[derive(Serialize)]
pub struct Leak {
    pub item: String,
    pub file: String,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Cause {
    Exit,
    Timeout,
}

#[derive(Serialize)]
pub struct Report {
    pub cause: Cause,
    pub exit_code: Option<i32>,
    pub result: Option<String>,
    pub head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_until: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leak: Option<Leak>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
}

#[derive(Deserialize)]
pub struct Joined {
    pub node: Uuid,
    pub token: String,
}

#[derive(Debug, thiserror::Error)]
pub enum CallError {
    #[error("the core could not be reached: {0}")]
    Unreachable(#[from] reqwest::Error),
    #[error("the core answered {0}")]
    Status(StatusCode),
    #[error("the core's address is not a URL: {0}")]
    Address(#[from] url::ParseError),
}

impl CallError {
    pub fn away(&self) -> bool {
        match self {
            Self::Unreachable(_) => true,
            Self::Status(status) => status.is_server_error(),
            Self::Address(_) => false,
        }
    }
}

pub enum Large {
    Stored,
    ByCore,
}

#[derive(Debug, thiserror::Error)]
pub enum LargeError {
    #[error(transparent)]
    Core(#[from] CallError),
    #[error("the file could not be read: {0}")]
    Read(#[from] io::Error),
    #[error("the large-file store could not be reached: {0}")]
    Unreachable(reqwest::Error),
    #[error("the large-file store answered {0}")]
    Status(StatusCode),
}

#[derive(Deserialize)]
struct SignedUpload {
    url: String,
    headers: BTreeMap<String, String>,
}

enum Asked {
    Off,
    Recorded,
    Upload(SignedUpload),
}

/// Strips signed URLs from reqwest errors so signatures never reach task logs.
pub fn unreachable(error: reqwest::Error) -> LargeError {
    LargeError::Unreachable(error.without_url())
}

fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder().timeout(CALL_TIMEOUT).build()
}

fn base_url(core: &str) -> String {
    format!("{}/api/lina/node", core.trim_end_matches('/'))
}

async fn check_status(req: RequestBuilder, allow_4xx: bool) -> Result<Response, CallError> {
    let resp = req.send().await?;
    let s = resp.status();
    if s.is_success() || (allow_4xx && s.is_client_error()) {
        Ok(resp)
    } else {
        Err(CallError::Status(s))
    }
}

pub async fn join(core: &str, code: &str) -> Result<Joined, CallError> {
    let url = format!("{}/join", base_url(core));
    let req = client()?.post(url).json(&json!({"code": code}));
    Ok(check_status(req, false).await?.json().await?)
}

pub struct Core {
    client: reqwest::Client,
    base: String,
    token: String,
}

impl Core {
    pub fn new(core: &str, token: String) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: client()?,
            base: base_url(core),
            token,
        })
    }

    fn req(&self, method: Method, url: Url) -> RequestBuilder {
        self.client.request(method, url).bearer_auth(&self.token)
    }

    fn run_url(&self, held: Held, kind: &str, name: &str) -> Result<Url, CallError> {
        let mut url = Url::parse(&self.base)?;
        if let Ok(mut segs) = url.path_segments_mut() {
            segs.extend(["runs", &held.run.to_string(), kind])
                .extend(name.split('/'));
        }
        Ok(url)
    }

    pub async fn poll(
        &self,
        facts: &Facts,
        room: u32,
        free_gpus: &[u32],
        tools: &[&str],
        failing: &[Failing],
        claims: &[Held],
    ) -> Result<Answer, CallError> {
        let body = json!({
            "facts": facts, "room": room, "free_gpus": free_gpus,
            "tools": tools, "failing": failing, "claims": claims,
        });
        let url = Url::parse(&format!("{}/poll", self.base))?;
        let req = self
            .req(Method::POST, url)
            .timeout(POLL_TIMEOUT)
            .json(&body);
        Ok(check_status(req, false).await?.json().await?)
    }

    /// Delivers the end report; 4xx (stale claim) is treated as finished so the node moves on.
    pub async fn end(&self, held: Held, report: &Report) -> Result<(), CallError> {
        #[derive(Serialize)]
        struct End<'a> {
            claim: Uuid,
            #[serde(flatten)]
            report: &'a Report,
        }
        let url = Url::parse(&format!("{}/runs/{}/end", self.base, held.run))?;
        let req = self.req(Method::POST, url).json(&End {
            claim: held.claim,
            report,
        });
        check_status(req, true).await?;
        Ok(())
    }

    pub async fn upload(&self, held: Held, name: &str, bytes: Vec<u8>) -> Result<(), CallError> {
        let url = self.run_url(held, "artifacts", name)?;
        let sha: String = artifacts::sha256(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let timeout = CALL_TIMEOUT + Duration::from_secs(bytes.len() as u64 / SLOWEST_UPLOAD);
        let req = self
            .req(Method::PUT, url)
            .header("x-lina-claim", held.claim.to_string())
            .header("x-lina-sha256", sha)
            .timeout(timeout)
            .body(bytes);
        check_status(req, false).await?;
        Ok(())
    }

    pub async fn large_file_url(&self, sha256: Sha256) -> Result<Option<String>, CallError> {
        let url = Url::parse(&format!("{}/large-files/{sha256}", self.base))?;
        let resp = self.req(Method::GET, url).send().await?;
        match resp.status() {
            StatusCode::OK => Ok(resp.json::<Value>().await?["url"]
                .as_str()
                .map(str::to_owned)),
            StatusCode::SERVICE_UNAVAILABLE => Ok(None),
            status => Err(CallError::Status(status)),
        }
    }

    async fn ask_large(&self, held: Held, name: &str, ask: &Value) -> Result<Asked, CallError> {
        let url = self.run_url(held, "large-artifacts", name)?;
        let req = self
            .req(Method::POST, url)
            .header("x-lina-claim", held.claim.to_string());
        let resp = req.json(ask).send().await?;
        match resp.status() {
            StatusCode::SERVICE_UNAVAILABLE => Ok(Asked::Off),
            StatusCode::NO_CONTENT => Ok(Asked::Recorded),
            StatusCode::ACCEPTED => Ok(Asked::Upload(resp.json().await?)),
            status => Err(CallError::Status(status)),
        }
    }

    pub async fn upload_large(
        &self,
        held: Held,
        name: &str,
        path: &Path,
    ) -> Result<Large, LargeError> {
        if tokio::fs::metadata(path).await?.len() <= POINTER_LIMIT {
            return Ok(Large::ByCore);
        }
        let (sha256, size) = hash_file(path).await?;
        let ask = json!({"sha256": sha256.to_string(), "size": size});
        let upload = match self.ask_large(held, name, &ask).await? {
            Asked::Off => return Ok(Large::ByCore),
            Asked::Recorded => return Ok(Large::Stored),
            Asked::Upload(upload) => upload,
        };
        put_large(&upload, path, size).await?;
        match self.ask_large(held, name, &ask).await? {
            Asked::Recorded => Ok(Large::Stored),
            Asked::Off => Err(CallError::Status(StatusCode::SERVICE_UNAVAILABLE).into()),
            Asked::Upload(_) => Err(CallError::Status(StatusCode::ACCEPTED).into()),
        }
    }
}

async fn hash_file(path: &Path) -> io::Result<(Sha256, u64)> {
    let mut file = File::open(path).await?;
    let (mut hasher, mut chunk, mut size) = (Hasher::new(), vec![0; CHUNK], 0);
    loop {
        let read = file.read(&mut chunk).await?;
        if read == 0 {
            return Ok((Sha256(hasher.finalize().into()), size));
        }
        hasher.update(&chunk[..read]);
        size += read as u64;
    }
}

async fn put_large(upload: &SignedUpload, path: &Path, size: u64) -> Result<(), LargeError> {
    let file = File::open(path).await?;
    let chunks = stream::try_unfold(file, |mut file| async move {
        let mut chunk = vec![0; CHUNK];
        let read = file.read(&mut chunk).await?;
        chunk.truncate(read);
        Ok::<_, io::Error>((read > 0).then_some((chunk, file)))
    });
    let mut req = reqwest::Client::new()
        .put(upload.url.as_str())
        .header(CONTENT_LENGTH, size)
        .body(Body::wrap_stream(chunks));
    for (k, v) in &upload.headers {
        req = req.header(k, v);
    }
    let resp = req.send().await.map_err(unreachable)?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(LargeError::Status(resp.status()))
    }
}
