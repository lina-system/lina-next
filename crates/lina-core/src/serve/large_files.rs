//! Large-file routes and helpers shared by Desk and node artifact paths, and the signed paths that stream the
//! built-in store (docs/core/storage.md).

use std::io::{self, SeekFrom};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{Stream, StreamExt, stream};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use uuid::Uuid;

use super::desk::media_type;
use super::node::{Machine, invalid_name, stale_claim};
use super::{App, AppState, JsonRes, Refusal, Res};
use crate::artifacts;
use crate::goals::{self, Claim, RunId};
use crate::large_files::{
    Bucket, BuiltIn, Denied, For, LARGEST, LargeFiles, LargeFilesError, POINTER_LIMIT, STREAMED,
    Sha256, TakeError, Transfer,
};

const LARGE_FILE: &str = "application/vnd.lina.large-file+json";
/// How much of an oversized body is drained before responding so the sender sees the refusal, not a reset.
const DRAINED: usize = 64 * 1024 * 1024;
const CHUNK: u64 = 1024 * 1024;

#[derive(Deserialize)]
pub(super) struct Ask {
    pub(super) sha256: Sha256,
    pub(super) size: u64,
}

pub(super) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/runs/{run}/large-artifacts/{*name}", post(ask))
        .route("/large-files/{sha256}", get(download))
}

pub(super) fn signed_routes() -> Router<Arc<App>> {
    Router::new().route(
        &format!("{STREAMED}{{bucket}}/{{sha256}}"),
        get(transfer).put(transfer),
    )
}

pub(super) fn pointer_as_file() -> Refusal {
    Refusal::unprocessable(
        "pointer_as_file",
        "the body is a large-file pointer, which only the core writes",
    )
}

pub(super) fn header_claim(headers: &HeaderMap) -> Result<Claim, Refusal> {
    headers
        .get("x-lina-claim")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .map(Claim)
        .ok_or_else(stale_claim)
}

async fn drain<E>(body: &mut (impl Stream<Item = Result<Bytes, E>> + Unpin), mut left: usize) {
    while left > 0
        && let Some(Ok(chunk)) = body.next().await
    {
        left = left.saturating_sub(chunk.len());
    }
}

pub(super) struct FileBody(pub(super) Bytes);

impl FromRequest<Arc<App>> for FileBody {
    type Rejection = Response;

    async fn from_request(request: Request, _: &Arc<App>) -> Result<Self, Response> {
        let mut body = request.into_body().into_data_stream();
        let (mut bytes, mut read) = (Vec::new(), 0);
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
            read += chunk.len();
            if read > DRAINED {
                break;
            }
            if read <= POINTER_LIMIT as usize {
                bytes.extend_from_slice(&chunk);
            }
        }
        if read > POINTER_LIMIT as usize {
            return Err(Refusal::too_large(
                "large_file",
                "a file over 8 MiB goes to the large-file store",
            )
            .into_response());
        }
        Ok(Self(bytes.into()))
    }
}

pub(super) fn size_mismatch() -> Refusal {
    Refusal::unprocessable(
        "size_mismatch",
        "an object already exists at that sha256 with a different size",
    )
}

pub(super) fn unreachable() -> Refusal {
    Refusal::new(
        StatusCode::BAD_GATEWAY,
        "large_files_error",
        "the large-file store cannot be reached",
    )
}

pub(super) fn store_for(app: &App, size: u64) -> Result<&LargeFiles, Refusal> {
    if size <= POINTER_LIMIT {
        return Err(Refusal::unprocessable(
            "small_file",
            "a file of 8 MiB or less is sent to the core",
        ));
    }
    if size > LARGEST {
        return Err(Refusal::too_large(
            "too_large",
            "a large file is at most 5 GiB",
        ));
    }
    Ok(&app.large_files)
}

