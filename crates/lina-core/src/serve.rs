//! What `lina-core serve` serves under `/api/lina`: token check, shared state, views, events socket, and `Error`
//! refusals. Each domain lives in a file under `serve/`.

mod access;
mod app;
mod decisions;
mod desk;
mod devices;
mod forge;
mod gate;
mod items;
mod large_files;
mod magpie;
mod node;
mod push;
mod settings;
mod talk;
mod views;

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher as _},
    io,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State, rejection::BytesRejection, ws::WebSocketUpgrade},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq as _;
use tokio::{
    net::TcpListener,
    sync::{Mutex, Notify, broadcast},
    time::Instant,
};
use tokio_postgres::types::ToSql;
use url::form_urlencoded;
use uuid::Uuid;

use crate::{
    events,
    forge::Git,
    forge::sync::OutsideSync,
    large_files::LargeFiles,
    memory::refine,
    model::Magpie,
    permissions::{self, PairingId, secrets::Vault},
    removal,
    services::{AppTools, Services},
    store::{self, AgentId, OwnerStore, Store, StoreError, Transaction},
    talk::{run::Engine, running::Running, shells::Shells, steer::Steers},
};

/// Kills every engine that runs with its process group; `main` calls it as the core shuts down.
pub use crate::wire::pump::end_engines;
pub use gate::{HalfOwner, Origin, Owner};

const VERSION: u32 = 1;
type AppState = State<Arc<App>>;
type Res<T = Response> = Result<T, Refusal>;
type JsonRes<T = Value> = Result<Json<T>, Refusal>;

/// What `main` starts the core with. Fields are in name order, as [`App`]'s are.
pub struct Core {
    /// The built web app, served under `/app/`. Unset serves no app.
    pub app: Option<PathBuf>,
    pub cors: Option<Origin>,
    pub forge: Option<Git>,
    /// The outside host the Forge's branches are copied to. Unset copies them nowhere.
    pub forge_sync: Option<OutsideSync>,
    pub engine: PathBuf,
    /// Off is for tests: a core started so drives no goal.
    pub goal_driver: bool,
    pub hold: Duration,
    pub home: PathBuf,
    pub large_files: LargeFiles,
    pub lease: Duration,
    pub model: Magpie,
    pub owner: Owner,
    pub owner_store: OwnerStore,
    pub secrets: Option<Arc<Vault>>,
    pub spool: Option<PathBuf>,
    pub store: Store,
    pub ticket_life: Duration,
    pub tool_limit: Duration,
    pub token: String,
}

struct App {
    engine: Engine,
    hold: Duration,
    large_files: LargeFiles,
    lease: Duration,
    night: Notify,
    owner: Owner,
    owner_store: OwnerStore,
    push_key: Option<String>,
    services: Services,
    spool: Option<PathBuf>,
    /// When this core started. No silent run is taken before one lease after it.
    started: Instant,
    /// Agents the owner stopped; subscribed before reference expansion so stops never block on locks.
    stops: broadcast::Sender<AgentId>,
    tickets: Tickets,
    token: String,
    /// Turns waiting per conversation in `seq` order; entries exist exactly while their task lives.
    waiting: Mutex<talk::Queues>,
}

