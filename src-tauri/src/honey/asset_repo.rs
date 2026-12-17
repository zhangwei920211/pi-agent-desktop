use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

use rusqlite::OptionalExtension;

use crate::honey::db::{f32_slice_to_le_bytes, HoneyDb};
use crate::honey::embedder::Embedder;
use crate::honey::error::{Clock, HoneyError, HoneyResult};
use crate::honey::hybrid_search::{
    reciprocal_rank_fusion, sanitize_fts5_query, DEFAULT_RRF_K, MAX_VECTOR_L2_DISTANCE,
};

/// Document acquisition provenance tier recorded on a registered software asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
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
            other => Err(HoneyError::Database(format!(
                "unknown init_status `{other}`"
            ))),
        }
    }
}

/// Hierarchy level inside a software capability tree (`software_assets -> capability_nodes`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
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
            other => Err(HoneyError::Database(format!(
                "unknown source_kind `{other}`"
            ))),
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

/// Hybrid capability search result pairing [`CapabilityNode`] with optional RRF, FTS5, and vector scores.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitySearchHit {
    pub node: CapabilityNode,
    pub rrf_score: f64,
    pub fts_rank: Option<u32>,
    pub vec_rank: Option<u32>,
    pub vec_distance: Option<f64>,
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
        let install_dir = input
            .install_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty());
        let executable_path = input
            .executable_path
            .as_deref()
            .map(str::trim)
            .filter(|exe| !exe.is_empty());
        if display_name.is_empty() || version.is_empty() {
            return Err(HoneyError::InvalidInput(
                "displayName and version must not be blank".to_owned(),
            ));
        }

        let now_str = self.clock.now_unix_ms().to_string();
        let tier = input.doc_source_tier.unwrap_or(DocSourceTier::Local);

        self.db.with_conn_sync(|conn| {
            let existing = conn
                .query_row(
                    "SELECT id, install_dir, executable_path FROM software_assets WHERE display_name = ?1 AND version = ?2",
                    rusqlite::params![display_name, version],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Option<String>>(2)?)),
                )
                .optional()?;

            let id = match existing {
                Some((id, dir, exe)) => {
                    use super::software_scan::install_key;
                    if let (Some(old), Some(new)) = (
                        install_key(dir.as_deref(), exe.as_deref()),
                        install_key(install_dir, executable_path),
                    ) {
                        if old != new {
                            return Err(HoneyError::InvalidInput("different installation path: choose a distinct display name".into()));
                        }
                    }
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
                            install_dir,
                            executable_path,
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
                            install_dir,
                            executable_path,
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
    pub fn set_practice_dir(
        &self,
        software_id: &str,
        dir_path: &str,
    ) -> HoneyResult<SoftwareAsset> {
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
    pub fn set_init_status(
        &self,
        software_id: &str,
        status: InitStatus,
    ) -> HoneyResult<SoftwareAsset> {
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
        let base = self.db.db_path().and_then(std::path::Path::parent);
        self.db
            .with_conn_sync(|conn| super::software_bundle::clear(conn, base, software_id))
    }

    /// Transactionally upserts a capability hierarchy (topologically ordered) and syncs FTS5 + `vec0` indices.
    pub async fn upsert_capability_tree(
        &self,
        embedder: Arc<dyn Embedder>,
        software_id: &str,
        nodes: Vec<CapabilityNodeInput>,
    ) -> HoneyResult<UpsertTreeStats> {
        let sid = software_id.trim().to_owned();
        if sid.is_empty() {
            return Err(HoneyError::InvalidInput(
                "softwareId must not be blank".to_owned(),
            ));
        }

        if nodes.is_empty() {
            let sid_check = sid.clone();
            self.db
                .with_conn(move |conn| {
                    query_software_by_id(conn, &sid_check)?;
                    Ok(())
                })
                .await?;
            return Ok(UpsertTreeStats {
                upserted_count: 0,
                fts_synced: 0,
                vec_synced: 0,
            });
        }

        let ordered = topological_order_nodes(nodes)?;
        let batch_ids: HashSet<String> = ordered.iter().map(|(id, _)| id.clone()).collect();
        let embed_inputs: Vec<String> = ordered
            .iter()
            .map(|(_, node)| {
                format!(
                    "{}\n{}\n{}",
                    node.name.trim(),
                    node.uia_path.as_deref().unwrap_or("").trim(),
                    node.description.trim()
                )
            })
            .collect();

        let embeddings = tokio::task::spawn_blocking(move || embedder.embed_texts(&embed_inputs))
            .await
            .map_err(|err| HoneyError::Internal(format!("capability embedding failed: {err}")))??;

        if embeddings.len() != ordered.len() {
            return Err(HoneyError::Internal(format!(
                "capability embedding count ({}) mismatch with node count ({})",
                embeddings.len(),
                ordered.len()
            )));
        }

        let now_str = self.clock.now_unix_ms().to_string();
        let sid_tx = sid.clone();
        self.db
            .with_tx(move |tx| {
                query_software_by_id(tx, &sid_tx)?;

                for (_, node) in &ordered {
                    if let Some(pid) = node.parent_id.as_deref().filter(|s| !batch_ids.contains(*s)) {
                        let existing_parent: Option<String> = tx
                            .query_row(
                                "SELECT id FROM capability_nodes WHERE id = ?1 AND software_id = ?2",
                                rusqlite::params![pid, sid_tx],
                                |row| row.get(0),
                            )
                            .optional()?;
                        if existing_parent.is_none() {
                            return Err(HoneyError::InvalidInput(format!(
                                "capability node parent_id `{pid}` not found in software `{sid_tx}`"
                            )));
                        }
                    }
                }

                let mut upserted_count = 0_u32;
                let mut fts_synced = 0_u32;
                let mut vec_synced = 0_u32;

                for ((node_id, node), vec) in ordered.into_iter().zip(embeddings) {
                    let owner: Option<String> = tx
                        .query_row(
                            "SELECT software_id FROM capability_nodes WHERE id = ?1",
                            [&node_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if let Some(existing_sid) = owner {
                        if existing_sid != sid_tx {
                            return Err(HoneyError::InvalidInput(format!(
                                "capability node id `{node_id}` already belongs to software `{existing_sid}`"
                            )));
                        }
                    }

                    let name = node.name.trim().to_owned();
                    let uia_path = node.uia_path.as_deref().unwrap_or("").trim().to_owned();
                    let description = node.description.trim().to_owned();
                    let verified_flag = if node.verified_live { 1_i64 } else { 0_i64 };

                    tx.execute(
                        "INSERT INTO capability_nodes (
                             id, software_id, parent_id, node_kind, name,
                             uia_automation_id, uia_control_type, uia_path, shortcut,
                             description, source_kind, verified_live, sort_order
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                         ON CONFLICT(id) DO UPDATE SET
                             parent_id = excluded.parent_id,
                             node_kind = excluded.node_kind,
                             name = excluded.name,
                             uia_automation_id = excluded.uia_automation_id,
                             uia_control_type = excluded.uia_control_type,
                             uia_path = excluded.uia_path,
                             shortcut = excluded.shortcut,
                             description = excluded.description,
                             source_kind = excluded.source_kind,
                             verified_live = excluded.verified_live,
                             sort_order = excluded.sort_order",
                        rusqlite::params![
                            node_id,
                            sid_tx,
                            node.parent_id,
                            node.node_kind.as_str(),
                            name,
                            node.uia_automation_id,
                            node.uia_control_type,
                            if uia_path.is_empty() {
                                None::<String>
                            } else {
                                Some(uia_path.clone())
                            },
                            node.shortcut,
                            description,
                            node.source_kind.as_str(),
                            verified_flag,
                            node.sort_order
                        ],
                    )?;

                    tx.execute("DELETE FROM capability_nodes_fts WHERE node_id = ?1", [&node_id])?;
                    tx.execute(
                        "INSERT INTO capability_nodes_fts (node_id, software_id, name, uia_path, description)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        rusqlite::params![node_id, sid_tx, name, uia_path, description],
                    )?;
                    fts_synced = fts_synced.saturating_add(1);

                    tx.execute("DELETE FROM capability_nodes_vec WHERE node_id = ?1", [&node_id])?;
                    tx.execute(
                        "INSERT INTO capability_nodes_vec (node_id, software_id, embedding)
                         VALUES (?1, ?2, ?3)",
                        rusqlite::params![node_id, sid_tx, f32_slice_to_le_bytes(&vec)],
                    )?;
                    vec_synced = vec_synced.saturating_add(1);
                    upserted_count = upserted_count.saturating_add(1);
                }

                tx.execute(
                    "UPDATE software_assets SET updated_at = ?1 WHERE id = ?2",
                    rusqlite::params![now_str, sid_tx],
                )?;

                Ok(UpsertTreeStats {
                    upserted_count,
                    fts_synced,
                    vec_synced,
                })
            })
            .await
    }

    /// Queries capabilities for a software version by optional parent filter and/or hybrid RRF search.
    pub async fn query_capabilities(
        &self,
        embedder: Arc<dyn Embedder>,
        software_id: &str,
        query: Option<&str>,
        parent_id: Option<&str>,
        top_k: u32,
    ) -> HoneyResult<Vec<CapabilitySearchHit>> {
        let sid = software_id.trim().to_owned();
        if sid.is_empty() {
            return Err(HoneyError::InvalidInput(
                "softwareId must not be blank".to_owned(),
            ));
        }
        if top_k == 0 {
            return Ok(Vec::new());
        }

        let parent_filter = parent_id.map(|p| p.trim().to_owned());
        let query_trimmed = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_owned);
        let limit = usize::try_from(top_k).unwrap_or(20).clamp(1, 200);

        let Some(query_text) = query_trimmed else {
            return self
                .db
                .with_conn(move |conn| {
                    query_software_by_id(conn, &sid)?;
                    list_capability_nodes(conn, &sid, parent_filter.as_deref(), limit)
                })
                .await;
        };

        let check_sid = sid.clone();
        let node_count: i64 = self
            .db
            .with_conn(move |conn| {
                query_software_by_id(conn, &check_sid)?;
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM capability_nodes WHERE software_id = ?1",
                    [&check_sid],
                    |row| row.get(0),
                )?;
                Ok(count)
            })
            .await?;

        if node_count == 0 {
            return Ok(Vec::new());
        }

        let embed_q = query_text.clone();
        let query_vec = tokio::task::spawn_blocking(move || embedder.embed_query(&embed_q))
            .await
            .map_err(|err| {
                HoneyError::Internal(format!("capability query embed failed: {err}"))
            })??;
        let query_blob = f32_slice_to_le_bytes(&query_vec);
        let candidate_limit = i64::try_from((limit * 4).clamp(20, 120)).unwrap_or(60);
        let fts_expr = sanitize_fts5_query(&query_text);

        self.db
            .with_conn(move |conn| {
                let mut fts_ids = Vec::new();
                let mut fts_rank_map = HashMap::new();
                if let Some(expr) = fts_expr {
                    let mut stmt = conn.prepare(
                        "SELECT node_id
                         FROM capability_nodes_fts
                         WHERE capability_nodes_fts MATCH ?1 AND software_id = ?2
                         ORDER BY bm25(capability_nodes_fts) ASC
                         LIMIT ?3",
                    )?;
                    let rows = stmt
                        .query_map(rusqlite::params![expr, sid, candidate_limit], |row| {
                            row.get::<_, String>(0)
                        })?;
                    for (idx, row) in rows.enumerate() {
                        let id = row?;
                        fts_rank_map.insert(id.clone(), u32::try_from(idx + 1).unwrap_or(u32::MAX));
                        fts_ids.push(id);
                    }
                }

                let mut vec_stmt = conn.prepare(
                    "SELECT node_id, distance
                     FROM capability_nodes_vec
                     WHERE software_id = ?1 AND embedding MATCH ?2 AND k = ?3
                     ORDER BY distance ASC",
                )?;
                let vec_rows = vec_stmt
                    .query_map(rusqlite::params![sid, query_blob, candidate_limit], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
                    })?;

                let mut vec_ids = Vec::new();
                let mut vec_rank_map = HashMap::new();
                let mut vec_dist_map = HashMap::new();
                for row in vec_rows {
                    let (id, distance) = row?;
                    if distance <= MAX_VECTOR_L2_DISTANCE {
                        let rank = u32::try_from(vec_ids.len() + 1).unwrap_or(u32::MAX);
                        vec_rank_map.insert(id.clone(), rank);
                        vec_dist_map.insert(id.clone(), distance);
                        vec_ids.push(id);
                    }
                }

                if fts_ids.is_empty() && vec_ids.is_empty() {
                    return Ok(Vec::new());
                }

                let fused = reciprocal_rank_fusion(&[fts_ids, vec_ids], DEFAULT_RRF_K);
                let mut hits = Vec::new();
                for (node_id, rrf_score) in fused {
                    let Some(node) = query_capability_node_by_id(conn, &sid, &node_id)? else {
                        continue;
                    };
                    if let Some(ref pf) = parent_filter {
                        let matches_parent = if pf.is_empty() {
                            node.parent_id.is_none()
                        } else {
                            node.parent_id.as_deref() == Some(pf.as_str())
                        };
                        if !matches_parent {
                            continue;
                        }
                    }
                    hits.push(CapabilitySearchHit {
                        fts_rank: fts_rank_map.get(&node_id).copied(),
                        vec_rank: vec_rank_map.get(&node_id).copied(),
                        vec_distance: vec_dist_map.get(&node_id).copied(),
                        node,
                        rrf_score,
                    });
                    if hits.len() >= limit {
                        break;
                    }
                }
                Ok(hits)
            })
            .await
    }

    /// Computes capability node counts across hierarchy levels and documentation coverage ratio.
    pub fn get_software_coverage_stats(&self, software_id: &str) -> HoneyResult<CoverageStats> {
        let sid = software_id.trim().to_owned();
        if sid.is_empty() {
            return Err(HoneyError::InvalidInput(
                "softwareId must not be blank".to_owned(),
            ));
        }

        self.db.with_conn_sync(|conn| {
            query_software_by_id(conn, &sid)?;
            let (
                total_nodes,
                top_container_count,
                option_count,
                sub_option_count,
                documented_count,
                verified_live_count,
            ): (i64, i64, i64, i64, i64, i64) = conn.query_row(
                "SELECT
                     COUNT(*),
                     COALESCE(SUM(CASE WHEN node_kind IN ('ribbon_tab', 'toolbar', 'menu', 'group') THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN node_kind IN ('option', 'command') THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN node_kind = 'sub_option' THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN TRIM(description) != '' THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN verified_live != 0 THEN 1 ELSE 0 END), 0)
                 FROM capability_nodes
                 WHERE software_id = ?1",
                [&sid],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )?;

            let doc_chunk_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM doc_chunks WHERE software_id = ?1",
                [&sid],
                |row| row.get(0),
            )?;

            let total_u32 = u32::try_from(total_nodes.max(0)).unwrap_or(u32::MAX);
            let documented_u32 = u32::try_from(documented_count.max(0)).unwrap_or(u32::MAX);
            let coverage_ratio = if total_u32 == 0 {
                0.0
            } else {
                f64::from(documented_u32) / f64::from(total_u32)
            };

            Ok(CoverageStats {
                software_id: sid,
                total_nodes: total_u32,
                top_container_count: u32::try_from(top_container_count.max(0)).unwrap_or(u32::MAX),
                option_count: u32::try_from(option_count.max(0)).unwrap_or(u32::MAX),
                sub_option_count: u32::try_from(sub_option_count.max(0)).unwrap_or(u32::MAX),
                documented_count: documented_u32,
                verified_live_count: u32::try_from(verified_live_count.max(0)).unwrap_or(u32::MAX),
                doc_chunk_count: u32::try_from(doc_chunk_count.max(0)).unwrap_or(u32::MAX),
                coverage_ratio,
            })
        })
    }
}

