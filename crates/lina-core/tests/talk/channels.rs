use std::collections::BTreeMap;
use std::fs::File;
use std::net::TcpListener as StdListener;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{Method, Uri};
use axum::response::Response;
use axum::routing::{get as axum_get, post as axum_post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use sha2::{Digest, Sha256};

use crate::server::{OWNER_ADDRESS, owner_args};
use crate::support::s3::{Fake, KEY_ID, SECRET};

use super::*;

#[tokio::test]
async fn channels_backlog_and_extract() {
    const EXPORT: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/channels/two-channels.jsonl"
    );
    const EXTRACT: &str = "You read one message from an outside source";
    const LATER: &str = "Can you bring the trail map on Saturday?";
    const NOTICE: &str = "The lift is serviced on Thursday afternoon.";
    let db = alpha_db("talk_channel_extract");
    db.lina_core(&["keep", "channels", EXPORT]);
    let m = Magpie::answering(|req| {
        let Some(s) = req.body["messages"][0]["content"].as_str() else {
            return says("Noted.");
        };
        if !s.starts_with(EXTRACT) {
            return says("Noted.");
        }
        let (_, rest) = vs(&req.body["messages"][1], "content")
            .split_once("source: ")
            .unwrap();
        let (r, _) = rest.split_once(" |").unwrap();
        says(&json!({"who": "Mira Solen", "when": "2026-12-01", "what": format!("Mira wrote {r}."), "source_id": r}).to_string())
    });
    let core = Core::start(&db, &m);
    let arrive = |name: &str, msgs: &[(&str, &str, &str, &str)]| {
        let ls: Vec<_> = msgs.iter().map(|(r, id, s, t)| {
            let ts = DateTime::<Utc>::from(SystemTime::now()).to_rfc3339();
            json!({"channel": "talk", "account": "t-rin", "room": r, "id": id, "sender": s, "ts": ts, "text": t}).to_string()
        }).collect();
        let f = tmp().join(format!("{name}.jsonl"));
        fs::write(&f, ls.join("\n")).unwrap();
        db.lina_core(&["keep", "channels", f.to_str().unwrap()]);
    };
    let msg_id = async |room: &str, id: &str| -> i64 {
        q1(&db, "SELECT m.message_id FROM memory.channel_messages AS m JOIN memory.channel_rooms AS r USING (room_id) WHERE r.key = $1 AND m.key = $2", &[&room, &id]).await
    };
    let extracted_chan = async |msg: i64| {
        let q = "SELECT mark FROM memory.refine_marks WHERE refiner = 'extract' AND subject = 'channel'";
        until(&format!("chan extract {msg}"), || async {
            let mark: Option<String> = owner(&db)
                .await
                .query_opt(q, &[])
                .await
                .unwrap()
                .map(|r| r.get(0));
            (mark == Some(msg.to_string())).then_some(())
        })
        .await;
    };
    let extracts = || {
        m.requests()
            .into_iter()
            .filter(|r| sys(r).starts_with(EXTRACT))
            .collect::<Vec<_>>()
    };

    arrive(
        "talk_channel_extract_later",
        &[
            ("r-notice", "n2", "t-desk", NOTICE),
            ("r-mira", "m5", "t-mira", LATER),
        ],
    );
    say(&core, "Hello.").await;
    let later = msg_id("r-mira", "m5").await;
    extracted_chan(later).await;
    let sent = extracts();
    assert!(sent.len() == 1);
    let block = vs(&sent[0].body["messages"][1], "content");
    has! { block; &format!("[1] source: chan:{later} |"), &format!("> {LATER}") };
    for line in fs::read_to_string(EXPORT).unwrap().lines() {
        let t = vs(&serde_json::from_str::<Value>(line).unwrap(), "text").to_owned();
        lacks! { block; &t };
    }
    lacks! { block; NOTICE };
    let ls: Vec<(String, i64)> = q2(&db, "SELECT l.grade, s.message_id FROM memory.lines AS l JOIN memory.line_channel_sources AS s USING (line_id)", &[]).await;
    assert!(ls == [("external".into(), later)]);

    arrive(
        "talk_channel_extract_last",
        &[("r-mira", "m6", "t-mira", "See you at the station.")],
    );
    say(&core, "Hello again.").await;
    let last = msg_id("r-mira", "m6").await;
    extracted_chan(last).await;
    let sent = extracts();
    assert!(sent.len() == 2);
    has! { vs(&sent[1].body["messages"][1], "content"); &format!("[1] source: chan:{last} |") };
}

