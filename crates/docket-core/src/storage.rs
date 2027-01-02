use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use crate::domain::{
    Alias, AliasMap, Comment, Event, IdentityCount, Item, RefusedCaller, RefusedDay, RefusedWrites,
    RelatedItemRef, RelatedRelation, Resolution, SortOrder, State, TagCount, TagMatch,
    TopicComment, TopicCount, Worker,
};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("not found")]
    NotFound,
    /// The requested transition is not legal from the item's current state
    /// (e.g. claiming an already-claimed item, or an owner mismatch).
    #[error("conflict: {0}")]
    Conflict(String),
    /// The request is well-formed JSON but its values are unusable (e.g. a
    /// blank `topic`/`title`) — distinct from `Conflict`, which is about
    /// state, not input shape.
    #[error("validation: {0}")]
    Validation(String),
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
}

pub type Result<T> = std::result::Result<T, StoreError>;

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_millis() as i64
}

/// A single connection guarded by a mutex. `claim`/`submit`/`approve` each
/// run one conditional `UPDATE ... WHERE state = ?` and check
/// `rows_affected`, so serializing access here is sufficient to make claim
/// exclusive: the loser's `UPDATE` matches zero rows because the winner's
/// write has already moved the row out of the expected state.
/// What `redact_item`/`redact_comment` write in place of leaked content — a
/// fixed sentinel, never a transformation of what was there, so grepping the
/// database or a comment thread for it can never turn up personal data
/// under another name. See ADR-0023.
const REDACTED: &str = "[redacted]";

pub struct Store {
    conn: Mutex<Connection>,
    /// Bumped by `invalidate_alias_cache` on every alias-table mutation.
    /// `alias_cache` records the generation it was built from, and
    /// `alias_map` re-checks this counter after reading rows, before storing
    /// them: releasing `conn` and then separately taking the cache's write
    /// lock leaves a window where a concurrent mutation lands and invalidates
    /// in between, and without this check the read that started before the
    /// mutation would overwrite that invalidation with the data it fetched
    /// beforehand. A monotonically increasing counter (rather than clearing
    /// the cache to `None`) makes that check possible: two loaders can tell
    /// which of them read a fresher snapshot.
    alias_generation: std::sync::atomic::AtomicU64,
    /// `identity_aliases` is read on nearly every query and written rarely, so
    /// it is cached whole rather than re-queried per comparison. `None` means
    /// "not loaded yet"; a `Some` is only trusted while its generation still
    /// matches `alias_generation` (see that field's doc comment).
    alias_cache: std::sync::RwLock<Option<(u64, AliasMap)>>,
}

