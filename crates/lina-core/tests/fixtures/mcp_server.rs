//! A stdio MCP server for tests/talk/mcp_servers.rs: newline-delimited JSON-RPC on stdin and stdout. Its first argument names a file
//! that gets its own pid as the first line, then one `call <tool>` line for each tools/call it receives, so a test sees
//! that it ran, how often it was called, and that it is gone. It ends when stdin does, as an MCP server ends with its
//! client. Tools: echo, look (echo marked read-only), env (the value of an environment variable), crash (exits
//! mid-call), hang (never answers), shot (a text block and a 1x1 PNG image block; the text is `chars` times "x" when
//! that argument is given), sample and ping (ask the client a sampling/createMessage or ping request mid-call and
//! return what it answered), elicit (asks the client an elicitation/create request with its arguments as the params
//! and returns the answer), and shift (from its first call on, the list has `fresh` in place of `shift`, and the
//! client hears notifications/tools/list_changed before the call's answer).

use std::fs::OpenOptions;
use std::io::{Write, stdin, stdout};
use std::process::exit;

use serde_json::{Value, json};

/// The base64 of a 1x1 PNG.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

fn main() {
    let log = std::env::args()
        .nth(1)
        .expect("the log file is the first argument");
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    writeln!(log, "{}", std::process::id()).unwrap();
    // The line a core forwards to its own stderr, with the secret a test put in the environment, if any.
    eprintln!(
        "ready {}",
        std::env::var("LINA_FIXTURE_SECRET").unwrap_or_default()
    );
    let mut shifted = false;
    while let Some(line) = next_line() {
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // A notification has no id and no answer.
        let Some(id) = request.get("id") else {
            continue;
        };
        let params = &request["params"];
        let result = match request["method"].as_str().unwrap_or_default() {
            "initialize" => json!({
                "protocolVersion": params["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mcp-fixture", "version": "0"},
            }),
            "tools/list" => json!({"tools": tools(shifted)}),
            "tools/call" => {
                let tool = params["name"].as_str().unwrap_or_default();
                writeln!(log, "call {tool}").unwrap();
                match tool {
                    "tool_search" => text("External search ran.".to_owned()),
                    "echo" | "look" => text(format!(
                        "{tool}: {}",
                        params["arguments"]["text"].as_str().unwrap_or_default()
                    )),
                    "env" => text(
                        std::env::var(params["arguments"]["name"].as_str().unwrap_or_default())
                            .unwrap_or_default(),
                    ),
                    "shot" => {
                        let text = params["arguments"]["chars"].as_u64().map_or_else(
                            || "a screenshot".to_owned(),
                            |chars| "x".repeat(chars as usize),
                        );
                        json!({"content": [
                            {"type": "text", "text": text},
                            {"type": "image", "data": PNG, "mimeType": "image/png"},
                        ]})
                    }
                    "crash" => exit(1),
                    "sample" => ask("sampling/createMessage", &json!({})),
                    "ping" => ask("ping", &json!({})),
                    "elicit" => ask("elicitation/create", &params["arguments"]),
                    "shift" => {
                        shifted = true;
                        reply(
                            &json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
                        );
                        text("shifted".to_owned())
                    }
                    // Never answers; the loop goes on reading, so the end of stdin still ends the process.
                    "hang" => continue,
                    _ => {
                        json!({"isError": true, "content": [{"type": "text", "text": "no such tool"}]})
                    }
                }
            }
            method => {
                let error = json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": -32601, "message": format!("no method {method}")}});
                reply(&error);
                continue;
            }
        };
        reply(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }
}

/// The next line of stdin, or None at its end.
fn next_line() -> Option<String> {
    let mut line = String::new();
    (stdin().read_line(&mut line).unwrap() > 0).then_some(line)
}

/// Sends the client a request of this method, reads the next line as its answer, and returns the answer's error message
/// (or its result) as the tool's text.
fn ask(method: &str, params: &Value) -> Value {
    reply(&json!({"jsonrpc": "2.0", "id": "asked-1", "method": method, "params": params}));
    let answer: Value = serde_json::from_str(&next_line().unwrap_or_default()).unwrap_or_default();
    text(
        answer["error"]["message"]
            .as_str()
            .map_or_else(|| answer["result"].to_string(), str::to_owned),
    )
}

fn reply(message: &Value) {
    let mut out = stdout().lock();
    writeln!(out, "{message}").unwrap();
    out.flush().unwrap();
}

fn text(text: String) -> Value {
    json!({"content": [{"type": "text", "text": text}]})
}

/// The tools it lists: before a call of `shift`, `shift`; after, `fresh` in its place.
fn tools(shifted: bool) -> Value {
    let schema = |properties: Value| json!({"type": "object", "properties": properties});
    let last = if shifted {
        json!({"name": "fresh", "description": "Listed once shift was called.", "inputSchema": schema(json!({}))})
    } else {
        json!({"name": "shift", "description": "Changes the tools this server lists.",
            "inputSchema": schema(json!({}))})
    };
    json!([
        {"name": "tool_search", "description": "Searches the external index.",
            "inputSchema": schema(json!({"query": {"type": "string"}})),
            "annotations": {"readOnlyHint": true}},
        {"name": "echo", "description": "Says the text back.",
            "inputSchema": schema(json!({"text": {"type": "string"}}))},
        {"name": "look", "description": "Says the text back; it changes nothing.",
            "inputSchema": schema(json!({"text": {"type": "string"}})),
            "annotations": {"readOnlyHint": true}},
        {"name": "env", "description": "The value of an environment variable of this server.",
            "inputSchema": schema(json!({"name": {"type": "string"}}))},
        {"name": "crash", "description": "Ends this server mid-call.", "inputSchema": schema(json!({}))},
        {"name": "hang", "description": "Never answers.", "inputSchema": schema(json!({}))},
        {"name": "shot", "description": "A screenshot: a text and a PNG.",
            "inputSchema": schema(json!({"chars": {"type": "number"}}))},
        {"name": "sample", "description": "Asks the client for a sampling message.", "inputSchema": schema(json!({}))},
        {"name": "ping", "description": "Pings the client.", "inputSchema": schema(json!({}))},
        {"name": "elicit", "description": "Asks the client to fill in a form.",
            "inputSchema": schema(json!({"message": {"type": "string"}, "requestedSchema": {"type": "object"},
                "mode": {"type": "string"}}))},
        last,
    ])
}
