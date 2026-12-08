use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};

use rusqlite::{Connection, Transaction};

use crate::honey::error::{Clock, HoneyError, HoneyResult};

static SQLITE_VEC_INIT: Once = Once::new();

type SqliteExtensionInitFn = unsafe extern "C" fn(
    *mut rusqlite::ffi::sqlite3,
    *mut *mut std::os::raw::c_char,
    *const rusqlite::ffi::sqlite3_api_routines,
) -> std::os::raw::c_int;

/// Registers the statically linked `sqlite-vec` extension once per process.
pub fn ensure_sqlite_vec_registered() {
    SQLITE_VEC_INIT.call_once(|| {
        // SAFETY: `sqlite3_vec_init` is the C-ABI entrypoint exported by `sqlite-vec`
        // for `libsqlite3-sys`. Converting its item pointer to SQLite's extension init
        // callback signature and registering it once before opening connections makes
        // `vec0` and `vec_*` functions available to every SQLite connection safely.
        unsafe {
            let init_fn: SqliteExtensionInitFn =
                std::mem::transmute::<*const (), SqliteExtensionInitFn>(
                    sqlite_vec::sqlite3_vec_init as *const (),
                );
            rusqlite::ffi::sqlite3_auto_extension(Some(init_fn));
        }
    });
}

