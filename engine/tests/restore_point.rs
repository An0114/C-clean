//! task-062 集成测试：`needs_restore_point` 的 L2 判定。
//!
//! 这条判断决定「清理前要不要弹 UAC 建系统还原点」——判错的两个方向代价都很大：
//! - 该建没建 → L2 高风险项裸奔清理，无法回滚；
//! - 不该建却建 → 每次清 L1 缓存都弹 UAC + 等几十秒，用户会直接关掉功能。

use engine::db::conn::open;
use engine::execute::executor::{
    execute_items_with_safebox_and_restore_point, needs_restore_point,
};
use engine::execute::fs_deleter::FsDeleter;
use engine::restore::RestorePointInfo;

/// 插一行 cleanup_item。`risk` 传 "L1" / "L2"。
fn insert_item(conn: &rusqlite::Connection, session_id: i64, path: &str, risk: &str) -> i64 {
    conn.execute(
        "INSERT INTO cleanup_item
         (session_id, module_code, category, path, size_bytes, risk_level, description)
         VALUES (?1, 'A', 'test_cat', ?2, 1024, ?3, 'test item')",
        rusqlite::params![session_id, path, risk],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn setup() -> (tempfile::TempDir, rusqlite::Connection) {
    let dir = tempfile::tempdir().unwrap();
    let conn = open(dir.path()).unwrap();
    conn.execute(
        "INSERT INTO scan_session (id, started_at, status, scope) VALUES (1, 0, 'finished', 'full')",
        [],
    )
    .unwrap();
    (dir, conn)
}

#[test]
fn all_l1_does_not_need_restore_point() {
    let (_d, conn) = setup();
    let a = insert_item(&conn, 1, r"C:\tmp\a.tmp", "L1");
    let b = insert_item(&conn, 1, r"C:\tmp\b.tmp", "L1");

    assert!(
        !needs_restore_point(&conn, &[a, b]).unwrap(),
        "全是 L1 缓存时不该弹 UAC 建还原点"
    );
}

#[test]
fn any_l2_needs_restore_point() {
    let (_d, conn) = setup();
    let a = insert_item(&conn, 1, r"C:\tmp\a.tmp", "L1");
    let b = insert_item(&conn, 1, r"C:\Windows\b.log", "L2");

    assert!(
        needs_restore_point(&conn, &[a, b]).unwrap(),
        "只要有一个 L2，整批清理前就要建还原点"
    );
}

#[test]
fn l2_plus_includes_l3_and_excludes_l0_l1() {
    let (_d, conn) = setup();
    let l0 = insert_item(&conn, 1, r"C:\tmp\info.log", "L0");
    let l1 = insert_item(&conn, 1, r"C:\tmp\safe.tmp", "L1");
    assert!(!needs_restore_point(&conn, &[l0, l1]).unwrap());

    let l3 = insert_item(&conn, 1, r"C:\Windows\legacy.sys", "L3");
    assert!(
        needs_restore_point(&conn, &[l3]).unwrap(),
        "issue #58：L2+ 阈值必须同时覆盖 L3 脏数据，不能退回只查 L2"
    );
}

#[test]
fn empty_ids_never_needs_restore_point() {
    let (_d, conn) = setup();
    assert!(!needs_restore_point(&conn, &[]).unwrap());
}

#[test]
fn unknown_ids_do_not_trigger() {
    let (_d, conn) = setup();
    insert_item(&conn, 1, r"C:\tmp\a.tmp", "L2");
    // 传一个不存在的 id：查不到行 → 不触发（真正的「id 不存在」由 execute_items 记 skip）
    assert!(!needs_restore_point(&conn, &[999_999]).unwrap());
}

#[test]
fn l2_outside_the_batch_does_not_trigger() {
    let (_d, conn) = setup();
    let l1 = insert_item(&conn, 1, r"C:\tmp\a.tmp", "L1");
    // 库里另有一个 L2，但**不在本次 batch 里** → 不该触发
    insert_item(&conn, 1, r"C:\Windows\other.log", "L2");

    assert!(
        !needs_restore_point(&conn, &[l1]).unwrap(),
        "只清理 L1 时，库里其它 L2 不该触发还原点"
    );
}

#[test]
fn execute_summary_and_cleanup_task_record_restore_point_name_and_sequence() {
    let (dir, conn) = setup();
    let file = dir.path().join("restore-record.tmp");
    std::fs::write(&file, vec![0u8; 64]).unwrap();
    let id = insert_item(&conn, 1, file.to_str().unwrap(), "L2");

    let info = RestorePointInfo {
        name: "C-clean cleanup #0 2026-12-25 00:00:00".to_string(),
        sequence: 42,
    };
    let summary = execute_items_with_safebox_and_restore_point(
        &[id],
        &conn,
        &[],
        true,
        Some(&info),
        |_id, _task_id| Box::new(FsDeleter),
    );

    assert_eq!(
        summary.restore_point_name.as_deref(),
        Some("C-clean cleanup #0 2026-12-25 00:00:00")
    );
    assert_eq!(summary.restore_point_seq, Some(42));
    let stored: Option<String> = conn
        .query_row(
            "SELECT restore_point_name FROM cleanup_task ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        stored.as_deref(),
        Some("C-clean cleanup #0 2026-12-25 00:00:00"),
        "created restore point name must be persisted to cleanup_task"
    );
}
