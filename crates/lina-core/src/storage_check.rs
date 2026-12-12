use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::time::SystemTime;

use chrono::{DateTime, SecondsFormat, Utc};
use lina_core::artifacts;
use lina_core::forge::{self, ForgeError};
use lina_core::goals::RunId;
use lina_core::large_files::{Address, Bucket, Object, Pointer};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tokio_postgres::Config;
use uuid::Uuid;

use crate::{
    DEFAULT_LARGE_FILES_REGION, Error, area_repos, hex, home, large_files, parse_pairs, pg_connect,
    required,
};

const POINTER_BELOW: usize = 200;
const NEWEST: &str =
    "SELECT greatest((SELECT max(at) FROM public.events), (SELECT max(state_at) FROM goals.runs))";
const ROWS: &str = "SELECT a.run_id, a.name, a.repo, a.commit, a.sha256, a.bytes, a.large, \
    r.state IN ('rejected', 'cancelled') FROM goals.artifacts a JOIN goals.runs r USING (run_id) ORDER BY a.run_id, a.name";

/// Each commit the core found at the tip of its branch when it checked a run, with its repository.
const PUSHED: &str = "SELECT DISTINCT p.repo, c.head FROM goals.pull_request_checks c \
    JOIN goals.pull_requests p USING (pull_request_id) WHERE c.name = 'pushed' AND c.passed ORDER BY 1, 2";

/// Row-level security hides every agent's messages from this role, so `talk.stored_files()` reads only the pointers.
const STORED: &str = "SELECT sha256, size FROM talk.stored_files() ORDER BY sha256, size";

struct Row {
    run: Uuid,
    name: String,
    committed: Option<(String, String)>,
    sha256: Vec<u8>,
    bytes: i64,
    large: bool,
    ended: bool,
}

struct Repo {
    name: String,
    head: Option<(String, i64)>,
    commits: HashSet<String>,
    pointers: Vec<(Pointer, String, String)>,
}

fn bucket_of(name: &str) -> Bucket {
    if name == forge::BRAIN {
        Bucket::Brain
    } else {
        Bucket::Files
    }
}