/// Versioned SQL schema migration descriptor.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Baseline M0/M1 migrations establishing schema tracking and fixed asset registry tables.
pub const BASELINE_MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "001_foundation_baseline",
        sql: r#"
            CREATE TABLE IF NOT EXISTS honey_meta (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );
        "#,
    },
    Migration {
        version: 2,
        name: "002_m1_asset_registry",
        sql: r#"
            CREATE TABLE IF NOT EXISTS software_assets (
                id TEXT PRIMARY KEY,
                display_name TEXT NOT NULL,
                version TEXT NOT NULL,
                publisher TEXT,
                install_dir TEXT,
                executable_path TEXT,
                practice_dir TEXT,
                doc_source_tier TEXT NOT NULL,
                doc_source_ref TEXT,
                init_status TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE(display_name, version)
            );

            CREATE TABLE IF NOT EXISTS capability_nodes (
                id TEXT PRIMARY KEY,
                software_id TEXT NOT NULL REFERENCES software_assets(id) ON DELETE CASCADE,
                parent_id TEXT REFERENCES capability_nodes(id) ON DELETE CASCADE,
                node_kind TEXT NOT NULL,
                name TEXT NOT NULL,
                uia_automation_id TEXT,
                uia_control_type TEXT,
                uia_path TEXT,
                shortcut TEXT,
                description TEXT NOT NULL DEFAULT '',
                source_kind TEXT NOT NULL,
                verified_live INTEGER NOT NULL DEFAULT 0,
                sort_order INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_capability_nodes_software
                ON capability_nodes(software_id);
            CREATE INDEX IF NOT EXISTS idx_capability_nodes_parent
                ON capability_nodes(parent_id);

            CREATE VIRTUAL TABLE IF NOT EXISTS capability_nodes_fts USING fts5(
                node_id UNINDEXED,
                software_id UNINDEXED,
                name,
                uia_path,
                description
            );

            CREATE TABLE IF NOT EXISTS doc_chunks (
                id TEXT PRIMARY KEY,
                software_id TEXT NOT NULL REFERENCES software_assets(id) ON DELETE CASCADE,
                source_file TEXT NOT NULL,
                section_path TEXT NOT NULL DEFAULT '',
                chunk_index INTEGER NOT NULL,
                content TEXT NOT NULL,
                content_hash TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_doc_chunks_software
                ON doc_chunks(software_id);
            CREATE INDEX IF NOT EXISTS idx_doc_chunks_hash
                ON doc_chunks(software_id, content_hash);

            CREATE VIRTUAL TABLE IF NOT EXISTS doc_chunks_fts USING fts5(
                chunk_id UNINDEXED,
                software_id UNINDEXED,
                section_path,
                content
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS doc_chunks_vec USING vec0(
                chunk_id TEXT PRIMARY KEY,
                software_id TEXT PARTITION KEY,
                embedding float[384]
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS capability_nodes_vec USING vec0(
                node_id TEXT PRIMARY KEY,
                software_id TEXT PARTITION KEY,
                embedding float[384]
            );
        "#,
    },
    Migration {
        version: 3,
        name: "003_m3_workflows",
        sql: r#"
            CREATE TABLE IF NOT EXISTS workflows (
                id               TEXT PRIMARY KEY,
                software_id      TEXT NOT NULL REFERENCES software_assets(id),
                name             TEXT NOT NULL,
                description      TEXT NOT NULL DEFAULT '',
                region_lock_json TEXT NOT NULL,
                revision         INTEGER NOT NULL DEFAULT 1,
                status           TEXT NOT NULL,
                created_at       TEXT NOT NULL,
                updated_at       TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS workflow_steps (
                id                  TEXT PRIMARY KEY,
                workflow_id         TEXT NOT NULL REFERENCES workflows(id) ON DELETE CASCADE,
                step_index          INTEGER NOT NULL,
                summary_title       TEXT NOT NULL,
                capability_node_id  TEXT REFERENCES capability_nodes(id),
                action_kind         TEXT NOT NULL,
                action_payload_json TEXT NOT NULL,
                before_screenshot   TEXT,
                after_screenshot    TEXT,
                confirm_required    INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_workflows_software_status
                ON workflows(software_id, status);

            CREATE INDEX IF NOT EXISTS idx_workflow_steps_workflow_order
                ON workflow_steps(workflow_id, step_index);
        "#,
    },
];

/// Thread-safe handle to Honey's SQLite (`WAL + FTS5 + sqlite-vec`) database.
#[derive(Clone)]
pub struct HoneyDb {
    conn: Arc<Mutex<Connection>>,
    db_path: Option<PathBuf>,
}

impl HoneyDb {
    /// Opens or initializes `<honey_dir>/honey.db` along with `captures/` and `docs_cache/`.
    pub fn open(honey_dir: &Path, clock: &dyn Clock) -> HoneyResult<Self> {
        std::fs::create_dir_all(honey_dir)?;
        std::fs::create_dir_all(honey_dir.join("captures"))?;
        std::fs::create_dir_all(honey_dir.join("docs_cache"))?;

        ensure_sqlite_vec_registered();
        let db_path = honey_dir.join("honey.db");
        let mut conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA recursive_triggers = ON;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )?;

        apply_migrations(&mut conn, clock, BASELINE_MIGRATIONS)?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path: Some(db_path),
        })
    }

    /// Opens an isolated in-memory Honey database with `foreign_keys = ON` and baseline schema.
    pub fn open_in_memory(clock: &dyn Clock) -> HoneyResult<Self> {
        ensure_sqlite_vec_registered();
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA recursive_triggers = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        apply_migrations(&mut conn, clock, BASELINE_MIGRATIONS)?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path: None,
        })
    }

    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// Applies additional monotonic migrations idempotently inside transactions.
    pub fn apply_migrations(&self, clock: &dyn Clock, migrations: &[Migration]) -> HoneyResult<Vec<i64>> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|err| HoneyError::Database(format!("database mutex poisoned: {err}")))?;
        apply_migrations(&mut guard, clock, migrations)
    }

    /// Runs a read or short synchronous operation on the guarded SQLite connection.
    pub fn with_conn_sync<T, F>(&self, op: F) -> HoneyResult<T>
    where
        F: FnOnce(&Connection) -> HoneyResult<T>,
    {
        let guard = self
            .conn
            .lock()
            .map_err(|err| HoneyError::Database(format!("database mutex poisoned: {err}")))?;
        op(&guard)
    }

    /// Executes an operation against the SQLite connection on Tokio's blocking pool.
    pub async fn with_conn<T, F>(&self, op: F) -> HoneyResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> HoneyResult<T> + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|err| HoneyError::Database(format!("database mutex poisoned: {err}")))?;
            op(&guard)
        })
        .await
        .map_err(|err| HoneyError::Internal(format!("blocking database task failed: {err}")))?
    }

    /// Executes a transactional write on Tokio's blocking pool with automatic rollback on error.
    pub async fn with_tx<T, F>(&self, op: F) -> HoneyResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> HoneyResult<T> + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|err| HoneyError::Database(format!("database mutex poisoned: {err}")))?;
            let tx = guard.transaction()?;
            let result = op(&tx)?;
            tx.commit()?;
            Ok(result)
        })
        .await
        .map_err(|err| {
            HoneyError::Internal(format!("blocking database transaction failed: {err}"))
        })?
    }

    /// Lists all applied schema migration versions in ascending order.
    pub fn applied_migration_versions(&self) -> HoneyResult<Vec<i64>> {
        self.with_conn_sync(|conn| {
            let mut stmt =
                conn.prepare("SELECT version FROM schema_migrations ORDER BY version ASC")?;
            let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
            let mut versions = Vec::new();
            for row in rows {
                versions.push(row?);
            }
            Ok(versions)
        })
    }
}