/// Checks whether the store already holds `ask`, or answers `202` with a signed upload.
pub(super) async fn check_or_upload(
    large_files: &LargeFiles,
    bucket: Bucket,
    ask: &Ask,
    for_who: For,
    path: &str,
) -> Result<Option<Response>, Refusal> {
    let held = large_files
        .holds(bucket, &ask.sha256, ask.size)
        .await
        .map_err(|error| match error {
            LargeFilesError::SizeMismatch => size_mismatch(),
            _ => {
                eprintln!("lina-core: the large-file store: {error}");
                unreachable()
            }
        })?;
    if held {
        return Ok(None);
    }
    let upload = large_files.upload(for_who, bucket, &ask.sha256, ask.size, media_type(path));
    let headers: Map<String, Value> = upload
        .headers
        .into_iter()
        .map(|(k, v)| (k.to_owned(), Value::String(v)))
        .collect();
    let body = json!({"url": upload.url, "headers": headers, "expires_at": upload.expires_at});
    Ok(Some((StatusCode::ACCEPTED, Json(body)).into_response()))
}

pub(super) fn stored(sha256: &[u8]) -> Sha256 {
    Sha256(sha256.try_into().expect("a stored sha256 is 32 bytes"))
}

async fn ask(
    State(app): AppState,
    Machine(_machine): Machine,
    Path((run, name)): Path<(Uuid, String)>,
    headers: HeaderMap,
    Json(ask): Json<Ask>,
) -> Res {
    if !artifacts::valid(&name) {
        return Err(invalid_name());
    }
    let large_files = store_for(&app, ask.size)?;
    let (run, claim) = (RunId(run), header_claim(&headers)?);
    if !app
        .shared(async |tx| goals::artifact_claim_holds(tx, run, claim).await)
        .await?
    {
        return Err(stale_claim());
    }
    let _pin = large_files.using(ask.sha256).await;
    if let Some(answer) =
        check_or_upload(large_files, Bucket::Files, &ask, For::Machine, &name).await?
    {
        return Ok(answer);
    }
    let size = ask.size.cast_signed();
    if !app
        .shared(async |tx| {
            goals::artifact_add(tx, run, Some(claim), &name, &ask.sha256.0, size, true).await
        })
        .await?
    {
        return Err(stale_claim());
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Signed GET for a node reading a pointer; restricted to `Bucket::Files` so brain objects stay unreachable.
async fn download(
    State(app): AppState,
    Machine(_machine): Machine,
    Path(sha256): Path<Sha256>,
) -> JsonRes {
    let download = app.large_files.download(
        For::Machine,
        Bucket::Files,
        &sha256,
        "application/octet-stream",
    );
    Ok(Json(
        json!({"url": download.url, "expires_at": download.expires_at}),
    ))
}

pub(super) fn large_artifact(app: &App, name: &str, sha256: &[u8], size: i64) -> Res {
    let (sha256, size) = (stored(sha256), size.cast_unsigned());
    large_answer(app, Bucket::Files, name, &sha256, size)
}

pub(super) fn large_answer(
    app: &App,
    bucket: Bucket,
    path: &str,
    sha256: &Sha256,
    size: u64,
) -> Res {
    let download = app
        .large_files
        .download(For::App, bucket, sha256, media_type(path));
    let body = json!({
        "sha256": sha256.to_string(), "size": size,
        "url": download.url, "expires_at": download.expires_at,
    });
    Ok(([(header::CONTENT_TYPE, LARGE_FILE)], body.to_string()).into_response())
}

fn admitted<'a>(
    large_files: &'a LargeFiles,
    method: &Method,
    (bucket, sha256): &(String, Sha256),
    uri: &Uri,
) -> Result<(&'a BuiltIn, Bucket, Transfer), Refusal> {
    let refused = |code, message| Refusal::new(StatusCode::FORBIDDEN, code, message);
    let not_signed = || {
        refused(
            "address_refused",
            "the core did not sign this address for this request",
        )
    };
    let built_in = large_files.streamed().ok_or_else(not_signed)?;
    let bucket = Bucket::of_folder(bucket).ok_or_else(not_signed)?;
    let query = uri.query().unwrap_or_default();
    match built_in.admits(method.as_str(), bucket, sha256, query) {
        Ok(admitted) => Ok((built_in, bucket, admitted)),
        Err(Denied::Signature) => Err(not_signed()),
        Err(Denied::Expired) => Err(refused(
            "address_expired",
            "this address has expired; ask the core for a new one",
        )),
    }
}

fn folder_failed(error: &io::Error) -> Refusal {
    eprintln!("lina-core: the large-file store: {error}");
    unreachable()
}

/// What a `Range` header asks of a file. A header this does not read (several ranges, another unit) asks for the whole.
#[derive(Debug, PartialEq, Eq)]
enum Span {
    Whole,
    Part { first: u64, length: u64 },
    PastEnd,
}

fn span(headers: &HeaderMap, size: u64) -> Span {
    let asked = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| v.split_once('-'));
    let ends = match asked {
        Some(("", suffix)) => suffix
            .parse::<u64>()
            .ok()
            .map(|suffix| (size.saturating_sub(suffix), size)),
        Some((first, "")) => first.parse().ok().map(|first| (first, size)),
        Some((first, last)) => first
            .parse()
            .ok()
            .zip(last.parse::<u64>().ok())
            .map(|(first, last)| (first, last.saturating_add(1).min(size))),
        None => None,
    };
    match ends {
        None => Span::Whole,
        Some((first, end)) if first < end => Span::Part {
            first,
            length: end - first,
        },
        Some(_) => Span::PastEnd,
    }
}

