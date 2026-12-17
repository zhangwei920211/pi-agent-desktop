use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::path::Path;
use std::sync::Arc;

use crate::honey::asset_repo::query_software_by_id;
use crate::honey::db::{f32_slice_to_le_bytes, HoneyDb};
use crate::honey::doc_parser::{parse_document_file, ParsedDocChunk};
use crate::honey::embedder::Embedder;
use crate::honey::error::{HoneyError, HoneyResult};

/// Default Reciprocal Rank Fusion smoothing constant (`k = 60`).
pub const DEFAULT_RRF_K: f64 = 60.0;

/// Maximum Euclidean L2 distance on unit-normalized vectors allowed as a relevant vector hit.
///
/// For unit vectors: `d^2 = 2 * (1 - cos)`. `1.28` corresponds to `cos >= ~0.18`,
/// preserving semantic paraphrases while discarding orthogonal negative controls (~`1.414`).
pub const MAX_VECTOR_L2_DISTANCE: f64 = 1.28;

/// Summary telemetry produced after parsing, embedding, and indexing local or fetched documentation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct IngestDocsStats {
    pub software_id: String,
    pub files_processed: u32,
    pub chunks_indexed: u32,
    pub skipped_files: u32,
}

/// Hybrid FTS5 + `sqlite-vec` documentation search hit fused with Reciprocal Rank Fusion.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct DocSearchHit {
    pub chunk_id: String,
    pub software_id: String,
    pub source_file: String,
    pub section_path: String,
    pub chunk_index: i32,
    pub content: String,
    pub rrf_score: f64,
    pub fts_rank: Option<u32>,
    pub vec_rank: Option<u32>,
    pub vec_distance: Option<f64>,
}

/// Combines multiple ranked candidate lists using Reciprocal Rank Fusion (`1 / (k + rank)`).
pub fn reciprocal_rank_fusion<T: Eq + Hash + Clone>(
    ranked_lists: &[Vec<T>],
    k: f64,
) -> Vec<(T, f64)> {
    let smoothing = if k.is_finite() && k > 0.0 {
        k
    } else {
        DEFAULT_RRF_K
    };

    let mut scores: HashMap<T, (f64, usize)> = HashMap::new();
    let mut seq = 0_usize;

    for list in ranked_lists {
        let mut seen_in_list = HashSet::new();
        for (idx, item) in list.iter().enumerate() {
            if !seen_in_list.insert(item.clone()) {
                continue;
            }
            let contrib = 1.0 / (smoothing + (idx as f64) + 1.0);
            let entry = scores.entry(item.clone()).or_insert_with(|| {
                let first = seq;
                seq += 1;
                (0.0, first)
            });
            entry.0 += contrib;
        }
    }

    let mut combined: Vec<(T, f64, usize)> = scores
        .into_iter()
        .map(|(item, (score, first_pos))| (item, score, first_pos))
        .collect();

    combined.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.2.cmp(&b.2)));

    combined
        .into_iter()
        .map(|(item, score, _)| (item, score))
        .collect()
}

/// Sanitizes arbitrary user text into a safe FTS5 `MATCH` query expression with quoted terms.
pub fn sanitize_fts5_query(raw: &str) -> Option<String> {
    let mut all_tokens = Vec::new();
    let mut current = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            current.push(ch);
        } else if !current.is_empty() {
            all_tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        all_tokens.push(current);
    }

    if all_tokens.is_empty() {
        return None;
    }

    let meaningful: Vec<String> = all_tokens
        .iter()
        .filter(|tok| {
            let lower = tok.to_ascii_lowercase();
            let has_non_ascii = !tok.is_ascii();
            (has_non_ascii || tok.len() >= 2) && !is_fts_stopword(&lower)
        })
        .cloned()
        .collect();

    let selected = if meaningful.is_empty() {
        all_tokens
    } else {
        meaningful
    };

    let mut deduped = Vec::new();
    let mut seen = HashSet::new();
    for tok in selected {
        let key = tok.to_ascii_lowercase();
        if seen.insert(key) {
            deduped.push(format!("\"{}\"", tok.replace('"', "\"\"")));
        }
    }

    if deduped.is_empty() {
        None
    } else {
        Some(deduped.join(" OR "))
    }
}

