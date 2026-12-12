//! Local HTTP mock for Magpie chat completions, `/models`, and `/embeddings`.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
    mpsc::Receiver,
};
use std::time::Duration;

use serde_json::{Value, json};

pub enum Reply {
    Status(u16, String),
    Stream(Vec<String>, Option<Value>),
    Busy(u64),
    Limited(u64),
    Broken(Vec<String>),
    Cut,
    Hold(Vec<String>),
    Gated(Vec<String>, Receiver<()>),
    Slow(Vec<String>, Duration),
    Calls(Vec<(String, String, Value)>),
    Asked(Vec<(String, String, Value)>, Value),
    Said(Vec<String>, Vec<(String, String, String)>),
    GatedCalls(Vec<(String, String, Value)>, Receiver<()>),
    BrokenCalls(Vec<(String, String, Value)>),
    Headed(u16, Vec<(String, String)>, String),
    Mixed(Vec<Part>, Option<Value>),
    Raw(String),
}

pub enum Part {
    Text(String),
    Call(String, String, Value),
}

pub fn started(path: &str) -> Reply {
    let p = path.split('?').next().unwrap_or(path);
    let raw = if p.ends_with("/responses") {
        let ev = json!({"type": "response.created", "response": {"id": "resp_cut", "status": "in_progress"}});
        format!("data: {ev}\n\n")
    } else if p.ends_with("/v1/messages") {
        let ev = json!({"type": "message_start", "message": {"id": "msg_cut", "usage": {"input_tokens": 1, "output_tokens": 0}}});
        format!("event: message_start\ndata: {ev}\n\n")
    } else {
        let ev =
            json!({"choices": [{"index": 0, "delta": {"content": "x"}, "finish_reason": null}]});
        format!("data: {ev}\n\n")
    };
    Reply::Raw(raw)
}

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

type Listed = (String, Vec<String>);
pub enum Embed {
    Vector(Vec<f32>),
    TooLong,
    Fail,
    Unknown,
}
type Embedder = Box<dyn Fn(&str) -> Embed + Send>;

#[derive(Clone, Default)]
struct Shared {
    catalog: Arc<Mutex<Option<Vec<Listed>>>>,
    embedder: Arc<Mutex<Option<Embedder>>>,
    /// The `usage` object every vector reply carries; none when unset.
    embedding_usage: Arc<Mutex<Option<Value>>>,
    embedding_requests: Arc<Mutex<Vec<Request>>>,
    requests: Arc<Mutex<Vec<Request>>>,
    written: Arc<AtomicUsize>,
    held: Arc<Mutex<Vec<TcpStream>>>,
}

pub struct Magpie {
    address: SocketAddr,
    shared: Shared,
}

impl Magpie {
    pub fn start(replies: Vec<Reply>) -> Self {
        let script = Arc::new(Mutex::new(VecDeque::from(replies)));
        let q = Arc::clone(&script);
        Self::listen(Some(script), false, move |_| {
            q.lock().unwrap().pop_front().unwrap_or_else(none_left)
        })
    }

    pub fn answering(answer: impl FnMut(&Request) -> Reply + Send + 'static) -> Self {
        let answer = Mutex::new(answer);
        Self::listen(None, false, move |req| answer.lock().unwrap()(req))
    }