async fn git(dir: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>, ForgeError> {
    let mut child = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // Stream stdin concurrently so batch cat-file cannot deadlock on full pipes.
    let (written, output) = tokio::join!(
        async move { stdin.write_all(input).await },
        child.wait_with_output()
    );
    let output = output?;
    if !output.status.success() {
        return Err(ForgeError::Git(
            args[0].into(),
            String::from_utf8_lossy(&output.stderr).trim().into(),
        ));
    }
    written?;
    Ok(output.stdout)
}

async fn pointers(dir: &Path) -> Result<Vec<(Pointer, String, String)>, ForgeError> {
    let args = [
        "log",
        "--reverse",
        "--topo-order",
        "--diff-merges=first-parent",
        "--no-renames",
        "--root",
        "--raw",
        "--no-abbrev",
        "-z",
        "--format=%H",
        "HEAD",
        "--",
    ];
    let log = git(dir, &args, &[]).await?;
    let mut seen = HashSet::new();
    let (mut blobs, mut ids, mut commit) = (Vec::new(), String::new(), String::new());
    let mut tokens = log.split(|&b| b == 0);
    while let Some(token) = tokens.next() {
        let token = String::from_utf8_lossy(token.strip_prefix(b"\n").unwrap_or(token));
        let Some(change) = token.strip_prefix(':') else {
            commit = token.into_owned();
            continue;
        };
        let path = String::from_utf8_lossy(tokens.next().unwrap_or_default()).into_owned();
        let mut fields = change.split(' ');
        let (Some(mode), Some(blob)) = (fields.nth(1), fields.nth(1)) else {
            continue;
        };
        if mode.starts_with("100") && seen.insert(blob.to_owned()) {
            ids.push_str(blob);
            ids.push('\n');
            blobs.push((blob.to_owned(), path, commit.clone()));
        }
    }
    let sizes = git(
        dir,
        &["cat-file", "--batch-check=%(objectsize)"],
        ids.as_bytes(),
    )
    .await?;
    let small: Vec<_> = blobs
        .into_iter()
        .zip(String::from_utf8_lossy(&sizes).lines())
        .filter_map(|(b, s)| Some((b, s.parse::<usize>().ok()?)))
        .filter(|(_, size)| *size < POINTER_BELOW)
        .collect();
    let ids: String = small.iter().map(|((b, ..), _)| format!("{b}\n")).collect();
    let contents = git(dir, &["cat-file", "--batch=%(objectsize)"], ids.as_bytes()).await?;
    let (mut rest, mut found) = (contents.as_slice(), Vec::new());
    for ((_, path, commit), size) in small {
        let start = size.to_string().len() + 1;
        let pointer = Pointer::parse(&rest[start..start + size]);
        rest = &rest[start + size + 1..];
        found.extend(pointer.map(|p| (p, path, commit)));
    }
    Ok(found)
}

async fn read_repo(url: &str, dir: &Path, name: String) -> Result<Repo, ForgeError> {
    std::fs::create_dir_all(dir)?;
    git(dir, &["clone", "--quiet", "--bare", "--", url, "."], &[]).await?;
    let listed = git(dir, &["rev-list", "--all"], &[]).await?;
    let commits = String::from_utf8_lossy(&listed)
        .lines()
        .map(str::to_owned)
        .collect();
    let mut repo = Repo {
        name,
        head: None,
        commits,
        pointers: Vec::new(),
    };
    if git(
        dir,
        &["rev-parse", "--quiet", "--verify", "HEAD^{commit}"],
        &[],
    )
    .await
    .is_err()
    {
        return Ok(repo);
    }
    let head = git(dir, &["log", "-1", "--format=%H %ct", "HEAD", "--"], &[]).await?;
    repo.head = String::from_utf8_lossy(&head)
        .trim()
        .split_once(' ')
        .and_then(|(c, at)| Some((c.to_owned(), at.parse().ok()?)));
    repo.pointers = pointers(dir).await?;
    Ok(repo)
}

async fn clone_forge(
    url: &str,
    areas: &[String],
    current: &[String],
    home: &Path,
) -> Result<Vec<Repo>, Error> {
    let scratch = home.join("forge").join(Uuid::new_v4().to_string());
    let extra = areas
        .iter()
        .map(String::as_str)
        .filter(|a| ![forge::INBOX, forge::BRAIN].contains(a));
    let mut repos = Vec::new();
    for (n, name) in [forge::INBOX, forge::BRAIN]
        .into_iter()
        .chain(extra)
        .enumerate()
    {
        match read_repo(
            &url.replace("{repo}", name),
            &scratch.join(n.to_string()),
            name.to_owned(),
        )
        .await
        {
            Ok(repo) => repos.push(repo),
            Err(err)
                if forge::repository_absent(&err)
                    && name != forge::INBOX
                    && (name == forge::BRAIN || !current.iter().any(|c| c == name)) => {}
            Err(err) => {
                let _ = std::fs::remove_dir_all(&scratch);
                return Err(Error::Storage(format!("the forge: {name}: {err}")));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&scratch);
    Ok(repos)
}

fn epoch(seconds: i64) -> String {
    DateTime::from_timestamp(seconds, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn keys(objects: &[Object]) -> HashSet<(&str, u64)> {
    objects.iter().map(|o| (o.key.as_str(), o.size)).collect()
}

pub async fn run(flags: &[&str]) -> Result<(), Error> {
    let (mut forge, mut lf_addr, mut snapshot) = (None, None, None);
    let mut region = DEFAULT_LARGE_FILES_REGION;
    parse_pairs(flags, |flag, value| {
        match flag {
            "--forge" => forge = Some(value),
            "--large-files" => lf_addr = Some(Address::parse(value).ok_or(Error::Usage)?),
            "--large-files-region" => region = value,
            "--snapshot" => snapshot = Some(value),
            _ => return Err(Error::Usage),
        }
        Ok(())
    })?;
    let forge = forge.ok_or(Error::Usage)?;
    let dsn = required("LINA_STORE_DSN")?;
    let home = home()?;
    let store = large_files(lf_addr, None, region, &home)?;

    // Read DB before forge before large-file store so writes arrive in reverse check order.
    let cfg: Config = dsn.parse().map_err(|_| Error::Connect)?;
    let (client, _) = pg_connect(cfg).await?;
    let newest: Option<SystemTime> = client.query_one(NEWEST, &[]).await?.get(0);
    let (current, areas) = area_repos(&client).await?;
    let db_rows: Vec<Row> = client
        .query(ROWS, &[])
        .await?
        .into_iter()
        .map(|r| Row {
            run: r.get(0),
            name: r.get(1),
            committed: r.get::<_, Option<String>>(2).zip(r.get(3)),
            sha256: r.get(4),
            bytes: r.get(5),
            large: r.get(6),
            ended: r.get(7),
        })
        .collect();

    let pushed: Vec<(String, String)> = client
        .query(PUSHED, &[])
        .await?
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();

    let messages: Vec<(String, u64)> = client
        .query(STORED, &[])
        .await?
        .into_iter()
        .map(|r| (r.get(0), r.get::<_, i64>(1).cast_unsigned()))
        .collect();

    let repos = clone_forge(forge, &areas, &current, &home).await?;
    let held: [Vec<Object>; 2] = [
        store
            .list(Bucket::Files)
            .await
            .map_err(|e| Error::Storage(format!("the files bucket: {e}")))?,
        store
            .list(Bucket::Brain)
            .await
            .map_err(|e| Error::Storage(format!("the brain bucket: {e}")))?,
    ];

    let files_keys = keys(&held[0]);
    let mut lost_rows = Vec::new();
    for r in &db_rows {
        let there = match &r.committed {
            Some((repo, commit)) => repos
                .iter()
                .any(|h| h.name == *repo && h.commits.contains(commit)),
            None if r.ended => true,
            None if r.large => {
                files_keys.contains(&(hex(&r.sha256).as_str(), r.bytes.cast_unsigned()))
            }
            None => artifacts::blob(&home, RunId(r.run), &r.sha256).try_exists()?,
        };
        if !there {
            let (repo, commit) = r.committed.as_ref().map_or(("-", "-"), |(rp, cm)| (rp, cm));
            lost_rows.push(format!("{}\t{}\t{repo}\t{commit}", r.run, r.name));
        }
    }

    // Looked for in every ref's history, so a branch that was merged and deleted does not list its commits. Listed
    // only: a branch deleted before it was merged reads the same from a clone, so this is not counted as a loss.
    let unheld: Vec<String> = pushed
        .iter()
        .filter(|(repo, head)| {
            !repos
                .iter()
                .any(|h| h.name == *repo && h.commits.contains(head))
        })
        .map(|(repo, head)| format!("{repo}\t{head}"))
        .collect();

    let mut lost_pointers = Vec::new();
    for repo in &repos {
        let k = keys(&held[usize::from(bucket_of(&repo.name) == Bucket::Brain)]);
        for (ptr, path, commit) in &repo.pointers {
            if !k.contains(&(ptr.sha256.to_string().as_str(), ptr.size)) {
                lost_pointers.push(format!("{}\t{path}\t{commit}", repo.name));
            }
        }
    }

    let files = keys(&held[0]);
    for (sha256, size) in &messages {
        if !files.contains(&(sha256.as_str(), *size)) {
            lost_pointers.push(format!("talk\t{sha256}"));
        }
    }

    let mut runs: HashMap<String, Vec<String>> = HashMap::new();
    for r in db_rows.iter().filter(|r| r.large) {
        let named = runs.entry(hex(&r.sha256)).or_default();
        let run = r.run.to_string();
        if !named.contains(&run) {
            named.push(run);
        }
    }
    let mut unnamed = Vec::new();
    for (bucket, label) in [(Bucket::Files, "files"), (Bucket::Brain, "brain")] {
        let mut named: HashSet<String> = repos
            .iter()
            .filter(|r| bucket_of(&r.name) == bucket)
            .flat_map(|r| &r.pointers)
            .map(|(ptr, ..)| ptr.sha256.to_string())
            .collect();
        if bucket == Bucket::Files {
            named.extend(messages.iter().map(|(sha256, _)| sha256.clone()));
        }
        for o in &held[usize::from(bucket == Bucket::Brain)] {
            if named.contains(&o.key) {
                continue;
            }
            let by = runs
                .get(&o.key)
                .filter(|_| bucket == Bucket::Files)
                .map_or_else(|| "-".into(), |r| r.join(","));
            unnamed.push(format!(
                "{label}\t{}\t{}\t{}\t{by}",
                o.key,
                o.size,
                epoch(o.modified)
            ));
        }
    }

    println!("snapshot {}", snapshot.unwrap_or("-"));
    println!(
        "db {}",
        newest.map_or_else(
            || "-".into(),
            |t| DateTime::<Utc>::from(t).to_rfc3339_opts(SecondsFormat::Secs, true)
        )
    );
    for repo in &repos {
        match &repo.head {
            Some((commit, at)) => println!("head {} {commit} {}", repo.name, epoch(*at)),
            None => println!("head {} -", repo.name),
        }
    }
    for (heading, lines) in [
        ("rows whose commit the forge lacks", &lost_rows),
        ("pointers whose object the store lacks", &lost_pointers),
        ("pull request commits the forge's history lacks", &unheld),
        ("objects no pointer names", &unnamed),
    ] {
        println!("{heading}");
        for line in lines {
            println!("{line}");
        }
    }
    if lost_rows.is_empty() && lost_pointers.is_empty() {
        Ok(())
    } else {
        Err(Error::CheckFound)
    }
}
