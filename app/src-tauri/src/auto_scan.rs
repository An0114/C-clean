//! task-061：后台自动扫描（**只扫描 + 通知，绝不自动删除**）。
//!
//! # 为什么只扫描不删除
//!
//! 自动删除是「用户不在场时执行不可逆操作」，与产品定位（每个删除决定都有依据、
//! 每次清理都能追溯）直接冲突。所以自动化的边界划在「帮你看一眼」，真正的清理
//! 仍然要用户手动确认。
//!
//! # 为什么用轮询而不是精确定时
//!
//! 每 [`TICK`] 看一次「是否到期」。看起来笨，但：
//! - 用户随时可能改间隔 / 开关，精确 `sleep(到下次扫描)` 会在改动后错位；
//! - 用户改系统时间、机器休眠唤醒后，精确定时会漂移；
//! - 一次轮询成本就是一条 SQLite 查询，可以忽略。
//!
//! # 与手动扫描的互斥
//!
//! 复用同一个 `ProgressState`（内部是 Mutex）。后台扫描用 **try_lock**：
//! 拿不到说明用户正在手动扫描，本轮直接跳过——不能阻塞用户操作，也不能并发写
//! `scan_session`。

use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};

/// 轮询间隔：30 分钟。等于 UI 可选的最小档「每 30 分钟」（task-086 1.2 把
/// half_hour / hourly 纳入了可选频率）——任何档位都能在 ≤30 分钟内被探测到。
const TICK: Duration = Duration::from_secs(30 * 60);

/// 启动后先等 60s：避开应用启动时的「检查更新 + 首屏加载」高峰，
/// 也避免刚开机就抢 CPU。
const INITIAL_DELAY: Duration = Duration::from_secs(60);

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 启动后台线程。**只调一次**（在 setup 里）。
pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(INITIAL_DELAY);
        loop {
            match tick_once(&app) {
                Ok(Some(msg)) => eprintln!("[auto-scan] {msg}"),
                Ok(None) => {}
                Err(e) => eprintln!("[auto-scan] tick failed: {e}"),
            }
            std::thread::sleep(TICK);
        }
    });
}

/// 一次扫描的结果（供日志与通知文案使用）。
struct ScanOutcome {
    session_id: i64,
    items: i64,
    bytes: i64,
    ok: bool,
}

/// 真正跑一次扫描：拿锁 → 建 session → 编排 → 统计。
///
/// 返回 `Ok(None)` 表示**跳过**（用户正在手动扫描，锁被占用）。
/// 「跳过」不是错误，所以不走 `Err`——否则日志里会堆一堆假故障。
fn run_scan_now(app: &AppHandle) -> Result<Option<ScanOutcome>, String> {
    let paths = app.state::<crate::paths::AppPaths>();

    // 与手动扫描互斥：拿不到锁说明用户正在扫，本轮跳过（不排队、不阻塞）。
    let progress = app.state::<crate::progress::ProgressState>();
    let Ok(emitter_guard) = progress.0.try_lock() else {
        return Ok(None);
    };

    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;

    // 建 session（scope 记成 `auto`，历史页能看出这是后台扫的）。
    conn.execute(
        "INSERT INTO scan_session (started_at, status, scope) VALUES (unixepoch(), 'running', 'auto')",
        [],
    )
    .map_err(|e| format!("insert auto scan_session: {e}"))?;
    let session_id = conn.last_insert_rowid();

    // 与 scan_start 完全同一条编排链路，只是不关心前端有没有人在听
    // （emit 到 `scan://progress` 时若用户不在仪表盘页，没人听，无害）。
    let orch = engine::scan::ScanOrchestrator::new(session_id, &conn, &*emitter_guard);
    let outcome = orch.run_all(&paths.scripts_dir);
    drop(emitter_guard);

    let ok = outcome.is_ok();
    let status = if ok { "completed" } else { "failed" };
    let _ = conn.execute(
        "UPDATE scan_session SET status = ?1, finished_at = unixepoch() WHERE id = ?2",
        (status, &session_id),
    );

    // 统计本次结果（只读，不删任何东西）。
    let (items, bytes): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0)
             FROM cleanup_item WHERE session_id = ?1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((0, 0));

    Ok(Some(ScanOutcome {
        session_id,
        items,
        bytes,
        ok,
    }))
}

