//! Creating, opening and reading the database file.

use crate::{
    Flush, HubState, Item, Limits, Mirror, Module, Output, RESERVE_BYTES, Result, SCHEMA, Steps,
    Store, StoreError, Subscription, exchange, hex, unhex,
};
use dolly_graph::{Graph, Plan, compile};
use rusqlite::{Connection, OpenFlags, Row};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const TABLES: &str = "
-- Single values: layout version, secret key, connections, limits, configuration.
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT, WITHOUT ROWID;
CREATE TABLE module(
    name TEXT PRIMARY KEY,
    identity TEXT NOT NULL UNIQUE,
    generation INTEGER NOT NULL,        -- processes started so far
    version INTEGER NOT NULL,           -- commits so far
    state TEXT NOT NULL,
    command TEXT NOT NULL,              -- digest of the last commit
    paused INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
-- Message bodies, once each, from the sender's commit until every reader is done.
CREATE TABLE message(
    module TEXT NOT NULL, version INTEGER NOT NULL, port TEXT NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY(module, version)
) STRICT;
-- Queued and not yet published.
CREATE TABLE outbox(port TEXT, version INTEGER, PRIMARY KEY(port, version)) STRICT, WITHOUT ROWID;
CREATE TABLE hub(name TEXT PRIMARY KEY, head INTEGER NOT NULL) STRICT, WITHOUT ROWID;
-- Published messages in the order of each hub.
CREATE TABLE delivery(
    hub TEXT, sequence INTEGER, module TEXT NOT NULL, version INTEGER NOT NULL,
    PRIMARY KEY(hub, sequence)
) STRICT, WITHOUT ROWID;
CREATE TABLE subscription(
    hub TEXT, port TEXT,
    received INTEGER NOT NULL,          -- moved into the private queue up to here
    consumed INTEGER NOT NULL,          -- taken out by the module up to here
    PRIMARY KEY(hub, port)
) STRICT, WITHOUT ROWID;
CREATE TABLE last_source(port TEXT PRIMARY KEY, hub TEXT NOT NULL) STRICT, WITHOUT ROWID;
CREATE TABLE loop(members TEXT PRIMARY KEY, remaining INTEGER NOT NULL) STRICT, WITHOUT ROWID;
-- Control operations already carried out, to answer a repeated request.
CREATE TABLE operation(
    id TEXT PRIMARY KEY, number INTEGER NOT NULL UNIQUE, request TEXT NOT NULL, result TEXT NOT NULL
) STRICT;
";

fn connect(path: &Path, flags: OpenFlags) -> Result<Connection> {
    let db = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(Duration::from_secs(2))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "FULL")?;
    db.pragma_update(None, "journal_size_limit", 16 << 20)?;
    db.set_prepared_statement_cache_capacity(64);
    Ok(db)
}

pub(crate) fn create(
    path: &Path,
    graph: &Graph,
    limits: &Limits,
    identities: &BTreeMap<String, String>,
    configuration: &Value,
) -> Result<Store> {
    let plan = compile(graph)?;
    limits.validate().map_err(StoreError::Refused)?;
    if !identities.keys().eq(graph.ports.keys()) {
        return Err(StoreError::Refused("every module needs exactly one identity".into()));
    }
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|e| StoreError::Refused(e.to_string()))?;

    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;
    let mut db = connect(path, flags)?;
    let tx = db.transaction()?;
    tx.execute_batch(TABLES)?;
    let graph_text = serde_json::to_string(graph).expect("a graph serializes");
    let limits_text = serde_json::to_string(limits).expect("limits serialize");
    for (key, value) in [
        ("schema", SCHEMA.to_string()),
        ("secret", hex(&secret)),
        ("graph", graph_text),
        ("limits", limits_text),
        ("cfg", "1".to_string()),
        ("configuration", dolly_json::canonical(configuration)),
    ] {
        tx.execute("INSERT INTO meta VALUES (?1, ?2)", (key, value))?;
    }
    for (name, identity) in identities {
        tx.execute("INSERT INTO module VALUES (?1, ?2, 0, 0, 'null', '', 0)", (name, identity))?;
    }
    for (name, hub) in &graph.hubs {
        tx.execute("INSERT INTO hub VALUES (?1, 0)", [name])?;
        for port in &hub.to {
            tx.execute("INSERT INTO subscription VALUES (?1, ?2, 0, 0)", (name, port))?;
        }
    }
    for l in &plan.loops {
        tx.execute("INSERT INTO loop VALUES (?1, ?2)", (l.members.join(","), l.budget as i64))?;
    }
    tx.commit()?;
    drop(db);
    open(path)
}