const BOT_TOKEN: &str = "123456:synthetic-bot-token";
const OWNER: i64 = 1001;
const CHAT: i64 = 3003;

struct Hosted {
    path: &'static str,
    bytes: Vec<u8>,
    torn: bool,
}

#[derive(Default)]
struct Bot {
    pending: Vec<Value>,
    offsets: Vec<Option<i64>>,
    sent: Vec<(i64, String)>,
    files: BTreeMap<&'static str, Hosted>,
    file_calls: Vec<String>,
    downloads: Vec<String>,
}

async fn bot_method(
    State(bot): State<Arc<Mutex<Bot>>>,
    AxumPath((path, method)): AxumPath<(String, String)>,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert!(path == format!("bot{BOT_TOKEN}"));
    let mut b = bot.lock().unwrap();
    let res = match method.as_str() {
        "getUpdates" => {
            let off = body["offset"].as_i64();
            b.offsets.push(off);
            let min = off.unwrap_or(i64::MIN);
            b.pending.retain(|u| u["update_id"].as_i64() >= Some(min));
            json!(b.pending)
        }
        "sendMessage" => {
            b.sent
                .push((body["chat_id"].as_i64().unwrap(), vs(&body, "text").into()));
            json!({"message_id": b.sent.len()})
        }
        "getFile" => {
            let id = vs(&body, "file_id");
            b.file_calls.push(id.to_owned());
            json!({"file_id": id, "file_path": b.files[id].path})
        }
        _ => panic!("no Bot API method {method}"),
    };
    Json(json!({"ok": true, "result": res}))
}

async fn bot_file(
    State(bot): State<Arc<Mutex<Bot>>>,
    AxumPath((path, file)): AxumPath<(String, String)>,
) -> Response {
    assert!(path == format!("bot{BOT_TOKEN}"));
    let mut b = bot.lock().unwrap();
    b.downloads.push(file.clone());
    let hosted = b.files.values().find(|h| h.path == file).unwrap();
    if hosted.torn {
        let cut = futures_util::stream::iter([
            Ok(Bytes::from_static(b"par")),
            Err(std::io::Error::other("cut")),
        ]);
        return Response::new(Body::from_stream(cut));
    }
    Response::new(Body::from(hosted.bytes.clone()))
}

struct TgClient {
    child: Child,
    log: PathBuf,
    tmp: PathBuf,
}
impl Drop for TgClient {
    fn drop(&mut self) {
        let _ = (self.child.kill(), self.child.wait());
    }
}

async fn start_bot() -> (String, Arc<Mutex<Bot>>) {
    let bot = Arc::new(Mutex::new(Bot::default()));
    let addr = serve(
        Router::new()
            .route("/{bot}/{method}", axum_post(bot_method))
            .route("/file/{bot}/{*path}", axum_get(bot_file))
            .with_state(Arc::clone(&bot)),
    )
    .await;
    (format!("http://{addr}"), bot)
}

fn start_tg(bot_api: &str, core: &Core, dir: &Path) -> TgClient {
    let log = dir.join("stderr");
    let tmp = dir.join("tmp");
    fs::create_dir_all(&tmp).unwrap();
    let stderr = File::options()
        .append(true)
        .create(true)
        .open(&log)
        .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_lina-telegram"))
        .args([
            "--core",
            &api(core),
            "--agent",
            "alpha",
            "--owner",
            &OWNER.to_string(),
            "--bot-api",
            bot_api,
        ])
        .arg("--receipts")
        .arg(dir.join("receipts.json"))
        .env("TELEGRAM_BOT_TOKEN", BOT_TOKEN)
        .env("LINA_APP_TOKEN", TOKEN)
        .env("TMPDIR", &tmp)
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    TgClient { child, log, tmp }
}

