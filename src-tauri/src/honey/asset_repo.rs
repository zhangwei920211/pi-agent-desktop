use std::path::Path;
use std::sync::Arc;

use rusqlite::OptionalExtension;

use crate::honey::db::HoneyDb;
use crate::honey::error::{Clock, HoneyError, HoneyResult};

/// Document acquisition provenance tier recorded on a registered software asset.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type,
)]
#[serde(rename_all = "snake_case")]
pub enum DocSourceTier {
    Local,
    Official,
    ThirdPartyConfirmed,
    UiaOnly,
}

impl DocSourceTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Official => "official",
            Self::ThirdPartyConfirmed => "third_party_confirmed",
            Self::UiaOnly => "uia_only",
        }
    }

    pub fn parse(raw: &str) -> HoneyResult<Self> {
        match raw {
            "local" => Ok(Self::Local),
            "official" => Ok(Self::Official),
            "third_party_confirmed" => Ok(Self::ThirdPartyConfirmed),
            "uia_only" => Ok(Self::UiaOnly),
            other => Err(HoneyError::Database(format!(
                "unknown doc_source_tier `{other}`"
            ))),
        }
    }
}

/// Initialization lifecycle stage gating access to Honey's 3 execution modes.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type,
)]
#[serde(rename_all = "snake_case")]
pub enum InitStatus {
    Discovered,
    DocsReady,
    Indexed,
    Ready,
}

impl InitStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::DocsReady => "docs_ready",
            Self::Indexed => "indexed",
            Self::Ready => "ready",
        }
    }

    pub fn parse(raw: &str) -> HoneyResult<Self> {
        match raw {
            "discovered" => Ok(Self::Discovered),
            "docs_ready" => Ok(Self::DocsReady),
            "indexed" => Ok(Self::Indexed),
            "ready" => Ok(Self::Ready),
            other => Err(HoneyError::Database(format!("unknown init_status `{other}`"))),
        }
    }
}

/// Hierarchy level inside a software capability tree (`software_assets -> capability_nodes`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type,
)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    RibbonTab,
    Toolbar,
    Menu,
    Group,
    Option,
    SubOption,
    Command,
}

impl NodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RibbonTab => "ribbon_tab",
            Self::Toolbar => "toolbar",
            Self::Menu => "menu",
            Self::Group => "group",
            Self::Option => "option",
            Self::SubOption => "sub_option",
            Self::Command => "command",
        }
    }

    pub fn parse(raw: &str) -> HoneyResult<Self> {
        match raw {
            "ribbon_tab" => Ok(Self::RibbonTab),
            "toolbar" => Ok(Self::Toolbar),
            "menu" => Ok(Self::Menu),
            "group" => Ok(Self::Group),
            "option" => Ok(Self::Option),
            "sub_option" => Ok(Self::SubOption),
            "command" => Ok(Self::Command),
            other => Err(HoneyError::Database(format!("unknown node_kind `{other}`"))),
        }
    }
}

/// Knowledge provenance of a registered capability node.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type,
)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySourceKind {
    Uia,
    Doc,
    Merged,
}

impl CapabilitySourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Uia => "uia",
            Self::Doc => "doc",
            Self::Merged => "merged",
        }
    }

    pub fn parse(raw: &str) -> HoneyResult<Self> {
        match raw {
            "uia" => Ok(Self::Uia),
            "doc" => Ok(Self::Doc),
            "merged" => Ok(Self::Merged),
            other => Err(HoneyError::Database(format!("unknown source_kind `{other}`"))),
        }
    }
}

/// Registered software asset isolated uniquely by `(displayName, version)`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SoftwareAsset {
    pub id: String,
    pub display_name: String,
    pub version: String,
    pub publisher: Option<String>,
    pub install_dir: Option<String>,
    pub executable_path: Option<String>,
    pub practice_dir: Option<String>,
    pub doc_source_tier: DocSourceTier,
    pub doc_source_ref: Option<String>,
    pub init_status: InitStatus,
    pub created_at: String,
    pub updated_at: String,
}

/// Payload for registering or refreshing a target software asset.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RegisterSoftwareInput {
    pub display_name: String,
    pub version: String,
    pub publisher: Option<String>,
    pub install_dir: Option<String>,
    pub executable_path: Option<String>,
    pub doc_source_tier: Option<DocSourceTier>,
    pub doc_source_ref: Option<String>,
}