impl App {
    async fn shared<R>(
        &self,
        work: impl AsyncFnOnce(&Transaction<'_>) -> Result<R, StoreError>,
    ) -> Result<R, Refusal> {
        self.services
            .store
            .shared(work)
            .await
            .map_err(Refusal::store)
    }
    async fn scoped<R>(
        &self,
        agent: &AgentId,
        work: impl AsyncFnOnce(&Transaction<'_>) -> Result<R, StoreError>,
    ) -> Result<R, Refusal> {
        self.services
            .store
            .scoped(agent, work)
            .await
            .map_err(Refusal::store)
    }
    async fn shared_json(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Value>, Refusal> {
        self.shared(async |tx| {
            Ok(tx
                .query(sql, params)
                .await?
                .iter()
                .map(|r| r.get(0))
                .collect())
        })
        .await
    }
}

struct Refusal {
    status: StatusCode,
    code: &'static str,
    message: String,
}

macro_rules! refusal_ctors {
    ($($name:ident => $status:ident),* $(,)?) => {
        $(fn $name(code: &'static str, message: impl Into<String>) -> Self { Self::new(StatusCode::$status, code, message) })*
    };
}

impl Refusal {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
    refusal_ctors!(bad_request => BAD_REQUEST, not_found => NOT_FOUND, conflict => CONFLICT, unprocessable => UNPROCESSABLE_ENTITY, too_large => PAYLOAD_TOO_LARGE, unavailable => SERVICE_UNAVAILABLE);
    fn store(error: StoreError) -> Self {
        store::report(&error);
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "store_error",
            store::STORE_FAILED,
        )
    }
    fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "the session token is missing or wrong",
        )
    }
    fn unknown_agent(agent: &AgentId) -> Self {
        Self::not_found("unknown_agent", format!("no agent {}", agent.as_str()))
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({"error": {"code": self.code, "message": self.message}})),
        )
            .into_response()
    }
}

pub async fn serve(listener: TcpListener, mut core: Core) -> io::Result<()> {
    for agent in crate::world::folders::adopt(&core.home)? {
        eprintln!(
            "lina-core: moved {0}/profiles/{1} to {0}/agents/{1}",
            core.home.display(),
            agent
        );
    }
    // A crash can leave a forge call's clone behind, and no call is running yet.
    if let Some(forge) = &core.forge
        && let Err(error) = tokio::fs::remove_dir_all(&forge.scratch).await
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!("lina-core: emptying {}: {error}", forge.scratch.display());
    }
    if let Err(error) = core.large_files.clear_unfinished().await {
        eprintln!("lina-core: emptying the unfinished uploads: {error}");
    }
    let (cors, goal_driver, forge_sync) = (core.cors, core.goal_driver, core.forge_sync);
    let app_folder = core.app;
    let vapid = push::Vapid::from_env();
    let model = core.model.recording(core.store.clone());
    // Engine runs in its home when the agent has no workdir, so it must exist before the first turn.
    let home = core.home.join(crate::permissions::policy::ENGINE);
    std::fs::create_dir_all(&home)?;
    let app = Arc::new(App {
        engine: Engine {
            program: core.engine,
            home,
        },
        hold: core.hold,
        large_files: core.large_files,
        lease: core.lease,
        night: Notify::new(),
        owner: core.owner,
        owner_store: core.owner_store,
        push_key: vapid.as_ref().map(|v| v.public.clone()),
        services: Services {
            app_tools: AppTools::All,
            embed: model.embedding(),
            forge: core.forge.map(Arc::new),
            home: core.home,
            model,
            refine: Notify::new(),
            running: Running::default(),
            secrets: core.secrets,
            shells: Shells::default(),
            steers: Steers::default(),
            store: core.store,
            tool_limit: core.tool_limit,
        },
        spool: core.spool,
        started: Instant::now(),
        stops: broadcast::Sender::new(talk::STOPS),
        tickets: Tickets::new(core.ticket_life),
        token: core.token,
        waiting: Mutex::default(),
    });
    // One token layer over `/api/lina` so a route added later cannot miss the token check.
    let mut api = Router::new()
        .merge(decisions::routes())
        .merge(desk::routes())
        .merge(views::routes())
        .merge(access::routes())
        .merge(devices::routes())
        .merge(forge::routes())
        .route("/events/ticket", post(issue_ticket))
        .route("/events", get(changes))
        .merge(items::routes())
        .merge(magpie::routes())
        .merge(push::routes())
        .merge(settings::routes())
        .merge(talk::routes())
        .layer(DefaultBodyLimit::max(talk::MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&app),
            require_token,
        ));
    // Outside the token layer, so a preflight returns before that gate. Unset adds no layer.
    if let Some(origin) = cors {
        api = api.layer(middleware::from_fn_with_state(origin, gate::cors_layer));
    }
    let mut router = Router::new()
        .nest("/api/lina", api)
        // Beside `/api/lina`: nodes use a node token, and `/pair` trades a pairing code before having one.
        .nest(
            "/api/lina/node",
            node::routes().merge(large_files::routes()),
        )
        .route("/api/lina/pair", post(devices::pair))
        .merge(large_files::signed_routes())
        .with_state(Arc::clone(&app));
    if let Some(folder) = app_folder {
        router = router.merge(app::routes(folder));
    }
    if let Some(vapid) = vapid {
        tokio::spawn(push::sender(Arc::clone(&app), vapid));
    }
    if goal_driver {
        tokio::spawn(talk::goals(Arc::clone(&app)));
    } else {
        eprintln!("lina-core: the goal driver is off; no goal is driven");
    }
    if app.services.forge.is_some() {
        tokio::spawn(desk::committing(Arc::clone(&app), forge_sync));
        tokio::spawn(desk::indexing(Arc::clone(&app)));
    }
    let refining = Arc::clone(&app);
    tokio::spawn(async move { refine::run(&refining.services, &refining.night).await });
    let removing = Arc::clone(&app);
    tokio::spawn(async move {
        let s = &removing.services;
        removal::daily(&s.store, &s.home, s.forge.as_deref(), &removing.large_files).await;
    });
    tokio::spawn(talk::routines(app));
    // The gate checks the direct peer, so each request carries the address it came from.
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
}

