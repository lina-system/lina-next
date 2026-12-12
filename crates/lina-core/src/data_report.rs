use std::collections::{HashMap, HashSet};
use std::fs;
use std::ops::Add;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio_postgres::{IsolationLevel, Transaction};

use crate::{Error, owner_client};

const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Report {
    version: u32,
    database: String,
    taken_at: String,
    server_version: String,
    boundary: String,
    tables: Vec<Table>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compared: Option<Compared>,
}

#[derive(Serialize, Deserialize)]
struct Table {
    schema: String,
    table: String,
    columns: Vec<String>,
    rows: i64,
    hash: Digest,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
struct Digest {
    high: u64,
    low: u64,
}

impl Add for Digest {
    type Output = Self;
    fn add(self, o: Self) -> Self {
        Self {
            high: self.high.wrapping_add(o.high),
            low: self.low.wrapping_add(o.low),
        }
    }
}

impl From<Digest> for String {
    fn from(d: Digest) -> Self {
        format!("{:016x}{:016x}", d.high, d.low)
    }
}

impl TryFrom<String> for Digest {
    type Error = String;
    fn try_from(hex: String) -> Result<Self, String> {
        let h = |p: Option<&str>| p.and_then(|s| u64::from_str_radix(s, 16).ok());
        match (hex.len(), h(hex.get(..16)), h(hex.get(16..))) {
            (32, Some(high), Some(low)) => Ok(Self { high, low }),
            _ => Err(format!("{hex} is not a hash of 32 hex digits")),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Verdict {
    #[serde(rename = "only additions")]
    OnlyAdditions,
    #[serde(rename = "changed")]
    Changed,
}

#[derive(Serialize, Deserialize)]
struct Compared {
    before_taken_at: String,
    before_database: String,
    missing: Vec<TableColumns>,
    changed: Vec<Changed>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rewritten: Vec<Rows>,
    added_tables: Vec<String>,
    added_columns: Vec<TableColumns>,
    added_rows: Vec<Rows>,
    same: usize,
    verdict: Verdict,
}

#[derive(Serialize, Deserialize)]
struct TableColumns {
    table: String,
    columns: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Changed {
    table: String,
    before_rows: i64,
    rows: i64,
}

#[derive(Serialize, Deserialize)]
struct Rows {
    table: String,
    rows: i64,
}

type Part = (i64, Digest);

/// The row's `xmin` as a bigint (`v.x`), beside the current snapshot's `xmax` (`s.cur`), for `FROM <table> AS t, {NOW}`.
const NOW: &str = "(SELECT pg_snapshot_xmax(pg_current_snapshot())::text::bigint AS cur) AS s, \
    LATERAL (SELECT t.xmin::text::bigint AS x) AS v";
/// Whether the before report's snapshot (`$1`) saw the row: frozen, or committed before it.
const SEEN: &str = "(v.x < 3 OR pg_visible_in_snapshot((s.cur - ((s.cur - v.x) & 4294967295))::text::xid8, $1::text::pg_snapshot))";

// Fix text formatting session locals so identical rows hash identically across servers.
const SETTINGS: &str = "SET LOCAL TimeZone = 'UTC'; SET LOCAL DateStyle = 'ISO'; \
    SET LOCAL IntervalStyle = 'postgres'; SET LOCAL bytea_output = 'hex'; \
    SET LOCAL extra_float_digits = 1; SET LOCAL lc_monetary = 'C'; SET LOCAL search_path = ''";

const HEADER: &str = "SELECT current_user::text, \
    (SELECT rolsuper OR rolbypassrls FROM pg_catalog.pg_roles WHERE rolname = current_user), \
    current_database()::text, to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'), \
    current_setting('server_version'), pg_current_snapshot()::text";

const TABLES: &str = "SELECT n.nspname::text, c.relname::text, \
    coalesce(array_agg(a.attname::text ORDER BY a.attname) FILTER (WHERE a.attname IS NOT NULL), '{}') \
    FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
    LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped AND a.attgenerated = '' \
    WHERE c.relkind = 'r' AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
    AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp\\_%' \
    GROUP BY n.nspname, c.relname ORDER BY n.nspname, c.relname";

/// What became of the names a report taken before the store took the domain names holds
/// (`services/store/renames.tsv`: kind, old name, new name), so that report compares a table with the one it became.
#[derive(Default)]
struct Renames {
    /// A table's old name to its name now.
    tables: HashMap<&'static str, &'static str>,
    /// A table's old name and a column's old name to the column's name now.
    columns: HashMap<(&'static str, &'static str), &'static str>,
    /// Tables, by their old names, whose rows a migration wrote again in place: their digests cannot be compared.
    rewritten: HashSet<&'static str>,
}

fn renames() -> Renames {
    let mut renames = Renames::default();
    let lines = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../services/store/renames.tsv"
    ))
    .lines();
    for line in lines {
        let mut fields = line.split('\t');
        let (Some(kind), Some(was), Some(is)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        match kind {
            "table" => {
                renames.tables.insert(was, is);
            }
            "rows" => {
                renames.rewritten.insert(was);
            }
            "column" => {
                if let (Some((table, column)), Some((_, now))) =
                    (was.rsplit_once('.'), is.rsplit_once('.'))
                {
                    renames.columns.insert((table, column), now);
                }
            }
            _ => {}
        }
    }
    renames
}

fn quote(id: &str) -> String {
    format!("\"{}\"", id.replace('"', "\"\""))
}

async fn scan(
    tx: &Transaction<'_>,
    schema: &str,
    table: &str,
    columns: &[String],
    boundary: &str,
) -> Result<(Part, Part), Error> {
    let cols: Vec<_> = columns.iter().map(|c| format!("t.{}", quote(c))).collect();
    let sql = format!(
        "SELECT old, count(*), sum(('x' || substr(h, 1, 16))::bit(64)::bigint)::text, \
         sum(('x' || substr(h, 17, 16))::bit(64)::bigint)::text \
         FROM (SELECT md5(ROW({row})::text) AS h, x < 3 OR pg_visible_in_snapshot((s.cur - ((s.cur - x) & 4294967295))::text::xid8, $1::text::pg_snapshot) AS old \
         FROM {s}.{t} AS t, (SELECT pg_snapshot_xmax(pg_current_snapshot())::text::bigint AS cur) AS s, \
         LATERAL (SELECT t.xmin::text::bigint AS x) AS v) AS r GROUP BY old",
        row = cols.join(", "),
        s = quote(schema),
        t = quote(table)
    );
    let (mut old, mut added) = ((0, Digest::default()), (0, Digest::default()));
    for r in tx.query(&sql, &[&boundary]).await? {
        let half = |i| {
            r.get::<_, String>(i)
                .parse::<i128>()
                .map(|s| s as u64)
                .expect("bigint sum")
        };
        let part = (
            r.get(1),
            Digest {
                high: half(2),
                low: half(3),
            },
        );
        if r.get(0) {
            old = part;
        } else {
            added = part;
        }
    }
    Ok((old, added))
}

/// A migration that sets one column of a table from one value to another in place: its rows then differ from a report
/// taken before it, though no row was lost. `table` is the table's name now.
struct InPlace {
    migration: &'static str,
    table: &'static str,
    column: &'static str,
    from: &'static str,
    to: &'static str,
}

/// 0212 names the goals domain as the source of its change events (services/store/migrations/0212_events_source_goals.sql).
const IN_PLACE: &[InPlace] = &[InPlace {
    migration: "0212",
    table: "public.events",
    column: "source",
    from: "work",
    to: "goals",
}];

/// Rows of a table set in place by a migration that ran after the before report, and rows added beside them.
struct SetInPlace {
    set: i64,
    added: i64,
}

/// Whether a table differs from the before report only by an `IN_PLACE` migration that ran after that report. The rows
/// that migration wrote are the ones whose `xmin` is its ledger row's, since `migrate` commits each migration with its
/// ledger row in one transaction. They must all hold `to`; with `from` put back, they and the rows the report already
/// saw must give the report's count and digest. Any other change to the table, a row written again later, or the
/// migration applied before the report, stays a change.
async fn set_in_place(
    tx: &Transaction<'_>,
    name: &str,
    columns: &[String],
    boundary: &str,
    prev: Part,
) -> Result<Option<SetInPlace>, Error> {
    let Some(rule) = IN_PLACE
        .iter()
        .find(|r| r.table == name && columns.iter().any(|c| c == r.column))
    else {
        return Ok(None);
    };
    let (schema, table) = name.split_once('.').expect("schema.table");
    let ledger = tx
        .query_opt(
            &format!(
                "SELECT v.x, {SEEN} FROM public.schema_migrations AS t, {NOW} WHERE t.version = $2"
            ),
            &[&boundary, &rule.migration],
        )
        .await?;
    let Some(ledger) = ledger else {
        return Ok(None);
    };
    let (by, seen): (i64, bool) = (ledger.get(0), ledger.get(1));
    if seen {
        return Ok(None);
    }
    let cols: Vec<_> = columns
        .iter()
        .map(|c| {
            if c == rule.column {
                format!(
                    "CASE WHEN v.x = $2 THEN $3::text ELSE t.{q} END",
                    q = quote(c)
                )
            } else {
                format!("t.{}", quote(c))
            }
        })
        .collect();
    let sql = format!(
        "SELECT part, count(*), sum(('x' || substr(h, 1, 16))::bit(64)::bigint)::text, \
         sum(('x' || substr(h, 17, 16))::bit(64)::bigint)::text, count(*) FILTER (WHERE NOT set_to) \
         FROM (SELECT md5(ROW({row})::text) AS h, t.{col} IS NOT DISTINCT FROM $4 AS set_to, \
         CASE WHEN {SEEN} THEN 'seen' WHEN v.x = $2 THEN 'set' ELSE 'added' END AS part \
         FROM {s}.{t} AS t, {NOW}) AS r GROUP BY part",
        row = cols.join(", "),
        col = quote(rule.column),
        s = quote(schema),
        t = quote(table)
    );
    let (mut seen, mut set, mut added) = ((0, Digest::default()), (0, Digest::default()), 0);
    for r in tx
        .query(&sql, &[&boundary, &by, &rule.from, &rule.to])
        .await?
    {
        let half = |i| {
            r.get::<_, String>(i)
                .parse::<i128>()
                .map(|s| s as u64)
                .expect("bigint sum")
        };
        let part = (
            r.get::<_, i64>(1),
            Digest {
                high: half(2),
                low: half(3),
            },
        );
        match r.get::<_, &str>(0) {
            "seen" => seen = part,
            "set" if r.get::<_, i64>(4) == 0 => set = part,
            "set" => return Ok(None),
            _ => added = part.0,
        }
    }
    let total = (seen.0 + set.0, seen.1 + set.1);
    Ok((set.0 > 0 && total == prev).then_some(SetInPlace { set: set.0, added }))
}

async fn compare(
    tx: &Transaction<'_>,
    before: &Report,
    scanned: &[(Table, (Part, Part))],
) -> Result<Compared, Error> {
    let now: HashMap<_, _> = scanned
        .iter()
        .map(|p| ((&*p.0.schema, &*p.0.table), p))
        .collect();
    let mut cmp = Compared {
        before_taken_at: before.taken_at.clone(),
        before_database: before.database.clone(),
        missing: Vec::new(),
        changed: Vec::new(),
        rewritten: Vec::new(),
        added_tables: Vec::new(),
        added_columns: Vec::new(),
        added_rows: Vec::new(),
        same: 0,
        verdict: Verdict::OnlyAdditions,
    };
    let diff = |a: &[String], b: &[String]| {
        a.iter()
            .filter(|c| !b.contains(c))
            .cloned()
            .collect::<Vec<_>>()
    };
    let renames = renames();
    for had in &before.tables {
        let was = format!("{}.{}", had.schema, had.table);
        let kept = now
            .get(&(&*had.schema, &*had.table))
            .map(|t| (&*was, t, false));
        let found = kept.or_else(|| {
            let is = *renames.tables.get(&*was)?;
            Some((is, now.get(&is.split_once('.')?)?, true))
        });
        let Some((name, (t, split), moved)) = found else {
            cmp.missing.push(TableColumns {
                table: was,
                columns: Vec::new(),
            });
            continue;
        };
        let name = name.to_owned();
        // The report's columns by their names now, in the report's order: the digest follows that order.
        let columns: Vec<String> = had
            .columns
            .iter()
            .map(|c| match renames.columns.get(&(&*was, &**c)) {
                Some(now) if !t.columns.contains(c) => (*now).to_owned(),
                _ => c.clone(),
            })
            .collect();
        let (gone, added) = (diff(&columns, &t.columns), diff(&t.columns, &columns));
        if !added.is_empty() {
            cmp.added_columns.push(TableColumns {
                table: name.clone(),
                columns: added,
            });
        }
        if !gone.is_empty() {
            cmp.missing.push(TableColumns {
                table: name,
                columns: gone,
            });
            continue;
        }
        let (old, new) = if t.columns == columns {
            *split
        } else {
            scan(tx, &t.schema, &t.table, &columns, &before.boundary).await?
        };
        let (prev, total) = ((had.rows, had.hash), (old.0 + new.0, old.1 + new.1));
        if old == prev {
            if new.0 == 0 {
                cmp.same += 1;
            } else {
                cmp.added_rows.push(Rows {
                    table: name,
                    rows: new.0,
                });
            }
        } else if total == prev {
            // Whole-table rewrite (such as a dump/restore) moves all rows past the old snapshot.
            cmp.same += 1;
        } else if moved && renames.rewritten.contains(&*was) && total.0 == prev.0 {
            cmp.rewritten.push(Rows {
                table: name,
                rows: total.0,
            });
        } else if let Some(found) =
            set_in_place(tx, &name, &columns, &before.boundary, prev).await?
        {
            cmp.rewritten.push(Rows {
                table: name.clone(),
                rows: found.set,
            });
            if found.added > 0 {
                cmp.added_rows.push(Rows {
                    table: name,
                    rows: found.added,
                });
            }
        } else {
            cmp.changed.push(Changed {
                table: name,
                before_rows: prev.0,
                rows: total.0,
            });
        }
    }
    let had: HashSet<String> = before
        .tables
        .iter()
        .flat_map(|t| {
            let was = format!("{}.{}", t.schema, t.table);
            [
                renames.tables.get(&*was).map(|is| (*is).to_owned()),
                Some(was),
            ]
        })
        .flatten()
        .collect();
    cmp.added_tables = scanned
        .iter()
        .map(|(t, _)| format!("{}.{}", t.schema, t.table))
        .filter(|name| !had.contains(name))
        .collect();
    if !cmp.missing.is_empty() || !cmp.changed.is_empty() {
        cmp.verdict = Verdict::Changed;
    }
    Ok(cmp)
}

pub async fn run(file: &str, flags: &[&str]) -> Result<(), Error> {
    let before = match flags {
        [] => None,
        ["--before", path] => {
            let r: Report = serde_json::from_str(&fs::read_to_string(path)?)
                .map_err(|e| Error::Storage(format!("{path}: {e}")))?;
            if r.version != VERSION {
                return Err(Error::Storage(format!(
                    "{path} is a report of version {}; this command reads version {VERSION}",
                    r.version
                )));
            }
            Some(r)
        }
        _ => return Err(Error::Usage),
    };
    if Path::new(file).try_exists()? {
        return Err(Error::Storage(format!("{file} already exists")));
    }
    let mut client = owner_client().await?;
    let tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    tx.batch_execute(SETTINGS).await?;
    let header = tx.query_one(HEADER, &[]).await?;
    if !header.get::<_, bool>(1) {
        let role: String = header.get(0);
        return Err(Error::Storage(format!(
            "the role {role} is neither a superuser nor bypasses row-level security, so it would count only the \
             rows its policies show; connect as the store's owner"
        )));
    }
    let own: String = header.get(5);
    let boundary = before.as_ref().map_or(&own, |b| &b.boundary);

    let mut scanned = Vec::new();
    for row in tx.query(TABLES, &[]).await? {
        let (schema, table, columns): (String, String, Vec<String>) =
            (row.get(0), row.get(1), row.get(2));
        let (old, added) = scan(&tx, &schema, &table, &columns, boundary).await?;
        let t = Table {
            schema,
            table,
            columns,
            rows: old.0 + added.0,
            hash: old.1 + added.1,
        };
        scanned.push((t, (old, added)));
    }
    let compared = match &before {
        Some(before) => Some(compare(&tx, before, &scanned).await?),
        None => None,
    };
    let report = Report {
        version: VERSION,
        database: header.get(2),
        taken_at: header.get(3),
        server_version: header.get(4),
        boundary: own,
        tables: scanned.into_iter().map(|(t, _)| t).collect(),
        compared,
    };

    let partial = format!("{file}.partial");
    let json = serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
    fs::write(&partial, json + "\n")?;
    fs::rename(&partial, file)?;
    let rows: i64 = report.tables.iter().map(|t| t.rows).sum();
    println!("{} tables, {rows} rows, {file}", report.tables.len());
    let Some(c) = &report.compared else {
        return Ok(());
    };
    let v = if c.verdict == Verdict::OnlyAdditions {
        "only additions"
    } else {
        "changed"
    };
    println!("verdict: {v}\nsame: {} tables", c.same);
    for m in &c.missing {
        match m.columns.as_slice() {
            [] => println!("missing table: {}", m.table),
            cols => println!("missing columns: {} ({})", m.table, cols.join(", ")),
        }
    }
    for ch in &c.changed {
        println!(
            "changed: {} ({} rows before, {} now)",
            ch.table, ch.before_rows, ch.rows
        );
    }
    for r in &c.rewritten {
        println!(
            "rewritten by a migration: {} ({} rows, as before)",
            r.table, r.rows
        );
    }
    for t in &c.added_tables {
        println!("added table: {t}");
    }
    for a in &c.added_columns {
        println!("added columns: {} ({})", a.table, a.columns.join(", "));
    }
    for a in &c.added_rows {
        println!("added rows: {} ({})", a.table, a.rows);
    }
    if c.verdict == Verdict::OnlyAdditions {
        Ok(())
    } else {
        Err(Error::Storage(
            "something the before report recorded is missing or changed".into(),
        ))
    }
}