    pub fn keyed(key: fn(&Request) -> &'static str, replies: Vec<(&'static str, Reply)>) -> Self {
        let replies = Mutex::new(replies);
        Self::listen(None, true, move |req| {
            let mut g = replies.lock().unwrap();
            let k = key(req);
            let pos = g.iter().position(|(of, _)| *of == k);
            pos.map(|i| g.remove(i).1).unwrap_or_else(none_left)
        })
    }

    fn listen(
        later: Option<Arc<Mutex<VecDeque<Reply>>>>,
        concurrent: bool,
        respond: impl Fn(&Request) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let shared = Shared::default();
        let (state, respond) = (shared.clone(), Arc::new(respond));
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let (s, l, r) = (state.clone(), later.clone(), Arc::clone(&respond));
                let run = move || handle_conn(socket, &s, l.as_deref(), &*r);
                if concurrent {
                    std::thread::spawn(run);
                } else {
                    run();
                }
            }
        });
        Self { address, shared }
    }

    pub fn models<S: AsRef<str>>(&self, ids: impl IntoIterator<Item = S>) {
        let f = |id: S| (id.as_ref().to_owned(), Vec::new());
        *self.shared.catalog.lock().unwrap() = Some(ids.into_iter().map(f).collect());
    }

    pub fn models_with_levels(&self, models: &[(&str, &[&str])]) {
        let list = models
            .iter()
            .map(|&(id, ls)| (id.to_owned(), ls.iter().map(|&l| l.to_owned()).collect()))
            .collect();
        *self.shared.catalog.lock().unwrap() = Some(list);
    }

    pub fn embeddings(&self, embedder: impl Fn(&str) -> Option<Vec<f32>> + Send + 'static) {
        self.embeddings_each(move |t| embedder(t).map_or(Embed::Fail, Embed::Vector));
    }
    pub fn embeddings_each(&self, embedder: impl Fn(&str) -> Embed + Send + 'static) {
        *self.shared.embedder.lock().unwrap() = Some(Box::new(embedder));
    }
    pub fn embedding_usage(&self, usage: Value) {
        *self.shared.embedding_usage.lock().unwrap() = Some(usage);
    }
    /// Every `/embeddings` request, answered or failed, in the order it came.
    pub fn embedding_requests(&self) -> Vec<Request> {
        self.shared.embedding_requests.lock().unwrap().clone()
    }
    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }
    pub fn requests(&self) -> Vec<Request> {
        self.shared.requests.lock().unwrap().clone()
    }
    pub fn written(&self) -> usize {
        self.shared.written.load(Ordering::SeqCst)
    }
}

fn handle_conn(
    socket: io::Result<TcpStream>,
    state: &Shared,
    later: Option<&Mutex<VecDeque<Reply>>>,
    respond: &(impl Fn(&Request) -> Reply + ?Sized),
) {
    let Ok((socket, req)) = socket.and_then(read_request) else {
        return;
    };
    if req.path.ends_with("/embeddings") {
        state.embedding_requests.lock().unwrap().push(req.clone());
        let usage = state.embedding_usage.lock().unwrap().clone();
        let _ = write_reply(socket, embedded(&state.embedder, usage, &req));
        return;
    }
    if let Some(reply) = models_reply(&req.path, &state.catalog, later) {
        let _ = write_reply(socket, reply);
        return;
    }
    state.requests.lock().unwrap().push(req.clone());
    if let Ok(open) = write_reply(socket, respond(&req)) {
        state.held.lock().unwrap().extend(open);
        state.written.fetch_add(1, Ordering::SeqCst);
    }
}

fn err_json(message: &str) -> String {
    json!({"error": {"message": message}}).to_string()
}
fn err_reply(status: u16, msg: &str) -> Reply {
    Reply::Status(status, err_json(msg))
}
fn none_left() -> Reply {
    err_reply(500, "no scripted reply left")
}

fn models_reply(
    path: &str,
    catalog: &Mutex<Option<Vec<Listed>>>,
    later: Option<&Mutex<VecDeque<Reply>>>,
) -> Option<Reply> {
    if !path.split('?').next().unwrap_or(path).ends_with("/models") {
        return None;
    }
    if let Some(models) = catalog.lock().unwrap().clone() {
        let data: Vec<_> = models
            .iter()
            .map(|(id, ls)| {
                if ls.is_empty() {
                    json!({"id": id})
                } else {
                    json!({"id": id, "reasoning_levels": ls})
                }
            })
            .collect();
        let body = json!({"object": "list", "data": data}).to_string();
        return Some(Reply::Status(200, body));
    }
    let is_list = |reply: &Reply| -> bool {
        let Reply::Status(200, body) = reply else {
            return false;
        };
        serde_json::from_str::<Value>(body).is_ok_and(|v| {
            v["data"].as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|r| r["id"].is_string() || r["object"] == "model")
            })
        })
    };
    let ok = later.is_some_and(|q| q.lock().unwrap().front().is_some_and(is_list));
    (!ok).then(|| err_reply(404, "models unread"))
}