/// Functional capability entry inside a software asset tree (domain model without SQLite attributes).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityNode {
    pub id: String,
    pub software_id: String,
    pub parent_id: Option<String>,
    pub node_kind: NodeKind,
    pub name: String,
    pub uia_automation_id: Option<String>,
    pub uia_control_type: Option<String>,
    pub uia_path: Option<String>,
    pub shortcut: Option<String>,
    pub description: String,
    pub source_kind: CapabilitySourceKind,
    pub verified_live: bool,
    pub sort_order: i32,
}

/// Input payload for upserting hierarchical capability nodes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityNodeInput {
    pub id: Option<String>,
    pub parent_id: Option<String>,
    pub node_kind: NodeKind,
    pub name: String,
    pub uia_automation_id: Option<String>,
    pub uia_control_type: Option<String>,
    pub uia_path: Option<String>,
    pub shortcut: Option<String>,
    pub description: String,
    pub source_kind: CapabilitySourceKind,
    pub verified_live: bool,
    pub sort_order: i32,
}

/// Result counts returned after transactional capability tree upsert.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct UpsertTreeStats {
    pub upserted_count: u32,
    pub fts_synced: u32,
    pub vec_synced: u32,
}

/// Coverage telemetry quantifying "zero-omission" toolbar/option/sub-option registration.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CoverageStats {
    pub software_id: String,
    pub total_nodes: u32,
    pub top_container_count: u32,
    pub option_count: u32,
    pub sub_option_count: u32,
    pub documented_count: u32,
    pub verified_live_count: u32,
    pub doc_chunk_count: u32,
    pub coverage_ratio: f64,
}

/// Repository managing `software_assets`, `capability_nodes`, and cascade cleanup in `honey.db`.
#[derive(Clone)]
pub struct AssetRepo {
    db: HoneyDb,
    clock: Arc<dyn Clock>,
}

impl AssetRepo {
    pub fn new(db: HoneyDb, clock: Arc<dyn Clock>) -> Self {
        Self { db, clock }
    }