fn is_fts_stopword(lower: &str) -> bool {
    matches!(
        lower,
        "a" | "an"
            | "the"
            | "to"
            | "of"
            | "in"
            | "on"
            | "for"
            | "with"
            | "and"
            | "or"
            | "not"
            | "near"
            | "is"
            | "are"
            | "was"
            | "be"
            | "how"
            | "what"
            | "when"
            | "where"
            | "why"
            | "do"
            | "does"
            | "can"
            | "use"
            | "using"
            | "via"
            | "from"
            | "by"
            | "this"
            | "that"
            | "it"
    )
}

/// Parses, embeds, and transactionally indexes local documentation files for one software version.
pub async fn ingest_local_docs(
    db: &HoneyDb,
    embedder: Arc<dyn Embedder>,
    software_id: &str,
    file_paths: &[String],
) -> HoneyResult<IngestDocsStats> {
    let software_id_trimmed = software_id.trim().to_owned();
    if software_id_trimmed.is_empty() {
        return Err(HoneyError::InvalidInput(
            "softwareId must not be blank".to_owned(),
        ));
    }

    let check_id = software_id_trimmed.clone();
    db.with_conn(move |conn| {
        query_software_by_id(conn, &check_id)?;
        Ok(())
    })
    .await?;

    if file_paths.is_empty() {
        return Ok(IngestDocsStats {
            software_id: software_id_trimmed,
            files_processed: 0,
            chunks_indexed: 0,
            skipped_files: 0,
        });
    }

    let paths_owned = file_paths.to_vec();
    let parsed_groups: Vec<(String, Vec<ParsedDocChunk>)> =
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(paths_owned.len());
            for raw_path in paths_owned {
                let trimmed = raw_path.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let path = Path::new(trimmed);
                let chunks = parse_document_file(path)?;
                let label = chunks
                    .first()
                    .map(|c| c.source_file.clone())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                out.push((label, chunks));
            }
            Ok::<Vec<(String, Vec<ParsedDocChunk>)>, HoneyError>(out)
        })
        .await
        .map_err(|err| HoneyError::Internal(format!("doc parse worker failed: {err}")))??;

    ingest_parsed_chunk_groups(db, embedder, &software_id_trimmed, parsed_groups).await
}