/// task-084 B1（task-100 拍板）：一次自动清理 L1 的结果，供通知文案使用。
struct AutoCleanOutcome {
    /// 清理是否实际执行（false = 未开启 / 无 L1 项 / 预估不足 / 还原点失败被跳过）。
    cleaned: bool,
    /// 已移动进保险箱的字节数（`cleaned` 为 true 时有效）。
    freed_bytes: u64,
    /// 已处理的条数。
    deleted_count: u64,
    /// 是否因「还原点创建失败」而跳过。区别于「未触发」——通知要如实告知用户原因。
    skipped_for_restore_point: bool,
    /// issue #54：是否因「保险箱已关闭」而跳过。后台自动清理绝不在无人值守时永久删除。
    skipped_for_safebox_disabled: bool,
}

impl AutoCleanOutcome {
    fn skipped() -> Self {
        Self {
            cleaned: false,
            freed_bytes: 0,
            deleted_count: 0,
            skipped_for_restore_point: false,
            skipped_for_safebox_disabled: false,
        }
    }

    fn restore_skip() -> Self {
        Self {
            skipped_for_restore_point: true,
            ..Self::skipped()
        }
    }

    fn safebox_skip() -> Self {
        Self {
            skipped_for_safebox_disabled: true,
            ..Self::skipped()
        }
    }
}

/// issue #54：保险箱关闭时后台自动清理的跳过审计。
fn record_safebox_disabled_skip(
    conn: &engine::rusqlite::Connection,
    session_id: i64,
    item_count: usize,
    estimated: i64,
    threshold: i64,
) -> Result<usize, String> {
    let detail = serde_json::json!({
        "reason": "safebox_disabled",
        "session_id": session_id,
        "item_count": item_count,
        "estimated_bytes": estimated,
        "threshold_bytes": threshold,
    })
    .to_string();
    conn.execute(
        "INSERT INTO audit_log (ts, actor, action, target, detail, result, denial_reason, session_id)
         VALUES (?1, 'system', 'auto_clean_skip', 'prefs.safebox_enabled', ?2, 'denied', 'SafeBoxDisabled', ?3)",
        engine::rusqlite::params![unix_now(), detail, session_id],
    )
    .map_err(|e| format!("audit skip failed: {e}"))
}