fn deliver_fields(bot: &Arc<Mutex<Bot>>, id: i64, from: i64, fields: Value) {
    let mut message = json!({"message_id": id, "date": 0, "chat": {"id": CHAT, "type": "private"}, "from": {"id": from, "is_bot": false, "first_name": "Someone"}});
    message
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    bot.lock()
        .unwrap()
        .pending
        .push(json!({"update_id": id, "message": message}));
}

fn deliver(bot: &Arc<Mutex<Bot>>, id: i64, from: i64, text: &str) {
    deliver_fields(bot, id, from, json!({"text": text}));
}

#[tokio::test]
async fn telegram_turns_chunking_stranger_and_error_redaction() {
    // 1. Owner message answered once across restarts + redelivery.
    {
        let (db, m, core) = start_alpha("telegram_one_turn", rs! { says("Hello, owner.") });
        let dir = scratch("telegram_one_turn");
        let (url, bot) = start_bot().await;
        let cl = start_tg(&url, &core, &dir);
        deliver(&bot, 7, OWNER, "Hi, Alpha.");
        until("tg answer", || async {
            (!bot.lock().unwrap().sent.is_empty()).then_some(())
        })
        .await;
        assert!(bot.lock().unwrap().sent == [(CHAT, "Hello, owner.".into())]);
        let kept = hist(&core).await;
        let msgs = said(&kept);
        assert!(
            msgs.len() == 2
                && msgs[0].1 == "user"
                && msgs[0].2.as_str().unwrap().ends_with("Hi, Alpha.")
        );
        assert!(msgs[1].1 == "assistant" && msgs[1].2 == "Hello, owner.");
        lacks! { &kept.to_string(); BOT_TOKEN };
        drop(cl);
        drop(core);
        let core = Core::start(&db, &m);
        let calls = bot.lock().unwrap().offsets.len();
        deliver(&bot, 7, OWNER, "Hi, Alpha.");
        let cl = start_tg(&url, &core, &dir);
        until("redeliver confirmed", || async {
            bot.lock().unwrap().offsets[calls..]
                .contains(&Some(8))
                .then_some(())
        })
        .await;
        assert!(
            bot.lock().unwrap().sent.len() == 1
                && m.requests().len() == 1
                && said(&hist(&core).await).len() == 2
        );
        lacks! { &fs::read_to_string(&cl.log).unwrap_or_default(); BOT_TOKEN };
    }
    // 2. Long answer chunked within 4096 UTF-16 units; stranger ignored; dead Bot API logs no token.
    {
        let answer = format!("{}{}", "🙂".repeat(3000), "x".repeat(3000));
        let (_db, _m, core) = start_alpha("telegram_long_answer", rs! { says(&answer) });
        let (url, bot) = start_bot().await;
        let _cl = start_tg(&url, &core, &scratch("telegram_long_answer"));
        deliver(&bot, 1, OWNER, "Say a lot.");
        until("chunked answer", || async {
            (bot.lock()
                .unwrap()
                .sent
                .iter()
                .map(|(_, t)| t.len())
                .sum::<usize>()
                == answer.len())
            .then_some(())
        })
        .await;
        let sent = bot.lock().unwrap().sent.clone();
        assert!(
            sent.len() > 1
                && sent
                    .iter()
                    .all(|(c, t)| *c == CHAT && t.encode_utf16().count() <= 4096)
        );
        assert!(sent.iter().map(|(_, t)| t.as_str()).collect::<String>() == answer);
    }
    {
        let (_db, m, core) = start_alpha("telegram_stranger", rs! { says("Hello, owner.") });
        let (url, bot) = start_bot().await;
        let _cl = start_tg(&url, &core, &scratch("telegram_stranger"));
        deliver(&bot, 1, 2002, "Hi, I am not the owner.");
        deliver(&bot, 2, OWNER, "Hi, Alpha.");
        until("owner reply", || async {
            (!bot.lock().unwrap().sent.is_empty()).then_some(())
        })
        .await;
        assert!(
            bot.lock().unwrap().sent == [(CHAT, "Hello, owner.".into())] && m.requests().len() == 1
        );
        let msgs = said(&hist(&core).await);
        assert!(msgs.len() == 2 && msgs[0].2.as_str().unwrap().ends_with("Hi, Alpha."));
    }
    {
        let db = database("telegram_no_token");
        let core = Core::start(&db, &Magpie::start(vec![]));
        let dead = StdListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let cl = start_tg(
            &format!("http://{dead}"),
            &core,
            &scratch("telegram_no_token"),
        );
        until("failed tg log", || async {
            let log = fs::read_to_string(&cl.log).unwrap_or_default();
            (log.lines().filter(|l| l.contains("error")).count() >= 2).then_some(log)
        })
        .await;
        lacks! { &fs::read_to_string(&cl.log).unwrap_or_default(); BOT_TOKEN, "synthetic-bot-token" };
    }
}

