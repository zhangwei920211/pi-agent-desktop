use super::*;
use crate::honey::error::FixedClock;
use std::fs;

const A: &str = "00000000-0000-4000-8000-000000000001";
const B: &str = "00000000-0000-4000-8000-000000000002";

fn fixture() -> HoneyResult<(tempfile::TempDir, OnboardingQueue)> {
    let dir = tempfile::tempdir()?;
    let clock = Arc::new(FixedClock::new(42));
    let db = HoneyDb::open(&dir.path().join("honey"), clock.as_ref())?;
    db.with_conn_sync(|conn|{
        for id in [A,B]{
            conn.execute("INSERT INTO software_assets(id,display_name,version,doc_source_tier,init_status,created_at,updated_at)
                          VALUES(?1,?1,'1','local','ready','','')",[id])?;
        }
        Ok(())
    })?;
    Ok((dir, OnboardingQueue::new(db, clock)))
}

#[test]
fn gate_one_rejects_invalid_batches_and_protects_active_assets() -> HoneyResult<()> {
    let (dir, q) = fixture()?;
    let repo = crate::honey::asset_repo::AssetRepo::new(q.db.clone(), q.clock.clone());
    assert!(super::super::require_main("honey-region-picker").is_err());
    super::super::require_main("main")?;
    assert!(q.enqueue(&[]).is_err());
    assert!(q.enqueue(&[A.into(), "../other".into()]).is_err());
    assert!(q.overview()?.items.is_empty());
    let register = |path: &str| {
        repo.register_software(crate::honey::asset_repo::RegisterSoftwareInput {
            display_name: A.into(),
            version: "1".into(),
            publisher: None,
            install_dir: Some(path.into()),
            executable_path: None,
            doc_source_tier: None,
            doc_source_ref: None,
        })
    };
    assert_eq!(register("C:/CAD")?.id, A);
    assert_eq!(register(r"c:\cad\")?.id, A);
    assert_eq!(register("  ")?.id, A);
    assert!(register("D:/CAD").is_err());
    assert!(q.overview()?.items.is_empty());
    let evidence = [((A.into(), "1".into(), r"c:\cad".into()), "[{}]".into())].into();
    let tasks = q.enqueue_with_evidence(&[A.into(), B.into()], &evidence)?;
    assert_eq!(tasks[0].version_discrepancy_json.as_deref(), Some("[{}]"));
    assert_eq!(tasks[1].version_discrepancy_json, None);
    q.apply(&tasks[0].id, QueueAction::Start)?;
    assert!(matches!(
        repo.delete_software(A),
        Err(HoneyError::ChannelConflict(_))
    ));
    assert!(matches!(
        q.apply(&tasks[1].id, QueueAction::Start),
        Err(HoneyError::ChannelConflict(_))
    ));
    q.apply(&tasks[0].id, QueueAction::Pause)?;
    assert!(q.export(A, q.base()?).is_err());
    assert!(q.export(A, &q.base()?.join("..")).is_err());
    assert!(q.export(A, dir.path())?.join("catalog.jsonl").is_file());
    repo.delete_software(A)?;
    assert_eq!(q.overview()?.items[0].software_id, B);
    Ok(())
}

#[test]
fn atomic_fifo_recovery_and_stale_task_rejection() -> HoneyResult<()> {
    use QueueAction::*;
    let (_dir, q) = fixture()?;
    assert!(q.enqueue(&[A.into(), "missing".into()]).is_err());
    assert!(q.overview()?.items.is_empty());
    let tasks = q.enqueue(&[A.into(), A.into(), B.into()])?;
    assert_eq!(tasks.len(), 2);
    let (a, b) = (&tasks[0].id, &tasks[1].id);
    assert_eq!(&q.enqueue(&[A.into()])?[0].id, a);
    assert!(q.apply(b, Start).is_err());
    q.apply(a, Start)?;
    assert!(matches!(
        q.apply(b, Start),
        Err(HoneyError::ChannelConflict(_))
    ));
    let ActiveStep::Research(step) = q.cursor(a)? else {
        panic!("expected research")
    };
    assert!(q.researched(step, |_, _| Ok(())).is_err());
    q.apply(a, Pause)?;
    q.apply(b, Start)?;
    assert!(q.apply(a, Resume).is_err());
    q.apply(b, Abort)?;
    let rebuilt = q.apply(b, Rebuild)?;
    assert_eq!(rebuilt.generation, 2);
    assert!(q.apply(b, Start).is_err());
    q.apply(a, Resume)?;
    let other = OnboardingQueue::new(HoneyDb::open(q.base()?, q.clock.as_ref())?, q.clock.clone());
    assert_eq!(other.overview()?.items[0].queue_status, "active");
    other.recover()?;
    assert_eq!(q.overview()?.items[0].queue_status, "paused");
    // Simultaneous Resume and Start on independent connections may have only one winner.
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        let r = s.spawn(|| {
            barrier.wait();
            other.apply(a, Resume)
        });
        barrier.wait();
        let local = q.apply(&rebuilt.id, Start);
        let remote = r.join().expect("queue worker");
        assert!(matches!(
            (local, remote),
            (Ok(_), Err(HoneyError::ChannelConflict(_)))
                | (Err(HoneyError::ChannelConflict(_)), Ok(_))
        ));
    });
    Ok(())
}

fn window(conn: &Connection, id: &str) -> HoneyResult<()> {
    conn.execute("INSERT INTO window_structures(id,software_id,window_key,window_title_sample,
        launch_confirmed,baseline_snapshot_path,baseline_snapshot_sha256,window_width_px,window_height_px,
        uia_completeness,reviewed_at_ms,created_at_ms,updated_at_ms)
        VALUES(?1,?1,'main','sample',1,'main.png','hash',100,100,'complete',42,42,42)",[id])?;
    Ok(())
}

#[test]
fn typed_steps_require_checkpoints_and_atomic_signoff() -> HoneyResult<()> {
    let (_dir, q) = fixture()?;
    let tasks = q.enqueue(&[A.into(), B.into()])?;
    let a = &tasks[0].id;
    q.apply(a, QueueAction::Start)?;
    use Checkpoint::*;
    let ActiveStep::Research(step) = q.cursor(a)? else {
        panic!("expected research")
    };
    assert!(q.checkpoint(a, AwaitAdoption, |_, _| Ok(())).is_err());
    q.checkpoint(a, ResearchStarted, |_, _| Ok(()))?;
    q.checkpoint(a, AwaitAdoption, |_, _| Ok(()))?;
    let s2 = q.researched(step, |_, _| Ok(()))?;
    assert_eq!(s2.task().current_step, 3);
    for (phase, expected) in [(AwaitLaunch, 3), (Traversing, 4), (AwaitCalibration, 5)] {
        q.checkpoint(a, phase, |_, _| Ok(()))?;
        q.recover()?;
        assert!(q.cursor(a).is_err());
        assert_eq!(q.apply(a, QueueAction::Resume)?.current_step, expected);
        q.checkpoint(a, phase, |_, _| Ok(()))?;
        match q.cursor(a)? {
            ActiveStep::Calibrate(step) => {
                let denied = q.checkpoint(a, AwaitReview, |_, _| {
                    Err(HoneyError::ConsentRequired("denied".into()))
                });
                assert!(denied.is_err());
                q.checkpoint(a, AwaitReview, |_, _| Ok(()))?;
                q.calibrated(step, |tx, t| window(tx, &t.software_id))?;
            }
            ActiveStep::Solidify(step) => {
                q.solidified(step, |_, _| Ok(()))?;
            }
            ActiveStep::Review(_) => break,
            _ => panic!("incorrect restored phase"),
        }
    }
    let ActiveStep::Review(step) = q.cursor(a)? else {
        panic!("expected review")
    };
    assert!(q
        .approved(step, |_, _| Err(HoneyError::ConsentRequired(
            "not signed".into()
        )))
        .is_err());
    let ActiveStep::Review(step) = q.cursor(a)? else {
        panic!("expected review")
    };
    let s5 = q.approved(step, |_, _| Ok(()))?;
    assert_eq!(s5.task().queue_status, "completed");
    assert_eq!(s5.task().completed_at_ms, Some(42));
    q.apply(&tasks[1].id, QueueAction::Start)?;
    assert_eq!(q.apply(a, QueueAction::Rebuild)?.current_step, 2);
    Ok(())
}

#[test]
fn export_and_clear_one_complete_account() -> HoneyResult<()> {
    let (dir, q) = fixture()?;
    q.enqueue(&[A.into(), B.into()])?;
    let base = q.base()?;
    for id in [A, B] {
        let root = base.join("softwares").join(id);
        for part in ["docs_cache", "scripts", "snapshots", "ledger"] {
            fs::write(root.join(part).join("marker"), id)?;
        }
        q.db.with_conn_sync(|conn|{
            window(conn,id)?;
            for sql in [
                "INSERT INTO workflows(id,software_id,name,region_lock_json,status,created_at,updated_at) VALUES(?1,?1,'w','{}','draft','','')",
                "INSERT INTO workflow_steps(id,workflow_id,step_index,summary_title,action_kind,action_payload_json) VALUES(?1,?1,1,'test','x','{}')",
                "INSERT INTO replay_runs(run_id,workflow_id,status,region_lock_json,opts_json,created_at,updated_at) VALUES(?1,?1,'completed','{}','{}','','')",
                "INSERT INTO semantic_regions(id,software_id,window_structure_id,region_name,region_purpose,relative_x,relative_y,width,height,recognition_source,snapshot_crop_path,snapshot_crop_sha256,updated_at_ms)
                    VALUES(?1,?1,?1,'region','menu_bar',0,0,20,20,'human_drawn','crop.png','hash',42)",
                "INSERT INTO capability_scripts(id,software_id,feature_path,primary_channel,fallback_stack_json,bound_region_id,script_json_path,script_sha256,linked_workflow_id,created_at_ms,updated_at_ms)
                    VALUES(?1,?1,'File','uia','[]',?1,'file.json','hash',?1,42,42)",
                "INSERT INTO doc_chunks_fts(chunk_id,software_id,content) VALUES(?1,?1,'test')",
                "INSERT INTO capability_nodes_fts(node_id,software_id,name) VALUES(?1,?1,'test')",
                "INSERT INTO doc_chunks_vec(chunk_id,software_id,embedding) VALUES(?1,?1,zeroblob(1536))",
                "INSERT INTO capability_nodes_vec(node_id,software_id,embedding) VALUES(?1,?1,zeroblob(1536))",
            ]{conn.execute(sql,[id])?;}
            Ok(())
        })?;
    }
    assert!(q.export(A, base).is_err());
    assert!(software_bundle::prepare(base, "../test").is_err());
    let output = q.export(A, dir.path())?;
    let catalog = fs::read_to_string(output.join("catalog.jsonl"))?;
    assert!(
        catalog.contains("workflow_steps")
            && catalog.contains("replay_runs")
            && !catalog.contains(B)
    );
    assert_eq!(fs::read_to_string(output.join("scripts/marker"))?, A);
    q.db.with_conn_sync(|conn| {
        for sql in [
            "UPDATE semantic_regions SET window_structure_id=?2 WHERE id=?1",
            "UPDATE capability_scripts SET bound_region_id=?2 WHERE id=?1",
            "UPDATE capability_scripts SET linked_workflow_id=?2 WHERE id=?1",
        ] {
            assert!(conn.execute(sql, (A, B)).is_err());
        }
        software_bundle::clear(conn, Some(base), A)?;
        for table in [
            "software_assets",
            "workflows",
            "workflow_steps",
            "replay_runs",
            "semantic_regions",
            "capability_scripts",
            "doc_chunks_fts",
            "capability_nodes_fts",
            "doc_chunks_vec",
            "capability_nodes_vec",
        ] {
            let key = match table {
                "software_assets" => "id",
                "workflow_steps" | "replay_runs" => "workflow_id",
                _ => "software_id",
            };
            let ids = conn
                .prepare(&format!("SELECT {key} FROM {table}"))?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(ids, [B], "{table}");
        }
        Ok(())
    })?;
    assert!(!base.join("softwares").join(A).exists());
    assert_eq!(
        fs::read_to_string(base.join("softwares").join(B).join("ledger/marker"))?,
        B
    );
    Ok(())
}

#[test]
fn interrupted_cleanup_is_retried_without_touching_other_accounts() -> HoneyResult<()> {
    let (_dir, q) = fixture()?;
    q.enqueue(&[A.into(), B.into()])?;
    let root = q.base()?.join("softwares");
    let marker = root.join(B).join("ledger/marker");
    fs::write(&marker, "preserve")?;
    // Simulate interruption after the delete transaction, before filesystem cleanup.
    q.write(|tx, _| {
        tx.execute("INSERT INTO pending_software_cleanup VALUES(?1)", [A])?;
        tx.execute("DELETE FROM software_assets WHERE id=?1", [A])?;
        Ok(())
    })?;
    let pending = root.join(A);
    let parked = root.join("parked");
    fs::rename(&pending, &parked)?;
    fs::write(&pending, "not a directory")?;
    assert!(q.recover().is_err());
    assert_eq!(fs::read_to_string(&pending)?, "not a directory");
    fs::remove_file(&pending)?;
    fs::rename(&parked, &pending)?;
    q.recover()?;
    assert!(!pending.exists());
    assert_eq!(fs::read_to_string(marker)?, "preserve");
    assert!(q.db.with_conn_sync(|c| Ok(c.query_row(
        "SELECT count(*)=0 FROM pending_software_cleanup",
        [],
        |r| r.get::<_, bool>(0)
    )?))?);
    Ok(())
}

#[test]
fn rebuild_revokes_execution_rights_and_keeps_another_account_intact() -> HoneyResult<()> {
    let (_dir, q) = fixture()?;
    let tasks = q.enqueue(&[A.into(), B.into()])?;
    q.write(|tx, _| {
        for id in [A, B] {
            tx.execute(
                "INSERT INTO community_scripts(id,software_id,source_platform,source_url,title,
                 static_audit_json,local_snapshot_path,pinned_sha256,adoption_status,direct_exec_authorized,
                 reviewed_by_human_at_ms,created_at_ms,updated_at_ms)
                 VALUES(?1,?1,'github','example','test','{}','local',?2,'direct_exec_authorized',1,1,1,1)",
                (id, "a".repeat(64)),
            )?;
            tx.execute(
                "INSERT INTO interface_probes(id,software_id,interface_kind,identifier,probe_stage,
                 probe_command_json,approved_command_sha256,human_approved_probe,verification_status,
                 evidence_exit_code,evidence_excerpt,evidence_sha256,evidence_file_path,adoption_status,
                 created_at_ms,updated_at_ms)
                 VALUES(?1,?1,'cli','test','agent_live_readonly','{}',?2,1,'verified_ok',
                 0,'ok',?2,'evidence','adopted',1,1)",
                (id, "b".repeat(64)),
            )?;
        }
        assert!(tx.execute("UPDATE interface_probes SET probe_command_json='changed'", []).is_err());
        assert!(tx.execute("UPDATE community_scripts SET pinned_sha256=NULL", []).is_err());
        Ok(())
    })?;
    q.apply(&tasks[0].id, QueueAction::Abort)?;
    q.apply(&tasks[0].id, QueueAction::Rebuild)?;
    q.db.with_conn_sync(|c| {
        for id in [A, B] {
            let flags = c.query_row(
                "SELECT human_approved_probe,direct_exec_authorized FROM interface_probes p
                 JOIN community_scripts s ON s.software_id=p.software_id WHERE p.software_id=?1",
                [id],
                |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?)),
            )?;
            assert_eq!(flags, (id == B, id == B));
        }
        Ok(())
    })
}

