use std::collections::HashSet;
use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use reqwest::header::{AUTHORIZATION, HeaderValue, RETRY_AFTER};
use reqwest::{Client, Response, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Completion, Embed, EmbedFor, MAX_TEXT, Message, ModelError, Purpose, Request, WIDTH, stream,
};
use crate::store::{Store, StoreError, Transaction};
use crate::talk::failure::Cause;

const RECORD: &str = "INSERT INTO public.model_calls
        (agent_id, purpose, turn_id, model, usage, started_at, duration_ms, first_token_ms, failed, texts)
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)";

pub(super) const MAX_ERROR_BYTES: usize = 16 * 1024;
const MAX_DETAIL_CHARS: usize = 512;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// A search waits on its query's vector inside a tool call, so a call that hangs must fail well within the tool limit.
const EMBED_TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_TEXT: &str = "ping";
/// The bare model id; the name keys every stored vector.
const EMBEDDING_MODEL: &str = "qwen3-embedding-8b";
const ENGINE_MAX_OUTPUT: u64 = 16_384;

pub(crate) const TOO_LONG: [&str; 5] = [
    "context length",
    "context window",
    "maximum context",
    "prompt is too long",
    "too many tokens",
];

/// Magpie's OpenAI-compatible chat completions client, streamed.
pub struct Magpie {
    http: Client,
    endpoint: Url,
    key: String,
    authorization: HeaderValue,
    embedding_model: String,
    embed_stopped: Arc<AtomicBool>,
    /// Models that refused image parts in this process; later requests carry only text summaries.
    refused: Mutex<HashSet<String>>,
    store: Option<Store>,
}

struct Sent {
    response: Response,
    started: SystemTime,
    began: Instant,
}

pub(crate) struct Course {
    pub(crate) started: SystemTime,
    pub(crate) duration: Duration,
    pub(crate) first_token: Option<Duration>,
    pub(crate) usage: Option<Value>,
    pub(crate) failed: bool,
    /// How many texts an embedding request sent; a chat call sends none.
    pub(crate) texts: Option<i32>,
}

fn millis(duration: Duration) -> i32 {
    i32::try_from(duration.as_millis()).unwrap_or(i32::MAX)
}

fn final_err(cause: Cause, message: impl Into<String>) -> ModelError {
    ModelError::Final {
        cause,
        message: message.into(),
    }
}

async fn http_error(response: &mut Response, key: &str) -> (u16, Value, String) {
    let status = response.status().as_u16();
    let body = if (400..600).contains(&status) {
        tokio::time::timeout(Duration::from_secs(1), error_body(response))
            .await
            .ok()
            .flatten()
    } else {
        None
    }
    .unwrap_or(Value::Null);
    let message = failure(
        &format!("magpie returned HTTP {status}"),
        error_message(&body),
        key,
    );
    (status, body, message)
}

impl Magpie {
    pub fn new(base_url: &str, api_key: &str) -> Result<Self, ModelError> {
        Self::build(base_url, api_key).map_err(|msg| final_err(Cause::Unreachable, msg))
    }

    fn build(base_url: &str, api_key: &str) -> Result<Self, String> {
        // An empty key would make every redaction match everywhere.
        if api_key.is_empty() {
            return Err("the magpie API key is empty".into());
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|_| "the magpie API key is not a valid header value")?;
        authorization.set_sensitive(true);
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            // Patience between bytes, not for the whole answer: a long turn may stream for a long time.
            .read_timeout(Duration::from_secs(1800))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .map_err(|error| {
                failure("cannot build the HTTP client", &error.to_string(), api_key)
            })?;
        Ok(Self {
            http,
            endpoint: endpoint(base_url)?,
            key: api_key.to_owned(),
            authorization,
            embedding_model: EMBEDDING_MODEL.to_owned(),
            embed_stopped: Arc::new(AtomicBool::new(false)),
            refused: Mutex::default(),
            store: None,
        })
    }

    pub fn engine_model(
        &self,
        model: &str,
        context_window: u64,
        reasoning: bool,
    ) -> crate::wire::frame::Model {
        crate::wire::frame::Model {
            id: model.to_owned(),
            api: "openai-completions".to_owned(),
            base_url: self.below("").to_string(),
            api_key: Some(self.key.clone()),
            context_window,
            max_output: ENGINE_MAX_OUTPUT,
            reasoning,
            images: !self.refused().contains(model),
        }
    }

