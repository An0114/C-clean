//! task-015 集成测试：`execute_items` 编排（真删文件 + 落 audit_log/cleanup_task）。

use engine::db::conn::open;
use engine::execute::executor::execute_items;
use engine::execute::fs_deleter::FsDeleter;

/// 造临时库 + scan_session，返回 (tmpdir, conn, session_id)。
fn setup() -> (tempfile::TempDir, rusqlite::Connection, i64) {
    let dir = tempfile::tempdir().unwrap();
    let conn = open(dir.path()).unwrap();
    conn.execute(
        "INSERT INTO scan_session (started_at, status, scope) VALUES (1000, 'running', 'full')",
        [],
    )
    .unwrap();
    let sid = conn.last_insert_rowid();
    (dir, conn, sid)
}

/// 在 cleanup_item 插入一行，返回 id。
fn insert_item(conn: &rusqlite::Connection, sid: i64, path: &str) -> i64 {
    conn.execute(
        "INSERT INTO cleanup_item
         (session_id, module_code, category, path, size_bytes, risk_level, description)
         VALUES (?1, 'A', 'test', ?2, 100, 'L1', 'desc')",
        rusqlite::params![sid, path],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn insert_item_full(
    conn: &rusqlite::Connection,
    sid: i64,
    path: &str,
    size: i64,
    risk: &str,
    module: &str,
    category: &str,
) -> i64 {
    conn.execute(
        "INSERT INTO cleanup_item
         (session_id, module_code, category, path, size_bytes, risk_level, description)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'desc')",
        rusqlite::params![sid, module, category, path, size, risk],
    )
    .unwrap();
    conn.last_insert_rowid()
}

#[test]
fn execute_items_deletes_real_files() {
    let (dir, conn, sid) = setup();
    let f1 = dir.path().join("a.tmp");
    let f2 = dir.path().join("b.tmp");
    let f3 = dir.path().join("c.tmp");
    std::fs::write(&f1, vec![0u8; 100]).unwrap();
    std::fs::write(&f2, vec![0u8; 100]).unwrap();
    std::fs::write(&f3, vec![0u8; 100]).unwrap();
    let ids: Vec<i64> = [&f1, &f2, &f3]
        .iter()
        .map(|p| insert_item(&conn, sid, p.to_str().unwrap()))
        .collect();

    let summary = execute_items(&ids, &conn, &[], |_id, _task_id| Box::new(FsDeleter));
    assert_eq!(summary.deleted_count, 3);
    assert!(!f1.exists() && !f2.exists() && !f3.exists());

    let n_task: i64 = conn
        .query_row("SELECT COUNT(*) FROM cleanup_task", [], |r| r.get(0))
        .unwrap();
    let n_success: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM audit_log WHERE result='success'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n_task, 1);
    assert_eq!(n_success, 3);
}

#[test]
fn execute_items_blocked_by_l3() {
    let (_dir, conn, sid) = setup();
    // 命中内置 L3：Desktop 下的文件。
    let id = insert_item(&conn, sid, r"C:\Users\alice\Desktop\secret.docx");

    let summary = execute_items(&[id], &conn, &[], |_id, _task_id| Box::new(FsDeleter));
    assert_eq!(summary.deleted_count, 0);
    assert_eq!(summary.failed_count, 1);
    assert!(summary.results[0].error.as_deref().unwrap().contains("L3"));

    let n_success: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM audit_log WHERE result='success'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let n_denied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM audit_log WHERE result='denied'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n_success, 0);
    assert_eq!(n_denied, 1);
}

#[test]
fn execute_items_blocked_by_onedrive_l3() {
    let (_dir, conn, sid) = setup();
    // issue #52：OneDrive Known Folder 重定向下的文档同样命中内置 L3。
    let id = insert_item(
        &conn,
        sid,
        r"C:\Users\alice\OneDrive - Contoso\Documents\tax.pdf",
    );

    let summary = execute_items(&[id], &conn, &[], |_id, _task_id| Box::new(FsDeleter));
    assert_eq!(summary.deleted_count, 0);
    assert_eq!(summary.failed_count, 1);
    let err = summary.results[0].error.as_deref().unwrap();
    assert!(err.contains("L3PersonalDir"), "error = {err}");
}

#[cfg(windows)]
#[test]
fn execute_items_blocks_junction_to_onedrive_personal_dir() {
    let (dir, conn, sid) = setup();
    let target = dir.path().join("OneDrive - Contoso").join("Documents");
    std::fs::create_dir_all(&target).unwrap();
    let secret = target.join("secret.docx");
    std::fs::write(&secret, b"secret").unwrap();
    let link = dir.path().join("jlink");
    let out = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(&link)
        .arg(&target)
        .output()
        .expect("mklink /J");
    assert!(
        out.status.success(),
        "mklink 输出: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let link_file = link.join("secret.docx").to_string_lossy().to_string();
    let id = insert_item(&conn, sid, &link_file);
    let summary = execute_items(&[id], &conn, &[], |_id, _task_id| Box::new(FsDeleter));
    assert_eq!(summary.deleted_count, 0);
    assert_eq!(summary.failed_count, 1);
    assert!(secret.exists(), "个人文件不得被删除");
    let err = summary.results[0].error.as_deref().unwrap();
    assert!(
        err.contains("L3PersonalDir"),
        "junction 解析后的真实路径应命中个人目录: {err}"
    );
}

#[cfg(windows)]
#[test]
fn execute_items_blocks_83_short_name_onedrive_path() {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetShortPathNameW;

    let (dir, conn, sid) = setup();
    let target = dir.path().join("OneDrive - Contoso").join("Documents");
    std::fs::create_dir_all(&target).unwrap();
    let secret = target.join("secret.docx");
    std::fs::write(&secret, b"secret").unwrap();

    let long = secret.to_string_lossy().to_string();
    let wide: Vec<u16> = long.encode_utf16().chain(std::iter::once(0)).collect();
    let needed = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), None) };
    assert!(needed > 0, "GetShortPathNameW 失败");
    let mut buf = vec![0u16; needed as usize + 1];
    let written = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), Some(buf.as_mut_slice())) };
    assert!(written > 0, "GetShortPathNameW 写回失败");
    let short = String::from_utf16_lossy(&buf[..written as usize]);

    let id = insert_item(&conn, sid, &short);
    let summary = execute_items(&[id], &conn, &[], |_id, _task_id| Box::new(FsDeleter));
    assert_eq!(summary.deleted_count, 0);
    assert_eq!(summary.failed_count, 1);
    assert!(secret.exists(), "个人文件不得被删除");
    let err = summary.results[0].error.as_deref().unwrap();
    assert!(
        err.contains("L3PersonalDir"),
        "8.3 短路径应命中个人目录: {err} (short = {short})"
    );
}