use crate::honey::{
    community_audit as community, interface_probe as probes, region::ScreenRect,
    ui_structure as structure,
};

fn research_fixture() -> HoneyResult<(
    tempfile::TempDir,
    OnboardingQueue,
    OnboardingQueueItem,
    probes::InterfaceProbe,
)> {
    let (dir, q) = fixture()?;
    let task = q.enqueue(&[A.into()])?.remove(0);
    let task = q.apply(&task.id, QueueAction::Start)?;
    q.write(|c, _| {
        c.execute(
            "UPDATE software_assets SET practice_dir=?1 WHERE id=?2",
            (dir.path().display().to_string(), A),
        )?;
        Ok(())
    })?;
    q.checkpoint(&task.id, Checkpoint::ResearchStarted, |_, _| Ok(()))?;
    let rows = probes::persist_static(
        &q,
        &task,
        vec![
            ("uia", "toolbar".into(), true),
            ("com", "Excel.Application".into(), false),
        ],
    )?;
    assert_eq!(rows[0].verification_status, "doc_only");
    assert_eq!(rows[1].verification_status, "untested");
    probes::decide(&q, &rows[1].id, probes::AdoptionDecision::Rejected, None)?;
    Ok((
        dir,
        q,
        task,
        rows.into_iter().next().expect("static fixture"),
    ))
}
fn request(t: &OnboardingQueueItem) -> probes::LiveProbeDraftInput {
    probes::LiveProbeDraftInput {
        task_id: t.id.clone(),
        software_id: A.into(),
        identifier: "toolbar".into(),
        hwnd: Some(31),
        timeout_ms: 1200,
        doc_chunk_id: None,
    }
}