    pub(crate) fn refuse(&self, model: &str) {
        self.refused().insert(model.to_owned());
    }

    pub fn with_embedding_model(mut self, model: String) -> Self {
        self.embedding_model = model;
        self
    }

    pub fn recording(mut self, store: Store) -> Self {
        self.store = Some(store);
        self
    }

    pub fn embedding(&self) -> Embedding {
        Embedding {
            http: self.http.clone(),
            endpoint: self.below("/embeddings"),
            key: self.key.clone(),
            authorization: self.authorization.clone(),
            model: self.embedding_model.clone(),
            stopped: Arc::clone(&self.embed_stopped),
            store: self.store.clone(),
        }
    }

    /// Probes the embedding model at startup; stops the refiner only on unknown model or narrow vectors. The request
    /// leaves its row in `store`, a failed one or one with no answer in time too.
    pub async fn probe_embedding(&self, store: &Store) {
        let embedding = self.embedding();
        let texts = [PROBE_TEXT.to_owned()];
        let (started, began) = (SystemTime::now(), Instant::now());
        let answer = tokio::time::timeout(READ_TIMEOUT, embedding.fetch(&texts)).await;
        let (usage, failed) = match &answer {
            Ok((answered, usage)) => (usage.clone(), answered.is_err()),
            Err(_) => (None, true),
        };
        let course = Course {
            started,
            duration: began.elapsed(),
            first_token: None,
            usage,
            failed,
            texts: Some(1),
        };
        write(store, Purpose::Probe, &self.embedding_model, &course).await;
        match answer.map(|(answered, _)| answered) {
            Ok(Ok(vectors)) => {
                if let Some(width) = vectors.iter().map(Vec::len).find(|width| *width < WIDTH) {
                    embedding.stop();
                    eprintln!(
                        "lina-core: the embedding model {} answered a vector of {width} values, narrower than the {WIDTH} the store keeps; embedding is off. Set LINA_EMBEDDING_MODEL to a model that answers {WIDTH} or more. The name keys every stored vector",
                        self.embedding_model
                    );
                }
            }
            Ok(Err(error)) if crate::memory::refine::embed::unknown_model(&error) => {
                crate::memory::refine::embed::report_unknown(&embedding, error)
            }
            Ok(Err(error)) => eprintln!(
                "lina-core: the embedding model {} was not checked at start: {}",
                self.embedding_model,
                error.into_message()
            ),
            Err(_) => eprintln!(
                "lina-core: the embedding model {} was not checked at start: no answer within {} s",
                self.embedding_model,
                READ_TIMEOUT.as_secs()
            ),
        }
    }

    fn below(&self, path: &str) -> Url {
        let mut url = self.endpoint.clone();
        let base = url.path().trim_end_matches("/chat/completions").to_owned();
        url.set_path(&format!("{base}{path}"));
        url
    }

    async fn post(&self, request: &Request<'_>) -> Result<Sent, ModelError> {
        let (started, began) = (SystemTime::now(), Instant::now());
        match self.open(request).await {
            Ok(response) => Ok(Sent {
                response,
                started,
                began,
            }),
            Err(error) => {
                self.record(
                    request,
                    Course {
                        started,
                        duration: began.elapsed(),
                        first_token: None,
                        usage: None,
                        failed: true,
                        texts: None,
                    },
                )
                .await;
                Err(error)
            }
        }
    }

    async fn record(&self, request: &Request<'_>, course: Course) {
        if let Some(store) = &self.store {
            write(store, request.purpose, request.model, &course).await;
        }
    }

