use super::{fixture, window, A, B};
use crate::honey::{
    embedder::DeterministicMockEmbedder,
    error::{HoneyError, HoneyResult},
    interface_probe::{cache, digest, uid},
    ledger_repo::{self, AnnotateLedgerInput, AnnotationSource, LedgerExportFormat, LedgerFilter},
    onboarding_queue::{OnboardingQueue, QueueAction},
    script_dispatcher::resolve,
    script_repo::{self, ScriptChannelStep, SolidifyScriptInput},
    software_bundle,
    tree_traverser::{self, Node, SafeTraversalInput},
};
use rusqlite::params;
use std::fs;

fn setup(labels: &[&str]) -> HoneyResult<(tempfile::TempDir, OnboardingQueue, String)> {
    let (dir, q) = fixture()?;
    let task = q.enqueue(&[A.into(), B.into()])?[0].id.clone();
    q.apply(&task, QueueAction::Start)?;
    assert!(q.apply(&task, QueueAction::ApproveLedger).is_err());
    q.write(|c, _| {
        window(c, A)?;
        c.execute(
            "UPDATE onboarding_queue SET current_step=4, step2_state='approved',
            step3_state='approved' WHERE id=?1",
            [&task],
        )?;
        Ok(())
    })?;
    let nodes = labels
        .iter()
        .map(|name| Node {
            parent: None,
            name: name.to_string(),
            automation: "anchor".into(),
            role: "button".into(),
            tooltip: String::new(),
            container: false,
        })
        .collect();
    let summary = tree_traverser::index(
        &q,
        &DeterministicMockEmbedder,
        &SafeTraversalInput {
            task_id: task.clone(),
            software_id: A.into(),
            target_path: String::new(),
        },
        nodes,
    )?;
    assert_eq!(summary.indexed as usize, labels.len());
    assert!(q.apply(&task, QueueAction::ReviewLedger).is_err());
    Ok((dir, q, task))
}

fn recipe(q: &OnboardingQueue, task: &str) -> HoneyResult<SolidifyScriptInput> {
    let node = ledger_repo::list(q, A, None)?.remove(0);
    Ok(SolidifyScriptInput {
        task_id: task.into(),
        software_id: A.into(),
        capability_node_id: node.capability_node_id,
        intent: Some("show details".into()),
        steps: vec![ScriptChannelStep::Uia {
            uia_automation_id: node.automation_id,
            uia_role: node.role,
            uia_name: node.feature_name,
            uia_path: node.entry_path,
        }],
        linked_workflow_id: None,
        approve_revision: true,
    })
}

#[test]
fn traversal_indexes_but_blocks_dangerous_labels() -> HoneyResult<()> {
    let labels = [
        "删除", "退出", "打印", "Delete", "E&xit", "PRINT", "Details",
    ];
    let (_dir, q, task) = setup(&labels)?;
    let rows = ledger_repo::list(&q, A, None)?;
    assert_eq!(
        rows.iter()
            .filter(|r| r.risk_level == "destructive_blocked")
            .count(),
        6
    );
    assert!(rows
        .iter()
        .all(|r| r.description.is_empty() && r.review_status == "pending_human_calibration"));
    let mut request = recipe(&q, &task)?;
    request.capability_node_id = rows
        .iter()
        .find(|r| r.feature_name == "删除")
        .expect("blocked row")
        .capability_node_id
        .clone();
    assert!(script_repo::solidify(&q, request).is_err());
    q.write(|c, _| {
        for table in ["capability_nodes_fts", "capability_nodes_vec"] {
            assert_eq!(
                c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, usize>(0))?,
                7
            );
        }
        Ok(())
    })
}