#[test]
fn live_probe_refusals_never_cross_the_process_boundary() -> HoneyResult<()> {
    let (dir, q, t, _) = research_fixture()?;
    let shell = dir.path().join("system.exe");
    let mut input = request(&t);
    input.doc_chunk_id = Some("missing".into());
    assert!(probes::draft(&q, input, &shell).is_err());
    let mut input = request(&t);
    input.identifier = "cmd /c echo invalid".into();
    assert!(probes::draft(&q, input, &shell).is_err());
    let p = probes::draft(&q, request(&t), &shell)?;
    assert!(!p.human_approved_probe);
    let calls = std::cell::Cell::new(0);
    let run = |id: &str, hash: &str| {
        probes::simulate(&q, id, hash, &shell, || {
            calls.set(calls.get() + 1);
            probes::Output {
                code: Some(0),
                bytes: b"ControlType.ToolBar".to_vec(),
            }
        })
    };
    assert!(run(&p.id, "").is_err());
    assert!(run(&p.id, &"a".repeat(64)).is_err());
    let tampered = p.probe_command_json.replace("system.exe", "cmd.exe");
    q.write(|c, _| {
        c.execute(
            "UPDATE interface_probes SET probe_command_json=?1 WHERE id=?2",
            (&tampered, &p.id),
        )?;
        Ok(())
    })?;
    assert!(run(&p.id, &p.command_sha256).is_err());
    assert!(run(&p.id, &probes::digest(tampered.as_bytes())).is_err());
    let stale = probes::draft(&q, request(&t), &shell)?;
    q.apply(&t.id, QueueAction::Pause)?;
    assert!(run(&stale.id, &stale.command_sha256).is_err());
    q.apply(&t.id, QueueAction::Abort)?;
    let next = q.apply(&t.id, QueueAction::Rebuild)?;
    q.apply(&next.id, QueueAction::Start)?;
    assert!(run(&stale.id, &stale.command_sha256).is_err());
    assert_eq!(calls.get(), 0);
    Ok(())
}