impl Store {
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        // Before anything is created or rebuilt: a database whose comment table
        // is about to change shape is snapshotted first (see the function).
        snapshot_before_topic_comments(&conn, path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS workers (
                id TEXT PRIMARY KEY,
                topics TEXT NOT NULL,
                online INTEGER NOT NULL,
                registered_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS items (
                id TEXT PRIMARY KEY,
                topic TEXT NOT NULL,
                title TEXT NOT NULL,
                body TEXT,
                state TEXT NOT NULL,
                resolution TEXT,
                requester TEXT,
                assignee TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                archived_at INTEGER,
                seq INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_items_topic ON items(topic);
            CREATE INDEX IF NOT EXISTS idx_items_state ON items(state);
            -- Backs `seq`'s allocation (see migrate_add_item_seq / create_item):
            -- a single row advanced under the store's connection-wide mutex, so
            -- `seq` is race-free without any extra locking primitive. Not an
            -- AUTOINCREMENT rowid alias — items.id is already the declared
            -- PRIMARY KEY, and rowid reuse after delete_item would risk handing
            -- a deleted item's number to an unrelated new item. See ADR-0016.
            CREATE TABLE IF NOT EXISTS seq_counter (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                next INTEGER NOT NULL
            );
            -- Append-only activity log — created/transition/comment, never
            -- read back through turn/state. seq is event_seq_counter's
            -- output, not items.seq or item_comments.rowid: a cursor must
            -- never skip an event, and rowid is reused after DELETE.
            -- An event belongs to an item or to a topic, exactly one (ADR-0028):
            -- a topic comment records an event with no item behind it.
            CREATE TABLE IF NOT EXISTS item_events (
                seq INTEGER PRIMARY KEY,
                item_id TEXT REFERENCES items(id),
                topic TEXT,
                kind TEXT NOT NULL,
                actor TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                CHECK ((item_id IS NULL) <> (topic IS NULL))
            );
            CREATE INDEX IF NOT EXISTS idx_item_events_item ON item_events(item_id);
            CREATE TABLE IF NOT EXISTS event_seq_counter (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                next INTEGER NOT NULL
            );
            -- One identity, several spellings (ADR-0022). Storage keeps what
            -- was written everywhere else (ADR-0021); this table is what lets
            -- comparison fold two spellings without rewriting a single row,
            -- which is why declaring an alias applies retroactively.
            -- COLLATE NOCASE is declared on the column (not left to each
            -- query) because every query against this table already compares
            -- with COLLATE NOCASE, and SQLite only uses an index whose
            -- collation matches the comparison — without this, both the PK
            -- and the canonical index below are unusable, and the PK does
            -- not enforce case-insensitive uniqueness on alias. This
            -- diverges from the workers table's default-collation pattern
            -- deliberately: a later resolution step makes alias resolution
            -- decide who may approve an item, so one alias mapping to
            -- exactly one canonical must be enforced by the schema, not
            -- only by the connection mutex.
            CREATE TABLE IF NOT EXISTS identity_aliases (
                alias      TEXT PRIMARY KEY COLLATE NOCASE,
                canonical  TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_identity_aliases_canonical
                ON identity_aliases(canonical COLLATE NOCASE);
            CREATE TABLE IF NOT EXISTS item_tags (
                item_id TEXT NOT NULL REFERENCES items(id),
                tag     TEXT NOT NULL,
                PRIMARY KEY (item_id, tag)
            );
            CREATE INDEX IF NOT EXISTS idx_item_tags_tag ON item_tags(tag);
            -- A comment belongs to an item or to a topic, exactly one (ADR-0028).
            -- `seq` is comment_seq_counter's output, shared by both kinds: a
            -- reader's cursor must not depend on a millisecond time two comments
            -- can share, and rowid is reused after a delete.
            CREATE TABLE IF NOT EXISTS item_comments (
                id         TEXT PRIMARY KEY,
                item_id    TEXT REFERENCES items(id),
                topic      TEXT,
                author     TEXT NOT NULL,
                body       TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                seq        INTEGER NOT NULL,
                CHECK ((item_id IS NULL) <> (topic IS NULL))
            );
            CREATE INDEX IF NOT EXISTS idx_item_comments_item ON item_comments(item_id, created_at);
            CREATE TABLE IF NOT EXISTS comment_seq_counter (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                next INTEGER NOT NULL
            );
            -- Writes refused while the server was read-only (ADR-0030), one row per
            -- day and caller rather than per attempt, so a client retrying in a
            -- loop grows a number and not the table. `day` is a UTC date.
            CREATE TABLE IF NOT EXISTS refused_writes (
                day       TEXT NOT NULL,
                identity  TEXT NOT NULL,
                operation TEXT NOT NULL,
                client    TEXT NOT NULL,
                count     INTEGER NOT NULL,
                last_at   INTEGER NOT NULL,
                PRIMARY KEY (day, identity, operation, client)
            );
            -- At most one row: when the current read-only period began. Without
            -- it a day with no refusals cannot be told from a day on which
            -- nothing was being refused.
            CREATE TABLE IF NOT EXISTS read_only_period (
                id    INTEGER PRIMARY KEY CHECK (id = 1),
                since INTEGER NOT NULL
            );
            CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5(
                title, body, content='items', content_rowid='rowid'
            );
            CREATE TRIGGER IF NOT EXISTS items_fts_ai AFTER INSERT ON items BEGIN
                INSERT INTO items_fts(rowid, title, body) VALUES (new.rowid, new.title, new.body);
            END;
            CREATE TRIGGER IF NOT EXISTS items_fts_ad AFTER DELETE ON items BEGIN
                INSERT INTO items_fts(items_fts, rowid, title, body) VALUES('delete', old.rowid, old.title, old.body);
            END;
            CREATE TRIGGER IF NOT EXISTS items_fts_au AFTER UPDATE ON items BEGIN
                INSERT INTO items_fts(items_fts, rowid, title, body) VALUES('delete', old.rowid, old.title, old.body);
                INSERT INTO items_fts(rowid, title, body) VALUES (new.rowid, new.title, new.body);
            END;
            CREATE VIRTUAL TABLE IF NOT EXISTS comments_fts USING fts5(
                body, content='item_comments', content_rowid='rowid'
            );
            CREATE TRIGGER IF NOT EXISTS comments_fts_ai AFTER INSERT ON item_comments BEGIN
                INSERT INTO comments_fts(rowid, body) VALUES (new.rowid, new.body);
            END;
            CREATE TRIGGER IF NOT EXISTS comments_fts_ad AFTER DELETE ON item_comments BEGIN
                INSERT INTO comments_fts(comments_fts, rowid, body) VALUES('delete', old.rowid, old.body);
            END;
            CREATE TRIGGER IF NOT EXISTS comments_fts_au AFTER UPDATE ON item_comments BEGIN
                INSERT INTO comments_fts(comments_fts, rowid, body) VALUES('delete', old.rowid, old.body);
                INSERT INTO comments_fts(rowid, body) VALUES (new.rowid, new.body);
            END;",
        )?;
        migrate_owner_to_requester_assignee(&conn)?;
        migrate_add_archived_at(&conn)?;
        // Swaps the comment and event tables for the ADR-0028 shape on a
        // database that predates it. Must come before the comments_fts
        // 'rebuild' below: the swap re-creates the table the shadow index
        // reads from, so the index is only trustworthy after a rebuild.
        migrate_topic_comments(&conn)?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_item_comments_topic ON item_comments(topic, seq);
             CREATE UNIQUE INDEX IF NOT EXISTS idx_item_comments_seq ON item_comments(seq);
             INSERT OR IGNORE INTO comment_seq_counter (id, next)
                 VALUES (1, (SELECT COALESCE(MAX(seq), 0) + 1 FROM item_comments));",
        )?;
        // Must run after migrate_add_archived_at: on a database that
        // predates archived_at, the CREATE TABLE IF NOT EXISTS above is a
        // no-op (the table already exists), so the column doesn't exist
        // until the migration adds it. Indexing it any earlier would fail
        // with "no such column: archived_at" on exactly the legacy
        // databases this migration exists to upgrade.
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_items_archived_at ON items(archived_at)",
            [],
        )?;
        // Resyncs the external-content index against `items` on every open:
        // rows written before this virtual table existed are never covered by
        // the AFTER INSERT trigger, and an un-indexed row makes the AFTER
        // UPDATE trigger's 'delete' command fail the whole write. A row-diffing
        // backfill can't find those rows — `SELECT rowid FROM items_fts` reads
        // through to `items`, so it always reports every row as present.
        // 'rebuild' is idempotent and cheap at this project's scale.
        conn.execute("INSERT INTO items_fts(items_fts) VALUES('rebuild')", [])?;
        // Same rationale as items_fts above, applied to comments_fts.
        // item_comments now has one narrow update path — redact_comment
        // (see ADR-0023, which amends ADR-0009's original "no update API")
        // — which is exactly why comments_fts_au exists above: without it,
        // a redacted body would keep matching search_items by its
        // pre-redaction text in the shadow index, reproducing the exact
        // leak the operation exists to close. delete_item (ADR-0013)
        // cascades to item_comments too, which is why comments_fts_ad
        // exists.
        conn.execute(
            "INSERT INTO comments_fts(comments_fts) VALUES('rebuild')",
            [],
        )?;
        // Must run after both `rebuild`s above, not before: on a legacy
        // database, `items_fts` is freshly created and still empty at this
        // point in `open()` until 'rebuild' populates it. The backfill UPDATE
        // below fires `items_fts_au` (an UPDATE touches the row regardless of
        // which column changed), whose 'delete' command targets a rowid that
        // must already be indexed — exactly the failure mode the 'rebuild'
        // comment above describes ("an un-indexed row makes the AFTER UPDATE
        // trigger's 'delete' command fail the whole write"), observed here as
        // the migration returning `DatabaseCorrupt` when this ran earlier.
        migrate_add_item_seq(&conn)?;
        // Same reasoning as idx_items_archived_at above: must run after the
        // migration, since a legacy database's `seq` column doesn't exist
        // until migrate_add_item_seq adds it. UNIQUE guards against a bug in
        // that backfill ever assigning the same number twice.
        conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_items_seq ON items(seq)",
            [],
        )?;
        // Seeds a fresh database's counter to 1. A no-op on a database that
        // just ran migrate_add_item_seq's backfill (already inserted its own
        // row, set to continue from the highest existing seq).
        conn.execute(
            "INSERT OR IGNORE INTO seq_counter (id, next) VALUES (1, 1)",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO event_seq_counter (id, next) VALUES (1, 1)",
            [],
        )?;
        Ok(Store {
            conn: Mutex::new(conn),
            alias_generation: std::sync::atomic::AtomicU64::new(0),
            alias_cache: std::sync::RwLock::new(None),
        })
    }

    /// Records whether this server is refusing writes (ADR-0030). A period that
    /// is already running keeps its start across a restart; leaving read-only
    /// ends it. Refusals already counted are kept either way.
    pub fn set_read_only(&self, on: bool) -> Result<()> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        if on {
            conn.execute(
                "INSERT OR IGNORE INTO read_only_period (id, since) VALUES (1, ?1)",
                params![now_millis()],
            )?;
        } else {
            conn.execute("DELETE FROM read_only_period", [])?;
        }
        Ok(())
    }

    /// Counts one refused write against today (UTC) and its caller.
    pub fn record_refused_write(
        &self,
        identity: &str,
        operation: &str,
        client: &str,
    ) -> Result<()> {
        self.record_refused_write_at(now_millis(), identity, operation, client)
    }

    fn record_refused_write_at(
        &self,
        at: i64,
        identity: &str,
        operation: &str,
        client: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO refused_writes (day, identity, operation, client, count, last_at)
             VALUES (date(?1 / 1000, 'unixepoch'), ?2, ?3, ?4, 1, ?1)
             ON CONFLICT(day, identity, operation, client)
             DO UPDATE SET count = count + 1, last_at = excluded.last_at",
            params![at, identity, operation, client],
        )?;
        Ok(())
    }

    /// Refused writes by UTC day, newest first. Every day of the running
    /// read-only period is present, so a quiet day reads as an explicit zero;
    /// outside a period only the days that refused something are.
    pub fn refused_writes(&self) -> Result<RefusedWrites> {
        self.refused_writes_at(now_millis())
    }

    fn refused_writes_at(&self, now: i64) -> Result<RefusedWrites> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let since: Option<i64> = conn
            .query_row("SELECT since FROM read_only_period", [], |row| row.get(0))
            .optional()?;
        let mut days: std::collections::BTreeMap<String, RefusedDay> = Default::default();
        if let Some(since) = since {
            let mut stmt = conn.prepare(
                "WITH RECURSIVE span(day) AS (
                     SELECT date(?1 / 1000, 'unixepoch')
                     UNION ALL
                     SELECT date(day, '+1 day') FROM span
                     WHERE day < date(?2 / 1000, 'unixepoch')
                 ) SELECT day FROM span",
            )?;
            for day in stmt.query_map(params![since, now], |row| row.get::<_, String>(0))? {
                let day = day?;
                days.insert(day.clone(), RefusedDay::empty(day));
            }
        }
        let mut stmt = conn.prepare(
            "SELECT day, identity, operation, client, count, last_at FROM refused_writes
             ORDER BY day, count DESC, identity, operation, client",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                RefusedCaller {
                    identity: row.get(1)?,
                    operation: row.get(2)?,
                    client: row.get(3)?,
                    count: row.get(4)?,
                    last_at: row.get(5)?,
                },
            ))
        })?;
        for row in rows {
            let (day, caller) = row?;
            let entry = days
                .entry(day.clone())
                .or_insert_with(|| RefusedDay::empty(day));
            entry.count += caller.count;
            entry.callers.push(caller);
        }
        Ok(RefusedWrites {
            read_only_since: since,
            days: days.into_values().rev().collect(),
        })
    }

    /// Declares that `alias` names the same identity as `canonical`.
    ///
    /// Idempotent for the same pair (case-folded). Rejects, as `Conflict`:
    /// a chain in either direction, and re-pointing an existing alias at a
    /// different canonical — an alias silently changing meaning would move
    /// every item filed under it to a different identity, including who may
    /// approve them (ADR-0019). Blank or self-referential input is
    /// `Validation`, not `Conflict`: that's malformed input, not a state clash.
    pub fn put_alias(&self, alias: &str, canonical: &str) -> Result<Alias> {
        let alias = alias.trim();
        let canonical = canonical.trim();
        if alias.is_empty() || canonical.is_empty() {
            return Err(StoreError::Validation(
                "alias and canonical must not be blank".to_string(),
            ));
        }
        if crate::domain::identity_eq(alias, canonical) {
            return Err(StoreError::Validation(
                "alias must differ from canonical".to_string(),
            ));
        }
        let conn = self.conn.lock().expect("store mutex poisoned");
        let alias_is_a_canonical: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM identity_aliases WHERE canonical = ?1 COLLATE NOCASE)",
            params![alias],
            |row| row.get(0),
        )?;
        if alias_is_a_canonical {
            return Err(StoreError::Conflict(format!(
                "cannot alias {alias}: it is already the canonical of another alias"
            )));
        }
        let canonical_is_an_alias: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM identity_aliases WHERE alias = ?1 COLLATE NOCASE)",
            params![canonical],
            |row| row.get(0),
        )?;
        if canonical_is_an_alias {
            return Err(StoreError::Conflict(format!(
                "cannot point at {canonical}: it is itself an alias"
            )));
        }
        let existing: Option<(String, String, i64)> = conn
            .query_row(
                "SELECT alias, canonical, created_at FROM identity_aliases
                 WHERE alias = ?1 COLLATE NOCASE",
                params![alias],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((stored_alias, stored_canonical, created_at)) = existing {
            if crate::domain::identity_eq(&stored_canonical, canonical) {
                return Ok(Alias {
                    alias: stored_alias,
                    canonical: stored_canonical,
                    created_at,
                });
            }
            return Err(StoreError::Conflict(format!(
                "{alias} is already an alias of {stored_canonical}"
            )));
        }
        let now = now_millis();
        conn.execute(
            "INSERT INTO identity_aliases (alias, canonical, created_at) VALUES (?1, ?2, ?3)",
            params![alias, canonical, now],
        )?;
        drop(conn);
        self.invalidate_alias_cache();
        Ok(Alias {
            alias: alias.to_string(),
            canonical: canonical.to_string(),
            created_at: now,
        })
    }

    /// Every declared alias, newest first. `canonical` filters to one
    /// identity's variants, folded case like every identifier comparison.
    pub fn list_aliases(&self, canonical: Option<&str>) -> Result<Vec<Alias>> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut sql =
            String::from("SELECT alias, canonical, created_at FROM identity_aliases WHERE 1=1");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(c) = canonical {
            sql.push_str(" AND canonical = ? COLLATE NOCASE");
            args.push(Box::new(c.to_string()));
        }
        sql.push_str(" ORDER BY created_at DESC, alias ASC");
        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let rows = stmt.query_map(rusqlite::params_from_iter(param_refs), |row| {
            Ok(Alias {
                alias: row.get(0)?,
                canonical: row.get(1)?,
                created_at: row.get(2)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Withdraws a declaration. Not destructive to any item — the items filed
    /// under that spelling simply stop folding into the canonical, the exact
    /// inverse of `put_alias` applying retroactively.
    pub fn delete_alias(&self, alias: &str) -> Result<()> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let affected = conn.execute(
            "DELETE FROM identity_aliases WHERE alias = ?1 COLLATE NOCASE",
            params![alias.trim()],
        )?;
        drop(conn);
        if affected == 0 {
            return Err(StoreError::NotFound);
        }
        self.invalidate_alias_cache();
        Ok(())
    }

    /// The declared alias set, cached. Returns a clone: the table is small
    /// (one row per declared spelling) and cloning keeps callers from holding
    /// the lock across SQL, which would deadlock against `self.conn`.
    ///
    /// The generation is read before the cache is consulted and, on a miss,
    /// re-checked after the rows are read but before they're stored — a
    /// mutation that invalidates the cache while this call is still in
    /// flight bumps the generation, which makes that second check fail and
    /// this call skip caching its now-stale read instead of clobbering the
    /// invalidation with it. The rows it returns are still correct for the
    /// generation it observed; only the caching of them is skipped.
    pub fn alias_map(&self) -> Result<AliasMap> {
        use std::sync::atomic::Ordering;
        let generation = self.alias_generation.load(Ordering::Acquire);
        if let Some((cached_generation, map)) = self
            .alias_cache
            .read()
            .expect("alias cache poisoned")
            .as_ref()
            && *cached_generation == generation
        {
            return Ok(map.clone());
        }
        let map = AliasMap::from_rows(self.list_aliases(None)?);
        let mut cache = self.alias_cache.write().expect("alias cache poisoned");
        if self.alias_generation.load(Ordering::Acquire) == generation {
            *cache = Some((generation, map.clone()));
        }
        Ok(map)
    }

    fn invalidate_alias_cache(&self) {
        self.alias_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Registers a worker, or updates the registration that already exists.
    ///
    /// Idempotent by design — every session calls this on startup. An id that
    /// differs from a registered one only in case is *that* worker
    /// ([ADR-0021](../../../docs/decisions/ADR-0021-case-insensitive-identity.md)),
    /// so it lands on the existing row and the stored spelling wins; the
    /// returned `id` is that canonical spelling, which is how a caller whose
    /// derived id drifted learns the real one. Refusing the registration
    /// instead was considered and rejected: it would stop exactly the session
    /// whose id drifted from registering at all.
    ///
    /// Since ADR-0022, "the existing registration" is a matter of *identity*,
    /// not spelling — the lookup below matches every spelling in the id's
    /// declared alias group, not just the one hop `AliasMap::resolve` would
    /// pick. A worker that registered under a variant before an alias existed
    /// keeps whatever spelling is on its row (declaring an alias never
    /// rewrites storage — folding happens at comparison time); this lookup is
    /// what lets a later registration under any other spelling in the group
    /// still land on that same row instead of forking a second one.
    ///
    /// A legacy DB can hold several physical rows for one identity (each
    /// spelling registered before `put_alias` linked them). Registering folds
    /// them: the registration lands on the one row `pick_worker_row` names,
    /// its topics replace that row's, and the other rows of the group are
    /// deleted in the same transaction — a stale duplicate left behind would
    /// answer a later lookup with topics the worker no longer claims
    ///.
    pub fn register_worker(&self, id: &str, topics: &[String]) -> Result<Worker> {
        let topics_json = serde_json::to_string(topics).expect("Vec<String> always serializes");
        let aliases = self.alias_map()?;
        let group = aliases.group_of(id);
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let rows = group_worker_rows(&tx, &group)?;
        let canonical = pick_worker_row(&aliases, id, &rows)
            .map(|row| row.id.clone())
            .unwrap_or_else(|| aliases.resolve(id).to_string());
        tx.execute(
            "INSERT INTO workers (id, topics, online, registered_at) VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(id) DO UPDATE SET topics = excluded.topics, online = 1",
            params![canonical, topics_json, now_millis()],
        )?;
        if rows.len() > 1 {
            tx.execute(
                &format!(
                    "DELETE FROM workers WHERE {} AND id != ?{}",
                    identity_group_predicate("id", group.len()),
                    group.len() + 1
                ),
                rusqlite::params_from_iter(group.iter().chain(std::iter::once(&canonical))),
            )?;
        }
        tx.commit()?;
        Ok(Worker {
            id: canonical,
            topics: topics.to_vec(),
            online: true,
        })
    }

    pub fn create_item(
        &self,
        topic: &str,
        title: &str,
        body: Option<&str>,
        tags: &[String],
        requester: Option<&str>,
    ) -> Result<Item> {
        let topic = topic.trim();
        let title = title.trim();
        if topic.is_empty() {
            return Err(StoreError::Validation(
                "topic must not be blank".to_string(),
            ));
        }
        if title.is_empty() {
            return Err(StoreError::Validation(
                "title must not be blank".to_string(),
            ));
        }
        let requester = requester.map(str::trim).filter(|s| !s.is_empty());
        let id = Uuid::new_v4().to_string();
        let now = now_millis();
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        // Race-free under the store's connection-wide mutex — see
        // seq_counter's schema comment and ADR-0016.
        let seq: i64 = tx.query_row(
            "UPDATE seq_counter SET next = next + 1 WHERE id = 1 RETURNING next - 1",
            [],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO items (id, topic, title, body, state, resolution, requester, assignee, created_at, updated_at, seq)
             VALUES (?1, ?2, ?3, ?4, 'open', NULL, ?5, NULL, ?6, ?6, ?7)",
            params![id, topic, title, body, requester, now, seq],
        )?;
        for tag in tags {
            tx.execute(
                "INSERT INTO item_tags (item_id, tag) VALUES (?1, ?2)",
                params![id, tag],
            )?;
        }
        record_event(&tx, &id, "created", requester.unwrap_or("unknown"), now)?;
        tx.commit()?;
        Ok(Item {
            id,
            topic: topic.to_string(),
            title: title.to_string(),
            body: body.map(str::to_string),
            state: State::Open,
            resolution: None,
            requester: requester.map(str::to_string),
            assignee: None,
            turn: Item::turn_for(State::Open),
            open: true,
            tags: tags.to_vec(),
            created_at: now,
            updated_at: now,
            // The `created` event written just above is what a re-read would
            // find here, so this is the derived value, not a parallel one.
            state_since: Some(now),
            archived_at: None,
            seq,
        })
    }

    pub fn get_item(&self, id: &str) -> Result<Item> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Corrects `requester` on an item that already exists — whether or not
    /// it already has one.
    ///
    /// Two cases, and both have always been in scope: *backfilling* an item
    /// filed before a requester identity was available (or left blank by a
    /// migration), and *repairing* an identity that drifted — a typo, a
    /// renamed repo, two consumers spelling the same identity differently.
    /// [ADR-0019](../../../docs/decisions/ADR-0019-approve-reject-requester-match.md)
    /// names this the mitigation for exactly that second case, since a drifted
    /// `requester` otherwise hard-fails a legitimate `approve`/`reject`, and
    /// `approve_reject_conflict` points a caller here when it sees one.
    ///
    /// State-independent (works on a closed item too — this corrects metadata,
    /// it isn't a workflow transition). A change is recorded as a lifecycle
    /// comment naming both values, the same way every other why-bearing
    /// operation records its reason: this is the one edit that can silently
    /// move an item between two parties, so "who changed it, from what"
    /// belongs in the thread rather than only in `updated_at`. Setting the
    /// value it already has is a no-op — same idempotency the tag operations
    /// have, and it keeps a re-run from filling the thread with noise.
    pub fn set_item_requester(&self, id: &str, author: &str, requester: &str) -> Result<Item> {
        let requester = requester.trim();
        if requester.is_empty() {
            return Err(StoreError::Validation(
                "requester must not be blank".to_string(),
            ));
        }
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let previous = row_to_item(&conn, id)?
            .ok_or(StoreError::NotFound)?
            .requester;
        if previous.as_deref() == Some(requester) {
            return row_to_item(&conn, id)?.ok_or(StoreError::NotFound);
        }
        let now = now_millis();
        let affected = conn.execute(
            "UPDATE items SET requester = ?1, updated_at = ?2 WHERE id = ?3",
            params![requester, now, id],
        )?;
        if affected == 0 {
            return Err(StoreError::NotFound);
        }
        insert_lifecycle_comment(
            &conn,
            id,
            author,
            &format!(
                "requester: {} -> {requester}",
                previous.as_deref().unwrap_or("(unset)")
            ),
            now,
        )?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Corrects `topic` on an item that was filed under the wrong one.
    ///
    /// An alias ([ADR-0022](../../../docs/decisions/ADR-0022-identity-alias.md))
    /// is for a spelling people actually use; declaring one for a one-off typo
    /// would make the typo permanent schema. This is the item-level correction
    /// instead — the exact counterpart of `set_item_requester`.
    ///
    /// State-independent (works on a closed item too — this corrects metadata,
    /// it isn't a workflow transition). A change is recorded as a lifecycle
    /// comment naming both values, since this is the one edit that moves an
    /// item between topics and "moved from what" belongs in the thread.
    /// Setting the value it already has is a no-op, the same idempotency
    /// `set_item_requester` and the tag operations have.
    pub fn set_item_topic(&self, id: &str, author: &str, topic: &str) -> Result<Item> {
        let topic = topic.trim();
        if topic.is_empty() {
            return Err(StoreError::Validation(
                "topic must not be blank".to_string(),
            ));
        }
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let previous = row_to_item(&conn, id)?.ok_or(StoreError::NotFound)?.topic;
        if previous == topic {
            return row_to_item(&conn, id)?.ok_or(StoreError::NotFound);
        }
        let now = now_millis();
        let affected = conn.execute(
            "UPDATE items SET topic = ?1, updated_at = ?2 WHERE id = ?3",
            params![topic, now, id],
        )?;
        if affected == 0 {
            return Err(StoreError::NotFound);
        }
        insert_lifecycle_comment(
            &conn,
            id,
            author,
            &format!("topic: {previous} -> {topic}"),
            now,
        )?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Corrects `assignee` on an item — the exact counterpart of
    /// `set_item_requester` on the other side of the handshake: a workspace
    /// that claimed an item can vanish or get renamed, and nothing else can
    /// move a stale `assignee` off of it, since `claim_item` only claims an
    /// `open` item and `reopen_item` deliberately leaves `assignee`
    /// untouched.
    ///
    /// **Reassignment only — this never clears `assignee`.** The type here
    /// is `&str`, not `Option<&str>`, so there is no way to call this with
    /// "unset": unassigning an item is `reopen_item`'s job (it already picks
    /// `open` over `claimed` when `assignee` is `NULL`), and letting this
    /// operation null it too would leave two paths deciding the same field
    /// with no shared authority between them.
    ///
    /// State-independent (works on a closed item too — this corrects
    /// metadata, it isn't a workflow transition) and idempotent — setting
    /// the value it already has is a no-op, the same byte-equal comparison
    /// `set_item_requester` uses (not a case-folded one: `set_item_requester`
    /// exists precisely to repair a drifted *case*, so folding case here
    /// would make that class of correction unreachable through this
    /// operation). A real change is recorded as a lifecycle comment naming
    /// both values.
    pub fn set_item_assignee(&self, id: &str, author: &str, assignee: &str) -> Result<Item> {
        let assignee = assignee.trim();
        if assignee.is_empty() {
            return Err(StoreError::Validation(
                "assignee must not be blank".to_string(),
            ));
        }
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let previous = row_to_item(&conn, id)?
            .ok_or(StoreError::NotFound)?
            .assignee;
        if previous.as_deref() == Some(assignee) {
            return row_to_item(&conn, id)?.ok_or(StoreError::NotFound);
        }
        let now = now_millis();
        let affected = conn.execute(
            "UPDATE items SET assignee = ?1, updated_at = ?2 WHERE id = ?3",
            params![assignee, now, id],
        )?;
        if affected == 0 {
            return Err(StoreError::NotFound);
        }
        insert_lifecycle_comment(
            &conn,
            id,
            author,
            &format!(
                "assignee: {} -> {assignee}",
                previous.as_deref().unwrap_or("(unset)")
            ),
            now,
        )?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Sets `archived_at` if not already set. Idempotent — archiving an
    /// already-archived item is not an error, it just returns the item
    /// unchanged (matches `add_tags`/`remove_tags`'s existing idempotency
    /// convention). State-unrestricted: `archived_at` is orthogonal to
    /// `state` (an old, abandoned `open` item is as plausible a candidate
    /// as a `closed` one). See ADR-0013.
    pub fn archive_item(&self, id: &str) -> Result<Item> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let now = now_millis();
        conn.execute(
            "UPDATE items SET archived_at = ?1, updated_at = ?1 WHERE id = ?2 AND archived_at IS NULL",
            params![now, id],
        )?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Overwrites leaked personal content on an item in place — `body`
    /// always, `title` only when asked (a title is what every list rendering
    /// shows, so it is redacted only when it itself carries the leak, not by
    /// default). This is `delete_item`'s narrower sibling: a caller wanting
    /// to strike one field without losing the item's id, thread, and history
    /// uses this instead of deleting the whole thing. See ADR-0023.
    ///
    /// State-independent (works on a closed item too — this corrects
    /// content, it isn't a workflow transition) and idempotent — redacting a
    /// field that already reads as redacted changes nothing there. A real
    /// change is recorded as a lifecycle comment naming which field(s) were
    /// touched — **never the value that was there**, since quoting it would
    /// just relocate the leak into the audit trail meant to close it.
    pub fn redact_item(&self, id: &str, author: &str, redact_title: bool) -> Result<Item> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let current = row_to_item(&conn, id)?.ok_or(StoreError::NotFound)?;

        let mut touched: Vec<&str> = Vec::new();
        let new_title = if redact_title && current.title != REDACTED {
            touched.push("title");
            REDACTED.to_string()
        } else {
            current.title
        };
        let new_body: Option<String> = if current.body.is_some() {
            touched.push("body");
            None
        } else {
            None
        };
        if touched.is_empty() {
            return row_to_item(&conn, id)?.ok_or(StoreError::NotFound);
        }

        let now = now_millis();
        let affected = conn.execute(
            "UPDATE items SET title = ?1, body = ?2, updated_at = ?3 WHERE id = ?4",
            params![new_title, new_body, now, id],
        )?;
        if affected == 0 {
            return Err(StoreError::NotFound);
        }
        insert_lifecycle_comment(
            &conn,
            id,
            author,
            &format!("redacted: {}", touched.join(", ")),
            now,
        )?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Hard delete — the item and its tags/comments are gone, not just
    /// closed. No `author`/`reason`: there is nothing left afterward to
    /// attach either to. State-unrestricted, same precedent as
    /// `remove`/`merge`/`force-close`. A caller wanting a *traceable*
    /// removal should use `remove_item` instead, which keeps a permanent
    /// `resolution = invalid` record. See ADR-0013.
    ///
    /// A dangling free-form tag on some *other* item that happens to
    /// reference this item's id by convention (e.g. a `related:<id>`-shaped
    /// tag) is not cleaned up — the core cannot know a tag's string encodes
    /// a reference (`principles.md` P-1: tags are opaque). Accepted,
    /// documented consequence, not a bug.
    pub fn delete_item(&self, id: &str) -> Result<()> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let resolved = resolve_item_id(&tx, id)?;
        let id = resolved.as_str();
        tx.execute("DELETE FROM item_tags WHERE item_id = ?1", params![id])?;
        tx.execute("DELETE FROM item_comments WHERE item_id = ?1", params![id])?;
        tx.execute("DELETE FROM item_events WHERE item_id = ?1", params![id])?;
        tx.execute("DELETE FROM items WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    /// Since ADR-0022, matches the whole identity group (`id`'s canonical
    /// plus every declared variant), not just `id` resolved one hop — the
    /// same reasoning as `register_worker`'s doc comment: a row's stored
    /// spelling doesn't change when an alias is declared later, so a lookup
    /// under any spelling in the group must still find it.
    ///
    /// The group can span several physical rows (see [`Self::register_worker`]),
    /// and which one a `SELECT` returns first is up to the query plan — so the
    /// answer is built from *all* of them, never from whichever came back
    /// first: the id is the row `pick_worker_row` names, the topics are the
    /// union of every row's. `mine` and `topic_scope` read topics from here, so
    /// a first-row answer silently dropped the unclaimed work of every topic on
    /// the other rows.
    pub fn get_worker(&self, id: &str) -> Result<Worker> {
        let aliases = self.alias_map()?;
        let group = aliases.group_of(id);
        let conn = self.conn.lock().expect("store mutex poisoned");
        let rows = group_worker_rows(&conn, &group)?;
        let picked = pick_worker_row(&aliases, id, &rows).ok_or(StoreError::NotFound)?;
        let mut topics = picked.topics.clone();
        for row in &rows {
            for topic in &row.topics {
                if !topics.contains(topic) {
                    topics.push(topic.clone());
                }
            }
        }
        Ok(Worker {
            id: picked.id.clone(),
            topics,
            online: rows.iter().any(|row| row.online),
        })
    }

    /// Lists items, most recently updated first, optionally filtered by
    /// topic (exact match), state, and archived status. `archived: None`
    /// or `Some(false)` excludes archived items (today's default
    /// behavior, unaffected by this parameter's addition); `Some(true)`
    /// returns *only* archived items — the explicit archive-only browse
    /// ADR-0013 sets out. See [`crate::domain::topic_matches`] for prefix
    /// matching, a worker-side concern this method doesn't do.
    pub fn list_items(
        &self,
        topic: Option<&str>,
        state: Option<State>,
        archived: Option<bool>,
        order: SortOrder,
    ) -> Result<Vec<Item>> {
        let aliases = self.alias_map()?;
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut sql = format!("SELECT {} FROM items WHERE 1=1", item_columns("items."));
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

        if let Some(t) = topic {
            push_identity_group_filter(&mut sql, &mut args, "topic", &aliases.group_of(t));
        }
        if let Some(s) = state {
            sql.push_str(" AND state = ?");
            args.push(Box::new(s.as_str().to_string()));
        }
        if archived.unwrap_or(false) {
            sql.push_str(" AND archived_at IS NOT NULL");
        } else {
            sql.push_str(" AND archived_at IS NULL");
        }
        sql.push_str(" ORDER BY updated_at ");
        sql.push_str(order.sql_keyword());

        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let rows = stmt.query_map(
            rusqlite::params_from_iter(param_refs),
            item_from_row_without_tags,
        )?;
        let items: Vec<Item> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        attach_tags(&conn, items).map_err(Into::into)
    }

    /// Returns events relevant to `for_worker` — its resolved identity
    /// (folding declared aliases, ADR-0022) as assignee or requester, OR
    /// the event's item falls under a topic `for_worker` is registered
    /// for (same jurisdiction test `topic_scope`/`mine` use,
    /// [`crate::domain::topic_matches_with`]) — mirrors `mine`'s own
    /// three-way OR, minus the `resolved`-only restriction on the
    /// requester leg: an event feed's whole point is surfacing activity
    /// on items the caller doesn't currently hold, so it isn't narrowed
    /// to "state = resolved" the way `mine`'s snapshot view is.
    ///
    /// A third leg reaches the caller with activity on an item it has
    /// **commented on** (ADR-0028's participation bridge): someone who gave an
    /// opinion on an item in a channel keeps hearing how it went, without being
    /// its requester, its assignee, or registered for its topic. A topic comment
    /// has no such leg -- it has no stakeholder.
    ///
    /// `since`/the returned cursor is `event_seq_counter` output, always
    /// the seq **scanned up to**, not the seq of the last *matching* row
    /// — an unrelated event between two relevant ones must not stall the
    /// cursor. Errors `NotFound` if `for_worker` isn't registered
    /// ([`Store::get_worker`]) — an event feed for topic-scope relevance
    /// is meaningless without a registration to read topics from, unlike
    /// `mine`/`topic_scope` on `list_items`, which silently return empty
    /// for an unknown id (this is a deliberate asymmetry: those filters
    /// are optional narrowing on an otherwise-valid query, this is the
    /// query's only axis).
    pub fn list_events(
        &self,
        for_worker: &str,
        since: i64,
        limit: usize,
    ) -> Result<(Vec<Event>, i64)> {
        let aliases = self.alias_map()?;
        let worker = self.get_worker(for_worker)?;
        let conn = self.conn.lock().expect("store mutex poisoned");
        // The participation leg: an item the caller has commented on keeps
        // reaching it, under whatever spelling it commented as. Computed once
        // for the whole call, not per scanned event.
        // The first comment event it wrote on each item bounds it: events from
        // before that were not something it took part in. Bounded by event
        // `seq`, not by time -- filing an item and the first comment on it can
        // share a millisecond, and `seq` still orders them.
        let participated: std::collections::HashMap<String, i64> = {
            let mut sql = String::from(
                "SELECT item_id, MIN(seq) FROM item_events WHERE item_id IS NOT NULL AND kind = 'comment'",
            );
            let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            push_identity_group_filter(&mut sql, &mut args, "actor", &aliases.group_of(for_worker));
            sql.push_str(" GROUP BY item_id");
            let mut stmt = conn.prepare(&sql)?;
            let param_refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
            stmt.query_map(rusqlite::params_from_iter(param_refs), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut stmt = conn.prepare(
            "SELECT e.seq, e.item_id, e.kind, e.actor, e.created_at,
                    COALESCE(i.topic, e.topic), i.requester, i.assignee, e.topic
             FROM item_events e LEFT JOIN items i ON i.id = e.item_id
             WHERE e.seq > ?1 ORDER BY e.seq ASC",
        )?;
        let mut rows = stmt.query(params![since])?;
        let mut matched = Vec::new();
        let mut cursor = since;
        // Bounds worst-case latency on a long catch-up scan without
        // silently truncating relevant results below `limit` -- if this
        // cap is hit before `limit` matches are found, the returned
        // cursor still reflects real progress and the caller polls again.
        const MAX_SCANNED: usize = 5_000;
        let mut scanned = 0usize;
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let item_id: Option<String> = row.get(1)?;
            let kind: String = row.get(2)?;
            let actor: String = row.get(3)?;
            let created_at: i64 = row.get(4)?;
            let topic: String = row.get(5)?;
            let requester: Option<String> = row.get(6)?;
            let assignee: Option<String> = row.get(7)?;
            let event_topic: Option<String> = row.get(8)?;

            cursor = seq;
            scanned += 1;

            let is_stakeholder =
                crate::domain::identity_eq_opt_with(&aliases, requester.as_deref(), for_worker)
                    || crate::domain::identity_eq_opt_with(
                        &aliases,
                        assignee.as_deref(),
                        for_worker,
                    );
            let is_in_scope = worker
                .topics
                .iter()
                .any(|owned| crate::domain::topic_matches_with(&aliases, owned, &topic));

            let is_participant = item_id
                .as_deref()
                .and_then(|id| participated.get(id))
                .is_some_and(|first| seq >= *first);

            if is_stakeholder || is_in_scope || is_participant {
                matched.push(Event {
                    seq,
                    item_id,
                    topic: event_topic,
                    kind,
                    actor,
                    created_at,
                });
                if matched.len() >= limit {
                    break;
                }
            }
            if scanned >= MAX_SCANNED {
                break;
            }
        }
        Ok((matched, cursor))
    }

    /// Atomically transitions `open -> claimed` for `worker_id`. Fails with
    /// [`StoreError::Conflict`] if the item was not `open` (already claimed,
    /// or in a later state) — the case this exists to make exclusive.
    pub fn claim_item(&self, id: &str, worker_id: &str) -> Result<Item> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let now = now_millis();
        let affected = conn.execute(
            "UPDATE items SET state = 'claimed', assignee = ?1, updated_at = ?2
             WHERE id = ?3 AND state = 'open'",
            params![worker_id, now, id],
        )?;
        if affected == 0 {
            return Err(existing_state_conflict(&conn, id, "claim")?);
        }
        record_event(&conn, id, "transition", worker_id, now)?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Atomically transitions `claimed -> resolved` — handing the turn to the
    /// requester. Only the current assignee may submit — that identity plus
    /// any declared alias of it (ADR-0022); an undeclared lookalike is still
    /// refused.
    ///
    /// `resolved` means "the assignee cannot take this further; the requester
    /// decides what happens next", which covers finished work *and* work that
    /// is blocked on an answer only the requester has. Both are the same fact
    /// about whose turn it is, and this is the only transition that produces
    /// it — see ADR-0010's 2026-09-08 update.
    ///
    /// `reason` is optional and recorded as an atomic lifecycle comment when
    /// present, the same way `reject_item`/`reopen_item` record their required
    /// ones. Optional rather than required because a submission often has
    /// nothing to add beyond the transition itself ("done, as described"),
    /// while a question does — and leaving that to a separate `add_comment`
    /// call would put the intent outside the transition that carries it. Blank
    /// or whitespace-only counts as absent, the same treatment every other
    /// optional string in this crate gets.
    pub fn submit_item(&self, id: &str, worker_id: &str, reason: Option<&str>) -> Result<Item> {
        let reason = reason.map(str::trim).filter(|r| !r.is_empty());
        let aliases = self.alias_map()?;
        let group = aliases.group_of(worker_id);
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let now = now_millis();
        // ADR-0019, as amended by ADR-0022: the assignee check is equality of
        // *identity*, not of spelling. Only a declared alias widens it -- an
        // undeclared lookalike is still a different party and still conflicts.
        // `?1`/`?2` must stay numbered ahead of the group list below -- SQLite
        // assigns the anonymous `?`s that follow the next indices in order, so
        // any parameter appended after the predicate would collide with them.
        let sql = format!(
            "UPDATE items SET state = 'resolved', updated_at = ?1
             WHERE id = ?2 AND state = 'claimed' AND {}",
            identity_group_predicate("assignee", group.len())
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(now), Box::new(id.to_string())];
        args.extend(
            group
                .iter()
                .map(|s| Box::new(s.clone()) as Box<dyn rusqlite::ToSql>),
        );
        let param_refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let affected = conn.execute(&sql, rusqlite::params_from_iter(param_refs))?;
        if affected == 0 {
            return Err(existing_state_conflict(&conn, id, "submit")?);
        }
        if let Some(reason) = reason {
            insert_lifecycle_comment(&conn, id, worker_id, reason, now)?;
        }
        record_event(&conn, id, "transition", worker_id, now)?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Atomically transitions `resolved -> claimed` — the requester handing
    /// the turn back to the assignee. Rework is one reason; *answering a
    /// question the assignee submitted* is another, and both are ordinary use
    /// (ADR-0010's 2026-09-08 update). `assignee` is unchanged. `reason` is
    /// required and recorded as an atomic comment — which is what carries the
    /// answer, so the round trip needs no state beyond these two transitions
    /// (same two-`execute`-under-one-lock pattern as `add_comment` — no
    /// separate `conn.transaction()` needed, since no other thread can
    /// interleave while this lock is held). See ADR-0012.
    ///
    /// Only the item's `requester` — that identity plus any declared alias of
    /// it (ADR-0022); an undeclared lookalike is still refused — may reject
    /// (mirrors `submit_item`'s `assignee` match on the other side of the
    /// handshake), unless `requester` is unset, in which case there is no
    /// party to violate. See
    /// [ADR-0019](../../../docs/decisions/ADR-0019-approve-reject-requester-match.md).
    pub fn reject_item(&self, id: &str, author: &str, reason: &str) -> Result<Item> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(StoreError::Validation(
                "reason must not be blank".to_string(),
            ));
        }
        let aliases = self.alias_map()?;
        let group = aliases.group_of(author);
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let now = now_millis();
        // ADR-0019, as amended by ADR-0022: the requester check is equality of
        // *identity*, not of spelling. Only a declared alias widens it -- an
        // undeclared lookalike is still a different party and still conflicts.
        let sql = format!(
            "UPDATE items SET state = 'claimed', updated_at = ?1
             WHERE id = ?2 AND state = 'resolved'
               AND (requester IS NULL OR {})",
            identity_group_predicate("requester", group.len())
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(now), Box::new(id.to_string())];
        args.extend(
            group
                .iter()
                .map(|s| Box::new(s.clone()) as Box<dyn rusqlite::ToSql>),
        );
        let param_refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let affected = conn.execute(&sql, rusqlite::params_from_iter(param_refs))?;
        if affected == 0 {
            return Err(approve_reject_conflict(
                &conn, &aliases, id, "reject", author,
            )?);
        }
        insert_lifecycle_comment(&conn, id, author, reason, now)?;
        record_event(&conn, id, "transition", author, now)?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Atomically leaves `closed`, clearing `resolution` back to `NULL` (the
    /// "closed" reason no longer applies once state leaves `closed` — see
    /// `architecture.md`'s note that `resolution` only means something while
    /// `state == closed`). `assignee` is unchanged, and it decides the target
    /// state: `closed -> claimed` for an item that has one, `closed -> open`
    /// for one that never got claimed (closed straight from `open` by
    /// `remove`/`merge`/`force-close`). Landing the latter on `claimed` would
    /// strand it — `claimed` with a `NULL` assignee is a state nothing can
    /// leave, since `claim_item` needs `open`, `submit_item` needs a matching
    /// `assignee`, and `reject_item` needs `resolved`. Both targets are the
    /// assignee's turn per `turn_for`, so this picks a re-enterable state
    /// value without changing turn semantics. `reason` is required, recorded
    /// as an atomic comment, same pattern as `reject_item`. See ADR-0012.
    pub fn reopen_item(&self, id: &str, author: &str, reason: &str) -> Result<Item> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(StoreError::Validation(
                "reason must not be blank".to_string(),
            ));
        }
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let now = now_millis();
        let affected = conn.execute(
            "UPDATE items SET
                 state = CASE WHEN assignee IS NULL THEN 'open' ELSE 'claimed' END,
                 resolution = NULL,
                 updated_at = ?1
             WHERE id = ?2 AND state = 'closed'",
            params![now, id],
        )?;
        if affected == 0 {
            return Err(existing_state_conflict(&conn, id, "reopen")?);
        }
        insert_lifecycle_comment(&conn, id, author, reason, now)?;
        record_event(&conn, id, "transition", author, now)?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Atomically transitions `resolved -> closed` with `resolution = done`
    /// — the requester's approval. `author` is recorded as an atomic
    /// comment (traceability — see ADR-0012's "author" discussion).
    ///
    /// Only the item's `requester` — that identity plus any declared alias of
    /// it (ADR-0022); an undeclared lookalike is still refused — may approve
    /// (mirrors `submit_item`'s `assignee` match on the other side of the
    /// handshake), unless `requester` is unset, in which case there is no
    /// party to violate. See
    /// [ADR-0019](../../../docs/decisions/ADR-0019-approve-reject-requester-match.md).
    pub fn approve_item(&self, id: &str, author: &str) -> Result<Item> {
        let aliases = self.alias_map()?;
        let group = aliases.group_of(author);
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let now = now_millis();
        // ADR-0019, as amended by ADR-0022: the requester check is equality of
        // *identity*, not of spelling. Only a declared alias widens it -- an
        // undeclared lookalike is still a different party and still conflicts.
        let sql = format!(
            "UPDATE items SET state = 'closed', resolution = 'done', updated_at = ?1
             WHERE id = ?2 AND state = 'resolved'
               AND (requester IS NULL OR {})",
            identity_group_predicate("requester", group.len())
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(now), Box::new(id.to_string())];
        args.extend(
            group
                .iter()
                .map(|s| Box::new(s.clone()) as Box<dyn rusqlite::ToSql>),
        );
        let param_refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let affected = conn.execute(&sql, rusqlite::params_from_iter(param_refs))?;
        if affected == 0 {
            return Err(approve_reject_conflict(
                &conn, &aliases, id, "approve", author,
            )?);
        }
        insert_lifecycle_comment(&conn, id, author, "approved", now)?;
        record_event(&conn, id, "transition", author, now)?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Admin operation: closes an item created by mistake, with
    /// `resolution = invalid` ([architecture.md](../../../docs/architecture.md)'s
    /// admin-operation mapping). Unlike `approve_item`, this isn't gated on
    /// reaching `resolved` first — a mistaken item is caught at any
    /// pre-closed stage — and it's assignee-agnostic, matching `approve_item`.
    pub fn remove_item(&self, id: &str, author: &str) -> Result<Item> {
        self.close_with_resolution(id, Resolution::Invalid, "remove", author)
    }

    /// Admin operation: closes an item as a duplicate of another, with
    /// `resolution = duplicate`. Same any-pre-closed-state, assignee-agnostic
    /// rules as `remove_item` — see its doc comment — but unlike
    /// `remove_item`/`force_close_item` it doesn't go through
    /// `close_with_resolution`: `resolution = duplicate` alone can't say
    /// *duplicate of what*, so this also requires `duplicate_of_id` and
    /// atomically tags the item `duplicate-of:<id>` — a free-form-tag
    /// reference, not a new schema column, matching how tags stay opaque,
    /// caller-defined strings to the store (`principles.md` P-1). No
    /// referential check that `duplicate_of_id` names a real item — same
    /// accepted-consequence precedent as a dangling `related:<id>` tag
    /// surviving `delete_item`. See ADR-0015.
    pub fn merge_item(&self, id: &str, duplicate_of_id: &str, author: &str) -> Result<Item> {
        let duplicate_of_id = duplicate_of_id.trim();
        if duplicate_of_id.is_empty() {
            return Err(StoreError::Validation(
                "duplicate_of_id must not be blank".to_string(),
            ));
        }
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let resolved = resolve_item_id(&tx, id)?;
        let id = resolved.as_str();
        let now = now_millis();
        let affected = tx.execute(
            "UPDATE items SET state = 'closed', resolution = 'duplicate', updated_at = ?1
             WHERE id = ?2 AND state != 'closed'",
            params![now, id],
        )?;
        if affected == 0 {
            return Err(existing_state_conflict(&tx, id, "merge")?);
        }
        insert_lifecycle_comment(&tx, id, author, "merge", now)?;
        tx.execute(
            "INSERT OR IGNORE INTO item_tags (item_id, tag) VALUES (?1, ?2)",
            params![id, format!("duplicate-of:{duplicate_of_id}")],
        )?;
        record_event(&tx, id, "transition", author, now)?;
        let item = row_to_item(&tx, id)?.ok_or(StoreError::NotFound)?;
        tx.commit()?;
        Ok(item)
    }

    /// Admin operation: closes an item that's become irrelevant, with
    /// `resolution = wontfix`. Same any-pre-closed-state, assignee-agnostic
    /// rules as `remove_item` — see its doc comment.
    pub fn force_close_item(&self, id: &str, author: &str) -> Result<Item> {
        self.close_with_resolution(id, Resolution::Wontfix, "force-close", author)
    }

    /// Admin operation: closes an item as done when the normal
    /// `claim → submit → approve` handshake never happened (e.g. a worker
    /// narrated completion entirely through comments and never called
    /// `claim_item`/`submit_item`), with `resolution = done`. Same
    /// any-pre-closed-state, assignee-agnostic rules as `remove_item` — see
    /// its doc comment. `resolution = done` alone can't distinguish this from
    /// a normal `approve_item`; the lifecycle comment's `"force-approve"` op
    /// name is what carries that distinction. See ADR-0017.
    pub fn force_approve_item(&self, id: &str, author: &str) -> Result<Item> {
        self.close_with_resolution(id, Resolution::Done, "force-approve", author)
    }

    fn close_with_resolution(
        &self,
        id: &str,
        resolution: Resolution,
        op: &str,
        author: &str,
    ) -> Result<Item> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let now = now_millis();
        let affected = conn.execute(
            "UPDATE items SET state = 'closed', resolution = ?1, updated_at = ?2
             WHERE id = ?3 AND state != 'closed'",
            params![resolution.as_str(), now, id],
        )?;
        if affected == 0 {
            return Err(existing_state_conflict(&conn, id, op)?);
        }
        insert_lifecycle_comment(&conn, id, author, op, now)?;
        record_event(&conn, id, "transition", author, now)?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Same state-unrestricted shape as `close_with_resolution` (any
    /// pre-closed state, no assignee check), but the lifecycle comment
    /// carries the caller's free-text `reason` instead of a bare op-name
    /// marker — matching `reject_item`/`reopen_item`, not the admin closes.
    /// Backs `block_item`/`defer_item`: unlike `remove`/`merge`/
    /// `force-close`/`force-approve`, these are normal worker judgment
    /// calls (MCP-exposed), not admin overrides, so *why* is load-bearing
    /// for whoever later decides to `reopen_item`. See
    /// [ADR-0018](../../../docs/decisions/ADR-0018-blocked-deferred-resolution.md).
    fn close_with_reason(
        &self,
        id: &str,
        resolution: Resolution,
        op: &str,
        author: &str,
        reason: &str,
    ) -> Result<Item> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(StoreError::Validation(
                "reason must not be blank".to_string(),
            ));
        }
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();
        let now = now_millis();
        let affected = conn.execute(
            "UPDATE items SET state = 'closed', resolution = ?1, updated_at = ?2
             WHERE id = ?3 AND state != 'closed'",
            params![resolution.as_str(), now, id],
        )?;
        if affected == 0 {
            return Err(existing_state_conflict(&conn, id, op)?);
        }
        insert_lifecycle_comment(&conn, id, author, reason, now)?;
        record_event(&conn, id, "transition", author, now)?;
        row_to_item(&conn, id)?.ok_or(StoreError::NotFound)
    }

    /// Parks an item that cannot progress right now because of a concrete
    /// external dependency (e.g. no access to a paywalled standard) —
    /// `resolution = blocked`. Callable by any worker on its own judgment
    /// from any pre-closed state (MCP-exposed, unlike the admin closes —
    /// see `architecture.md`'s MCP-exposure rule): fully reversible via
    /// `reopen_item` once the dependency clears, so it carries none of the
    /// self-approval risk `force-approve` guards against. `reason` is
    /// required — it is the only record of *why*, for whoever reopens
    /// later. See [ADR-0018](../../../docs/decisions/ADR-0018-blocked-deferred-resolution.md).
    pub fn block_item(&self, id: &str, author: &str, reason: &str) -> Result<Item> {
        self.close_with_reason(id, Resolution::Blocked, "block", author, reason)
    }

    /// Parks an item that is intentionally not being worked right now for a
    /// reason short of a hard external block (e.g. cross-consumer demand
    /// not yet proven) — `resolution = deferred`. Same shape and rationale
    /// as `block_item`; the two are separate resolutions rather than one
    /// with a flag because they are distinct dispositions a reader (or the
    /// console's badge) should be able to tell apart at a glance, the same
    /// way `duplicate`/`wontfix`/`invalid` already are. See
    /// [ADR-0018](../../../docs/decisions/ADR-0018-blocked-deferred-resolution.md).
    pub fn defer_item(&self, id: &str, author: &str, reason: &str) -> Result<Item> {
        self.close_with_reason(id, Resolution::Deferred, "defer", author, reason)
    }

    /// Adds `tags` to an item. Idempotent — already-present tags are
    /// silently skipped (`INSERT OR IGNORE`). Returns the item's full tag
    /// set after the add. Bumps `updated_at` only if a tag was actually
    /// new — a fully-idempotent call is not activity.
    pub fn add_tags(&self, item_id: &str, tags: &[String]) -> Result<Vec<String>> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, item_id)?;
        let item_id = resolved.as_str();
        let mut changed = false;
        for tag in tags {
            let affected = conn.execute(
                "INSERT OR IGNORE INTO item_tags (item_id, tag) VALUES (?1, ?2)",
                params![item_id, tag],
            )?;
            changed |= affected > 0;
        }
        if changed {
            conn.execute(
                "UPDATE items SET updated_at = ?1 WHERE id = ?2",
                params![now_millis(), item_id],
            )?;
        }
        tags_for_item(&conn, item_id).map_err(Into::into)
    }

    /// Removes `tags` from an item. Idempotent — removing an absent tag is
    /// not an error. Returns the item's full tag set after the removal.
    /// Bumps `updated_at` only if a tag was actually removed.
    pub fn remove_tags(&self, item_id: &str, tags: &[String]) -> Result<Vec<String>> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, item_id)?;
        let item_id = resolved.as_str();
        let mut changed = false;
        for tag in tags {
            let affected = conn.execute(
                "DELETE FROM item_tags WHERE item_id = ?1 AND tag = ?2",
                params![item_id, tag],
            )?;
            changed |= affected > 0;
        }
        if changed {
            conn.execute(
                "UPDATE items SET updated_at = ?1 WHERE id = ?2",
                params![now_millis(), item_id],
            )?;
        }
        tags_for_item(&conn, item_id).map_err(Into::into)
    }

    /// Existing tag vocabulary, most-used first, optionally scoped to items
    /// under an exact-match topic. Meant to be called before drafting a new
    /// item so a caller reuses an existing tag string instead of inventing
    /// a synonym.
    ///
    /// The topic scope folds declared aliases the same as every other topic
    /// filter (ADR-0022, `COLLATE NOCASE` included) — before this, a tag
    /// filed under one spelling would silently drop out of the vocabulary
    /// view for a caller scoping by a declared variant of it.
    pub fn list_tags(&self, topic: Option<&str>) -> Result<Vec<TagCount>> {
        let aliases = self.alias_map()?;
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut sql = String::from(
            "SELECT it.tag, COUNT(*) FROM item_tags it
             JOIN items i ON i.id = it.item_id
             WHERE 1=1",
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(t) = topic {
            push_identity_group_filter(&mut sql, &mut args, "i.topic", &aliases.group_of(t));
        }
        sql.push_str(" GROUP BY it.tag ORDER BY COUNT(*) DESC, it.tag ASC");
        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let rows = stmt.query_map(rusqlite::params_from_iter(param_refs), tag_count_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Free-form `related:<id>` tag convention this parses — see
    /// [`RelatedItemRef`]. Deliberately not exposed as a public API on the
    /// tag vocabulary itself (P-1: tags stay opaque strings); this is the
    /// one place the core interprets this specific shape, and only for the
    /// read-only `related_items` helper below.
    const RELATED_TAG_PREFIX: &str = "related:";

    /// Items linked to `id` via the `related:<id>` tag convention, both
    /// directions: this item's own tags naming another item
    /// (`RelatedRelation::References`), and other items' tags naming this
    /// one back (`RelatedRelation::ReferencedBy`). Best-effort — a
    /// `related:` tag whose target doesn't resolve to an existing item
    /// (typo, or the target was since deleted) is silently skipped rather
    /// than erroring, since this is a convenience view over free-form tags,
    /// not a referential-integrity check. See [`RelatedItemRef`].
    pub fn related_items(&self, id: &str) -> Result<Vec<RelatedItemRef>> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, id)?;
        let id = resolved.as_str();

        let mut related = Vec::new();

        // references: parse this item's own tags for the `related:` prefix,
        // resolve each target (seq alias or bare id, same as any other
        // item-id-accepting call), and look up its seq/title. Both
        // resolution failure (e.g. a `related:` tag naming a seq that never
        // existed) and lookup failure (target id well-formed but no longer
        // present) are skipped, not propagated.
        for tag in tags_for_item(&conn, id)? {
            let Some(target) = tag.strip_prefix(Self::RELATED_TAG_PREFIX) else {
                continue;
            };
            let Ok(target_id) = resolve_item_id(&conn, target) else {
                continue;
            };
            if let Some((seq, title)) = fetch_seq_and_title(&conn, &target_id)? {
                related.push(RelatedItemRef {
                    id: target_id,
                    seq,
                    title,
                    relation: RelatedRelation::References,
                });
            }
        }

        // referenced_by: other items whose tags name this item's *canonical*
        // id exactly. A relating item that used the seq-alias form
        // (`related:#42`) instead of the canonical id isn't found here —
        // forward resolution above accepts both forms, but this reverse
        // lookup can only match the literal tag text stored on the other
        // item.
        let reverse_tag = format!("{}{id}", Self::RELATED_TAG_PREFIX);
        let mut stmt = conn.prepare(
            "SELECT items.id, items.seq, items.title FROM items
             JOIN item_tags ON items.id = item_tags.item_id
             WHERE item_tags.tag = ?1 AND items.id != ?2",
        )?;
        let rows = stmt.query_map(params![reverse_tag, id], |row| {
            Ok(RelatedItemRef {
                id: row.get(0)?,
                seq: row.get(1)?,
                title: row.get(2)?,
                relation: RelatedRelation::ReferencedBy,
            })
        })?;
        for row in rows {
            related.push(row?);
        }

        Ok(related)
    }

    /// The topic vocabulary, most-populated first — lets a caller discover
    /// which topics exist instead of enumerating candidate names one at a
    /// time (ADR-0014). Same `archived_at IS NULL` default as
    /// `list_items`/`search_items`; unlike those, there is no `archived`
    /// toggle here — a topic's existence in the vocabulary doesn't depend on
    /// whether every item under it happens to be archived.
    ///
    /// Declared aliases fold into their canonical row (ADR-0022), so this is
    /// also the discovery surface for a mistargeted spelling: a variant that
    /// nobody has declared yet still stands as its own row, which is the
    /// signal that it needs either an alias or a correction.
    ///
    /// Two spellings that differ only in case are one identity even with no
    /// alias declared (ADR-0021), so they fold together here too. Which
    /// spelling represents the folded row is a defined choice, not an
    /// accident of `GROUP BY` row order: the raw per-spelling rows are
    /// sorted by topic before folding, so the lexicographically-first
    /// spelling (`"Foo"` before `"foo"`, plain ASCII order) always wins.
    pub fn list_topics(&self) -> Result<Vec<TopicCount>> {
        let aliases = self.alias_map()?;
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT topic, COUNT(*),
                    SUM(CASE WHEN state = 'open' AND assignee IS NULL THEN 1 ELSE 0 END)
             FROM items WHERE archived_at IS NULL GROUP BY topic",
        )?;
        let mut raw: Vec<TopicCount> = stmt
            .query_map([], topic_count_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        // Topic comments (ADR-0028): a topic that has only comments is a topic
        // too, so it is listed with no items rather than left undiscoverable.
        let mut stmt = conn.prepare(
            "SELECT topic, COUNT(*) FROM item_comments WHERE topic IS NOT NULL GROUP BY topic",
        )?;
        let commented: Vec<(String, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        drop(conn);
        for (topic, comments) in commented {
            raw.push(TopicCount {
                topic,
                count: 0,
                aliases: Vec::new(),
                owned_by: Vec::new(),
                owned_by_exact: Vec::new(),
                open_unclaimed: 0,
                comments,
            });
        }
        raw.sort_by(|a, b| a.topic.cmp(&b.topic));

        let mut folded: Vec<TopicCount> = Vec::new();
        for row in raw {
            let canonical = aliases.resolve(&row.topic).to_string();
            match folded
                .iter_mut()
                .find(|t| crate::domain::identity_eq(&t.topic, &canonical))
            {
                Some(existing) => {
                    existing.count += row.count;
                    existing.open_unclaimed += row.open_unclaimed;
                    existing.comments += row.comments;
                }
                None => folded.push(TopicCount {
                    topic: canonical,
                    count: row.count,
                    aliases: Vec::new(),
                    owned_by: Vec::new(),
                    owned_by_exact: Vec::new(),
                    open_unclaimed: row.open_unclaimed,
                    comments: row.comments,
                }),
            }
        }
        let workers = self.list_workers()?;
        for row in &mut folded {
            row.aliases = aliases
                .group_of(&row.topic)
                .into_iter()
                .filter(|s| !crate::domain::identity_eq(s, &row.topic))
                .collect();
            row.aliases.sort();
            row.owned_by = Self::covering_workers(&aliases, &workers, &row.topic);
            row.owned_by_exact = Self::exact_owners(&aliases, &workers, &row.topic);
        }
        folded.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.topic.cmp(&b.topic)));
        Ok(folded)
    }

    /// Every registered worker. Needed to answer "is this topic served by
    /// anyone", which no single-worker lookup can.
    pub fn list_workers(&self) -> Result<Vec<Worker>> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare("SELECT id, topics, online FROM workers")?;
        let rows = stmt.query_map([], |row| {
            let topics_json: String = row.get(1)?;
            Ok(Worker {
                id: row.get(0)?,
                topics: serde_json::from_str(&topics_json).unwrap_or_default(),
                online: row.get::<_, i64>(2)? != 0,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Whether some registered worker's topics match `topic`. Free of `self`
    /// so `topic_candidates` can reuse it against an already-fetched alias
    /// map and worker list instead of re-querying per candidate.
    fn served_by(aliases: &AliasMap, workers: &[Worker], topic: &str) -> bool {
        workers.iter().any(|w| {
            w.topics
                .iter()
                .any(|owned| crate::domain::topic_matches_with(aliases, owned, topic))
        })
    }

    /// Every registered worker id whose jurisdiction covers `topic` — the
    /// same test `served_by` collapses to a bool, kept as the full id list
    /// for `list_topics`' `owned_by`. Sorted for a stable wire order
    /// independent of `workers`' row order.
    ///
    /// Folds each matching row to its alias-group canonical before
    /// collecting: a legacy DB can hold two physical `workers` rows for the
    /// same identity (both spellings registered before `put_alias` linked
    /// them — `register_worker` only routes *future* registrations onto one
    /// row, it does not retroactively merge rows that already exist). Without
    /// this fold, `owned_by` would list the same worker twice under its two
    /// spellings, and a topic no one currently serves could read as "owned"
    /// by a dead spelling — exactly the false negative `report_gaps`
    /// (`unregistered_open`) exists to catch.
    fn covering_workers(aliases: &AliasMap, workers: &[Worker], topic: &str) -> Vec<String> {
        let ids: std::collections::BTreeSet<String> = workers
            .iter()
            .filter(|w| {
                w.topics
                    .iter()
                    .any(|owned| crate::domain::topic_matches_with(aliases, owned, topic))
            })
            .map(|w| aliases.resolve(&w.id).to_string())
            .collect();
        ids.into_iter().collect()
    }

    /// The subset of [`Self::covering_workers`] registered for `topic`
    /// itself rather than through a shorter prefix — see
    /// `TopicCount::owned_by_exact`. Same alias folding, same sort.
    fn exact_owners(aliases: &AliasMap, workers: &[Worker], topic: &str) -> Vec<String> {
        let topic = aliases.resolve(topic);
        let ids: std::collections::BTreeSet<String> = workers
            .iter()
            .filter(|w| {
                w.topics
                    .iter()
                    .any(|owned| crate::domain::identity_eq(aliases.resolve(owned), topic))
            })
            .map(|w| aliases.resolve(&w.id).to_string())
            .collect();
        ids.into_iter().collect()
    }

    /// Who covers `topic`, for a topic that may have no items yet (so no
    /// `list_topics` row): every covering worker, and the part of them
    /// registered for the topic itself. `(owned_by, owned_by_exact)`.
    pub fn topic_owners(&self, topic: &str) -> Result<(Vec<String>, Vec<String>)> {
        let topic = topic.trim();
        let aliases = self.alias_map()?;
        let workers = self.list_workers()?;
        Ok((
            Self::covering_workers(&aliases, &workers, topic),
            Self::exact_owners(&aliases, &workers, topic),
        ))
    }

    /// Whether some registered worker's topics match `topic` — the same
    /// served-ness `topic_candidates` needs, extracted so both share one
    /// definition instead of two that could drift apart.
    ///
    /// Trims the same way `topic_candidates` does: both are called from the
    /// same handler on the same raw query parameter, and if only one of them
    /// normalized whitespace, a padded topic would make `unserved` and
    /// `candidates` disagree about the very same input.
    pub fn topic_is_served(&self, topic: &str) -> Result<bool> {
        let topic = topic.trim();
        let aliases = self.alias_map()?;
        let workers = self.list_workers()?;
        Ok(Self::served_by(&aliases, &workers, topic))
    }

    /// Topics that plausibly were the intended target of `topic`.
    ///
    /// Two conditions, both exact — there is no similarity scoring here, and
    /// deliberately so: core knows a topic is a `/`-separated path and nothing
    /// more (P-1), so segment equality is available to it while edit distance
    /// is not.
    ///
    /// 1. `topic` is **unserved** — no registered worker's topics match it.
    ///    A served topic is never reported: it is not a mistake.
    /// 2. Some *other* topic that has items **is** served and its last `/`
    ///    segment equals `topic`'s.
    ///
    /// Always advisory. Two topics sharing a last segment can both be
    /// legitimate, so nothing here rejects, rewrites, or auto-corrects.
    pub fn topic_candidates(&self, topic: &str) -> Result<Vec<String>> {
        let topic = topic.trim();
        if topic.is_empty() {
            return Ok(Vec::new());
        }
        let aliases = self.alias_map()?;
        let workers = self.list_workers()?;
        if Self::served_by(&aliases, &workers, topic) {
            return Ok(Vec::new());
        }
        let wanted = last_segment(aliases.resolve(topic));
        if wanted.is_empty() {
            // A degenerate topic (e.g. "/", reachable since `create_item`
            // only rejects blank topics) has no real last segment to share.
            // Without this, two such topics would match each other purely
            // because both collapse to the same empty string, which is not
            // a shared identity signal -- it's the absence of one.
            return Ok(Vec::new());
        }
        let mut candidates: Vec<String> = self
            .list_topics()?
            .into_iter()
            .map(|t| t.topic)
            // Defensive: a candidate that resolves to `topic`'s own identity
            // would already have made `topic` itself served, so the early
            // `served_by` return above normally catches this first. Kept so
            // the no-self-candidate invariant doesn't depend on that
            // ordering staying true.
            .filter(|t| !crate::domain::identity_eq(aliases.resolve(t), aliases.resolve(topic)))
            .filter(|t| crate::domain::identity_eq(last_segment(t), wanted))
            .filter(|t| Self::served_by(&aliases, &workers, t))
            .collect();
        candidates.sort();
        candidates.dedup();
        Ok(candidates)
    }

    /// Every identity currently in use, with how it is used in each role.
    ///
    /// The counterpart of `list_topics` for the whole identity class rather
    /// than one field of it. `worker id`, `requester`, `assignee` and `topic`
    /// are one namespace (ADR-0022 "One namespace"), and drift crosses
    /// between them -- a party that files as `acme/widget` and claims as
    /// `widget` splits across two *different* fields, so a per-field listing
    /// shows one half and drops the other.
    ///
    /// **Population is `items`' three identity columns union `workers.id`**,
    /// which is where this deliberately diverges from `list_topics` (a
    /// `GROUP BY` over items alone). A worker whose registered spelling
    /// drifted receives no items *by definition* -- zero items is the
    /// symptom, not a reason to omit the row -- so enumerating over items
    /// alone would blind the one surface built to find that. See
    /// [ADR-0025](../../../docs/decisions/ADR-0025-identity-enumeration-and-drift.md).
    ///
    /// Folding matches `list_topics` exactly: declared aliases fold into
    /// their canonical (ADR-0022), case variants fold together (ADR-0021),
    /// and the surviving spelling is the lexicographically-first one, decided
    /// by sorting before the fold rather than left to row order. Archived
    /// items are excluded, the same default `list_topics` uses.
    pub fn list_identities(&self) -> Result<Vec<IdentityCount>> {
        let aliases = self.alias_map()?;
        let workers = self.list_workers()?;

        // Which column a raw (spelling, count) pair came from. Local because
        // outside this fold the distinction is carried by `IdentityCount`'s
        // named fields, not by a tag.
        #[derive(Clone, Copy)]
        enum Role {
            Requester,
            Assignee,
            Topic,
        }

        let mut raw: Vec<(String, Role, i64)> = Vec::new();
        let live_item_identities: Vec<[Option<String>; 3]>;
        {
            let conn = self.conn.lock().expect("store mutex poisoned");
            for (column, role) in [
                ("requester", Role::Requester),
                ("assignee", Role::Assignee),
                ("topic", Role::Topic),
            ] {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {column}, COUNT(*) FROM items
                     WHERE archived_at IS NULL AND {column} IS NOT NULL
                     GROUP BY {column}"
                ))?;
                for row in stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                {
                    raw.push((row.0, role, row.1));
                }
            }
            let mut stmt = conn.prepare(
                "SELECT topic, requester, assignee FROM items
                 WHERE archived_at IS NULL AND state != 'closed'",
            )?;
            live_item_identities = stmt
                .query_map([], |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?]))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        }
        raw.sort_by(|a, b| a.0.cmp(&b.0));

        let mut folded: Vec<IdentityCount> = Vec::new();
        for (spelling, role, count) in raw {
            let canonical = aliases.resolve(&spelling).to_string();
            let index = match folded
                .iter()
                .position(|r| crate::domain::identity_eq(&r.identity, &canonical))
            {
                Some(index) => index,
                None => {
                    folded.push(IdentityCount {
                        identity: canonical,
                        aliases: Vec::new(),
                        requester: 0,
                        assignee: 0,
                        topic: 0,
                        not_closed: 0,
                        registered_worker: false,
                    });
                    folded.len() - 1
                }
            };
            match role {
                Role::Requester => folded[index].requester += count,
                Role::Assignee => folded[index].assignee += count,
                Role::Topic => folded[index].topic += count,
            }
        }

        // A registered worker contributes its spelling even with no counts,
        // so an idle -- or drifted -- registration still gets a row. Sorted
        // first for the same reason the item rows are: which spelling
        // survives a case fold must not depend on `workers` row order.
        let mut worker_ids: Vec<&String> = workers.iter().map(|w| &w.id).collect();
        worker_ids.sort();
        for id in worker_ids {
            let canonical = aliases.resolve(id).to_string();
            if !folded
                .iter()
                .any(|r| crate::domain::identity_eq(&r.identity, &canonical))
            {
                folded.push(IdentityCount {
                    identity: canonical,
                    aliases: Vec::new(),
                    requester: 0,
                    assignee: 0,
                    topic: 0,
                    not_closed: 0,
                    registered_worker: false,
                });
            }
        }

        // `not_closed` counts *items*, not (item, role) pairs, so it cannot
        // be folded out of the per-column `GROUP BY` above — an item naming
        // one identity twice would be counted twice. One pass over the live
        // rows, deduplicating each item's identities, gets it right by
        // construction.
        for mentions in live_item_identities {
            let mut seen: Vec<String> = Vec::new();
            for spelling in mentions.into_iter().flatten() {
                let canonical = aliases.resolve(&spelling).to_string();
                if seen
                    .iter()
                    .any(|s| crate::domain::identity_eq(s, &canonical))
                {
                    continue;
                }
                seen.push(canonical);
            }
            for canonical in seen {
                if let Some(row) = folded
                    .iter_mut()
                    .find(|r| crate::domain::identity_eq(&r.identity, &canonical))
                {
                    row.not_closed += 1;
                }
            }
        }

        for row in &mut folded {
            row.aliases = aliases
                .group_of(&row.identity)
                .into_iter()
                .filter(|s| !crate::domain::identity_eq(s, &row.identity))
                .collect();
            row.aliases.sort();
            row.registered_worker = workers
                .iter()
                .any(|w| crate::domain::identity_eq(aliases.resolve(&w.id), &row.identity));
        }
        folded.sort_by(|a, b| {
            let total = |r: &IdentityCount| r.requester + r.assignee + r.topic;
            total(b)
                .cmp(&total(a))
                .then_with(|| a.identity.cmp(&b.identity))
        });
        Ok(folded)
    }

    /// Identities that are plausibly the same party as `identity`, spelled
    /// differently: a different canonical identity whose last `/` segment
    /// equals this one's.
    ///
    /// The same exact, unscored rule `topic_candidates` uses -- segment
    /// equality, no edit distance (ADR-0022) -- applied to the whole identity
    /// class instead of `topic` alone.
    ///
    /// **`topic_candidates`' unserved gate has no counterpart here, on
    /// purpose.** That gate is evidence a topic is not a mistake, and it
    /// exists because `topic_candidates` answers a speculative question about
    /// a topic the caller has just typed. A party identity has no such
    /// evidence available -- a `requester` is never a registered worker -- so
    /// porting the gate would disable the detector for precisely the observed
    /// cases, where neither spelling was registered. Precision comes instead
    /// from the question being about one identity the caller already named.
    ///
    /// Always advisory. Two parties legitimately sharing a last segment
    /// (`acme/widget` and `other-org/widget`) is normal, so nothing here
    /// rejects, rewrites, or auto-corrects; a `put_alias` declaration folds
    /// the pair away, and a pair that is genuinely two parties simply stays
    /// reported -- this surface asserts no sameness, and there is
    /// deliberately no way to declare two identities permanently distinct.
    /// Whether `identity`, once alias-resolved, is a bare leaf — no `/`
    /// scope in front of it.
    ///
    /// This is the direction the measured drift actually runs in: a caller
    /// writes the short form (`widget`) where the rest of the server writes
    /// the scoped one (`acme/widget`), the case
    /// [ADR-0022](../../../docs/decisions/ADR-0022-identity-alias.md) names
    /// in its own opening. Segment *count* is the same kind of knowledge as
    /// the segment *equality* that ADR-0022 already admitted into the core:
    /// exact, structural, no scoring.
    ///
    /// Resolution runs first on purpose. A declared alias makes the bare
    /// spelling a *known* identity, so it is no longer a suspected typo —
    /// declaring the alias is precisely how a caller says "this short form
    /// is intended", and this must stop reporting it at that point.
    ///
    /// Exists so a caller can gate on the direction without re-deriving
    /// segment structure for itself; see
    /// [ADR-0025](../../../docs/decisions/ADR-0025-identity-enumeration-and-drift.md)'s
    /// 2026-09-22 update.
    pub fn identity_is_unscoped(&self, identity: &str) -> Result<bool> {
        let identity = identity.trim();
        if identity.is_empty() {
            return Ok(false);
        }
        let aliases = self.alias_map()?;
        Ok(!aliases.resolve(identity).contains('/'))
    }

    pub fn identity_candidates(&self, identity: &str) -> Result<Vec<String>> {
        let identity = identity.trim();
        if identity.is_empty() {
            return Ok(Vec::new());
        }
        let aliases = self.alias_map()?;
        let wanted = last_segment(aliases.resolve(identity));
        if wanted.is_empty() {
            // Same degenerate case `topic_candidates` guards: two identities
            // that both collapse to an empty last segment share nothing.
            return Ok(Vec::new());
        }
        let mut candidates: Vec<String> = self
            .list_identities()?
            .into_iter()
            .map(|r| r.identity)
            .filter(|c| !crate::domain::identity_eq(aliases.resolve(c), aliases.resolve(identity)))
            .filter(|c| crate::domain::identity_eq(last_segment(c), wanted))
            .collect();
        candidates.sort();
        candidates.dedup();
        Ok(candidates)
    }

    /// A comment is always new activity (no idempotency to consider, unlike
    /// `add_tags`/`remove_tags`), so this unconditionally bumps the parent
    /// item's `updated_at` — a thread's most recent comment counts as its
    /// most recent activity for recency sorting.
    pub fn add_comment(&self, item_id: &str, author: &str, body: &str) -> Result<Comment> {
        let id = Uuid::new_v4().to_string();
        let now = now_millis();
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, item_id)?;
        let item_id = resolved.as_str();
        let seq = next_comment_seq(&conn)?;
        conn.execute(
            "INSERT INTO item_comments (id, item_id, author, body, created_at, seq) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, item_id, author, body, now, seq],
        )?;
        conn.execute(
            "UPDATE items SET updated_at = ?1 WHERE id = ?2",
            params![now, item_id],
        )?;
        record_event(&conn, item_id, "comment", author, now)?;
        Ok(Comment {
            id,
            item_id: item_id.to_string(),
            author: author.to_string(),
            body: body.to_string(),
            created_at: now,
            seq,
        })
    }

    /// Writes a comment that belongs to `topic` rather than to an item
    /// ([ADR-0028](../../../docs/decisions/ADR-0028-topic-comments.md)). The
    /// topic is stored as written, like every other identifier (ADR-0021) --
    /// reads fold case and declared aliases. It records an event of kind
    /// `comment` with no item behind it, which is how a registered worker finds
    /// it; there is no item to bump and no stakeholder to notify.
    pub fn add_topic_comment(&self, topic: &str, author: &str, body: &str) -> Result<TopicComment> {
        let topic = topic.trim();
        if topic.is_empty() {
            return Err(StoreError::Validation(
                "topic must not be blank".to_string(),
            ));
        }
        let id = Uuid::new_v4().to_string();
        let now = now_millis();
        let conn = self.conn.lock().expect("store mutex poisoned");
        let seq = next_comment_seq(&conn)?;
        conn.execute(
            "INSERT INTO item_comments (id, item_id, topic, author, body, created_at, seq)
             VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6)",
            params![id, topic, author, body, now, seq],
        )?;
        record_topic_event(&conn, topic, "comment", author, now)?;
        Ok(TopicComment {
            id,
            topic: topic.to_string(),
            author: author.to_string(),
            body: body.to_string(),
            created_at: now,
            seq,
        })
    }

    /// Every comment on `topic`, oldest first by `seq`, under any declared
    /// spelling of it (ADR-0022).
    pub fn list_topic_comments(&self, topic: &str) -> Result<Vec<TopicComment>> {
        let aliases = self.alias_map()?;
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut sql = String::from(
            "SELECT id, topic, author, body, created_at, seq FROM item_comments WHERE topic IS NOT NULL",
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        push_identity_group_filter(
            &mut sql,
            &mut args,
            "topic",
            &aliases.group_of(topic.trim()),
        );
        sql.push_str(" ORDER BY seq ASC");
        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let rows = stmt.query_map(rusqlite::params_from_iter(param_refs), |row| {
            Ok(TopicComment {
                id: row.get(0)?,
                topic: row.get(1)?,
                author: row.get(2)?,
                body: row.get(3)?,
                created_at: row.get(4)?,
                seq: row.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn list_comments(&self, item_id: &str) -> Result<Vec<Comment>> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, item_id)?;
        let item_id = resolved.as_str();
        let mut stmt = conn.prepare(
            "SELECT id, item_id, author, body, created_at, seq FROM item_comments
             WHERE item_id = ?1 ORDER BY created_at ASC, seq ASC",
        )?;
        let rows = stmt.query_map(params![item_id], |row| {
            Ok(Comment {
                id: row.get(0)?,
                item_id: row.get(1)?,
                author: row.get(2)?,
                body: row.get(3)?,
                created_at: row.get(4)?,
                seq: row.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Overwrites one comment's `body` in place — `redact_item`'s sibling
    /// for the thread rather than the item itself, so one leaked comment in
    /// an otherwise-fine thread doesn't force deleting the whole item. See
    /// ADR-0023, which amends ADR-0009's original "comments are append-only,
    /// no edit API" decision with this one narrow exception.
    ///
    /// Idempotent — redacting an already-redacted comment changes nothing.
    /// The audit trail is a lifecycle comment naming which comment was
    /// touched (its id, not its content) — never the body that was there,
    /// since quoting it would relocate the leak rather than close it.
    pub fn redact_comment(&self, item_id: &str, comment_id: &str, author: &str) -> Result<Comment> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let resolved = resolve_item_id(&conn, item_id)?;
        let item_id = resolved.as_str();
        let current = conn
            .query_row(
                "SELECT id, item_id, author, body, created_at, seq FROM item_comments
                 WHERE id = ?1 AND item_id = ?2",
                params![comment_id, item_id],
                |row| {
                    Ok(Comment {
                        id: row.get(0)?,
                        item_id: row.get(1)?,
                        author: row.get(2)?,
                        body: row.get(3)?,
                        created_at: row.get(4)?,
                        seq: row.get(5)?,
                    })
                },
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        if current.body == REDACTED {
            return Ok(current);
        }

        let now = now_millis();
        conn.execute(
            "UPDATE item_comments SET body = ?1 WHERE id = ?2",
            params![REDACTED, comment_id],
        )?;
        insert_lifecycle_comment(
            &conn,
            item_id,
            author,
            &format!("redacted comment {comment_id}"),
            now,
        )?;
        Ok(Comment {
            body: REDACTED.to_string(),
            ..current
        })
    }

    /// [`Store::redact_comment`] for a comment that belongs to a topic: overwrites
    /// the body in place and leaves a topic comment naming the redacted comment's
    /// id (never its content) as the audit trail. The comment is named by the
    /// topic it was written to, under any spelling of it; an item's comment is
    /// never reachable from here. Idempotent.
    pub fn redact_topic_comment(
        &self,
        topic: &str,
        comment_id: &str,
        author: &str,
    ) -> Result<TopicComment> {
        let aliases = self.alias_map()?;
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut sql = String::from(
            "SELECT id, topic, author, body, created_at, seq FROM item_comments
             WHERE topic IS NOT NULL AND id = ?",
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(comment_id.to_string())];
        push_identity_group_filter(
            &mut sql,
            &mut args,
            "topic",
            &aliases.group_of(topic.trim()),
        );
        let param_refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let current = conn
            .query_row(&sql, rusqlite::params_from_iter(param_refs), |row| {
                Ok(TopicComment {
                    id: row.get(0)?,
                    topic: row.get(1)?,
                    author: row.get(2)?,
                    body: row.get(3)?,
                    created_at: row.get(4)?,
                    seq: row.get(5)?,
                })
            })
            .optional()?
            .ok_or(StoreError::NotFound)?;
        if current.body == REDACTED {
            return Ok(current);
        }
        let now = now_millis();
        conn.execute(
            "UPDATE item_comments SET body = ?1 WHERE id = ?2",
            params![REDACTED, comment_id],
        )?;
        let audit_seq = next_comment_seq(&conn)?;
        conn.execute(
            "INSERT INTO item_comments (id, item_id, topic, author, body, created_at, seq)
             VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6)",
            params![
                Uuid::new_v4().to_string(),
                current.topic,
                author,
                format!("redacted comment {comment_id}"),
                now,
                audit_seq
            ],
        )?;
        Ok(TopicComment {
            body: REDACTED.to_string(),
            ..current
        })
    }

    /// `list_items`'s superset: adds tag filtering (`tags`/`tag_match`) and
    /// full-text search (`query`, matched against title+body via `items_fts`
    /// or a comment's body via `comments_fts` — an item whose thread
    /// mentions the term is as findable as one whose title does).
    /// `list_items` itself is untouched — this is a separate method so its
    /// existing callers/tests can't regress.
    ///
    /// Seven independent, already-existing filter/sort dimensions — a
    /// params struct would be a separate refactor spanning `list_items` too
    /// (not scoped to ADR-0020, which only adds `order`), not a fix for
    /// this method alone.
    #[allow(clippy::too_many_arguments)]
    pub fn search_items(
        &self,
        topic: Option<&str>,
        state: Option<State>,
        tags: &[String],
        tag_match: TagMatch,
        query: Option<&str>,
        archived: Option<bool>,
        order: SortOrder,
    ) -> Result<Vec<Item>> {
        let aliases = self.alias_map()?;
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut sql = format!("SELECT {} FROM items i WHERE 1=1", item_columns("i."));
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

        if let Some(t) = topic {
            push_identity_group_filter(&mut sql, &mut args, "i.topic", &aliases.group_of(t));
        }
        if let Some(s) = state {
            sql.push_str(" AND i.state = ?");
            args.push(Box::new(s.as_str().to_string()));
        }
        // Matches against either items_fts (title/body) or comments_fts (a
        // comment's body, joined back to its item via item_id) — a thread's
        // conversation is as searchable as its opening title/body, not just
        // the part that happened to be written first.
        if let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) {
            sql.push_str(
                " AND (i.rowid IN (SELECT rowid FROM items_fts WHERE items_fts MATCH ?)
                   OR i.id IN (SELECT item_id FROM item_comments WHERE rowid IN
                       (SELECT rowid FROM comments_fts WHERE comments_fts MATCH ?)))",
            );
            let phrase = fts5_match_query(q);
            args.push(Box::new(phrase.clone()));
            args.push(Box::new(phrase));
        }
        if !tags.is_empty() {
            let placeholders = std::iter::repeat_n("?", tags.len())
                .collect::<Vec<_>>()
                .join(", ");
            match tag_match {
                TagMatch::Any => {
                    sql.push_str(&format!(
                        " AND i.id IN (SELECT item_id FROM item_tags WHERE tag IN ({placeholders}))"
                    ));
                }
                TagMatch::All => {
                    // Counted against the *distinct* input tags to match
                    // COUNT(DISTINCT tag): a caller asking for ["a", "a"]
                    // means "all of: a", which no item could satisfy if the
                    // required count were the raw slice length.
                    let required: std::collections::HashSet<&String> = tags.iter().collect();
                    sql.push_str(&format!(
                        " AND i.id IN (SELECT item_id FROM item_tags WHERE tag IN ({placeholders})
                           GROUP BY item_id HAVING COUNT(DISTINCT tag) = {})",
                        required.len()
                    ));
                }
            }
            for tag in tags {
                args.push(Box::new(tag.clone()));
            }
        }
        if archived.unwrap_or(false) {
            sql.push_str(" AND i.archived_at IS NOT NULL");
        } else {
            sql.push_str(" AND i.archived_at IS NULL");
        }
        sql.push_str(" ORDER BY i.updated_at ");
        sql.push_str(order.sql_keyword());

        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let rows = stmt.query_map(
            rusqlite::params_from_iter(param_refs),
            item_from_row_without_tags,
        )?;
        let items: Vec<Item> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        attach_tags(&conn, items).map_err(Into::into)
    }
}

/// Builds an FTS5 `MATCH` argument out of a raw, untrusted search string.
///
/// FTS5 parses its own query syntax out of the raw string, so an ordinary
/// search term (`severity:medium`, `awaiting-release`, `@scope/name`) read
/// literally is a syntax error, not a search — quoting each word as its own
/// phrase literal (`"word"`) makes it match as plain text instead.
///
/// Quoting is done **per word**, not once around the whole query: a single
/// phrase literal around a multi-word query (the original shape here) means
/// "these words, adjacent, in this exact order" — which silently returns
/// nothing for any multi-word query that isn't already an exact contiguous
/// substring of the indexed text. Splitting on whitespace and
/// joining the per-word phrases with FTS5's default (implicit-AND) operator
/// asks for "all these words, anywhere" instead, which is what a search box
/// caller actually means. A trailing `*` prefix-matches each word, so a
/// query word also finds a token carrying a suffix `unicode61` (the default
/// tokenizer, no CJK segmentation) doesn't split off — e.g. a Korean
/// particle glued onto the noun the caller searched for.
fn fts5_match_query(q: &str) -> String {
    q.split_whitespace()
        .map(|word| format!("\"{}\"*", word.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The file a database is snapshotted to before the ADR-0028 migration.
fn topic_comments_backup_path(db_path: &str) -> String {
    format!("{db_path}.pre-topic-comments.bak")
}

/// Writes a consistent snapshot of the database next to it before the ADR-0028
/// migration rebuilds its comment and event tables.
///
/// The migration is one transaction, so a failure leaves the database as it
/// was; the snapshot is for the other failure -- a database that migrates fine
/// and then turns out to need the old shape back (rolling the server binary
/// back). `VACUUM INTO` is a point-in-time copy even while the database is in
/// WAL mode, unlike copying the file. Written once: a snapshot already there is
/// kept, since it is the older one. An in-memory database has nothing to keep.
fn snapshot_before_topic_comments(conn: &Connection, db_path: &str) -> Result<()> {
    if db_path.is_empty() || db_path == ":memory:" {
        return Ok(());
    }
    let has_comments: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'item_comments'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !has_comments || table_has_column(conn, "item_comments", "topic")? {
        return Ok(());
    }
    let backup = topic_comments_backup_path(db_path);
    if std::path::Path::new(&backup).exists() {
        return Ok(());
    }
    conn.execute("VACUUM INTO ?1", params![backup])?;
    Ok(())
}

/// Whether `table` has a column named `column`.
fn table_has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names.iter().any(|n| n == column))
}

/// Runs `sql` as one transaction, rolling back if any statement fails -- a
/// table swap that stops halfway must not leave the live table missing.
fn run_atomically(conn: &Connection, sql: &str) -> rusqlite::Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match conn.execute_batch(sql) {
        Ok(()) => conn.execute_batch("COMMIT"),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Upgrades a database created before
/// [ADR-0028](../../../docs/decisions/ADR-0028-topic-comments.md): `item_comments`
/// and `item_events` are rebuilt with a nullable item reference, a `topic`
/// column and a check that exactly one of the two is set; comments also gain
/// `seq`.
///
/// SQLite cannot drop a `NOT NULL`, so each table is copied into the new shape
/// and swapped in, in one transaction. Existing rows keep their item and their
/// `rowid` (the comment full-text index reads comment bodies through it), and
/// comments are numbered in the order they were written -- `created_at`, then
/// `rowid` for ties. Idempotent: a table that already has `topic` is left alone.
fn migrate_topic_comments(conn: &Connection) -> rusqlite::Result<()> {
    if !table_has_column(conn, "item_comments", "topic")? {
        run_atomically(
            conn,
            "DROP TRIGGER IF EXISTS comments_fts_ai;
             DROP TRIGGER IF EXISTS comments_fts_ad;
             DROP TRIGGER IF EXISTS comments_fts_au;
             CREATE TABLE item_comments_new (
                 id         TEXT PRIMARY KEY,
                 item_id    TEXT REFERENCES items(id),
                 topic      TEXT,
                 author     TEXT NOT NULL,
                 body       TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 seq        INTEGER NOT NULL,
                 CHECK ((item_id IS NULL) <> (topic IS NULL))
             );
             INSERT INTO item_comments_new (rowid, id, item_id, topic, author, body, created_at, seq)
                 SELECT rowid, id, item_id, NULL, author, body, created_at,
                        ROW_NUMBER() OVER (ORDER BY created_at, rowid)
                 FROM item_comments;
             DROP TABLE item_comments;
             ALTER TABLE item_comments_new RENAME TO item_comments;
             CREATE INDEX idx_item_comments_item ON item_comments(item_id, created_at);
             CREATE TRIGGER comments_fts_ai AFTER INSERT ON item_comments BEGIN
                 INSERT INTO comments_fts(rowid, body) VALUES (new.rowid, new.body);
             END;
             CREATE TRIGGER comments_fts_ad AFTER DELETE ON item_comments BEGIN
                 INSERT INTO comments_fts(comments_fts, rowid, body) VALUES('delete', old.rowid, old.body);
             END;
             CREATE TRIGGER comments_fts_au AFTER UPDATE ON item_comments BEGIN
                 INSERT INTO comments_fts(comments_fts, rowid, body) VALUES('delete', old.rowid, old.body);
                 INSERT INTO comments_fts(rowid, body) VALUES (new.rowid, new.body);
             END;",
        )?;
    }
    if !table_has_column(conn, "item_events", "topic")? {
        run_atomically(
            conn,
            "CREATE TABLE item_events_new (
                 seq INTEGER PRIMARY KEY,
                 item_id TEXT REFERENCES items(id),
                 topic TEXT,
                 kind TEXT NOT NULL,
                 actor TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 CHECK ((item_id IS NULL) <> (topic IS NULL))
             );
             INSERT INTO item_events_new (seq, item_id, topic, kind, actor, created_at)
                 SELECT seq, item_id, NULL, kind, actor, created_at FROM item_events;
             DROP TABLE item_events;
             ALTER TABLE item_events_new RENAME TO item_events;
             CREATE INDEX idx_item_events_item ON item_events(item_id);",
        )?;
    }
    Ok(())
}

/// Upgrades a database created before [ADR-0010](../../../docs/decisions/ADR-0010-item-from-to-turn.md):
/// `items.owner` becomes `items.assignee`, and a new nullable `items.requester`
/// column is added. `CREATE TABLE IF NOT EXISTS` above already gives a fresh
/// database both new columns directly, so this only fires for a database that
/// still has the pre-ADR-0010 `owner` column — checked via `pragma_table_info`
/// rather than tracking a schema-version number, since that's the one fact
/// this migration actually depends on. Idempotent: a database already
/// migrated (or created fresh) has no `owner` column, so this is a no-op.
fn migrate_owner_to_requester_assignee(conn: &Connection) -> rusqlite::Result<()> {
    let has_owner_column: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('items') WHERE name = 'owner'")?
        .exists([])?;
    if has_owner_column {
        conn.execute_batch(
            "ALTER TABLE items RENAME COLUMN owner TO assignee;
             ALTER TABLE items ADD COLUMN requester TEXT;",
        )?;
    }
    Ok(())
}

/// Upgrades a database created before [ADR-0013](../../../docs/decisions/ADR-0013-item-archive-and-delete.md):
/// adds the nullable `items.archived_at` column. `CREATE TABLE IF NOT EXISTS` above already
/// gives a fresh database this column directly, so this only fires for a database that
/// predates it — checked via `pragma_table_info`, same pattern as
/// `migrate_owner_to_requester_assignee`. Idempotent.
fn migrate_add_archived_at(conn: &Connection) -> rusqlite::Result<()> {
    let has_column: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('items') WHERE name = 'archived_at'")?
        .exists([])?;
    if !has_column {
        conn.execute_batch("ALTER TABLE items ADD COLUMN archived_at INTEGER;")?;
    }
    Ok(())
}

/// Upgrades a database created before [ADR-0016](../../../docs/decisions/ADR-0016-item-seq-alias.md):
/// adds the nullable `items.seq` column and backfills it in creation order
/// (`created_at` ASC, `id` ASC as a deterministic tiebreak for rows sharing a
/// millisecond) so existing items get the same stable, never-reused numbering
/// a fresh database assigns at `create_item` time. Seeds `seq_counter` to
/// continue from the highest assigned value. Same `pragma_table_info`-gated,
/// idempotent shape as `migrate_add_archived_at`.
fn migrate_add_item_seq(conn: &Connection) -> rusqlite::Result<()> {
    let has_column: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('items') WHERE name = 'seq'")?
        .exists([])?;
    if !has_column {
        conn.execute_batch("ALTER TABLE items ADD COLUMN seq INTEGER;")?;
        conn.execute(
            "UPDATE items SET seq = (
                 SELECT COUNT(*) FROM items i2
                 WHERE i2.created_at < items.created_at
                    OR (i2.created_at = items.created_at AND i2.id < items.id)
             ) + 1",
            [],
        )?;
        conn.execute(
            "INSERT INTO seq_counter (id, next) VALUES (1, (SELECT COALESCE(MAX(seq), 0) + 1 FROM items))
             ON CONFLICT(id) DO UPDATE SET next = excluded.next",
            [],
        )?;
    }
    Ok(())
}

fn existing_state_conflict(conn: &Connection, id: &str, op: &str) -> Result<StoreError> {
    match row_to_item(conn, id)? {
        Some(item) => Ok(StoreError::Conflict(format!(
            "cannot {op}: item is {}",
            item.state.as_str()
        ))),
        None => Ok(StoreError::NotFound),
    }
}

/// Same shape as [`existing_state_conflict`], but for `approve_item`/
/// `reject_item`, whose `WHERE` clause can fail for either of two reasons —
/// wrong state, or a `requester` mismatch (ADR-0019) — that a caller needs to
/// tell apart: a wrong-state conflict is a stale-state retry, a requester
/// mismatch is an authorization violation (or a drifted identity fixable via
/// `set_item_requester`, or, since ADR-0022, by declaring an alias between the
/// two spellings).
///
/// `author` and the item's `requester` are shown resolved to their canonical
/// spelling (same `aliases` the caller already resolved the match attempt
/// with), not as raw strings — two spellings that are already the same
/// declared identity never reach this branch (the `WHERE` clause would have
/// matched), but showing the canonical on both sides keeps the message
/// naming one identity per side consistently instead of whatever spelling
/// happened to be typed or stored.
fn approve_reject_conflict(
    conn: &Connection,
    aliases: &AliasMap,
    id: &str,
    op: &str,
    author: &str,
) -> Result<StoreError> {
    match row_to_item(conn, id)? {
        Some(item) => {
            if item.state != State::Resolved {
                Ok(StoreError::Conflict(format!(
                    "cannot {op}: item is {}",
                    item.state.as_str()
                )))
            } else {
                let requester = item.requester.as_deref().unwrap_or("(unset)");
                let author = aliases.resolve(author);
                let requester = aliases.resolve(requester);
                Ok(StoreError::Conflict(format!(
                    "cannot {op}: caller `{author}` does not match item's requester `{requester}` \
                     — if this is a drifted identity rather than a genuine wrong-party call, use \
                     set_item_requester to correct it, or declare an alias between the two spellings"
                )))
            }
        }
        None => Ok(StoreError::NotFound),
    }
}

/// Resolves a caller-supplied item identifier to the canonical UUID. Accepts
/// either the UUID itself or the item's short numeric alias (`seq`), with or
/// without a leading `#` (`"142"` and `"#142"` both work) — see
/// [ADR-0016](../../../docs/decisions/ADR-0016-item-seq-alias.md). A UUID
/// never parses as a bare integer, so the two formats can't collide.
///
/// Either form must name an existing item, or this is `NotFound`. An id used
/// to pass through unchecked, so a method without its own existence check
/// answered a reference to nothing as if it named an item with no comments or
/// no tags — easy to hit with the first characters of an id copied from a
/// note. Every public `Store` method that takes an item id calls this first,
/// so callers below it always see the UUID of an item that exists.
fn resolve_item_id(conn: &Connection, id: &str) -> Result<String> {
    let candidate = id.strip_prefix('#').unwrap_or(id);
    let found = match candidate.parse::<i64>() {
        Ok(seq) => conn.query_row("SELECT id FROM items WHERE seq = ?1", params![seq], |row| {
            row.get(0)
        }),
        Err(_) => conn.query_row("SELECT id FROM items WHERE id = ?1", params![id], |row| {
            row.get(0)
        }),
    };
    found.optional()?.ok_or(StoreError::NotFound)
}

/// Records `author`/`body` as an atomic comment on `item_id`, sharing the
/// same `now` as the `UPDATE` it's paired with — the operations that call
/// this write the comment as part of the same change, not as separate
/// activity. Shared by `reject_item`/`reopen_item`/`approve_item`/
/// `close_with_resolution`/`set_item_requester`.
fn insert_lifecycle_comment(
    conn: &Connection,
    item_id: &str,
    author: &str,
    body: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let comment_id = Uuid::new_v4().to_string();
    let seq = next_comment_seq(conn)?;
    conn.execute(
        "INSERT INTO item_comments (id, item_id, author, body, created_at, seq) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![comment_id, item_id, author, body, now, seq],
    )?;
    Ok(())
}

/// Allocates the next comment `seq` -- the comment-side twin of `record_event`'s
/// counter, race-free under the store's connection-wide mutex. Shared by item
/// and topic comments so one cursor reads both.
fn next_comment_seq(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "UPDATE comment_seq_counter SET next = next + 1 WHERE id = 1 RETURNING next - 1",
        [],
        |row| row.get(0),
    )
}

/// Records one `item_events` row and advances `event_seq_counter` — the
/// event-log twin of `insert_lifecycle_comment`. Race-free under the
/// store's connection-wide mutex, same reasoning as `items.seq`
/// (ADR-0016's comment on `seq_counter`). Not wrapped in a SQL
/// transaction with the caller's own write, matching every other
/// multi-statement method in this file (`submit_item`,
/// `close_with_reason`, …) — none of them transaction-wrap their state
/// update against `insert_lifecycle_comment` either; this file's existing
/// convention already accepts that risk for a single-process, single-
/// connection store (`principles.md`: no separate reliability target set).
fn record_event(
    conn: &Connection,
    item_id: &str,
    kind: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let seq: i64 = conn.query_row(
        "UPDATE event_seq_counter SET next = next + 1 WHERE id = 1 RETURNING next - 1",
        [],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO item_events (seq, item_id, kind, actor, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![seq, item_id, kind, actor, now],
    )?;
    Ok(())
}

/// `record_event`'s sibling for activity that has no item -- a topic comment.
fn record_topic_event(
    conn: &Connection,
    topic: &str,
    kind: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let seq: i64 = conn.query_row(
        "UPDATE event_seq_counter SET next = next + 1 WHERE id = 1 RETURNING next - 1",
        [],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO item_events (seq, item_id, topic, kind, actor, created_at) VALUES (?1, NULL, ?2, ?3, ?4, ?5)",
        params![seq, topic, kind, actor, now],
    )?;
    Ok(())
}

fn row_to_item(conn: &Connection, id: &str) -> Result<Option<Item>> {
    let item = conn
        .query_row(
            &format!(
                "SELECT {} FROM items WHERE items.id = ?1",
                item_columns("items.")
            ),
            params![id],
            item_from_row_without_tags,
        )
        .optional()?;
    match item {
        Some(item) => Ok(Some(attach_tags(conn, vec![item])?.remove(0))),
        None => Ok(None),
    }
}

/// The column list every item `SELECT` in this module shares, in the order
/// [`item_from_row_without_tags`] reads them. `qualifier` is the table name
/// or alias plus a dot — always qualified, never bare, so the correlated
/// subquery below can't be read as referring to `item_events` and so one
/// spelling of this list serves a query that aliases `items` and one that
/// doesn't.
///
/// The last column is `state_since` ([ADR-0024]): derived here rather than
/// stored, so it can't drift from the transition log it summarizes — the
/// same treatment `turn`/`open` get. Only `created`/`transition` rows count,
/// which is what keeps a comment from moving it the way it moves
/// `updated_at`. `MAX` over both kinds needs no `CASE`: a transition is
/// always later than the creation it followed, so it wins whenever one
/// exists, and an item with neither row predates the event log and correctly
/// reads `NULL` rather than claiming to have stood here since it was filed.
///
/// [ADR-0024]: ../../../docs/decisions/ADR-0024-item-state-since.md
fn item_columns(qualifier: &str) -> String {
    format!(
        "{q}id, {q}topic, {q}title, {q}body, {q}state, {q}resolution, {q}requester, {q}assignee,          {q}created_at, {q}updated_at, {q}archived_at, {q}seq,          (SELECT MAX(e.created_at) FROM item_events e           WHERE e.item_id = {q}id AND e.kind IN ('created', 'transition')) AS state_since",
        q = qualifier
    )
}

/// Reads every non-tag column. Safe to use inside `query_map` closures
/// because it never re-borrows `conn`. Expects the column order
/// [`item_columns`] emits.
fn item_from_row_without_tags(row: &rusqlite::Row) -> rusqlite::Result<Item> {
    let state_str: String = row.get(4)?;
    let resolution_str: Option<String> = row.get(5)?;
    let state = State::parse(&state_str).expect("state column always holds a valid State");
    Ok(Item {
        id: row.get(0)?,
        topic: row.get(1)?,
        title: row.get(2)?,
        body: row.get(3)?,
        state,
        resolution: resolution_str.and_then(|s| Resolution::parse(&s)),
        requester: row.get(6)?,
        assignee: row.get(7)?,
        turn: Item::turn_for(state),
        open: Item::is_open(state),
        tags: Vec::new(),
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
        archived_at: row.get(10)?,
        seq: row.get(11)?,
        state_since: row.get(12)?,
    })
}

/// `?, ?, …` with one placeholder per spelling — for a fixed-shape SQL string
/// that can't use the incremental `push_identity_group_filter`.
fn placeholders(n: usize) -> String {
    std::iter::repeat_n("?", n).collect::<Vec<_>>().join(", ")
}

/// `<column> COLLATE NOCASE IN (?, ?, …)`, one placeholder per spelling — the
/// fixed-shape counterpart to [`push_identity_group_filter`] for a SQL string
/// built with `format!` instead of accumulated onto a `WHERE 1=1` base.
///
/// The collation goes on the **left operand**, same reasoning as
/// `push_identity_group_filter`'s doc comment: SQLite attaches `COLLATE` to
/// the expression it follows, so writing it inside the parens instead would
/// apply it to a list element and leave the comparison case-sensitive —
/// silently undoing group matching for whichever column uses it. Both
/// functions encode this rule so it exists in exactly two places, not once
/// per call site.
fn identity_group_predicate(column: &str, n: usize) -> String {
    format!("{column} COLLATE NOCASE IN ({})", placeholders(n))
}

/// Every physical `workers` row whose id is a spelling in `group`, oldest
/// registration first (`rowid` breaks ties) — a deterministic order, because
/// a plain `SELECT … WHERE id COLLATE NOCASE IN (…)` leaves it to the query
/// plan, and two statements over the same predicate can disagree.
fn group_worker_rows(conn: &Connection, group: &[String]) -> Result<Vec<Worker>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id, topics, online FROM workers WHERE {} ORDER BY registered_at, rowid",
        identity_group_predicate("id", group.len())
    ))?;
    let rows = stmt.query_map(rusqlite::params_from_iter(group.iter()), |row| {
        let topics_json: String = row.get(1)?;
        Ok(Worker {
            id: row.get(0)?,
            topics: serde_json::from_str(&topics_json).unwrap_or_default(),
            online: row.get::<_, i64>(2)? != 0,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

/// The row that names an identity when it has several: the one stored under
/// the declared canonical spelling of `id` if there is one, else the oldest
/// registration (`rows` arrive in that order). Both `get_worker` and
/// `register_worker` pick through here so a read and a write over the same
/// identity can never land on different rows.
fn pick_worker_row<'a>(aliases: &AliasMap, id: &str, rows: &'a [Worker]) -> Option<&'a Worker> {
    let canonical = aliases.resolve(id);
    rows.iter()
        .find(|row| crate::domain::identity_eq(&row.id, canonical))
        .or_else(|| rows.first())
}

/// Appends ` AND <column> COLLATE NOCASE IN (?, ?, …)` and pushes one argument
/// per spelling in the identity's group.
///
/// The collation goes on the **left operand**. SQLite attaches `COLLATE` to the
/// expression it follows, so `x IN (? COLLATE NOCASE)` would apply it to the
/// list element and leave the comparison case-sensitive -- silently undoing
/// ADR-0021 for every column converted this way. See [`identity_group_predicate`]
/// for the same rule applied to a fixed-shape (non-accumulating) SQL string.
fn push_identity_group_filter(
    sql: &mut String,
    args: &mut Vec<Box<dyn rusqlite::ToSql>>,
    column: &str,
    group: &[String],
) {
    sql.push_str(" AND ");
    sql.push_str(column);
    sql.push_str(" COLLATE NOCASE IN (");
    for (i, spelling) in group.iter().enumerate() {
        if i > 0 {
            sql.push_str(", ");
        }
        sql.push('?');
        args.push(Box::new(spelling.clone()));
    }
    sql.push(')');
}

/// Runs after the `Statement` borrow of `conn` has ended, filling in each
/// item's `tags` with a second query per item (N+1 — fine at this project's
/// scale, see principles.md "Simplicity > reliability > scalability").
fn attach_tags(conn: &Connection, mut items: Vec<Item>) -> rusqlite::Result<Vec<Item>> {
    for item in &mut items {
        item.tags = tags_for_item(conn, &item.id)?;
    }
    Ok(items)
}

fn tags_for_item(conn: &Connection, item_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT tag FROM item_tags WHERE item_id = ?1 ORDER BY tag")?;
    let rows = stmt.query_map(params![item_id], |row| row.get::<_, String>(0))?;
    rows.collect()
}

/// `None` if `id` doesn't exist — used by `related_items` to silently skip
/// a `related:` tag whose target no longer resolves to a real item.
fn fetch_seq_and_title(conn: &Connection, id: &str) -> rusqlite::Result<Option<(i64, String)>> {
    conn.query_row(
        "SELECT seq, title FROM items WHERE id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

fn tag_count_from_row(row: &rusqlite::Row) -> rusqlite::Result<TagCount> {
    Ok(TagCount {
        tag: row.get(0)?,
        count: row.get(1)?,
    })
}

fn topic_count_from_row(row: &rusqlite::Row) -> rusqlite::Result<TopicCount> {
    Ok(TopicCount {
        topic: row.get(0)?,
        count: row.get(1)?,
        aliases: Vec::new(),
        owned_by: Vec::new(),
        owned_by_exact: Vec::new(),
        open_unclaimed: row.get(2)?,
        comments: 0,
    })
}

/// The part after the last `/` — the whole string when there is no
/// separator. Trailing slashes are stripped first, so `"acme/widget/"`
/// yields `"widget"`, not the empty string a naive `rsplit` would give
/// (which would make it match any other trailing-slash topic).  A topic
/// that is nothing but slashes (or empty) has no real segment to strip down
/// to and correctly yields `""` — callers must not treat that as a segment
/// worth matching on (see the guard in `topic_candidates`).
fn last_segment(topic: &str) -> &str {
    let trimmed = topic.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn open_test_store() -> Store {
        Store::open(":memory:").expect("in-memory store opens")
    }

    #[test]
    fn record_event_allocates_a_dedicated_monotonic_seq() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t1", None, &[], None)
            .unwrap();
        let conn = store.conn.lock().unwrap();
        record_event(&conn, &item.id, "comment", "acme/alice", 1_000).unwrap();
        record_event(&conn, &item.id, "comment", "acme/alice", 1_001).unwrap();
        drop(conn);
        let events: Vec<i64> = store
            .conn
            .lock()
            .unwrap()
            .prepare("SELECT seq FROM item_events ORDER BY seq")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        // create_item itself now also records a "created" event (Task 2),
        // so three rows exist total: pin the counter's exact behavior on
        // the last two (the pair explicitly recorded above), not the total.
        assert_eq!(events.len(), 3);
        let last_two = &events[1..];
        assert_eq!(last_two[1], last_two[0] + 1);
    }

    #[test]
    fn record_event_never_reuses_a_seq_after_the_item_is_deleted() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t1", None, &[], None)
            .unwrap();
        let conn = store.conn.lock().unwrap();
        record_event(&conn, &item.id, "comment", "acme/alice", 1_000).unwrap();
        let seq_before: i64 = conn
            .query_row("SELECT MAX(seq) FROM item_events", [], |r| r.get(0))
            .unwrap();
        drop(conn);
        store.delete_item(&item.id).unwrap();
        let item2 = store
            .create_item("acme/widget", "t2", None, &[], None)
            .unwrap();
        let conn = store.conn.lock().unwrap();
        record_event(&conn, &item2.id, "comment", "acme/alice", 1_001).unwrap();
        let seq_after: i64 = conn
            .query_row("SELECT MAX(seq) FROM item_events", [], |r| r.get(0))
            .unwrap();
        assert!(seq_after > seq_before, "seq must not go backwards or reuse");
    }

    #[test]
    fn delete_item_cascades_its_events() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t1", None, &[], None)
            .unwrap();
        {
            let conn = store.conn.lock().unwrap();
            record_event(&conn, &item.id, "comment", "acme/alice", 1_000).unwrap();
        }
        store.delete_item(&item.id).unwrap();
        let count: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM item_events WHERE item_id = ?1",
                params![item.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn create_item_records_a_created_event() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t1", None, &[], Some("acme/alice"))
            .unwrap();
        let kinds: Vec<String> = store
            .conn
            .lock()
            .unwrap()
            .prepare("SELECT kind FROM item_events WHERE item_id = ?1")
            .unwrap()
            .query_map(params![item.id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(kinds, vec!["created".to_string()]);
    }

    #[test]
    fn create_item_with_no_requester_records_created_with_an_unknown_actor() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t1", None, &[], None)
            .unwrap();
        let actor: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT actor FROM item_events WHERE item_id = ?1",
                params![item.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(actor, "unknown");
    }

    #[test]
    fn add_comment_records_a_comment_event() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t1", None, &[], None)
            .unwrap();
        store.add_comment(&item.id, "acme/alice", "hello").unwrap();
        let kinds: Vec<String> = store
            .conn
            .lock()
            .unwrap()
            .prepare("SELECT kind FROM item_events WHERE item_id = ?1 ORDER BY seq")
            .unwrap()
            .query_map(params![item.id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(kinds, vec!["created".to_string(), "comment".to_string()]);
    }

    #[test]
    fn every_transition_method_records_a_transition_event() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t1", None, &[], Some("acme/req"))
            .unwrap();
        store.claim_item(&item.id, "acme/assignee").unwrap();
        store.submit_item(&item.id, "acme/assignee", None).unwrap();
        store
            .reject_item(&item.id, "acme/req", "not quite")
            .unwrap();
        store.submit_item(&item.id, "acme/assignee", None).unwrap();
        store.approve_item(&item.id, "acme/req").unwrap();

        let item2 = store
            .create_item("acme/widget", "t2", None, &[], None)
            .unwrap();
        store.claim_item(&item2.id, "acme/assignee").unwrap();
        store.force_close_item(&item2.id, "acme/admin").unwrap();

        let item3 = store
            .create_item("acme/widget", "t3", None, &[], None)
            .unwrap();
        store.claim_item(&item3.id, "acme/assignee").unwrap();
        store.force_close_item(&item3.id, "acme/admin").unwrap();
        store
            .reopen_item(&item3.id, "acme/admin", "reopen for retest")
            .unwrap();

        let item4 = store
            .create_item("acme/widget", "t4", None, &[], None)
            .unwrap();
        store
            .block_item(&item4.id, "acme/admin", "waiting on dep")
            .unwrap();

        let item5 = store
            .create_item("acme/widget", "t5", None, &[], None)
            .unwrap();
        let item6 = store
            .create_item("acme/widget", "t6", None, &[], None)
            .unwrap();
        store
            .merge_item(&item5.id, &item6.id, "acme/admin")
            .unwrap();

        for id in [&item.id, &item2.id, &item3.id, &item4.id, &item5.id] {
            let count: i64 = store
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM item_events WHERE item_id = ?1 AND kind = 'transition'",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(count > 0, "item {id} recorded no transition event");
        }
        // item 1's chain: claim, submit, reject, submit, approve = 5 transitions.
        let item1_count: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM item_events WHERE item_id = ?1 AND kind = 'transition'",
                params![item.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(item1_count, 5);
    }

    #[test]
    fn list_events_matches_assignee_requester_and_topic_scope_like_mine_does() {
        let store = open_test_store();
        store
            .register_worker("acme/bot", &["acme/widget".to_string()])
            .unwrap();
        let by_assignee = store
            .create_item("acme/other-topic", "t1", None, &[], None)
            .unwrap();
        store.claim_item(&by_assignee.id, "acme/bot").unwrap();
        store
            .add_comment(&by_assignee.id, "acme/someone", "note")
            .unwrap();

        let by_topic = store
            .create_item("acme/widget", "t2", None, &[], None)
            .unwrap();

        let unrelated = store
            .create_item("acme/other-topic", "t3", None, &[], None)
            .unwrap();

        let (events, _cursor) = store.list_events("acme/bot", 0, 50).unwrap();
        let seen_items: std::collections::HashSet<String> =
            events.iter().filter_map(|e| e.item_id.clone()).collect();
        assert!(seen_items.contains(&by_assignee.id));
        assert!(
            seen_items.contains(&by_topic.id),
            "open item under registered topic_scope must be seen, mirroring mine's own-topic clause"
        );
        assert!(!seen_items.contains(&unrelated.id));
    }

    #[test]
    fn list_events_folds_declared_aliases_into_the_worker_group() {
        let store = open_test_store();
        store
            .register_worker("acme/bot", &["acme/widget".to_string()])
            .unwrap();
        store.put_alias("bot-old-name", "acme/bot").unwrap();
        let item = store
            .create_item("acme/other-topic", "t1", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "acme/bot").unwrap();
        // Look the events up under the *alias*, not the registered spelling
        // -- get_worker itself already folds aliases (ADR-0022), so this
        // proves list_events' NotFound gate also resolves through it rather
        // than requiring the registration's exact spelling.
        let (events, _) = store.list_events("bot-old-name", 0, 50).unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.item_id.as_deref() == Some(item.id.as_str()))
        );
    }

    #[test]
    fn list_events_cursor_advances_past_irrelevant_events_without_losing_relevant_ones() {
        let store = open_test_store();
        store
            .register_worker("acme/bot", &["acme/widget".to_string()])
            .unwrap();
        let relevant = store
            .create_item("acme/widget", "mine", None, &[], None)
            .unwrap();
        for _ in 0..5 {
            let noise = store
                .create_item("acme/other-topic", "noise", None, &[], None)
                .unwrap();
            store.claim_item(&noise.id, "acme/someone-else").unwrap();
        }
        let (events, cursor) = store.list_events("acme/bot", 0, 50).unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.item_id.as_deref() == Some(relevant.id.as_str()))
        );
        let max_seq: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT MAX(seq) FROM item_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cursor, max_seq);
    }

    #[test]
    fn list_events_since_the_current_cursor_returns_nothing_new() {
        let store = open_test_store();
        store
            .register_worker("acme/bot", &["acme/widget".to_string()])
            .unwrap();
        store
            .create_item("acme/widget", "t1", None, &[], None)
            .unwrap();
        let (_first, cursor) = store.list_events("acme/bot", 0, 50).unwrap();
        let (second, cursor2) = store.list_events("acme/bot", cursor, 50).unwrap();
        assert!(second.is_empty());
        assert_eq!(
            cursor2, cursor,
            "polling with no new activity is idempotent"
        );
    }

    #[test]
    fn list_events_unregistered_worker_returns_not_found() {
        let store = open_test_store();
        let result = store.list_events("acme/never-registered", 0, 50);
        assert!(matches!(result, Err(StoreError::NotFound)));
    }

    /// The MAX_SCANNED safety cap must never lose a relevant event -- it may
    /// only delay finding it to a later poll. 6,001 events (well past the
    /// 5,000 cap) with the relevant one last: the first call exhausts the
    /// cap without matching anything and still advances the cursor; the
    /// second call, starting from that cursor, finds it.
    #[test]
    fn list_events_scan_cap_delays_but_never_loses_a_relevant_event() {
        let store = open_test_store();
        store
            .register_worker("acme/bot", &["acme/widget".to_string()])
            .unwrap();
        // create_item alone is enough noise -- one event per item, no
        // requester/assignee/matching topic, so is_stakeholder and
        // is_in_scope are both false regardless of claim state. Not
        // claiming keeps the count at exactly 6,000 noise events (claiming
        // too would double it to 12,000 and this test's two-poll math
        // below assumes 6,000 -- ceil(6000 / MAX_SCANNED=5000) = 2 polls).
        for _ in 0..6_000 {
            store
                .create_item("acme/other-topic", "noise", None, &[], None)
                .unwrap();
        }
        let relevant = store
            .create_item("acme/widget", "mine", None, &[], None)
            .unwrap();

        let (first, cursor1) = store.list_events("acme/bot", 0, 50).unwrap();
        assert!(
            !first
                .iter()
                .any(|e| e.item_id.as_deref() == Some(relevant.id.as_str())),
            "the scan cap must stop before reaching the relevant event on the first call"
        );
        assert!(
            cursor1 > 0,
            "cursor must still advance even with zero matches"
        );

        let (second, _cursor2) = store.list_events("acme/bot", cursor1, 50).unwrap();
        assert!(
            second
                .iter()
                .any(|e| e.item_id.as_deref() == Some(relevant.id.as_str())),
            "a second poll from the advanced cursor must find the event the cap deferred"
        );
    }

    #[test]
    fn full_lifecycle_open_to_closed() {
        let store = open_test_store();
        store
            .register_worker("w1", &["iyulab".to_string()])
            .unwrap();
        let item = store
            .create_item("iyulab/docket", "fix bug", None, &[], None)
            .unwrap();
        assert_eq!(item.state, State::Open);

        let claimed = store.claim_item(&item.id, "w1").unwrap();
        assert_eq!(claimed.state, State::Claimed);
        assert_eq!(claimed.assignee.as_deref(), Some("w1"));

        let resolved = store.submit_item(&item.id, "w1", None).unwrap();
        assert_eq!(resolved.state, State::Resolved);

        let closed = store.approve_item(&item.id, "requester-1").unwrap();
        assert_eq!(closed.state, State::Closed);
        assert_eq!(closed.resolution, Some(Resolution::Done));
    }

    #[test]
    fn remove_item_closes_an_open_item_as_invalid() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        assert_eq!(item.state, State::Open);

        let closed = store.remove_item(&item.id, "admin").unwrap();
        assert_eq!(closed.state, State::Closed);
        assert_eq!(closed.resolution, Some(Resolution::Invalid));
    }

    #[test]
    fn merge_item_closes_a_claimed_item_as_duplicate() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();

        let closed = store
            .merge_item(&item.id, "original-item-id", "admin")
            .unwrap();
        assert_eq!(closed.state, State::Closed);
        assert_eq!(closed.resolution, Some(Resolution::Duplicate));
        // owner-agnostic — the claim it interrupted is preserved as history
        assert_eq!(closed.assignee.as_deref(), Some("w1"));
        assert!(
            closed
                .tags
                .iter()
                .any(|t| t == "duplicate-of:original-item-id")
        );
    }

    #[test]
    fn merge_item_rejects_blank_duplicate_of_id() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();

        let err = store.merge_item(&item.id, "   ", "admin").unwrap_err();
        assert!(matches!(err, StoreError::Validation(_)));
        // Rejected before the state-changing UPDATE runs — the item is
        // untouched, not left half-transitioned.
        assert_eq!(store.get_item(&item.id).unwrap().state, State::Open);
    }

    #[test]
    fn reject_resolved_item_returns_to_claimed_same_assignee() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store.submit_item(&item.id, "w1", None).unwrap();

        let rejected = store
            .reject_item(&item.id, "requester-1", "not done yet, missing tests")
            .unwrap();
        assert_eq!(rejected.state, State::Claimed);
        assert_eq!(rejected.assignee.as_deref(), Some("w1"));
        assert!(rejected.open);
        assert_eq!(rejected.turn, Item::turn_for(State::Claimed));

        let comments = store.list_comments(&item.id).unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].author, "requester-1");
        assert_eq!(comments[0].body, "not done yet, missing tests");
    }

    #[test]
    fn reject_non_resolved_item_conflicts() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        // still open, never claimed/submitted
        let err = store
            .reject_item(&item.id, "requester-1", "reason")
            .unwrap_err();
        assert!(matches!(err, StoreError::Conflict(_)));
    }

    #[test]
    fn reject_with_blank_reason_is_invalid() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store.submit_item(&item.id, "w1", None).unwrap();

        let err = store
            .reject_item(&item.id, "requester-1", "   ")
            .unwrap_err();
        assert!(matches!(err, StoreError::Validation(_)));
    }

    /// ADR-0019: `approve`/`reject` mirror `submit_item`'s `assignee` match
    /// on the requester side. `author` mismatching a set `requester` must
    /// fail, distinguishably from a plain wrong-state conflict.
    #[test]
    fn approve_rejects_when_author_does_not_match_requester() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], Some("requester-1"))
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store.submit_item(&item.id, "w1", None).unwrap();

        let err = store.approve_item(&item.id, "someone-else").unwrap_err();
        let StoreError::Conflict(msg) = &err else {
            panic!("expected Conflict, got {err:?}");
        };
        assert!(msg.contains("someone-else"));
        assert!(msg.contains("requester-1"));
        assert_eq!(store.get_item(&item.id).unwrap().state, State::Resolved);
    }

    #[test]
    fn approve_succeeds_when_author_matches_requester() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], Some("requester-1"))
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store.submit_item(&item.id, "w1", None).unwrap();

        let closed = store.approve_item(&item.id, "requester-1").unwrap();
        assert_eq!(closed.state, State::Closed);
    }

    /// No `requester` was ever named to hold this turn, so there is nothing
    /// for any `author` to violate — matches `submit_item`'s behavior when
    /// there is no comparable gap in its own model.
    #[test]
    fn approve_passes_through_when_requester_is_unset() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store.submit_item(&item.id, "w1", None).unwrap();

        let closed = store.approve_item(&item.id, "anyone-at-all").unwrap();
        assert_eq!(closed.state, State::Closed);
    }

    #[test]
    fn reject_rejects_when_author_does_not_match_requester() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], Some("requester-1"))
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store.submit_item(&item.id, "w1", None).unwrap();

        let err = store
            .reject_item(&item.id, "someone-else", "reason")
            .unwrap_err();
        let StoreError::Conflict(msg) = &err else {
            panic!("expected Conflict, got {err:?}");
        };
        assert!(msg.contains("someone-else"));
        assert!(msg.contains("requester-1"));
        assert_eq!(store.get_item(&item.id).unwrap().state, State::Resolved);
    }

    #[test]
    fn reject_succeeds_when_author_matches_requester() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], Some("requester-1"))
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store.submit_item(&item.id, "w1", None).unwrap();

        let rejected = store
            .reject_item(&item.id, "requester-1", "not done yet")
            .unwrap();
        assert_eq!(rejected.state, State::Claimed);
    }

    #[test]
    fn reject_passes_through_when_requester_is_unset() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store.submit_item(&item.id, "w1", None).unwrap();

        let rejected = store
            .reject_item(&item.id, "anyone-at-all", "not done yet")
            .unwrap();
        assert_eq!(rejected.state, State::Claimed);
    }

    #[test]
    fn reopen_closed_item_returns_to_claimed_and_clears_resolution() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store.submit_item(&item.id, "w1", None).unwrap();
        store.approve_item(&item.id, "requester-1").unwrap();

        let reopened = store
            .reopen_item(
                &item.id,
                "requester-1",
                "regression found, not actually fixed",
            )
            .unwrap();
        assert_eq!(reopened.state, State::Claimed);
        assert_eq!(reopened.resolution, None);
        assert_eq!(reopened.assignee.as_deref(), Some("w1"));
        assert!(reopened.open);

        let comments = store.list_comments(&item.id).unwrap();
        // one from approve_item's author record, one from reopen_item's reason
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[1].body, "regression found, not actually fixed");
    }

    /// An item closed straight from `open` was never claimed, so it has no
    /// assignee to send it back to — reopening it must land on `open`, not
    /// `claimed`. `claimed` with a `NULL` assignee is unrecoverable: nothing
    /// can claim it (needs `open`), submit it (needs a matching `assignee`),
    /// or reject it (needs `resolved`). See ADR-0012's 2026-08-20 update.
    #[test]
    fn reopen_never_claimed_item_returns_to_open_not_claimed() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        // Closed while still `open` — nobody ever claimed it.
        let closed = store.force_close_item(&item.id, "admin").unwrap();
        assert_eq!(closed.state, State::Closed);
        assert_eq!(closed.assignee, None);

        let reopened = store
            .reopen_item(&item.id, "requester-1", "closed prematurely")
            .unwrap();
        assert_eq!(reopened.state, State::Open);
        assert_eq!(reopened.assignee, None);
        assert_eq!(reopened.resolution, None);
        assert!(reopened.open);

        // And the state it landed on is actually re-enterable — the whole
        // point of the fix.
        let claimed = store.claim_item(&item.id, "w1").unwrap();
        assert_eq!(claimed.state, State::Claimed);
        assert_eq!(claimed.assignee.as_deref(), Some("w1"));
    }

    #[test]
    fn reopen_non_closed_item_conflicts() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        let err = store
            .reopen_item(&item.id, "requester-1", "reason")
            .unwrap_err();
        assert!(matches!(err, StoreError::Conflict(_)));
    }

    #[test]
    fn reopen_with_blank_reason_is_invalid() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store.submit_item(&item.id, "w1", None).unwrap();
        store.approve_item(&item.id, "requester-1").unwrap();

        let err = store.reopen_item(&item.id, "requester-1", "").unwrap_err();
        assert!(matches!(err, StoreError::Validation(_)));
    }

    #[test]
    fn force_close_item_closes_a_resolved_item_as_wontfix() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store.submit_item(&item.id, "w1", None).unwrap();

        let closed = store.force_close_item(&item.id, "admin").unwrap();
        assert_eq!(closed.state, State::Closed);
        assert_eq!(closed.resolution, Some(Resolution::Wontfix));
    }

    #[test]
    fn force_approve_item_closes_an_open_item_never_claimed_or_submitted() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        assert_eq!(item.state, State::Open);
        assert_eq!(item.assignee, None);

        let closed = store.force_approve_item(&item.id, "admin").unwrap();
        assert_eq!(closed.state, State::Closed);
        assert_eq!(closed.resolution, Some(Resolution::Done));
        // never claimed — force-approve doesn't require or touch assignee
        assert_eq!(closed.assignee, None);
    }

    #[test]
    fn block_item_closes_an_open_item_as_blocked_and_records_reason() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();

        let closed = store
            .block_item(&item.id, "w1", "no access to the primary standard")
            .unwrap();
        assert_eq!(closed.state, State::Closed);
        assert_eq!(closed.resolution, Some(Resolution::Blocked));
        assert_eq!(closed.turn, None);

        let comments = store.list_comments(&item.id).unwrap();
        assert_eq!(
            comments.last().unwrap().body,
            "no access to the primary standard"
        );
    }

    #[test]
    fn block_item_rejects_blank_reason() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();

        let err = store.block_item(&item.id, "w1", "  ").unwrap_err();
        assert!(matches!(err, StoreError::Validation(_)));
        assert_eq!(store.get_item(&item.id).unwrap().state, State::Open);
    }

    #[test]
    fn defer_item_closes_a_claimed_item_as_deferred_keeping_assignee() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();

        let closed = store
            .defer_item(&item.id, "w1", "cross-consumer demand not yet proven")
            .unwrap();
        assert_eq!(closed.state, State::Closed);
        assert_eq!(closed.resolution, Some(Resolution::Deferred));
        assert_eq!(closed.assignee.as_deref(), Some("w1"));
    }

    #[test]
    fn reopen_item_reverses_block_and_defer_the_same_as_admin_closes() {
        let store = open_test_store();
        let blocked = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store
            .block_item(&blocked.id, "w1", "external dependency")
            .unwrap();
        let reopened = store
            .reopen_item(&blocked.id, "w1", "dependency resolved")
            .unwrap();
        assert_eq!(reopened.state, State::Open);
        assert_eq!(reopened.resolution, None);

        let deferred = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&deferred.id, "w2").unwrap();
        store
            .defer_item(&deferred.id, "w2", "not a priority yet")
            .unwrap();
        let reopened = store
            .reopen_item(&deferred.id, "w2", "second consumer showed up")
            .unwrap();
        assert_eq!(reopened.state, State::Claimed);
        assert_eq!(reopened.resolution, None);
    }

    #[test]
    fn admin_close_ops_reject_an_already_closed_item() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.remove_item(&item.id, "admin").unwrap();

        assert!(matches!(
            store
                .merge_item(&item.id, "original-item-id", "admin")
                .unwrap_err(),
            StoreError::Conflict(_)
        ));
        assert!(matches!(
            store.force_close_item(&item.id, "admin").unwrap_err(),
            StoreError::Conflict(_)
        ));
        assert!(matches!(
            store.force_approve_item(&item.id, "admin").unwrap_err(),
            StoreError::Conflict(_)
        ));
        assert!(matches!(
            store.remove_item(&item.id, "admin").unwrap_err(),
            StoreError::Conflict(_)
        ));
    }

    #[test]
    fn admin_close_ops_report_not_found_for_a_missing_item() {
        let store = open_test_store();
        assert!(matches!(
            store.remove_item("nope", "admin").unwrap_err(),
            StoreError::NotFound
        ));
        assert!(matches!(
            store
                .merge_item("nope", "original-item-id", "admin")
                .unwrap_err(),
            StoreError::NotFound
        ));
        assert!(matches!(
            store.force_close_item("nope", "admin").unwrap_err(),
            StoreError::NotFound
        ));
        assert!(matches!(
            store.force_approve_item("nope", "admin").unwrap_err(),
            StoreError::NotFound
        ));
    }

    #[test]
    fn approve_remove_merge_force_close_record_author_as_comment() {
        let store = open_test_store();

        let a = store
            .create_item("iyulab/docket", "a", None, &[], None)
            .unwrap();
        store.claim_item(&a.id, "w1").unwrap();
        store.submit_item(&a.id, "w1", None).unwrap();
        store.approve_item(&a.id, "requester-1").unwrap();
        assert_eq!(store.list_comments(&a.id).unwrap()[0].author, "requester-1");

        let b = store
            .create_item("iyulab/docket", "b", None, &[], None)
            .unwrap();
        store.remove_item(&b.id, "admin-1").unwrap();
        assert_eq!(store.list_comments(&b.id).unwrap()[0].author, "admin-1");
    }

    #[test]
    fn claim_rejects_already_claimed() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        let err = store.claim_item(&item.id, "w2").unwrap_err();
        assert!(matches!(err, StoreError::Conflict(_)));
    }

    #[test]
    fn submit_rejects_non_owner() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        let err = store.submit_item(&item.id, "w2", None).unwrap_err();
        assert!(matches!(err, StoreError::Conflict(_)));
    }

    /// The M1 completion criterion: if two workers race to claim the same
    /// item, exactly one succeeds.
    #[test]
    fn concurrent_claims_exactly_one_winner() {
        let store = Arc::new(open_test_store());
        let item = store
            .create_item("iyulab/docket", "race", None, &[], None)
            .unwrap();

        let handles: Vec<_> = (0..8)
            .map(|i| {
                let store = Arc::clone(&store);
                let item_id = item.id.clone();
                std::thread::spawn(move || store.claim_item(&item_id, &format!("w{i}")).is_ok())
            })
            .collect();

        let wins = handles
            .into_iter()
            .map(|h| h.join().expect("claim thread panicked"))
            .filter(|ok| *ok)
            .count();

        assert_eq!(wins, 1);
        assert_eq!(store.get_item(&item.id).unwrap().state, State::Claimed);
    }

    fn temp_db_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "docket-core-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fts5_index_stays_in_sync_with_items_via_triggers() {
        let dir = temp_db_dir("fts5-test");
        let db_path = dir.join("fts5.db");

        // Store::open runs the schema/trigger migration, then is dropped —
        // this task only needs the migration to have run once.
        drop(Store::open(db_path.to_str().unwrap()).unwrap());

        // A second raw connection to the same file exercises the triggers
        // exactly as any writer would, without needing any `Store` method
        // this task doesn't own (`create_item`'s tags param and
        // `search_items` are added in Task 2).
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO items (id, topic, title, body, state, resolution, requester, assignee, created_at, updated_at)
             VALUES ('t1', 'iyulab/node-packages', 'form Enter bypasses preventDefault',
                     'trusted keydown events navigate anyway', 'open', NULL, NULL, NULL, 0, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO items (id, topic, title, body, state, resolution, requester, assignee, created_at, updated_at)
             VALUES ('t2', 'iyulab/node-packages', 'unrelated item', NULL, 'open', NULL, NULL, NULL, 0, 0)",
            [],
        )
        .unwrap();

        let matched: Vec<i64> = conn
            .prepare("SELECT rowid FROM items_fts WHERE items_fts MATCH 'preventDefault'")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(matched.len(), 1);

        // The `AFTER DELETE` trigger must remove the corresponding
        // items_fts row too, not leave a stale entry behind.
        conn.execute("DELETE FROM items WHERE id = 't1'", [])
            .unwrap();
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM items_fts WHERE items_fts MATCH 'preventDefault'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);

        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A row written before `items_fts` existed is not covered by the AFTER
    /// INSERT trigger, so `open` has to index it retroactively. Both halves
    /// matter: an un-indexed row is invisible to search *and* unwritable,
    /// because the AFTER UPDATE trigger's 'delete' command against a missing
    /// index entry fails and rolls the whole write back.
    #[test]
    fn open_indexes_rows_written_before_the_fts_migration() {
        let dir = temp_db_dir("legacy-migration-test");
        let db_path = dir.join("legacy.db");

        // The schema exactly as it stood before item_tags/item_comments/
        // items_fts were introduced.
        let legacy = Connection::open(&db_path).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE workers (
                    id TEXT PRIMARY KEY,
                    topics TEXT NOT NULL,
                    online INTEGER NOT NULL,
                    registered_at INTEGER NOT NULL
                );
                CREATE TABLE items (
                    id TEXT PRIMARY KEY,
                    topic TEXT NOT NULL,
                    title TEXT NOT NULL,
                    body TEXT,
                    state TEXT NOT NULL,
                    resolution TEXT,
                    owner TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );",
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO items (id, topic, title, body, state, resolution, owner, created_at, updated_at)
                 VALUES ('legacy-1', 'iyulab/docket', 'hydration mismatch on first paint',
                         NULL, 'open', NULL, NULL, 0, 0)",
                [],
            )
            .unwrap();
        drop(legacy);

        let store = Store::open(db_path.to_str().unwrap()).unwrap();

        let found = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("hydration"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "legacy-1");

        let claimed = store.claim_item("legacy-1", "w1").unwrap();
        assert_eq!(claimed.state, State::Claimed);
        // The pre-ADR-0010 `owner` column migrated to `assignee` and got
        // written by claim_item exactly as a fresh-schema row would.
        assert_eq!(claimed.assignee.as_deref(), Some("w1"));
        assert_eq!(claimed.requester, None);

        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Dedicated migration test (distinct from the FTS-migration test above,
    /// which only needs a fresh `owner`-free schema): a database that still
    /// has the pre-ADR-0010 `owner` column gets it renamed to `assignee` and
    /// gains a new `requester` column, without losing existing data.
    #[test]
    fn open_migrates_owner_column_to_requester_and_assignee() {
        let dir = temp_db_dir("owner-migration-test");
        let db_path = dir.join("pre-adr-0010.db");

        let legacy = Connection::open(&db_path).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE items (
                    id TEXT PRIMARY KEY,
                    topic TEXT NOT NULL,
                    title TEXT NOT NULL,
                    body TEXT,
                    state TEXT NOT NULL,
                    resolution TEXT,
                    owner TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );",
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO items (id, topic, title, body, state, resolution, owner, created_at, updated_at)
                 VALUES ('pre-1', 'iyulab/docket', 'pre-migration item', NULL, 'claimed', NULL, 'w1', 0, 0)",
                [],
            )
            .unwrap();
        drop(legacy);

        let store = Store::open(db_path.to_str().unwrap()).unwrap();
        let item = store.get_item("pre-1").unwrap();
        assert_eq!(item.assignee.as_deref(), Some("w1"));
        assert_eq!(item.requester, None);

        // Idempotent: opening an already-migrated database again must not
        // error (there is no `owner` column left to rename a second time).
        drop(store);
        Store::open(db_path.to_str().unwrap()).unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A database predating ADR-0016 has no `seq` column at all. `open`
    /// backfills one in creation order — not insertion order into this test,
    /// which deliberately inserts out of `created_at` order to prove the
    /// backfill sorts by `created_at`, not by whatever rowid SQLite happened
    /// to assign.
    #[test]
    fn open_backfills_seq_in_creation_order_on_a_legacy_database() {
        let dir = temp_db_dir("seq-migration-test");
        let db_path = dir.join("pre-adr-0016.db");

        let legacy = Connection::open(&db_path).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE items (
                    id TEXT PRIMARY KEY,
                    topic TEXT NOT NULL,
                    title TEXT NOT NULL,
                    body TEXT,
                    state TEXT NOT NULL,
                    resolution TEXT,
                    requester TEXT,
                    assignee TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    archived_at INTEGER
                );",
            )
            .unwrap();
        // Inserted newest-first; `created_at` order is oldest-first.
        legacy
            .execute(
                "INSERT INTO items (id, topic, title, body, state, resolution, requester, assignee, created_at, updated_at)
                 VALUES ('newest', 'iyulab/docket', 'newest', NULL, 'open', NULL, NULL, NULL, 200, 200)",
                [],
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO items (id, topic, title, body, state, resolution, requester, assignee, created_at, updated_at)
                 VALUES ('oldest', 'iyulab/docket', 'oldest', NULL, 'open', NULL, NULL, NULL, 100, 100)",
                [],
            )
            .unwrap();
        drop(legacy);

        let store = Store::open(db_path.to_str().unwrap()).unwrap();
        assert_eq!(store.get_item("oldest").unwrap().seq, 1);
        assert_eq!(store.get_item("newest").unwrap().seq, 2);

        // The counter continues from the backfilled high-water mark, not
        // from 1 — a fresh item must not collide with a backfilled seq.
        let fresh = store
            .create_item("iyulab/docket", "fresh", None, &[], None)
            .unwrap();
        assert_eq!(fresh.seq, 3);

        // Idempotent: re-opening must not re-run the backfill (there is no
        // longer a missing `seq` column to trigger it) or renumber anything.
        drop(store);
        let store = Store::open(db_path.to_str().unwrap()).unwrap();
        assert_eq!(store.get_item("oldest").unwrap().seq, 1);

        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fresh_database_has_archived_at_column() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        assert_eq!(item.archived_at, None);
    }

    #[test]
    fn migrate_add_archived_at_is_idempotent_on_a_fresh_database() {
        // Calling the migration a second time against an already-migrated
        // (or freshly created) database must not error.
        let conn = Connection::open(":memory:").unwrap();
        conn.execute_batch("CREATE TABLE items (id TEXT PRIMARY KEY, archived_at INTEGER);")
            .unwrap();
        migrate_add_archived_at(&conn).unwrap();
        migrate_add_archived_at(&conn).unwrap();
    }

    #[test]
    fn create_item_rejects_blank_topic_or_title() {
        let store = open_test_store();
        assert!(matches!(
            store.create_item("", "t", None, &[], None),
            Err(StoreError::Validation(_))
        ));
        assert!(matches!(
            store.create_item("   ", "t", None, &[], None),
            Err(StoreError::Validation(_))
        ));
        assert!(matches!(
            store.create_item("iyulab/docket", "", None, &[], None),
            Err(StoreError::Validation(_))
        ));
        assert!(matches!(
            store.create_item("iyulab/docket", "  ", None, &[], None),
            Err(StoreError::Validation(_))
        ));
    }

    #[test]
    fn create_item_trims_topic_title_and_requester() {
        let store = open_test_store();
        let item = store
            .create_item(
                "  iyulab/docket  ",
                "  t  ",
                None,
                &[],
                Some("  reporter-1  "),
            )
            .unwrap();
        assert_eq!(item.topic, "iyulab/docket");
        assert_eq!(item.title, "t");
        assert_eq!(item.requester.as_deref(), Some("reporter-1"));
    }

    /// `seq` is assigned from a single global counter (ADR-0016), so items
    /// created in sequence get consecutive numbers regardless of topic.
    #[test]
    fn create_item_assigns_sequential_seq_starting_at_one() {
        let store = open_test_store();
        let a = store
            .create_item("iyulab/docket", "a", None, &[], None)
            .unwrap();
        let b = store
            .create_item("iyulab/other-topic", "b", None, &[], None)
            .unwrap();
        let c = store
            .create_item("iyulab/docket", "c", None, &[], None)
            .unwrap();
        assert_eq!((a.seq, b.seq, c.seq), (1, 2, 3));
    }

    #[test]
    fn get_item_resolves_by_seq_with_and_without_hash_prefix() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        assert_eq!(store.get_item(&item.seq.to_string()).unwrap().id, item.id);
        assert_eq!(
            store.get_item(&format!("#{}", item.seq)).unwrap().id,
            item.id
        );
        // The canonical UUID still works unchanged.
        assert_eq!(store.get_item(&item.id).unwrap().id, item.id);
    }

    #[test]
    fn get_item_by_unknown_seq_is_not_found() {
        let store = open_test_store();
        assert!(matches!(store.get_item("999"), Err(StoreError::NotFound)));
        assert!(matches!(store.get_item("#999"), Err(StoreError::NotFound)));
    }

    /// Every id-accepting operation, not just `get_item`, resolves a `seq`
    /// alias — spot-checked here on a state transition and a child-table
    /// write, the two shapes `resolve_item_id` is threaded into.
    #[test]
    fn claim_item_and_add_comment_accept_a_seq_alias() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        let alias = format!("#{}", item.seq);
        let claimed = store.claim_item(&alias, "w1").unwrap();
        assert_eq!(claimed.id, item.id);
        assert_eq!(claimed.state, State::Claimed);
        let comment = store.add_comment(&alias, "w1", "note").unwrap();
        assert_eq!(comment.item_id, item.id);
    }

    /// `seq` is never reused, even after the item it named is hard-deleted —
    /// a deleted item's number stays a permanent gap, matching how GitHub
    /// issue numbers behave. Guards against a rowid-reuse-style regression:
    /// `seq_counter` only ever advances, it isn't derived from `MAX(seq)` at
    /// allocation time.
    #[test]
    fn seq_is_never_reused_after_delete() {
        let store = open_test_store();
        let first = store
            .create_item("iyulab/docket", "first", None, &[], None)
            .unwrap();
        store.delete_item(&first.id).unwrap();
        let second = store
            .create_item("iyulab/docket", "second", None, &[], None)
            .unwrap();
        assert_eq!(first.seq, 1);
        assert_eq!(second.seq, 2);
    }

    /// `submit_item`'s `reason` is what distinguishes "done" from "I need a
    /// decision from you" — both are the same transition, because both are the
    /// same fact about whose turn it is (ADR-0010's 2026-09-08 update). Without
    /// a reason nothing is recorded, so an ordinary completed submission stays
    /// as quiet as it was before.
    /// ADR-0021: an identity that drifted in case is still the same identity,
    /// so the two-party handshake must not hard-fail on it. This is the exact
    /// shape observed in production — 21 items under `iyulab/Filer`, 2 under
    /// `iyulab/filer` — where the only way to approve was to pass the wrong
    /// spelling back.
    #[test]
    fn approve_and_reject_match_a_requester_that_drifted_in_case() {
        let store = open_test_store();
        for (spelling, author) in [
            ("iyulab/Filer", "iyulab/filer"),
            ("iyulab/filer", "iyulab/Filer"),
        ] {
            let item = store
                .create_item("iyulab/docket", "t", None, &[], Some(spelling))
                .unwrap();
            store.claim_item(&item.id, "acme/worker").unwrap();
            store.submit_item(&item.id, "acme/worker", None).unwrap();
            let rejected = store
                .reject_item(&item.id, author, "one more pass")
                .unwrap();
            assert_eq!(rejected.state, State::Claimed);

            store.submit_item(&item.id, "acme/worker", None).unwrap();
            let approved = store.approve_item(&item.id, author).unwrap();
            assert_eq!(approved.state, State::Closed);
            // Storage is untouched by the comparison — the stored spelling
            // stays what was written.
            assert_eq!(approved.requester.as_deref(), Some(spelling));
        }
    }

    /// The assignee half of the same case-fold handshake as the requester
    /// test above — a second, independent identity-drift case. See
    /// [ADR-0021](../../../docs/decisions/ADR-0021-case-insensitive-identity.md).
    #[test]
    fn submit_matches_an_assignee_that_drifted_in_case() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "other-org/Handler").unwrap();
        let submitted = store
            .submit_item(&item.id, "other-org/handler", None)
            .unwrap();
        assert_eq!(submitted.state, State::Resolved);
        assert_eq!(submitted.assignee.as_deref(), Some("other-org/Handler"));
    }

    /// ADR-0019, as amended by ADR-0022: the requester check is equality of
    /// identity, not of spelling, so a declared alias of the requester may
    /// approve on its behalf.
    #[test]
    fn approve_accepts_a_declared_variant_of_the_requester() {
        let store = open_test_store();
        store.put_alias("widget", "acme/widget").unwrap();
        let item = store
            .create_item("acme/gadget", "t", None, &[], Some("widget"))
            .unwrap();
        store.claim_item(&item.id, "acme/gadget").unwrap();
        store.submit_item(&item.id, "acme/gadget", None).unwrap();
        let approved = store.approve_item(&item.id, "acme/widget").unwrap();
        assert_eq!(approved.state, State::Closed);
    }

    /// The authority change must be opt-in. Without a declaration these are two
    /// identities and the requester check still refuses -- otherwise every
    /// similarly-named repo would silently gain approval rights.
    #[test]
    fn approve_still_refuses_an_undeclared_identity() {
        let store = open_test_store();
        let item = store
            .create_item("acme/gadget", "t", None, &[], Some("widget"))
            .unwrap();
        store.claim_item(&item.id, "acme/gadget").unwrap();
        store.submit_item(&item.id, "acme/gadget", None).unwrap();
        assert!(matches!(
            store.approve_item(&item.id, "acme/widget"),
            Err(StoreError::Conflict(_))
        ));
    }

    #[test]
    fn reject_accepts_a_declared_variant_of_the_requester() {
        let store = open_test_store();
        store.put_alias("widget", "acme/widget").unwrap();
        let item = store
            .create_item("acme/gadget", "t", None, &[], Some("acme/widget"))
            .unwrap();
        store.claim_item(&item.id, "acme/gadget").unwrap();
        store.submit_item(&item.id, "acme/gadget", None).unwrap();
        let rejected = store
            .reject_item(&item.id, "widget", "needs the empty case")
            .unwrap();
        assert_eq!(rejected.state, State::Claimed);
    }

    #[test]
    fn submit_accepts_a_declared_variant_of_the_assignee() {
        let store = open_test_store();
        store.put_alias("gadget", "acme/gadget").unwrap();
        let item = store
            .create_item("acme/gadget", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "acme/gadget").unwrap();
        let submitted = store.submit_item(&item.id, "gadget", None).unwrap();
        assert_eq!(submitted.state, State::Resolved);
    }

    /// The assignee side of the same opt-in guarantee as
    /// `approve_still_refuses_an_undeclared_identity`: without a declared
    /// alias, `gadget` and `acme/gadget` are two identities and the assignee
    /// check still refuses.
    #[test]
    fn submit_still_refuses_an_undeclared_identity() {
        let store = open_test_store();
        let item = store
            .create_item("acme/gadget", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "acme/gadget").unwrap();
        assert!(matches!(
            store.submit_item(&item.id, "gadget", None),
            Err(StoreError::Conflict(_))
        ));
    }

    /// `register_worker` is an every-session upsert, so a drifted id must land
    /// on the existing row rather than fail or fork it. The returned `id` is the
    /// canonical spelling — that response is how a caller learns its own id
    /// drifted. See ADR-0021's rejected 409 option.
    #[test]
    fn registering_a_case_variant_id_updates_the_existing_worker() {
        let store = open_test_store();
        store
            .register_worker("iyulab/Filer", &["iyulab/a".to_string()])
            .unwrap();

        let again = store
            .register_worker("iyulab/filer", &["iyulab/b".to_string()])
            .unwrap();
        assert_eq!(again.id, "iyulab/Filer", "canonical spelling is returned");
        assert_eq!(again.topics, vec!["iyulab/b".to_string()]);

        // One worker, not two — and reachable under either spelling.
        for spelling in ["iyulab/Filer", "iyulab/filer"] {
            let found = store.get_worker(spelling).unwrap();
            assert_eq!(found.id, "iyulab/Filer");
            assert_eq!(found.topics, vec!["iyulab/b".to_string()]);
        }
    }

    /// A declared alias is the same identity for worker lookups too, not just
    /// topic filters (ADR-0022) — registering under a variant id must land on
    /// the same row as the canonical spelling, and `get_worker` must resolve
    /// a variant to it.
    #[test]
    fn register_and_get_worker_land_on_the_canonical_row_for_a_variant_id() {
        let store = open_test_store();
        store.put_alias("widget", "acme/widget").unwrap();
        let first = store
            .register_worker("acme/widget", &["acme/widget".to_string()])
            .unwrap();
        let second = store
            .register_worker("widget", &["acme/widget".to_string()])
            .unwrap();
        assert_eq!(
            second.id, first.id,
            "a variant id is that worker, not a second one"
        );
        assert_eq!(store.get_worker("WIDGET").unwrap().id, "acme/widget");
    }

    /// The order the test above doesn't exercise: registering *before* an
    /// alias exists stores the row under the plain spelling used at the
    /// time, since folding happens at comparison time, not on write
    /// (ADR-0022) — declaring the alias afterward never rewrites that row.
    /// A lookup under either spelling must still reach it, which requires
    /// `get_worker` (and `register_worker`'s own existing-row search) to
    /// match the whole identity group instead of one resolved spelling.
    #[test]
    fn a_worker_registered_before_its_alias_is_declared_is_still_reachable_under_both_spellings() {
        let store = open_test_store();
        let registered = store
            .register_worker("widget", &["acme/widget".to_string()])
            .unwrap();
        assert_eq!(registered.id, "widget", "stored under the spelling used");

        store.put_alias("widget", "acme/widget").unwrap();

        for spelling in ["widget", "acme/widget", "WIDGET"] {
            let found = store.get_worker(spelling).unwrap();
            assert_eq!(
                found.id, "widget",
                "found via {spelling}, still under the row's original spelling"
            );
        }
    }

    /// Same as above with the alias/canonical roles reversed — the
    /// declared canonical (`widget`) is the *shorter* name here, while the
    /// row was registered under what later becomes the declared alias
    /// (`acme/widget`). The direction of the declaration must not matter:
    /// both spellings resolve to the same `AliasMap::group_of`.
    #[test]
    fn a_worker_registered_under_what_later_becomes_the_alias_spelling_is_still_reachable() {
        let store = open_test_store();
        let registered = store
            .register_worker("acme/widget", &["acme/widget".to_string()])
            .unwrap();
        assert_eq!(registered.id, "acme/widget");

        // "widget" is declared the canonical here — the reverse of the
        // previous test's roles.
        store.put_alias("acme/widget", "widget").unwrap();

        for spelling in ["acme/widget", "widget", "WIDGET"] {
            let found = store.get_worker(spelling).unwrap();
            assert_eq!(found.id, "acme/widget");
        }
    }

    /// `register_worker` under a second spelling of an already-registered
    /// identity is the every-session upsert this method exists for
    /// (ADR-0021/ADR-0022 together) — it must update the existing row, not
    /// fork a second one, and the response must carry the row's actual
    /// stored spelling so a drifted caller learns it.
    #[test]
    fn registering_under_a_second_spelling_of_an_existing_identity_updates_the_row() {
        let store = open_test_store();
        let first = store
            .register_worker("widget", &["acme/a".to_string()])
            .unwrap();
        store.put_alias("widget", "acme/widget").unwrap();

        let second = store
            .register_worker("acme/widget", &["acme/b".to_string()])
            .unwrap();
        assert_eq!(
            second.id, first.id,
            "lands on the same row's stored spelling, not a new one"
        );
        assert_eq!(second.topics, vec!["acme/b".to_string()]);

        // One row, not two: both spellings see the second registration's
        // topics — a forked second row would leave "widget" showing the
        // first registration's now-stale topics.
        for spelling in ["widget", "acme/widget"] {
            assert_eq!(
                store.get_worker(spelling).unwrap().topics,
                vec!["acme/b".to_string()]
            );
        }
    }

    #[test]
    fn submit_item_records_a_reason_only_when_one_is_given() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], Some("acme/filer"))
            .unwrap();
        store.claim_item(&item.id, "acme/worker").unwrap();

        store.submit_item(&item.id, "acme/worker", None).unwrap();
        assert!(store.list_comments(&item.id).unwrap().is_empty());

        store
            .reject_item(&item.id, "acme/filer", "not yet")
            .unwrap();
        store
            .submit_item(
                &item.id,
                "acme/worker",
                Some("  which of the two schemas should this follow?  "),
            )
            .unwrap();

        let comments = store.list_comments(&item.id).unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[1].author, "acme/worker");
        assert_eq!(
            comments[1].body,
            "which of the two schemas should this follow?"
        );

        // Whitespace-only counts as absent, same as every other optional
        // string in this crate.
        store
            .reject_item(&item.id, "acme/filer", "the first one")
            .unwrap();
        store
            .submit_item(&item.id, "acme/worker", Some("   "))
            .unwrap();
        assert_eq!(store.list_comments(&item.id).unwrap().len(), 3);
    }

    #[test]
    fn set_item_requester_updates_requester_and_bumps_updated_at() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        assert_eq!(item.requester, None);
        let created_updated_at = item.updated_at;

        std::thread::sleep(std::time::Duration::from_millis(2));
        let updated = store
            .set_item_requester(&item.id, "admin", "  backfilled-reporter  ")
            .unwrap();
        assert_eq!(updated.requester.as_deref(), Some("backfilled-reporter"));
        assert!(updated.updated_at > created_updated_at);
    }

    /// Repairing an identity that is already set is the *other* half of what
    /// this operation is for, and the half ADR-0019 leans on: a drifted
    /// `requester` hard-fails a legitimate approve, and the only correct answer
    /// is to fix the item — not to approve under the wrong spelling. Pinned
    /// here because the tool description said "doesn't have one yet" long after
    /// the behavior and ADR-0019 both said otherwise, and a reader believed the
    /// description.
    #[test]
    fn set_item_requester_repairs_an_identity_that_is_already_set() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], Some("acme/widget"))
            .unwrap();

        let updated = store
            .set_item_requester(&item.id, "acme/widget", "acme/Widget")
            .unwrap();
        assert_eq!(updated.requester.as_deref(), Some("acme/Widget"));
    }

    /// The correction is the one edit that can silently move an item between
    /// two parties, so it leaves a record naming both values — the same way
    /// every other why-bearing operation records its reason.
    #[test]
    fn set_item_requester_records_the_change_as_a_comment_and_no_ops_when_unchanged() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();

        store
            .set_item_requester(&item.id, "acme/fixer", "acme/widget")
            .unwrap();
        let comments = store.list_comments(&item.id).unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].author, "acme/fixer");
        assert_eq!(comments[0].body, "requester: (unset) -> acme/widget");

        store
            .set_item_requester(&item.id, "acme/fixer", "acme/Widget")
            .unwrap();
        let comments = store.list_comments(&item.id).unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[1].body, "requester: acme/widget -> acme/Widget");

        // Re-running the same correction adds nothing — a repeated call must
        // not fill the thread with noise.
        store
            .set_item_requester(&item.id, "acme/fixer", "acme/Widget")
            .unwrap();
        assert_eq!(store.list_comments(&item.id).unwrap().len(), 2);
    }

    #[test]
    fn set_item_requester_works_on_a_closed_item() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.remove_item(&item.id, "admin").unwrap();

        let updated = store
            .set_item_requester(&item.id, "admin", "reporter-1")
            .unwrap();
        assert_eq!(updated.state, State::Closed);
        assert_eq!(updated.requester.as_deref(), Some("reporter-1"));
    }

    #[test]
    fn set_item_requester_rejects_blank_and_missing_item() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        assert!(matches!(
            store.set_item_requester(&item.id, "admin", "   "),
            Err(StoreError::Validation(_))
        ));
        assert!(matches!(
            store.set_item_requester("nonexistent-id", "admin", "reporter-1"),
            Err(StoreError::NotFound)
        ));
    }

    #[test]
    fn set_item_assignee_backfills_an_unclaimed_item_and_bumps_updated_at() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        assert_eq!(item.assignee, None);
        let created_updated_at = item.updated_at;

        std::thread::sleep(std::time::Duration::from_millis(2));
        let updated = store
            .set_item_assignee(&item.id, "admin", "  acme/worker  ")
            .unwrap();
        assert_eq!(updated.assignee.as_deref(), Some("acme/worker"));
        assert!(updated.updated_at > created_updated_at);
    }

    /// The assignee half of the same handshake `set_item_requester` covers
    /// for `requester`: a workspace that claimed under a spelling that later
    /// drifted (or vanished) leaves nothing else able to move `assignee`
    /// off of it.
    #[test]
    fn set_item_assignee_reassigns_an_item_already_claimed() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "acme/widget").unwrap();

        let updated = store
            .set_item_assignee(&item.id, "acme/widget", "acme/Widget")
            .unwrap();
        assert_eq!(updated.assignee.as_deref(), Some("acme/Widget"));
    }

    #[test]
    fn set_item_assignee_records_the_change_as_a_comment_and_no_ops_when_unchanged() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();

        store
            .set_item_assignee(&item.id, "acme/fixer", "acme/widget")
            .unwrap();
        let comments = store.list_comments(&item.id).unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].author, "acme/fixer");
        assert_eq!(comments[0].body, "assignee: (unset) -> acme/widget");

        store
            .set_item_assignee(&item.id, "acme/fixer", "acme/Widget")
            .unwrap();
        let comments = store.list_comments(&item.id).unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[1].body, "assignee: acme/widget -> acme/Widget");

        // Re-running the same correction adds nothing — a repeated call must
        // not fill the thread with noise.
        store
            .set_item_assignee(&item.id, "acme/fixer", "acme/Widget")
            .unwrap();
        assert_eq!(store.list_comments(&item.id).unwrap().len(), 2);
    }

    #[test]
    fn set_item_assignee_works_on_a_closed_item_and_keeps_it_closed() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        store
            .defer_item(&item.id, "w1", "cross-consumer demand not yet proven")
            .unwrap();

        let updated = store
            .set_item_assignee(&item.id, "admin", "w1-renamed")
            .unwrap();
        assert_eq!(updated.state, State::Closed);
        assert_eq!(updated.assignee.as_deref(), Some("w1-renamed"));
    }

    #[test]
    fn set_item_assignee_rejects_blank_and_missing_item() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        assert!(matches!(
            store.set_item_assignee(&item.id, "admin", "   "),
            Err(StoreError::Validation(_))
        ));
        assert!(matches!(
            store.set_item_assignee("nonexistent-id", "admin", "acme/worker"),
            Err(StoreError::NotFound)
        ));
    }

    #[test]
    fn set_item_topic_moves_the_item_and_records_both_values() {
        let store = open_test_store();
        let item = store
            .create_item("other-org/widget", "mistargeted", None, &[], None)
            .unwrap();
        let moved = store
            .set_item_topic(&item.id, "console", "acme/widget")
            .unwrap();
        assert_eq!(moved.topic, "acme/widget");
        let comments = store.list_comments(&item.id).unwrap();
        let last = comments.last().unwrap();
        assert!(
            last.body.contains("other-org/widget"),
            "the old value stays in the thread"
        );
        assert!(last.body.contains("acme/widget"));
    }

    #[test]
    fn set_item_topic_is_idempotent_and_rejects_blank() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t", None, &[], None)
            .unwrap();
        let before = store.list_comments(&item.id).unwrap().len();
        store
            .set_item_topic(&item.id, "console", "acme/widget")
            .unwrap();
        assert_eq!(
            store.list_comments(&item.id).unwrap().len(),
            before,
            "setting the value it already has records nothing"
        );
        assert!(matches!(
            store.set_item_topic(&item.id, "console", "  "),
            Err(StoreError::Validation(_))
        ));
    }

    #[test]
    fn archive_item_sets_archived_at_regardless_of_state() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        assert_eq!(item.archived_at, None);

        let archived = store.archive_item(&item.id).unwrap();
        assert!(archived.archived_at.is_some());
        // archiving does not touch workflow state
        assert_eq!(archived.state, State::Open);
    }

    #[test]
    fn archive_item_is_idempotent() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        let first = store.archive_item(&item.id).unwrap();
        let second = store.archive_item(&item.id).unwrap();
        assert_eq!(first.archived_at, second.archived_at);
    }

    #[test]
    fn archive_nonexistent_item_is_not_found() {
        let store = open_test_store();
        let err = store.archive_item("does-not-exist").unwrap_err();
        assert!(matches!(err, StoreError::NotFound));
    }

    #[test]
    fn redact_item_clears_body_only_by_default() {
        let store = open_test_store();
        let item = store
            .create_item(
                "iyulab/docket",
                "keep this title",
                Some("leaked body"),
                &[],
                None,
            )
            .unwrap();

        let redacted = store.redact_item(&item.id, "admin", false).unwrap();
        assert_eq!(redacted.title, "keep this title");
        assert_eq!(redacted.body, None);
    }

    #[test]
    fn redact_item_also_clears_title_when_requested() {
        let store = open_test_store();
        let item = store
            .create_item(
                "iyulab/docket",
                "leaked in the title itself",
                Some("leaked body"),
                &[],
                None,
            )
            .unwrap();

        let redacted = store.redact_item(&item.id, "admin", true).unwrap();
        assert_eq!(redacted.title, "[redacted]");
        assert_eq!(redacted.body, None);
    }

    /// The one edit that must never write down what it erased — the whole
    /// point of the operation is that the leaked value stops being
    /// recoverable from this database, audit trail included.
    #[test]
    fn redact_item_records_which_fields_were_touched_never_the_value() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", Some("super-secret-value"), &[], None)
            .unwrap();

        store.redact_item(&item.id, "admin", false).unwrap();
        let comments = store.list_comments(&item.id).unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].body, "redacted: body");
        assert!(!comments[0].body.contains("super-secret-value"));
    }

    #[test]
    fn redact_item_is_idempotent() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", Some("leaked"), &[], None)
            .unwrap();

        store.redact_item(&item.id, "admin", false).unwrap();
        assert_eq!(store.list_comments(&item.id).unwrap().len(), 1);

        // Nothing left to redact — no second lifecycle comment.
        store.redact_item(&item.id, "admin", false).unwrap();
        assert_eq!(store.list_comments(&item.id).unwrap().len(), 1);
    }

    #[test]
    fn redact_item_works_on_a_closed_item() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", Some("leaked"), &[], None)
            .unwrap();
        store.remove_item(&item.id, "admin").unwrap();

        let redacted = store.redact_item(&item.id, "admin", false).unwrap();
        assert_eq!(redacted.state, State::Closed);
        assert_eq!(redacted.body, None);
    }

    #[test]
    fn redact_nonexistent_item_is_not_found() {
        let store = open_test_store();
        let err = store
            .redact_item("does-not-exist", "admin", false)
            .unwrap_err();
        assert!(matches!(err, StoreError::NotFound));
    }

    #[test]
    fn redact_comment_overwrites_body_and_updates_the_shadow_index() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        let comment = store
            .add_comment(&item.id, "acme/alice", "unique-leaked-comment-text")
            .unwrap();

        let found_before = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("unique-leaked-comment-text"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(found_before.len(), 1);

        let redacted = store
            .redact_comment(&item.id, &comment.id, "admin")
            .unwrap();
        assert_eq!(redacted.body, "[redacted]");

        // The shadow index (comments_fts) must follow the UPDATE, not just
        // the row itself — this is exactly the comments_fts_au gap this
        // operation depends on being closed.
        let found_after = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("unique-leaked-comment-text"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert!(found_after.is_empty());

        let comments = store.list_comments(&item.id).unwrap();
        assert!(
            comments
                .iter()
                .any(|c| c.body == format!("redacted comment {}", comment.id)),
            "the audit trail must name the comment, never its content"
        );
    }

    #[test]
    fn redact_comment_is_idempotent() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        let comment = store.add_comment(&item.id, "acme/alice", "leaked").unwrap();

        store
            .redact_comment(&item.id, &comment.id, "admin")
            .unwrap();
        let after_first = store.list_comments(&item.id).unwrap().len();

        store
            .redact_comment(&item.id, &comment.id, "admin")
            .unwrap();
        assert_eq!(store.list_comments(&item.id).unwrap().len(), after_first);
    }

    #[test]
    fn redact_comment_rejects_a_mismatched_item_or_comment_id() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        let other_item = store
            .create_item("iyulab/docket", "t2", None, &[], None)
            .unwrap();
        let comment = store.add_comment(&item.id, "acme/alice", "leaked").unwrap();

        assert!(matches!(
            store.redact_comment(&other_item.id, &comment.id, "admin"),
            Err(StoreError::NotFound)
        ));
        assert!(matches!(
            store.redact_comment(&item.id, "does-not-exist", "admin"),
            Err(StoreError::NotFound)
        ));
    }

    #[test]
    fn delete_item_removes_item_and_cascades_tags_and_comments() {
        let store = open_test_store();
        let item = store
            .create_item(
                "iyulab/docket",
                "t",
                None,
                &["a".to_string(), "b".to_string()],
                None,
            )
            .unwrap();
        store
            .add_comment(&item.id, "author-1", "a comment")
            .unwrap();

        store.delete_item(&item.id).unwrap();

        assert!(matches!(
            store.get_item(&item.id).unwrap_err(),
            StoreError::NotFound
        ));
        // list_items over the whole store no longer includes it
        let all = store.list_items(None, None, None, SortOrder::Desc).unwrap();
        assert!(!all.iter().any(|i| i.id == item.id));

        // The cascade itself, not just what the public API surfaces —
        // orphaned rows in item_tags/item_comments would be invisible
        // through get_item/list_items but would still be there.
        let conn = store.conn.lock().unwrap();
        let tag_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM item_tags WHERE item_id = ?1",
                params![item.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tag_count, 0);
        let comment_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM item_comments WHERE item_id = ?1",
                params![item.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(comment_count, 0);
    }

    #[test]
    fn delete_item_removes_it_from_full_text_search() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "unique-searchable-title", None, &[], None)
            .unwrap();
        let found_before = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("unique-searchable-title"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(found_before.len(), 1);

        store.delete_item(&item.id).unwrap();

        let found_after = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("unique-searchable-title"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert!(found_after.is_empty());
    }

    #[test]
    fn delete_item_works_regardless_of_state() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store.claim_item(&item.id, "w1").unwrap();
        // still claimed, not closed — delete must still succeed
        store.delete_item(&item.id).unwrap();
        assert!(matches!(
            store.get_item(&item.id).unwrap_err(),
            StoreError::NotFound
        ));
    }

    #[test]
    fn delete_nonexistent_item_is_not_found() {
        let store = open_test_store();
        let err = store.delete_item("does-not-exist").unwrap_err();
        assert!(matches!(err, StoreError::NotFound));
    }

    #[test]
    fn create_item_with_tags_round_trips() {
        let store = open_test_store();
        let item = store
            .create_item(
                "iyulab/node-packages",
                "t",
                None,
                &[
                    "severity:medium".to_string(),
                    "evidence:reproduced".to_string(),
                ],
                None,
            )
            .unwrap();
        let mut tags = item.tags.clone();
        tags.sort();
        assert_eq!(tags, vec!["evidence:reproduced", "severity:medium"]);

        let fetched = store.get_item(&item.id).unwrap();
        let mut fetched_tags = fetched.tags;
        fetched_tags.sort();
        assert_eq!(fetched_tags, vec!["evidence:reproduced", "severity:medium"]);
    }

    #[test]
    fn add_tags_is_idempotent() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store
            .add_tags(&item.id, &["awaiting-release".to_string()])
            .unwrap();
        let tags = store
            .add_tags(&item.id, &["awaiting-release".to_string()])
            .unwrap();
        assert_eq!(tags, vec!["awaiting-release"]);
    }

    #[test]
    fn add_tags_bumps_updated_at_only_when_a_tag_is_actually_new() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        let created_updated_at = item.updated_at;

        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .add_tags(&item.id, &["awaiting-release".to_string()])
            .unwrap();
        let after_new_tag = store.get_item(&item.id).unwrap().updated_at;
        assert!(after_new_tag > created_updated_at);

        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .add_tags(&item.id, &["awaiting-release".to_string()])
            .unwrap();
        let after_duplicate_tag = store.get_item(&item.id).unwrap().updated_at;
        assert_eq!(after_duplicate_tag, after_new_tag);
    }

    #[test]
    fn remove_tags_is_idempotent() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        store
            .add_tags(&item.id, &["awaiting-release".to_string()])
            .unwrap();
        let tags = store
            .remove_tags(
                &item.id,
                &["awaiting-release".to_string(), "never-added".to_string()],
            )
            .unwrap();
        assert!(tags.is_empty());
        // Removing again is not an error.
        let tags = store
            .remove_tags(&item.id, &["awaiting-release".to_string()])
            .unwrap();
        assert!(tags.is_empty());
    }

    #[test]
    fn remove_tags_bumps_updated_at_only_when_a_tag_is_actually_removed() {
        let store = open_test_store();
        let item = store
            .create_item(
                "iyulab/docket",
                "t",
                None,
                &["awaiting-release".to_string()],
                None,
            )
            .unwrap();
        let created_updated_at = item.updated_at;

        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .remove_tags(&item.id, &["never-added".to_string()])
            .unwrap();
        let after_noop_remove = store.get_item(&item.id).unwrap().updated_at;
        assert_eq!(after_noop_remove, created_updated_at);

        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .remove_tags(&item.id, &["awaiting-release".to_string()])
            .unwrap();
        let after_real_remove = store.get_item(&item.id).unwrap().updated_at;
        assert!(after_real_remove > created_updated_at);
    }

    #[test]
    fn list_tags_counts_and_orders_by_frequency() {
        let store = open_test_store();
        let a = store
            .create_item(
                "iyulab/node-packages",
                "a",
                None,
                &["blocked".to_string()],
                None,
            )
            .unwrap();
        let b = store
            .create_item(
                "iyulab/node-packages",
                "b",
                None,
                &["blocked".to_string()],
                None,
            )
            .unwrap();
        store
            .create_item("iyulab/router", "c", None, &["deferred".to_string()], None)
            .unwrap();
        let _ = (a.id, b.id);

        let all = store.list_tags(None).unwrap();
        assert_eq!(all[0].tag, "blocked");
        assert_eq!(all[0].count, 2);

        let scoped = store.list_tags(Some("iyulab/router")).unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].tag, "deferred");
    }

    /// ADR-0022: a topic scope folds declared aliases the same everywhere
    /// else it's applied — an item filed under one spelling must still show
    /// up in `list_tags` scoped by a declared variant of it. Also covers the
    /// case-folding `list_items`'s topic filter already had and this one
    /// didn't (`i.topic = ?1` had no `COLLATE NOCASE`).
    #[test]
    fn list_tags_topic_scope_folds_a_declared_alias() {
        let store = open_test_store();
        store.put_alias("widget", "acme/widget").unwrap();
        store
            .create_item("widget", "a", None, &["from-variant".to_string()], None)
            .unwrap();
        store
            .create_item(
                "acme/widget",
                "b",
                None,
                &["from-canonical".to_string()],
                None,
            )
            .unwrap();

        for spelling in ["widget", "acme/widget", "ACME/WIDGET"] {
            let mut tags: Vec<String> = store
                .list_tags(Some(spelling))
                .unwrap()
                .into_iter()
                .map(|tc| tc.tag)
                .collect::<Vec<_>>();
            tags.sort_unstable();
            assert_eq!(
                tags,
                vec!["from-canonical", "from-variant"],
                "scoped by {spelling}"
            );
        }
    }

    /// `related_items` resolves the forward direction
    /// (this item's own `related:` tags) whether the target is named by
    /// seq alias or canonical id, silently skips a tag whose target doesn't
    /// exist, and resolves the reverse direction (another item's tag naming
    /// this one back) — but *only* when that other tag used the canonical
    /// id, not a seq alias, matching the documented reverse-lookup
    /// limitation.
    #[test]
    fn related_items_resolves_both_directions_and_skips_dangling_references() {
        let store = open_test_store();
        let a = store
            .create_item("iyulab/docket", "a", None, &[], None)
            .unwrap();
        let b = store
            .create_item("iyulab/docket", "b", None, &[], None)
            .unwrap();
        let c = store
            .create_item("iyulab/docket", "c", None, &[], None)
            .unwrap();

        // a -> b via b's seq alias, a -> c via c's canonical id, plus a
        // dangling reference to an item that never existed.
        store
            .add_tags(
                &a.id,
                &[
                    format!("related:#{}", b.seq),
                    format!("related:{}", c.id),
                    "related:00000000-not-a-real-item".to_string(),
                ],
            )
            .unwrap();

        let from_a = store.related_items(&a.id).unwrap();
        assert_eq!(from_a.len(), 2, "dangling reference must be skipped");
        assert!(
            from_a
                .iter()
                .all(|r| r.relation == RelatedRelation::References)
        );
        let from_a_ids: Vec<&str> = from_a.iter().map(|r| r.id.as_str()).collect();
        assert!(from_a_ids.contains(&b.id.as_str()));
        assert!(from_a_ids.contains(&c.id.as_str()));

        // b was only referenced via its *seq alias* — the reverse lookup
        // matches literal tag text against the canonical id, so it does not
        // find this reference (documented limitation).
        assert!(store.related_items(&b.id).unwrap().is_empty());

        // c was referenced via its *canonical id* — the reverse lookup
        // finds it.
        let from_c = store.related_items(&c.id).unwrap();
        assert_eq!(from_c.len(), 1);
        assert_eq!(from_c[0].id, a.id);
        assert_eq!(from_c[0].title, "a");
        assert_eq!(from_c[0].relation, RelatedRelation::ReferencedBy);
    }

    #[test]
    fn related_items_on_an_item_with_no_related_tags_is_empty() {
        let store = open_test_store();
        let a = store
            .create_item("iyulab/docket", "lonely", None, &[], None)
            .unwrap();
        assert!(store.related_items(&a.id).unwrap().is_empty());
    }

    #[test]
    fn related_items_unknown_item_is_not_found() {
        let store = open_test_store();
        assert!(matches!(
            store.related_items("no-such-id"),
            Err(StoreError::NotFound)
        ));
    }

    #[test]
    fn list_topics_counts_and_orders_by_frequency_then_excludes_archived() {
        let store = open_test_store();
        store
            .create_item("iyulab/node-packages", "a", None, &[], None)
            .unwrap();
        store
            .create_item("iyulab/node-packages", "b", None, &[], None)
            .unwrap();
        let c = store
            .create_item("iyulab/router", "c", None, &[], None)
            .unwrap();

        let topics = store.list_topics().unwrap();
        assert_eq!(topics.len(), 2);
        assert_eq!(topics[0].topic, "iyulab/node-packages");
        assert_eq!(topics[0].count, 2);
        assert_eq!(topics[1].topic, "iyulab/router");
        assert_eq!(topics[1].count, 1);

        // Archiving the router topic's only item drops it out of the
        // vocabulary count entirely — same default convention as
        // list_items/search_items (ADR-0014).
        store.archive_item(&c.id).unwrap();
        let topics = store.list_topics().unwrap();
        assert_eq!(topics.len(), 1);
        assert_eq!(topics[0].topic, "iyulab/node-packages");
    }

    #[test]
    fn list_topics_reports_owned_by_registered_workers() {
        let store = open_test_store();
        store
            .register_worker("iyulab/bot", &["iyulab/docket".to_string()])
            .unwrap();
        store
            .create_item("iyulab/docket", "covered", None, &[], None)
            .unwrap();
        store
            .create_item("acme/lonely", "orphaned", None, &[], None)
            .unwrap();

        let topics = store.list_topics().unwrap();
        let covered = topics.iter().find(|t| t.topic == "iyulab/docket").unwrap();
        assert_eq!(covered.owned_by, vec!["iyulab/bot"]);
        let orphan = topics.iter().find(|t| t.topic == "acme/lonely").unwrap();
        assert!(
            orphan.owned_by.is_empty(),
            "no worker is registered for this topic"
        );
    }

    #[test]
    fn list_topics_reports_open_unclaimed_count_separately_from_total_count() {
        let store = open_test_store();
        let claimed = store
            .create_item("iyulab/docket", "a", None, &[], None)
            .unwrap();
        store.claim_item(&claimed.id, "iyulab/bot").unwrap();
        store
            .create_item("iyulab/docket", "b", None, &[], None)
            .unwrap();
        store
            .create_item("iyulab/docket", "c", None, &[], None)
            .unwrap();

        let topics = store.list_topics().unwrap();
        let row = topics.iter().find(|t| t.topic == "iyulab/docket").unwrap();
        assert_eq!(row.count, 3, "total counts every non-archived item");
        assert_eq!(
            row.open_unclaimed, 2,
            "only the two still-open, still-unassigned items count as unclaimed work"
        );
    }

    #[test]
    fn list_topics_owned_by_matches_a_prefix_registered_worker() {
        let store = open_test_store();
        store
            .register_worker("iyulab/scout", &["iyulab".to_string()])
            .unwrap();
        store
            .create_item("iyulab/docket", "a", None, &[], None)
            .unwrap();

        let topics = store.list_topics().unwrap();
        let docket = topics.iter().find(|t| t.topic == "iyulab/docket").unwrap();
        assert_eq!(
            docket.owned_by,
            vec!["iyulab/scout"],
            "a worker registered on the parent prefix covers the child topic"
        );
        assert!(
            docket.owned_by_exact.is_empty(),
            "but it did not register the child topic itself"
        );
    }

    /// `owned_by_exact` separates a worker registered for the topic from one
    /// that only reaches it through a broad prefix — the difference a filer
    /// needs to know whether anyone is actually set up to receive the item.
    #[test]
    fn list_topics_owned_by_exact_names_only_workers_registered_for_the_topic() {
        let store = open_test_store();
        store
            .register_worker("iyulab/scout", &["iyulab".to_string()])
            .unwrap();
        store
            .register_worker("iyulab/receiver", &["iyulab/Docket".to_string()])
            .unwrap();
        store
            .create_item("iyulab/docket", "a", None, &[], None)
            .unwrap();

        let topics = store.list_topics().unwrap();
        let docket = topics.iter().find(|t| t.topic == "iyulab/docket").unwrap();
        assert_eq!(docket.owned_by, vec!["iyulab/receiver", "iyulab/scout"]);
        assert_eq!(
            docket.owned_by_exact,
            vec!["iyulab/receiver"],
            "case-folded like every identity comparison (ADR-0021)"
        );

        let (owned_by, exact) = store.topic_owners("iyulab/new-repo").unwrap();
        assert_eq!(owned_by, vec!["iyulab/scout"]);
        assert!(
            exact.is_empty(),
            "a topic with no items yet is answered too"
        );
    }

    /// A legacy DB can hold two physical `workers` rows for one identity —
    /// both spellings registered before `put_alias` ever linked them, which
    /// `register_worker` cannot retroactively merge (it only routes *future*
    /// registrations onto one row). `owned_by` must still report that
    /// identity once, not once per surviving row.
    #[test]
    fn list_topics_owned_by_folds_legacy_orphan_worker_rows_into_one_identity() {
        let store = open_test_store();
        store
            .register_worker("widget-bot", &["acme/widget".to_string()])
            .unwrap();
        store
            .register_worker("acme/widget-bot", &["acme/widget".to_string()])
            .unwrap();
        store
            .create_item("acme/widget", "a", None, &[], None)
            .unwrap();

        // Declared only afterward — same order the real legacy DB hit it in.
        store.put_alias("widget-bot", "acme/widget-bot").unwrap();

        let topics = store.list_topics().unwrap();
        let row = topics.iter().find(|t| t.topic == "acme/widget").unwrap();
        assert_eq!(
            row.owned_by,
            vec!["acme/widget-bot"],
            "two physical rows for the same identity must fold into one owner, not double-count"
        );
    }

    /// A store holding the legacy state the two `workers` rows tests above
    /// describe: `bare` registered first with `bare_topics`, `scoped` after it
    /// with `scoped_topics`, and only then `bare` declared an alias of `scoped`
    /// — so two physical rows exist for one identity.
    fn store_with_two_physical_worker_rows(
        bare: &str,
        bare_topics: &[&str],
        scoped: &str,
        scoped_topics: &[&str],
    ) -> Store {
        let store = open_test_store();
        let owned = |ts: &[&str]| ts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        store.register_worker(bare, &owned(bare_topics)).unwrap();
        store
            .register_worker(scoped, &owned(scoped_topics))
            .unwrap();
        assert_eq!(
            store.list_workers().unwrap().len(),
            2,
            "precondition: the alias is declared after both rows exist"
        );
        store.put_alias(bare, scoped).unwrap();
        store
    }

    /// Reading a worker whose identity has two physical rows must not depend on
    /// which row SQLite happens to return first: every spelling answers with
    /// the same worker, and its topics are the union of the rows — otherwise
    /// `mine` / `topic_scope` silently drop the unclaimed work of every topic
    /// that lives on the row the lookup did not pick.
    #[test]
    fn get_worker_reads_every_physical_row_of_an_identity_as_one_worker() {
        for bare_first in [true, false] {
            let store = if bare_first {
                store_with_two_physical_worker_rows(
                    "widget-bot",
                    &["acme/kit"],
                    "acme/widget-bot",
                    &["acme/gadgets", "acme/widgets"],
                )
            } else {
                // Roles reversed: the scoped row is the older one.
                let store = open_test_store();
                store
                    .register_worker(
                        "acme/widget-bot",
                        &["acme/gadgets".to_string(), "acme/widgets".to_string()],
                    )
                    .unwrap();
                store
                    .register_worker("widget-bot", &["acme/kit".to_string()])
                    .unwrap();
                store.put_alias("widget-bot", "acme/widget-bot").unwrap();
                store
            };

            let mut expected = vec![
                "acme/gadgets".to_string(),
                "acme/kit".to_string(),
                "acme/widgets".to_string(),
            ];
            expected.sort();
            for spelling in ["acme/widget-bot", "widget-bot", "WIDGET-BOT"] {
                let found = store.get_worker(spelling).unwrap();
                assert_eq!(
                    found.id, "acme/widget-bot",
                    "bare_first={bare_first}, via {spelling}: the declared canonical spelling names the worker"
                );
                let mut topics = found.topics.clone();
                topics.sort();
                assert_eq!(
                    topics, expected,
                    "bare_first={bare_first}, via {spelling}: topics are the union of the identity's rows"
                );
            }
        }
    }

    /// The write side of the same defect: registering under any spelling of an
    /// identity that has two rows folds them into one, and the registration's
    /// topics replace the old ones everywhere — the stale row must not linger
    /// and answer a later lookup.
    #[test]
    fn register_worker_folds_the_physical_rows_of_an_identity_into_one() {
        let store = store_with_two_physical_worker_rows(
            "widget-bot",
            &["acme/kit"],
            "acme/widget-bot",
            &["acme/gadgets"],
        );
        let topics = vec!["acme/gadgets".to_string(), "acme/widgets".to_string()];

        let registered = store.register_worker("acme/widget-bot", &topics).unwrap();
        assert_eq!(registered.id, "acme/widget-bot");

        let rows = store.list_workers().unwrap();
        assert_eq!(rows.len(), 1, "the duplicate row is folded away: {rows:?}");
        for spelling in ["acme/widget-bot", "widget-bot"] {
            let found = store.get_worker(spelling).unwrap();
            assert_eq!(found.id, registered.id, "via {spelling}");
            assert_eq!(found.topics, topics, "via {spelling}");
        }

        // Registering under the other spelling lands on the same single row.
        let again = store.register_worker("widget-bot", &topics).unwrap();
        assert_eq!(again.id, registered.id);
        assert_eq!(store.list_workers().unwrap().len(), 1);
    }

    #[test]
    fn list_topics_folds_variants_into_the_canonical_row() {
        let store = open_test_store();
        store.put_alias("widget", "acme/widget").unwrap();
        store.create_item("widget", "a", None, &[], None).unwrap();
        store
            .create_item("acme/widget", "b", None, &[], None)
            .unwrap();
        store
            .create_item("acme/gadget", "c", None, &[], None)
            .unwrap();

        let topics = store.list_topics().unwrap();
        let widget = topics.iter().find(|t| t.topic == "acme/widget").unwrap();
        assert_eq!(widget.count, 2, "counts sum across every declared spelling");
        assert_eq!(
            widget.aliases,
            vec!["widget"],
            "the owner can see what folded in"
        );
        assert!(
            !topics.iter().any(|t| t.topic == "widget"),
            "a folded variant no longer stands as its own row"
        );
        let gadget = topics.iter().find(|t| t.topic == "acme/gadget").unwrap();
        assert!(gadget.aliases.is_empty());
    }

    #[test]
    fn list_topics_folds_case_variants_to_the_lexicographically_first_spelling() {
        let store = open_test_store();
        // No alias declared for either -- these two spellings are already
        // one identity under ADR-0021, purely by case-insensitive
        // comparison, and must still fold into a single row.
        store
            .create_item("acme/Widget", "a", None, &[], None)
            .unwrap();
        store
            .create_item("acme/widget", "b", None, &[], None)
            .unwrap();

        let topics = store.list_topics().unwrap();
        assert_eq!(topics.len(), 1);
        assert_eq!(
            topics[0].topic, "acme/Widget",
            "uppercase sorts before lowercase in ASCII, so it represents the folded row"
        );
        assert_eq!(topics[0].count, 2);
    }

    #[test]
    fn list_topics_ranks_by_the_folded_total_not_any_single_spellings_count() {
        let store = open_test_store();
        store.put_alias("widget", "acme/widget").unwrap();
        store
            .create_item("acme/widget", "a", None, &[], None)
            .unwrap();
        store.create_item("widget", "b", None, &[], None).unwrap();
        store.create_item("widget", "c", None, &[], None).unwrap();
        store
            .create_item("acme/other", "d", None, &[], None)
            .unwrap();
        store
            .create_item("acme/other", "e", None, &[], None)
            .unwrap();

        // Per spelling: "widget" has 2, "acme/other" has 2, "acme/widget"
        // has 1 -- so a ranking computed before the fold (or one that
        // forgets to re-sort after it) would not put the folded
        // "acme/widget" row (2 + 1 = 3) ahead of "acme/other" (2). It must.
        let topics = store.list_topics().unwrap();
        assert_eq!(topics[0].topic, "acme/widget");
        assert_eq!(topics[0].count, 3);
        assert_eq!(topics[1].topic, "acme/other");
        assert_eq!(topics[1].count, 2);
    }

    #[test]
    fn topic_candidates_suggests_a_served_topic_sharing_the_last_segment() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "served", None, &[], None)
            .unwrap();
        store
            .register_worker("acme/widget", &["acme/widget".to_string()])
            .unwrap();
        // Filed against a plausible-but-wrong org. Same last segment.
        let candidates = store.topic_candidates("other-org/widget").unwrap();
        assert_eq!(candidates, vec!["acme/widget"]);
    }

    #[test]
    fn topic_candidates_is_empty_for_a_topic_that_is_already_served() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "served", None, &[], None)
            .unwrap();
        store
            .register_worker("acme/widget", &["acme/widget".to_string()])
            .unwrap();
        assert!(
            store.topic_candidates("acme/widget").unwrap().is_empty(),
            "a served topic is not a mistake"
        );
    }

    /// Segment equality only. No edit distance, no similarity score -- core does
    /// not interpret topic strings (P-1), it only knows they are `/`-separated.
    #[test]
    fn topic_candidates_does_not_guess_at_a_different_last_segment() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "served", None, &[], None)
            .unwrap();
        store
            .register_worker("acme/widget", &["acme/widget".to_string()])
            .unwrap();
        assert!(store.topic_candidates("acme/widgets").unwrap().is_empty());
        assert!(store.topic_candidates("acme/wdiget").unwrap().is_empty());
    }

    // --- identity enumeration and drift detection (ADR-0025) ---

    #[test]
    fn list_identities_counts_each_role_of_one_spelling_separately() {
        let store = open_test_store();
        let a = store
            .create_item("acme/widget", "a", None, &[], Some("acme/filer"))
            .unwrap();
        store.claim_item(&a.id, "acme/filer").unwrap();
        store
            .create_item("acme/filer", "b", None, &[], None)
            .unwrap();

        let rows = store.list_identities().unwrap();
        let row = rows.iter().find(|r| r.identity == "acme/filer").unwrap();
        assert_eq!(row.requester, 1, "one item names it as requester");
        assert_eq!(row.assignee, 1, "one item names it as assignee");
        assert_eq!(row.topic, 1, "one item is filed under it as a topic");
        assert!(!row.registered_worker);
    }

    /// The enumeration's population is `items`' three identity columns **union
    /// `workers.id`**, which is the one place it deliberately diverges from
    /// `list_topics` (a `GROUP BY` over items alone). A worker whose registered
    /// spelling drifted receives no items *by definition*, so an items-only
    /// enumeration would hide exactly the drift this surface exists to find.
    #[test]
    fn list_identities_includes_a_registered_worker_that_holds_no_items() {
        let store = open_test_store();
        store
            .register_worker("acme/idle-bot", &["acme/nothing".to_string()])
            .unwrap();

        let rows = store.list_identities().unwrap();
        let row = rows.iter().find(|r| r.identity == "acme/idle-bot").unwrap();
        assert!(row.registered_worker);
        assert_eq!((row.requester, row.assignee, row.topic), (0, 0, 0));
    }

    #[test]
    fn list_identities_folds_case_variants_and_declared_aliases_into_one_row() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "a", None, &[], Some("acme/Filer"))
            .unwrap();
        store
            .create_item("acme/widget", "b", None, &[], Some("acme/filer"))
            .unwrap();
        store
            .create_item("acme/widget", "c", None, &[], Some("filer"))
            .unwrap();
        store.put_alias("filer", "acme/Filer").unwrap();

        let rows = store.list_identities().unwrap();
        let folded: Vec<&IdentityCount> = rows
            .iter()
            .filter(|r| crate::domain::identity_eq(&r.identity, "acme/filer"))
            .collect();
        assert_eq!(
            folded.len(),
            1,
            "case variants and aliases are one identity"
        );
        assert_eq!(folded[0].requester, 3);
        assert_eq!(folded[0].aliases, vec!["filer"]);
    }

    /// The whole point of widening the axis: a spelling that appears only as an
    /// `assignee` still has to be enumerable, because the other spelling of the
    /// same party may appear only as a `requester`. A per-field listing shows
    /// one of them and silently drops the other.
    #[test]
    fn list_identities_enumerates_a_spelling_that_appears_in_only_one_role() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "a", None, &[], Some("acme/board-umbrella"))
            .unwrap();
        store.claim_item(&item.id, "board-umbrella").unwrap();

        let rows = store.list_identities().unwrap();
        assert!(
            rows.iter().any(|r| r.identity == "board-umbrella"),
            "assignee-only spelling is enumerated"
        );
        assert!(
            rows.iter().any(|r| r.identity == "acme/board-umbrella"),
            "requester-only spelling is enumerated"
        );
    }

    /// The role counts answer "how much is filed under this spelling" over
    /// every non-archived item, closed ones included. That is the wrong
    /// number for "is anything still in flight under the other spelling" --
    /// a drift that is entirely historical looks identical to one holding
    /// live work. `not_closed` is the second count that separates them, the
    /// same way `TopicCount::open_unclaimed` separates live work from
    /// `count`.
    #[test]
    fn list_identities_counts_not_closed_items_separately_from_the_role_totals() {
        let store = open_test_store();
        let live = store
            .create_item("acme/widget", "live", None, &[], Some("acme/filer"))
            .unwrap();
        store.claim_item(&live.id, "acme/bot").unwrap();
        let done = store
            .create_item("acme/widget", "done", None, &[], Some("acme/filer"))
            .unwrap();
        store.claim_item(&done.id, "acme/bot").unwrap();
        store.submit_item(&done.id, "acme/bot", None).unwrap();
        store.approve_item(&done.id, "acme/filer").unwrap();

        let rows = store.list_identities().unwrap();
        let row = rows.iter().find(|r| r.identity == "acme/filer").unwrap();
        assert_eq!(row.requester, 2, "both items name it as requester");
        assert_eq!(row.not_closed, 1, "only one of them is still in flight");
    }

    /// One item naming the same identity in two roles is one item, not two,
    /// for the purpose of "is anything still in flight" -- unlike the role
    /// counts, which are deliberately per-role.
    #[test]
    fn list_identities_counts_a_two_role_item_once_in_not_closed() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "a", None, &[], Some("acme/filer"))
            .unwrap();
        store.claim_item(&item.id, "acme/filer").unwrap();

        let rows = store.list_identities().unwrap();
        let row = rows.iter().find(|r| r.identity == "acme/filer").unwrap();
        assert_eq!((row.requester, row.assignee), (1, 1));
        assert_eq!(row.not_closed, 1, "one item, counted once");
    }

    /// The measured drift mechanism is a caller writing the bare leaf where
    /// another writes the scoped form. `identity_is_unscoped` is the exact,
    /// structural test for "the spelling I was given is a bare leaf" -- the
    /// gate a create-time warning needs so it cannot fire on two legitimately
    /// distinct scoped identities that merely share a leaf.
    #[test]
    fn identity_is_unscoped_is_true_only_for_a_bare_leaf() {
        let store = open_test_store();
        assert!(store.identity_is_unscoped("filer").unwrap());
        assert!(!store.identity_is_unscoped("acme/filer").unwrap());
        assert!(
            !store.identity_is_unscoped("").unwrap(),
            "a blank identity is not a spelling at all"
        );
    }

    /// A declared alias makes the bare spelling a *known* identity, so it is
    /// no longer a suspected typo -- resolution runs before the test, exactly
    /// as it does everywhere else in the class.
    #[test]
    fn identity_is_unscoped_folds_a_declared_alias_first() {
        let store = open_test_store();
        store.put_alias("filer", "acme/filer").unwrap();
        assert!(
            !store.identity_is_unscoped("filer").unwrap(),
            "a declared alias resolves to its scoped canonical"
        );
    }

    #[test]
    fn identity_candidates_reports_another_spelling_sharing_the_last_segment() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "a", None, &[], Some("acme/filer"))
            .unwrap();
        store
            .create_item("acme/widget", "b", None, &[], Some("filer"))
            .unwrap();

        assert_eq!(
            store.identity_candidates("filer").unwrap(),
            vec!["acme/filer"]
        );
        assert_eq!(
            store.identity_candidates("acme/filer").unwrap(),
            vec!["filer"],
            "the detector is symmetric -- either spelling finds the other"
        );
    }

    /// `topic_candidates` reports nothing for a *served* topic, because being
    /// served is evidence the topic is not a mistake. Party identities have no
    /// such notion -- a requester is never registered -- so porting the gate
    /// would silently disable the detector for the observed cases, where both
    /// spellings were unregistered. Precision comes from the query being about
    /// one identity instead.
    #[test]
    fn identity_candidates_has_no_registered_worker_gate() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "a", None, &[], Some("acme/filer"))
            .unwrap();
        store
            .create_item("acme/widget", "b", None, &[], Some("filer"))
            .unwrap();
        store
            .register_worker("acme/filer", &["acme/widget".to_string()])
            .unwrap();

        assert_eq!(
            store.identity_candidates("acme/filer").unwrap(),
            vec!["filer"],
            "a registered spelling still reports the drifted one"
        );
    }

    #[test]
    fn identity_candidates_excludes_the_identitys_own_alias_group() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "a", None, &[], Some("acme/Filer"))
            .unwrap();
        store
            .create_item("acme/widget", "b", None, &[], Some("filer"))
            .unwrap();
        store.put_alias("filer", "acme/Filer").unwrap();

        assert!(
            store.identity_candidates("filer").unwrap().is_empty(),
            "a declared alias is the same identity, not a candidate to fix"
        );
    }

    /// Segment equality only, exactly as `topic_candidates` -- no edit
    /// distance, no scoring (ADR-0022's reasoning, applied to the wider class).
    #[test]
    fn identity_candidates_does_not_guess_at_a_different_last_segment() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "a", None, &[], Some("acme/filer"))
            .unwrap();
        assert!(store.identity_candidates("acme/filers").unwrap().is_empty());
        assert!(store.identity_candidates("flier").unwrap().is_empty());
    }

    #[test]
    fn identity_candidates_is_empty_for_a_degenerate_identity() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "a", None, &[], Some("/"))
            .unwrap();
        store
            .create_item("acme/widget", "b", None, &[], Some("other/"))
            .unwrap();
        assert!(
            store.identity_candidates("/").unwrap().is_empty(),
            "an identity with no real last segment shares nothing"
        );
        assert!(store.identity_candidates("").unwrap().is_empty());
    }

    /// The candidate pool is real, item-bearing topics -- not registration
    /// strings. Registrations are prefixes, so the canonical spelling may appear
    /// in no registration at all.
    #[test]
    fn topic_candidates_draws_from_item_bearing_topics_not_registration_strings() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "served", None, &[], None)
            .unwrap();
        store
            .register_worker("acme/scout", &["acme".to_string()])
            .unwrap();
        assert_eq!(
            store.topic_candidates("other-org/widget").unwrap(),
            vec!["acme/widget"]
        );
    }

    #[test]
    fn topic_candidates_ignores_a_topic_no_worker_serves() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "unserved", None, &[], None)
            .unwrap();
        assert!(
            store
                .topic_candidates("other-org/widget")
                .unwrap()
                .is_empty(),
            "an unserved lookalike is no better a target than the one given"
        );
    }

    #[test]
    fn topic_candidates_strips_a_trailing_slash_before_matching_the_last_segment() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "served", None, &[], None)
            .unwrap();
        store
            .register_worker("acme/widget", &["acme/widget".to_string()])
            .unwrap();
        let candidates = store.topic_candidates("other-org/widget/").unwrap();
        assert_eq!(candidates, vec!["acme/widget"]);
    }

    /// A trailing slash must not collapse two topics with genuinely
    /// different content down to the same empty "last segment" -- "gadget"
    /// and "widget" stay distinct regardless of a stray trailing `/`.
    #[test]
    fn topic_candidates_does_not_match_two_unrelated_trailing_slash_topics() {
        let store = open_test_store();
        store
            .create_item("acme/widget/", "served", None, &[], None)
            .unwrap();
        store
            .register_worker("acme/widget/", &["acme/widget/".to_string()])
            .unwrap();
        assert!(
            store
                .topic_candidates("other-org/gadget/")
                .unwrap()
                .is_empty(),
            "a trailing slash must not collapse distinct last segments to the same empty string"
        );
    }

    /// A degenerate topic with no real last segment (built entirely of `/`
    /// characters) must not match another equally degenerate topic just
    /// because both collapse to an empty segment -- neither has a segment
    /// to share, so an empty match is not a signal.
    #[test]
    fn topic_candidates_is_empty_when_the_query_has_no_real_last_segment() {
        let store = open_test_store();
        store.create_item("///", "served", None, &[], None).unwrap();
        store
            .register_worker("acme/scout", &["///".to_string()])
            .unwrap();
        assert!(
            store.topic_candidates("//").unwrap().is_empty(),
            "an empty last segment must not match another empty last segment"
        );
    }

    /// `topic_is_served` must normalize whitespace the same way
    /// `topic_candidates` does -- otherwise the two fields of the
    /// `/topics/candidates` response can disagree about the same input.
    #[test]
    fn topic_is_served_trims_the_same_as_topic_candidates() {
        let store = open_test_store();
        store
            .create_item("acme/widget", "served", None, &[], None)
            .unwrap();
        store
            .register_worker("acme/widget", &["acme/widget".to_string()])
            .unwrap();
        assert!(store.topic_is_served(" acme/widget ").unwrap());
        assert_eq!(
            store.topic_is_served(" acme/widget ").unwrap(),
            store.topic_is_served("acme/widget").unwrap(),
        );
    }

    /// An alias and its canonical are one identity -- proposing one as a
    /// candidate for the other would be nonsense advice, not a
    /// mistargeting signal. Pins the observable outcome, not which internal
    /// guard produces it (here, the early `served_by` return in
    /// `topic_candidates`, not its self-exclusion filter).
    #[test]
    fn topic_candidates_excludes_a_declared_alias_of_the_query_itself() {
        let store = open_test_store();
        store.put_alias("widget", "acme/widget").unwrap();
        store
            .create_item("acme/widget", "served", None, &[], None)
            .unwrap();
        store
            .register_worker("acme/widget", &["acme/widget".to_string()])
            .unwrap();
        assert!(
            store.topic_candidates("widget").unwrap().is_empty(),
            "an alias of an already-served topic is not a mistake, just another spelling of it"
        );
    }

    #[test]
    fn search_items_filters_by_tag_match_any_and_all() {
        let store = open_test_store();
        let both = store
            .create_item(
                "iyulab/docket",
                "both",
                None,
                &["a".to_string(), "b".to_string()],
                None,
            )
            .unwrap();
        let only_a = store
            .create_item("iyulab/docket", "only-a", None, &["a".to_string()], None)
            .unwrap();

        let any_match = store
            .search_items(
                None,
                None,
                &["a".to_string(), "b".to_string()],
                TagMatch::Any,
                None,
                None,
                SortOrder::Desc,
            )
            .unwrap();
        let mut any_ids: Vec<_> = any_match.iter().map(|i| i.id.clone()).collect();
        any_ids.sort();
        let mut expected_any = vec![both.id.clone(), only_a.id.clone()];
        expected_any.sort();
        assert_eq!(any_ids, expected_any);

        let all_match = store
            .search_items(
                None,
                None,
                &["a".to_string(), "b".to_string()],
                TagMatch::All,
                None,
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(all_match.len(), 1);
        assert_eq!(all_match[0].id, both.id);
    }

    #[test]
    fn search_items_combines_topic_state_and_query() {
        let store = open_test_store();
        store
            .create_item("iyulab/node-packages", "form bug", None, &[], None)
            .unwrap();
        store
            .create_item("iyulab/router", "form bug elsewhere", None, &[], None)
            .unwrap();

        let results = store
            .search_items(
                Some("iyulab/node-packages"),
                Some(State::Open),
                &[],
                TagMatch::Any,
                Some("form"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].topic, "iyulab/node-packages");
    }

    /// Regression test: a query whose words appear in the title but not
    /// contiguously in that exact order (a natural multi-word search, not
    /// a copy-pasted phrase) used to return nothing.
    #[test]
    fn search_items_query_matches_words_out_of_order() {
        let store = open_test_store();
        store
            .create_item(
                "iyulab/router",
                "generic EnumMember(Value=...) support for JsonOptions",
                None,
                &[],
                None,
            )
            .unwrap();

        let results = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("EnumMember JsonOptions"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(results.len(), 1);
    }

    /// Regression test: a Korean multi-word query against a title carrying
    /// a trailing particle on the second word (`처리량이`, not `처리량`) —
    /// `unicode61` (the FTS5 default
    /// tokenizer) does no CJK segmentation, so an exact-token match on
    /// `처리량` alone would still miss it; this only passes with prefix
    /// matching per word.
    #[test]
    fn search_items_query_matches_korean_words_with_a_trailing_particle() {
        let store = open_test_store();
        store
            .create_item(
                "iyulab/shell-tunnel",
                "[shell-tunnel] 전송 처리량이 회선 대비 두 자릿수 낮게 관측됨",
                None,
                &[],
                None,
            )
            .unwrap();

        let results = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("전송 처리량"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(results.len(), 1);
    }

    /// A query containing a literal `"` used to double-escape into a broken
    /// phrase that matched nothing, regardless of the rest of the query.
    #[test]
    fn search_items_query_with_a_literal_quote_still_matches() {
        let store = open_test_store();
        store
            .create_item("iyulab/docket", "quoted word test", None, &[], None)
            .unwrap();

        let results = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("\"quoted\" word"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(results.len(), 1);
    }

    /// A topic filter must match every spelling declared for the identity,
    /// not just the literal one passed in — the SQL-side counterpart to
    /// `topic_matches_with` (ADR-0022).
    #[test]
    fn topic_filter_matches_every_declared_spelling_and_still_folds_case() {
        let store = open_test_store();
        store.put_alias("widget", "acme/widget").unwrap();
        store.create_item("widget", "a", None, &[], None).unwrap();
        store
            .create_item("acme/widget", "b", None, &[], None)
            .unwrap();
        store
            .create_item("acme/gadget", "c", None, &[], None)
            .unwrap();

        for spelling in ["acme/widget", "widget", "ACME/WIDGET", "WIDGET"] {
            let found = store
                .list_items(Some(spelling), None, None, SortOrder::Desc)
                .unwrap();
            assert_eq!(
                found.len(),
                2,
                "topic={spelling} should match the whole group"
            );
        }
        // Case folding must survive the rewrite from `= ? COLLATE NOCASE` to an
        // `IN (…)` list -- SQLite applies the collation to the left operand, so
        // moving it inside the parens would silently make this case-sensitive.
        let searched = store
            .search_items(
                Some("WIDGET"),
                None,
                &[],
                TagMatch::Any,
                None,
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(searched.len(), 2);
        // "WIDGET" above folds to the exact canonical via the alias key itself,
        // so it would match without COLLATE. A case variant of the *canonical*
        // ("acme/widget") is not an alias key, so this is the assertion that
        // actually exercises the collation.
        let searched = store
            .search_items(
                Some("ACME/WIDGET"),
                None,
                &[],
                TagMatch::Any,
                None,
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(searched.len(), 2);
    }

    /// See ADR-0020: `order` picks the direction of the fixed `updated_at`
    /// sort, default `Desc` unchanged.
    #[test]
    fn list_items_order_asc_reverses_the_default_desc_ordering() {
        let store = open_test_store();
        let first = store
            .create_item("iyulab/docket", "first", None, &[], None)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = store
            .create_item("iyulab/docket", "second", None, &[], None)
            .unwrap();

        let desc = store.list_items(None, None, None, SortOrder::Desc).unwrap();
        assert_eq!(desc[0].id, second.id);
        assert_eq!(desc[1].id, first.id);

        let asc = store.list_items(None, None, None, SortOrder::Asc).unwrap();
        assert_eq!(asc[0].id, first.id);
        assert_eq!(asc[1].id, second.id);
    }

    /// `search_items` gets the same `order` treatment as `list_items` — see
    /// ADR-0020.
    #[test]
    fn search_items_order_asc_reverses_the_default_desc_ordering() {
        let store = open_test_store();
        let first = store
            .create_item("iyulab/docket", "order-probe first", None, &[], None)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = store
            .create_item("iyulab/docket", "order-probe second", None, &[], None)
            .unwrap();

        let desc = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("order-probe"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(desc[0].id, second.id);
        assert_eq!(desc[1].id, first.id);

        let asc = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("order-probe"),
                None,
                SortOrder::Asc,
            )
            .unwrap();
        assert_eq!(asc[0].id, first.id);
        assert_eq!(asc[1].id, second.id);
    }

    #[test]
    fn list_items_excludes_archived_by_default() {
        let store = open_test_store();
        let visible = store
            .create_item("iyulab/docket", "visible", None, &[], None)
            .unwrap();
        let hidden = store
            .create_item("iyulab/docket", "hidden", None, &[], None)
            .unwrap();
        store.archive_item(&hidden.id).unwrap();

        let default_view = store.list_items(None, None, None, SortOrder::Desc).unwrap();
        assert!(default_view.iter().any(|i| i.id == visible.id));
        assert!(!default_view.iter().any(|i| i.id == hidden.id));

        let archive_only = store
            .list_items(None, None, Some(true), SortOrder::Desc)
            .unwrap();
        assert!(!archive_only.iter().any(|i| i.id == visible.id));
        assert!(archive_only.iter().any(|i| i.id == hidden.id));
    }

    /// `search_items` takes the same `archived` parameter as `list_items`
    /// (both route through the same trailing `AND i.archived_at ...` clause
    /// in the SQL this builds) but only `list_items` had a test for it.
    #[test]
    fn search_items_archived_true_browses_only_the_archive() {
        let store = open_test_store();
        let visible = store
            .create_item("iyulab/docket", "matching visible", None, &[], None)
            .unwrap();
        let hidden = store
            .create_item("iyulab/docket", "matching hidden", None, &[], None)
            .unwrap();
        store.archive_item(&hidden.id).unwrap();

        let default_view = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("matching"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert!(default_view.iter().any(|i| i.id == visible.id));
        assert!(!default_view.iter().any(|i| i.id == hidden.id));

        let archive_only = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("matching"),
                Some(true),
                SortOrder::Desc,
            )
            .unwrap();
        assert!(!archive_only.iter().any(|i| i.id == visible.id));
        assert!(archive_only.iter().any(|i| i.id == hidden.id));
    }

    #[test]
    fn add_comment_then_list_comments_in_order() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        let first = store
            .add_comment(&item.id, "requester", "please look at this")
            .unwrap();
        let second = store
            .add_comment(&item.id, "maintainer", "root cause found")
            .unwrap();

        let comments = store.list_comments(&item.id).unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].id, first.id);
        assert_eq!(comments[0].author, "requester");
        assert_eq!(comments[1].id, second.id);
        assert_eq!(comments[1].author, "maintainer");
    }

    #[test]
    fn add_comment_bumps_item_updated_at() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        let created_updated_at = item.updated_at;

        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .add_comment(&item.id, "requester", "please look at this")
            .unwrap();

        let after_comment = store.get_item(&item.id).unwrap().updated_at;
        assert!(after_comment > created_updated_at);
    }

    /// A reference to an item that does not exist is not an item with no
    /// comments or no tags: both answer `NotFound`, by id and by seq alike,
    /// the same as `get_item`. Only filters (topic, assignee, …) answer a
    /// non-match with an empty result.
    #[test]
    fn item_reads_and_tag_removal_report_a_missing_item() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        let prefix = &item.id[..8];
        for missing in [prefix, "nonexistent-id", "999", "#999"] {
            assert!(
                matches!(store.list_comments(missing), Err(StoreError::NotFound)),
                "list_comments({missing})"
            );
            assert!(
                matches!(
                    store.remove_tags(missing, &["x".to_string()]),
                    Err(StoreError::NotFound)
                ),
                "remove_tags({missing})"
            );
        }
        assert!(store.list_comments(&item.id).unwrap().is_empty());
    }

    #[test]
    fn list_comments_on_item_with_none_is_empty() {
        let store = open_test_store();
        let item = store
            .create_item("iyulab/docket", "t", None, &[], None)
            .unwrap();
        assert!(store.list_comments(&item.id).unwrap().is_empty());
    }

    /// A term that appears only in a comment, never in the item's own
    /// title/body, must still surface the item — a thread's conversation is
    /// as searchable as its opening post.
    #[test]
    fn search_items_matches_comment_body() {
        let store = open_test_store();
        let matching = store
            .create_item("iyulab/docket", "unrelated title", None, &[], None)
            .unwrap();
        let other = store
            .create_item("iyulab/docket", "also unrelated", None, &[], None)
            .unwrap();
        store
            .add_comment(
                &matching.id,
                "maintainer",
                "root cause is a race in claim_item",
            )
            .unwrap();
        store
            .add_comment(&other.id, "maintainer", "unrelated follow-up")
            .unwrap();

        let results = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("race in claim_item"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, matching.id);
    }

    /// A row written before `comments_fts` existed is not covered by its
    /// AFTER INSERT trigger — same backfill requirement as
    /// `open_indexes_rows_written_before_the_fts_migration`, applied to
    /// comments instead of items.
    #[test]
    fn open_indexes_comments_written_before_the_comments_fts_migration() {
        let dir = temp_db_dir("legacy-comments-migration-test");
        let db_path = dir.join("legacy.db");

        // The schema exactly as it stood before comments_fts was introduced:
        // items_fts already exists, item_comments already exists, but
        // comments_fts and its trigger do not.
        let legacy = Connection::open(&db_path).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE items (
                    id TEXT PRIMARY KEY,
                    topic TEXT NOT NULL,
                    title TEXT NOT NULL,
                    body TEXT,
                    state TEXT NOT NULL,
                    resolution TEXT,
                    owner TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE item_comments (
                    id         TEXT PRIMARY KEY,
                    item_id    TEXT NOT NULL REFERENCES items(id),
                    author     TEXT NOT NULL,
                    body       TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                );",
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO items (id, topic, title, body, state, resolution, owner, created_at, updated_at)
                 VALUES ('legacy-1', 'iyulab/docket', 'unrelated title', NULL, 'open', NULL, NULL, 0, 0)",
                [],
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO item_comments (id, item_id, author, body, created_at)
                 VALUES ('c1', 'legacy-1', 'maintainer', 'root cause is a race in claim_item', 0)",
                [],
            )
            .unwrap();
        drop(legacy);

        let store = Store::open(db_path.to_str().unwrap()).unwrap();

        let found = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("race in claim_item"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "legacy-1");

        // The AFTER INSERT trigger must also work going forward on a
        // backfilled table, not just the retroactive rebuild.
        store
            .add_comment("legacy-1", "requester", "thanks for the fix")
            .unwrap();
        let found2 = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("thanks for the fix"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(found2.len(), 1);

        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn put_alias_stores_and_lists_a_declared_variant() {
        let store = open_test_store();
        let a = store.put_alias("widget", "acme/widget").unwrap();
        assert_eq!(a.alias, "widget");
        assert_eq!(a.canonical, "acme/widget");
        let rows = store.list_aliases(None).unwrap();
        assert_eq!(rows.len(), 1);
        let filtered = store.list_aliases(Some("ACME/WIDGET")).unwrap();
        assert_eq!(filtered.len(), 1, "canonical filter folds case (ADR-0021)");
    }

    #[test]
    fn put_alias_is_idempotent_for_the_same_declaration() {
        let store = open_test_store();
        let first = store.put_alias("widget", "acme/widget").unwrap();
        let again = store.put_alias("WIDGET", "acme/Widget").unwrap();
        assert_eq!(
            again.created_at, first.created_at,
            "re-declaring changes nothing"
        );
        assert_eq!(again.alias, "widget", "the stored spelling wins");
        assert_eq!(again.canonical, "acme/widget", "the stored spelling wins");
        assert_eq!(store.list_aliases(None).unwrap().len(), 1);
    }

    #[test]
    fn put_alias_rejects_blank_and_self() {
        let store = open_test_store();
        assert!(matches!(
            store.put_alias("  ", "acme/widget"),
            Err(StoreError::Validation(_))
        ));
        assert!(matches!(
            store.put_alias("acme/widget", "ACME/WIDGET"),
            Err(StoreError::Validation(_))
        ));
    }

    #[test]
    fn put_alias_rejects_chains_in_both_directions() {
        let store = open_test_store();
        store.put_alias("widget", "acme/widget").unwrap();
        // Pointing a new alias *at* `widget` would build a two-hop chain
        // (w -> widget -> acme/widget), which the canonical-is-an-alias
        // check below rejects.
        assert!(matches!(
            store.put_alias("w", "widget"),
            Err(StoreError::Conflict(_))
        ));
        // And an existing canonical must not become an alias of something else.
        assert!(matches!(
            store.put_alias("acme/widget", "acme/gadget"),
            Err(StoreError::Conflict(_))
        ));
    }

    #[test]
    fn put_alias_rejects_repointing_an_existing_alias() {
        let store = open_test_store();
        store.put_alias("widget", "acme/widget").unwrap();
        assert!(matches!(
            store.put_alias("widget", "acme/gadget"),
            Err(StoreError::Conflict(_))
        ));
    }

    #[test]
    fn delete_alias_removes_it_and_404s_when_absent() {
        let store = open_test_store();
        store.put_alias("widget", "acme/widget").unwrap();
        store.delete_alias("WIDGET").unwrap();
        assert!(store.list_aliases(None).unwrap().is_empty());
        assert!(matches!(
            store.delete_alias("widget"),
            Err(StoreError::NotFound)
        ));
    }

    #[test]
    fn alias_map_reflects_writes_and_deletes_without_reopening_the_store() {
        let store = open_test_store();
        assert!(store.alias_map().unwrap().is_empty());
        store.put_alias("widget", "acme/widget").unwrap();
        assert_eq!(store.alias_map().unwrap().resolve("widget"), "acme/widget");
        store.delete_alias("widget").unwrap();
        assert_eq!(
            store.alias_map().unwrap().resolve("widget"),
            "widget",
            "the cache is invalidated on delete, not just on insert"
        );
    }

    /// Smoke test that concurrent `put_alias` and `alias_map` calls don't
    /// corrupt the cache: every assertion runs only after every spawned
    /// thread has joined, at which point no further mutation is in flight,
    /// so it can't be flaky. It does **not** exercise the specific race
    /// `alias_map`'s generation check guards against (a loader whose cached
    /// store lands after a concurrent invalidation) — that race's window is
    /// between releasing `conn` and taking the cache's write lock inside a
    /// single call, with no external seam to pause it at, and empirically
    /// (measured against the pre-generation-check code: 0/100 runs failed,
    /// 50 debug + 50 release) this shape does not land in that window,
    /// because every writer's own invalidation still runs after it, and the
    /// last one to finish clears the cache before the final read anyway.
    /// The generation check is covered by reasoning in `alias_map`'s doc
    /// comment, not by a test.
    #[test]
    fn concurrent_put_alias_and_alias_map_stay_consistent() {
        let store = Arc::new(open_test_store());
        let count = 32;
        let mut handles = Vec::new();
        for i in 0..count {
            let store = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                store
                    .put_alias(&format!("widget{i}"), &format!("acme/widget{i}"))
                    .unwrap();
            }));
        }
        // Concurrent readers race the writers above; a reader's own result
        // is never checked, only that it can't corrupt the cache for the
        // assertions that run after every thread here has joined.
        for _ in 0..count {
            let store = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                store.alias_map().unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let map = store.alias_map().unwrap();
        for i in 0..count {
            assert_eq!(
                map.resolve(&format!("widget{i}")),
                format!("acme/widget{i}"),
                "every completed write must be visible once all threads have joined"
            );
        }
    }

    /// ADR-0024's whole point: `updated_at` answers "last touched" and moves
    /// on a comment, which is exactly what a party does while a wait drags
    /// on. `state_since` must not move there — otherwise the two fields are
    /// the same axis under two names and neither reports a long stand.
    #[test]
    fn state_since_tracks_the_last_transition_not_the_last_touch() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t1", None, &[], Some("acme/filer"))
            .unwrap();
        assert_eq!(
            item.state_since,
            Some(item.created_at),
            "a just-created item has stood in `open` since it was filed"
        );

        std::thread::sleep(std::time::Duration::from_millis(2));
        store.claim_item(&item.id, "acme/worker").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let submitted = store.submit_item(&item.id, "acme/worker", None).unwrap();
        assert_eq!(
            submitted.state_since,
            Some(submitted.updated_at),
            "submit is a transition, so entering `resolved` is when it stood from"
        );

        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .add_comment(&item.id, "acme/filer", "still looking at this")
            .unwrap();
        let after_comment = store.get_item(&item.id).unwrap();
        assert!(
            after_comment.updated_at > submitted.updated_at,
            "a comment is a touch: `updated_at` moves"
        );
        assert_eq!(
            after_comment.state_since, submitted.state_since,
            "...but the item has not moved, so `state_since` must not either"
        );
    }

    /// The other half of the same distinction: corrections and tagging are
    /// writes, not transitions. Archiving is the sharpest case — it has its
    /// own timestamp and is deliberately independent of `state` (ADR-0013),
    /// so it must leave this alone too.
    #[test]
    fn state_since_ignores_writes_that_are_not_transitions() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t1", None, &[], Some("acme/filer"))
            .unwrap();
        let at_creation = item.state_since;

        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .set_item_requester(&item.id, "acme/admin", "acme/filer-renamed")
            .unwrap();
        store
            .add_tags(&item.id, &["kind:feature-request".to_string()])
            .unwrap();
        let archived = store.archive_item(&item.id).unwrap();

        assert_eq!(
            archived.state_since, at_creation,
            "none of these moved the item's state, so none may move `state_since`"
        );
    }

    /// Documents the one place `state_since` and the age of `turn` diverge:
    /// `open` and `claimed` are both the assignee's turn, so a claim resets
    /// this while `turn` reads the same before and after. Recovering a true
    /// turn-entry timestamp would mean inferring each past event's resulting
    /// state, which ADR-0024 rejects — this test pins the documented
    /// behavior so the divergence stays a known property, not a surprise.
    #[test]
    fn state_since_resets_on_a_claim_although_turn_does_not_change() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t1", None, &[], Some("acme/filer"))
            .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2));
        let claimed = store.claim_item(&item.id, "acme/worker").unwrap();

        assert_eq!(
            claimed.turn, item.turn,
            "both states are the assignee's turn"
        );
        assert!(
            claimed.state_since > item.state_since,
            "but the item did change state, and that is what this field reports"
        );
    }

    /// An item whose last transition predates `item_events` reads `null`,
    /// not `created_at`: claiming it has stood in its current state since it
    /// was filed would overstate the age of exactly the oldest items, which
    /// are the ones this field exists to surface (ADR-0024). Simulated by
    /// dropping the log rows, which is what such an item looks like.
    #[test]
    fn state_since_is_null_when_the_event_log_does_not_cover_the_item() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t1", None, &[], Some("acme/filer"))
            .unwrap();
        store.claim_item(&item.id, "acme/worker").unwrap();
        store.submit_item(&item.id, "acme/worker", None).unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM item_events WHERE item_id = ?1",
                params![item.id],
            )
            .unwrap();

        let pre_log = store.get_item(&item.id).unwrap();
        assert_eq!(pre_log.state, State::Resolved);
        assert_eq!(
            pre_log.state_since, None,
            "no covering log row: report nothing rather than something untrue"
        );

        let reopened = store
            .reject_item(&item.id, "acme/filer", "one more thing")
            .unwrap();
        assert_eq!(
            reopened.state_since,
            Some(reopened.updated_at),
            "the next transition self-heals it, permanently"
        );
    }

    /// The field has to reach the surfaces a caller actually scans a queue
    /// with, not only `get_item` — the reported gap was a list query that
    /// returned the standing items every day without ever saying how long
    /// they had stood.
    #[test]
    fn state_since_is_carried_by_every_item_returning_query() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "findable", None, &[], Some("acme/filer"))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let claimed = store.claim_item(&item.id, "acme/worker").unwrap();

        let listed = store
            .list_items(Some("acme/widget"), None, None, SortOrder::Desc)
            .unwrap();
        assert_eq!(listed[0].state_since, claimed.state_since);

        let found = store
            .search_items(
                None,
                None,
                &[],
                TagMatch::Any,
                Some("findable"),
                None,
                SortOrder::Desc,
            )
            .unwrap();
        assert_eq!(found[0].state_since, claimed.state_since);
    }

    // ---- ADR-0028: a comment belongs to an item or to a topic ------------

    #[test]
    fn topic_comments_round_trip_in_order_with_a_monotonic_seq() {
        let store = open_test_store();
        let a = store
            .add_topic_comment("channel/agents", "acme/alice", "first")
            .unwrap();
        let b = store
            .add_topic_comment("channel/agents", "acme/bob", "second")
            .unwrap();
        assert_eq!(a.topic, "channel/agents");
        assert!(b.seq > a.seq, "seq is monotonic: {} then {}", a.seq, b.seq);

        let listed = store.list_topic_comments("channel/agents").unwrap();
        let bodies: Vec<&str> = listed.iter().map(|c| c.body.as_str()).collect();
        assert_eq!(bodies, ["first", "second"]);
        assert_eq!(listed[0].id, a.id);
    }

    #[test]
    fn topic_comments_stay_in_their_own_topic() {
        let store = open_test_store();
        store
            .add_topic_comment("channel/agents", "acme/alice", "here")
            .unwrap();
        store
            .add_topic_comment("channel/other", "acme/alice", "there")
            .unwrap();
        let listed = store.list_topic_comments("channel/agents").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].body, "here");
    }

    #[test]
    fn topic_comments_fold_declared_aliases_and_case() {
        let store = open_test_store();
        store.put_alias("agents", "channel/agents").unwrap();
        store
            .add_topic_comment("agents", "acme/alice", "via the alias")
            .unwrap();
        store
            .add_topic_comment("Channel/Agents", "acme/bob", "via the case")
            .unwrap();
        let listed = store.list_topic_comments("channel/agents").unwrap();
        assert_eq!(listed.len(), 2, "every spelling of one topic reads as one");
    }

    #[test]
    fn a_blank_topic_is_rejected() {
        let store = open_test_store();
        let err = store
            .add_topic_comment("  ", "acme/alice", "x")
            .unwrap_err();
        assert!(matches!(err, StoreError::Validation(_)));
    }

    #[test]
    fn item_comments_and_topic_comments_share_one_seq_sequence() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t", None, &[], None)
            .unwrap();
        let on_item = store
            .add_comment(&item.id, "acme/alice", "on the item")
            .unwrap();
        let on_topic = store
            .add_topic_comment("channel/agents", "acme/alice", "on the topic")
            .unwrap();
        let again = store.add_comment(&item.id, "acme/alice", "again").unwrap();
        assert!(on_item.seq > 0);
        assert!(on_topic.seq > on_item.seq);
        assert!(again.seq > on_topic.seq);
        assert_eq!(
            store.list_comments(&item.id).unwrap()[0].seq,
            on_item.seq,
            "a listed comment carries the seq it was given"
        );
    }

    #[test]
    fn a_comment_belongs_to_exactly_one_of_an_item_or_a_topic() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t", None, &[], None)
            .unwrap();
        let conn = store.conn.lock().unwrap();
        let both = conn.execute(
            "INSERT INTO item_comments (id, item_id, topic, author, body, created_at, seq)
             VALUES ('x1', ?1, 'channel/agents', 'a', 'b', 0, 900)",
            params![item.id],
        );
        assert!(both.is_err(), "an item and a topic at once is rejected");
        let neither = conn.execute(
            "INSERT INTO item_comments (id, item_id, topic, author, body, created_at, seq)
             VALUES ('x2', NULL, NULL, 'a', 'b', 0, 901)",
            [],
        );
        assert!(neither.is_err(), "no parent at all is rejected");
    }

    #[test]
    fn a_topic_comment_is_not_an_item() {
        let store = open_test_store();
        store
            .add_topic_comment("channel/agents", "acme/alice", "hello")
            .unwrap();
        let items = store.list_items(None, None, None, SortOrder::Desc).unwrap();
        assert!(items.is_empty(), "a topic comment creates no item");
    }

    #[test]
    fn deleting_an_item_leaves_topic_comments_and_their_seq_unreused() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t", None, &[], None)
            .unwrap();
        let on_item = store.add_comment(&item.id, "acme/alice", "x").unwrap();
        let on_topic = store
            .add_topic_comment("channel/agents", "acme/alice", "stays")
            .unwrap();
        store.delete_item(&item.id).unwrap();
        assert_eq!(
            store.list_topic_comments("channel/agents").unwrap().len(),
            1
        );
        let next = store
            .add_topic_comment("channel/agents", "acme/alice", "later")
            .unwrap();
        assert!(next.seq > on_topic.seq && next.seq > on_item.seq);
    }

    /// The schema as it stood before ADR-0028: `item_id` is NOT NULL on both
    /// the comment and the event table, and comments carry no `seq`.
    fn write_pre_adr_0028_database(db_path: &std::path::Path) {
        let legacy = Connection::open(db_path).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE items (
                    id TEXT PRIMARY KEY, topic TEXT NOT NULL, title TEXT NOT NULL, body TEXT,
                    state TEXT NOT NULL, resolution TEXT, requester TEXT, assignee TEXT,
                    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                    archived_at INTEGER, seq INTEGER
                );
                CREATE TABLE item_comments (
                    id         TEXT PRIMARY KEY,
                    item_id    TEXT NOT NULL REFERENCES items(id),
                    author     TEXT NOT NULL,
                    body       TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                );
                CREATE TABLE item_events (
                    seq INTEGER PRIMARY KEY,
                    item_id TEXT NOT NULL REFERENCES items(id),
                    kind TEXT NOT NULL,
                    actor TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                );
                CREATE TABLE event_seq_counter (
                    id INTEGER PRIMARY KEY CHECK (id = 1), next INTEGER NOT NULL
                );
                INSERT INTO event_seq_counter (id, next) VALUES (1, 3);
                INSERT INTO items (id, topic, title, body, state, requester, created_at, updated_at, seq)
                    VALUES ('i1', 'acme/widget', 'a title', NULL, 'open', 'acme/alice', 100, 100, 1);
                INSERT INTO item_comments (id, item_id, author, body, created_at)
                    VALUES ('c-late', 'i1', 'acme/bob', 'the cache is stale', 300);
                INSERT INTO item_comments (id, item_id, author, body, created_at)
                    VALUES ('c-early', 'i1', 'acme/alice', 'the lock is held', 200);
                INSERT INTO item_events (seq, item_id, kind, actor, created_at)
                    VALUES (1, 'i1', 'created', 'acme/alice', 100);
                INSERT INTO item_events (seq, item_id, kind, actor, created_at)
                    VALUES (2, 'i1', 'comment', 'acme/alice', 200);",
            )
            .unwrap();
    }

    #[test]
    fn open_migrates_a_pre_adr_0028_database_keeping_every_row() {
        let dir = temp_db_dir("adr-0028-migration-test");
        let db_path = dir.join("legacy.db");
        write_pre_adr_0028_database(&db_path);

        let store = Store::open(db_path.to_str().unwrap()).unwrap();

        // Comments keep their item, and get a seq in the order they were written.
        let comments = store.list_comments("i1").unwrap();
        let ids: Vec<&str> = comments.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["c-early", "c-late"], "listed oldest first");
        assert!(comments[0].seq > 0 && comments[1].seq > comments[0].seq);
        assert_eq!(comments[0].item_id, "i1");

        // Events keep their seq and item, and still feed the event log.
        store
            .register_worker("acme/watcher", &["acme/widget".to_string()])
            .unwrap();
        let (events, _) = store.list_events("acme/watcher", 0, 50).unwrap();
        let seqs: Vec<i64> = events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, [1, 2]);

        // The full-text index followed the rebuild, for old and new comments alike.
        let search = |q: &str| {
            store
                .search_items(
                    None,
                    None,
                    &[],
                    TagMatch::Any,
                    Some(q),
                    None,
                    SortOrder::Desc,
                )
                .unwrap()
                .len()
        };
        assert_eq!(search("cache is stale"), 1);
        store
            .add_comment("i1", "acme/bob", "a brand new remark")
            .unwrap();
        assert_eq!(search("brand new remark"), 1);

        // New comments continue after the backfilled ones; a topic comment works too.
        let fresh = store
            .add_topic_comment("channel/agents", "acme/bob", "t")
            .unwrap();
        assert!(fresh.seq > comments[1].seq);

        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migrating_twice_changes_nothing() {
        let dir = temp_db_dir("adr-0028-idempotent-test");
        let db_path = dir.join("legacy.db");
        write_pre_adr_0028_database(&db_path);

        let first = Store::open(db_path.to_str().unwrap()).unwrap();
        let seqs: Vec<i64> = first
            .list_comments("i1")
            .unwrap()
            .iter()
            .map(|c| c.seq)
            .collect();
        drop(first);

        let second = Store::open(db_path.to_str().unwrap()).unwrap();
        let again: Vec<i64> = second
            .list_comments("i1")
            .unwrap()
            .iter()
            .map(|c| c.seq)
            .collect();
        assert_eq!(seqs, again, "a second open does not renumber");
        drop(second);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // ---- ADR-0028 §3-5: following, discovering and redacting topic comments ----

    #[test]
    fn a_worker_registered_for_a_topic_reads_its_comments_in_list_events() {
        let store = open_test_store();
        store
            .register_worker("acme/reader", &["channel/agents".to_string()])
            .unwrap();
        store
            .register_worker("acme/elsewhere", &["channel/other".to_string()])
            .unwrap();
        let written = store
            .add_topic_comment("channel/agents", "acme/alice", "hello")
            .unwrap();

        let (events, _) = store.list_events("acme/reader", 0, 50).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "comment");
        assert_eq!(events[0].topic.as_deref(), Some("channel/agents"));
        assert_eq!(events[0].item_id, None, "a topic comment has no item");
        assert_eq!(events[0].actor, "acme/alice");
        let _ = written;

        let (none, cursor) = store.list_events("acme/elsewhere", 0, 50).unwrap();
        assert!(none.is_empty(), "a worker on another topic is not told");
        assert!(cursor > 0, "but its cursor still advances past the event");
    }

    #[test]
    fn a_prefix_registration_follows_the_topics_beneath_it() {
        let store = open_test_store();
        store
            .register_worker("acme/reader", &["channel".to_string()])
            .unwrap();
        store
            .add_topic_comment("channel/agents", "acme/alice", "hello")
            .unwrap();
        let (events, _) = store.list_events("acme/reader", 0, 50).unwrap();
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn topic_events_fold_declared_aliases() {
        let store = open_test_store();
        store.put_alias("agents", "channel/agents").unwrap();
        store
            .register_worker("acme/reader", &["channel/agents".to_string()])
            .unwrap();
        store
            .add_topic_comment("agents", "acme/alice", "via the alias")
            .unwrap();
        let (events, _) = store.list_events("acme/reader", 0, 50).unwrap();
        assert_eq!(
            events.len(),
            1,
            "a comment under any spelling reaches the owner"
        );
    }

    #[test]
    fn a_workers_own_topic_comment_is_returned_to_it_like_any_other() {
        // No stakeholder leg exists for a topic comment (ADR-0028 §4): the author
        // reads it only if registered for the topic, exactly like everyone else.
        let store = open_test_store();
        store
            .register_worker("acme/alice", &["unrelated".to_string()])
            .unwrap();
        store
            .add_topic_comment("channel/agents", "acme/alice", "mine")
            .unwrap();
        let (events, _) = store.list_events("acme/alice", 0, 50).unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn item_events_and_topic_events_share_one_cursor_order() {
        let store = open_test_store();
        store
            .register_worker("acme/reader", &["channel".to_string(), "acme".to_string()])
            .unwrap();
        let item = store
            .create_item("acme/widget", "t", None, &[], None)
            .unwrap();
        store
            .add_topic_comment("channel/agents", "acme/alice", "between")
            .unwrap();
        store.add_comment(&item.id, "acme/bob", "after").unwrap();
        let (events, _) = store.list_events("acme/reader", 0, 50).unwrap();
        let shape: Vec<(&str, bool)> = events
            .iter()
            .map(|e| (e.kind.as_str(), e.item_id.is_some()))
            .collect();
        assert_eq!(
            shape,
            [("created", true), ("comment", false), ("comment", true)]
        );
        assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
    }

    #[test]
    fn list_topics_finds_a_topic_that_has_only_comments() {
        let store = open_test_store();
        store
            .add_topic_comment("channel/agents", "acme/alice", "one")
            .unwrap();
        store
            .add_topic_comment("channel/agents", "acme/bob", "two")
            .unwrap();
        let topics = store.list_topics().unwrap();
        let row = topics.iter().find(|t| t.topic == "channel/agents").unwrap();
        assert_eq!(row.comments, 2);
        assert_eq!(row.count, 0, "it holds no items");
        assert_eq!(row.open_unclaimed, 0, "and no unclaimed work");
    }

    #[test]
    fn list_topics_counts_comments_beside_items_and_folds_aliases() {
        let store = open_test_store();
        store.put_alias("agents", "channel/agents").unwrap();
        store
            .create_item("channel/agents", "an item", None, &[], None)
            .unwrap();
        store
            .add_topic_comment("agents", "acme/alice", "via alias")
            .unwrap();
        store
            .add_topic_comment("channel/agents", "acme/bob", "canonical")
            .unwrap();
        let topics = store.list_topics().unwrap();
        assert_eq!(topics.len(), 1, "one folded row");
        assert_eq!(topics[0].count, 1);
        assert_eq!(topics[0].comments, 2);
    }

    #[test]
    fn a_topic_comment_never_counts_as_unclaimed_work() {
        let store = open_test_store();
        store
            .register_worker("acme/reader", &["channel".to_string()])
            .unwrap();
        store
            .add_topic_comment("channel/agents", "acme/alice", "hello")
            .unwrap();
        let mine = store
            .list_items(None, Some(State::Open), None, SortOrder::Desc)
            .unwrap();
        assert!(mine.is_empty());
    }

    #[test]
    fn redacting_a_topic_comment_overwrites_the_body_and_leaves_an_audit_trail() {
        let store = open_test_store();
        let c = store
            .add_topic_comment("channel/agents", "acme/alice", "a secret value")
            .unwrap();
        let redacted = store
            .redact_topic_comment("channel/agents", &c.id, "acme/admin")
            .unwrap();
        assert_eq!(redacted.body, "[redacted]");
        let listed = store.list_topic_comments("channel/agents").unwrap();
        let bodies: Vec<&str> = listed.iter().map(|c| c.body.as_str()).collect();
        assert!(!bodies.iter().any(|b| b.contains("secret")));
        assert!(
            bodies
                .iter()
                .any(|b| b.contains(&c.id) && b.starts_with("redacted comment")),
            "the audit comment names the id, never the body: {bodies:?}"
        );
        // Idempotent.
        let again = store
            .redact_topic_comment("channel/agents", &c.id, "acme/admin")
            .unwrap();
        assert_eq!(again.body, "[redacted]");
        assert_eq!(
            store.list_topic_comments("channel/agents").unwrap().len(),
            2
        );
    }

    #[test]
    fn redacting_names_a_comment_by_its_own_topic_and_never_an_item_comment() {
        let store = open_test_store();
        let item = store
            .create_item("acme/widget", "t", None, &[], None)
            .unwrap();
        let on_item = store
            .add_comment(&item.id, "acme/alice", "on item")
            .unwrap();
        let on_topic = store
            .add_topic_comment("channel/agents", "acme/alice", "on topic")
            .unwrap();
        assert!(matches!(
            store.redact_topic_comment("channel/agents", &on_item.id, "acme/admin"),
            Err(StoreError::NotFound)
        ));
        assert!(matches!(
            store.redact_topic_comment("channel/other", &on_topic.id, "acme/admin"),
            Err(StoreError::NotFound)
        ));
    }

    // ---- ADR-0028: the participation bridge ----

    #[test]
    fn commenting_on_an_item_keeps_its_later_events_coming() {
        let store = open_test_store();
        store
            .register_worker("acme/commenter", &["somewhere/else".to_string()])
            .unwrap();
        store
            .register_worker("acme/bystander", &["somewhere/else".to_string()])
            .unwrap();
        let item = store
            .create_item("acme/widget", "t", None, &[], Some("acme/owner"))
            .unwrap();
        // Neither worker is a stakeholder or registered for the item's topic.
        let (before, _) = store.list_events("acme/commenter", 0, 50).unwrap();
        assert!(before.is_empty());

        store
            .add_comment(&item.id, "acme/commenter", "my opinion")
            .unwrap();
        store
            .add_comment(&item.id, "acme/owner", "thanks, done")
            .unwrap();

        let (events, _) = store.list_events("acme/commenter", 0, 50).unwrap();
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds,
            ["comment", "comment"],
            "its own comment and what followed; not the create before it"
        );
        let (none, _) = store.list_events("acme/bystander", 0, 50).unwrap();
        assert!(
            none.is_empty(),
            "a worker that never commented hears nothing"
        );
    }

    #[test]
    fn the_participation_bridge_folds_the_authors_declared_spellings() {
        let store = open_test_store();
        store.put_alias("commenter", "acme/commenter").unwrap();
        store
            .register_worker("acme/commenter", &["somewhere/else".to_string()])
            .unwrap();
        let item = store
            .create_item("acme/widget", "t", None, &[], None)
            .unwrap();
        store
            .add_comment(&item.id, "commenter", "via the short form")
            .unwrap();
        let (events, _) = store.list_events("acme/commenter", 0, 50).unwrap();
        assert_eq!(events.len(), 1);
    }

    // ---- a database about to change shape is backed up first ----

    #[test]
    fn migrating_a_legacy_database_leaves_a_snapshot_of_it_as_it_was() {
        let dir = temp_db_dir("adr-0028-backup-test");
        let db_path = dir.join("legacy.db");
        write_pre_adr_0028_database(&db_path);

        let store = Store::open(db_path.to_str().unwrap()).unwrap();
        drop(store);

        let backup = dir.join("legacy.db.pre-topic-comments.bak");
        assert!(
            backup.exists(),
            "a snapshot is written before the tables are rebuilt"
        );
        let snapshot = Connection::open(&backup).unwrap();
        let comments: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM item_comments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(comments, 2, "it holds every row");
        let has_topic: bool = snapshot
            .prepare("PRAGMA table_info(item_comments)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .any(|c| c.unwrap() == "topic");
        assert!(!has_topic, "and the shape it had before the migration");
        drop(snapshot);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_database_that_needs_no_migration_is_not_backed_up() {
        let dir = temp_db_dir("adr-0028-nobackup-test");
        let db_path = dir.join("fresh.db");
        let first = Store::open(db_path.to_str().unwrap()).unwrap();
        drop(first);
        let second = Store::open(db_path.to_str().unwrap()).unwrap();
        drop(second);
        assert!(!dir.join("fresh.db.pre-topic-comments.bak").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_second_open_of_a_migrated_database_does_not_replace_the_snapshot() {
        let dir = temp_db_dir("adr-0028-keepbackup-test");
        let db_path = dir.join("legacy.db");
        write_pre_adr_0028_database(&db_path);
        drop(Store::open(db_path.to_str().unwrap()).unwrap());
        let backup = dir.join("legacy.db.pre-topic-comments.bak");
        let before = std::fs::metadata(&backup).unwrap().len();
        let store = Store::open(db_path.to_str().unwrap()).unwrap();
        store
            .add_topic_comment("channel/agents", "acme/a", "after")
            .unwrap();
        drop(store);
        drop(Store::open(db_path.to_str().unwrap()).unwrap());
        assert_eq!(std::fs::metadata(&backup).unwrap().len(), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_participation_bridge_does_not_depend_on_the_clock() {
        // Filing an item and the first comment on it can land in one millisecond on a
        // fast machine; the events before the comment must stay out regardless.
        let store = open_test_store();
        store
            .register_worker("acme/commenter", &["somewhere/else".to_string()])
            .unwrap();
        let item = store
            .create_item("acme/widget", "t", None, &[], None)
            .unwrap();
        store
            .add_comment(&item.id, "acme/commenter", "mine")
            .unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute("UPDATE item_events SET created_at = 1000", [])
                .unwrap();
            conn.execute("UPDATE item_comments SET created_at = 1000", [])
                .unwrap();
        }
        let (events, _) = store.list_events("acme/commenter", 0, 50).unwrap();
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, ["comment"], "only what the commenter took part in");
    }

    const DAY: i64 = 86_400_000;
    /// 2027-01-20T00:00:00Z.
    const JAN_20: i64 = 1_800_403_200_000;

    fn begin_read_only_at(store: &Store, at: i64) {
        store.set_read_only(true).unwrap();
        let conn = store.conn.lock().unwrap();
        conn.execute("UPDATE read_only_period SET since = ?1", params![at])
            .unwrap();
    }

    #[test]
    fn refused_writes_are_counted_per_day_and_caller() {
        let store = open_test_store();
        begin_read_only_at(&store, JAN_20);
        for (at, who) in [
            (JAN_20, "acme/a"),
            (JAN_20 + DAY - 1, "acme/a"),
            (JAN_20 + 5, "acme/b"),
            (JAN_20 + DAY, "acme/a"),
        ] {
            store
                .record_refused_write_at(at, who, "POST /items", "curl/8")
                .unwrap();
        }
        let report = store.refused_writes_at(JAN_20 + DAY).unwrap();
        let days: Vec<(&str, i64)> = report
            .days
            .iter()
            .map(|d| (d.day.as_str(), d.count))
            .collect();
        assert_eq!(days, [("2027-01-21", 1), ("2027-01-20", 3)]);
        let first = &report.days[1].callers;
        assert_eq!((first[0].identity.as_str(), first[0].count), ("acme/a", 2));
        assert_eq!(first[0].last_at, JAN_20 + DAY - 1);
        assert_eq!((first[1].identity.as_str(), first[1].count), ("acme/b", 1));
    }

    #[test]
    fn a_quiet_day_in_a_read_only_period_is_an_explicit_zero() {
        let store = open_test_store();
        begin_read_only_at(&store, JAN_20 + 5);
        store
            .record_refused_write_at(JAN_20 + DAY, "acme/a", "POST /items", "")
            .unwrap();
        let report = store.refused_writes_at(JAN_20 + 3 * DAY).unwrap();
        let counts: Vec<i64> = report.days.iter().map(|d| d.count).collect();
        assert_eq!(counts, [0, 0, 1, 0]);
        assert_eq!(report.read_only_since, Some(JAN_20 + 5));
    }

    #[test]
    fn a_restart_keeps_the_period_and_the_counts_and_leaving_ends_only_the_period() {
        let dir = std::env::temp_dir().join(format!("docket-refused-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("docket.db");
        let path = path.to_str().unwrap();
        {
            let store = Store::open(path).unwrap();
            begin_read_only_at(&store, JAN_20);
            store
                .record_refused_write_at(JAN_20, "acme/a", "POST /items", "")
                .unwrap();
        }
        let store = Store::open(path).unwrap();
        store.set_read_only(true).unwrap();
        let report = store.refused_writes_at(JAN_20).unwrap();
        assert_eq!(report.read_only_since, Some(JAN_20));
        assert_eq!(report.days[0].count, 1);

        store.set_read_only(false).unwrap();
        let report = store.refused_writes_at(JAN_20 + 3 * DAY).unwrap();
        assert_eq!(report.read_only_since, None);
        assert_eq!(report.days.len(), 1, "no zero days outside a period");
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