#[derive(Clone, Copy)]
enum Caller {
    App,
    Paired(PairingId),
}

/// Looked up on every call so a revoked device token is refused on the next request.
async fn admits(app: &App, token: Option<&[u8]>) -> Result<Option<Caller>, StoreError> {
    if bool::from(token.unwrap_or_default().ct_eq(app.token.as_bytes())) {
        return Ok(Some(Caller::App));
    }
    let Some(token) = token.and_then(|t| str::from_utf8(t).ok()) else {
        return Ok(None);
    };
    Ok(app
        .services
        .store
        .shared(async |tx| permissions::pairing_by_token(tx, token).await)
        .await?
        .map(Caller::Paired))
}

fn query(uri: &Uri, name: &str) -> Option<String> {
    form_urlencoded::parse(uri.query()?.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// Token gate over `/api/lina` (`/` already stripped). Browsers cannot set headers on WebSocket upgrades, so `/events`
/// also admits a one-time `?ticket=` checked before upgrading.
async fn require_token(State(app): AppState, mut request: Request, next: Next) -> Response {
    let ticket = (request.uri().path() == "/events")
        .then(|| query(request.uri(), "ticket"))
        .flatten();
    let token = request
        .headers()
        .get("x-lina-token")
        .map(HeaderValue::as_bytes);
    match admits(&app, token).await {
        Ok(Some(caller)) => {
            request.extensions_mut().insert(caller);
            next.run(request).await
        }
        Ok(None) if app.tickets.redeem(ticket.as_deref()).await => next.run(request).await,
        Ok(None) => Refusal::unauthorized().into_response(),
        Err(error) => Refusal::store(error).into_response(),
    }
}

fn parse_uuid(id: &str, err: fn() -> Refusal) -> Result<Uuid, Refusal> {
    Uuid::parse_str(id).map_err(|_| err())
}
fn json_body<T: DeserializeOwned>(body: Result<Bytes, BytesRejection>) -> Option<T> {
    Json::from_bytes(&body.ok()?).ok().map(|Json(v)| v)
}
fn json_field(body: Result<Bytes, BytesRejection>, name: &str) -> Option<String> {
    json_body::<Map<String, Value>>(body)?
        .get(name)?
        .as_str()
        .map(str::to_owned)
}
fn json_trimmed(body: Result<Bytes, BytesRejection>, name: &str) -> Option<String> {
    json_field(body, name)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
fn mint() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the system random source");
    hex(&bytes)
}
fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn stamped(fields: Value) -> Value {
    let mut view = json!({"version": VERSION, "at": now()});
    if let (Some(view), Value::Object(fields)) = (view.as_object_mut(), fields) {
        view.extend(fields);
    }
    view
}

fn etag_hash<T: Hash + ?Sized>(value: &T) -> String {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    format!("\"{:016x}\"", hasher.finish())
}

fn holds(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|held| held.as_bytes() == etag.as_bytes())
}

fn tagged_bytes(
    headers: &HeaderMap,
    etag: String,
    media: &'static str,
    body: Vec<u8>,
    cache: Option<&'static str>,
) -> Response {
    let mut res = if holds(headers, &etag) {
        (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response()
    } else {
        (
            [
                (header::CONTENT_TYPE, media.to_owned()),
                (header::ETAG, etag),
            ],
            body,
        )
            .into_response()
    };
    if let Some(cache) = cache {
        res.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    }
    res
}

fn tagged_json(headers: &HeaderMap, body: &Value, strip_at: bool) -> Response {
    let raw = body.to_string();
    let etag = if strip_at {
        let mut stripped = body.clone();
        if let Some(fields) = stripped.as_object_mut() {
            fields.remove("at");
        }
        etag_hash(&stripped.to_string())
    } else {
        etag_hash(&raw)
    };
    tagged_bytes(headers, etag, "application/json", raw.into_bytes(), None)
}

fn tagged(headers: &HeaderMap, body: &Value) -> Response {
    tagged_json(headers, body, false)
}
fn tagged_stamped(headers: &HeaderMap, fields: Value) -> Response {
    tagged_json(headers, &stamped(fields), true)
}

struct Ticket {
    expires: Instant,
    pairing: Option<PairingId>,
}
struct Tickets {
    life: Duration,
    open: Mutex<HashMap<String, Ticket>>,
}
#[derive(Serialize)]
struct IssuedTicket {
    ticket: String,
    expires_in: u64,
}

impl Tickets {
    fn new(life: Duration) -> Self {
        Self {
            life,
            open: Mutex::default(),
        }
    }

    async fn issue(&self, pairing: Option<PairingId>) -> IssuedTicket {
        let ticket = mint();
        let mut open = self.open.lock().await;
        let now = Instant::now();
        // Drop unredeemed tickets so they do not accumulate until restart.
        open.retain(|_, entry| now < entry.expires);
        open.insert(
            ticket.clone(),
            Ticket {
                expires: now + self.life,
                pairing,
            },
        );
        IssuedTicket {
            ticket,
            expires_in: self.life.as_secs(),
        }
    }

    async fn redeem(&self, ticket: Option<&str>) -> bool {
        let Some(ticket) = ticket else { return false };
        matches!(self.open.lock().await.remove(ticket), Some(entry) if Instant::now() < entry.expires)
    }

    async fn revoke(&self, pairing: PairingId) {
        self.open
            .lock()
            .await
            .retain(|_, entry| entry.pairing != Some(pairing));
    }
}

async fn issue_ticket(
    State(app): AppState,
    Extension(caller): Extension<Caller>,
) -> Json<IssuedTicket> {
    let pairing = match caller {
        Caller::App => None,
        Caller::Paired(id) => Some(id),
    };
    Json(app.tickets.issue(pairing).await)
}

async fn changes(State(app): AppState, uri: Uri, upgrade: WebSocketUpgrade) -> Response {
    let since = query(&uri, "since");
    upgrade.on_upgrade(async move |socket| events::stream(socket, &app.services.store, since).await)
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    #[tokio::test]
    async fn revoking_a_pairing_drops_its_pending_tickets_and_keeps_others() {
        let tickets = Tickets::new(Duration::from_secs(60));
        let (first, second) = (PairingId(Uuid::new_v4()), PairingId(Uuid::new_v4()));
        let (t1, t2, t_app) = (
            tickets.issue(Some(first)).await.ticket,
            tickets.issue(Some(second)).await.ticket,
            tickets.issue(None).await.ticket,
        );
        tickets.revoke(first).await;
        assert!(!tickets.redeem(Some(&t1)).await);
        assert!(tickets.redeem(Some(&t2)).await);
        assert!(!tickets.redeem(Some(&t2)).await);
        assert!(tickets.redeem(Some(&t_app)).await);
    }
}
