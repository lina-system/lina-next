//! The large-file store (docs/core/storage.md): holds blobs over [`POINTER_LIMIT`] by sha256, while the forge stores
//! a [`Pointer`]. It is the folder `LINA_HOME/large-files` unless `serve` names an S3-compatible store. Nodes and the
//! app move the bytes only through signed addresses the core issues: presigned URLs of the external store, or the
//! core's own signed paths, which stream the built-in store.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::str::{self, FromStr};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use futures_util::{Stream, StreamExt as _};
use hmac::{Hmac, KeyInit, Mac};
use regex::Regex;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Deserializer};
use sha2_0_11::Digest as _;
use subtle::ConstantTimeEq as _;
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{OwnedRwLockReadGuard, RwLock};
use url::{Url, form_urlencoded};
use uuid::Uuid;

pub const POINTER_LIMIT: u64 = 8 * 1024 * 1024;
pub const LARGEST: u64 = 5 * 1024 * 1024 * 1024;
pub const ADDRESS_LIFE: Duration = Duration::from_secs(3600);
pub const FOLDER: &str = "large-files";
pub const STREAMED: &str = "/api/lina/large-files/";
const API: &str = "/api/lina";
const PARTIAL: &str = "partial";
const CALL_LIMIT: Duration = Duration::from_secs(30);
const POINTER_HEAD: &[u8] = b"lina-large-file 1\nsha256 ";

