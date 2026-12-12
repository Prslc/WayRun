use std::path::Path;

use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use super::usage::{self, UsageKey};
use super::{SCHEMA, SCHEMA_VERSION};

#[cfg(test)]
mod tests;

fn version(conn: &Connection) -> Result<i64> {
    let version = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    ensure!(
        (0..=SCHEMA_VERSION).contains(&version),
        "unsupported state database version {version}"
    );
    Ok(version)
}

pub(super) fn prepare(conn: &mut Connection, legacy: Option<&Path>) -> Result<()> {
    // Serialize first opens before deciding which history to import.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = version(&tx)?;
    let has_usage = tx.table_exists(None, "usage")?;
    let fresh = current == 0 && !has_usage && !tx.table_exists(None, "defaults")?;
    let upgrade = current < SCHEMA_VERSION && has_usage;
    if upgrade {
        // Retain unrecognized records in the original table for recovery.
        tx.execute_batch("ALTER TABLE usage RENAME TO usage_legacy;")?;
    }
    tx.execute_batch(SCHEMA)?;
    tx.prepare("SELECT scope, action_id FROM defaults")?;
    if upgrade {
        import_usage(&tx, &tx, "usage_legacy")?;
    } else if fresh && let Some(dir) = legacy {
        import_legacy(&tx, dir)?;
    }
    if current < SCHEMA_VERSION {
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    tx.commit()?;
    Ok(())
}

fn import_legacy(target: &Connection, dir: &Path) -> Result<()> {
    // Read one SQLite snapshot, including committed WAL pages. Prefer the
    // pre-XDG state.db over the older title-keyed usage.db.
    for name in ["state.db", "usage.db"] {
        let path = dir.join(name);
        if !path.try_exists()? {
            continue;
        }
        let mut source = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let snapshot = source.transaction()?;
        version(&snapshot)?;
        let has_usage = snapshot.table_exists(None, "usage")?;
        let has_defaults = snapshot.table_exists(None, "defaults")?;
        if !has_usage && !has_defaults {
            continue;
        }
        if has_usage {
            import_usage(&snapshot, target, "usage")?;
        }
        if has_defaults {
            let mut defaults = snapshot.prepare("SELECT scope, action_id FROM defaults")?;
            let mut insert =
                target.prepare("INSERT INTO defaults (scope, action_id) VALUES (?1, ?2)")?;
            let mut rows = defaults.query([])?;
            while let Some(row) = rows.next()? {
                insert.execute(params![row.get_ref(0)?, row.get_ref(1)?])?;
            }
        }
        break;
    }
    Ok(())
}

fn import_usage(source: &Connection, target: &Connection, table: &str) -> Result<()> {
    // The first layout keyed rows directly by command. Later versions
    // reused key for display titles and stored the command in on_click.
    let column = if source.column_exists(None, table, "on_click")? {
        "on_click"
    } else {
        "key"
    };
    let mut stmt = source.prepare(&format!("SELECT {column}, count FROM {table}"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let Ok(raw) = row.get_ref(0)?.as_str() else {
            continue;
        };
        let Ok(count) = row.get_ref(1)?.as_i64() else {
            continue;
        };
        if count > 0
            && let Some(key) = UsageKey::from_legacy(raw)
        {
            usage::increment(target, &key, u32::try_from(count).unwrap_or(u32::MAX))?;
        }
    }
    Ok(())
}