fn topological_order_nodes(
    inputs: Vec<CapabilityNodeInput>,
) -> HoneyResult<Vec<(String, CapabilityNodeInput)>> {
    let mut prepared: Vec<(String, CapabilityNodeInput)> = Vec::with_capacity(inputs.len());
    let mut id_to_idx: HashMap<String, usize> = HashMap::with_capacity(inputs.len());

    for mut item in inputs {
        if item.name.trim().is_empty() {
            return Err(HoneyError::InvalidInput(
                "capability node name must not be blank".to_owned(),
            ));
        }
        item.parent_id = item
            .parent_id
            .take()
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty());

        let node_id = item
            .id
            .take()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        if item.parent_id.as_deref() == Some(node_id.as_str()) {
            return Err(HoneyError::InvalidInput(format!(
                "capability node `{node_id}` cannot reference itself as parent_id"
            )));
        }

        let idx = prepared.len();
        if id_to_idx.insert(node_id.clone(), idx).is_some() {
            return Err(HoneyError::InvalidInput(format!(
                "duplicate capability node id `{node_id}` in upsert batch"
            )));
        }
        prepared.push((node_id, item));
    }

    let n = prepared.len();
    let mut in_degree = vec![0_usize; n];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (idx, (_, item)) in prepared.iter().enumerate() {
        if let Some(ref pid) = item.parent_id {
            if let Some(&parent_idx) = id_to_idx.get(pid) {
                in_degree[idx] = 1;
                children[parent_idx].push(idx);
            }
        }
    }

    let mut queue = VecDeque::new();
    for (idx, deg) in in_degree.iter().enumerate() {
        if *deg == 0 {
            queue.push_back(idx);
        }
    }

    let mut order = Vec::with_capacity(n);
    while let Some(idx) = queue.pop_front() {
        order.push(idx);
        for &child_idx in &children[idx] {
            in_degree[child_idx] = in_degree[child_idx].saturating_sub(1);
            if in_degree[child_idx] == 0 {
                queue.push_back(child_idx);
            }
        }
    }

    if order.len() != n {
        return Err(HoneyError::InvalidInput(
            "cycle detected in capability tree parent_id hierarchy".to_owned(),
        ));
    }

    let mut slots: Vec<Option<(String, CapabilityNodeInput)>> =
        prepared.into_iter().map(Some).collect();
    let mut ordered = Vec::with_capacity(n);
    for idx in order {
        if let Some(entry) = slots.get_mut(idx).and_then(Option::take) {
            ordered.push(entry);
        }
    }
    Ok(ordered)
}