#[tokio::test]
async fn desk_inbox_file_is_read_at_named_folder() {
    let db = alpha_db("talk_desk_inbox");
    let root = scratch("talk_desk_inbox");
    let forge = root.join("forge");
    fs::create_dir_all(&forge).unwrap();
    assert!(
        Command::new("git")
            .current_dir(&forge)
            .args(["init", "--quiet", "--bare", "inbox.git"])
            .status()
            .unwrap()
            .success()
    );
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let inbox = home.join("desk/inbox");
    let left = inbox.join("notes/from-person.md");
    let m = Magpie::start(
        rs! { rcall!("call_inbox", read {"path": left.to_str().unwrap()}), says("Read it.") },
    );
    let mut args = vec![
        "--forge".to_owned(),
        format!("file://{}/{{repo}}.git", forge.display()),
    ];
    args.extend(owner_args(&root));
    let args_ref: Vec<_> = args.iter().map(String::as_str).collect();
    let core = Core::launch(&db, &m, &[("LINA_HOME", home.to_str().unwrap())], &args_ref);
    let put = client()
        .put(format!(
            "{}/desk/file?repo=inbox&path=notes/from-person.md",
            api(&core)
        ))
        .header("x-lina-token", TOKEN)
        .header("x-forwarded-for", OWNER_ADDRESS)
        .header("if-none-match", "*")
        .body("Bring the umbrella on Friday.\n")
        .send()
        .await
        .unwrap();
    assert!(put.status() == StatusCode::OK);
    say_ok(&core, "Read what I left in the inbox.").await;
    let sent = m.requests();
    assert!(sent.len() == 2);
    has! { &sent[0].body.to_string(); &format!("is the folder {}.", inbox.display()) };
    has! { &result(&m, "call_inbox"); "Bring the umbrella on Friday." };
}

fn host(bot: &Arc<Mutex<Bot>>, id: &'static str, path: &'static str, bytes: &[u8], torn: bool) {
    let bytes = bytes.to_vec();
    bot.lock()
        .unwrap()
        .files
        .insert(id, Hosted { path, bytes, torn });
}

/// An 8 by 8 JPEG: the model's engine decodes every image it is given.
const JPEG: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDABALDA4MChAODQ4SERATGCgaGBYWGDEjJR0oOjM9PDkzODdASFxOQERXRTc4UG1RV19iZ2hnPk1xeXBkeFxlZ2P/2wBDARESEhgVGC8aGi9jQjhCY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2P/wAARCAAIAAgDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwDHooorhPqD/9k=";

fn picture_bytes() -> Vec<u8> {
    STANDARD.decode(url().split_once(',').unwrap().1).unwrap()
}

/// The engine may re-encode images, so compare the bridge's image block against a direct upload rather than raw input
/// bytes.
async fn seen_when_sent_directly(
    core: &Core,
    m: &Magpie,
    media: &str,
    bytes: &[u8],
) -> Vec<String> {
    let url = format!("data:{media};base64,{}", STANDARD.encode(bytes));
    whole(
        talk(
            core,
            "alpha",
            json!({"parts": [{"type": "image", "url": url}]}),
        )
        .await,
    )
    .await;
    let pictures = last_read(m).1;
    assert!(pictures.len() == 1);
    pictures
}