    /// Registers a software version (`UNIQUE(display_name, version)`), returning its asset record.
    pub fn register_software(&self, input: RegisterSoftwareInput) -> HoneyResult<SoftwareAsset> {
        let display_name = input.display_name.trim().to_owned();
        let version = input.version.trim().to_owned();
        if display_name.is_empty() || version.is_empty() {
            return Err(HoneyError::InvalidInput(
                "displayName and version must not be blank".to_owned(),
            ));
        }

        let now_str = self.clock.now_unix_ms().to_string();
        let tier = input.doc_source_tier.unwrap_or(DocSourceTier::Local);

        self.db.with_conn_sync(|conn| {
            let existing_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM software_assets WHERE display_name = ?1 AND version = ?2",
                    rusqlite::params![display_name, version],
                    |row| row.get(0),
                )
                .optional()?;

            let id = match existing_id {
                Some(id) => {
                    conn.execute(
                        "UPDATE software_assets
                         SET publisher = COALESCE(?1, publisher),
                             install_dir = COALESCE(?2, install_dir),
                             executable_path = COALESCE(?3, executable_path),
                             doc_source_tier = ?4,
                             doc_source_ref = COALESCE(?5, doc_source_ref),
                             updated_at = ?6
                         WHERE id = ?7",
                        rusqlite::params![
                            input.publisher,
                            input.install_dir,
                            input.executable_path,
                            tier.as_str(),
                            input.doc_source_ref,
                            now_str,
                            id
                        ],
                    )?;
                    id
                }
                None => {
                    let id = uuid::Uuid::new_v4().to_string();
                    conn.execute(
                        "INSERT INTO software_assets (
                             id, display_name, version, publisher, install_dir,
                             executable_path, practice_dir, doc_source_tier,
                             doc_source_ref, init_status, created_at, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, ?9, ?10, ?11)",
                        rusqlite::params![
                            id,
                            display_name,
                            version,
                            input.publisher,
                            input.install_dir,
                            input.executable_path,
                            tier.as_str(),
                            input.doc_source_ref,
                            InitStatus::Discovered.as_str(),
                            now_str,
                            now_str
                        ],
                    )?;
                    id
                }
            };

            query_software_by_id(conn, &id)
        })
    }

    pub fn get_software(&self, software_id: &str) -> HoneyResult<SoftwareAsset> {
        self.db
            .with_conn_sync(|conn| query_software_by_id(conn, software_id))
    }

    pub fn list_software(&self) -> HoneyResult<Vec<SoftwareAsset>> {
        self.db.with_conn_sync(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, display_name, version, publisher, install_dir, executable_path,
                        practice_dir, doc_source_tier, doc_source_ref, init_status,
                        created_at, updated_at
                 FROM software_assets
                 ORDER BY display_name ASC, version ASC",
            )?;
            let rows = stmt.query_map([], map_software_asset_row)?;
            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            Ok(items)
        })
    }

    /// Validates and persists the user-authorized `可实操目录` (`practice_dir`).
    pub fn set_practice_dir(&self, software_id: &str, dir_path: &str) -> HoneyResult<SoftwareAsset> {
        let trimmed = dir_path.trim();
        if trimmed.is_empty() {
            return Err(HoneyError::InvalidInput(
                "practice directory path must not be blank".to_owned(),
            ));
        }
        let target = Path::new(trimmed);
        if !target.is_dir() {
            return Err(HoneyError::InvalidInput(format!(
                "practice directory does not exist or is not a directory: {}",
                target.display()
            )));
        }

        let canonical = target
            .canonicalize()
            .unwrap_or_else(|_| target.to_path_buf());
        let canonical_str = dunce::simplified(&canonical).to_string_lossy().into_owned();
        let now_str = self.clock.now_unix_ms().to_string();

        self.db.with_conn_sync(|conn| {
            let changed = conn.execute(
                "UPDATE software_assets SET practice_dir = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![canonical_str, now_str, software_id],
            )?;
            if changed == 0 {
                return Err(HoneyError::InvalidInput(format!(
                    "software asset `{software_id}` not found"
                )));
            }
            query_software_by_id(conn, software_id)
        })
    }

    /// Updates `init_status` for an existing registered software asset.
    pub fn set_init_status(&self, software_id: &str, status: InitStatus) -> HoneyResult<SoftwareAsset> {
        let now_str = self.clock.now_unix_ms().to_string();
        self.db.with_conn_sync(|conn| {
            let changed = conn.execute(
                "UPDATE software_assets SET init_status = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![status.as_str(), now_str, software_id],
            )?;
            if changed == 0 {
                return Err(HoneyError::InvalidInput(format!(
                    "software asset `{software_id}` not found"
                )));
            }
            query_software_by_id(conn, software_id)
        })
    }

    /// Deletes one software version and cascade-cleans its chunks, vectors, FTS entries, and nodes.
    pub fn delete_software(&self, software_id: &str) -> HoneyResult<()> {
        let mut conn_result = Ok(());
        self.db.with_conn_sync(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM doc_chunks_vec WHERE software_id = ?1",
                [software_id],
            )?;
            tx.execute(
                "DELETE FROM doc_chunks_fts WHERE software_id = ?1",
                [software_id],
            )?;
            tx.execute(
                "DELETE FROM capability_nodes_vec WHERE software_id = ?1",
                [software_id],
            )?;
            tx.execute(
                "DELETE FROM capability_nodes_fts WHERE software_id = ?1",
                [software_id],
            )?;
            let deleted = tx.execute("DELETE FROM software_assets WHERE id = ?1", [software_id])?;
            if deleted == 0 {
                conn_result = Err(HoneyError::InvalidInput(format!(
                    "software asset `{software_id}` not found"
                )));
                return Ok(());
            }
            tx.commit()?;
            Ok(())
        })?;
        conn_result
    }
}

pub(crate) fn query_software_by_id(
    conn: &rusqlite::Connection,
    software_id: &str,
) -> HoneyResult<SoftwareAsset> {
    conn.query_row(
        "SELECT id, display_name, version, publisher, install_dir, executable_path,
                practice_dir, doc_source_tier, doc_source_ref, init_status,
                created_at, updated_at
         FROM software_assets
         WHERE id = ?1",
        [software_id],
        map_software_asset_row,
    )
    .optional()?
    .ok_or_else(|| HoneyError::InvalidInput(format!("software asset `{software_id}` not found")))
}