pub(crate) fn open(path: &Path) -> Result<Store> {
    let db = connect(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let meta = |key: &str| -> Result<String> {
        db.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .map_err(|e| StoreError::Corrupt(format!("{key} is not readable: {e}")))
    };
    let schema = meta("schema")?;
    if schema != SCHEMA.to_string() {
        let text = format!("table layout {schema} is not supported, this program uses {SCHEMA}");
        return Err(StoreError::Corrupt(text));
    }
    let corrupt =
        |key: &'static str| move |e: serde_json::Error| StoreError::Corrupt(format!("{key}: {e}"));
    let graph: Graph = serde_json::from_str(&meta("graph")?).map_err(corrupt("graph"))?;
    let limits: Limits = serde_json::from_str(&meta("limits")?).map_err(corrupt("limits"))?;
    let configuration =
        serde_json::from_str(&meta("configuration")?).map_err(corrupt("configuration"))?;
    let cfg = meta("cfg")?.parse().map_err(|_| StoreError::Corrupt("cfg".into()))?;
    let secret = unhex(&meta("secret")?)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| StoreError::Corrupt("secret".into()))?;
    let plan = compile(&graph)?;
    let page: i64 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    let pages = ((limits.store_bytes + RESERVE_BYTES) / page as u64) as i64;
    db.query_row(&format!("PRAGMA max_page_count = {pages}"), [], |_| Ok(()))?;
    let mirror = mirror(&db, &graph, &plan)?;
    Ok(Store {
        moves: exchange::moves(&graph),
        db,
        flush: Flush::Now,
        deferred: false,
        unflushed: false,
        log: None,
        secret,
        graph,
        plan,
        limits,
        cfg,
        configuration,
        mirror,
        last_move: BTreeMap::new(),
        arrivals: HashMap::new(),
        steps: Steps::default(),
    })
}

