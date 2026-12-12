use super::*;
use tempfile::tempdir;

const V2: &str = r#"
    PRAGMA user_version = 2;
    CREATE TABLE usage (
        key TEXT PRIMARY KEY, on_click TEXT, count INTEGER NOT NULL DEFAULT 1,
        last_used_at TEXT NOT NULL DEFAULT (datetime('now')), item_json TEXT NOT NULL
    );
    CREATE INDEX usage_on_click ON usage(on_click, key);
    CREATE TABLE defaults (scope TEXT PRIMARY KEY, action_id TEXT NOT NULL);
    INSERT INTO defaults VALUES ('file-search', 'terminal');
    INSERT INTO usage (key, on_click, count, item_json) VALUES
        ('A', '{"type":"run","cmd":"x"}', 4, '{}'),
        ('B', '{"cmd":"x","type":"run"}', 3, '{}'),
        ('C', '{"type":"copy","text":"secret"}', 3, '{}'),
        ('D', NULL, 1, '{}'),
        ('E', 'broken', 1, '{}');
"#;

fn check_import(conn: &Connection) {
    assert_eq!(version(conn).unwrap(), SCHEMA_VERSION);
    let (rows, count): (u32, u32) = conn
        .query_row("SELECT count(*), sum(count) FROM usage", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!((rows, count), (1, 7));
    let key: String = conn
        .query_row("SELECT on_click FROM usage", [], |r| r.get(0))
        .unwrap();
    assert_eq!(key, r#"{"type":"run","cmd":"x"}"#);
    let default: String = conn
        .query_row(
            "SELECT action_id FROM defaults WHERE scope = 'file-search'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(default, "terminal");
}

#[test]
fn upgrade_merges_titles_once_and_keeps_defaults() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(V2).unwrap();
    prepare(&mut conn, None).unwrap();
    prepare(&mut conn, None).unwrap();
    check_import(&conn);
    assert!(conn.table_exists(None, "usage_legacy").unwrap());
}

#[test]
fn import_reads_the_original_usage_file_including_its_wal() {
    let dir = tempdir().unwrap();
    let old = Connection::open(dir.path().join("usage.db")).unwrap();
    old.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    old.execute_batch(V2).unwrap();
    let mut conn = Connection::open_in_memory().unwrap();
    prepare(&mut conn, Some(dir.path())).unwrap();
    check_import(&conn);
    assert_eq!(version(&old).unwrap(), 2);
    conn.execute_batch("DELETE FROM usage; DELETE FROM defaults;")
        .unwrap();
    prepare(&mut conn, Some(dir.path())).unwrap();
    assert!(
        !conn
            .prepare("SELECT 1 FROM usage")
            .unwrap()
            .exists([])
            .unwrap()
    );
    assert!(
        !conn
            .prepare("SELECT 1 FROM defaults")
            .unwrap()
            .exists([])
            .unwrap()
    );
}

#[test]
fn pre_xdg_state_takes_precedence_over_usage_db() {
    let dir = tempdir().unwrap();
    let old = Connection::open(dir.path().join("usage.db")).unwrap();
    old.execute_batch(V2).unwrap();
    let mut state = Connection::open(dir.path().join("state.db")).unwrap();
    prepare(&mut state, None).unwrap();
    state
        .execute(
            "INSERT INTO usage (on_click) VALUES (?1)",
            [r#"{"type":"run","cmd":"new"}"#],
        )
        .unwrap();

    let mut conn = Connection::open_in_memory().unwrap();
    prepare(&mut conn, Some(dir.path())).unwrap();
    let key: String = conn
        .query_one("SELECT on_click FROM usage", [], |row| row.get(0))
        .unwrap();
    assert_eq!(key, r#"{"type":"run","cmd":"new"}"#);
    assert!(
        !conn
            .prepare("SELECT 1 FROM defaults")
            .unwrap()
            .exists([])
            .unwrap()
    );
}

#[test]
fn a_failed_import_rolls_back_and_can_be_retried() {
    let dir = tempdir().unwrap();
    let old = Connection::open(dir.path().join("state.db")).unwrap();
    old.execute_batch(V2).unwrap();
    old.execute_batch("ALTER TABLE defaults RENAME COLUMN scope TO invalid;")
        .unwrap();
    let mut conn = Connection::open_in_memory().unwrap();
    assert!(prepare(&mut conn, Some(dir.path())).is_err());
    assert_eq!(version(&conn).unwrap(), 0);
    assert!(!conn.table_exists(None, "usage").unwrap());
    old.execute_batch("ALTER TABLE defaults RENAME COLUMN invalid TO scope;")
        .unwrap();
    prepare(&mut conn, Some(dir.path())).unwrap();
    check_import(&conn);
}

#[test]
fn a_future_version_is_left_intact() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(V2).unwrap();
    conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    assert!(prepare(&mut conn, None).is_err());
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION + 1);
    assert!(
        conn.prepare("SELECT 1 FROM usage WHERE key = 'A'")
            .unwrap()
            .exists([])
            .unwrap()
    );
    assert!(
        conn.prepare("SELECT 1 FROM defaults WHERE scope = 'file-search'")
            .unwrap()
            .exists([])
            .unwrap()
    );
}

#[test]
fn pre_json_commands_preserve_arguments_and_counts_saturate() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE usage (key TEXT PRIMARY KEY, count INTEGER);
         INSERT INTO usage VALUES ('run:a:b', 4294967296), ('copy:a:b', 1);",
    )
    .unwrap();
    prepare(&mut conn, None).unwrap();
    let key = UsageKey::from_legacy("run:a:b").unwrap();
    usage::increment(&conn, &key, 1).unwrap();
    let count: u32 = conn
        .query_row(
            "SELECT count FROM usage WHERE on_click = ?1",
            [r#"{"type":"run","cmd":"a:b"}"#],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, u32::MAX);
}