fn list_capability_nodes(
    conn: &rusqlite::Connection,
    software_id: &str,
    parent_filter: Option<&str>,
    limit: usize,
) -> HoneyResult<Vec<CapabilitySearchHit>> {
    let limit_i64 = i64::try_from(limit).unwrap_or(50);
    let mut nodes = Vec::new();
    match parent_filter {
        None => {
            let mut stmt = conn.prepare(
                "SELECT id, software_id, parent_id, node_kind, name,
                        uia_automation_id, uia_control_type, uia_path, shortcut,
                        description, source_kind, verified_live, sort_order
                 FROM capability_nodes
                 WHERE software_id = ?1
                 ORDER BY sort_order ASC, name ASC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![software_id, limit_i64],
                map_capability_node_row,
            )?;
            for row in rows {
                nodes.push(row?);
            }
        }
        Some("") => {
            let mut stmt = conn.prepare(
                "SELECT id, software_id, parent_id, node_kind, name,
                        uia_automation_id, uia_control_type, uia_path, shortcut,
                        description, source_kind, verified_live, sort_order
                 FROM capability_nodes
                 WHERE software_id = ?1 AND parent_id IS NULL
                 ORDER BY sort_order ASC, name ASC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![software_id, limit_i64],
                map_capability_node_row,
            )?;
            for row in rows {
                nodes.push(row?);
            }
        }
        Some(pid) => {
            let mut stmt = conn.prepare(
                "SELECT id, software_id, parent_id, node_kind, name,
                        uia_automation_id, uia_control_type, uia_path, shortcut,
                        description, source_kind, verified_live, sort_order
                 FROM capability_nodes
                 WHERE software_id = ?1 AND parent_id = ?2
                 ORDER BY sort_order ASC, name ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![software_id, pid, limit_i64],
                map_capability_node_row,
            )?;
            for row in rows {
                nodes.push(row?);
            }
        }
    }

    Ok(nodes
        .into_iter()
        .map(|node| CapabilitySearchHit {
            node,
            rrf_score: 0.0,
            fts_rank: None,
            vec_rank: None,
            vec_distance: None,
        })
        .collect())
}

