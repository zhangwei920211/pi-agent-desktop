use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use crate::honey::adapters::{
    resolve_executable_candidate, validate_adapter_config, AdapterConfig, AdapterKind,
    AdapterRegistry,
};
use crate::honey::asset_repo::query_software_by_id;
use crate::honey::db::HoneyDb;
use crate::honey::doc_parser::parse_document_bytes;
use crate::honey::embedder::Embedder;
use crate::honey::error::{HoneyError, HoneyResult};
use crate::honey::hybrid_search::{ingest_parsed_chunk_groups, IngestDocsStats};

/// Payload size threshold (`100 MiB`) above which explicit user confirmation is required before ingesting.
pub const MAX_AUTO_INGEST_BYTES: usize = 100 * 1024 * 1024;

/// Tier-2 adapter families permitted for on-demand documentation retrieval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum DocFetchAdapterKind {
    ScraperAdapter,
    BrowserAdapter,
}

impl From<DocFetchAdapterKind> for AdapterKind {
    fn from(kind: DocFetchAdapterKind) -> Self {
        match kind {
            DocFetchAdapterKind::ScraperAdapter => Self::ScraperAdapter,
            DocFetchAdapterKind::BrowserAdapter => Self::BrowserAdapter,
        }
    }
}

/// Request payload for fetching and indexing web documentation via a policy-guarded Tier-2 adapter.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WebDocFetchInput {
    pub software_id: String,
    pub url: String,
    pub adapter_kind: DocFetchAdapterKind,
    pub is_third_party: bool,
    pub user_consented_third_party: bool,
    pub allow_large_payload: bool,
}

/// Raw document response produced by a Tier-2 web fetch port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebFetchResponse {
    pub final_url: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// I/O port abstracting Tier-2 web documentation retrieval for deterministic offline tests.
pub trait WebFetchPort: Send + Sync {
    fn fetch(&self, adapter: &AdapterConfig, url: &str) -> HoneyResult<WebFetchResponse>;
}

/// Production Tier-2 web fetcher executing configured `ScraperAdapter` / `BrowserAdapter` binaries.
#[derive(Debug, Default)]
pub struct AdapterWebFetcher;

impl AdapterWebFetcher {
    pub fn arc() -> Arc<dyn WebFetchPort> {
        Arc::new(Self)
    }

    fn resolve_binary(adapter: &AdapterConfig) -> HoneyResult<PathBuf> {
        resolve_executable_candidate(&adapter.executable).ok_or_else(|| {
            HoneyError::AdapterUnavailable(format!(
                "adapter `{}` executable `{}` was not found",
                adapter.id, adapter.executable
            ))
        })
    }
}

impl WebFetchPort for AdapterWebFetcher {
    fn fetch(&self, adapter: &AdapterConfig, url: &str) -> HoneyResult<WebFetchResponse> {
        validate_adapter_config(adapter)?;
        if !adapter.enabled {
            return Err(HoneyError::AdapterDenied(format!(
                "adapter `{}` is disabled in adapters.toml",
                adapter.id
            )));
        }

        let bin = Self::resolve_binary(adapter)?;
        let output = Command::new(&bin)
            .args(&adapter.args)
            .arg(url)
            .envs(&adapter.env)
            .output()
            .map_err(|err| {
                HoneyError::AdapterUnavailable(format!(
                    "failed to launch adapter `{}` ({}): {err}",
                    adapter.id,
                    bin.display()
                ))
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(HoneyError::AdapterUnavailable(format!(
                "adapter `{}` exited with status {:?}: {}",
                adapter.id,
                output.status.code(),
                stderr.trim()
            )));
        }

        if output.stdout.is_empty() {
            return Err(HoneyError::InvalidInput(format!(
                "adapter `{}` returned empty output for `{url}`",
                adapter.id
            )));
        }

        let mime_type = infer_response_mime(url, &output.stdout);
        Ok(WebFetchResponse {
            final_url: url.to_owned(),
            mime_type,
            bytes: output.stdout,
        })
    }
}

/// Validates that a remote documentation URL strictly uses `http://` or `https://`.
pub fn validate_http_url(raw: &str) -> HoneyResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(HoneyError::InvalidInput(
            "documentation URL must not be empty or contain control characters".to_owned(),
        ));
    }

    let lower = trimmed.to_ascii_lowercase();
    let rest = if let Some(after) = lower.strip_prefix("https://") {
        after
    } else if let Some(after) = lower.strip_prefix("http://") {
        after
    } else {
        return Err(HoneyError::InvalidInput(format!(
            "unsupported documentation URL scheme (only http:// and https:// allowed): `{trimmed}`"
        )));
    };

    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.trim().is_empty() {
        return Err(HoneyError::InvalidInput(format!(
            "documentation URL missing host: `{trimmed}`"
        )));
    }

    Ok(trimmed.to_owned())
}

