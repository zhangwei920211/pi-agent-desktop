//! Per-software storage. Call from the blocking pool with the DB connection held.
use super::error::{HoneyError, HoneyResult};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::fs;
use std::path::{Path, PathBuf};

const PARTS: [&str; 4] = ["docs_cache", "snapshots", "scripts", "ledger"];

fn invalid(reason: &str) -> HoneyError {
    HoneyError::InvalidInput(reason.into())
}

pub(super) fn checked_dir(path: &Path, create: bool) -> HoneyResult<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(false);
            }
            fs::create_dir(path)?;
            fs::symlink_metadata(path)?
        }
        Err(e) => return Err(e.into()),
    };
    if !meta.is_dir() || linked(&meta) {
        return Err(invalid("expected a private software directory"));
    }
    Ok(true)
}

pub(super) fn linked(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.is_symlink()
}

fn root_for(base: &Path, id: &str, create: bool) -> HoneyResult<Option<PathBuf>> {
    if !uuid::Uuid::parse_str(id).is_ok_and(|v| v.to_string() == id) {
        return Err(invalid("invalid software UUID"));
    }
    let parent = base.join("softwares");
    let root = parent.join(id);
    if !checked_dir(&parent, create)? || !checked_dir(&root, create)? {
        return Ok(None);
    }
    Ok(Some(root))
}

pub(super) fn prepare(base: &Path, id: &str) -> HoneyResult<PathBuf> {
    let root = root_for(base, id, true)?.ok_or_else(|| invalid("missing software directory"))?;
    for part in PARTS {
        checked_dir(&root.join(part), true)?;
    }
    Ok(root)
}

// Do not follow junctions or copy arbitrary files outside the four managed trees.
fn walk(source: &Path, dest: Option<&Path>) -> HoneyResult<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        let target = dest.map(|d| d.join(entry.file_name()));
        if linked(&meta) {
            return Err(invalid("linked software content"));
        }
        if meta.is_dir() {
            if let Some(d) = &target {
                fs::create_dir(d)?;
            }
            walk(&path, target.as_deref())?;
        } else if meta.is_file() {
            if let Some(d) = target {
                fs::copy(path, d)?;
            }
        } else {
            return Err(invalid("unsupported software content"));
        }
    }
    Ok(())
}

fn check_owner(conn: &Connection, id: &str) -> HoneyResult<()> {
    if !conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM software_assets WHERE id=?1)",
        [id],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(invalid("unknown software"));
    }
    let invalid_ref: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM capability_nodes n JOIN capability_nodes p ON n.parent_id=p.id
            WHERE n.software_id<>p.software_id AND ?1 IN(n.software_id,p.software_id)
          UNION ALL SELECT 1 FROM workflow_steps s JOIN workflows w ON w.id=s.workflow_id
            JOIN capability_nodes n ON n.id=s.capability_node_id
            WHERE n.software_id<>w.software_id AND ?1 IN(n.software_id,w.software_id))",
        [id],
        |r| r.get(0),
    )?;
    if invalid_ref {
        return Err(invalid("legacy cross-software reference"));
    }
    let active: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM onboarding_queue WHERE software_id=?1 AND queue_status='active')",
        [id],
        |r| r.get(0),
    )?;
    if active {
        return Err(HoneyError::ChannelConflict("pause onboarding first".into()));
    }
    Ok(())
}

pub(super) fn clear(conn: &Connection, base: Option<&Path>, id: &str) -> HoneyResult<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    check_owner(&tx, id)?;
    if let Some(dir) = base {
        root_for(dir, id, false)?;
        tx.execute("INSERT INTO pending_software_cleanup VALUES(?1)", [id])?;
    }
    for table in [
        "capability_scripts",
        "workflows",
        "doc_chunks_vec",
        "doc_chunks_fts",
        "capability_nodes_vec",
        "capability_nodes_fts",
    ] {
        tx.execute(&format!("DELETE FROM {table} WHERE software_id=?1"), [id])?;
    }
    tx.execute("DELETE FROM software_assets WHERE id=?1", [id])?;
    tx.commit()?;
    if let Some(dir) = base {
        finish_cleanup(conn, dir, id)?;
    }
    Ok(())
}

fn finish_cleanup(conn: &Connection, base: &Path, id: &str) -> HoneyResult<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if tx.execute(
        "DELETE FROM pending_software_cleanup WHERE software_id=?1",
        [id],
    )? == 1
    {
        if let Some(root) = root_for(base, id, false)? {
            walk(&root, None)?;
            fs::remove_dir_all(root)?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn retry_cleanup(conn: &Connection, base: &Path) -> HoneyResult<()> {
    let ids = conn
        .prepare("SELECT software_id FROM pending_software_cleanup")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut failure = None;
    for id in ids {
        if let Err(err) = finish_cleanup(conn, base, &id) {
            failure = Some(err);
        }
    }
    failure.map_or(Ok(()), Err)
}

pub(super) fn export(
    conn: &Connection,
    base: &Path,
    id: &str,
    dest: &Path,
) -> HoneyResult<PathBuf> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    check_owner(&tx, id)?;
    if !dest.is_absolute()
        || dest
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(invalid("absolute export directory required"));
    }
    let dest = dest.canonicalize()?;
    let base_path = base.canonicalize()?;
    if dest.starts_with(&base_path)
        || (cfg!(windows)
            && Path::new(&dest.to_string_lossy().to_lowercase())
                .starts_with(base_path.to_string_lossy().to_lowercase()))
    {
        return Err(invalid("export outside Honey data directory"));
    }
    let root = prepare(base, id)?;
    let output = dest.join(format!("honey-{id}-{}", uuid::Uuid::new_v4()));
    let stage = dest.join(format!(".honey-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&stage)?;
    let result = (|| -> HoneyResult<()> {
        for part in PARTS {
            let target = stage.join(part);
            fs::create_dir(&target)?;
            walk(&root.join(part), Some(&target))?;
        }
        // Stream business rows, excluding global audit and rebuildable search indexes.
        use std::io::Write;
        let mut file = std::io::BufWriter::new(fs::File::create(stage.join("catalog.jsonl"))?);
        for table in [
            "software_assets",
            "capability_nodes",
            "doc_chunks",
            "workflows",
            "workflow_steps",
            "replay_runs",
            "onboarding_queue",
            "interface_probes",
            "community_scripts",
            "window_structures",
            "semantic_regions",
            "capability_scripts",
            "capability_ledger_entries",
        ] {
            let filter = match table {
                "software_assets" => "id=?1",
                "workflow_steps" | "replay_runs" => {
                    "workflow_id IN (SELECT id FROM workflows WHERE software_id=?1)"
                }
                _ => "software_id=?1",
            };
            let mut stmt = tx.prepare(&format!("SELECT * FROM {table} WHERE {filter}"))?;
            let mut rows = stmt.query([id])?;
            while let Some(row) = rows.next()? {
                let mut values = serde_json::Map::new();
                for (i, name) in row.as_ref().column_names().into_iter().enumerate() {
                    use rusqlite::types::Value;
                    let value = match row.get::<_, Value>(i)? {
                        Value::Null => serde_json::Value::Null,
                        Value::Integer(n) => n.into(),
                        Value::Real(n) => n.into(),
                        Value::Text(s) => s.into(),
                        Value::Blob(_) => return Err(invalid("unexpected binary column")),
                    };
                    values.insert(name.to_owned(), value);
                }
                writeln!(file, "{}", serde_json::json!({"table":table,"row":values}))?;
            }
        }
        file.flush()?;
        drop(file);
        tx.commit()?;
        fs::rename(&stage, &output)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result.map(|()| output)
}