async fn transfer(
    State(app): AppState,
    Path(object): Path<(String, Sha256)>,
    method: Method,
    uri: Uri,
    request: Request,
) -> Res {
    let (built_in, bucket, admitted) = admitted(&app.large_files, &method, &object, &uri)?;
    let sha256 = &object.1;
    match admitted {
        Transfer::Get { media_type } => {
            send(built_in, bucket, sha256, media_type, request.headers()).await
        }
        Transfer::Put { size } => take(built_in, bucket, sha256, size, request).await,
    }
}

/// Uploaded bytes are served on the core's own origin, so the answer is sandboxed and never sniffed: a browser that
/// opens it runs nothing from it.
async fn send(
    built_in: &BuiltIn,
    bucket: Bucket,
    sha256: &Sha256,
    media_type: String,
    headers: &HeaderMap,
) -> Res {
    let Some((mut file, size)) = built_in
        .open(bucket, sha256)
        .await
        .map_err(|e| folder_failed(&e))?
    else {
        return Err(Refusal::not_found(
            "no_object",
            "the large-file store does not hold this file",
        ));
    };
    let (first, length, part) = match span(headers, size) {
        Span::Whole => (0, size, false),
        Span::Part { first, length } => (first, length, true),
        Span::PastEnd => {
            let past = [(header::CONTENT_RANGE, format!("bytes */{size}"))];
            return Ok((StatusCode::RANGE_NOT_SATISFIABLE, past).into_response());
        }
    };
    file.seek(SeekFrom::Start(first))
        .await
        .map_err(|e| folder_failed(&e))?;
    let chunks = stream::try_unfold((file, length), |(mut file, left)| async move {
        if left == 0 {
            return Ok(None);
        }
        let mut chunk = vec![0; left.min(CHUNK) as usize];
        let read = file.read(&mut chunk).await?;
        if read == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        chunk.truncate(read);
        Ok(Some((Bytes::from(chunk), (file, left - read as u64))))
    });
    let mut answer = Response::new(Body::from_stream(chunks));
    let mut set = |name, value: String| {
        let value = value.parse().expect("a header value the core wrote");
        answer.headers_mut().insert(name, value);
    };
    set(header::CONTENT_TYPE, media_type);
    set(header::CONTENT_LENGTH, length.to_string());
    set(header::ACCEPT_RANGES, "bytes".into());
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff".into());
    set(header::CONTENT_SECURITY_POLICY, "sandbox".into());
    if part {
        let last = first + length - 1;
        set(
            header::CONTENT_RANGE,
            format!("bytes {first}-{last}/{size}"),
        );
        *answer.status_mut() = StatusCode::PARTIAL_CONTENT;
    }
    Ok(answer)
}