/// Fetches a web documentation page via a policy-validated adapter, parses it via `kreuzberg`, and indexes chunks.
pub async fn fetch_web_doc_via_adapter(
    db: &HoneyDb,
    adapters: &AdapterRegistry,
    embedder: Arc<dyn Embedder>,
    fetcher: Arc<dyn WebFetchPort>,
    input: WebDocFetchInput,
) -> HoneyResult<IngestDocsStats> {
    let sid = input.software_id.trim().to_owned();
    if sid.is_empty() {
        return Err(HoneyError::InvalidInput(
            "softwareId must not be blank".to_owned(),
        ));
    }

    let validated_url = validate_http_url(&input.url)?;

    if input.is_third_party && !input.user_consented_third_party {
        return Err(HoneyError::ConsentRequired(format!(
            "explicit user confirmation is required before ingesting third-party documentation URL `{validated_url}`"
        )));
    }

    let sid_check = sid.clone();
    db.with_conn(move |conn| {
        query_software_by_id(conn, &sid_check)?;
        Ok(())
    })
    .await?;

    let target_kind: AdapterKind = input.adapter_kind.into();
    let policy = adapters.list_adapters()?;
    let adapter = policy
        .adapters
        .into_iter()
        .find(|entry| entry.kind == target_kind)
        .ok_or_else(|| {
            HoneyError::AdapterUnavailable(format!(
                "no configured {:?} found in adapters.toml",
                target_kind
            ))
        })?;

    validate_adapter_config(&adapter)?;
    if !adapter.enabled {
        return Err(HoneyError::AdapterDenied(format!(
            "adapter `{}` is disabled by adapters.toml policy",
            adapter.id
        )));
    }

    let url_for_fetch = validated_url.clone();
    let adapter_for_fetch = adapter.clone();
    let response =
        tokio::task::spawn_blocking(move || fetcher.fetch(&adapter_for_fetch, &url_for_fetch))
            .await
            .map_err(|err| HoneyError::Internal(format!("web fetch task failed: {err}")))??;

    if response.bytes.len() > MAX_AUTO_INGEST_BYTES && !input.allow_large_payload {
        return Err(HoneyError::ConsentRequired(format!(
            "downloaded documentation payload ({} bytes) exceeds 100 MiB threshold; user confirmation required",
            response.bytes.len()
        )));
    }

    let source_label = validate_http_url(&response.final_url).unwrap_or(validated_url);
    let mime = if response.mime_type.trim().is_empty() {
        infer_response_mime(&source_label, &response.bytes)
    } else {
        response.mime_type.trim().to_owned()
    };

    let parse_label = source_label.clone();
    let parse_bytes = response.bytes;
    let chunks = tokio::task::spawn_blocking(move || {
        parse_document_bytes(&parse_label, &mime, &parse_bytes)
    })
    .await
    .map_err(|err| HoneyError::Internal(format!("web doc parse worker failed: {err}")))??;

    ingest_parsed_chunk_groups(db, embedder, &sid, vec![(source_label, chunks)]).await
}