#[test]
fn execute_items_skips_missing_id() {
    let (dir, conn, sid) = setup();
    let f1 = dir.path().join("x.tmp");
    std::fs::write(&f1, vec![0u8; 10]).unwrap();
    let id_real = insert_item(&conn, sid, f1.to_str().unwrap());

    let summary = execute_items(&[id_real, 999999], &conn, &[], |_id, _task_id| {
        Box::new(FsDeleter)
    });
    assert_eq!(summary.deleted_count, 1);
    // 第二条是 not found，不算 fail（skip）
    let skipped: Vec<_> = summary
        .results
        .iter()
        .filter(|r| r.error.as_deref() == Some("not found"))
        .collect();
    assert_eq!(skipped.len(), 1);
    assert!(!f1.exists());
}

#[test]
fn execute_items_idempotent_on_already_deleted() {
    let (dir, conn, sid) = setup();
    let f1 = dir.path().join("y.tmp");
    std::fs::write(&f1, vec![0u8; 10]).unwrap();
    let id = insert_item(&conn, sid, f1.to_str().unwrap());

    let s1 = execute_items(&[id], &conn, &[], |_id, _task_id| Box::new(FsDeleter));
    assert_eq!(s1.deleted_count, 1);
    // 第二次删：文件已不存在 → FsDeleter 返回 Ok(false)，幂等但仍算「成功语义」。
    // task-052 G5：不再计入 deleted_count（那是「真删了」的计数），改记 already_gone_count，
    // 也不算失败 —— 这正是修掉「已清理 1 项，释放 0 B」的关键。
    let s2 = execute_items(&[id], &conn, &[], |_id, _task_id| Box::new(FsDeleter));
    assert_eq!(s2.deleted_count, 0);
    assert_eq!(s2.already_gone_count, 1);
    assert_eq!(s2.failed_count, 0);
    assert_eq!(s2.bytes_freed_total, 0);
    // 两次都写了 success audit（幂等仍是成功语义，不是 fail）
    let n_success: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM audit_log WHERE result='success'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n_success, 2);
}

/// issue #53：`dry_run_snapshot` 必须记录完整待删清单（路径/大小/风险/模块），
/// 而不是只写一串 item_ids。
#[test]
fn execute_items_writes_full_dry_run_snapshot() {
    let (dir, conn, sid) = setup();
    let f1 = dir.path().join("snap_a.tmp");
    let f2 = dir.path().join("snap_b.tmp");
    std::fs::write(&f1, vec![0u8; 100]).unwrap();
    std::fs::write(&f2, vec![0u8; 200]).unwrap();
    let id1 = insert_item_full(
        &conn,
        sid,
        f1.to_str().unwrap(),
        100,
        "L1",
        "temp",
        "user_temp",
    );
    let id2 = insert_item_full(
        &conn,
        sid,
        f2.to_str().unwrap(),
        200,
        "L2",
        "windows_temp",
        "windows_temp",
    );

    // 故意带一个不存在的 id：快照只记录真实存在的待删条目，不 panic。
    let summary = execute_items(&[id1, id2, 999_999], &conn, &[], |_id, _task_id| {
        Box::new(FsDeleter)
    });
    assert_eq!(summary.deleted_count, 2);

    let raw: String = conn
        .query_row(
            "SELECT dry_run_snapshot FROM cleanup_task ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(&raw).expect("snapshot 应为合法 JSON");
    assert_eq!(snapshot["source"], "cleanup_execute");
    assert_eq!(snapshot["totalItems"], 2);
    assert_eq!(snapshot["totalBytes"], 300);

    let items = snapshot["items"].as_array().expect("items 应为数组");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["itemId"], id1);
    assert_eq!(items[0]["path"], f1.to_str().unwrap());
    assert_eq!(items[0]["sizeBytes"], 100);
    assert_eq!(items[0]["riskLevel"], "L1");
    assert_eq!(items[0]["moduleCode"], "temp");
    assert_eq!(items[0]["category"], "user_temp");
    assert_eq!(items[1]["itemId"], id2);
    assert_eq!(items[1]["path"], f2.to_str().unwrap());
    assert_eq!(items[1]["sizeBytes"], 200);
    assert_eq!(items[1]["riskLevel"], "L2");
    assert_eq!(items[1]["moduleCode"], "windows_temp");
}