async fn take(
    built_in: &BuiltIn,
    bucket: Bucket,
    sha256: &Sha256,
    size: u64,
    request: Request,
) -> Res {
    let mut body = request.into_body().into_data_stream();
    match built_in.take(bucket, sha256, size, &mut body).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(TakeError::Differs) => {
            drain(&mut body, DRAINED).await;
            Err(Refusal::unprocessable(
                "hash_mismatch",
                "the bytes are not the size and sha256 this address was signed for",
            ))
        }
        Err(TakeError::Interrupted) => Err(Refusal::bad_request(
            "interrupted",
            "the upload stopped before its end",
        )),
        Err(TakeError::Folder(error)) => Err(folder_failed(&error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_is_one_part_of_the_file_or_the_whole_of_it() {
        let asked = |range: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::RANGE, range.parse().unwrap());
            span(&headers, 100)
        };
        assert_eq!(span(&HeaderMap::new(), 100), Span::Whole);
        let part = |first, length| Span::Part { first, length };
        for (range, asks) in [
            ("bytes=0-9", part(0, 10)),
            ("bytes=90-", part(90, 10)),
            ("bytes=-30", part(70, 30)),
            ("bytes=-500", part(0, 100)),
            ("bytes=95-500", part(95, 5)),
            ("bytes=99-99", part(99, 1)),
            ("bytes=100-", Span::PastEnd),
            ("bytes=20-10", Span::PastEnd),
            ("bytes=-0", Span::PastEnd),
            ("bytes=0-1,5-6", Span::Whole),
            ("lines=0-9", Span::Whole),
        ] {
            assert_eq!(asked(range), asks, "{range}");
        }
    }

    #[test]
    fn a_signed_path_is_refused_when_its_address_expired_or_is_not_what_the_core_signed() {
        const SHA: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        let large_files = LargeFiles::built_in("/no-large-files".into());
        let (built_in, sha256) = (large_files.streamed().unwrap(), SHA.parse().unwrap());
        let object = ("files".to_owned(), sha256);
        let answer = |method: Method, address: &str| {
            let uri: Uri = address.parse().unwrap();
            admitted(&large_files, &method, &object, &uri)
                .map(|(_, bucket, admitted)| (bucket, admitted))
                .map_err(|refusal| (refusal.status, refusal.code))
        };
        let film = || Transfer::Get {
            media_type: "video/mp4".to_owned(),
        };
        let signed = |at| built_in.address(Bucket::Files, &sha256, &film(), at);
        let now = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now());
        assert_eq!(
            answer(Method::GET, &signed(now)),
            Ok((Bucket::Files, film()))
        );
        let expired = signed(now - crate::large_files::ADDRESS_LIFE);
        assert_eq!(
            answer(Method::GET, &expired),
            Err((StatusCode::FORBIDDEN, "address_expired"))
        );
        for (method, address) in [
            (Method::PUT, signed(now)),
            (Method::HEAD, signed(now)),
            (Method::GET, signed(now).replace("mp4", "html")),
            (Method::GET, format!("/api/lina/large-files/files/{SHA}")),
        ] {
            assert_eq!(
                answer(method, &address),
                Err((StatusCode::FORBIDDEN, "address_refused")),
                "{address}"
            );
        }
        let brain = ("brain".to_owned(), sha256);
        let uri: Uri = signed(now).parse().unwrap();
        assert!(admitted(&large_files, &Method::GET, &brain, &uri).is_err());
        let s3 = LargeFiles::new(
            crate::large_files::Address::parse("http://127.0.0.1:9/files").unwrap(),
            None,
            "us-east-1",
            "id".into(),
            "secret".into(),
        );
        assert!(admitted(&s3, &Method::GET, &object, &uri).is_err());
    }

    #[tokio::test]
    async fn no_reference_is_recorded_to_an_object_whose_name_cannot_be_put_on_disk() {
        use sha2_0_11::Digest as _;
        use std::os::unix::fs::PermissionsExt as _;
        let home = std::env::temp_dir().join(format!("lina-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let files = home.join("large-files/files");
        std::fs::create_dir_all(&files).unwrap();
        let film = b"a film a stopped core left";
        let ask = Ask {
            sha256: Sha256(sha2_0_11::Sha256::digest(film).into()),
            size: film.len() as u64,
        };
        std::fs::write(files.join(ask.sha256.to_string()), film).unwrap();
        let large_files = LargeFiles::built_in(home.join("large-files"));
        let asked = async || {
            check_or_upload(&large_files, Bucket::Files, &ask, For::Machine, "film.mp4")
                .await
                .map(|upload| upload.map(|answer| answer.status()))
                .map_err(|refusal| refusal.code)
        };
        // A folder that cannot be opened cannot be synced.
        let home_mode = |mode| {
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        home_mode(0o300);
        let unsynced = asked().await;
        home_mode(0o700);
        assert_eq!(unsynced, Err("large_files_error"));
        assert_eq!(
            asked().await,
            Ok(None),
            "held: the caller records the reference"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }
}