#[test]
fn failed_timeout_or_empty_data_cannot_verify() -> HoneyResult<()> {
    let (dir, q, t, _) = research_fixture()?;
    let shell = dir.path().join("system.exe");
    for (code, text) in [
        (Some(1), "ControlType.ToolBar"),
        (None, "timeout"),
        (Some(0), "  "),
        (Some(0), "unexpected"),
    ] {
        let p = probes::draft(&q, request(&t), &shell)?;
        let out = probes::simulate(&q, &p.id, &p.command_sha256, &shell, || probes::Output {
            code,
            bytes: text.as_bytes().to_vec(),
        })?;
        assert_eq!(out.verification_status, "verified_failed");
        assert!(probes::decide(&q, &p.id, probes::AdoptionDecision::Adopted, None).is_err());
        assert!(
            probes::simulate(&q, &p.id, &p.command_sha256, &shell, || panic!("replay")).is_err()
        );
    }
    Ok(())
}

#[test]
fn approval_cannot_follow_a_changed_practice_dir_or_document() -> HoneyResult<()> {
    let (dir, q, t, _) = research_fixture()?;
    let shell = dir.path().join("system.exe");
    q.write(|c,_|{
        c.execute("INSERT INTO doc_chunks(id,software_id,source_file,chunk_index,content,content_hash) VALUES('manual',?1,'readme',0,'read only','hash')",[A])?;
        Ok(())
    })?;
    let mut input = request(&t);
    input.doc_chunk_id = Some("manual".into());
    let p = probes::draft(&q, input, &shell)?;
    let refused = || {
        probes::simulate(&q, &p.id, &p.command_sha256, &shell, || {
            panic!("stale query executed")
        })
    };
    q.write(|c, _| {
        c.execute("UPDATE doc_chunks SET content='changed'", [])?;
        Ok(())
    })?;
    assert!(refused().is_err());
    q.write(|c, _| {
        c.execute("UPDATE doc_chunks SET content='read only'", [])?;
        c.execute(
            "UPDATE software_assets SET practice_dir=?1 WHERE id=?2",
            (q.base()?.display().to_string(), A),
        )?;
        Ok(())
    })?;
    assert!(refused().is_err());
    Ok(())
}

