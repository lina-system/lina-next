mod data_report;
mod read_back;
mod storage_backup;
mod storage_check;

use std::error::Error as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use std::{env, iter};

use deadpool_postgres::ClientWrapper;
use lina_core::forge::Git;
use lina_core::forge::sync::OutsideSync;
use lina_core::large_files::{self, Address, LargeFiles};
use lina_core::memory::keep::{self, KeepError};
use lina_core::memory::people::{self, PeopleError};
use lina_core::model::Magpie;
use lina_core::nodes;
use lina_core::permissions::secrets::{Account, Op, Secret, Secrets as _, SecretsError, Vault};
use lina_core::scheduler::RoutineChange;
use lina_core::scheduler::cron::{self as routine, RoutineError};
use lina_core::serve::{Core, Origin, Owner};
use lina_core::store::{AgentId, CoreLock, OwnerStore, Store, StoreError};
use lina_core::voice::{self, VoiceError};
use lina_core::wire::{before, lines};
use lina_core::world::agent;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinHandle;
use tokio_postgres::{Client, Config, NoTls};
use uuid::Uuid;

const USAGE: &str = "usage: lina-core --version
       lina-core migrate
       lina-core agent list
       lina-core agent set <agent> [--model <name>] [--reasoning-effort <effort>] [--persona <text>]
                               [--display-name <text>] [--specialty <text>] [--timezone <zone>]
                               [--workdir <absolute path>] [--role <role>] [--color <#rrggbb>]
                               [--mcp-servers <name,name>]
       lina-core data lines
       lina-core data read-back --engine <lina-engine>
       lina-core data report <file> [--before <report>]
       lina-core keep <spool file>
       lina-core keep channels <export file>
       lina-core keep channels leave-out <channel> <account> <room>
       lina-core keep channels pass <channel> <machine> <at> <messages>
       lina-core keep channels failed <channel> <machine> <at> <code>
       lina-core keep channels held <channel> <machine>
       lina-core keep channels lift <channel> <machine>
       lina-core person show
       lina-core person set [--lina-agent <id>] [--watch-agent <id>] [--name <text>]
       lina-core routine set <agent> <name> [--cron <expr>] [--zone <zone>] [--prompt <text>]
                                             [--state on|off]
       lina-core roster answer <pair> same|different|later
       lina-core roster split <channel> <account>
       lina-core node invite <name> --keeper <agent> --core <url>
       lina-core secrets check --secrets <vault>
       lina-core turn failure <turn-id>
       lina-core serve --listen <addr> --engine <lina-engine> [--cors-origin <origin>]
                       [--app <web app folder>] [--forge <git url with {repo}>]
                       [--forge-sync <outside git url with {repo}>] [--forge-sync-repos <a,b>] [--goal-driver on|off] [--hold <seconds>] [--large-files <S3 endpoint url>/<bucket>]
                       [--large-files-app <url>/<bucket>] [--large-files-region <name>] [--lease <seconds>]
                       [--owner-devices <a,b>] [--owner-login <login>]
                       [--secrets <vault>] [--spool <spool file>] [--tailscale <command>]
                       [--ticket-life <seconds>] [--tool-limit <seconds>]
       lina-core storage backup <folder> --forge <git url with {repo}> [--keep <days>] [--store-container <name>]
       lina-core storage check --forge <git url with {repo}> [--large-files <S3 endpoint url>/<bucket>]
                               [--large-files-region <name>] [--snapshot <name>]
       lina-core voice check --engine <lina-engine> [--transcripts] [--secrets <vault>] <set folder> <output folder> [--all-tools on|off]";

const DEFAULT_LARGE_FILES_REGION: &str = "us-east-1";
const DEFAULT_TOOL_LIMIT: Duration = Duration::from_secs(60);
const MIGRATIONS: &[(&str, &str, &str)] = &include!(concat!(env!("OUT_DIR"), "/migrations.rs"));

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{USAGE}")]
    Usage,
    #[error("LINA_STORE_OWNER_DSN must be set to a PostgreSQL connection string")]
    OwnerDsn,
    #[error("could not connect to the store")]
    Connect,
    #[error("--app {0} has no index.html")]
    NoApp(String),
    #[error("no agent has the id {0}")]
    NoAgent(String),
    #[error("no failed turn has the id {0}")]
    NoFailedTurn(String),
    #[error("a node named {0} has already joined")]
    NodeJoined(String),
    #[error("{0} must be set")]
    Unset(&'static str),
    #[error("{0}")]
    Model(String),
    #[error(
        "migration {0} is numbered below {1}, the highest this store has applied; renumber it above every migration on dev"
    )]
    MigrationBelow(&'static str, String),
    #[error("{0}")]
    Storage(String),
    #[error("the check found rows or pointers with nothing behind them")]
    CheckFound,
    #[error(transparent)]
    Keep(#[from] KeepError),
    #[error(transparent)]
    People(#[from] PeopleError),
    #[error(transparent)]
    Agent(#[from] agent::SetError),
    #[error(transparent)]
    Postgres(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Routine(#[from] RoutineError),
    #[error(transparent)]
    Secrets(#[from] SecretsError),
    #[error(transparent)]
    Voice(#[from] VoiceError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    HalfOwner(#[from] lina_core::serve::HalfOwner),
    #[error(transparent)]
    HalfSync(#[from] lina_core::forge::sync::HalfSync),
}

fn owner_config() -> Result<Config, Error> {
    let dsn = env::var("LINA_STORE_OWNER_DSN").map_err(|_| Error::OwnerDsn)?;
    let mut cfg: Config = dsn.trim().parse().map_err(|_| Error::OwnerDsn)?;
    cfg.connect_timeout(Duration::from_secs(10));
    Ok(cfg)
}

async fn pg_connect(mut cfg: Config) -> Result<(Client, JoinHandle<()>), Error> {
    cfg.connect_timeout(Duration::from_secs(10));
    let (client, conn) = cfg.connect(NoTls).await.map_err(|_| Error::Connect)?;
    Ok((
        client,
        tokio::spawn(async {
            let _ = conn.await;
        }),
    ))
}

async fn owner_client() -> Result<Client, Error> {
    Ok(pg_connect(owner_config()?).await?.0)
}
async fn owner_store() -> Result<ClientWrapper, Error> {
    let (c, t) = pg_connect(owner_config()?).await?;
    Ok(ClientWrapper::new(c, t))
}

async fn query_strings(client: &Client, sql: &str) -> Result<Vec<String>, Error> {
    Ok(client
        .query(sql, &[])
        .await?
        .into_iter()
        .map(|r| r.get(0))
        .collect())
}

async fn area_repos(client: &Client) -> Result<(Vec<String>, Vec<String>), Error> {
    let current = query_strings(
        client,
        "SELECT DISTINCT area FROM goals.goals WHERE area IS NOT NULL",
    )
    .await?;
    Ok((
        current,
        query_strings(client, lina_core::goals::AREA_REPOS).await?,
    ))
}

fn required(name: &'static str) -> Result<String, Error> {
    env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or(Error::Unset(name))
}

fn parse_pairs<'a>(
    flags: &[&'a str],
    mut f: impl FnMut(&'a str, &'a str) -> Result<(), Error>,
) -> Result<(), Error> {
    for pair in flags.chunks(2) {
        let &[flag, value] = pair else {
            return Err(Error::Usage);
        };
        f(flag, value)?;
    }
    Ok(())
}

fn switch(value: &str) -> Result<bool, Error> {
    match value {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(Error::Usage),
    }
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn large_files(
    address: Option<Address>,
    app: Option<Address>,
    region: &str,
    home: &Path,
) -> Result<LargeFiles, Error> {
    let Some(addr) = address else {
        return Ok(LargeFiles::built_in(home.join(large_files::FOLDER)));
    };
    Ok(LargeFiles::new(
        addr,
        app,
        region,
        required("LINA_LARGE_FILES_KEY_ID")?,
        required("LINA_LARGE_FILES_SECRET")?,
    ))
}

fn magpie() -> Result<Magpie, Error> {
    let key = required("MAGPIE_API_KEY")?;
    let url = env::var("MAGPIE_BASE_URL").unwrap_or_else(|_| "http://127.0.0.1:3425/v1".into());
    let m = Magpie::new(&url, &key).map_err(|e| Error::Model(e.into_message()))?;
    Ok(match env::var("LINA_EMBEDDING_MODEL") {
        Ok(e) => m.with_embedding_model(e),
        Err(_) => m,
    })
}

async fn levels() -> agent::Levels {
    let Ok(m) = magpie() else {
        return agent::Levels::default();
    };
    m.read("/models")
        .await
        .map_or_else(|_| agent::Levels::default(), |l| agent::Levels::read(&l))
}

fn home() -> Result<PathBuf, Error> {
    env::var_os("LINA_HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|h| h.join(".lina")))
        .ok_or(Error::Unset("LINA_HOME"))
}

fn names(list: &str) -> Vec<String> {
    list.split(',')
        .map(|n| n.trim().to_lowercase())
        .filter(|n| !n.is_empty())
        .collect()
}

fn account(vault: Option<&str>, token: Option<String>) -> Result<Account, &'static str> {
    match (vault, token.filter(|t| !t.is_empty())) {
        (None, _) => Err("lina-core: no --secrets: every secrets operation answers secrets_off"),
        (Some(_), None) => {
            Err("lina-core: no LINA_SECRETS_TOKEN: every secrets operation answers secrets_off")
        }
        (Some(v), Some(t)) => Ok(Account {
            vault: v.to_owned(),
            token: Secret::from(t),
        }),
    }
}

async fn set_agent(tx: &tokio_postgres::Transaction<'_>, agent: &str) -> Result<(), Error> {
    tx.query_one("SELECT set_config('lina.agent_id', $1, true)", &[&agent])
        .await?;
    Ok(())
}

fn op(account: Account) -> Op {
    Op::new(
        account,
        env::var_os("PATH").unwrap_or_default(),
        env::var_os("HOME").unwrap_or_default(),
    )
}

fn vault(name: Option<&str>) -> Result<Option<Vault>, Error> {
    #[cfg(feature = "test-tools")]
    if let (Some(name), Some(path)) = (name, env::var_os("LINA_CORE_STAND_IN")) {
        let items = lina_core::permissions::secrets::StandIn::read(&PathBuf::from(path))?;
        return Ok(Some(Vault::StandIn {
            name: name.to_owned(),
            items,
        }));
    }
    Ok(account(name, env::var("LINA_SECRETS_TOKEN").ok())
        .inspect_err(|l| eprintln!("{l}"))
        .ok()
        .map(|acc| Vault::Op(op(acc))))
}

async fn end_engines() -> Result<(), Error> {
    tokio::task::spawn_blocking(lina_core::serve::end_engines)
        .await
        .map_err(std::io::Error::other)?;
    Ok(())
}

async fn serve(flags: &[&str]) -> Result<(), Error> {
    let (mut cors, mut engine, mut forge, mut lf_addr, mut lf_app) = (None, None, None, None, None);
    let mut app = None;
    let (mut listen, mut secrets, mut spool) = (None, None, None);
    let (mut goal_driver, mut region) = (true, DEFAULT_LARGE_FILES_REGION);
    let (mut hold, mut lease) = (Duration::from_secs(1800), Duration::from_secs(90));
    let (mut ticket_life, mut tool_limit) = (Duration::from_secs(30), DEFAULT_TOOL_LIMIT);
    let (mut owner_login, mut owner_devices) = (String::new(), Vec::new());
    let mut tailscale = "tailscale".to_owned();
    let (mut sync_url, mut sync_repos) = (None, Vec::new());
    let secs = |v: &str| v.parse().map(Duration::from_secs).map_err(|_| Error::Usage);
    parse_pairs(flags, |flag, value| {
        match flag {
            "--app" => app = Some(value),
            "--cors-origin" => cors = Some(Origin::parse(value).ok_or(Error::Usage)?),
            "--engine" => engine = Some(value),
            "--forge" => forge = Some(value),
            "--forge-sync" => sync_url = Some(value),
            "--forge-sync-repos" => {
                sync_repos = value
                    .split(',')
                    .map(|repo| repo.trim().to_owned())
                    .filter(|repo| !repo.is_empty())
                    .collect();
            }
            "--goal-driver" => goal_driver = switch(value)?,
            "--hold" => hold = secs(value)?,
            "--large-files" => lf_addr = Some(Address::parse(value).ok_or(Error::Usage)?),
            "--large-files-app" => lf_app = Some(Address::parse(value).ok_or(Error::Usage)?),
            "--large-files-region" => region = value,
            "--lease" => {
                lease = value
                    .parse::<f64>()
                    .ok()
                    .filter(|s| *s > 0.0)
                    .and_then(|s| Duration::try_from_secs_f64(s).ok())
                    .ok_or(Error::Usage)?;
            }
            "--listen" => listen = Some(value),
            "--owner-devices" => owner_devices = names(value),
            "--owner-login" => value.clone_into(&mut owner_login),
            "--secrets" => secrets = Some(value),
            "--spool" => spool = Some(value),
            "--tailscale" => value.clone_into(&mut tailscale),
            "--ticket-life" => ticket_life = secs(value)?,
            "--tool-limit" => tool_limit = secs(value)?,
            _ => return Err(Error::Usage),
        }
        Ok(())
    })?;
    let (engine, listen) = (engine.ok_or(Error::Usage)?, listen.ok_or(Error::Usage)?);
    let local = owner_login.is_empty() && owner_devices.is_empty();
    let owner = Owner::new(owner_login, owner_devices, tailscale)?;
    let forge_sync = OutsideSync::new(sync_url, sync_repos, forge.is_some())?;
    // A wrong path would otherwise show as a 404 on every request.
    if let Some(folder) = app
        && !Path::new(folder).join("index.html").is_file()
    {
        return Err(Error::NoApp(folder.to_owned()));
    }
    let dsn = required("LINA_STORE_DSN")?;
    let home = home()?;
    if lf_addr.is_none() {
        eprintln!(
            "lina-core: no --large-files: large files are kept in {}",
            home.join(large_files::FOLDER).display()
        );
    }
    let large_files = large_files(lf_addr, lf_app, region, &home)?;
    for (absent, msg) in [
        (
            forge.is_none(),
            "no --forge: the files of runs stay staged and the Desk answers 502 forge_error",
        ),
        (
            forge_sync.is_none(),
            "no --forge-sync: the Forge is copied to no outside host",
        ),
        (spool.is_none(), "no --spool: the keep job stores nothing"),
        (
            local,
            "no --owner-login and --owner-devices: the app talks and reads, and every owner-only change is refused",
        ),
    ] {
        if absent {
            eprintln!("lina-core: {msg}");
        }
    }
    let (secrets, token, model) = (
        vault(secrets)?.map(Arc::new),
        required("LINA_APP_TOKEN")?,
        magpie()?,
    );
    let lock = CoreLock::take(&dsn).await?;
    let (store, owner_store) = (
        Store::connect(&dsn, 8).await?,
        OwnerStore::connect(owner_config()?, 2).await?,
    );
    // Probe before printing listening so tests and the embed refiner do not race the first request, and once the
    // store is open, which keeps the probe's row.
    model.probe_embedding(&store).await;
    let listener = TcpListener::bind(listen).await?;
    // Register signal streams before printing listening so a stop right after startup still ends engines.
    let (mut terminate, mut interrupt) = (
        signal(SignalKind::terminate())?,
        signal(SignalKind::interrupt())?,
    );
    println!("lina-core: listening on {}", listener.local_addr()?);
    let core = Core {
        app: app.map(PathBuf::from),
        cors,
        engine: PathBuf::from(engine),
        forge: forge.map(|u| Git::new(u, &home)),
        forge_sync,
        goal_driver,
        hold,
        home,
        large_files,
        lease,
        model,
        owner,
        owner_store,
        secrets,
        spool: spool.map(PathBuf::from),
        store,
        ticket_life,
        tool_limit,
        token,
    };
    serve_until_stop(
        lina_core::serve::serve(listener, core),
        lock.lost(),
        terminate.recv(),
        interrupt.recv(),
    )
    .await
}

async fn serve_until_stop(
    served: impl Future<Output = std::io::Result<()>>,
    lost: impl Future<Output = StoreError>,
    terminate: impl Future<Output = Option<()>>,
    interrupt: impl Future<Output = Option<()>>,
) -> Result<(), Error> {
    tokio::select! {
        served = served => Ok(served?),
        lost = lost => { let _ = end_engines().await; Err(lost.into()) }
        _ = terminate => end_engines().await,
        _ = interrupt => end_engines().await,
    }
}

async fn voice_check(args: &[&str]) -> Result<(), Error> {
    let (mut engine, mut vault_name, mut transcripts, mut all_tools) = (None, None, false, false);
    let mut folders = Vec::new();
    let mut it = args.iter().copied();
    while let Some(arg) = it.next() {
        match arg {
            "--transcripts" => transcripts = true,
            "--all-tools" => all_tools = switch(it.next().ok_or(Error::Usage)?)?,
            "--secrets" => vault_name = Some(it.next().ok_or(Error::Usage)?),
            "--engine" => engine = Some(it.next().ok_or(Error::Usage)?),
            other => folders.push(other),
        }
    }
    let ([set, output], Some(engine)) = (folders.as_slice(), engine) else {
        return Err(Error::Usage);
    };
    let secrets = match vault_name {
        Some(_) => vault(vault_name)?,
        None => None,
    };
    let run = voice::Run {
        set: PathBuf::from(set),
        output: PathBuf::from(output),
        dsn: required("LINA_STORE_DSN")?,
        owner: owner_config()?,
        model: magpie()?,
        engine: PathBuf::from(engine),
        home: home()?,
        tool_limit: DEFAULT_TOOL_LIMIT,
        all_tools,
        secrets,
        transcripts,
    };
    Ok(voice::check(run).await?)
}

async fn migrate_run(client: &mut Client) -> Result<(), Error> {
    // The ledger lived in schema memory until the store took the domain names. Each migration is recorded in its own
    // transaction, so no migration can move the table it is recorded in: it moves here, before it is read.
    let ledger = "DO $$ BEGIN
            IF to_regclass('public.schema_migrations') IS NULL AND to_regclass('memory.schema_migrations') IS NOT NULL THEN
                ALTER TABLE memory.schema_migrations SET SCHEMA public;
            END IF;
        END $$;
        CREATE TABLE IF NOT EXISTS public.schema_migrations (version text PRIMARY KEY, name text NOT NULL, applied_at timestamptz NOT NULL DEFAULT now());";
    client.batch_execute(ledger).await?;
    let applied = query_strings(client, "SELECT version FROM public.schema_migrations").await?;
    let pending = MIGRATIONS
        .iter()
        .filter(|(v, ..)| !applied.iter().any(|d| d == v));
    if let Some(highest) = applied.iter().max()
        && let Some((_, name, _)) = pending.clone().find(|(v, ..)| *v < highest.as_str())
    {
        return Err(Error::MigrationBelow(name, highest.clone()));
    }
    // Migrations 0002, 0003 and 0015 grant to the role honcho, which 0204 drops. The first-start script no longer
    // makes it, so a store that begins at 0002 gets one that cannot log in for as long as those grants need it.
    if pending.clone().any(|(v, ..)| *v == "0002") {
        let role = "DO $$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'honcho') THEN CREATE ROLE honcho NOLOGIN; END IF; END $$";
        client.batch_execute(role).await?;
    }
    for &(version, name, sql) in pending {
        let tx = client.transaction().await?;
        tx.batch_execute(sql).await?;
        tx.execute(
            "INSERT INTO public.schema_migrations (version, name) VALUES ($1, $2)",
            &[&version, &name],
        )
        .await?;
        tx.commit().await?;
        // Reset session state such as search_path so migrations match separate psql runs.
        client.batch_execute("RESET ALL").await?;
        println!("Applied store migration {name}.");
    }
    Ok(())
}

/// One line, `<LINA agent>\t<watch agent>\t<name>` with an unset one empty, or nothing before the person is set.
async fn person_show(client: &Client) -> Result<(), Error> {
    let sql = "SELECT coalesce(lina_agent, ''), coalesce(watch_agent, ''), coalesce(name, '') FROM world.person";
    if let Some(row) = client.query_opt(sql, &[]).await? {
        let (lina, watch, name): (String, String, String) = (row.get(0), row.get(1), row.get(2));
        println!("{lina}\t{watch}\t{name}");
    }
    Ok(())
}

async fn person_set(client: &mut Client, flags: &[&str]) -> Result<(), Error> {
    if flags.is_empty() {
        return Err(Error::Usage);
    }
    let (mut lina_agent, mut watch_agent, mut name) = (None, None, None);
    parse_pairs(flags, |flag, value| {
        if value.is_empty() {
            return Err(Error::Usage);
        }
        match flag {
            "--lina-agent" => lina_agent = Some(value),
            "--watch-agent" => watch_agent = Some(value),
            "--name" => name = Some(value),
            _ => return Err(Error::Usage),
        }
        Ok(())
    })?;
    let tx = client.transaction().await?;
    for id in [lina_agent, watch_agent].into_iter().flatten() {
        let sql =
            "SELECT EXISTS (SELECT FROM world.agent_list WHERE id = $1 AND model IS NOT NULL)";
        if !tx.query_one(sql, &[&id]).await?.get::<_, bool>(0) {
            return Err(Error::NoAgent(id.to_owned()));
        }
    }
    let sql = "INSERT INTO world.person AS p (lina_agent, watch_agent, name) VALUES ($1, $2, $3) \
        ON CONFLICT (singleton) DO UPDATE SET lina_agent = coalesce(EXCLUDED.lina_agent, p.lina_agent), \
        watch_agent = coalesce(EXCLUDED.watch_agent, p.watch_agent), name = coalesce(EXCLUDED.name, p.name)";
    tx.execute(sql, &[&lina_agent, &watch_agent, &name]).await?;
    tx.commit().await?;
    Ok(())
}

async fn data_lines(owner: &mut ClientWrapper) -> Result<(), Error> {
    let sql = "SELECT c.agent_id, c.conversation_id FROM talk.conversations AS c \
        WHERE NOT EXISTS (SELECT FROM talk.session_lines AS l WHERE l.conversation_id = c.conversation_id) \
        ORDER BY c.agent_id, c.created_at, c.conversation_id";
    let (mut written, mut stale) = (0, 0);
    for row in &owner.query(sql, &[]).await? {
        let session = lines::Conversation {
            agent: AgentId::new(row.get::<_, String>(0)),
            id: row.get(1),
        };
        let tx = owner.transaction().await?;
        set_agent(&tx, session.agent.as_str()).await?;
        let img = before::image(&tx, session.id, None).await?;
        let seeded = lines::seed(&tx, &session, &img.lines).await?;
        tx.commit().await?;
        if !seeded {
            continue;
        }
        written += 1;
        stale += usize::from(img.stale);
        let emptied = match img.emptied {
            0 => String::new(),
            n => format!(", {n} call arguments not a JSON object sent as {{}}"),
        };
        println!(
            "{} {} {}: {} lines, {}{emptied}",
            session.agent.as_str(),
            session.id,
            if img.goal { "goal" } else { "app" },
            img.lines.len(),
            if img.summary {
                "from the summary block"
            } else {
                "from the start"
            },
        );
    }
    println!(
        "{written} conversations written, {stale} of them with a stale summary block left out"
    );
    Ok(())
}

async fn machine_invite(name: &str, flags: &[&str]) -> Result<(), Error> {
    let (mut keeper, mut core) = (None, None);
    parse_pairs(flags, |flag, value| {
        match flag {
            "--keeper" => keeper = Some(value),
            "--core" => core = Some(value),
            _ => return Err(Error::Usage),
        }
        Ok(())
    })?;
    let (keeper, core) = keeper.zip(core).ok_or(Error::Usage)?;
    let code = nodes::invite_code();
    let (store, keeper) = (
        Store::connect(&required("LINA_STORE_DSN")?, 1).await?,
        AgentId::new(keeper),
    );
    let invited = store
        .shared(async |tx| {
            nodes::machine_invite(tx, name, &keeper, &code, nodes::INVITE_LIFE).await
        })
        .await?;
    if invited.is_none() {
        return Err(Error::NodeJoined(name.to_owned()));
    }
    println!("lina-node join {core} {code}");
    Ok(())
}

async fn routine_set(agent: &str, name: &str, flags: &[&str]) -> Result<(), Error> {
    let mut change = RoutineChange::default();
    parse_pairs(flags, |flag, value| {
        match flag {
            "--cron" => change.cron = Some(value),
            "--zone" => change.zone = Some(value),
            "--prompt" => change.prompt = Some(value),
            "--state" => change.on = Some(switch(value)?),
            _ => return Err(Error::Usage),
        }
        Ok(())
    })?;
    let store = Store::connect(&required("LINA_STORE_DSN")?, 1).await?;
    routine::set(
        &store,
        &AgentId::new(agent),
        name,
        change,
        SystemTime::now().into(),
    )
    .await??;
    Ok(())
}

async fn secrets_check(flags: &[&str]) -> Result<(), Error> {
    let &["--secrets", vault] = flags else {
        return Err(Error::Usage);
    };
    let op = op(Account {
        vault: vault.to_owned(),
        token: Secret::from(required("LINA_SECRETS_TOKEN")?),
    });
    println!("items {}", op.list(None).await?.len());
    let vaults = op.vaults().await?;
    if vaults > 1 {
        println!("vaults {vaults}");
    }
    Ok(())
}

async fn turn_failure(client: &Client, id: &str) -> Result<(), Error> {
    let missing = || Error::NoFailedTurn(id.to_owned());
    let turn = Uuid::parse_str(id).map_err(|_| missing())?;
    let sql = "SELECT coalesce(cause, 'unknown'), coalesce(error, '') FROM talk.turns WHERE turn_id = $1 AND state = 'failed'";
    let row = client.query_opt(sql, &[&turn]).await?.ok_or_else(missing)?;
    println!("{}: {}", row.get::<_, &str>(0), row.get::<_, &str>(1));
    Ok(())
}

async fn run(args: &[&str]) -> Result<(), Error> {
    match args {
        ["--version"] => {
            println!("lina-core {}", lina_core::VERSION);
            Ok(())
        }
        ["data", "lines"] => data_lines(&mut owner_store().await?).await,
        ["data", "read-back", flags @ ..] => read_back::run(flags).await,
        ["data", "report", file, flags @ ..] => data_report::run(file, flags).await,
        ["node", "invite", name, flags @ ..] => machine_invite(name, flags).await,
        ["migrate"] => migrate_run(&mut owner_client().await?).await,
        ["agent", "list"] => Ok(agent::list(&owner_client().await?, &levels().await).await?),
        ["agent", "set", id, flags @ ..] => {
            let settings = agent::Settings::parse(flags).ok_or(Error::Usage)?;
            let lv = if settings.sets_model_or_effort() {
                levels().await
            } else {
                agent::Levels::default()
            };
            agent::set(
                &mut owner_client().await?,
                id,
                &settings,
                &lv,
                agent::Apply::Upsert,
            )
            .await?;
            Ok(())
        }
        ["keep", "channels", "pass", c, m, at, n] => {
            Ok(keep::passes::good(&owner_client().await?, c, m, at, n).await?)
        }
        ["keep", "channels", "failed", c, m, at, code] => {
            Ok(keep::passes::failed(&owner_client().await?, c, m, at, code).await?)
        }
        ["keep", "channels", "held", c, m] => {
            Ok(keep::passes::held(&owner_client().await?, c, m).await?)
        }
        ["keep", "channels", "lift", c, m] => {
            Ok(keep::passes::lift(&owner_client().await?, c, m).await?)
        }
        ["keep", "channels", "leave-out", c, a, r] => {
            Ok(keep::channels::leave_out(&mut owner_client().await?, c, a, r).await?)
        }
        ["keep", "channels", export] => {
            let mut owner = owner_store().await?;
            keep::channels::keep(&mut owner, export).await?;
            Ok(people::propose(&mut owner).await?)
        }
        ["keep", spool] => Ok(keep::keep(&mut owner_client().await?, spool).await?),
        ["person", "show"] => person_show(&owner_client().await?).await,
        ["person", "set", flags @ ..] => person_set(&mut owner_client().await?, flags).await,
        ["roster", "answer", pair, answer] => {
            let pair = pair.parse().map_err(|_| Error::Usage)?;
            let answer = people::Answer::parse(answer).ok_or(Error::Usage)?;
            Ok(people::answer(&mut owner_store().await?, pair, answer).await?)
        }
        ["roster", "split", c, a] => Ok(people::split(&mut owner_store().await?, c, a).await?),
        ["routine", "set", agent, name, flags @ ..] => routine_set(agent, name, flags).await,
        ["secrets", "check", flags @ ..] => secrets_check(flags).await,
        ["serve", flags @ ..] => serve(flags).await,
        ["storage", "backup", folder, flags @ ..] => storage_backup::run(folder, flags).await,
        ["storage", "check", flags @ ..] => storage_check::run(flags).await,
        ["turn", "failure", id] => turn_failure(&owner_client().await?, id).await,
        ["voice", "check", args @ ..] => voice_check(args).await,
        _ => Err(Error::Usage),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Option<Vec<String>> = env::args_os()
        .skip(1)
        .map(|a| a.into_string().ok())
        .collect();
    let res = match args {
        Some(args) => run(&args.iter().map(String::as_str).collect::<Vec<_>>()).await,
        None => Err(Error::Usage),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // tokio-postgres keeps the server's message in the source chain.
            let msg = iter::successors(error.source(), |&c| c.source())
                .fold(error.to_string(), |m, c| format!("{m}: {c}"));
            eprintln!("lina-core: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use std::fs;
    use std::future;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use lina_core::store::StoreError;
    use lina_core::wire::frame::{CommandEnv, Effort, Open};
    use lina_core::wire::pump::{Launch, Report, start};
    use lina_core::wire::session::Event;
    use rustix::process::{Pid, Signal, kill_process, test_kill_process};

    use super::{Error, account, serve_until_stop};

    struct Cleanup { dir: PathBuf, pids: Vec<i32> }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            for &pid in &self.pids {
                if !gone(pid) && let Some(pid) = Pid::from_raw(pid) { let _ = kill_process(pid, Signal::KILL); }
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn gone(pid: i32) -> bool {
        let zombie = fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.rsplit(')').next().is_some_and(|r| r.trim_start().starts_with('Z')));
        zombie || test_kill_process(Pid::from_raw(pid).unwrap()).is_err()
    }

    #[test]
    fn secrets_are_on_only_with_the_vault_and_its_token() {
        for (vault, token, missing) in [
            (None, Some("a-token"), "no --secrets"),
            (None, None, "no --secrets"),
            (Some("vault"), None, "no LINA_SECRETS_TOKEN"),
            (Some("vault"), Some(""), "no LINA_SECRETS_TOKEN"),
        ] {
            let expected = format!("lina-core: {missing}: every secrets operation answers secrets_off");
            assert_eq!(account(vault, token.map(str::to_owned)).err(), Some(expected.as_str()));
        }
        assert_eq!(account(Some("vault"), Some("a-token".into())).unwrap().vault, "vault");
    }

    #[tokio::test]
    async fn losing_core_lock_terminates_running_engine_trees() {
        let dir = std::env::temp_dir().join(format!("lina-core-lock-loss-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let pid_file = dir.join("child.pid");
        let mut cleanup = Cleanup { dir: dir.clone(), pids: Vec::new() };
        let mut launch = Launch::new(PathBuf::from("/bin/sh"), dir, home);
        launch.args = vec![
            "-c".into(),
            "sleep 60 </dev/null >/dev/null 2>&1 & printf '%s\\n' \"$!\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\" && printf '{\"type\":\"hello\",\"version\":1}\\n' && printf '{\"type\":\"line\",\"line\":\"ready\"}\\n' && while IFS= read -r _; do :; done".into(),
            "dummy-engine".into(), pid_file.clone().into_os_string(),
        ];
        let open = Open {
            system_prompt: String::new(), tools: vec![], models: vec![], model: String::new(),
            effort: Effort::None, session: "lock-loss-test".into(), mcp_servers: vec![],
            tool_limit: 60, result_max: 1_000, env: CommandEnv::default(), ended_lines: 0,
            subagents: lina_core::talk::subagent::LIMITS, agents: vec![],
        };
        let (handle, mut reports) = start(open, Vec::new(), launch).unwrap();
        let engine_pid = i32::try_from(handle.pid().expect("engine pid")).unwrap();
        cleanup.pids.push(engine_pid);

        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(report) = reports.recv().await {
                match report {
                    Report::Event(Event::Line(l)) if l == "ready" => return,
                    Report::Event(_) => {}
                    Report::End(end) => panic!("engine ended before lock loss: {}", end.name()),
                }
            }
            panic!("engine emits ready line");
        }).await.expect("engine did not become ready in time");

        let child_pid: i32 = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = fs::read_to_string(&pid_file) && let Ok(pid) = text.trim().parse() { return pid; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("child pid file did not appear in time");
        cleanup.pids.push(child_pid);
        assert!(!gone(engine_pid) && !gone(child_pid));

        let result = serve_until_stop(
            future::pending::<std::io::Result<()>>(),
            future::ready(StoreError::LockLost),
            future::pending::<Option<()>>(),
            future::pending::<Option<()>>(),
        ).await;
        assert!(matches!(result, Err(Error::Store(StoreError::LockLost))), "expected LockLost error, got {result:?}");

        let by = Instant::now() + Duration::from_secs(2);
        while !(gone(engine_pid) && gone(child_pid)) && Instant::now() < by {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone(engine_pid), "engine {engine_pid} survived CoreLock loss");
        assert!(gone(child_pid), "engine child {child_pid} survived CoreLock loss");
        drop(handle);
    }
}