#[test]
fn revision_is_stable_and_failures_never_become_misses() -> HoneyResult<()> {
    let (_dir, q, task) = setup(&["Details"])?;
    let mut input = recipe(&q, &task)?;
    input.approve_revision = false;
    assert!(script_repo::solidify(&q, input).is_err());
    let s = script_repo::solidify(&q, recipe(&q, &task)?)?;
    let first = resolve(&q, A, "Details")?.result;
    let second = resolve(&q, A, "show details")?.result;
    assert!(first.matched && !first.used_llm && !second.used_llm);
    assert_eq!(first.script_id, second.script_id);
    assert_eq!(first.script_sha256, second.script_sha256);
    assert_eq!(
        first.script_sha256.as_deref(),
        Some(s.script_sha256.as_str())
    );
    assert!(!resolve(&q, B, "Details")?.result.matched);
    fs::write(&s.script_json_path, b"tamper")?;
    assert!(resolve(&q, A, "Details").is_err());
    let next = script_repo::solidify(&q, recipe(&q, &task)?)?;
    assert_eq!(next.revision, 2);
    assert_eq!(next.id, s.id);
    assert_ne!(s.script_sha256, next.script_sha256);
    q.write(|c, _| {
        c.execute(
            "UPDATE capability_scripts SET verification_state='unverified'",
            [],
        )?;
        Ok(())
    })?;
    assert!(resolve(&q, A, "Details").is_err());
    Ok(())
}

#[test]
fn every_channel_must_remain_approved_including_fallbacks() -> HoneyResult<()> {
    let (_dir, q, task) = setup(&["Details"])?;
    let mut request = recipe(&q, &task)?;
    let crop = software_bundle::prepare(q.base()?, A)?
        .join("snapshots")
        .join("crop.png");
    fs::write(&crop, b"crop")?;
    let path = crop.display().to_string();
    let sha = digest(b"crop");
    q.write(|c, _| {
        window(c, B)?;
        for owner in [A, B] {
            c.execute(
                "INSERT INTO semantic_regions(id, software_id, window_structure_id, region_name,
            region_purpose, relative_x, relative_y, width, height, recognition_source,
            snapshot_crop_path, snapshot_crop_sha256, human_verified, updated_at_ms)
            VALUES(?1, ?1, ?1,'tools','toolbar',0,0,2,2,'human_drawn', ?2, ?3,1,0)",
                params![owner, path, sha],
            )?;
        }
        Ok(())
    })?;
    let image = |id: &str, hash: &str| ScriptChannelStep::ImageTemplate {
        bound_region_id: id.into(),
        bound_snapshot_sha256: hash.into(),
        template_crop_path: path.clone(),
        threshold_bps: 9500,
    };
    for step in [image("", &sha), image(A, &"0".repeat(64)), image(B, &sha)] {
        let mut bad = recipe(&q, &task)?;
        bad.steps.push(step);
        assert!(matches!(
            script_repo::solidify(&q, bad),
            Err(HoneyError::InvalidInput(_))
        ));
    }
    request.steps.push(image(A, &sha));
    for kind in ["com", "cli", "macro"] {
        let id = uid();
        let log = cache(&q, A, "probes")?.join(format!("{id}.log"));
        fs::write(&log, b"ok")?;
        let command = serde_json::json!({"taskId":task}).to_string();
        q.write(|c, _| {
            c.execute(
                "INSERT INTO interface_probes(id, software_id, interface_kind, identifier,
            probe_stage, probe_command_json, approved_command_sha256, human_approved_probe,
            verification_status, evidence_exit_code, evidence_excerpt, evidence_sha256,
            evidence_file_path, adoption_status, created_at_ms, updated_at_ms)  VALUES(?1,
            ?2, ?3,'test','agent_live_readonly', ?4, ?5,1,'verified_ok',0,'ok', ?6,
            ?7,'adopted',0,0)",
                params![
                    id,
                    A,
                    kind,
                    command,
                    digest(command.as_bytes()),
                    digest(b"ok"),
                    log.display().to_string()
                ],
            )?;
            Ok(())
        })?;
        request.steps.insert(
            0,
            match kind {
                "com" => ScriptChannelStep::OfficialApi {
                    probe_id: id,
                    operation: "Info".into(),
                    params_json: "{}".into(),
                },
                "cli" => ScriptChannelStep::Cli {
                    probe_id: id,
                    executable_rel_or_abs: "app.exe".into(),
                    args_template: vec!["--help".into()],
                    timeout_ms: 500,
                },
                _ => ScriptChannelStep::Macro {
                    probe_id: id,
                    macro_entry: "Info".into(),
                    params_json: "{}".into(),
                },
            },
        );
    }
    script_repo::solidify(&q, request)?;
    assert_eq!(resolve(&q, A, "Details")?.result.status, "verified_dry_run");
    q.write(|c, _| {
        c.execute(
            "UPDATE interface_probes SET adoption_status='rejected' WHERE
            interface_kind='cli'",
            [],
        )?;
        Ok(())
    })?;
    assert!(resolve(&q, A, "Details").is_err());
    Ok(())
}

