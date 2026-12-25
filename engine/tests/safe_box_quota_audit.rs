//! issue #54 集成测试：保险箱硬配额、淘汰/拒绝审计、真实 safebox_enabled 与关闭路径。

use std::path::Path;
use std::sync::Mutex;

use engine::db::conn::open;
use engine::execute::delete::Deleter;
use engine::execute::executor::{execute_items, execute_items_with_safebox};
use engine::execute::normalize::normalize;
use engine::execute::safe_box::{set_quota_for_test, PermanentDeleter, SafeBoxDeleter};

/// QUOTA_BYTES 是进程级 AtomicU64，本文件内的用例必须串行，避免互相覆盖配额。
static QUOTA_LOCK: Mutex<()> = Mutex::new(());

fn setup() -> (tempfile::TempDir, rusqlite::Connection, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let conn = open(dir.path()).unwrap();
    conn.execute(
        "INSERT INTO scan_session (started_at, status, scope) VALUES (1000, 'running', 'full')",
        [],
    )
    .unwrap();
    let box_dir = dir.path().join("safe_box");
    (dir, conn, box_dir)
}

/// 在保险箱里造一行 in_box（同时落一个真实文件），返回 safe_box.id。
fn seed_box_entry(
    conn: &rusqlite::Connection,
    box_dir: &Path,
    rel: &str,
    original: &str,
    size: usize,
    ts: i64,
) -> i64 {
    std::fs::create_dir_all(box_dir).unwrap();
    std::fs::write(box_dir.join(rel), vec![0u8; size]).unwrap();
    conn.execute(
        "INSERT INTO safe_box
         (original_path, safe_rel_path, size_bytes, quarantined_at, expires_at, status)
         VALUES (?1, ?2, ?3, ?4, ?5, 'in_box')",
        rusqlite::params![original, rel, size as i64, ts, ts + 7 * 86400],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn insert_cleanup_item(conn: &rusqlite::Connection, path: &Path) -> i64 {
    conn.execute(
        "INSERT INTO cleanup_item
         (session_id, module_code, category, path, size_bytes, risk_level, description)
         VALUES (1, 'temp', 'test', ?1, 0, 'L1', '')",
        rusqlite::params![path.to_string_lossy()],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn count_audit(conn: &rusqlite::Connection, action: &str, result: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM audit_log WHERE action=?1 AND result=?2",
        rusqlite::params![action, result],
        |r| r.get(0),
    )
    .unwrap()
}

fn last_task_safebox_enabled(conn: &rusqlite::Connection) -> i64 {
    conn.query_row(
        "SELECT safebox_enabled FROM cleanup_task ORDER BY id DESC LIMIT 1",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

// ===== 1. 单条超配额：拒绝 + 不淘汰旧条目 + 写审计 =====

#[test]
fn oversized_single_entry_is_rejected_without_evicting_old_entries_and_audited() {
    let _guard = QUOTA_LOCK.lock().unwrap();
    let (dir, conn, box_dir) = setup();
    set_quota_for_test(300);

    let old_id = seed_box_entry(&conn, &box_dir, "old.bin", r"C:\orig\old.bin", 100, 1000);

    let src_dir = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("too_big.bin");
    std::fs::write(&src, vec![7u8; 301]).unwrap();
    let src_str = src.to_string_lossy().to_string();

    let deleter = SafeBoxDeleter::new(&box_dir, &conn, None);
    let err = deleter
        .delete_file(&normalize(&src_str).unwrap())
        .expect_err("单条 301 字节 > 配额 300 必须拒绝");
    assert!(
        err.contains("SAFEBOX_QUOTA_EXCEEDED"),
        "错误应带稳定前缀，实际: {err}"
    );
    assert!(
        err.contains("手动清理"),
        "拒绝文案必须提示用户手动清理，实际: {err}"
    );

    // 源文件仍在原位，旧条目未被无谓淘汰，保险箱未超限。
    assert!(src.exists(), "被拒绝的文件必须留在原位");
    assert!(box_dir.join("old.bin").exists(), "拒绝前不应淘汰旧条目");
    assert_eq!(deleter.current_usage().unwrap(), 100);
    let in_box: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM safe_box WHERE status='in_box'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(in_box, 1, "不应新增 safe_box 行");
    let old_status: String = conn
        .query_row("SELECT status FROM safe_box WHERE id=?1", [old_id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(old_status, "in_box");
    assert_eq!(
        count_audit(&conn, "evict", "success"),
        0,
        "拒绝时不应发生淘汰"
    );

    // 拒绝入箱必须写审计（含目标、大小、配额与原因）。
    let (target, detail, denial): (String, String, Option<String>) = conn
        .query_row(
            "SELECT target, detail, denial_reason FROM audit_log
             WHERE action='quota_reject' AND result='denied' ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(target, src_str);
    assert_eq!(denial.as_deref(), Some("SafeBoxQuotaExceeded"));
    let v: serde_json::Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(v["incoming_bytes"], 301);
    assert_eq!(v["quota_bytes"], 300);
    assert_eq!(v["usage_bytes"], 100);
    assert_eq!(v["reason"], "single_entry_exceeds_quota");
    let _ = dir;
}

// ===== 2. 配额边界：usage + incoming == quota 必须放行 =====

#[test]
fn quota_boundary_exact_fit_is_allowed_without_eviction() {
    let _guard = QUOTA_LOCK.lock().unwrap();
    let (dir, conn, box_dir) = setup();
    set_quota_for_test(300);
    seed_box_entry(&conn, &box_dir, "old.bin", r"C:\orig\old.bin", 200, 1000);

    let src_dir = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("exact.bin");
    std::fs::write(&src, vec![1u8; 100]).unwrap();
    let deleter = SafeBoxDeleter::new(&box_dir, &conn, None);
    deleter
        .delete_file(&normalize(src.to_str().unwrap()).unwrap())
        .expect("200 + 100 == 300 恰好等于配额应允许");

    assert_eq!(deleter.current_usage().unwrap(), 300);
    assert!(
        box_dir.join("old.bin").exists(),
        "恰好放得下时不应淘汰旧条目"
    );
    assert_eq!(count_audit(&conn, "evict", "success"), 0);
    assert_eq!(count_audit(&conn, "quota_reject", "denied"), 0);
    let _ = dir;
}

// ===== 3. 超配额：最旧优先淘汰，逐条写审计 =====

#[test]
fn quota_eviction_writes_one_audit_per_evicted_entry() {
    let _guard = QUOTA_LOCK.lock().unwrap();
    let (dir, conn, box_dir) = setup();
    set_quota_for_test(300);

    let id0 = seed_box_entry(
        &conn,
        &box_dir,
        "old_0.bin",
        r"C:\orig\old_0.bin",
        100,
        1000,
    );
    let id1 = seed_box_entry(
        &conn,
        &box_dir,
        "old_1.bin",
        r"C:\orig\old_1.bin",
        100,
        2000,
    );
    let id2 = seed_box_entry(
        &conn,
        &box_dir,
        "old_2.bin",
        r"C:\orig\old_2.bin",
        100,
        3000,
    );

    // 当前 300，新条目 150：需淘汰 2 个最旧（100+100）才能腾出 150。
    let src_dir = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("incoming.bin");
    std::fs::write(&src, vec![2u8; 150]).unwrap();
    let src_str = src.to_string_lossy().to_string();
    let deleter = SafeBoxDeleter::new(&box_dir, &conn, None);
    deleter
        .delete_file(&normalize(&src_str).unwrap())
        .expect("淘汰后应能放入 150 字节");

    assert!(!box_dir.join("old_0.bin").exists());
    assert!(!box_dir.join("old_1.bin").exists());
    assert!(box_dir.join("old_2.bin").exists(), "最新的旧条目应保留");
    let status0: String = conn
        .query_row("SELECT status FROM safe_box WHERE id=?1", [id0], |r| {
            r.get(0)
        })
        .unwrap();
    let status1: String = conn
        .query_row("SELECT status FROM safe_box WHERE id=?1", [id1], |r| {
            r.get(0)
        })
        .unwrap();
    let status2: String = conn
        .query_row("SELECT status FROM safe_box WHERE id=?1", [id2], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(status0, "purged");
    assert_eq!(status1, "purged");
    assert_eq!(status2, "in_box");

    let usage = deleter.current_usage().unwrap();
    assert!(usage <= 300, "淘汰后保险箱仍超限: {usage}");
    assert_eq!(usage, 250, "old_2(100) + incoming(150)");

    // 每条淘汰都必须有一条独立审计，带文件、大小、原因。
    let evicts: Vec<(String, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT target, detail FROM audit_log
                 WHERE action='evict' AND result='success' ORDER BY id ASC",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    };
    assert_eq!(evicts.len(), 2, "淘汰 2 条必须逐条写 2 条审计");
    assert_eq!(evicts[0].0, r"C:\orig\old_0.bin");
    assert_eq!(evicts[1].0, r"C:\orig\old_1.bin");
    for (i, (_, detail)) in evicts.iter().enumerate() {
        let v: serde_json::Value = serde_json::from_str(detail).unwrap();
        assert_eq!(v["safe_box_id"], if i == 0 { id0 } else { id1 });
        assert_eq!(v["size_bytes"], 100);
        assert_eq!(v["reason"], "quota_fifo");
        assert_eq!(v["incoming_bytes"], 150);
        assert_eq!(v["quota_bytes"], 300);
        assert!(v["safe_rel_path"].as_str().unwrap().starts_with("old_"));
    }
    let _ = dir;
}

// ===== 4. 经 execute_items 端到端：超配额失败 + 审计 + 清理未发生 =====

#[test]
fn execute_items_rejects_oversized_entry_end_to_end() {
    let _guard = QUOTA_LOCK.lock().unwrap();
    let (dir, conn, box_dir) = setup();
    set_quota_for_test(300);

    let src_dir = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("huge.bin");
    std::fs::write(&src, vec![3u8; 400]).unwrap();
    let id = insert_cleanup_item(&conn, &src);

    let summary = execute_items_with_safebox(&[id], &conn, &[], true, |_item_id, task_id| {
        let source = if task_id >= 0 { Some(task_id) } else { None };
        Box::new(SafeBoxDeleter::new(&box_dir, &conn, source))
    });

    assert_eq!(summary.deleted_count, 0);
    assert_eq!(summary.failed_count, 1);
    let err = summary.results[0].error.clone().unwrap_or_default();
    assert!(err.contains("SAFEBOX_QUOTA_EXCEEDED"), "实际: {err}");
    assert!(err.contains("手动清理"), "实际: {err}");
    assert!(src.exists(), "失败条目必须保留在磁盘上");

    let in_box: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM safe_box WHERE status='in_box'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(in_box, 0);

    // cleanup_task 记录真实开关 + 失败计数。
    let (safebox_enabled, fail_count): (i64, i64) = conn
        .query_row(
            "SELECT safebox_enabled, fail_count FROM cleanup_task ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(safebox_enabled, 1);
    assert_eq!(fail_count, 1);

    // 审计同时包含 safe_box 侧的 quota_reject 与 executor 侧的 permanent_delete fail。
    assert_eq!(count_audit(&conn, "quota_reject", "denied"), 1);
    assert_eq!(count_audit(&conn, "permanent_delete", "fail"), 1);
    let detail: String = conn
        .query_row(
            "SELECT detail FROM audit_log WHERE action='permanent_delete' AND result='fail'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(v["safebox_enabled"], true);
    assert!(v["err"]
        .as_str()
        .unwrap_or_default()
        .contains("SAFEBOX_QUOTA_EXCEEDED"));
    let _ = dir;
}

// ===== 5. cleanup_task.safebox_enabled 记录真实值（on / off） =====

#[test]
fn cleanup_task_records_real_safebox_enabled_for_both_paths() {
    let _guard = QUOTA_LOCK.lock().unwrap();
    let (dir, conn, box_dir) = setup();
    set_quota_for_test(1024 * 1024);

    let src_dir = tempfile::tempdir().unwrap();
    let on_file = src_dir.path().join("with_safebox.tmp");
    let off_file = src_dir.path().join("without_safebox.tmp");
    let legacy_file = src_dir.path().join("legacy_default.tmp");
    std::fs::write(&on_file, b"0123456789").unwrap();
    std::fs::write(&off_file, b"abcdefghij").unwrap();
    std::fs::write(&legacy_file, b"klmnopqrst").unwrap();
    let id_on = insert_cleanup_item(&conn, &on_file);
    let id_off = insert_cleanup_item(&conn, &off_file);
    let id_legacy = insert_cleanup_item(&conn, &legacy_file);

    // 开关开启：移入保险箱，cleanup_task.safebox_enabled = 1。
    let s_on = execute_items_with_safebox(&[id_on], &conn, &[], true, |_id, task_id| {
        let source = if task_id >= 0 { Some(task_id) } else { None };
        Box::new(SafeBoxDeleter::new(&box_dir, &conn, source))
    });
    assert_eq!(s_on.deleted_count, 1);
    assert_eq!(last_task_safebox_enabled(&conn), 1);
    let boxed_path: String = conn
        .query_row(
            "SELECT safe_rel_path FROM safe_box ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        box_dir.join(&boxed_path).exists(),
        "开启保险箱时文件应真实落入保险箱: {boxed_path}"
    );
    let on_detail: String = conn
        .query_row(
            "SELECT detail FROM audit_log WHERE action='permanent_delete' AND result='success'
             ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let v_on: serde_json::Value = serde_json::from_str(&on_detail).unwrap();
    assert_eq!(v_on["safebox_enabled"], true);

    // 开关关闭：直接永久删除，不产生 safe_box 行，cleanup_task.safebox_enabled = 0。
    let s_off = execute_items_with_safebox(&[id_off], &conn, &[], false, |_id, _task_id| {
        Box::new(PermanentDeleter)
    });
    assert_eq!(s_off.deleted_count, 1);
    assert!(!off_file.exists(), "关闭保险箱后应直接永久删除");
    assert_eq!(last_task_safebox_enabled(&conn), 0);
    let off_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM safe_box WHERE original_path=?1",
            [off_file.to_string_lossy().to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(off_rows, 0, "关闭保险箱时不应写入 safe_box");
    let off_detail: String = conn
        .query_row(
            "SELECT detail FROM audit_log WHERE action='permanent_delete' AND result='success'
             ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let v_off: serde_json::Value = serde_json::from_str(&off_detail).unwrap();
    assert_eq!(v_off["safebox_enabled"], false);

    // 旧入口 execute_items 兼容保留：默认走保险箱并写 safebox_enabled = 1。
    let s_legacy = execute_items(&[id_legacy], &conn, &[], |_id, task_id| {
        let source = if task_id >= 0 { Some(task_id) } else { None };
        Box::new(SafeBoxDeleter::new(&box_dir, &conn, source))
    });
    assert_eq!(s_legacy.deleted_count, 1);
    assert_eq!(last_task_safebox_enabled(&conn), 1);
    let _ = dir;
}

// ===== 6. 关闭保险箱时，手动清理目录也能直接永久删除 =====

#[test]
fn safebox_disabled_permanent_deleter_handles_directory_entries() {
    let _guard = QUOTA_LOCK.lock().unwrap();
    let (_dir, conn, _box_dir) = setup();
    set_quota_for_test(1024 * 1024);

    let src_dir = tempfile::tempdir().unwrap();
    let victim = src_dir.path().join("residual_tree");
    std::fs::create_dir_all(victim.join("nested")).unwrap();
    std::fs::write(victim.join("a.txt"), b"a").unwrap();
    std::fs::write(victim.join("nested").join("b.txt"), b"bb").unwrap();
    let id = insert_cleanup_item(&conn, &victim);

    let summary = execute_items_with_safebox(&[id], &conn, &[], false, |_id, _task_id| {
        Box::new(PermanentDeleter)
    });
    assert_eq!(summary.deleted_count, 1);
    assert!(!victim.exists(), "关闭保险箱时目录应被递归永久删除");
    assert_eq!(last_task_safebox_enabled(&conn), 0);
}