fn embedded(embedder: &Mutex<Option<Embedder>>, usage: Option<Value>, request: &Request) -> Reply {
    let guard = embedder.lock().unwrap();
    let Some(embedder) = guard.as_ref() else {
        return err_reply(404, "no embeddings");
    };
    let mut data = Vec::new();
    for (index, text) in request.body["input"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        match embedder(text.as_str().unwrap_or_default()) {
            Embed::Vector(vector) => data.push(json!({"index": index, "embedding": vector})),
            Embed::TooLong => {
                let b = json!({"error": {"code": "context_length_exceeded", "message": "maximum context length exceeded"}});
                return Reply::Status(400, b.to_string());
            }
            Embed::Fail => return err_reply(500, "the embedder failed"),
            Embed::Unknown => return err_reply(404, "magpie knows no model"),
        }
    }
    let mut body = json!({"data": data});
    if let Some(usage) = usage {
        body["usage"] = usage;
    }
    Reply::Status(200, body.to_string())
}

fn read_request(socket: TcpStream) -> io::Result<(TcpStream, Request)> {
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    let (mut r, mut line) = (BufReader::new(socket), String::new());
    let next = |r: &mut BufReader<TcpStream>, s: &mut String| -> io::Result<()> {
        s.clear();
        (r.read_line(s)? > 0)
            .then_some(())
            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    };
    next(&mut r, &mut line)?;
    let mut s = line.split_whitespace();
    let (method, path) = (
        s.next().unwrap_or_default().into(),
        s.next().unwrap_or_default().into(),
    );
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    loop {
        next(&mut r, &mut line)?;
        if line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.to_ascii_lowercase(), v.trim().into());
        }
    }
    let len = headers
        .get("content-length")
        .and_then(|l| l.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    let body = serde_json::from_slice(&body).unwrap_or_default();
    Ok((
        r.into_inner(),
        Request {
            method,
            path,
            headers,
            body,
        },
    ))
}

fn send_parts(socket: &mut TcpStream, parts: &[String]) -> io::Result<()> {
    for part in parts {
        socket.write_all(part.as_bytes())?;
        socket.flush()?;
    }
    Ok(())
}

const SSE_HDR: &[u8] =
    b"HTTP/1.1 200 Mock\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

fn send_streamed(
    socket: &mut TcpStream,
    chunks: &[String],
    pause: Option<Duration>,
    gate: Option<Receiver<()>>,
) -> io::Result<Option<TcpStream>> {
    socket.write_all(SSE_HDR)?;
    let parts = sse_events(&text(chunks, None), true);
    let (deltas, end) = parts.split_at(chunks.len());
    for part in deltas {
        send_parts(socket, std::slice::from_ref(part))?;
        if let Some(p) = pause {
            std::thread::sleep(p);
        }
    }
    if let Some(g) = gate {
        let _ = g.recv();
    }
    send_parts(socket, end)?;
    Ok(None)
}