#[test]
fn script_pin_requires_separate_consent_and_original_bytes() -> HoneyResult<()> {
    use community::ScriptAdoptionDecision::*;
    let (_dir, q, t, p) = research_fixture()?;
    let script = community::register(
        &q,
        community::CommunityScriptInput {
            software_id: A.into(),
            task_id: t.id.clone(),
            title: "sample".into(),
            source_url: "https://example.org".into(),
            source_platform: "other".into(),
            source: "Remove-Item x".into(),
            license: None,
            coverage_summary: None,
            maintenance_status: None,
            trust_rating: None,
        },
    )?;
    assert!(script.static_audit_json.contains("file_delete"));
    assert!(community::decide(&q, &script.id, DirectExecAuthorized, false).is_err());
    fs::write(&script.local_snapshot_path, "new content")?;
    assert!(community::decide(&q, &script.id, DirectExecAuthorized, true).is_err());
    fs::remove_file(&script.local_snapshot_path)?;
    assert!(community::decide(&q, &script.id, DirectExecAuthorized, true).is_err());
    fs::write(&script.local_snapshot_path, "Remove-Item x")?;
    let pin = community::decide(&q, &script.id, DirectExecAuthorized, true)?;
    assert_eq!(pin.pinned_sha256, Some(probes::digest(b"Remove-Item x")));
    for d in [ReferenceOnly, RecipeOnly] {
        let revoked = community::decide(&q, &script.id, d, false)?;
        assert!(!revoked.direct_exec_authorized && revoked.pinned_sha256.is_none());
    }
    assert_eq!(q.overview()?.items[0].current_step, 2);
    probes::decide(&q, &p.id, probes::AdoptionDecision::ReferenceOnly, None)?;
    assert_eq!(q.overview()?.items[0].current_step, 3);
    Ok(())
}