    fn refused(&self) -> MutexGuard<'_, HashSet<String>> {
        self.refused.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn open(&self, request: &Request<'_>) -> Result<Response, ModelError> {
        let session = session_header(request.conversation)?;
        let messages: Vec<Value> =
            std::iter::once(json!({"role": "system", "content": request.system}))
                .chain(request.messages.iter().map(message))
                .collect();
        let body = json!({
            "model": request.model,
            "reasoning_effort": request.effort,
            "stream": true,
            "stream_options": {"include_usage": true},
            "messages": messages,
        });
        let mut response = self
            .http
            .post(self.endpoint.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .header("session-id", session)
            .json(&body)
            .send()
            .await
            .map_err(|error| ModelError::Retry {
                after: None,
                cause: Cause::Unreachable,
                message: transport(&error, &self.key),
            })?;
        if response.status().is_success() {
            return Ok(response);
        }
        let after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok()?.parse().ok())
            .map(Duration::from_secs);
        let (status, body, message) = http_error(&mut response, &self.key).await;
        Err(match status {
            // The header is the provider's: a wait past the clock's range names no time.
            429 => ModelError::Retry {
                after,
                cause: Cause::Limit {
                    resets: after.and_then(|a| SystemTime::now().checked_add(a)),
                },
                message,
            },
            408 | 500..=599 => ModelError::Retry {
                after,
                cause: Cause::Unreachable,
                message,
            },
            _ if too_long(status, &body) => ModelError::TooLong { message },
            400..=499 => final_err(Cause::Refused, message),
            _ => final_err(Cause::Unreachable, message),
        })
    }

    /// One GET below the base URL, as JSON, within READ_TIMEOUT.
    pub async fn read(&self, route: &str) -> Result<Value, ModelError> {
        let (path, query) = route
            .split_once('?')
            .map_or((route, None), |(p, q)| (p, Some(q)));
        let mut url = self.below(path);
        url.set_query(query);
        let fail = |what: &str| final_err(Cause::Unreachable, format!("magpie GET {path}: {what}"));
        let response = self
            .http
            .get(url)
            .header(AUTHORIZATION, self.authorization.clone())
            .timeout(READ_TIMEOUT)
            .send()
            .await
            .map_err(|_| fail("not reachable"))?;
        if !response.status().is_success() {
            return Err(fail(&format!("HTTP {}", response.status().as_u16())));
        }
        response.json().await.map_err(|_| fail("answered no JSON"))
    }

    pub async fn complete(&self, request: Request<'_>) -> Result<Completion, ModelError> {
        let sent = self.post(&request).await?;
        let label = format!(
            "{} {} {}",
            request.conversation, request.model, request.effort
        );
        let mut first = None;
        let result = stream::read(sent.response, &self.key, &label, &mut first).await;
        let course = Course {
            started: sent.started,
            duration: sent.began.elapsed(),
            first_token: first.map(|at| at.duration_since(sent.began)),
            usage: result.as_ref().ok().and_then(|done| done.usage.clone()),
            failed: result.is_err(),
            texts: None,
        };
        self.record(&request, course).await;
        result
    }
}

/// Writes the row of one call this client made, in the agent's scope or, for a call of no agent, the shared one.
async fn write(store: &Store, purpose: Purpose<'_>, model: &str, course: &Course) {
    let written = match purpose.agent() {
        Some(agent) => {
            store
                .scoped(agent, async |tx| record(tx, purpose, model, course).await)
                .await
        }
        None => {
            store
                .shared(async |tx| record(tx, purpose, model, course).await)
                .await
        }
    };
    if let Err(error) = written {
        eprintln!("lina-core: a model call's row is not written: {error}");
    }
}

/// Writes the row of one model call of `model`, whoever made it: this client, or the engine for a turn.
pub(crate) async fn record(
    transaction: &Transaction<'_>,
    purpose: Purpose<'_>,
    model: &str,
    course: &Course,
) -> Result<(), StoreError> {
    transaction
        .execute(
            RECORD,
            &[
                &purpose.agent().map(|agent| agent.as_str()),
                &purpose.name(),
                &purpose.turn(),
                &model,
                &course.usage,
                &course.started,
                &millis(course.duration),
                &course.first_token.map(millis),
                &course.failed,
                &course.texts,
            ],
        )
        .await?;
    Ok(())
}

#[derive(Clone)]
pub struct Embedding {
    http: Client,
    endpoint: Url,
    key: String,
    authorization: HeaderValue,
    model: String,
    stopped: Arc<AtomicBool>,
    /// Where each request's row goes; none for a client that records nothing.
    store: Option<Store>,
}