#[test]
fn provenance_signoff_and_export_are_account_scoped() -> HoneyResult<()> {
    let (_dir, q, task) = setup(&["Details", "Help"])?;
    script_repo::solidify(&q, recipe(&q, &task)?)?;
    q.apply(&task, QueueAction::ReviewLedger)?;
    let rows = ledger_repo::list(&q, A, None)?;
    let annotate = |i: usize, doc: Option<&str>, evidence: &str, blank: bool| {
        ledger_repo::annotate(
            &q,
            AnnotateLedgerInput {
                task_id: task.clone(),
                software_id: A.into(),
                entry_id: rows[i].id.clone(),
                annotation_source: if doc.is_some() {
                    AnnotationSource::DocVerified
                } else {
                    AnnotationSource::HumanAnnotated
                },
                approve_blank: blank,
                description: if doc.is_some() {
                    "Read, \"details\" | here".into()
                } else {
                    String::new()
                },
                doc_chunk_id: doc.map(String::from),
                evidence_excerpt: Some(evidence.into()),
            },
        )
    };
    q.write(|c, _| {
        for (id, owner, tier) in [
            ("local", A, "local"),
            ("official", A, "official"),
            ("other", B, "local"),
            ("community", A, "community"),
            ("third", A, "third_party_confirmed"),
        ] {
            c.execute(
                "INSERT INTO doc_chunks(id, software_id, source_file, chunk_index, content,
            content_hash, source_tier, adoption_status) VALUES(?1, ?2,'manual',0,'See details here', ?1, ?3,'adopted')",
                (id, owner, tier),
            )?;
        }
        Ok(())
    })?;
    for id in ["missing", "other", "community", "third"] {
        assert!(annotate(0, Some(id), "details", false).is_err());
    }
    for excerpt in ["invented", "Details", "  "] {
        assert!(annotate(0, Some("local"), excerpt, false).is_err());
    }
    assert!(ledger_repo::list(&q, A, None)?[0].description.is_empty());
    for id in ["local", "official"] {
        assert_eq!(
            annotate(0, Some(id), "  details ", false)?.evidence_excerpt,
            "details"
        );
    }
    assert!(annotate(1, None, "", false).is_err());
    assert!(q.apply(&task, QueueAction::ApproveLedger).is_err());
    assert_eq!(
        annotate(1, None, "", true)?.annotation_source,
        "human_annotated"
    );
    q.write(|c, _| {
        c.execute("DELETE FROM doc_chunks WHERE id='official'", [])?;
        Ok(())
    })?;
    assert!(q.apply(&task, QueueAction::ApproveLedger).is_err());
    let pending = ledger_repo::list(
        &q,
        A,
        Some(LedgerFilter {
            review_status: Some("pending_human_calibration".into()),
            search: Some("detail".into()),
            impl_channel: Some("ui_uia".into()),
        }),
    )?;
    assert_eq!(pending.len(), 1);
    annotate(0, Some("local"), "details", false)?;
    assert_eq!(
        q.apply(&task, QueueAction::ApproveLedger)?.queue_status,
        "completed"
    );
    q.apply(&q.overview()?.items[1].id, QueueAction::Start)?;
    let csv = fs::read_to_string(ledger_repo::export(&q, A, LedgerExportFormat::Csv)?)?;
    let md = fs::read_to_string(ledger_repo::export(&q, A, LedgerExportFormat::Markdown)?)?;
    assert!(csv.contains("\"Read, \"\"details\"\" | here\""));
    assert!(md.contains("Read, \"details\" \\| here"));
    for row in rows {
        assert!(csv.contains(&row.id) && md.contains(&row.id))
    }
    assert!(csv.contains("human_annotated") && md.contains("doc_verified"));
    Ok(())
}

