//! Creating, opening and reading the database file.

use crate::action::{Requested, wall_clock};
use crate::attachment::Attachment;
use crate::pace::{Balance, Bucket, Pacing};
use crate::{
    Flush, HubState, Item, Limits, Mirror, Module, Output, RESERVE_BYTES, Result, SCHEMA, Steps,
    Store, StoreError, Subscription, exchange, hex, unhex,
};
use dolly_graph::{Graph, LoopPolicy, Plan, compile};
use rusqlite::{Connection, OpenFlags, Row};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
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

/// What version 2 of the table layout has in addition to version 1.
const TABLES_2: &str = "
-- The latest configurations, including the current one.
CREATE TABLE history(
    cfg INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,                -- seconds since 1970
    configuration TEXT NOT NULL
) STRICT;
-- Requests of operators to modules.
CREATE TABLE action(
    number INTEGER PRIMARY KEY, module TEXT NOT NULL, name TEXT NOT NULL, value TEXT NOT NULL,
    state TEXT NOT NULL,                -- waiting, done, expired or cancelled
    requested INTEGER NOT NULL, expires INTEGER, finished INTEGER,
    version INTEGER                     -- of the module that carried it out
) STRICT;
-- Contents too large for a message. Numbers are not used again.
CREATE TABLE attachment(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    size INTEGER NOT NULL, stored INTEGER NOT NULL, complete INTEGER NOT NULL
) STRICT;
-- Chunks without an attachment are waiting to be deleted.
CREATE TABLE chunk(
    attachment INTEGER, number INTEGER, data BLOB NOT NULL, PRIMARY KEY(attachment, number)
) STRICT;
-- Messages that refer to attachments.
CREATE TABLE mention(
    module TEXT, version INTEGER, attachment INTEGER, PRIMARY KEY(module, version, attachment)
) STRICT, WITHOUT ROWID;
-- Modules that hold attachments, for as long as their process or longer.
CREATE TABLE holder(
    attachment INTEGER, module TEXT, lasting INTEGER NOT NULL, PRIMARY KEY(attachment, module)
) STRICT, WITHOUT ROWID;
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
    tx.execute_batch(TABLES_2)?;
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
    remember(&tx)?;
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
        let members = l.members.join(",");
        match l.policy {
            LoopPolicy::Budget(budget) => {
                tx.execute("INSERT INTO loop VALUES (?1, ?2)", (members, budget as i64))?;
            }
            LoopPolicy::Pace(pace) => {
                tx.execute(
                    "INSERT INTO meta VALUES ('pace/' || ?1, ?2)",
                    (members, Bucket::new(pace).encode()),
                )?;
            }
        }
    }
    tx.commit()?;
    drop(db);
    open(path)
}

/// Copies the current configuration into the history.
pub(crate) fn remember(db: &Connection) -> Result<()> {
    db.execute(
        "INSERT INTO history SELECT CAST(c.value AS INTEGER), ?1, x.value FROM meta c, meta x
         WHERE c.key = 'cfg' AND x.key = 'configuration'",
        [wall_clock() as i64],
    )?;
    Ok(())
}

/// Adds what earlier versions of this program did not know. Files that a later
/// version has changed are refused.
fn upgrade(db: &mut Connection) -> Result<()> {
    let sql = "SELECT value FROM meta WHERE key = 'schema'";
    let schema: String = db.query_row(sql, [], |r| r.get(0))?;
    if schema == "1" {
        let tx = db.transaction()?;
        tx.execute_batch(TABLES_2)?;
        remember(&tx)?;
        tx.execute("UPDATE meta SET value = '2' WHERE key = 'schema'", [])?;
        tx.commit()?;
    }
    Ok(())
}

pub(crate) fn set_page_limit(db: &Connection, bytes: u64) -> Result<()> {
    let page: i64 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    let pages = (bytes + RESERVE_BYTES) / page as u64;
    db.query_row(&format!("PRAGMA max_page_count = {pages}"), [], |_| Ok(()))?;
    Ok(())
}

