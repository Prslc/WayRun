pub mod defaults;
mod migration;
#[cfg(test)]
mod test_support;
pub mod usage;

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::sync::{LazyLock, Mutex, PoisonError};

use crate::system::fs::{create_dir_private, get_home};

/// Version the tables and stored keys independently of the wire protocol.
const SCHEMA_VERSION: i64 = 3;

/// The schema every open ensures. `usage` holds the per-action launch counts
/// that rank results, `defaults` the remembered Enter actions.
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS usage (
        on_click TEXT PRIMARY KEY,
        count INTEGER NOT NULL DEFAULT 1
    );
    CREATE TABLE IF NOT EXISTS defaults (
        scope TEXT PRIMARY KEY,
        action_id TEXT NOT NULL
    );";

fn open_conn() -> Result<Connection> {
    let dir = dirs::state_dir()
        .context("no state directory")?
        .join("wayrun");
    create_dir_private(&dir).context("creating the wayrun state directory")?;
    let legacy = get_home().ok().map(|home| home.join(".local/share/wayrun"));
    let mut conn = Connection::open(dir.join("state.db"))?;
    migration::prepare(&mut conn, legacy.as_deref())?;
    // WAL keeps a commit off the fsync path in front of the launch line; a
    // refusal (exotic filesystem) must not empty the history, so it is not propagated.
    let _ =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0));
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(conn)
}

/// One connection for the process lifetime, opened lazily and left unset on
/// failure (no `$HOME`, full disk) so history degrades to empty, not a panic.
static DB: LazyLock<Mutex<Option<Connection>>> = LazyLock::new(|| Mutex::new(None));

/// Run `f` on the shared connection, surviving lock poisoning.
pub fn with_db<T>(f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let mut guard = DB.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.is_none() {
        *guard = Some(open_conn()?);
    }
    f(guard.as_ref().expect("opened just above"))
}