fn infer_response_mime(url: &str, bytes: &[u8]) -> String {
    let lower_url = url.to_ascii_lowercase();
    if lower_url.ends_with(".pdf") || bytes.starts_with(b"%PDF-") {
        "application/pdf".to_owned()
    } else if lower_url.ends_with(".md") {
        "text/markdown".to_owned()
    } else if lower_url.ends_with(".txt") {
        "text/plain".to_owned()
    } else {
        let prefix = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
        if prefix.contains("<html") || prefix.contains("<!doctype html") || prefix.contains("<h1") {
            "text/html".to_owned()
        } else {
            "text/markdown".to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::honey::asset_repo::{AssetRepo, RegisterSoftwareInput};
    use crate::honey::embedder::DeterministicMockEmbedder;
    use crate::honey::error::FixedClock;
    use crate::honey::hybrid_search::search_doc_chunks;

    struct StaticMockFetcher {
        response: WebFetchResponse,
    }

    impl WebFetchPort for StaticMockFetcher {
        fn fetch(&self, adapter: &AdapterConfig, _url: &str) -> HoneyResult<WebFetchResponse> {
            assert_eq!(adapter.kind, AdapterKind::ScraperAdapter);
            assert!(adapter.args.iter().any(|a| a == "--ai-targeted"));
            assert_eq!(
                adapter
                    .env
                    .get("SCRAPLING_INTERNAL_REQUESTS")
                    .map(String::as_str),
                Some("0")
            );
            Ok(self.response.clone())
        }
    }

    fn setup_fixture() -> (tempfile::TempDir, HoneyDb, AdapterRegistry, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let db = HoneyDb::open_in_memory(clock.as_ref()).expect("in-memory db");
        let adapters = AdapterRegistry::load_or_init(dir.path()).expect("adapters");
        let repo = AssetRepo::new(db.clone(), clock);
        let asset = repo
            .register_software(RegisterSoftwareInput {
                display_name: "AutoCAD".to_owned(),
                version: "2024".to_owned(),
                publisher: None,
                install_dir: None,
                executable_path: None,
                doc_source_tier: None,
                doc_source_ref: None,
            })
            .expect("register asset");
        (dir, db, adapters, asset.id)
    }

    #[tokio::test]
    async fn enforces_url_scheme_third_party_consent_and_100mb_gate() {
        let (_dir, db, adapters, sid) = setup_fixture();
        let embedder = DeterministicMockEmbedder::arc();
        let fetcher: Arc<dyn WebFetchPort> = Arc::new(StaticMockFetcher {
            response: WebFetchResponse {
                final_url: "https://help.autodesk.com/pline.html".to_owned(),
                mime_type: "text/html".to_owned(),
                bytes: b"<h1>Modify</h1><p>Use OFFSET for concentric shapes.</p>".to_vec(),
            },
        });

        // 1. Rejects non-HTTP(S) schemes cleanly.
        for bad_url in [
            "file:///C:/secret.html",
            "javascript:alert(1)",
            "ftp://x/a.pdf",
            "",
        ] {
            let err = fetch_web_doc_via_adapter(
                &db,
                &adapters,
                Arc::clone(&embedder),
                Arc::clone(&fetcher),
                WebDocFetchInput {
                    software_id: sid.clone(),
                    url: bad_url.to_owned(),
                    adapter_kind: DocFetchAdapterKind::ScraperAdapter,
                    is_third_party: false,
                    user_consented_third_party: false,
                    allow_large_payload: false,
                },
            )
            .await
            .expect_err("bad URL must fail");
            assert!(matches!(err, HoneyError::InvalidInput(_)), "got {err:?}");
        }

        // 2. Rejects unconfirmed third-party source with ConsentRequired.
        let consent_err = fetch_web_doc_via_adapter(
            &db,
            &adapters,
            Arc::clone(&embedder),
            Arc::clone(&fetcher),
            WebDocFetchInput {
                software_id: sid.clone(),
                url: "https://community.example.com/cad-tips".to_owned(),
                adapter_kind: DocFetchAdapterKind::ScraperAdapter,
                is_third_party: true,
                user_consented_third_party: false,
                allow_large_payload: false,
            },
        )
        .await
        .expect_err("unconfirmed third-party must require consent");
        assert!(matches!(consent_err, HoneyError::ConsentRequired(_)));

        // 3. Rejects payloads > 100 MiB unless allow_large_payload=true.
        let huge_fetcher: Arc<dyn WebFetchPort> = Arc::new(StaticMockFetcher {
            response: WebFetchResponse {
                final_url: "https://help.autodesk.com/huge.txt".to_owned(),
                mime_type: "text/plain".to_owned(),
                bytes: vec![b'a'; MAX_AUTO_INGEST_BYTES + 1],
            },
        });
        let huge_err = fetch_web_doc_via_adapter(
            &db,
            &adapters,
            Arc::clone(&embedder),
            huge_fetcher,
            WebDocFetchInput {
                software_id: sid.clone(),
                url: "https://help.autodesk.com/huge.txt".to_owned(),
                adapter_kind: DocFetchAdapterKind::ScraperAdapter,
                is_third_party: false,
                user_consented_third_party: false,
                allow_large_payload: false,
            },
        )
        .await
        .expect_err("100MB+ payload must require confirmation");
        assert!(matches!(huge_err, HoneyError::ConsentRequired(_)));
    }

    #[tokio::test]
    async fn fetches_parses_and_indexes_official_and_consented_web_docs() {
        let (_dir, db, adapters, sid) = setup_fixture();
        let embedder = DeterministicMockEmbedder::arc();
        let fetcher: Arc<dyn WebFetchPort> = Arc::new(StaticMockFetcher {
            response: WebFetchResponse {
                final_url: "https://help.autodesk.com/acad/offset".to_owned(),
                mime_type: "text/html".to_owned(),
                bytes: b"<h1>Modify</h1><h2>Offset</h2><p>OFFSET creates concentric circles and parallel lines.</p>".to_vec(),
            },
        });

        let stats = fetch_web_doc_via_adapter(
            &db,
            &adapters,
            Arc::clone(&embedder),
            fetcher,
            WebDocFetchInput {
                software_id: sid.clone(),
                url: "https://help.autodesk.com/acad/offset".to_owned(),
                adapter_kind: DocFetchAdapterKind::ScraperAdapter,
                is_third_party: false,
                user_consented_third_party: false,
                allow_large_payload: false,
            },
        )
        .await
        .expect("fetch and index official web doc");
        assert_eq!(stats.files_processed, 1);
        assert!(stats.chunks_indexed >= 1);

        let hits = search_doc_chunks(&db, embedder, &sid, "OFFSET parallel lines", 5)
            .await
            .expect("search indexed web doc");
        assert!(
            !hits.is_empty() && hits[0].content.contains("OFFSET"),
            "expected OFFSET chunk indexed from web fetch: {hits:?}"
        );
    }

    #[test]
    fn adapter_web_fetcher_fails_gracefully_when_binary_is_missing() {
        let (_dir, _db, adapters, _sid) = setup_fixture();
        let missing_cfg = AdapterConfig {
            id: "missing-scrapling".to_owned(),
            kind: AdapterKind::ScraperAdapter,
            enabled: true,
            executable: "definitely_missing_scrapling_binary_12345".to_owned(),
            args: vec!["extract".to_owned(), "--ai-targeted".to_owned()],
            env: [("SCRAPLING_INTERNAL_REQUESTS".to_owned(), "0".to_owned())]
                .into_iter()
                .collect(),
            require_user_audit: false,
            notes: String::new(),
        };
        let _ = adapters.update_adapter_config(missing_cfg.clone());
        let res = AdapterWebFetcher.fetch(&missing_cfg, "https://example.com");
        assert!(matches!(res, Err(HoneyError::AdapterUnavailable(_))));
    }
}
