//! engine::db 集成测试（task-002 §E）。
//!
//! 统一用 `tempfile::tempdir()` 造临时数据目录，禁止触碰真实 `%LOCALAPPDATA%`；
//! 不依赖网络 / 真实 C 盘 / 真实注册表。

use engine::db::conn::open;
use rusqlite::Connection;

/// 读取 PRAGMA user_version
fn user_version(conn: &Connection) -> i64 {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("read user_version")
}

/// 插入一条最小 scan_session，返回其 id
fn insert_session(conn: &Connection) -> i64 {
    conn.execute(
        "INSERT INTO scan_session (started_at, status, scope) VALUES (?1, ?2, ?3)",
        rusqlite::params![1000i64, "finished", "full"],
    )
    .expect("insert session");
    conn.last_insert_rowid()
}

/// 插入一条最小 cleanup_item
fn insert_item(conn: &Connection, session_id: i64) {
    conn.execute(
        "INSERT INTO cleanup_item
            (session_id, module_code, category, path, risk_level, description)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![
            session_id,
            "A",
            "npm_cache",
            r"C:\tmp\cache",
            "L1",
            "测试清理项"
        ],
    )
    .expect("insert item");
}

/// 插入一条最小 cleanup_task，返回其 id
fn insert_task(conn: &Connection, session_id: i64) -> i64 {
    conn.execute(
        "INSERT INTO cleanup_task
            (session_id, started_at, finished_at, disk_before_bytes, disk_after_bytes,
             dry_run_snapshot, safebox_enabled)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![session_id, 1000i64, 2000i64, 100_000i64, 90_000i64, "[]", 1i64],
    )
    .expect("insert task");
    conn.last_insert_rowid()
}

#[test]
fn opens_and_creates_db_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let conn = open(dir.path()).expect("open db");
    drop(conn);

    let db_file = dir.path().join("data").join("cdiskcleaner.db");
    assert!(
        db_file.exists(),
        "应在 <data_root>/data/cdiskcleaner.db 创建库文件"
    );
    // tempdir 自动清理
    dir.close().expect("close tempdir");
}

/// task-078：v4 加了 `user_rules`，业务表从 9 张变 10 张。
///
/// 断言从「数量 == 9」改成「名字集合完全相等」：数量对得上但**换了一张表**
/// （比如误删一张、多加一张）时，只比数量会假绿。集合比较能同时钉住「不多不少」。
#[test]
fn creates_all_business_tables() {
    let dir = tempfile::tempdir().expect("tempdir");
    let conn = open(dir.path()).expect("open db");

    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .expect("prepare");
    let actual: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query")
        .filter_map(|r| r.ok())
        .collect();

    let mut expected: Vec<String> = [
        // v1（task-002）
        "audit_log",
        "cleanup_item",
        "cleanup_plan",
        "cleanup_task",
        "registry_backup",
        "rules_meta",
        "safe_box",
        "scan_session",
        "settings",
        // v4（task-078）
        "user_rules",
        // v5（task-083）
        "software_inventory",
        // v6（task-084）
        "bigfiles_target_space",
        "duplicate_files",
        // v7（task-084 C2 草稿暂存）
        "draft_selections",
        // v9（task-086 5.5 / 5.8：增量扫描缓存 + 通知历史）
        "scan_cache",
        "notification_history",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    expected.sort();

    assert_eq!(
        actual, expected,
        "业务表集合应完全一致（sqlite_sequence 不计入）"
    );
}

#[test]
fn foreign_keys_pragma_on() {
    let dir = tempfile::tempdir().expect("tempdir");
    let conn = open(dir.path()).expect("open db");

    let fk: i64 = conn
        .pragma_query_value(None, "foreign_keys", |row| row.get(0))
        .expect("pragma foreign_keys");
    assert_eq!(fk, 1, "外键约束必须开启");
}

#[test]
fn user_version_bumped_to_latest() {
    let dir = tempfile::tempdir().expect("tempdir");
    let conn = open(dir.path()).expect("open db");

    // task-056：v2 加了 safe_box.restored_at（版本号 1 → 2）。
    // task-077：v3 加了 cleanup_item.drive_letter 派生列（版本号 2 → 3）。
    // task-078：v4 加了 user_rules 表（版本号 3 → 4）。
    // task-083：v5 加了 software_inventory 表（版本号 4 → 5）。
    // task-084：v6 加了 bigfiles_v2 表（版本号 5 → 6）。
    // task-084 C2：v7 加了 draft_selections 表（版本号 6 → 7）。
    // task-086：v8 加了 audit_log.session_id 列与索引（版本号 7 → 8）。
    // task-086：v9 加了 scan_cache + notification_history（版本号 8 → 9）。
    // issue #56：v10 为 registry_backup 增加值名/值数据/结果（版本号 9 → 10）。
    assert_eq!(
        user_version(&conn),
        10,
        "首次迁移后 user_version 应为最新版 10"
    );
}

#[test]
fn migration_is_idempotent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = open(dir.path()).expect("first open");
    drop(first);

    // 第二次打开同一数据目录：不再执行任何迁移，仍 Ok 且版本不变
    let second = open(dir.path()).expect("second open should succeed (idempotent)");
    assert_eq!(
        user_version(&second),
        10,
        "重复打开后 user_version 不应变化"
    );
}