/// Embeds and transactionally indexes already-parsed document chunk groups (shared by local and web ingestion).
pub(crate) async fn ingest_parsed_chunk_groups(
    db: &HoneyDb,
    embedder: Arc<dyn Embedder>,
    software_id: &str,
    parsed_groups: Vec<(String, Vec<ParsedDocChunk>)>,
) -> HoneyResult<IngestDocsStats> {
    let software_id_owned = software_id.trim().to_owned();
    if software_id_owned.is_empty() {
        return Err(HoneyError::InvalidInput(
            "softwareId must not be blank".to_owned(),
        ));
    }

    let files_processed = u32::try_from(parsed_groups.len()).unwrap_or(u32::MAX);
    let mut skipped_files = 0_u32;
    let mut all_chunks = Vec::new();
    let mut replaced_sources = Vec::new();

    for (source_label, chunks) in parsed_groups {
        replaced_sources.push(source_label);
        if chunks.is_empty() {
            skipped_files = skipped_files.saturating_add(1);
        } else {
            all_chunks.extend(chunks);
        }
    }

    let embed_inputs: Vec<String> = all_chunks
        .iter()
        .map(|chunk| {
            if chunk.section_path.is_empty() {
                chunk.content.clone()
            } else {
                format!("{}\n{}", chunk.section_path, chunk.content)
            }
        })
        .collect();

    let embeddings = if embed_inputs.is_empty() {
        Vec::new()
    } else {
        tokio::task::spawn_blocking(move || embedder.embed_texts(&embed_inputs))
            .await
            .map_err(|err| HoneyError::Internal(format!("embedding task failed: {err}")))??
    };

    if embeddings.len() != all_chunks.len() {
        return Err(HoneyError::Internal(format!(
            "embedding count ({}) did not match chunk count ({})",
            embeddings.len(),
            all_chunks.len()
        )));
    }

    let chunks_indexed = u32::try_from(all_chunks.len()).unwrap_or(u32::MAX);
    let sid_tx = software_id_owned.clone();

    db.with_tx(move |tx| {
        query_software_by_id(tx, &sid_tx)?;

        for source_file in &replaced_sources {
            let mut old_stmt = tx
                .prepare("SELECT id FROM doc_chunks WHERE software_id = ?1 AND source_file = ?2")?;
            let old_ids: Vec<String> = old_stmt
                .query_map(rusqlite::params![sid_tx, source_file], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(old_stmt);

            for old_id in &old_ids {
                tx.execute("DELETE FROM doc_chunks_vec WHERE chunk_id = ?1", [old_id])?;
                tx.execute("DELETE FROM doc_chunks_fts WHERE chunk_id = ?1", [old_id])?;
            }
            tx.execute(
                "DELETE FROM doc_chunks WHERE software_id = ?1 AND source_file = ?2",
                rusqlite::params![sid_tx, source_file],
            )?;
        }

        for (chunk, vec) in all_chunks.into_iter().zip(embeddings) {
            let chunk_id = uuid::Uuid::new_v4().to_string();
            let blob = f32_slice_to_le_bytes(&vec);
            tx.execute(
                "INSERT INTO doc_chunks
                 (id, software_id, source_file, section_path, chunk_index, content, content_hash,
                  doc_category, source_tier, adoption_status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'manual', 'unknown', 'pending')",
                rusqlite::params![
                    chunk_id,
                    sid_tx,
                    chunk.source_file,
                    chunk.section_path,
                    chunk.chunk_index,
                    chunk.content,
                    chunk.content_hash
                ],
            )?;
            tx.execute(
                "INSERT INTO doc_chunks_fts (chunk_id, software_id, section_path, content)
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![chunk_id, sid_tx, chunk.section_path, chunk.content],
            )?;
            tx.execute(
                "INSERT INTO doc_chunks_vec (chunk_id, software_id, embedding)
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![chunk_id, sid_tx, blob],
            )?;
        }

        Ok(())
    })
    .await?;

    Ok(IngestDocsStats {
        software_id: software_id_owned,
        files_processed,
        chunks_indexed,
        skipped_files,
    })
}

/// Searches indexed documentation for one software version using FTS5 BM25 + `sqlite-vec` KNN + RRF (`k = 60`).
pub async fn search_doc_chunks(
    db: &HoneyDb,
    embedder: Arc<dyn Embedder>,
    software_id: &str,
    query: &str,
    top_k: u32,
) -> HoneyResult<Vec<DocSearchHit>> {
    let sid = software_id.trim().to_owned();
    if sid.is_empty() {
        return Err(HoneyError::InvalidInput(
            "softwareId must not be blank".to_owned(),
        ));
    }
    let query_trimmed = query.trim().to_owned();
    if query_trimmed.is_empty() || top_k == 0 {
        return Ok(Vec::new());
    }

    let check_sid = sid.clone();
    let chunk_count: i64 = db
        .with_conn(move |conn| {
            query_software_by_id(conn, &check_sid)?;
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM doc_chunks WHERE software_id = ?1",
                [&check_sid],
                |row| row.get(0),
            )?;
            Ok(count)
        })
        .await?;

    if chunk_count == 0 {
        return Ok(Vec::new());
    }

    let embed_query_text = query_trimmed.clone();
    let query_vec = tokio::task::spawn_blocking(move || embedder.embed_query(&embed_query_text))
        .await
        .map_err(|err| HoneyError::Internal(format!("query embedding task failed: {err}")))??;
    let query_blob = f32_slice_to_le_bytes(&query_vec);

    let limit = usize::try_from(top_k).unwrap_or(10).clamp(1, 50);
    let candidate_limit = i64::try_from((limit * 4).clamp(20, 100)).unwrap_or(50);
    let fts_expr = sanitize_fts5_query(&query_trimmed);

    db.with_conn(move |conn| {
        let mut fts_ids = Vec::new();
        let mut fts_rank_map: HashMap<String, u32> = HashMap::new();
        if let Some(expr) = fts_expr {
            let mut stmt = conn.prepare(
                "SELECT chunk_id
                 FROM doc_chunks_fts
                 WHERE doc_chunks_fts MATCH ?1 AND software_id = ?2
                 ORDER BY bm25(doc_chunks_fts) ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(rusqlite::params![expr, sid, candidate_limit], |row| {
                row.get::<_, String>(0)
            })?;
            for (idx, row) in rows.enumerate() {
                let id = row?;
                fts_rank_map.insert(id.clone(), u32::try_from(idx + 1).unwrap_or(u32::MAX));
                fts_ids.push(id);
            }
        }

        let mut vec_stmt = conn.prepare(
            "SELECT chunk_id, distance
             FROM doc_chunks_vec
             WHERE software_id = ?1 AND embedding MATCH ?2 AND k = ?3
             ORDER BY distance ASC",
        )?;
        let vec_rows = vec_stmt
            .query_map(rusqlite::params![sid, query_blob, candidate_limit], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
            })?;

        let mut vec_ids = Vec::new();
        let mut vec_rank_map: HashMap<String, u32> = HashMap::new();
        let mut vec_dist_map: HashMap<String, f64> = HashMap::new();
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
        for (chunk_id, rrf_score) in fused.into_iter().take(limit) {
            let (source_file, section_path, chunk_index, content): (String, String, i32, String) =
                conn.query_row(
                    "SELECT source_file, section_path, chunk_index, content
                 FROM doc_chunks
                 WHERE id = ?1 AND software_id = ?2",
                    rusqlite::params![chunk_id, sid],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;
            hits.push(DocSearchHit {
                fts_rank: fts_rank_map.get(&chunk_id).copied(),
                vec_rank: vec_rank_map.get(&chunk_id).copied(),
                vec_distance: vec_dist_map.get(&chunk_id).copied(),
                chunk_id,
                software_id: sid.clone(),
                source_file,
                section_path,
                chunk_index,
                content,
                rrf_score,
            });
        }

        Ok(hits)
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::honey::asset_repo::{AssetRepo, RegisterSoftwareInput};
    use crate::honey::embedder::DeterministicMockEmbedder;
    use crate::honey::error::FixedClock;

    fn make_test_env() -> (tempfile::TempDir, HoneyDb, AssetRepo, Arc<dyn Embedder>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let db = HoneyDb::open_in_memory(clock.as_ref()).expect("in-memory db");
        let repo = AssetRepo::new(db.clone(), clock);
        let embedder = DeterministicMockEmbedder::arc();
        (dir, db, repo, embedder)
    }

    #[test]
    fn rrf_merges_ranked_lists_and_boosts_items_present_in_both_sources() {
        let lexical = vec![
            "chunk-a".to_owned(),
            "chunk-b".to_owned(),
            "chunk-c".to_owned(),
        ];
        let semantic = vec![
            "chunk-b".to_owned(),
            "chunk-d".to_owned(),
            "chunk-a".to_owned(),
        ];
        let fused = reciprocal_rank_fusion(&[lexical, semantic], DEFAULT_RRF_K);

        assert_eq!(fused[0].0, "chunk-b");
        assert_eq!(fused[1].0, "chunk-a");
        assert!(fused[0].1 > fused[2].1);
        assert!(sanitize_fts5_query("PLINE (\"foo\" OR NOT bar)*")
            .expect("sanitized")
            .contains("\"PLINE\""));
        assert!(sanitize_fts5_query("   --- () * ").is_none());
    }

    #[tokio::test]
    async fn hybrid_search_hits_exact_keyword_paraphrase_rejects_noise_and_isolates_versions() {
        let (dir, db, repo, embedder) = make_test_env();

        let acad2020 = repo
            .register_software(RegisterSoftwareInput {
                display_name: "AutoCAD".to_owned(),
                version: "2020".to_owned(),
                publisher: None,
                install_dir: None,
                executable_path: None,
                doc_source_tier: None,
                doc_source_ref: None,
            })
            .expect("register acad 2020");

        let acad2024 = repo
            .register_software(RegisterSoftwareInput {
                display_name: "AutoCAD".to_owned(),
                version: "2024".to_owned(),
                publisher: None,
                install_dir: None,
                executable_path: None,
                doc_source_tier: None,
                doc_source_ref: None,
            })
            .expect("register acad 2024");

        let doc_2020 = dir.path().join("acad_2020_draw.md");
        fs::write(
            &doc_2020,
            "# Draw\n\n## Polyline\nRun PLINE to create a connected sequence of line and arc segments.\n\n## Printing\nUse PLOT to configure paper size and plotter margins.\n",
        )
        .expect("write 2020 doc");

        let doc_2024 = dir.path().join("acad_2024_3d.md");
        fs::write(
            &doc_2024,
            "# Solid Modeling\n\n## Extrude\nEXTRUDE sweeps a closed profile into a 3D solid height.\n",
        )
        .expect("write 2024 doc");

        let stats_2020 = ingest_local_docs(
            &db,
            Arc::clone(&embedder),
            &acad2020.id,
            &[doc_2020.to_string_lossy().into_owned()],
        )
        .await
        .expect("ingest 2020");
        assert_eq!(stats_2020.files_processed, 1);
        assert!(stats_2020.chunks_indexed >= 2);

        let stats_2024 = ingest_local_docs(
            &db,
            Arc::clone(&embedder),
            &acad2024.id,
            &[doc_2024.to_string_lossy().into_owned()],
        )
        .await
        .expect("ingest 2024");
        assert_eq!(stats_2024.files_processed, 1);
        assert!(stats_2024.chunks_indexed >= 1);

        // 1. Exact keyword hit (`PLINE`) on AutoCAD 2020.
        let exact_hits = search_doc_chunks(&db, Arc::clone(&embedder), &acad2020.id, "PLINE", 5)
            .await
            .expect("exact search");
        assert!(
            !exact_hits.is_empty() && exact_hits[0].content.contains("PLINE"),
            "expected PLINE first: {exact_hits:?}"
        );
        assert!(exact_hits[0].fts_rank.is_some());

        // 2. Semantic paraphrase hit without literal `PLINE` keyword.
        let paraphrase_hits = search_doc_chunks(
            &db,
            Arc::clone(&embedder),
            &acad2020.id,
            "connected curve segments vertices",
            5,
        )
        .await
        .expect("paraphrase search");
        assert!(
            !paraphrase_hits.is_empty() && paraphrase_hits[0].content.contains("PLINE"),
            "expected Polyline chunk from semantic paraphrase: {paraphrase_hits:?}"
        );

        // 3. Negative control: unrelated query returns empty hits.
        let negative_hits = search_doc_chunks(
            &db,
            Arc::clone(&embedder),
            &acad2020.id,
            "sourdough bread fermentation temperature recipe",
            5,
        )
        .await
        .expect("negative search");
        assert!(
            negative_hits.is_empty(),
            "negative control should return zero noise hits: {negative_hits:?}"
        );

        // 4. Multi-version isolation: searching PLINE inside AutoCAD 2024 never leaks 2020 docs.
        let cross_version = search_doc_chunks(&db, Arc::clone(&embedder), &acad2024.id, "PLINE", 5)
            .await
            .expect("cross-version search");
        assert!(
            cross_version.is_empty(),
            "AutoCAD 2024 must stay isolated from 2020 chunks: {cross_version:?}"
        );

        // 5. FTS5 punctuation-heavy input must not fail with syntax error.
        let weird_hits = search_doc_chunks(
            &db,
            Arc::clone(&embedder),
            &acad2020.id,
            "PLINE(x) NOT OR \"quoted\" *:",
            5,
        )
        .await
        .expect("punctuation query");
        assert!(!weird_hits.is_empty());
    }
}