fn write_reply(mut socket: TcpStream, reply: Reply) -> io::Result<Option<TcpStream>> {
    const SSE: &str = "text/event-stream";
    const JSON: &str = "application/json";
    let sse = |ev: &[Value], done| (200, SSE, sse_events(ev, done));
    let mut extra = String::new();
    let (status, content_type, parts) = match reply {
        Reply::Hold(chunks) => {
            socket.write_all(SSE_HDR)?;
            send_parts(&mut socket, &sse_events(&deltas(&chunks), false))?;
            return Ok(Some(socket));
        }
        Reply::Gated(chunks, gate) => return send_streamed(&mut socket, &chunks, None, Some(gate)),
        Reply::Slow(chunks, pause) => {
            return send_streamed(&mut socket, &chunks, Some(pause), None);
        }
        Reply::GatedCalls(calls, gate) => {
            let _ = gate.recv();
            return write_reply(socket, Reply::Calls(calls));
        }
        Reply::Status(status, body) => (status, JSON, vec![body]),
        Reply::Headed(status, headers, body) => {
            extra = headers
                .iter()
                .map(|(k, v)| format!("{k}: {v}\r\n"))
                .collect();
            (status, JSON, vec![body])
        }
        Reply::Busy(s) | Reply::Limited(s) => {
            extra = format!("Retry-After: {s}\r\n");
            let (st, m) = if matches!(reply, Reply::Busy(_)) {
                (503, "magpie is busy")
            } else {
                (429, "model gpt-x is out of quota (HTTP 429)")
            };
            (st, JSON, vec![err_json(m)])
        }
        Reply::Raw(body) => (200, SSE, vec![body]),
        Reply::Cut => sse(
            &[delta_event(json!({"reasoning_content": "thinking"}))],
            false,
        ),
        Reply::Broken(chunks) => sse(&deltas(&chunks), false),
        Reply::Mixed(parts, usage) => sse(&mixed(parts, usage), true),
        Reply::Stream(chunks, usage) => sse(&text(&chunks, usage), true),
        Reply::Calls(calls) => sse(&asked(calls, None), true),
        Reply::Asked(calls, usage) => sse(&asked(calls, Some(usage)), true),
        Reply::Said(chunks, calls) => sse(&said(chunks, calls, None), true),
        Reply::BrokenCalls(calls) => {
            let mut ev = asked(calls, None);
            ev.pop();
            sse(&ev, false)
        }
    };
    let len: usize = parts.iter().map(String::len).sum();
    let head = format!(
        "HTTP/1.1 {status} Mock\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\n{extra}Connection: close\r\n\r\n"
    );
    socket.write_all(head.as_bytes())?;
    send_parts(&mut socket, &parts)?;
    Ok(None)
}

fn delta_event(delta: Value) -> Value {
    json!({"choices": [{"index": 0, "delta": delta}]})
}
fn tc_start(index: usize, id: &str, name: &str, args: &str) -> Value {
    let call = json!({"index": index, "id": id, "type": "function", "function": {"name": name, "arguments": args}});
    delta_event(json!({"tool_calls": [call]}))
}
fn deltas(chunks: &[String]) -> Vec<Value> {
    chunks
        .iter()
        .map(|c| delta_event(json!({"content": c})))
        .collect()
}
fn finish(events: &mut Vec<Value>, reason: &str, usage: Option<Value>) {
    events.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]}));
    events.extend(usage.map(|u| json!({"choices": [], "usage": u})));
}
fn asked(calls: Vec<(String, String, Value)>, usage: Option<Value>) -> Vec<Value> {
    let raw = calls
        .into_iter()
        .map(|(id, n, a)| (id, n, a.to_string()))
        .collect();
    said(Vec::new(), raw, usage)
}
fn said(
    chunks: Vec<String>,
    calls: Vec<(String, String, String)>,
    usage: Option<Value>,
) -> Vec<Value> {
    let mut events = deltas(&chunks);
    for (index, (id, name, args)) in calls.into_iter().enumerate() {
        events.push(tc_start(index, &id, &name, ""));
        // Split mid-text so the client must reassemble fragments.
        let at = args.ceil_char_boundary(args.len() / 2);
        for frag in [&args[..at], &args[at..]] {
            let tc = json!({"index": index, "function": {"arguments": frag}});
            events.push(delta_event(json!({"tool_calls": [tc]})));
        }
    }
    finish(&mut events, "tool_calls", usage);
    events
}
fn mixed(parts: Vec<Part>, usage: Option<Value>) -> Vec<Value> {
    let mut calls = 0;
    let mut events: Vec<Value> = parts
        .into_iter()
        .map(|part| match part {
            Part::Text(text) => delta_event(json!({"content": text})),
            Part::Call(id, name, args) => {
                calls += 1;
                tc_start(calls - 1, &id, &name, &args.to_string())
            }
        })
        .collect();
    let reason = if calls > 0 { "tool_calls" } else { "stop" };
    finish(&mut events, reason, usage);
    events
}
fn text(chunks: &[String], usage: Option<Value>) -> Vec<Value> {
    let mut events = deltas(chunks);
    finish(&mut events, "stop", usage);
    events
}
fn sse_events(events: &[Value], done: bool) -> Vec<String> {
    let tail = done.then(|| "data: [DONE]\n\n".into());
    events
        .iter()
        .map(|e| format!("data: {e}\n\n"))
        .chain(tail)
        .collect()
}