impl Embedding {
    pub(crate) fn asking(&self) -> bool {
        !self.stopped.load(Ordering::Relaxed)
    }
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }

    /// Sends one request and writes its row.
    async fn sent(
        &self,
        texts: &[String],
        purpose: &EmbedFor,
    ) -> Result<Vec<Vec<f32>>, ModelError> {
        let (started, began) = (SystemTime::now(), Instant::now());
        let (answered, usage) = self.fetch(texts).await;
        let vectors = answered.and_then(|vectors| {
            vectors
                .into_iter()
                .map(|v| {
                    matryoshka(v).ok_or_else(|| {
                        final_err(
                            Cause::Unreachable,
                            format!("magpie answered a vector narrower than {WIDTH}"),
                        )
                    })
                })
                .collect()
        });
        if let Some(store) = &self.store {
            let course = Course {
                started,
                duration: began.elapsed(),
                first_token: None,
                usage,
                failed: vectors.is_err(),
                texts: Some(i32::try_from(texts.len()).unwrap_or(i32::MAX)),
            };
            write(store, purpose.purpose(), &self.model, &course).await;
        }
        vectors
    }

    /// The vectors, or why there are none, and the `usage` object the reply carried.
    async fn fetch(&self, texts: &[String]) -> (Result<Vec<Vec<f32>>, ModelError>, Option<Value>) {
        let mut usage = None;
        let vectors = self.ask(texts, &mut usage).await;
        (vectors, usage)
    }

    async fn ask(
        &self,
        texts: &[String],
        usage: &mut Option<Value>,
    ) -> Result<Vec<Vec<f32>>, ModelError> {
        let fail = |msg| final_err(Cause::Unreachable, msg);
        let input: Vec<&str> = texts
            .iter()
            .map(|text| {
                text.char_indices()
                    .nth(MAX_TEXT)
                    .map_or(text.as_str(), |(at, _)| &text[..at])
            })
            .collect();
        let mut response = self
            .http
            .post(self.endpoint.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .timeout(EMBED_TIMEOUT)
            .json(&json!({"model": self.model, "input": input, "encoding_format": "float", "dimensions": WIDTH}))
            .send()
            .await
            .map_err(|error| fail(transport(&error, &self.key)))?;
        if !response.status().is_success() {
            let (status, body, message) = http_error(&mut response, &self.key).await;
            if too_long(status, &body) {
                return Err(ModelError::TooLong { message });
            }
            // A 404 is the model; limits or unreachable gateways stay retryable on later passes.
            return Err(final_err(
                if status == 404 {
                    Cause::Refused
                } else {
                    Cause::Unreachable
                },
                message,
            ));
        }
        let mut answer: Embedded = response
            .json()
            .await
            .map_err(|error| fail(transport(&error, &self.key)))?;
        *usage = answer.usage.filter(Value::is_object);
        answer.data.sort_by_key(|vector| vector.index);
        if answer.data.len() != texts.len() {
            return Err(fail(format!(
                "magpie answered {} vectors for {} texts",
                answer.data.len(),
                texts.len()
            )));
        }
        Ok(answer
            .data
            .into_iter()
            .map(|vector| vector.embedding)
            .collect())
    }
}

#[derive(Deserialize)]
struct Embedded {
    data: Vec<Vector>,
    usage: Option<Value>,
}

#[derive(Deserialize)]
struct Vector {
    index: usize,
    embedding: Vec<f32>,
}

impl Embed for Embedding {
    async fn embed(
        &self,
        texts: &[String],
        purpose: EmbedFor,
    ) -> Result<Vec<Vec<f32>>, ModelError> {
        // On a task of its own: a search its tool limit ends drops this future, and the request it already sent
        // still answers and leaves its row.
        let (embedding, texts) = (self.clone(), texts.to_vec());
        tokio::spawn(async move { embedding.sent(&texts, &purpose).await })
            .await
            .unwrap_or_else(|error| Err(final_err(Cause::Unreachable, error.to_string())))
    }

    fn model(&self) -> &str {
        &self.model
    }
}

/// The first WIDTH values, L2-normalised again; None for a narrower vector, which is never padded.
fn matryoshka(mut vector: Vec<f32>) -> Option<Vec<f32>> {
    if vector.len() < WIDTH {
        return None;
    }
    vector.truncate(WIDTH);
    // A zero vector stays zero rather than turning into NaN.
    let norm = vector
        .iter()
        .map(|v| v * v)
        .sum::<f32>()
        .sqrt()
        .max(f32::MIN_POSITIVE);
    vector.iter_mut().for_each(|v| *v /= norm);
    Some(vector)
}