/// Reads everything except message bodies and checks that it fits together.
pub(crate) fn mirror(db: &Connection, graph: &Graph, plan: &Plan) -> Result<Mirror> {
    let corrupt = |m: String| StoreError::Corrupt(m);
    let mut m = Mirror::default();
    rows(
        db,
        "SELECT name, identity, generation, version, state, command, paused FROM module",
        |r| {
            let state: String = r.get(4)?;
            let module = Module {
                identity: r.get(1)?,
                generation: number(r, 2)?,
                version: number(r, 3)?,
                state: Arc::from(state),
                command: r.get(5)?,
                paused: r.get::<_, i64>(6)? != 0,
            };
            m.modules.insert(r.get(0)?, module);
            Ok(())
        },
    )?;
    if !m.modules.keys().eq(graph.ports.keys()) {
        return Err(corrupt("modules do not match the connections".into()));
    }

    let mut sizes: HashMap<(Arc<str>, u64), u64> = HashMap::new();
    let sql = "SELECT module, version, length(CAST(body AS BLOB)) FROM message";
    rows(db, sql, |r| {
        let module: String = r.get(0)?;
        sizes.insert((Arc::from(module), number(r, 1)?), number(r, 2)?);
        Ok(())
    })?;
    let mut used = 0;

    m.outputs = plan.routes.keys().map(|p| (p.clone(), Output::default())).collect();
    let mut queued: Vec<(String, u64)> = Vec::new();
    rows(db, "SELECT port, version FROM outbox ORDER BY port, version", |r| {
        queued.push((r.get(0)?, number(r, 1)?));
        Ok(())
    })?;
    for (port, version) in queued {
        let sender: Arc<str> = Arc::from(dolly_graph::split_address(&port).0);
        let (Some(bytes), Some(output)) = (sizes.get(&(sender, version)), m.outputs.get_mut(&port))
        else {
            return Err(corrupt(format!(
                "queued message {version} of {port} has no body or route"
            )));
        };
        output.queue.push_back((version, *bytes));
        output.bytes += bytes;
        used += 1;
    }

    for port in plan.sources.keys() {
        m.subscriptions.insert(port.clone(), BTreeMap::new());
    }
    let mut unexpected = None;
    rows(db, "SELECT hub, port, received, consumed FROM subscription", |r| {
        let (hub, port): (String, String) = (r.get(0)?, r.get(1)?);
        let s = Subscription { received: number(r, 2)?, consumed: number(r, 3)?, bytes: 0 };
        let known = plan.sources.get(&port).is_some_and(|hubs| hubs.contains(&hub));
        if !known || s.consumed > s.received {
            unexpected = Some(format!("{hub}/{port}"));
        } else {
            m.subscriptions.get_mut(&port).expect("inserted above").insert(hub, s);
        }
        Ok(())
    })?;
    let expected: usize = graph.hubs.values().map(|h| h.to.len()).sum();
    let found: usize = m.subscriptions.values().map(BTreeMap::len).sum();
    if unexpected.is_some() || found != expected {
        let text = unexpected.unwrap_or_else(|| format!("{found} of {expected}"));
        return Err(corrupt(format!("subscriptions do not match the connections: {text}")));
    }

    rows(db, "SELECT name, head FROM hub", |r| {
        m.hubs.insert(r.get(0)?, HubState { head: number(r, 1)?, ..HubState::default() });
        Ok(())
    })?;
    if !m.hubs.keys().eq(graph.hubs.keys()) {
        return Err(corrupt("hubs do not match the connections".into()));
    }
    for hub in graph.hubs.keys() {
        let base = m.consumed_by_all(graph, hub);
        m.hubs.get_mut(hub).expect("checked above").base = base;
    }
    let mut deliveries: Vec<(String, u64, Arc<str>, u64)> = Vec::new();
    rows(db, "SELECT hub, sequence, module, version FROM delivery ORDER BY hub, sequence", |r| {
        let module: String = r.get(2)?;
        deliveries.push((r.get(0)?, number(r, 1)?, Arc::from(module), number(r, 3)?));
        Ok(())
    })?;
    for (hub, sequence, module, version) in deliveries {
        let bytes = sizes.get(&(module.clone(), version)).copied();
        let state = m.hubs.get_mut(&hub);
        let (Some(bytes), Some(state)) = (bytes, state) else {
            return Err(corrupt(format!("{hub}/{sequence} has no body or hub")));
        };
        if sequence != state.base + state.items.len() as u64 + 1 {
            return Err(corrupt(format!("{hub}/{sequence} is out of sequence")));
        }
        *m.references.entry((module.clone(), version)).or_default() += 1;
        state.items.push_back(Item { module, version, bytes });
    }
    used += m.references.len();
    if used != sizes.len() {
        return Err(corrupt(format!("{used} of {} messages are in use", sizes.len())));
    }
    for (name, hub) in &m.hubs {
        if hub.base + hub.items.len() as u64 != hub.head {
            return Err(corrupt(format!("hub {name} misses messages before {}", hub.head)));
        }
        for port in &graph.hubs[name].to {
            let s = m.subscriptions.get_mut(port).and_then(|x| x.get_mut(name)).expect("checked");
            if s.received > hub.head {
                return Err(corrupt(format!("{name}/{port} is ahead of its hub")));
            }
            s.bytes = (s.consumed + 1..=s.received).map(|n| hub.item(n).bytes).sum();
        }
    }

    rows(db, "SELECT port, hub FROM last_source", |r| {
        m.last_source.insert(r.get(0)?, r.get(1)?);
        Ok(())
    })?;
    let mut budgets: BTreeMap<String, u64> = BTreeMap::new();
    rows(db, "SELECT members, remaining FROM loop", |r| {
        budgets.insert(r.get(0)?, number(r, 1)?);
        Ok(())
    })?;
    for l in &plan.loops {
        let remaining = budgets.remove(&l.members.join(","));
        m.budgets.push(remaining.ok_or_else(|| corrupt(format!("no budget for {:?}", l.members)))?);
    }
    Ok(m)
}

fn rows(
    db: &Connection,
    sql: &str,
    mut each: impl FnMut(&Row) -> rusqlite::Result<()>,
) -> Result<()> {
    let mut statement = db.prepare_cached(sql)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        each(row)?;
    }
    Ok(())
}

/// Reads a counter. Counters are never negative.
fn number(row: &Row, column: usize) -> rusqlite::Result<u64> {
    let n: i64 = row.get(column)?;
    u64::try_from(n).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, n))
}