/// task-056：v1 库（无 `restored_at` 列）升级到 v2 —— 不报错、旧数据保留、新列为 NULL。
///
/// 这是发版后真实会发生的路径：用户装过 v0.1.6，库里已有 in_box 行，
/// 升级到含 v2 迁移的版本后首次启动必须平滑升级。
#[test]
fn migrate_v1_to_v2_preserves_existing_rows() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 手工造一个「停在 v1」的库：只跑 v1 SQL + user_version=1，再塞一条 in_box 行。
    // 注意路径必须与 `conn::open` 一致：`<data_root>/data/cdiskcleaner.db`。
    {
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).expect("create data dir");
        let raw = Connection::open(data_dir.join("cdiskcleaner.db")).expect("open raw db");
        raw.execute_batch(include_str!("../src/db/migrations/v1__init.sql"))
            .expect("apply v1 schema");
        raw.pragma_update(None, "user_version", 1)
            .expect("pin user_version=1");
        raw.execute(
            "INSERT INTO safe_box
                (original_path, safe_rel_path, size_bytes, quarantined_at, expires_at, status)
             VALUES ('C:\\old\\legacy.tmp', 'legacy.tmp', 100, 1000, 87400, 'in_box')",
            [],
        )
        .expect("insert legacy row");
    }

    // 正常 open 触发 v1 → v2 迁移。
    let conn = open(dir.path()).expect("v1 db should migrate to v2 without error");
    // task-077/078/083/084/086：v1 库会一路升到最新（v2 补 restored_at、v3 补 drive_letter、
    // v4 建 user_rules、v5 建 software_inventory、v6 建 bigfiles_v2、v7 建 draft_selections、
    // v8 补 audit_log.session_id、v9 建 scan_cache / notification_history），
    // 中间不要求停在某个版本——迁移器按版本号连续执行。
    assert_eq!(user_version(&conn), 10, "迁移后 user_version 应为最新 10");

    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM safe_box WHERE status='in_box'",
            [],
            |r| r.get(0),
        )
        .expect("count in_box rows");
    assert_eq!(n, 1, "v1 已有的 in_box 行必须保留");

    let restored_at: Option<i64> = conn
        .query_row("SELECT restored_at FROM safe_box LIMIT 1", [], |r| r.get(0))
        .expect("read restored_at");
    assert_eq!(restored_at, None, "v1 老行的 restored_at 应为 NULL");
}

#[test]
fn rules_meta_rejects_id_not_1() {
    let dir = tempfile::tempdir().expect("tempdir");
    let conn = open(dir.path()).expect("open db");

    // CHECK(id = 1) 单行约束：插入 id = 2 必须触发 IntegrityError
    let result = conn.execute(
        "INSERT INTO rules_meta
            (id, version, checksum_sha256, source_url, downloaded_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![
            2i64,
            "1.0.0",
            "x".repeat(64),
            "https://example/rules_meta.json",
            1000i64
        ],
    );
    match result {
        // rusqlite 0.40：约束冲突以 SqliteFailure 暴露，ErrorCode 映射为 ConstraintViolation
        // （覆盖 CHECK / NOT NULL / UNIQUE / FK 等所有 SQLITE_CONSTRAINT_* 子类）
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::ConstraintViolation => {}
        other => panic!("插入 id=2 的 rules_meta 应触发约束冲突，实际: {other:?}"),
    }

    // 正向：id = 1 可以插入
    conn.execute(
        "INSERT INTO rules_meta
            (id, version, checksum_sha256, source_url, downloaded_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![
            1i64,
            "1.0.0",
            "x".repeat(64),
            "https://example/rules_meta.json",
            1000i64
        ],
    )
    .expect("insert rules_meta id=1");
}

#[test]
fn cleanup_item_cascades_with_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let conn = open(dir.path()).expect("open db");

    let sid = insert_session(&conn);
    insert_item(&conn, sid);
    insert_item(&conn, sid);

    let before: i64 = conn
        .query_row("SELECT count(*) FROM cleanup_item", [], |r| r.get(0))
        .unwrap();
    assert_eq!(before, 2);

    // 删除 session：cleanup_item 应 ON DELETE CASCADE 连带清空
    conn.execute(
        "DELETE FROM scan_session WHERE id = ?1",
        rusqlite::params![sid],
    )
    .expect("delete session");
    let after: i64 = conn
        .query_row("SELECT count(*) FROM cleanup_item", [], |r| r.get(0))
        .unwrap();
    assert_eq!(after, 0, "删除 session 后其下 cleanup_item 必须级联删除");
}

#[test]
fn registry_backup_sets_null_on_task_delete() {
    let dir = tempfile::tempdir().expect("tempdir");
    let conn = open(dir.path()).expect("open db");

    let sid = insert_session(&conn);
    let tid = insert_task(&conn, sid);
    conn.execute(
        "INSERT INTO registry_backup (task_id, reg_path, export_file_path, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![tid, r"HKCU\Software\Test", r"C:\tmp\backup.reg", 1000i64],
    )
    .expect("insert registry_backup");

    // 删除 task：registry_backup.task_id 应 ON DELETE SET NULL，记录本身保留
    conn.execute(
        "DELETE FROM cleanup_task WHERE id = ?1",
        rusqlite::params![tid],
    )
    .expect("delete task");
    let (count, task_id): (i64, Option<i64>) = conn
        .query_row(
            "SELECT count(*), max(task_id) FROM registry_backup",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(count, 1, "任务删除后备份记录应保留");
    assert_eq!(task_id, None, "task_id 应被置 NULL 而非连带删除");
}