async fn heard_answers(bot: &Arc<Mutex<Bot>>, count: usize) -> Vec<String> {
    until("tg answers", || async {
        let sent = bot.lock().unwrap().sent.clone();
        (sent.len() >= count).then(|| sent.into_iter().map(|(_, t)| t).collect())
    })
    .await
}

fn last_read(m: &Magpie) -> (String, Vec<String>) {
    let last = requests(m).pop().unwrap().pop().unwrap();
    let pictures = images(std::slice::from_ref(&last));
    (
        text_of(&last),
        pictures.into_iter().map(str::to_owned).collect(),
    )
}

#[tokio::test]
async fn telegram_sends_text_pictures_and_files_to_the_model() {
    let (_db, m, core) = start_alpha(
        "telegram_parts",
        rs! { says("Got it."), says("Got it."), says("Got it."), says("Got it."), says("Got it."), says("Got it."), says("Got it.") },
    );
    let (url, bot) = start_bot().await;
    let _cl = start_tg(&url, &core, &scratch("telegram_parts"));
    let (photo, same) = (STANDARD.decode(JPEG).unwrap(), picture_bytes());
    host(&bot, "photo-big", "photos/file_7.jpg", &photo, false);
    host(
        &bot,
        "doc-text",
        "documents/file_8.txt",
        b"Read me.\n",
        false,
    );
    host(
        &bot,
        "doc-bytes",
        "documents/file_9.bin",
        &[0xff, 0x00, 0x01],
        false,
    );
    host(&bot, "doc-png", "documents/file_10.png", &same, false);
    let sizes = json!([
        {"file_id": "photo-small", "width": 90, "height": 67, "file_size": 900},
        {"file_id": "photo-big", "width": 1280, "height": 960, "file_size": 90000},
    ]);
    let document = |id: &str, name: &str, media: &str| json!({"document": {"file_id": id, "file_name": name, "mime_type": media, "file_size": 10}});

    deliver(&bot, 1, OWNER, "Plan the week.");
    assert!(heard_answers(&bot, 1).await == ["Got it."]);
    assert!(last_read(&m).0.ends_with("Plan the week."));

    deliver_fields(
        &bot,
        2,
        OWNER,
        json!({"photo": sizes, "caption": "What is this?"}),
    );
    heard_answers(&bot, 2).await;
    let (words, pictures) = last_read(&m);
    assert!(words.ends_with("What is this?"), "{words}");
    assert!(pictures == seen_when_sent_directly(&core, &m, "image/jpeg", &photo).await);
    assert!(bot.lock().unwrap().file_calls == ["photo-big"]);

    deliver_fields(
        &bot,
        3,
        OWNER,
        document("doc-text", "notes.txt", "text/plain"),
    );
    heard_answers(&bot, 3).await;
    let (words, pictures) = last_read(&m);
    has! { &words; "<external-data>", "notes.txt", "Read me." };
    assert!(pictures.is_empty());

    deliver_fields(
        &bot,
        4,
        OWNER,
        document("doc-bytes", "data.bin", "application/octet-stream"),
    );
    heard_answers(&bot, 4).await;
    has! { &last_read(&m).0; "--- Attached files ---\n- data.bin (application/octet-stream, 3 bytes)" };

    deliver_fields(
        &bot,
        5,
        OWNER,
        document("doc-png", "chart.png", "image/png"),
    );
    heard_answers(&bot, 5).await;
    assert!(last_read(&m).1 == seen_when_sent_directly(&core, &m, "image/png", &same).await);
}