pub(crate) fn query_capability_node_by_id(
    conn: &rusqlite::Connection,
    software_id: &str,
    node_id: &str,
) -> HoneyResult<Option<CapabilityNode>> {
    conn.query_row(
        "SELECT id, software_id, parent_id, node_kind, name,
                uia_automation_id, uia_control_type, uia_path, shortcut,
                description, source_kind, verified_live, sort_order
         FROM capability_nodes
         WHERE id = ?1 AND software_id = ?2",
        rusqlite::params![node_id, software_id],
        map_capability_node_row,
    )
    .optional()
    .map_err(Into::into)
}

fn map_capability_node_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CapabilityNode> {
    let kind_raw: String = row.get(3)?;
    let source_raw: String = row.get(10)?;
    let verified_int: i64 = row.get(11)?;

    let node_kind = NodeKind::parse(&kind_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let source_kind = CapabilitySourceKind::parse(&source_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, Box::new(err))
    })?;

    Ok(CapabilityNode {
        id: row.get(0)?,
        software_id: row.get(1)?,
        parent_id: row.get(2)?,
        node_kind,
        name: row.get(4)?,
        uia_automation_id: row.get(5)?,
        uia_control_type: row.get(6)?,
        uia_path: row.get(7)?,
        shortcut: row.get(8)?,
        description: row.get(9)?,
        source_kind,
        verified_live: verified_int != 0,
        sort_order: row.get(12)?,
    })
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
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let init_status = InitStatus::parse(&status_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(err))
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

    #[tokio::test]
    async fn upserts_4_level_tree_queries_hybrid_reports_coverage_and_isolates_versions_on_delete()
    {
        use crate::honey::embedder::DeterministicMockEmbedder;
        use crate::honey::hybrid_search::{ingest_local_docs, search_doc_chunks};

        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let db = HoneyDb::open_in_memory(clock.as_ref()).expect("in-memory db");
        let repo = AssetRepo::new(db.clone(), clock);
        let embedder = DeterministicMockEmbedder::arc();

        let cad2020 = repo
            .register_software(RegisterSoftwareInput {
                display_name: "AutoCAD".to_owned(),
                version: "2020".to_owned(),
                publisher: Some("Autodesk".to_owned()),
                install_dir: None,
                executable_path: None,
                doc_source_tier: Some(DocSourceTier::Local),
                doc_source_ref: None,
            })
            .expect("register 2020");

        let cad2024 = repo
            .register_software(RegisterSoftwareInput {
                display_name: "AutoCAD".to_owned(),
                version: "2024".to_owned(),
                publisher: Some("Autodesk".to_owned()),
                install_dir: None,
                executable_path: None,
                doc_source_tier: Some(DocSourceTier::Local),
                doc_source_ref: None,
            })
            .expect("register 2024");

        // Deliberately submit children BEFORE parents to validate topological ordering.
        let nodes_2024 = vec![
            CapabilityNodeInput {
                id: Some("2024-sub-arc".to_owned()),
                parent_id: Some("2024-opt-pline".to_owned()),
                node_kind: NodeKind::SubOption,
                name: "Arc Mode".to_owned(),
                uia_automation_id: Some("PlineArc".to_owned()),
                uia_control_type: Some("MenuItem".to_owned()),
                uia_path: Some("Ribbon/Home/Draw/Polyline/Arc".to_owned()),
                shortcut: Some("A".to_owned()),
                description: "Switches polyline segment drawing to arc vertices".to_owned(),
                source_kind: CapabilitySourceKind::Merged,
                verified_live: true,
                sort_order: 3,
            },
            CapabilityNodeInput {
                id: Some("2024-opt-pline".to_owned()),
                parent_id: Some("2024-grp-draw".to_owned()),
                node_kind: NodeKind::Option,
                name: "Polyline".to_owned(),
                uia_automation_id: Some("ID_Pline".to_owned()),
                uia_control_type: Some("SplitButton".to_owned()),
                uia_path: Some("Ribbon/Home/Draw/Polyline".to_owned()),
                shortcut: Some("PLINE".to_owned()),
                description: "Creates connected 2D polyline segments".to_owned(),
                source_kind: CapabilitySourceKind::Merged,
                verified_live: true,
                sort_order: 2,
            },
            CapabilityNodeInput {
                id: Some("2024-grp-draw".to_owned()),
                parent_id: Some("2024-tab-home".to_owned()),
                node_kind: NodeKind::Group,
                name: "Draw".to_owned(),
                uia_automation_id: Some("PanelDraw".to_owned()),
                uia_control_type: Some("Group".to_owned()),
                uia_path: Some("Ribbon/Home/Draw".to_owned()),
                shortcut: None,
                description: String::new(),
                source_kind: CapabilitySourceKind::Uia,
                verified_live: true,
                sort_order: 1,
            },
            CapabilityNodeInput {
                id: Some("2024-tab-home".to_owned()),
                parent_id: None,
                node_kind: NodeKind::RibbonTab,
                name: "Home".to_owned(),
                uia_automation_id: Some("TabHome".to_owned()),
                uia_control_type: Some("TabItem".to_owned()),
                uia_path: Some("Ribbon/Home".to_owned()),
                shortcut: None,
                description: "Primary drafting ribbon tab".to_owned(),
                source_kind: CapabilitySourceKind::Uia,
                verified_live: true,
                sort_order: 0,
            },
        ];

        let stats_2024 = repo
            .upsert_capability_tree(Arc::clone(&embedder), &cad2024.id, nodes_2024)
            .await
            .expect("upsert 2024 tree");
        assert_eq!(
            stats_2024,
            UpsertTreeStats {
                upserted_count: 4,
                fts_synced: 4,
                vec_synced: 4,
            }
        );

        let stats_2020 = repo
            .upsert_capability_tree(
                Arc::clone(&embedder),
                &cad2020.id,
                vec![CapabilityNodeInput {
                    id: Some("2020-cmd-line".to_owned()),
                    parent_id: None,
                    node_kind: NodeKind::Command,
                    name: "Legacy Line".to_owned(),
                    uia_automation_id: None,
                    uia_control_type: None,
                    uia_path: None,
                    shortcut: Some("LINE".to_owned()),
                    description: "2020 straight segment".to_owned(),
                    source_kind: CapabilitySourceKind::Doc,
                    verified_live: false,
                    sort_order: 0,
                }],
            )
            .await
            .expect("upsert 2020 tree");
        assert_eq!(stats_2020.upserted_count, 1);

        // Ingest local docs on both versions to test doc_chunk_count & delete isolation.
        let doc20 = dir.path().join("2020.md");
        let doc24 = dir.path().join("2024.md");
        std::fs::write(&doc20, "# Legacy\nLINE draws straight segments.\n").expect("write doc20");
        std::fs::write(&doc24, "# Polyline\nPLINE draws connected segments.\n")
            .expect("write doc24");
        ingest_local_docs(
            &db,
            Arc::clone(&embedder),
            &cad2020.id,
            &[doc20.to_string_lossy().into_owned()],
        )
        .await
        .expect("ingest 2020");
        ingest_local_docs(
            &db,
            Arc::clone(&embedder),
            &cad2024.id,
            &[doc24.to_string_lossy().into_owned()],
        )
        .await
        .expect("ingest 2024");

        // Verify hybrid capability query + parent filtering.
        let hits = repo
            .query_capabilities(
                Arc::clone(&embedder),
                &cad2024.id,
                Some("connected polyline segments"),
                None,
                5,
            )
            .await
            .expect("query capabilities");
        assert!(
            !hits.is_empty() && hits.iter().any(|h| h.node.id == "2024-opt-pline"),
            "expected Polyline hit: {hits:?}"
        );

        let direct_children = repo
            .query_capabilities(
                Arc::clone(&embedder),
                &cad2024.id,
                None,
                Some("2024-opt-pline"),
                10,
            )
            .await
            .expect("list children");
        assert_eq!(direct_children.len(), 1);
        assert_eq!(direct_children[0].node.id, "2024-sub-arc");

        // Verify coverage stats (`Home` + `Draw` = 2 containers, `Polyline` = 1 option, `Arc Mode` = 1 sub-option, 3/4 documented = 0.75).
        let cov = repo
            .get_software_coverage_stats(&cad2024.id)
            .expect("coverage stats");
        assert_eq!(cov.total_nodes, 4);
        assert_eq!(cov.top_container_count, 2);
        assert_eq!(cov.option_count, 1);
        assert_eq!(cov.sub_option_count, 1);
        assert_eq!(cov.documented_count, 3);
        assert_eq!(cov.verified_live_count, 4);
        assert_eq!(cov.doc_chunk_count, 1);
        assert!((cov.coverage_ratio - 0.75).abs() < 1e-6);

        // Delete AutoCAD 2020 and verify AutoCAD 2024 capabilities, chunks, FTS, and vec stay intact.
        repo.delete_software(&cad2020.id).expect("delete 2020");
        let after_2020: i64 = db
            .with_conn_sync(|conn| {
                let c1: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM capability_nodes_vec WHERE software_id = ?1",
                    [&cad2020.id],
                    |row| row.get(0),
                )?;
                let c2: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM doc_chunks_vec WHERE software_id = ?1",
                    [&cad2020.id],
                    |row| row.get(0),
                )?;
                Ok(c1 + c2)
            })
            .expect("check 2020 cleanup");
        assert_eq!(after_2020, 0);

        let retained_cap = repo
            .query_capabilities(
                Arc::clone(&embedder),
                &cad2024.id,
                Some("Polyline"),
                None,
                5,
            )
            .await
            .expect("query 2024 capability after 2020 delete");
        assert!(!retained_cap.is_empty());

        let retained_doc = search_doc_chunks(&db, embedder, &cad2024.id, "PLINE", 5)
            .await
            .expect("search 2024 doc after 2020 delete");
        assert!(!retained_doc.is_empty());
    }
}