fn message(message: &Message) -> Value {
    match message {
        Message::User { content, .. } => json!({"role": "user", "content": content}),
        Message::Assistant { content, .. } => json!({"role": "assistant", "content": content}),
        Message::Tool { call, content, .. } => {
            json!({"role": "tool", "tool_call_id": call, "content": content})
        }
    }
}

fn endpoint(base_url: &str) -> Result<Url, String> {
    // The URL itself stays out of the message: it may carry credentials.
    let invalid = || String::from("invalid model endpoint");
    let mut url = Url::parse(base_url).map_err(|_| invalid())?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    let loopback = match url.host() {
        Some(url::Host::Ipv4(addr)) => addr.is_loopback(),
        Some(url::Host::Ipv6(addr)) => addr.is_loopback(),
        _ => false,
    };
    match url.scheme() {
        "http" if loopback => {}
        "https" => {}
        _ => return Err(invalid()),
    }
    let path = url.path().trim_end_matches('/');
    let path = if path.ends_with("/chat/completions") {
        path.to_owned()
    } else {
        format!("{path}/chat/completions")
    };
    url.set_path(&path);
    Ok(url)
}

async fn error_body(response: &mut Response) -> Option<Value> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_ERROR_BYTES - body.len() {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

fn too_long(status: u16, body: &Value) -> bool {
    let error = body.get("error").filter(|v| v.is_object()).unwrap_or(body);
    let message = error_message(body).to_lowercase();
    matches!(status, 400 | 413)
        && (error["code"] == "context_length_exceeded"
            || TOO_LONG.iter().any(|w| message.contains(w)))
}

pub(super) fn error_message(body: &Value) -> &str {
    body.get("error").filter(|v| v.is_object()).unwrap_or(body)["message"]
        .as_str()
        .unwrap_or_default()
}

pub(super) fn transport(error: &reqwest::Error, key: &str) -> String {
    // reqwest's own text only names the URL; the cause at the bottom says what happened.
    let mut cause: &dyn Error = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    failure("model request failed", &cause.to_string(), key)
}

/// Provider text is untrusted: strip control characters, redact the key and cap it (lina#917).
pub(super) fn failure(context: &str, detail: &str, key: &str) -> String {
    let clean: String = detail.chars().filter(|ch| !ch.is_control()).collect();
    let clean = clean.replace(key, "[REDACTED]");
    let clean = clean.trim();
    if clean.is_empty() {
        context.to_owned()
    } else {
        format!(
            "{context}: {}",
            clean.chars().take(MAX_DETAIL_CHARS).collect::<String>()
        )
    }
}

fn session_header(conversation: &str) -> Result<HeaderValue, ModelError> {
    let invalid = || {
        final_err(
            Cause::Refused,
            "the conversation id is not a valid header value",
        )
    };
    if conversation.bytes().any(|byte| byte < 0x20 || byte == 0x7f) {
        return Err(invalid());
    }
    if conversation.is_ascii() {
        return HeaderValue::from_str(conversation).map_err(|_| invalid());
    }
    let mut encoded = String::with_capacity(conversation.len());
    for byte in conversation.bytes() {
        if byte == b'%' || byte >= 0x80 {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        } else {
            encoded.push(byte as char);
        }
    }
    HeaderValue::from_str(&encoded).map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_header_encodes_non_ascii_slugs_and_keeps_ascii() {
        for (input, expected) in [
            ("alice:person:owner", "alice:person:owner"),
            (
                "alice:person:홍길동",
                "alice:person:%ED%99%8D%EA%B8%B8%EB%8F%99",
            ),
            ("나비", "%EB%82%98%EB%B9%84"),
        ] {
            assert_eq!(session_header(input).unwrap().to_str().unwrap(), expected);
        }
        assert_ne!(
            session_header("alice:person:홍길동").unwrap(),
            session_header("나비").unwrap()
        );
        assert!(matches!(
            session_header("bad\r\nid"),
            Err(ModelError::Final {
                cause: Cause::Refused,
                ..
            })
        ));
    }
}