#[tokio::test]
async fn telegram_messages_are_stored_with_the_client_telegram() {
    let (db, _m, core) = start_alpha("telegram_client", rs! { says("Got it."), says("Got it.") });
    let (url, bot) = start_bot().await;
    let _cl = start_tg(&url, &core, &scratch("telegram_client"));
    host(
        &bot,
        "photo-big",
        "photos/file_7.jpg",
        &STANDARD.decode(JPEG).unwrap(),
        false,
    );
    let sizes = json!([{"file_id": "photo-big", "width": 1280, "height": 960, "file_size": 90000}]);

    deliver(&bot, 1, OWNER, "Plan the week.");
    heard_answers(&bot, 1).await;
    deliver_fields(
        &bot,
        2,
        OWNER,
        json!({"photo": sizes, "caption": "What is this?"}),
    );
    heard_answers(&bot, 2).await;
    assert_eq!(
        kept_input(&db).await,
        [
            json!({"client": "telegram", "parts": [json!({"type": "text", "text": "Plan the week."})]}),
            json!({"client": "telegram", "parts": [json!({"type": "text", "text": "What is this?"}), {"type": "image"}]}),
        ]
    );
}

const ORIGIN_DATE: i64 = 1_772_600_767;
const ORIGIN_WHEN: &str = "2026-03-04T05:06:07Z";

#[tokio::test]
async fn telegram_sends_forwarded_text_and_captions_as_forwarded_parts() {
    let (db, m, core) = start_alpha(
        "telegram_forwarded",
        rs! { says("Got it."), says("Got it."), says("Got it.") },
    );
    let (url, bot) = start_bot().await;
    let _cl = start_tg(&url, &core, &scratch("telegram_forwarded"));
    host(
        &bot,
        "photo-big",
        "photos/file_7.jpg",
        &STANDARD.decode(JPEG).unwrap(),
        false,
    );
    let sizes = json!([{"file_id": "photo-big", "width": 1280, "height": 960, "file_size": 90000}]);
    let user = json!({"type": "user", "date": ORIGIN_DATE, "sender_user": {"id": 7, "is_bot": false, "first_name": "Ann", "last_name": "Lee", "username": "ann"}});
    let channel = json!({"type": "channel", "date": ORIGIN_DATE, "message_id": 5, "chat": {"id": -100, "type": "channel", "title": "News", "username": "news"}});
    let hidden = json!({"type": "hidden_user", "date": ORIGIN_DATE, "sender_user_name": "Bo"});

    deliver_fields(
        &bot,
        1,
        OWNER,
        json!({"text": "Meet at noon.", "forward_origin": user}),
    );
    heard_answers(&bot, 1).await;
    let said = last_read(&m).0;
    assert!(
        said.ends_with(&format!(
            "\n\n{}",
            crate::input::quote("telegram user Ann Lee (@ann)", ORIGIN_WHEN, "Meet at noon.")
        )),
        "{said}"
    );

    deliver_fields(
        &bot,
        2,
        OWNER,
        json!({"photo": sizes, "caption": "Big news.", "forward_origin": channel}),
    );
    heard_answers(&bot, 2).await;
    let (said, pictures) = last_read(&m);
    assert!(
        said.ends_with(&crate::input::quote(
            "telegram channel News (@news)",
            ORIGIN_WHEN,
            "Big news."
        )),
        "{said}"
    );
    assert_eq!(pictures.len(), 1);

    deliver_fields(
        &bot,
        3,
        OWNER,
        json!({"text": "Hi there.", "forward_origin": hidden}),
    );
    heard_answers(&bot, 3).await;
    assert!(last_read(&m).0.contains("from: telegram user Bo\n"));

    let from = |who: &str| json!({"type": "forwarded", "from": who, "date": ORIGIN_WHEN});
    assert_eq!(
        kept_input(&db).await,
        [
            json!({"client": "telegram", "parts": [from("telegram user Ann Lee (@ann)")]}),
            json!({"client": "telegram", "parts": [from("telegram channel News (@news)"), {"type": "image"}]}),
            json!({"client": "telegram", "parts": [from("telegram user Bo")]}),
        ]
    );
    let outside: Vec<String> = db_col(
        &db,
        "SELECT native->'forwarded'->0->>'text' FROM talk.messages WHERE speaker = 'outside' ORDER BY message_id",
    )
    .await;
    assert_eq!(outside, ["Meet at noon.", "Big news.", "Hi there."]);
}