fn map_software_asset_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SoftwareAsset> {
    let tier_raw: String = row.get(7)?;
    let status_raw: String = row.get(9)?;
    let tier = DocSourceTier::parse(&tier_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            7,
            rusqlite::types::Type::Text,
            Box::new(err),
        )
    })?;
    let init_status = InitStatus::parse(&status_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            9,
            rusqlite::types::Type::Text,
            Box::new(err),
        )
    })?;

    Ok(SoftwareAsset {
        id: row.get(0)?,
        display_name: row.get(1)?,
        version: row.get(2)?,
        publisher: row.get(3)?,
        install_dir: row.get(4)?,
        executable_path: row.get(5)?,
        practice_dir: row.get(6)?,
        doc_source_tier: tier,
        doc_source_ref: row.get(8)?,
        init_status,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::honey::error::FixedClock;

    #[test]
    fn registers_distinct_versions_sets_practice_dir_and_cascades_cleanly() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let db = match HoneyDb::open_in_memory(clock.as_ref()) {
            Ok(db) => db,
            Err(err) => panic!("open_in_memory failed: {err}"),
        };
        let repo = AssetRepo::new(db.clone(), clock);

        let cad2020 = match repo.register_software(RegisterSoftwareInput {
            display_name: "AutoCAD".to_owned(),
            version: "2020".to_owned(),
            publisher: Some("Autodesk".to_owned()),
            install_dir: Some(r"C:\Program Files\Autodesk\AutoCAD 2020".to_owned()),
            executable_path: None,
            doc_source_tier: Some(DocSourceTier::Local),
            doc_source_ref: None,
        }) {
            Ok(asset) => asset,
            Err(err) => panic!("register AutoCAD 2020 failed: {err}"),
        };

        let cad2024 = match repo.register_software(RegisterSoftwareInput {
            display_name: "AutoCAD".to_owned(),
            version: "2024".to_owned(),
            publisher: Some("Autodesk".to_owned()),
            install_dir: Some(r"C:\Program Files\Autodesk\AutoCAD 2024".to_owned()),
            executable_path: None,
            doc_source_tier: Some(DocSourceTier::Local),
            doc_source_ref: None,
        }) {
            Ok(asset) => asset,
            Err(err) => panic!("register AutoCAD 2024 failed: {err}"),
        };

        assert_ne!(cad2020.id, cad2024.id);

        // Blank practice dir fails closed.
        assert!(matches!(
            repo.set_practice_dir(&cad2020.id, "   "),
            Err(HoneyError::InvalidInput(_))
        ));

        let practice = dir.path().join("practice");
        if let Err(err) = std::fs::create_dir_all(&practice) {
            panic!("mkdir failed: {err}");
        }
        let practice_str = practice.to_string_lossy().into_owned();
        let updated = match repo.set_practice_dir(&cad2020.id, &practice_str) {
            Ok(asset) => asset,
            Err(err) => panic!("set_practice_dir failed: {err}"),
        };
        assert!(updated.practice_dir.is_some());

        // Attach child rows to both versions, delete 2020, and verify 2024 stays intact.
        let seed_res = db.with_conn_sync(|conn| {
            conn.execute(
                "INSERT INTO capability_nodes (
                     id, software_id, parent_id, node_kind, name, description, source_kind
                 ) VALUES ('n-2020', ?1, NULL, 'command', 'PLINE', '2020 polyline', 'doc')",
                [&cad2020.id],
            )?;
            conn.execute(
                "INSERT INTO capability_nodes (
                     id, software_id, parent_id, node_kind, name, description, source_kind
                 ) VALUES ('n-2024', ?1, NULL, 'command', 'PLINE', '2024 polyline', 'doc')",
                [&cad2024.id],
            )?;
            Ok(())
        });
        assert_eq!(seed_res, Ok(()));

        assert_eq!(repo.delete_software(&cad2020.id), Ok(()));
        let remaining_nodes: HoneyResult<i64> = db.with_conn_sync(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM capability_nodes WHERE software_id = ?1",
                [&cad2020.id],
                |row| row.get(0),
            )
            .map_err(Into::into)
        });
        assert_eq!(remaining_nodes, Ok(0));

        let cad2024_nodes: HoneyResult<i64> = db.with_conn_sync(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM capability_nodes WHERE software_id = ?1",
                [&cad2024.id],
                |row| row.get(0),
            )
            .map_err(Into::into)
        });
        assert_eq!(cad2024_nodes, Ok(1));
    }
}