/// Converts a slice of little-endian `f32` vector components into a raw `sqlite-vec` BLOB.
pub fn f32_slice_to_le_bytes(values: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(std::mem::size_of_val(values));
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn apply_migrations(
    conn: &mut Connection,
    clock: &dyn Clock,
    migrations: &[Migration],
) -> HoneyResult<Vec<i64>> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version INTEGER PRIMARY KEY,
             name TEXT NOT NULL,
             applied_at_ms INTEGER NOT NULL
         );",
    )?;

    let mut applied_versions = Vec::new();
    let mut current_max = 0_i64;
    {
        let mut stmt = conn.prepare("SELECT version FROM schema_migrations ORDER BY version ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
        for row in rows {
            let version = row?;
            current_max = current_max.max(version);
            applied_versions.push(version);
        }
    }

    let mut newly_applied = Vec::new();
    let mut prev_declared = 0_i64;
    for migration in migrations {
        if migration.version <= prev_declared {
            return Err(HoneyError::Database(format!(
                "non-monotonic migration version {} after {}",
                migration.version, prev_declared
            )));
        }
        prev_declared = migration.version;

        if applied_versions.contains(&migration.version) {
            continue;
        }
        if migration.version <= current_max {
            return Err(HoneyError::Database(format!(
                "cannot insert historical migration version {} below applied max {}",
                migration.version, current_max
            )));
        }

        let tx = conn.transaction()?;
        tx.execute_batch(migration.sql)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![migration.version, migration.name, clock.now_unix_ms()],
        )?;
        tx.commit()?;

        current_max = migration.version;
        applied_versions.push(migration.version);
        newly_applied.push(migration.version);
    }

    Ok(newly_applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::honey::error::FixedClock;

    #[test]
    fn tempdir_db_enables_wal_foreign_keys_dirs_and_idempotent_migrations() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => panic!("tempdir creation failed: {err}"),
        };
        let clock = FixedClock::new(1_700_000_000_123);
        let honey_dir = dir.path().join("honey");

        let db = match HoneyDb::open(&honey_dir, &clock) {
            Ok(db) => db,
            Err(err) => panic!("HoneyDb::open failed: {err}"),
        };

        assert!(honey_dir.join("honey.db").is_file());
        assert!(honey_dir.join("captures").is_dir());
        assert!(honey_dir.join("docs_cache").is_dir());

        let check = db.with_conn_sync(|conn| {
            let journal: String =
                conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
            let fk: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
            Ok((journal, fk))
        });
        assert_eq!(check, Ok(("wal".to_owned(), 1)));
        assert_eq!(db.applied_migration_versions(), Ok(vec![1, 2, 3]));

        // Re-opening must keep existing migrations untouched (idempotent).
        drop(db);
        let reopened = match HoneyDb::open(&honey_dir, &clock) {
            Ok(db) => db,
            Err(err) => panic!("HoneyDb::open reopen failed: {err}"),
        };
        assert_eq!(reopened.applied_migration_versions(), Ok(vec![1, 2, 3]));
    }

    #[test]
    fn foreign_key_constraint_rejects_orphan_child_row() {
        let clock = FixedClock::new(1000);
        let db = match HoneyDb::open_in_memory(&clock) {
            Ok(db) => db,
            Err(err) => panic!("open_in_memory failed: {err}"),
        };

        let result = db.with_conn_sync(|conn| {
            conn.execute_batch(
                "CREATE TABLE parents (id INTEGER PRIMARY KEY);
                 CREATE TABLE children (
                     id INTEGER PRIMARY KEY,
                     parent_id INTEGER NOT NULL REFERENCES parents(id) ON DELETE CASCADE
                 );",
            )?;
            conn.execute("INSERT INTO children (id, parent_id) VALUES (1, 999)", [])?;
            Ok(())
        });

        assert!(matches!(result, Err(HoneyError::Database(_))));
    }

    #[test]
    fn fts5_virtual_table_supports_match_queries() {
        let clock = FixedClock::new(1000);
        let db = match HoneyDb::open_in_memory(&clock) {
            Ok(db) => db,
            Err(err) => panic!("open_in_memory failed: {err}"),
        };

        let matched = db.with_conn_sync(|conn| {
            conn.execute_batch(
                "CREATE VIRTUAL TABLE docs_fts USING fts5(title, body);
                 INSERT INTO docs_fts (title, body) VALUES ('PLINE', 'Creates a 2D polyline in AutoCAD');
                 INSERT INTO docs_fts (title, body) VALUES ('LAYER', 'Manages layers and properties');",
            )?;
            let mut stmt = conn.prepare(
                "SELECT title FROM docs_fts WHERE docs_fts MATCH 'PLINE' ORDER BY bm25(docs_fts)",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut titles = Vec::new();
            for row in rows {
                titles.push(row?);
            }
            Ok(titles)
        });

        assert_eq!(matched, Ok(vec!["PLINE".to_owned()]));
    }

    #[test]
    fn sqlite_vec_extension_supports_vec_version_and_knn_queries() {
        let clock = FixedClock::new(1000);
        let db = match HoneyDb::open_in_memory(&clock) {
            Ok(db) => db,
            Err(err) => panic!("open_in_memory failed: {err}"),
        };

        let outcome = db.with_conn_sync(|conn| {
            let version: String = conn.query_row("SELECT vec_version()", [], |row| row.get(0))?;
            conn.execute_batch(
                "CREATE VIRTUAL TABLE test_vecs USING vec0(embedding float[4]);",
            )?;

            let vectors: &[(i64, [f32; 4])] = &[
                (1, [1.0, 0.0, 0.0, 0.0]),
                (2, [0.0, 1.0, 0.0, 0.0]),
                (3, [0.9, 0.1, 0.0, 0.0]),
            ];
            for (id, vec) in vectors {
                conn.execute(
                    "INSERT INTO test_vecs (rowid, embedding) VALUES (?1, ?2)",
                    rusqlite::params![id, f32_slice_to_le_bytes(vec)],
                )?;
            }

            let query = f32_slice_to_le_bytes(&[1.0, 0.0, 0.0, 0.0]);
            let mut stmt = conn.prepare(
                "SELECT rowid, distance FROM test_vecs WHERE embedding MATCH ?1 AND k = 2 ORDER BY distance ASC",
            )?;
            let rows = stmt.query_map([query], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
            })?;
            let mut hits = Vec::new();
            for row in rows {
                hits.push(row?);
            }
            Ok((version, hits))
        });

        match outcome {
            Ok((version, hits)) => {
                assert!(!version.trim().is_empty());
                assert_eq!(hits.len(), 2);
                assert_eq!(hits[0].0, 1);
                assert_eq!(hits[1].0, 3);
                assert!(hits[0].1 <= hits[1].1);
            }
            Err(err) => panic!("sqlite-vec query failed: {err}"),
        }
    }

    #[tokio::test]
    async fn async_spawn_blocking_with_conn_and_with_tx_commit_and_rollback() {
        let clock = FixedClock::new(2000);
        let db = match HoneyDb::open_in_memory(&clock) {
            Ok(db) => db,
            Err(err) => panic!("open_in_memory failed: {err}"),
        };

        let committed = db
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO honey_meta (key, value, updated_at_ms) VALUES ('mode', 'ready', 2000)",
                    [],
                )?;
                Ok(())
            })
            .await;
        assert_eq!(committed, Ok(()));

        let aborted: HoneyResult<()> = db
            .with_tx(|tx| {
                tx.execute(
                    "UPDATE honey_meta SET value = 'corrupted' WHERE key = 'mode'",
                    [],
                )?;
                Err(HoneyError::InvalidInput("simulated rollback".to_owned()))
            })
            .await;
        assert!(matches!(aborted, Err(HoneyError::InvalidInput(_))));

        let value = db
            .with_conn(|conn| {
                let val: String = conn.query_row(
                    "SELECT value FROM honey_meta WHERE key = 'mode'",
                    [],
                    |row| row.get(0),
                )?;
                Ok(val)
            })
            .await;
        assert_eq!(value, Ok("ready".to_owned()));
    }
}
