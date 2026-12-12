use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{AUTHORIZATION, CONTENT_LENGTH};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;

pub const KEY_ID: &str = "synthetic-key-id";
pub const SECRET: &str = "synthetic-secret";
pub const DAY: i64 = 24 * 3600;

pub type Objects = BTreeMap<(String, String), (Vec<u8>, DateTime<Utc>)>;

pub struct Fake {
    pub base: String,
    pub objects: Arc<Mutex<Objects>>,
}

impl Fake {
    pub async fn start() -> Self {
        let objects = Arc::<Mutex<Objects>>::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new()
            .fallback(s3)
            .layer(DefaultBodyLimit::disable())
            .with_state(Arc::clone(&objects));
        tokio::spawn(async move { axum::serve(listener, router).await });
        Self { base, objects }
    }
    pub fn address(&self) -> String {
        format!("{}/files", self.base)
    }
    pub fn keys(&self, bucket: &str) -> Vec<String> {
        self.objects
            .lock()
            .unwrap()
            .keys()
            .filter(|(at, _)| at == bucket)
            .map(|(_, k)| k.clone())
            .collect()
    }
    pub fn put_at(&self, bucket: &str, key: &str, bytes: &[u8], ts: i64) {
        let at = DateTime::from_timestamp(ts, 0).unwrap();
        self.objects
            .lock()
            .unwrap()
            .insert((bucket.into(), key.into()), (bytes.to_vec(), at));
    }
    pub fn put(&self, bucket: &str, key: &str, bytes: &[u8]) {
        self.put_at(bucket, key, bytes, unix_now());
    }
    pub fn put_ago(&self, bucket: &str, bytes: &[u8], days: i64) -> String {
        let key = hex(&Sha256::digest(bytes));
        self.put_at(bucket, &key, bytes, unix_now() - days * DAY);
        key
    }
}

pub fn base64_sha256(bytes: &[u8]) -> String {
    STANDARD.encode(Sha256::digest(bytes))
}
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .cast_signed()
}

async fn s3(
    State(objects): State<Arc<Mutex<Objects>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let query: HashMap<String, String> = uri
        .query()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();
    if [AUTHORIZATION.as_str(), "x-lina-token"]
        .iter()
        .any(|name| headers.contains_key(*name))
    {
        return StatusCode::IM_A_TEAPOT.into_response();
    }
    let path = uri.path().trim_start_matches('/');
    let (bucket, key) = match path.split_once('/') {
        Some((b, k)) => (b.to_owned(), Some(k.to_owned())),
        None => (path.to_owned(), None),
    };
    let mut objects = objects.lock().unwrap();
    let Some(key) = key else {
        return match (method, query.get("list-type").map(String::as_str)) {
            (Method::GET, Some("2")) => list(&objects, &bucket, &query).into_response(),
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        };
    };
    let id = (bucket, key);
    match method {
        Method::PUT => {
            if !headers.contains_key(CONTENT_LENGTH) {
                return StatusCode::LENGTH_REQUIRED.into_response();
            }
            let sent = headers
                .get("x-amz-checksum-sha256")
                .and_then(|v| v.to_str().ok());
            let signed = query
                .get("X-Amz-SignedHeaders")
                .is_some_and(|n| n.split(';').any(|x| x == "x-amz-checksum-sha256"));
            if !signed || sent != Some(base64_sha256(&body).as_str()) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            objects.insert(
                id,
                (body.to_vec(), DateTime::<Utc>::from(SystemTime::now())),
            );
            StatusCode::OK.into_response()
        }
        Method::HEAD => match objects.get(&id) {
            None => StatusCode::NOT_FOUND.into_response(),
            Some((bytes, _)) => {
                let mut answer = HeaderMap::new();
                answer.insert(CONTENT_LENGTH, bytes.len().into());
                if headers
                    .get("x-amz-checksum-mode")
                    .is_some_and(|m| m == "ENABLED")
                {
                    answer.insert(
                        "x-amz-checksum-sha256",
                        base64_sha256(bytes).parse().unwrap(),
                    );
                }
                (StatusCode::OK, answer).into_response()
            }
        },
        Method::GET => objects.get(&id).map_or_else(
            || StatusCode::NOT_FOUND.into_response(),
            |(b, _)| b.clone().into_response(),
        ),
        Method::DELETE => {
            objects.remove(&id);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn list(objects: &Objects, bucket: &str, query: &HashMap<String, String>) -> String {
    let token = query.get("continuation-token");
    let after = token.map(|t| t.strip_prefix("after/").unwrap());
    let found: Vec<_> = objects
        .iter()
        .filter(|((at, k), _)| at == bucket && after.is_none_or(|a| k.as_str() > a))
        .collect();
    let page = &found[..found.len().min(2)];
    let truncated = found.len() > page.len();
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{bucket}</Name><Prefix></Prefix><KeyCount>{}</KeyCount><MaxKeys>2</MaxKeys><IsTruncated>{truncated}</IsTruncated>",
        page.len()
    );
    if let Some(t) = token {
        xml.push_str(&format!("<ContinuationToken>{t}</ContinuationToken>"));
    }
    if truncated {
        xml.push_str(&format!(
            "<NextContinuationToken>after/{}</NextContinuationToken>",
            page.last().unwrap().0.1
        ));
    }
    for ((_, key), (bytes, put)) in page {
        xml.push_str(&format!("<Contents><Key>{key}</Key><LastModified>{}</LastModified><ETag>&quot;e&quot;</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>", put.format("%Y-%m-%dT%H:%M:%S%.3fZ"), bytes.len()));
    }
    xml.push_str("</ListBucketResult>");
    xml
}