#[test]
fn pending_manual_requires_a_separate_current_local_review() -> HoneyResult<()> {
    let (dir, q, task) = setup(&["Details"])?;
    let root = dunce::canonicalize(dir.path())?;
    let file = root.join("manual.txt");
    fs::write(&file, "Manual details")?;
    let part = crate::honey::doc_parser::parse_document_file(&file)?.remove(0);
    q.write(|c, _| {
        c.execute(
            "UPDATE software_assets SET install_dir=?1 WHERE id=?2",
            (root.display().to_string(), A),
        )?;
        c.execute(
            "INSERT INTO doc_chunks(id, software_id, source_file, chunk_index,
             content, content_hash) VALUES('fresh', ?1, ?2, 0, ?3, ?4)",
            params![A, part.source_file, part.content, part.content_hash],
        )?;
        Ok(())
    })?;
    let request = || QueueAction::AdoptLocalManual {
        chunk_id: "fresh".into(),
        source_file: part.source_file.clone(),
        content: part.content.clone(),
    };
    assert!(q.apply(&task, request()).is_err());
    script_repo::solidify(&q, recipe(&q, &task)?)?;
    q.apply(&task, QueueAction::ReviewLedger)?;
    fs::write(&file, "changed")?;
    assert!(q.apply(&task, request()).is_err());
    fs::write(&file, "Manual details")?;
    q.apply(&task, request())?;
    assert!(q.apply(&task, request()).is_err());
    let row = ledger_repo::list(&q, A, None)?.remove(0);
    assert_eq!(row.review_status, "pending_human_calibration");
    ledger_repo::annotate(
        &q,
        AnnotateLedgerInput {
            task_id: task.clone(),
            software_id: A.into(),
            entry_id: row.id,
            annotation_source: AnnotationSource::DocVerified,
            description: "Manual details".into(),
            doc_chunk_id: Some("fresh".into()),
            evidence_excerpt: Some("details".into()),
            approve_blank: false,
        },
    )?;
    q.apply(&task, QueueAction::ApproveLedger)?;
    Ok(())
}

#[test]
fn linked_workflow_is_pinned_to_owner_and_revision() -> HoneyResult<()> {
    let (_dir, q, task) = setup(&["Details"])?;
    q.write(|c,_| {
        for sid in [A,B] {
            c.execute("INSERT INTO workflows(id, software_id, name, region_lock_json,
                revision,status,created_at,updated_at) VALUES(?1,?1,'test','{}',1,'solidified','','')",[sid])?;
        }
        Ok(())
    })?;
    let linked = |sid: &str| {
        let mut draft = recipe(&q, &task)?;
        draft.linked_workflow_id = Some(sid.into());
        script_repo::solidify(&q, draft)
    };
    assert!(linked(B).is_err());
    let s = linked(A)?;
    assert_eq!(s.workflow_revision, Some(1));
    q.write(|c, _| {
        c.execute("UPDATE workflows SET revision=2 WHERE id=?1", [A])?;
        Ok(())
    })?;
    assert!(resolve(&q, A, "Details").is_err());
    Ok(())
}
