//! issue #55：一键全量扫描范围、取消响应与结果闭环的集成测试。
//!
//! 覆盖：
//! - 全量扫描启用/未启用时的结果摘要契约（WinSxS 仅登记手动入口，不自动执行）；
//! - 取消在编排器入口与模块内部遍历中都能响应，已取得的结果仍保留；
//! - `OrchestratorSummary` 的 camelCase JSON 契约，前端结果页据此闭环展示。

#![cfg(windows)]

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use engine::db::conn::open;
use engine::ipc::progress::NoopEmitter;
use engine::scan::big_files::{scan_top_files_with_cancel, BigFilesReport, TopFilesOptions};
use engine::scan::modules::scan_dir_with_cancel;
use engine::scan::orchestrator::{DriveStat, SupplementalScanSummary};
use engine::scan::{registry_health, residual, OrchestratorSummary, ScanOrchestrator};

/// 造临时库 + 一条 running 状态的 scan_session。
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

// ===================== 取消响应 =====================

#[test]
fn cancelled_full_scan_returns_ok_and_keeps_supplemental_contract() {
    let (_dir, conn, sid) = setup();
    let cancel = Arc::new(AtomicBool::new(true));
    let empty = tempfile::tempdir().unwrap();
    let emitter = NoopEmitter;

    let summary = ScanOrchestrator::new(sid, &conn, &emitter)
        .with_cancel(cancel)
        .with_supplemental_scans(true)
        .run_all(empty.path())
        .expect("用户取消不是扫描失败，必须返回 Ok(summary)");

    assert!(summary.cancelled, "取消标记必须写进汇总");
    assert!(
        summary.scripts_succeeded.is_empty(),
        "取消前未完成任何模块，成功列表应为空"
    );
    assert_eq!(summary.total_items, 0);

    let supplemental = summary
        .supplemental
        .expect("全量模式即使取消也要返回只读维度摘要");
    assert!(supplemental.winsxs_manual, "WinSxS 手动入口说明不得丢失");
    assert!(supplemental.residual.is_none(), "未开始的维度保持未扫描");
    assert!(supplemental.big_files.is_none(), "未开始的维度保持未扫描");
    assert!(
        supplemental.registry_health.is_none(),
        "未开始的维度保持未扫描"
    );

    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM cleanup_item WHERE session_id = ?1",
            [sid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0, "取消且未扫到条目时不得写入半成品行");
}

#[test]
fn cancelled_scan_without_supplemental_keeps_legacy_summary_shape() {
    let (_dir, conn, sid) = setup();
    let cancel = Arc::new(AtomicBool::new(true));
    let empty = tempfile::tempdir().unwrap();
    let emitter = NoopEmitter;

    let summary = ScanOrchestrator::new(sid, &conn, &emitter)
        .with_cancel(cancel)
        .run_all(empty.path())
        .expect("取消不应被误判为 AllScriptsFailed");

    assert!(summary.cancelled);
    assert!(
        summary.supplemental.is_none(),
        "未启用全量维度时不得凭空生成 supplemental"
    );
}