static XML: LazyLock<[Regex; 5]> = LazyLock::new(|| {
    [
        r"(?s)<Contents>(.*?)</Contents>",
        r"(?s)<Key>(.*?)</Key>",
        r"<Size>(\d+)</Size>",
        r"<LastModified>(.*?)</LastModified>",
        r"(?s)<NextContinuationToken>(.*?)</NextContinuationToken>",
    ]
    .map(|pat| Regex::new(pat).unwrap())
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Sha256(pub [u8; 32]);

#[derive(Debug, thiserror::Error)]
#[error("a sha256 is 64 hex digits")]
pub struct NotSha256;

impl FromStr for Sha256 {
    type Err = NotSha256;

    fn from_str(text: &str) -> Result<Self, NotSha256> {
        // Check every byte since `u8::from_str_radix` accepts `+f`.
        if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(NotSha256);
        }
        let mut digest = [0; 32];
        for (byte, pair) in digest.iter_mut().zip(text.as_bytes().chunks(2)) {
            let pair = str::from_utf8(pair).map_err(|_| NotSha256)?;
            *byte = u8::from_str_radix(pair, 16).map_err(|_| NotSha256)?;
        }
        Ok(Self(digest))
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl<'de> Deserialize<'de> for Sha256 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Owned because percent-decoded path segments or JSON strings with escapes cannot borrow.
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pointer {
    pub sha256: Sha256,
    pub size: u64,
}

impl Pointer {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let rest = str::from_utf8(bytes.strip_prefix(POINTER_HEAD)?).ok()?;
        let (sha256, size) = rest.strip_suffix('\n')?.split_once("\nsize ")?;
        let pointer = Self {
            sha256: sha256.parse().ok()?,
            size: size.parse().ok()?,
        };
        // Reject upper-case hex, signs, or leading zeros by requiring canonical serialization match.
        (pointer.bytes() == bytes).then_some(pointer)
    }

    pub fn bytes(&self) -> Vec<u8> {
        format!(
            "lina-large-file 1\nsha256 {}\nsize {}\n",
            self.sha256, self.size
        )
        .into_bytes()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bucket {
    Files,
    Brain,
}

impl Bucket {
    pub fn folder(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Brain => "brain",
        }
    }

    pub fn of_folder(name: &str) -> Option<Self> {
        [Self::Files, Self::Brain]
            .into_iter()
            .find(|bucket| bucket.folder() == name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum For {
    Machine,
    App,
}

#[derive(Clone, Debug)]
pub struct Address {
    endpoint: Url,
    bucket: String,
}

impl Address {
    pub fn parse(text: &str) -> Option<Self> {
        let mut endpoint = Url::parse(text).ok()?;
        let bucket = endpoint
            .path_segments()?
            .next_back()
            .filter(|b| !b.is_empty())?
            .to_owned();
        endpoint.path_segments_mut().ok()?.pop();
        Some(Self { endpoint, bucket })
    }

    fn name(&self, bucket: Bucket) -> String {
        match bucket {
            Bucket::Files => self.bucket.clone(),
            Bucket::Brain => format!("{}-brain", self.bucket),
        }
    }

    fn bucket(&self, bucket: Bucket) -> String {
        let base = self.endpoint.as_str().trim_end_matches('/');
        format!("{base}/{}", self.name(bucket))
    }

    fn object(&self, bucket: Bucket, key: &str) -> Url {
        Url::parse(&format!("{}/{}", self.bucket(bucket), encode(key)))
            .expect("an encoded key keeps the endpoint an address")
    }
}

struct Key {
    id: String,
    secret: String,
    region: String,
}

/// Holds the `gc_gate` read lock across [`LargeFiles::holds`] and DB recording so daily GC cannot delete a reused object.
#[derive(Debug)]
pub struct UsingGuard {
    _guard: OwnedRwLockReadGuard<()>,
}

struct S3 {
    address: Address,
    app: Address,
    key: Key,
    client: Client,
}

pub struct BuiltIn {
    root: PathBuf,
    key: [u8; 32],
}

enum Backend {
    S3(Box<S3>),
    BuiltIn(BuiltIn),
}

pub struct LargeFiles {
    backend: Backend,
    gc_gate: Arc<RwLock<()>>,
    pinned: Arc<Mutex<HashSet<Sha256>>>,
}

#[derive(Debug)]
pub struct Download {
    pub url: String,
    pub expires_at: i64,
}

#[derive(Debug)]
pub struct Upload {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub expires_at: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Object {
    pub key: String,
    pub size: u64,
    pub modified: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum LargeFilesError {
    #[error("the large-file store could not be reached: {0}")]
    Unreachable(reqwest::Error),
    #[error("the large-file store answered {0}")]
    Status(StatusCode),
    #[error("the large-file store's answer does not parse: {0}")]
    Parse(&'static str),
    #[error("an object already exists at that sha256 with a different size")]
    SizeMismatch,
    #[error("the built-in large-file store's folder: {0}")]
    Folder(#[from] io::Error),
}

impl From<reqwest::Error> for LargeFilesError {
    fn from(error: reqwest::Error) -> Self {
        Self::Unreachable(error.without_url())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Transfer {
    Get { media_type: String },
    Put { size: u64 },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Denied {
    Signature,
    Expired,
}

#[derive(Debug, thiserror::Error)]
pub enum TakeError {
    #[error("the sender stopped before the end")]
    Interrupted,
    #[error("the bytes are not the size and sha256 the address was signed for")]
    Differs,
    #[error(transparent)]
    Folder(#[from] io::Error),
}

struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl LargeFiles {
    pub fn new(
        address: Address,
        app: Option<Address>,
        region: &str,
        key_id: String,
        secret: String,
    ) -> Self {
        let client = Client::builder()
            .timeout(CALL_LIMIT)
            .build()
            .expect("a client with a time limit builds");
        Self::of(Backend::S3(Box::new(S3 {
            app: app.unwrap_or_else(|| address.clone()),
            address,
            key: Key {
                id: key_id,
                secret,
                region: region.to_owned(),
            },
            client,
        })))
    }

    /// Writes nothing to `root` until the first upload, so `storage check` reads a restored folder without changing it.
    pub fn built_in(root: PathBuf) -> Self {
        let mut key = [0; 32];
        getrandom::fill(&mut key).expect("the system random source");
        Self::of(Backend::BuiltIn(BuiltIn { root, key }))
    }

    fn of(backend: Backend) -> Self {
        Self {
            backend,
            gc_gate: Arc::new(RwLock::new(())),
            pinned: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn streamed(&self) -> Option<&BuiltIn> {
        match &self.backend {
            Backend::S3(_) => None,
            Backend::BuiltIn(built_in) => Some(built_in),
        }
    }

    /// Removes the uploads a stopped core left unfinished. `&mut self` is the proof that no upload is running.
    pub async fn clear_unfinished(&mut self) -> io::Result<()> {
        match &self.backend {
            Backend::S3(_) => Ok(()),
            Backend::BuiltIn(built_in) => built_in.clear_partial().await,
        }
    }

    fn lock_pinned(&self) -> std::sync::MutexGuard<'_, HashSet<Sha256>> {
        self.pinned.lock().expect("pinned hashes lock poisoned")
    }

    /// Pins `sha256` through recording its DB reference; acquires `gc_gate` first so an active `begin_gc` clears first.
    pub async fn using(&self, sha256: Sha256) -> UsingGuard {
        self.using_all([sha256]).await
    }

    /// Pins every hash of `shas` under one read lock. A caller needing several pins asks once: the gate is fair, so a
    /// second read lock taken while `begin_gc` waits for the first would wait for the pass that waits for the first.
    pub async fn using_all(&self, shas: impl IntoIterator<Item = Sha256>) -> UsingGuard {
        let guard = Arc::clone(&self.gc_gate).read_owned().await;
        self.lock_pinned().extend(shas);
        UsingGuard { _guard: guard }
    }

    pub(crate) async fn begin_gc(&self) {
        let _gate = self.gc_gate.write().await;
        self.lock_pinned().clear();
    }

    pub(crate) async fn delete_if_unpinned(
        &self,
        bucket: Bucket,
        key: &str,
    ) -> Result<bool, LargeFilesError> {
        let _gate = self.gc_gate.write().await;
        if key
            .parse::<Sha256>()
            .is_ok_and(|s| self.lock_pinned().contains(&s))
        {
            return Ok(false);
        }
        self.delete(bucket, key).await?;
        Ok(true)
    }

    pub fn name(&self, bucket: Bucket) -> String {
        match &self.backend {
            Backend::S3(s3) => s3.address.name(bucket),
            Backend::BuiltIn(_) => format!("{FOLDER}/{}", bucket.folder()),
        }
    }

    /// The built-in store answers with `media_type`; an external store answers with the type its upload named.
    pub fn download(&self, to: For, bucket: Bucket, sha256: &Sha256, media_type: &str) -> Download {
        let now = now();
        let url = match &self.backend {
            Backend::S3(s3) => {
                let url = s3.reached(to).object(bucket, &sha256.to_string());
                presign("GET", url, &[], &s3.key, now).into()
            }
            Backend::BuiltIn(built_in) => {
                let media_type = media_type.to_owned();
                built_in.address(bucket, sha256, &Transfer::Get { media_type }, now)
            }
        };
        Download {
            url,
            expires_at: expires_at(now),
        }
    }

    pub fn upload(
        &self,
        to: For,
        bucket: Bucket,
        sha256: &Sha256,
        size: u64,
        content_type: &str,
    ) -> Upload {
        let now = now();
        let (url, headers) = match &self.backend {
            Backend::S3(s3) => {
                let checksum = STANDARD.encode(sha256.0);
                let signed = [
                    ("content-type", content_type),
                    ("x-amz-checksum-sha256", &checksum),
                ];
                let obj = s3.reached(to).object(bucket, &sha256.to_string());
                (
                    presign("PUT", obj, &signed, &s3.key, now).into(),
                    signed.map(|(k, v)| (k, v.to_owned())).to_vec(),
                )
            }
            Backend::BuiltIn(built_in) => (
                built_in.address(bucket, sha256, &Transfer::Put { size }, now),
                Vec::new(),
            ),
        };
        Upload {
            url,
            headers,
            expires_at: expires_at(now),
        }
    }

    /// An external store vouches for the hash with its own checksum; the built-in store only ever keeps bytes it hashed itself.
    /// A caller records a reference to an object this reports as held, so the built-in store first puts its name on disk.
    pub async fn holds(
        &self,
        bucket: Bucket,
        sha256: &Sha256,
        size: u64,
    ) -> Result<bool, LargeFilesError> {
        match &self.backend {
            Backend::S3(s3) => s3.holds(bucket, sha256, size).await,
            Backend::BuiltIn(built_in) => match fs::metadata(built_in.object(bucket, sha256)).await
            {
                Ok(kept) if kept.len() == size => {
                    // The name can be newer than its folders' last sync: an upload not answered yet, one whose sync
                    // failed, or one a stopped core left.
                    built_in.lasting(bucket).await?;
                    Ok(true)
                }
                Ok(_) => Err(LargeFilesError::SizeMismatch),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error.into()),
            },
        }
    }

    pub async fn list(&self, bucket: Bucket) -> Result<Vec<Object>, LargeFilesError> {
        match &self.backend {
            Backend::S3(s3) => s3.list(bucket).await,
            Backend::BuiltIn(built_in) => Ok(built_in.list(bucket).await?),
        }
    }

    pub async fn delete(&self, bucket: Bucket, key: &str) -> Result<(), LargeFilesError> {
        match &self.backend {
            Backend::S3(s3) => s3.delete(bucket, key).await,
            Backend::BuiltIn(built_in) => {
                let kept = built_in.root.join(bucket.folder()).join(key);
                match fs::remove_file(kept).await {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
                    _ => Ok(()),
                }
            }
        }
    }
}

impl S3 {
    fn reached(&self, to: For) -> &Address {
        match to {
            For::Machine => &self.address,
            For::App => &self.app,
        }
    }

    async fn holds(
        &self,
        bucket: Bucket,
        sha256: &Sha256,
        size: u64,
    ) -> Result<bool, LargeFilesError> {
        const MODE: (&str, &str) = ("x-amz-checksum-mode", "ENABLED");
        let url = self.sign(
            "HEAD",
            self.address.object(bucket, &sha256.to_string()),
            &[MODE],
        );
        let answer = self.client.head(url).header(MODE.0, MODE.1).send().await?;
        match answer.status() {
            StatusCode::NOT_FOUND => Ok(false),
            StatusCode::OK => {
                let header = |name| answer.headers().get(name).and_then(|v| v.to_str().ok());
                // `Response::content_length` reads body length, which HEAD responses omit.
                let ok_sum =
                    header("x-amz-checksum-sha256") == Some(STANDARD.encode(sha256.0).as_str());
                let ok_size = header("content-length") == Some(size.to_string().as_str());
                if ok_sum && ok_size {
                    Ok(true)
                } else if !ok_size {
                    Err(LargeFilesError::SizeMismatch)
                } else {
                    Err(LargeFilesError::Parse(
                        "an existing object has a missing or mismatched x-amz-checksum-sha256",
                    ))
                }
            }
            status => Err(LargeFilesError::Status(status)),
        }
    }

    async fn list(&self, bucket: Bucket) -> Result<Vec<Object>, LargeFilesError> {
        let mut objects = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut addr = format!("{}?list-type=2", self.address.bucket(bucket));
            if let Some(t) = &token {
                addr.push_str(&format!("&continuation-token={}", encode(t)));
            }
            let url = Url::parse(&addr).expect("an encoded query keeps the bucket an address");
            let answer = self.client.get(self.sign("GET", url, &[])).send().await?;
            if answer.status() != StatusCode::OK {
                return Err(LargeFilesError::Status(answer.status()));
            }
            let body = answer.text().await?;
            for contents in XML[0].captures_iter(&body) {
                objects.push(object(&contents[1])?);
            }
            match XML[4].captures(&body) {
                Some(next) => token = Some(next[1].to_owned()),
                None => return Ok(objects),
            }
        }
    }

    async fn delete(&self, bucket: Bucket, key: &str) -> Result<(), LargeFilesError> {
        let url = self.sign("DELETE", self.address.object(bucket, key), &[]);
        let answer = self.client.delete(url).send().await?;
        if answer.status().is_success() {
            Ok(())
        } else {
            Err(LargeFilesError::Status(answer.status()))
        }
    }

    fn sign(&self, method: &str, url: Url, headers: &[(&str, &str)]) -> Url {
        presign(method, url, headers, &self.key, now())
    }
}

impl BuiltIn {
    fn object(&self, bucket: Bucket, sha256: &Sha256) -> PathBuf {
        self.root.join(bucket.folder()).join(sha256.to_string())
    }

    fn signature(&self, method: &str, bucket: Bucket, sha256: &Sha256, query: &str) -> String {
        let signed = format!("{method}\n{}\n{sha256}\n{query}", bucket.folder());
        hex(&hmac(&self.key, &signed))
    }

    pub(crate) fn address(
        &self,
        bucket: Bucket,
        sha256: &Sha256,
        transfer: &Transfer,
        now: DateTime<Utc>,
    ) -> String {
        let (method, param) = match transfer {
            Transfer::Get { media_type } => ("GET", format!("type={}", encode(media_type))),
            Transfer::Put { size } => ("PUT", format!("size={size}")),
        };
        let query = format!("expires={}&{param}", expires_at(now));
        let signature = self.signature(method, bucket, sha256, &query);
        format!(
            "{STREAMED}{}/{sha256}?{query}&signature={signature}",
            bucket.folder()
        )
    }

    pub fn admits(
        &self,
        method: &str,
        bucket: Bucket,
        sha256: &Sha256,
        query: &str,
    ) -> Result<Transfer, Denied> {
        let (query, signature) = query.rsplit_once("&signature=").ok_or(Denied::Signature)?;
        let ours = self.signature(method, bucket, sha256, query);
        if !bool::from(ours.as_bytes().ct_eq(signature.as_bytes())) {
            return Err(Denied::Signature);
        }
        let field = |name: &str| {
            form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        let expires: i64 = field("expires")
            .and_then(|at| at.parse().ok())
            .ok_or(Denied::Signature)?;
        if now().timestamp() >= expires {
            return Err(Denied::Expired);
        }
        let admitted = match method {
            "PUT" => field("size")
                .and_then(|size| size.parse().ok())
                .map(|size| Transfer::Put { size }),
            _ => field("type").map(|media_type| Transfer::Get { media_type }),
        };
        admitted.ok_or(Denied::Signature)
    }

    pub async fn open(&self, bucket: Bucket, sha256: &Sha256) -> io::Result<Option<(File, u64)>> {
        let file = match File::open(self.object(bucket, sha256)).await {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let size = file.metadata().await?.len();
        Ok(Some((file, size)))
    }

    pub async fn take<B: AsRef<[u8]>, E>(
        &self,
        bucket: Bucket,
        sha256: &Sha256,
        size: u64,
        bytes: &mut (impl Stream<Item = Result<B, E>> + Unpin),
    ) -> Result<(), TakeError> {
        let folder = self.root.join(PARTIAL);
        fs::create_dir_all(&folder).await?;
        let partial = Partial(folder.join(Uuid::new_v4().to_string()));
        let mut file = File::create(&partial.0).await?;
        let (mut hasher, mut written) = (sha2_0_11::Sha256::new(), 0);
        while let Some(chunk) = bytes.next().await {
            let chunk = chunk.map_err(|_| TakeError::Interrupted)?;
            let chunk = chunk.as_ref();
            written += chunk.len() as u64;
            if written > size {
                return Err(TakeError::Differs);
            }
            hasher.update(chunk);
            file.write_all(chunk).await?;
        }
        if written != size || hasher.finalize()[..] != sha256.0 {
            return Err(TakeError::Differs);
        }
        // On disk before it has its name, so a crash cannot leave a short file under a sha256.
        file.sync_all().await?;
        fs::create_dir_all(self.root.join(bucket.folder())).await?;
        fs::rename(&partial.0, self.object(bucket, sha256)).await?;
        Ok(self.lasting(bucket).await?)
    }

    /// Puts the names in `bucket` on disk. A power loss keeps a name, and a folder made for it, only once the folder
    /// that holds each is on disk: the bucket, the store, and the home the store is in. An upload is answered, and an
    /// object is reported as held, only after this. A name this fails for stays where it is, because a reference may
    /// already point at that object; it is held once a later sync succeeds.
    async fn lasting(&self, bucket: Bucket) -> io::Result<()> {
        for folder in self.root.join(bucket.folder()).ancestors().take(3) {
            File::open(folder).await?.sync_all().await?;
        }
        Ok(())
    }

    async fn clear_partial(&self) -> io::Result<()> {
        match fs::remove_dir_all(self.root.join(PARTIAL)).await {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    async fn list(&self, bucket: Bucket) -> io::Result<Vec<Object>> {
        let mut entries = match fs::read_dir(self.root.join(bucket.folder())).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut objects = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let kept = entry.metadata().await?;
            let modified = kept
                .modified()?
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs().cast_signed());
            objects.push(Object {
                key: entry.file_name().to_string_lossy().into_owned(),
                size: kept.len(),
                modified,
            });
        }
        Ok(objects)
    }
}

/// The address a client sends the bytes of a signed transfer to. A path under [`STREAMED`] is on the core the client
/// already talks to, whose `/api/lina` is at `api`; anything else must be an address in full, so an answer cannot
/// name another host by a path such as `//host/`. The signature is the whole credential: a client sends neither
/// address its core token.
pub fn transfer_address(api: &str, url: &str) -> Result<Url, url::ParseError> {
    if !url.starts_with(STREAMED) {
        return Url::parse(url);
    }
    let under_api = &url[API.len()..];
    Url::parse(&format!("{}{under_api}", api.trim_end_matches('/')))
}

fn object(contents: &str) -> Result<Object, LargeFilesError> {
    let field = |idx: usize, name| {
        XML[idx]
            .captures(contents)
            .map(|m| m[1].to_owned())
            .ok_or(LargeFilesError::Parse(name))
    };
    let modified = field(3, "an object has no LastModified")?;
    Ok(Object {
        key: field(1, "an object has no Key")?,
        size: field(2, "an object has no Size")?
            .parse()
            .map_err(|_| LargeFilesError::Parse("an object's Size is out of range"))?,
        modified: DateTime::parse_from_rfc3339(&modified)
            .map_err(|_| LargeFilesError::Parse("an object's LastModified is not a time"))?
            .timestamp(),
    })
}

fn now() -> DateTime<Utc> {
    DateTime::<Utc>::from(SystemTime::now())
}
fn expires_at(now: DateTime<Utc>) -> i64 {
    now.timestamp() + ADDRESS_LIFE.as_secs().cast_signed()
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac =
        Hmac::<sha2_0_11::Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// SigV4 query presigner for S3 (`UNSIGNED-PAYLOAD`). `url` must already be S3-encoded.
fn presign(
    method: &str,
    mut url: Url,
    headers: &[(&str, &str)],
    key: &Key,
    now: DateTime<Utc>,
) -> Url {
    let (date, time) = (
        now.format("%Y%m%d").to_string(),
        now.format("%Y%m%dT%H%M%SZ").to_string(),
    );
    let scope = format!("{date}/{}/s3/aws4_request", key.region);
    // `Url::port` is None for the scheme's default port, matching the Host header.
    let raw_host = url.host_str().unwrap_or_default();
    let host = url
        .port()
        .map_or_else(|| raw_host.to_owned(), |p| format!("{raw_host}:{p}"));
    let mut signed: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| {
            (
                k.to_ascii_lowercase(),
                v.split_whitespace().collect::<Vec<_>>().join(" "),
            )
        })
        .chain([("host".to_owned(), host)])
        .collect();
    signed.sort();
    let names = signed
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let hdrs: String = signed.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let cred = encode(&format!("{}/{scope}", key.id));
    let auth = format!(
        "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={cred}&X-Amz-Date={time}&X-Amz-Expires={}&X-Amz-SignedHeaders={}",
        ADDRESS_LIFE.as_secs(),
        encode(&names),
    );
    let query = match url.query().filter(|q| !q.is_empty()) {
        Some(q) => format!("{q}&{auth}"),
        None => auth,
    };
    let mut pairs: Vec<_> = query
        .split('&')
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .collect();
    pairs.sort_unstable();
    let cq = pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let req = format!(
        "{method}\n{}\n{cq}\n{hdrs}\n{names}\nUNSIGNED-PAYLOAD",
        url.path()
    );
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
        hex(&sha2_0_11::Sha256::digest(req.as_bytes()))
    );
    let sk = [date.as_str(), &key.region, "s3", "aws4_request"]
        .iter()
        .fold(format!("AWS4{}", key.secret).into_bytes(), |k, part| {
            hmac(&k, part)
        });
    let sig = hex(&hmac(&sk, &to_sign));
    url.set_query(Some(&format!("{query}&X-Amz-Signature={sig}")));
    url
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;

    const SHA: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    const SHA_1: &str = "0000000000000000000000000000000000000000000000000000000000000001";
    const SHA_2: &str = "0000000000000000000000000000000000000000000000000000000000000002";
    const CHECKSUM: &str = "n4bQgYhMfWWaL+qgxVrQFaO/TxsrC4Is0V1sFbDwCgg=";

    fn key(region: &str) -> Key {
        Key { id: "AKIAIOSFODNN7EXAMPLE".into(), secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(), region: region.into() }
    }

    type Vector = (&'static str, &'static [(&'static str, &'static str)], &'static str, &'static str);

    /// Botocore 1.44.18 signing vectors (`vectors.py` of lina#1588).
    const VECTORS: &[Vector] = &[
        ("PUT", &[("content-type", "video/mp4"), ("x-amz-checksum-sha256", CHECKSUM)], "us-east-1",
         "http://127.0.0.1:9000/files/9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20261203%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20261203T040506Z&X-Amz-Expires=3600&X-Amz-SignedHeaders=content-type%3Bhost%3Bx-amz-checksum-sha256&X-Amz-Signature=62f6dbd5388010718858be5ee877a5b5e4f67e5bbebc075e42a8f54c2458cc0b"),
        ("PUT", &[("content-type", "text/csv; charset=utf-8"), ("x-amz-checksum-sha256", CHECKSUM)], "us-east-1",
         "http://127.0.0.1:9000/files/9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20261203%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20261203T040506Z&X-Amz-Expires=3600&X-Amz-SignedHeaders=content-type%3Bhost%3Bx-amz-checksum-sha256&X-Amz-Signature=248001cfcd9a508e95bbbbfe817788909259797c27b50e3298d8d318b0a52a80"),
        ("GET", &[], "us-east-1",
         "http://127.0.0.1:9000/files/9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20261203%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20261203T040506Z&X-Amz-Expires=3600&X-Amz-SignedHeaders=host&X-Amz-Signature=46173cfaaac53fa266f8418e822ea2ebacb8cc18df5ca0806a616e12c4b098ca"),
        ("HEAD", &[("x-amz-checksum-mode", "ENABLED")], "eu-west-1",
         "https://store.example.com/files-brain/9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20261203%2Feu-west-1%2Fs3%2Faws4_request&X-Amz-Date=20261203T040506Z&X-Amz-Expires=3600&X-Amz-SignedHeaders=host%3Bx-amz-checksum-mode&X-Amz-Signature=0139d6c9a04a5813179ef913864607d721094cba6c0b804c1ee7c0928c3b0c61"),
        ("GET", &[], "us-east-1",
         "https://store.example.com/files?list-type=2&continuation-token=a%2Fb%2Bc%3D%20d&X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20261203%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20261203T040506Z&X-Amz-Expires=3600&X-Amz-SignedHeaders=host&X-Amz-Signature=a40f19ff9f4e791391c035c74101c07b13f201a1ee871866790834135ad89ff6"),
        ("DELETE", &[], "us-east-1",
         "https://store.example.com/prefix/files/odd%20key%2Bname?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20261203%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20261203T040506Z&X-Amz-Expires=3600&X-Amz-SignedHeaders=host&X-Amz-Signature=725a5ecd01a7ff4447180af978d6abe4e0e7606110ee19cd863faad30dba9d9d"),
    ];

    #[test]
    fn presign_matches_botocore() {
        let now = DateTime::parse_from_rfc3339("2026-12-03T04:05:06Z").unwrap().with_timezone(&Utc);
        for &(method, headers, region, signed) in VECTORS {
            let (unsigned, _) = signed.split_once("X-Amz-Algorithm").unwrap();
            let unsigned = Url::parse(&unsigned[..unsigned.len() - 1]).unwrap();
            assert_eq!(presign(method, unsigned, headers, &key(region), now).as_str(), signed, "{method}");
        }
    }

    #[test]
    fn a_pointer_is_exactly_its_three_lines() {
        let pointer = Pointer { sha256: SHA.parse().unwrap(), size: 9_000_000 };
        let ok = format!("lina-large-file 1\nsha256 {SHA}\nsize 9000000\n");
        assert_eq!((pointer.bytes(), Pointer::parse(&pointer.bytes())), (ok.as_bytes().to_vec(), Some(pointer)));
        for bad in [
            ok.trim_end().to_owned(), format!("{ok}\n"), ok.replace(" 1\n", " 2\n"),
            ok.replace(SHA, &SHA.to_uppercase()), ok.replace(SHA, &SHA[1..]),
            ok.replace("9000000", "+9000000"), ok.replace("9000000", "09000000"), ok.replace('\n', "\r\n"),
        ] { assert_eq!(Pointer::parse(bad.as_bytes()), None, "{bad:?}"); }
    }

    async fn spawn_store(router: axum::Router) -> Arc<LargeFiles> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/files", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        Arc::new(LargeFiles::new(Address::parse(&base).unwrap(), None, "us-east-1", "id".into(), "secret".into()))
    }

    #[tokio::test]
    async fn holds_returns_size_mismatch_when_existing_object_has_different_length() {
        use axum::{Router, extract::Path, http::HeaderMap, response::IntoResponse, routing::head};
        let (sha, other, no_sum): (Sha256, Sha256, Sha256) = (SHA.parse().unwrap(), SHA_1.parse().unwrap(), SHA_2.parse().unwrap());
        let router = Router::new().route("/files/{key}", head(move |Path(key): Path<String>| async move {
            if key != SHA && key != SHA_2 { return StatusCode::NOT_FOUND.into_response(); }
            let mut headers = HeaderMap::new();
            headers.insert("content-length", "123".parse().unwrap());
            if key == SHA { headers.insert("x-amz-checksum-sha256", CHECKSUM.parse().unwrap()); }
            (StatusCode::OK, headers).into_response()
        }));
        let lf = spawn_store(router).await;
        assert!(lf.holds(Bucket::Files, &sha, 123).await.unwrap());
        assert!(!lf.holds(Bucket::Files, &other, 123).await.unwrap());
        assert!(matches!(lf.holds(Bucket::Files, &sha, 456).await, Err(LargeFilesError::SizeMismatch)));
        assert!(matches!(lf.holds(Bucket::Files, &no_sum, 456).await, Err(LargeFilesError::SizeMismatch)));
    }

    #[tokio::test]
    async fn using_pins_hash_and_blocks_delete_if_unpinned_until_next_begin_gc() {
        use axum::{Router, extract::{Path, State}, routing::delete};
        let deleted = Arc::new(Mutex::new(Vec::<String>::new()));
        let router = Router::new()
            .route("/files/{key}", delete(|State(del): State<Arc<Mutex<Vec<String>>>>, Path(key): Path<String>| async move {
                del.lock().unwrap().push(key); StatusCode::NO_CONTENT
            }))
            .with_state(Arc::clone(&deleted));
        let lf = spawn_store(router).await;
        let (sha_a, sha_b): (Sha256, Sha256) = (SHA.parse().unwrap(), SHA_1.parse().unwrap());
        let (key_a, key_b) = (sha_a.to_string(), sha_b.to_string());

        lf.begin_gc().await;
        drop(lf.using(sha_a).await);
        assert!(!lf.delete_if_unpinned(Bucket::Files, &key_a).await.unwrap() && deleted.lock().unwrap().is_empty());

        let guard_b = lf.using(sha_b).await;
        let lf2 = Arc::clone(&lf);
        let waiter = tokio::spawn(async move { lf2.delete_if_unpinned(Bucket::Files, &key_b).await });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished() && deleted.lock().unwrap().is_empty());
        drop(guard_b);
        assert!(!waiter.await.unwrap().unwrap() && deleted.lock().unwrap().is_empty());

        lf.begin_gc().await;
        assert!(lf.delete_if_unpinned(Bucket::Files, &key_a).await.unwrap());
        assert_eq!(deleted.lock().unwrap().as_slice(), &[SHA.to_owned()]);
    }

    #[tokio::test]
    async fn using_all_pins_every_hash_under_one_lock_so_a_waiting_pass_starts_when_it_drops() {
        let lf = spawn_store(axum::Router::new()).await;
        let (a, b): (Sha256, Sha256) = (SHA.parse().unwrap(), SHA_1.parse().unwrap());
        lf.begin_gc().await;
        let guard = lf.using_all([a, b]).await;
        let pass = Arc::clone(&lf);
        let pass = tokio::spawn(async move { pass.begin_gc().await });
        tokio::task::yield_now().await;
        assert!(!pass.is_finished(), "the pass waits for the pins");
        drop(guard);
        tokio::time::timeout(Duration::from_secs(10), pass).await.expect("one drop lets the pass start").unwrap();
        assert!(lf.lock_pinned().is_empty(), "the pass clears the pins");
    }

    #[tokio::test]
    async fn using_all_keeps_each_of_its_hashes_from_a_delete_until_the_next_pass() {
        let lf = spawn_store(axum::Router::new()).await;
        let (a, b): (Sha256, Sha256) = (SHA.parse().unwrap(), SHA_1.parse().unwrap());
        lf.begin_gc().await;
        drop(lf.using_all([a, b]).await);
        for sha in [a, b] {
            assert!(!lf.delete_if_unpinned(Bucket::Files, &sha.to_string()).await.unwrap());
        }
    }

    struct Kept(LargeFiles, PathBuf);

    impl Kept {
        fn new(name: &str) -> Self {
            let home = std::env::temp_dir().join(format!("lina-large-files-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).unwrap();
            let root = home.join(FOLDER);
            Self(LargeFiles::built_in(root.clone()), root)
        }
        fn home(&self) -> &std::path::Path { self.1.parent().unwrap() }
        /// A folder that cannot be opened cannot be synced; the folders in it still take files.
        fn home_opens(&self, opens: bool) {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if opens { 0o700 } else { 0o300 };
            std::fs::set_permissions(self.home(), std::fs::Permissions::from_mode(mode)).unwrap();
        }
        fn store(&self) -> &BuiltIn { self.0.streamed().unwrap() }
        fn names(&self, folder: &str) -> Vec<String> {
            std::fs::read_dir(self.1.join(folder)).into_iter().flatten().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
        }
    }

    impl Drop for Kept {
        fn drop(&mut self) {
            self.home_opens(true);
            let _ = std::fs::remove_dir_all(self.home());
        }
    }

    fn sha_of(bytes: &[u8]) -> Sha256 { Sha256(sha2_0_11::Sha256::digest(bytes).into()) }

    type Chunk = Result<&'static [u8], ()>;

    async fn take(kept: &Kept, sha256: &Sha256, size: u64, chunks: Vec<Chunk>) -> Result<(), TakeError> {
        kept.store().take(Bucket::Files, sha256, size, &mut futures_util::stream::iter(chunks)).await
    }

    #[tokio::test]
    async fn the_built_in_store_keeps_only_the_bytes_an_upload_was_signed_for() {
        let kept = Kept::new("take");
        let (film, sha) = (&b"a film in two parts"[..], sha_of(b"a film in two parts"));
        let size = film.len() as u64;
        let nothing = |kept: &Kept| assert_eq!((kept.names("files"), kept.names("partial")), (Vec::<String>::new(), vec![]));
        assert!(!kept.0.holds(Bucket::Files, &sha, size).await.unwrap());

        for other in [vec![Ok(&b"a film in two parts"[..18]), Ok(&b"!"[..])], vec![Ok(&film[..10])], vec![Ok(film), Ok(&b"!"[..])]] {
            assert!(matches!(take(&kept, &sha, size, other).await, Err(TakeError::Differs)));
            nothing(&kept);
        }
        assert!(matches!(take(&kept, &sha, size, vec![Ok(&film[..10]), Err(())]).await, Err(TakeError::Interrupted)));
        nothing(&kept);
        assert!(!kept.0.holds(Bucket::Files, &sha, size).await.unwrap());

        take(&kept, &sha, size, vec![Ok(&film[..10]), Ok(&film[10..])]).await.unwrap();
        assert_eq!((kept.names("files"), kept.names("partial")), (vec![sha.to_string()], vec![]));
        assert!(kept.0.holds(Bucket::Files, &sha, size).await.unwrap());
        assert!(!kept.0.holds(Bucket::Brain, &sha, size).await.unwrap());
        assert!(matches!(kept.0.holds(Bucket::Files, &sha, size + 1).await, Err(LargeFilesError::SizeMismatch)));
        let listed = kept.0.list(Bucket::Files).await.unwrap();
        assert_eq!(listed.iter().map(|o| (o.key.as_str(), o.size)).collect::<Vec<_>>(), [(sha.to_string().as_str(), size)]);
        assert!(listed[0].modified > 0 && kept.0.list(Bucket::Brain).await.unwrap().is_empty());
        let (_, held) = kept.store().open(Bucket::Files, &sha).await.unwrap().unwrap();
        assert!(held == size && kept.store().open(Bucket::Brain, &sha).await.unwrap().is_none());

        kept.0.delete(Bucket::Files, &sha.to_string()).await.unwrap();
        kept.0.delete(Bucket::Files, &sha.to_string()).await.unwrap();
        assert!(!kept.0.holds(Bucket::Files, &sha, size).await.unwrap());
    }

    #[tokio::test]
    async fn a_start_removes_the_unfinished_uploads_a_stopped_core_left() {
        let mut kept = Kept::new("partial");
        kept.0.clear_unfinished().await.unwrap();
        std::fs::create_dir_all(kept.1.join("partial")).unwrap();
        std::fs::write(kept.1.join("partial/left"), b"half a film").unwrap();
        let (film, sha) = (&b"a whole film"[..], sha_of(b"a whole film"));
        take(&kept, &sha, 12, vec![Ok(film)]).await.unwrap();
        kept.0.clear_unfinished().await.unwrap();
        assert_eq!((kept.names("files"), kept.names("partial")), (vec![sha.to_string()], vec![]));
    }

    #[tokio::test]
    async fn an_object_is_answered_for_and_held_only_once_its_name_is_on_disk() {
        let kept = Kept::new("unsynced");
        let (film, sha) = (&b"a film to keep"[..], sha_of(b"a film to keep"));
        let size = film.len() as u64;
        let refused = async || matches!(take(&kept, &sha, size, vec![Ok(film)]).await, Err(TakeError::Folder(_)));
        let held = async || kept.0.holds(Bucket::Files, &sha, size).await;
        let left = || (kept.names("files"), kept.names("partial"));

        kept.home_opens(false);
        assert!(refused().await, "the store's folders are new and the home that names them is not synced");
        assert_eq!(left(), (vec![sha.to_string()], vec![]), "the bytes have their name");
        assert!(matches!(held().await, Err(LargeFilesError::Folder(_))), "and no reference may be recorded to it");

        kept.home_opens(true);
        assert!(held().await.unwrap(), "a name left by an upload that was not answered is held once it is on disk");
        take(&kept, &sha, size, vec![Ok(film)]).await.unwrap();

        kept.home_opens(false);
        assert!(refused().await, "the same bytes again are not answered for either");
        assert!(held().await.is_err());
        kept.home_opens(true);
        assert!(held().await.unwrap(), "the object the first upload was answered for stays");
        assert_eq!(left(), (vec![sha.to_string()], vec![]));
    }

    fn query(address: &str) -> &str { address.split_once('?').unwrap().1 }

    #[test]
    fn a_signed_path_admits_only_the_request_it_was_signed_for() {
        let (kept, other) = (Kept::new("sign"), Kept::new("sign-other"));
        let (store, now) = (kept.store(), now());
        let (sha, sha_1): (Sha256, Sha256) = (SHA.parse().unwrap(), SHA_1.parse().unwrap());
        let film = || Transfer::Get { media_type: "video/mp4".into() };
        let get = store.address(Bucket::Files, &sha, &film(), now);
        let put = store.address(Bucket::Files, &sha, &Transfer::Put { size: 9_000_000 }, now);
        assert!(get.starts_with(&format!("/api/lina/large-files/files/{SHA}?expires=")), "{get}");
        assert_eq!(store.admits("GET", Bucket::Files, &sha, query(&get)), Ok(film()));
        assert_eq!(store.admits("PUT", Bucket::Files, &sha, query(&put)), Ok(Transfer::Put { size: 9_000_000 }));

        let life = ADDRESS_LIFE.as_secs().cast_signed();
        let later = get.replace(&(now.timestamp() + life).to_string(), &(now.timestamp() + life + 1).to_string());
        let longer = put.replace("size=9000000", "size=9000001");
        assert!(later != get && longer != put);
        for (method, bucket, hash, query, why) in [
            ("PUT", Bucket::Files, &sha, query(&get), "a read used to write"),
            ("GET", Bucket::Files, &sha, query(&put), "a write used to read"),
            ("HEAD", Bucket::Files, &sha, query(&get), "another method"),
            ("GET", Bucket::Brain, &sha, query(&get), "another bucket"),
            ("GET", Bucket::Files, &sha_1, query(&get), "another hash"),
            ("GET", Bucket::Files, &sha, query(&later), "a longer life"),
            ("PUT", Bucket::Files, &sha, query(&longer), "another size"),
            ("GET", Bucket::Files, &sha, &query(&get).replace("mp4", "webm"), "another type"),
            ("GET", Bucket::Files, &sha, query(&get).rsplit_once("&signature=").unwrap().0, "no signature"),
            ("GET", Bucket::Files, &sha, "", "no query"),
        ] {
            assert_eq!(store.admits(method, bucket, hash, query), Err(Denied::Signature), "{why}");
        }
        assert_eq!(other.store().admits("GET", Bucket::Files, &sha, query(&get)), Err(Denied::Signature), "another core's key");

        let (hour_ago, long_ago) = (now - ADDRESS_LIFE, now - ADDRESS_LIFE * 2);
        for signed_at in [hour_ago, long_ago] {
            let old = store.address(Bucket::Files, &sha, &film(), signed_at);
            assert_eq!(store.admits("GET", Bucket::Files, &sha, query(&old)), Err(Denied::Expired));
            assert_eq!(store.admits("PUT", Bucket::Files, &sha, query(&old)), Err(Denied::Signature));
        }
    }

    #[test]
    fn a_transfer_goes_to_the_core_only_for_a_path_of_its_built_in_store() {
        let path = format!("/api/lina/large-files/files/{SHA}?expires=1&size=2&signature=3");
        for core in ["http://core.example:8600/api/lina", "http://core.example:8600/api/lina/"] {
            assert_eq!(transfer_address(core, &path).unwrap().as_str(), format!("http://core.example:8600{path}"));
        }
        assert_eq!(transfer_address("https://lina.example/home/api/lina", &path).unwrap().as_str(), format!("https://lina.example/home{path}"));
        let external = format!("https://store.example.com/files/{SHA}?X-Amz-Signature=0");
        assert_eq!(transfer_address("http://core.example:8600/api/lina", &external).unwrap().as_str(), external);
        for elsewhere in [format!("//store.example.com{path}"), "/api/lina/agents".into(), "/files/x".into(), format!("large-files/files/{SHA}"), String::new()] {
            assert!(transfer_address("http://core.example:8600/api/lina", &elsewhere).is_err(), "{elsewhere}");
        }
    }
}