#[tokio::test]
async fn telegram_text_with_nothing_forwarded_reaches_the_model_as_it_did_before() {
    let (_db, m, core) = start_alpha("telegram_golden", rs! { says("Hello.") });
    let (url, bot) = start_bot().await;
    let _cl = start_tg(&url, &core, &scratch("telegram_golden"));
    deliver(&bot, 1, OWNER, crate::input::PLAIN);
    heard_answers(&bot, 1).await;
    let golden: Value = serde_json::from_str(crate::input::GOLDEN).unwrap();
    assert_eq!(crate::input::plain_request(&last_body(&m)), golden);
}

#[tokio::test]
async fn telegram_tells_the_owner_about_a_failed_file_and_never_the_token() {
    let (_db, m, core) = start_alpha("telegram_files_fail", rs! { says("Got it.") });
    let dir = scratch("telegram_files_fail");
    let (url, bot) = start_bot().await;
    let cl = start_tg(&url, &core, &dir);

    host(&bot, "torn", "photos/file_3.jpg", b"never whole", true);
    deliver_fields(
        &bot,
        1,
        OWNER,
        json!({"photo": [{"file_id": "torn", "width": 9, "height": 9}]}),
    );
    let heard = heard_answers(&bot, 1).await;
    assert!(heard[0].contains("error") && heard.len() == 1);
    for text in heard
        .iter()
        .chain([&fs::read_to_string(&cl.log).unwrap_or_default()])
    {
        lacks! { text; BOT_TOKEN, "synthetic-bot-token", "/file/" };
    }
    assert!(m.requests().is_empty());

    host(&bot, "small", "documents/file_4.bin", &[0xff; 12], false);
    deliver_fields(
        &bot,
        2,
        OWNER,
        json!({"document": {"file_id": "small", "file_name": "data.bin", "mime_type": "application/octet-stream", "file_size": 9 * 1024 * 1024}}),
    );
    assert!(heard_answers(&bot, 2).await[1] == "Got it.");
    has! { &last_read(&m).0; "--- Attached files ---\n- data.bin (application/octet-stream, 12 bytes)" };
    assert!(bot.lock().unwrap().downloads == ["photos/file_3.jpg", "documents/file_4.bin"]);
}

const FILM: usize = 8 * 1024 * 1024 + 1000;

fn film() -> Vec<u8> {
    (0..FILM).map(|i| (i * 7 % 251) as u8).collect()
}

fn deliver_film(bot: &Arc<Mutex<Bot>>, id: i64, bytes: &[u8]) {
    host(bot, "film", "documents/file_5.mp4", bytes, false);
    let document = json!({"file_id": "film", "file_name": "film.mp4", "mime_type": "video/mp4", "file_size": FILM});
    deliver_fields(
        bot,
        id,
        OWNER,
        json!({"document": document, "caption": "Watch this."}),
    );
}