#[test]
fn module_internal_cancel_stops_directory_traversal_and_keeps_partial_items() {
    let dir = tempfile::tempdir().unwrap();
    for d in 0..10 {
        let sub = dir.path().join(format!("d{d:02}"));
        std::fs::create_dir_all(&sub).unwrap();
        for f in 0..10 {
            std::fs::write(sub.join(format!("f{f:02}.tmp")), b"xxxx").unwrap();
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let cancelled = Arc::new(AtomicBool::new(false));
    let items = scan_dir_with_cancel(dir.path(), "temp", "user_temp", 1, || {
        let n = calls.fetch_add(1, Ordering::Relaxed) + 1;
        if n >= 45 {
            cancelled.store(true, Ordering::Relaxed);
        }
        cancelled.load(Ordering::Relaxed)
    });

    assert!(
        items.len() >= 10 && items.len() < 100,
        "取消后应保留已遍历到的结果且不扫完剩余目录，实际 {} 项",
        items.len()
    );
    assert!(
        calls.load(Ordering::Relaxed) >= 45,
        "遍历内部必须周期性检查取消标志"
    );
    assert!(cancelled.load(Ordering::Relaxed));

    // 已经取消时直接返回空，不进入目录遍历。
    let empty = scan_dir_with_cancel(dir.path(), "temp", "user_temp", 1, || true);
    assert!(empty.is_empty(), "预取消的模块不应产出新条目");
}

#[test]
fn big_files_walk_checks_cancel_inside_traversal() {
    let dir = tempfile::tempdir().unwrap();
    for d in 0..5 {
        let sub = dir.path().join(format!("d{d}"));
        std::fs::create_dir_all(&sub).unwrap();
        for f in 0..10 {
            std::fs::write(sub.join(format!("f{f}.bin")), b"01234567").unwrap();
        }
    }
    let opts = TopFilesOptions {
        limit: 100,
        min_size_bytes: 1,
        max_entries: 10_000,
        budget: std::time::Duration::from_secs(30),
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let items = scan_top_files_with_cancel(dir.path(), opts, || {
        calls.fetch_add(1, Ordering::Relaxed) + 1 >= 25
    });

    let (found, scanned, truncated) = items;
    assert!(truncated, "取消必须标记为截断，不能假装扫完");
    assert!(
        scanned < 50,
        "取消后不应继续遍历完整棵树，已扫描 {scanned} 项"
    );
    assert!(
        !found.is_empty() && found.len() < 50,
        "取消前已收集到的大文件结果必须保留，实际 {} 项",
        found.len()
    );
    assert!(
        calls.load(Ordering::Relaxed) >= 25,
        "遍历内部必须周期性检查取消标志"
    );
}

#[test]
fn residual_and_registry_health_cancel_without_doing_full_work() {
    let residual_report = residual::scan_all_with_cancel(|| true);
    assert_eq!(residual_report.dirs_scanned, 0, "取消后不再枚举安装目录");
    assert!(residual_report.registry_items.is_empty());
    assert!(residual_report.file_items.is_empty());

    let tasks_dir = Path::new(r"C:\Windows\System32\Tasks");
    let health_report = registry_health::scan_all_with_cancel(tasks_dir, || true);
    assert!(health_report.run_items.is_empty());
    assert!(health_report.uninstall_items.is_empty());
    assert!(health_report.task_items.is_empty());
}

// ===================== 结果闭环 / JSON 契约 =====================

#[test]
fn summary_json_matches_frontend_full_scan_contract_and_round_trips() {
    let summary = OrchestratorSummary {
        total_items: 3,
        total_bytes: 1024,
        cancelled: true,
        per_drive: vec![DriveStat {
            drive: 'C',
            items: 3,
            bytes: 1024,
        }],
        supplemental: Some(SupplementalScanSummary {
            residual: Some(residual::ResidualReport::default()),
            big_files: Some(BigFilesReport::default()),
            registry_health: Some(registry_health::RegistryHealthReport::default()),
            winsxs_manual: true,
        }),
        ..Default::default()
    };

    let json = serde_json::to_value(&summary).expect("summary 应可序列化");
    assert_eq!(json["totalItems"], 3);
    assert_eq!(json["totalBytes"], 1024);
    assert_eq!(json["cancelled"], true);
    assert_eq!(json["perDrive"][0]["drive"], "C");
    assert_eq!(json["supplemental"]["winsxsManual"], true);
    assert!(json["supplemental"]["residual"]["registryItems"].is_array());
    assert!(json["supplemental"]["bigFiles"]["topFiles"].is_array());
    assert!(json["supplemental"]["registryHealth"]["runItems"].is_array());

    let round: OrchestratorSummary = serde_json::from_value(json).expect("summary 应可反序列化");
    assert_eq!(round, summary);
}