/// 自动扫描完成后，若开启「自动清理 L1」，对本次 session 的 L1 安全项执行自动清理。
///
/// 契约（来自 task-100 拍板，全部 fail-closed）：
/// - **只清 L1**：L2 的前提是「逐项确认」，自动扫描绝不碰；L3 根本进不了 `cleanup_item`。
/// - **阈值门槛**：预估释放 < `prefs.auto_clean_l1_threshold` 就跳过本轮——清几 MB 不值得
///   为它弹一次 UAC 建还原点。
/// - **同样建还原点**（验收③）：自动清理同样建系统还原点，**建失败 → 本轮直接跳过**，
///   绝不在没有兜底时后台裸奔删文件。
/// - **走保险箱**（task-100「走保险箱」）：文件移入保险箱而非永久删除，用户不在场仍可追溯。
/// - **审计可查**（验收④）：复用 `execute_items`，逐条成功/失败都写 audit_log。
fn auto_clean_l1(app: &AppHandle, o: &ScanOutcome) -> AutoCleanOutcome {
    let paths = app.state::<crate::paths::AppPaths>();
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[auto-clean] open db: {e}");
            return AutoCleanOutcome::skipped();
        }
    };

    // 开关读失败按「关」处理（fail-closed，绝不默认自动删除）。
    if !engine::prefs::get_auto_clean_l1(&conn) {
        return AutoCleanOutcome::skipped();
    }
    let threshold = engine::prefs::get_auto_clean_l1_threshold(&conn);

    // 只清本次 session 的 L1 项。
    let item_ids: Vec<i64> = {
        let mut stmt = match conn
            .prepare("SELECT id FROM cleanup_item WHERE session_id = ?1 AND risk_level = 'L1'")
        {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[auto-clean] prepare l1 select: {e}");
                return AutoCleanOutcome::skipped();
            }
        };
        let rows = match stmt.query_map(engine::rusqlite::params![o.session_id], |r| {
            r.get::<_, i64>(0)
        }) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[auto-clean] query l1 ids: {e}");
                return AutoCleanOutcome::skipped();
            }
        };
        rows.filter_map(Result::ok).collect()
    };
    if item_ids.is_empty() {
        return AutoCleanOutcome::skipped();
    }

    // 阈值门槛：预估释放不足则跳过（建还原点的 UAC/等待不划算）。
    let estimated: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM cleanup_item
             WHERE session_id = ?1 AND risk_level = 'L1'",
            engine::rusqlite::params![o.session_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if estimated < threshold {
        eprintln!(
            "[auto-clean] 预估释放 {}B < 阈值 {}B，跳过本轮自动清理",
            estimated, threshold
        );
        return AutoCleanOutcome::skipped();
    }

    // issue #54：保险箱关闭时，后台自动清理必须跳过——绝不在用户不在场时直接永久删除。
    // 写审计 + 通知，避免用户以为「开着自动清理却什么都没发生」。
    if !engine::prefs::get_safebox_enabled(&conn) {
        if let Err(e) =
            record_safebox_disabled_skip(&conn, o.session_id, item_ids.len(), estimated, threshold)
        {
            eprintln!("[auto-clean] {e}");
        }
        eprintln!("[auto-clean] 保险箱已关闭，跳过自动清理（不在无人值守时永久删除）");
        return AutoCleanOutcome::safebox_skip();
    }

    // 自动清理同样遵循“清理前自动创建系统还原点”开关（验收③）：
    // - 开关开启：找不到提权 exe / 建失败 → 本轮跳过（绝不在无兜底时后台裸奔删除）；
    // - 开关关闭：按用户设置不建点，继续走保险箱清理。
    let restore_decision = engine::restore::decide_restore_point(
        engine::prefs::get_auto_create_restore_point(&conn),
        engine::restore::RestorePointTrigger::AutoClean,
    );
    if restore_decision == engine::restore::RestorePointDecision::Create {
        let Some(exe) = crate::commands::locate_elevation_exe(&paths) else {
            eprintln!("[auto-clean] 提权 exe 未找到，跳过自动清理");
            return AutoCleanOutcome::restore_skip();
        };
        if let Err(e) = engine::elevation::ensure_restore_point(&conn, &exe) {
            eprintln!("[auto-clean] 还原点创建失败，跳过自动清理: {e}");
            return AutoCleanOutcome::restore_skip();
        }
    } else {
        eprintln!("[auto-clean] 清理前自动创建系统还原点已关闭，本次自动清理不建还原点");
    }

    // 走保险箱 + 复用 execute_items 的二次白名单校验与审计。
    let external_deny = crate::commands::load_external_deny(&paths.rules_dir).unwrap_or_default();
    let summary = engine::execute::executor::execute_items(
        &item_ids,
        &conn,
        &external_deny,
        |_item_id, task_id| -> Box<dyn engine::execute::delete::Deleter + '_> {
            let source = if task_id >= 0 { Some(task_id) } else { None };
            Box::new(engine::execute::safe_box::SafeBoxDeleter::new(
                &paths.box_dir,
                &conn,
                source,
            ))
        },
    );

    // 通知前端「自动清理完成」，仪表盘据此刷新统计与列表。
    let _ = app.emit(
        "auto-scan://cleaned",
        serde_json::json!({
            "deleted": summary.deleted_count,
            "bytes": summary.bytes_freed_total,
            "failed": summary.failed_count,
        }),
    );

    AutoCleanOutcome {
        cleaned: true,
        freed_bytes: summary.bytes_freed_total,
        deleted_count: summary.deleted_count,
        skipped_for_restore_point: false,
        skipped_for_safebox_disabled: false,
    }
}

/// 扫描完成后的统一收尾：执行自动清理（若开启）+ 生成给用户看的通知文案。
fn post_scan(app: &AppHandle, o: &ScanOutcome) -> String {
    let outcome = auto_clean_l1(app, o);
    post_scan_notice(o, &outcome)
}