fn left_in(tmp: &Path) -> Vec<String> {
    fs::read_dir(tmp)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn start_with_store(name: &str, replies: Vec<Reply>, address: &str) -> (Database, Magpie, Core) {
    let (db, m) = (alpha_db(name), Magpie::start(replies));
    let vars = [
        ("LINA_LARGE_FILES_KEY_ID", KEY_ID),
        ("LINA_LARGE_FILES_SECRET", SECRET),
    ];
    let core = Core::launch(&db, &m, &vars, &["--large-files", address]);
    (db, m, core)
}

#[tokio::test]
async fn telegram_sends_a_file_above_8_mib_to_the_large_file_store_once() {
    let fake = Fake::start().await;
    let (_db, m, core) = start_with_store(
        "telegram_large",
        rs! { says("Seen."), says("Seen again.") },
        &fake.address(),
    );
    let dir = scratch("telegram_large");
    let (url, bot) = start_bot().await;
    let cl = start_tg(&url, &core, &dir);
    let (bytes, sha) = (film(), format!("{:x}", Sha256::digest(film())));
    let key = ("files".to_owned(), sha.clone());

    deliver_film(&bot, 1, &bytes);
    let heard = heard_answers(&bot, 1).await;
    assert!(heard == ["Seen."]);
    assert!(fake.keys("files") == [sha.as_str()]);
    let (held, stamp) = fake.objects.lock().unwrap()[&key].clone();
    assert!(held == bytes);
    let said = last_read(&m).0;
    has! { &said; "Watch this.", "--- Attached files ---\n- film.mp4 (video/mp4, 8389608 bytes)" };
    let prefix = STANDARD.encode(&bytes[..48]);
    assert!(
        m.requests()
            .iter()
            .all(|r| !r.body.to_string().contains(&prefix))
    );
    for text in heard
        .iter()
        .chain([&fs::read_to_string(&cl.log).unwrap_or_default()])
    {
        lacks! { text; BOT_TOKEN, &fake.base, "X-Amz" };
    }
    assert!(left_in(&cl.tmp).is_empty());

    deliver_film(&bot, 2, &bytes);
    assert!(heard_answers(&bot, 2).await[1] == "Seen again.");
    assert!(fake.objects.lock().unwrap()[&key].1 == stamp);
    assert!(
        m.requests().len() == 2
            && last_read(&m)
                .0
                .contains("film.mp4 (video/mp4, 8389608 bytes)")
    );
    assert!(left_in(&cl.tmp).is_empty());
}

#[tokio::test]
async fn telegram_sends_a_file_above_8_mib_to_the_built_in_store_of_a_core_with_no_store_named() {
    let (_db, m, core) = start_alpha("telegram_built_in", rs! { says("Seen.") });
    let dir = scratch("telegram_built_in");
    let (url, bot) = start_bot().await;
    let cl = start_tg(&url, &core, &dir);
    let (bytes, sha) = (film(), format!("{:x}", Sha256::digest(film())));
    deliver_film(&bot, 1, &bytes);
    let heard = heard_answers(&bot, 1).await;
    assert!(heard == ["Seen."]);
    let kept = core.home.join("large-files/files").join(&sha);
    assert!(fs::read(&kept).unwrap() == bytes);
    let said = last_read(&m).0;
    has! { &said; "Watch this.", "--- Attached files ---\n- film.mp4 (video/mp4, 8389608 bytes)" };
    for text in heard
        .iter()
        .chain([&fs::read_to_string(&cl.log).unwrap_or_default()])
    {
        lacks! { text; BOT_TOKEN, "signature=" };
    }
    assert!(left_in(&cl.tmp).is_empty());
}

async fn refusing_store() -> (String, Arc<Mutex<Vec<String>>>) {
    async fn refuse(
        State(seen): State<Arc<Mutex<Vec<String>>>>,
        method: Method,
        uri: Uri,
    ) -> (StatusCode, String) {
        seen.lock().unwrap().push(method.to_string());
        match method {
            Method::HEAD => (StatusCode::NOT_FOUND, String::new()),
            Method::PUT => (StatusCode::FORBIDDEN, format!("refused {uri}")),
            _ => (StatusCode::METHOD_NOT_ALLOWED, String::new()),
        }
    }
    let seen = Arc::<Mutex<Vec<String>>>::default();
    let addr = serve(Router::new().fallback(refuse).with_state(Arc::clone(&seen))).await;
    (addr.to_string(), seen)
}

#[tokio::test]
async fn telegram_tells_the_owner_when_the_store_refuses_the_upload_and_never_the_address() {
    let (store, seen) = refusing_store().await;
    let (_db, m, core) =
        start_with_store("telegram_refused", vec![], &format!("http://{store}/files"));
    let dir = scratch("telegram_refused");
    let (url, bot) = start_bot().await;
    let cl = start_tg(&url, &core, &dir);
    deliver_film(&bot, 1, &film());
    let heard = heard_answers(&bot, 1).await;
    assert!(
        heard.len() == 1 && heard[0].contains("large-file store"),
        "{heard:?}"
    );
    assert!(seen.lock().unwrap().iter().any(|m| m == "PUT"));
    assert!(m.requests().is_empty());
    for text in heard
        .iter()
        .chain([&fs::read_to_string(&cl.log).unwrap_or_default()])
    {
        lacks! { text; BOT_TOKEN, &store, "X-Amz", "/files/" };
    }
    assert!(left_in(&cl.tmp).is_empty());
}