#[test]
fn launches_proposals_and_evidence_are_independent_and_scoped() -> HoneyResult<()> {
    use structure::*;
    let (dir, q, t, static_row) = research_fixture()?;
    let shell = dir.path().join("system.exe");
    let draft = probes::draft(&q, request(&t), &shell)?;
    let grant = LaunchConfirmation {
        software_id: A.into(),
        task_id: t.id.clone(),
        window_key: "main".into(),
        instruction: "Open".into(),
        launch_confirmed: true,
        windows: vec![],
    };
    let covered_now = || q.write(|c, _| covered(&q, c, &grant, 31, "toolbar"));
    probes::decide(&q, &static_row.id, probes::AdoptionDecision::Adopted, None)?;
    assert!(!covered_now()?);
    let live = probes::simulate(&q, &draft.id, &draft.command_sha256, &shell, || {
        probes::Output {
            code: Some(0),
            bytes: b"ControlType.ToolBar\r\n".to_vec(),
        }
    })?;
    assert_eq!(live.verification_status, "verified_ok");
    assert_eq!(
        Some(probes::digest(&fs::read(
            live.evidence_file_path.as_ref().expect("log")
        )?)),
        live.evidence_sha256
    );
    assert!(!covered_now()?);
    probes::decide(&q, &live.id, probes::AdoptionDecision::Adopted, None)?;
    assert!(covered_now()?);
    assert!(!q.write(|c, _| covered(&q, c, &grant, 99, "toolbar"))?);
    let log = live.evidence_file_path.as_ref().expect("log");
    fs::write(log, b"substituted")?;
    assert!(!covered_now()?);
    fs::write(log, b"ControlType.ToolBar\r\n")?;
    let mut calls = 0;
    let mut slot = None;
    if authorized(&mut slot, A, &t.id).is_ok() {
        calls += 1;
    }
    assert_eq!(calls, 0);
    q.checkpoint(&t.id, Checkpoint::AwaitLaunch, |_, _| Ok(()))?;
    q.checkpoint(&t.id, Checkpoint::AwaitReview, |_, _| Ok(()))?;
    let file = dir.path().join("proposal.png");
    let snapshots = q.base()?.join("softwares").join(A).join("snapshots");
    let make = || -> HoneyResult<Review> {
        image::RgbaImage::new(40, 20).save(&file).expect("baseline");
        Ok(Review {
            launch: grant.clone(),
            proposal: Some(WindowStructureProposal {
                software_id: A.into(),
                proposal_id: "test".into(),
                hwnd: 31,
                window_title: "test".into(),
                dpi_scale: 1.0,
                baseline_path: file.display().to_string(),
                baseline_sha256: probes::digest(&fs::read(&file)?),
                width: 40,
                height: 20,
                uia_completeness: "complete".into(),
                regions: vec![],
            }),
        })
    };
    let cancelled = make()?;
    q.apply(&t.id, QueueAction::CancelCalibration)?;
    drop(cancelled);
    assert!(!file.exists());
    assert_eq!(fs::read_dir(&snapshots)?.count(), 0);
    q.checkpoint(&t.id, Checkpoint::AwaitReview, |_, _| Ok(()))?;
    let mut review = make()?;
    let input = |sid: &str, width: u32| SaveCalibratedRegionsInput {
        software_id: sid.into(),
        proposal_id: "test".into(),
        regions: vec![RegionDraft {
            region_name: "adjusted".into(),
            region_purpose: "toolbar".into(),
            bounds: ScreenRect {
                x: 1,
                y: 1,
                width,
                height: 5,
            },
            recognition_source: "human_adjusted".into(),
            collapsed_by_interface: true,
            human_verified: true,
        }],
    };
    assert!(publish(&q, &review, input(B, 10)).is_err());
    assert!(publish(&q, &review, input(A, 40)).is_err());
    let mut bad = input(A, 10);
    bad.regions[0].region_purpose = "invalid".into();
    assert!(publish(&q, &review, bad).is_err());
    assert_eq!(fs::read_dir(&snapshots)?.count(), 0);
    let mut valid = input(A, 10);
    let mut original = valid.regions[0].clone();
    original.region_name = "Detected toolbar".into();
    original.bounds.x = 15;
    original.recognition_source = "uia_auto".into();
    review
        .proposal
        .as_mut()
        .expect("proposal")
        .regions
        .push(original.clone());
    valid.regions.push(original);
    let saved = publish(&q, &review, valid)?;
    assert!(saved.auto_narrowed_by_2b);
    assert_eq!(q.overview()?.items[0].current_step, 4);
    assert_eq!(fs::read_dir(&snapshots)?.count(), 3);
    assert_eq!(
        probes::digest(&fs::read(&saved.baseline_snapshot_path)?),
        saved.baseline_snapshot_sha256
    );
    let details = list(&q, A)?;
    let crop = &details[0].regions[0];
    assert!(details[0].regions[1].region.collapsed_by_interface);
    assert!(!crop.region.collapsed_by_interface);
    assert_eq!(
        probes::digest(&fs::read(&crop.snapshot_crop_path)?),
        crop.snapshot_crop_sha256
    );
    assert_eq!(
        image::image_dimensions(&crop.snapshot_crop_path).expect("crop"),
        (10, 5)
    );
    assert!(list(&q, B)?.is_empty());
    Ok(())
}

#[path = "catalog_tests.rs"]
mod catalog_tests;