fn post_scan_notice(o: &ScanOutcome, outcome: &AutoCleanOutcome) -> String {
    if outcome.cleaned {
        format!(
            "自动扫描完成：发现 {} 项可清理，已自动清理 L1 安全项 {} 项、约 {}（已移入保险箱）",
            o.items,
            outcome.deleted_count,
            human_bytes(outcome.freed_bytes as i64)
        )
    } else if outcome.skipped_for_restore_point {
        format!(
            "发现 {} 项可清理，但自动清理因系统还原点创建失败被跳过，可打开应用手动清理",
            o.items
        )
    } else if outcome.skipped_for_safebox_disabled {
        format!(
            "发现 {} 项可清理，但保险箱已被关闭，自动清理已跳过（不会在您不在场时永久删除）。如需自动清理，请在设置中重新启用保险箱或手动清理",
            o.items
        )
    } else {
        notify_body(o)
    }
}

/// 记「上次自动扫描时间」。写失败只打日志，不影响扫描结果。
///
/// **无论成败都要记**：不记的话，扫描失败时应用内轮询会每 30 分钟重试轰炸。
fn mark_last_scan(app: &AppHandle) {
    let paths = app.state::<crate::paths::AppPaths>();
    if let Ok(conn) = engine::db::conn::open(&paths.data_root) {
        let _ = engine::prefs::set_last_auto_scan_at(&conn, unix_now());
    }
}

/// 通知文案。
fn notify_body(o: &ScanOutcome) -> String {
    if !o.ok {
        "自动扫描失败，请打开应用查看详情".to_string()
    } else if o.items == 0 {
        "自动扫描完成：没发现可清理项".to_string()
    } else {
        format!(
            "自动扫描完成：发现 {} 项可清理，约 {}（仅扫描，未删除）",
            o.items,
            human_bytes(o.bytes)
        )
    }
}

/// 应用内轮询的一次检查。返回 `Some(说明)` 表示本轮做了什么（用于日志），`None` = 没到期/跳过。
fn tick_once(app: &AppHandle) -> Result<Option<String>, String> {
    // 1. 读偏好 + 判断是否到期（用独立连接，读完即释放，不占着锁）。
    let (enabled, interval, last, now) = {
        let paths = app.state::<crate::paths::AppPaths>();
        let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
        (
            engine::prefs::get_auto_scan_enabled(&conn),
            engine::prefs::get_auto_scan_interval(&conn),
            engine::prefs::get_last_auto_scan_at(&conn),
            unix_now(),
        )
    };

    if !engine::prefs::auto_scan_due(enabled, &interval, last, now) {
        return Ok(None);
    }

    let Some(o) = run_scan_now(app)? else {
        return Ok(Some("用户正在手动扫描，跳过本轮自动扫描".into()));
    };

    // 2. 记时间（成败都记）+ 自动清理 L1（若开启）+ 通知。
    mark_last_scan(app);
    let _ = notify(app, &post_scan(app, &o));

    Ok(Some(format!(
        "完成 session={} ok={} items={} bytes={}",
        o.session_id, o.ok, o.items, o.bytes
    )))
}

/// task-073：**计划任务模式**的一次扫描（`--auto-scan` 启动时调用）。
///
/// 与 [`tick_once`] 的区别：**不做「是否到期」判断**——触发时机由 Windows
/// 任务计划决定（每天固定时刻），再按 `last_auto_scan_at` 拦一道就会永远不扫。
///
/// 但仍然尊重 `prefs.auto_scan_enabled`：任务被注册着、而用户在应用里关掉了
/// 自动扫描，说明他改主意了。这时静默跳过，不擅自扫。
pub fn run_once_for_task(app: &AppHandle) -> Result<String, String> {
    let enabled = {
        let paths = app.state::<crate::paths::AppPaths>();
        let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
        engine::prefs::get_auto_scan_enabled(&conn)
    };
    if !enabled {
        return Ok("prefs 里自动扫描已关闭，跳过".into());
    }

    let Some(o) = run_scan_now(app)? else {
        return Ok("用户正在手动扫描，跳过".into());
    };

    mark_last_scan(app);
    let _ = notify(app, &post_scan(app, &o));
    Ok(format!(
        "计划任务完成 session={} ok={} items={} bytes={}",
        o.session_id, o.ok, o.items, o.bytes
    ))
}