pub(crate) fn open(path: &Path) -> Result<Store> {
    let mut db = connect(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    upgrade(&mut db)?;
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
    limits.validate().map_err(StoreError::Corrupt)?;
    let configuration =
        serde_json::from_str(&meta("configuration")?).map_err(corrupt("configuration"))?;
    let cfg = meta("cfg")?.parse().map_err(|_| StoreError::Corrupt("cfg".into()))?;
    let secret = unhex(&meta("secret")?)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| StoreError::Corrupt("secret".into()))?;
    let plan = compile(&graph)?;
    set_page_limit(&db, limits.store_bytes)?;
    let mirror = mirror(&db, &graph, &plan)?;
    Ok(Store {
        moves: exchange::moves(&graph),
        pacing: Pacing::new(&plan),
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
        arrivals: HashMap::new(),
        sealed: BTreeSet::new(),
        pending_queue_limits: None,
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
    crate::current::restore(db, graph, &mut m)?;
    for (name, module) in &m.modules {
        dolly_json::parse(module.state.as_bytes())
            .map_err(|e| corrupt(format!("invalid saved state of {name}: {e}")))?;
    }
    let expiry = "SELECT name, value FROM module JOIN meta ON key = 'expired_through/' || name";
    let mut expired: Vec<(String, String)> = Vec::new();
    rows(db, expiry, |r| {
        expired.push((r.get(0)?, r.get(1)?));
        Ok(())
    })?;
    for (name, text) in expired {
        let through = text
            .parse::<u64>()
            .ok()
            .filter(|n| *n <= m.modules[&name].version)
            .ok_or_else(|| corrupt(format!("invalid receipt version for {name}")))?;
        m.expired_through.insert(name, through);
    }
    // Databases from before exchange order was saved have no such rows.
    let turns = "SELECT name, value FROM module JOIN meta ON key = 'last_move/' || name";
    rows(db, turns, |r| {
        m.last_move.insert(r.get(0)?, r.get(1)?);
        Ok(())
    })?;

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
        let state = m.hubs.get_mut(hub).expect("checked above");
        state.base = base;
        state.staged = graph.hubs[hub].from.iter().map(|p| m.outputs[p].queue.len() as u64).sum();
    }
    let mut deliveries: Vec<(String, u64, Arc<str>, u64)> = Vec::new();
    rows(db, "SELECT hub, sequence, module, version FROM delivery ORDER BY hub, sequence", |r| {
        let module: String = r.get(2)?;
        deliveries.push((r.get(0)?, number(r, 1)?, Arc::from(module), number(r, 3)?));
        Ok(())
    })?;
    for (hub, sequence, module, version) in deliveries {
        if !m.modules.contains_key(module.as_ref()) {
            return Err(corrupt(format!("{hub}/{sequence} has no sender {module}")));
        }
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
    let waiting_messages: BTreeSet<(Arc<str>, u64)> = sizes.keys().cloned().collect();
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
    let shown = "SELECT substr(key, length('peeked_source/') + 1), value
                 FROM meta WHERE key GLOB 'peeked_source/*'";
    rows(db, shown, |r| {
        m.peeked_source.insert(r.get(0)?, r.get(1)?);
        Ok(())
    })?;
    for (port, hub) in &m.peeked_source {
        let source = m.subscriptions.get(port).and_then(|s| s.get(hub));
        if source.is_none_or(|s| s.items() == 0) {
            return Err(corrupt(format!("{port} has no waiting message from {hub}")));
        }
    }
    let mut budgets: BTreeMap<String, u64> = BTreeMap::new();
    rows(db, "SELECT members, remaining FROM loop", |r| {
        budgets.insert(r.get(0)?, number(r, 1)?);
        Ok(())
    })?;
    let mut paced: BTreeMap<String, String> = BTreeMap::new();
    rows(
        db,
        "SELECT substr(key, length('pace/') + 1), value FROM meta WHERE key GLOB 'pace/*'",
        |r| {
            paced.insert(r.get(0)?, r.get(1)?);
            Ok(())
        },
    )?;
    for l in &plan.loops {
        let members = l.members.join(",");
        m.balances.push(match l.policy {
            LoopPolicy::Budget(_) => {
                let remaining = budgets
                    .remove(&members)
                    .ok_or_else(|| corrupt(format!("no budget for {members}")))?;
                Balance::Budget(remaining)
            }
            LoopPolicy::Pace(pace) => {
                let state = paced
                    .remove(&members)
                    .ok_or_else(|| corrupt(format!("no pacing state for {members}")))?;
                Balance::Pace(Bucket::decode(&state, pace, &l.members)?)
            }
        });
    }
    if !paced.is_empty() || !budgets.is_empty() {
        return Err(corrupt("saved loop balances do not match the graph".into()));
    }

    let sql = "SELECT number, module, name, value, expires FROM action WHERE state = 'waiting'
               ORDER BY number";
    let mut requests: Vec<(String, Requested, String)> = Vec::new();
    rows(db, sql, |r| {
        let expires = r.get::<_, Option<i64>>(4)?.map(|t| t as u64);
        let (number, name) = (number(r, 0)?, r.get(2)?);
        let request = Requested { number, name, values: Value::Null, expires };
        requests.push((r.get(1)?, request, r.get(3)?));
        Ok(())
    })?;
    for (module, mut request, values) in requests {
        request.values = serde_json::from_str(&values)
            .map_err(|e| corrupt(format!("action {}: {e}", request.number)))?;
        if !m.modules.contains_key(&module) {
            return Err(corrupt(format!("action {} has no module", request.number)));
        }
        m.actions.entry(module).or_default().push_back(request);
    }
    attachments(db, &mut m, &waiting_messages)?;
    Ok(m)
}

fn attachments(
    db: &Connection,
    m: &mut Mirror,
    messages: &BTreeSet<(Arc<str>, u64)>,
) -> Result<()> {
    let corrupt = |m: String| Err(StoreError::Corrupt(m));
    rows(db, "SELECT id, size, stored, complete FROM attachment", |r| {
        let attachment = Attachment {
            size: number(r, 1)?,
            stored: number(r, 2)?,
            complete: r.get(3)?,
            mentions: 0,
            holders: BTreeMap::new(),
        };
        m.attachments.insert(number(r, 0)?, attachment);
        Ok(())
    })?;
    // Check only chunk numbers and lengths. The contents stay on disk.
    let problem: Option<i64> = db.query_row(
        "SELECT min(id) FROM attachment a WHERE
           stored < 0 OR stored > size OR complete != (size = stored)
           OR (NOT complete AND stored % ?1 != 0)
           OR (SELECT count(*) FROM chunk WHERE attachment = a.id) != (stored + ?1 - 1) / ?1
           OR EXISTS (SELECT 1 FROM chunk WHERE attachment = a.id AND
              (number < 0 OR number >= (stored + ?1 - 1) / ?1
               OR length(data) != min(?1, stored - number * ?1)))",
        [crate::CHUNK as i64],
        |r| r.get(0),
    )?;
    if let Some(id) = problem {
        return corrupt(format!("attachment {id} has inconsistent chunks"));
    }
    let mut links: Vec<(u64, String, Option<u64>, bool)> = Vec::new();
    rows(db, "SELECT attachment, module, NULL, lasting FROM holder", |r| {
        links.push((number(r, 0)?, r.get(1)?, None, r.get(3)?));
        Ok(())
    })?;
    rows(db, "SELECT attachment, module, version FROM mention", |r| {
        links.push((number(r, 0)?, r.get(1)?, Some(number(r, 2)?), false));
        Ok(())
    })?;
    for (id, module, version, lasting) in links {
        let Some(attachment) = m.attachments.get_mut(&id) else {
            return corrupt(format!("attachment {id} is needed, but does not exist"));
        };
        if !m.modules.contains_key(&module) {
            return corrupt(format!("attachment {id} is needed by no known module"));
        }
        match version {
            None => drop(attachment.holders.insert(module, lasting)),
            Some(version) => {
                let key = (Arc::from(module), version);
                if !messages.contains(&key) {
                    return corrupt(format!("attachment {id} is needed by no known message"));
                }
                attachment.mentions += 1;
                m.mentioned.entry(key).or_default().insert(id);
            }
        }
    }
    let unneeded = |a: &Attachment| a.mentions == 0 && a.holders.is_empty();
    if let Some((id, _)) = m.attachments.iter().find(|(_, a)| unneeded(a)) {
        return corrupt(format!("nobody needs attachment {id}"));
    }
    let sql = "SELECT DISTINCT attachment FROM chunk
               WHERE attachment NOT IN (SELECT id FROM attachment)";
    rows(db, sql, |r| {
        m.garbage.insert(number(r, 0)?);
        Ok(())
    })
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