/// 发系统通知。用官方 notification 插件（dev / 安装态都可用）。
///
/// task-086 5.8：发送前先落一条应用内历史。顺序是「先记录再发 toast」——
/// 用户关掉/忽略系统通知后，仍能在 Settings 的「通知历史」里看到这次扫描结果。
fn notify(app: &AppHandle, body: &str) -> Result<(), String> {
    use tauri::Manager;
    // 历史写入失败只记日志：不能因为一张历史表写不进去就不发系统通知。
    if let Some(paths) = app.try_state::<crate::paths::AppPaths>() {
        match engine::db::conn::open(&paths.data_root) {
            Ok(conn) => {
                if let Err(e) =
                    engine::notification_history::record(&conn, "C-Disk Cleaner 自动扫描", body)
                {
                    eprintln!("[notify] 写入通知历史失败（忽略）: {e}");
                }
            }
            Err(e) => eprintln!("[notify] 打开数据库失败，通知历史未记录: {e}"),
        }
    }

    use tauri_plugin_notification::NotificationExt;
    app.notification()
        .builder()
        .title("C-Disk Cleaner 自动扫描")
        .body(body)
        .show()
        .map_err(|e| format!("show notification: {e}"))
}

/// 字节 → 人类可读（与前端 `formatBytes` 的口径保持一致：1024 进制、1 位小数）。
/// 字节数转人话。
///
/// **task-082 起改为 `pub(crate)`**：托盘的 tooltip 也要格式化字节，与其在
/// `lib.rs` 里再抄一份（完全相同的 20 行），不如共用这一个。
pub(crate) fn human_bytes(bytes: i64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes.max(0) as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        // 注意用 clamp 后的值：负数（不应出现）不能打印成 "-1 B"。
        format!("{} B", bytes.max(0))
    }
}

/// 让前端知道「后台扫描完成」（仪表盘可据此刷新统计与列表）。
#[allow(dead_code)]
fn emit_done(app: &AppHandle, items: i64) {
    let _ = app.emit("auto-scan://done", serde_json::json!({ "items": items }));
}

#[cfg(test)]
mod tests {
    use super::{
        human_bytes, post_scan_notice, record_safebox_disabled_skip, AutoCleanOutcome, ScanOutcome,
    };

    #[test]
    fn human_bytes_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
        // 负数兜底（不应出现，但不能 panic）
        assert_eq!(human_bytes(-1), "0 B");
    }

    fn temp_root(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "cdisk-auto-scan-{}-{}-{}",
            tag,
            std::process::id(),
            n
        ))
    }

    #[test]
    fn safebox_disabled_skip_writes_audit_and_notice() {
        let root = temp_root("safebox-skip");
        let conn = engine::db::conn::open(&root).unwrap();
        conn.execute(
            "INSERT INTO scan_session (started_at, status, scope) VALUES (1000, 'running', 'auto')",
            [],
        )
        .unwrap();
        let session_id = conn.last_insert_rowid();

        let written = record_safebox_disabled_skip(&conn, session_id, 3, 4096, 1024).unwrap();
        assert_eq!(written, 1);

        let (actor, action, target, detail, result, denial, sid): (
            String,
            String,
            String,
            String,
            String,
            String,
            i64,
        ) = conn
            .query_row(
                "SELECT actor, action, target, detail, result, denial_reason, session_id
                 FROM audit_log WHERE action = 'auto_clean_skip'",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(actor, "system");
        assert_eq!(action, "auto_clean_skip");
        assert_eq!(target, "prefs.safebox_enabled");
        assert_eq!(result, "denied");
        assert_eq!(denial, "SafeBoxDisabled");
        assert_eq!(sid, session_id);
        let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(detail["reason"], "safebox_disabled");
        assert_eq!(detail["session_id"], session_id);
        assert_eq!(detail["item_count"], 3);
        assert_eq!(detail["estimated_bytes"], 4096);
        assert_eq!(detail["threshold_bytes"], 1024);

        let outcome = AutoCleanOutcome::safebox_skip();
        assert!(!outcome.cleaned);
        assert!(outcome.skipped_for_safebox_disabled);
        assert!(!outcome.skipped_for_restore_point);
        let notice = post_scan_notice(
            &ScanOutcome {
                session_id,
                items: 7,
                bytes: 0,
                ok: true,
            },
            &outcome,
        );
        assert!(notice.contains("保险箱已被关闭"));
        assert!(notice.contains("不会在您不在场时永久删除"));
        assert!(notice.contains("7 项"));
        assert!(notice.contains("手动清理"));

        drop(conn);
        let _ = std::fs::remove_dir_all(&root);
    }
}
