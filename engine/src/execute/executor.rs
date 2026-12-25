//! 删除编排（task-015）：把 DB 里的 cleanup_item → 白名单 → FsDeleter → 落审计。
//!
//! 设计备注（与任务书 §B 列名偏差）：
//! - v1__init.sql 的 `cleanup_task` 是**批量任务行**（不是逐 item 行）：
//!   字段为 session_id / started_at / finished_at / disk_before_bytes / disk_after_bytes /
//!   freed_bytes / success_count / fail_count / skip_count / dry_run_snapshot / safebox_enabled。
//!   因此每次 `execute_items` 调用写**一行** cleanup_task，聚合计数。
//! - `audit_log` 字段为 ts / actor / action / target / detail / result / denial_reason，
//!   按任务书 §B 映射：event_type→action、path→target、created_at→ts、detail JSON 包 item_id/bytes。

use rusqlite::params;
use rusqlite::Connection;

use crate::execute::delete::Deleter;
use crate::execute::locking::{who_is_locking, LockingProcess};
use crate::execute::normalize::normalize;
use crate::execute::resolve::{is_symlink_or_junction, long_path_name, resolve_to_real};
use crate::execute::whitelist::classify_with_external;

/// 单条 item 的执行结果（返回给 Tauri / 测试断言）。
// task-063：加 Deserialize —— 前端要把清理结果原样传回 `report_export` 生成报告。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecResult {
    pub item_id: i64,
    pub path: String,
    pub deleted: bool,
    /// task-052 G5：删除前文件就已不存在（NotFound 幂等）。
    /// 既不算成功释放、也不算失败 —— 前端单独统计，文案为「M 项已不存在」。
    #[serde(default)]
    pub already_gone: bool,
    pub bytes_freed: u64,
    /// 失败原因；成功（含已不存在）为 None。
    pub error: Option<String>,
    /// task-021：FILE_IN_USE 时填占用进程列表；其他场景为空 Vec。
    #[serde(default)]
    pub locking_processes: Vec<LockingProcess>,
}

/// 一次 execute_items 调用的汇总（返回给 Tauri）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteSummary {
    pub results: Vec<ExecResult>,
    pub deleted_count: u64,
    pub failed_count: u64,
    /// task-052 G5：本次「已不存在」的条目数（不计入 bytes_freed，也不算失败）。
    #[serde(default)]
    pub already_gone_count: u64,
    pub bytes_freed_total: u64,
    /// task-063：清理**前**目标盘已用字节数（查不到为 None，前端显示「—」）。
    ///
    /// 与 `bytes_freed_total` 的区别：后者是「删掉的文件大小之和」，这里是
    /// 「磁盘实际已用量」。两者会有偏差（簇对齐、并发写入），报告里都展示。
    #[serde(default)]
    pub disk_before_bytes: Option<u64>,
    /// task-063：清理**后**目标盘已用字节数。
    #[serde(default)]
    pub disk_after_bytes: Option<u64>,
    /// issue #58：本次清理前成功创建的系统还原点名称；未创建 / 跳过时为 None。
    #[serde(default)]
    pub restore_point_name: Option<String>,
    /// issue #58：本次清理前成功创建的系统还原点序号；未创建 / 跳过时为 None。
    #[serde(default)]
    pub restore_point_seq: Option<i64>,
}

/// issue #53：DryRun 预演 / `dry_run_snapshot` 使用的完整待删清单条目。
///
/// 旧实现只在 `cleanup_task.dry_run_snapshot` 里写一串 `item_ids`，既无法回答
/// 「当时到底准备删哪些路径、各多大、风险等级是什么」，也无法把 GUI 的预演结果
/// 与真正执行绑定。现在统一用这份完整清单：预演时作为快照存档，执行时作为
/// 审计证据写入 `cleanup_task.dry_run_snapshot`。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DryRunManifestItem {
    pub item_id: i64,
    pub path: String,
    pub size_bytes: u64,
    pub risk_level: String,
    pub module_code: String,
    pub category: String,
}

/// 从 `cleanup_item` 收集完整待删清单（按入参 `item_ids` 顺序）。
///
/// 查不到的 id 直接跳过（与 `execute_items` 的 skip 语义一致）；其他 SQL 错误
/// 返回 `Err`，由调用方决定 fail-closed 还是降级写最小快照。
pub fn collect_dry_run_manifest(
    conn: &Connection,
    item_ids: &[i64],
) -> Result<Vec<DryRunManifestItem>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, path, size_bytes, risk_level, module_code, category
             FROM cleanup_item WHERE id = ?1",
        )
        .map_err(|e| format!("collect_dry_run_manifest prepare: {e}"))?;
    let mut out = Vec::with_capacity(item_ids.len());
    for &id in item_ids {
        let row = stmt.query_row([id], |r| {
            Ok(DryRunManifestItem {
                item_id: r.get(0)?,
                path: r.get(1)?,
                size_bytes: r.get::<_, i64>(2).map(|v| v.max(0) as u64)?,
                risk_level: r.get(3)?,
                module_code: r.get(4)?,
                category: r.get(5)?,
            })
        });
        match row {
            Ok(item) => out.push(item),
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(e) => return Err(format!("collect_dry_run_manifest id={id}: {e}")),
        }
    }
    Ok(out)
}

/// 把完整待删清单序列化为 `cleanup_task.dry_run_snapshot` 的 JSON 文本。
///
/// 外层对象与残留扫描的 `{"source":"residual_scan",...}` 保持同一风格，
/// 便于以后按 `source` 区分两类任务。
pub fn dry_run_snapshot_json(conn: &Connection, item_ids: &[i64]) -> String {
    match collect_dry_run_manifest(conn, item_ids) {
        Ok(items) => {
            let total_items = items.len();
            let total_bytes: u64 = items.iter().map(|it| it.size_bytes).sum();
            serde_json::json!({
                "source": "cleanup_execute",
                "totalItems": total_items,
                "totalBytes": total_bytes,
                "items": items,
            })
            .to_string()
        }
        Err(e) => {
            // 快照收集失败不能阻断清理（清理本身还会逐条重跑白名单），
            // 但退化为 ids 清单时明确标注，避免事后误以为只有这些 id。
            eprintln!("[executor] dry_run_snapshot 收集失败，降级写 itemIds: {e}");
            serde_json::json!({
                "source": "cleanup_execute",
                "fallback": "item_ids_only",
                "itemIds": item_ids,
            })
            .to_string()
        }
    }
}

/// 一次 execute_items 调用的聚合（写 cleanup_task 用）。
struct BatchSummary {
    freed_bytes: i64,
    success: u32,
    fail: u32,
    skip: u32,
    /// task-052 G5：已不存在计数（只进返回值，不写 cleanup_task —— schema 无此列）。
    already_gone: u32,
}

/// 记一条「系统还原点已创建」到 audit_log（task-062 验收 10）。
///
/// 放在 executor 而不是 elevation 模块：elevation 刻意不碰 DB（它要能被提权 exe
/// 那种零依赖场景复用），而 executor 本来就在写 audit_log。
pub fn log_restore_point(
    conn: &Connection,
    name: &str,
    sequence: i64,
    ts: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO audit_log (ts, actor, action, target, detail, result, denial_reason)
         VALUES (?1, 'elevated', 'restore_point', ?2, ?3, 'success', NULL)",
        params![ts, name, format!("sequence={sequence}")],
    )
    .map(|_| ())
    .map_err(|e| format!("log_restore_point: {e}"))
}

/// 判断这批 item 是否含 **L2 及以上风险项**——有则清理前必须建系统还原点
///（task-062 / issue #58 统一阈值）。
///
/// # 为什么只对 L2 触发
///
/// - **L1**（缓存 / 临时文件）：删错了也能重建，为它弹一次 UAC + 等几十秒建还原点
///   是灾难级体验，用户会直接关掉这个功能；
/// - **L2+**（需逐项确认的高风险项）：PRD 要求「清理前自动创建还原点」；
/// - **L3**：正常进不了 `cleanup_item` 表（红线在扫描侧就拦掉了），但若数据库
///   出现脏值也按 L2+ 处理，绝不因等级字符串异常而跳过还原点。
///
/// 判定复用 [`crate::restore::risk_level_requires_restore_point`]，与
/// [`crate::restore::decide_restore_point`] 的触发策略保持同一口径。
///
/// # 失败语义
///
/// 返回 `Err` 只代表**查库失败**，不代表「不需要还原点」。调用方遇到 `Err` 应当
/// 按「需要还原点」处理（fail-closed）——查不清风险就不该裸奔清理。
pub fn needs_restore_point(conn: &Connection, item_ids: &[i64]) -> Result<bool, String> {
    if item_ids.is_empty() {
        return Ok(false);
    }
    // 动态占位符：`IN (?,?,?)`。条数是运行期才知道的，不能预编译。
    let placeholders = std::iter::repeat("?")
        .take(item_ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("SELECT risk_level FROM cleanup_item WHERE id IN ({placeholders})");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("needs_restore_point: {e}"))?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(item_ids.iter()), |r| {
            r.get::<_, String>(0)
        })
        .map_err(|e| format!("needs_restore_point: {e}"))?;
    for row in rows {
        let risk = row.map_err(|e| format!("needs_restore_point: {e}"))?;
        if crate::restore::risk_level_requires_restore_point(&risk) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 编排：对每个 id 先 SELECT path，再过一次白名单（防 dryRun 到 execute 之间路径被改），
/// 通过则调 `deleter.delete_file`，成功/失败都写 audit_log；最后写一行 cleanup_task。
/// - NotFound（DB 里没有这个 id）→ skip，不写 audit_log（任务书要求「不影响其他 item」）；
/// - L3 命中 → audit_log result='denied'，denial_reason 填具体原因；
/// - deleter 失败 → audit_log result='fail'，detail 带错误文案。
///
/// task-052 G3：工厂闭包签名从 `FnMut(item_id)` 改为 `FnMut(item_id, task_id)`。
/// `task_id` 是本次调用刚写入的 `cleanup_task.id`（写失败时为 `-1`），
/// 供 `SafeBoxDeleter` 落 `safe_box.source_task_id` —— 否则该列恒 NULL，
/// 前端保险箱的 Session 下拉与「来源」列永远是空的。
///
/// issue #54：保留旧签名给 CLI / 既有调用方（默认走保险箱，`safebox_enabled=1`）。
/// 需要按用户偏好记录真实开关状态的调用方使用 [`execute_items_with_safebox`]。
pub fn execute_items<'a, F>(
    item_ids: &[i64],
    conn: &Connection,
    external_deny: &[String],
    deleter_factory: F,
) -> ExecuteSummary
where
    F: FnMut(i64, i64) -> Box<dyn Deleter + 'a>,
{
    execute_items_with_safebox(item_ids, conn, external_deny, true, deleter_factory)
}

/// issue #54：同 [`execute_items`]，额外显式传入本次执行是否启用保险箱。
///
/// `safebox_enabled` 会原样写入 `cleanup_task.safebox_enabled`（0/1），并写进每条
/// `audit_log` 的 detail，确保任务记录与真实行为一致：
/// - `true`：调用方注入 `SafeBoxDeleter`，移入保险箱；
/// - `false`：调用方注入 [`crate::execute::safe_box::PermanentDeleter`]，直接永久删除
///   （仅允许用户手动清理路径；后台自动清理在关闭保险箱时必须跳过）。
pub fn execute_items_with_safebox<'a, F>(
    item_ids: &[i64],
    conn: &Connection,
    external_deny: &[String],
    safebox_enabled: bool,
    deleter_factory: F,
) -> ExecuteSummary
where
    F: FnMut(i64, i64) -> Box<dyn Deleter + 'a>,
{
    execute_items_with_safebox_and_restore_point(
        item_ids,
        conn,
        external_deny,
        safebox_enabled,
        None,
        deleter_factory,
    )
}

/// issue #58：同 [`execute_items_with_safebox`]，额外记录本次清理前成功创建的
/// 还原点名称/序号，写入 `cleanup_task.restore_point_name` 并回传前端展示。
///
/// 还原点创建本身在命令层完成（需要路径与提权 exe）；这里只负责持久化与结果带出，
/// 不改变删除、白名单或保险箱行为。
pub fn execute_items_with_safebox_and_restore_point<'a, F>(
    item_ids: &[i64],
    conn: &Connection,
    external_deny: &[String],
    safebox_enabled: bool,
    restore_point: Option<&crate::restore::RestorePointInfo>,
    mut deleter_factory: F,
) -> ExecuteSummary
where
    F: FnMut(i64, i64) -> Box<dyn Deleter + 'a>,
{
    // task-063：记录清理前目标盘已用量，供结果页做「前后对比」。
    // 盘符从第一条 item 的路径推断（本工具主要清 C 盘，但用户也可能清 D 盘，
    // 写死 "C" 会让非 C 盘的结果页数字完全对不上）。
    let drive = detect_drive(conn, item_ids);
    let disk_before_bytes = crate::report::drive_usage(&drive)
        .ok()
        .map(|u| u.used_bytes);

    let mut results = Vec::with_capacity(item_ids.len());
    let mut summary = BatchSummary {
        freed_bytes: 0i64,
        success: 0,
        fail: 0,
        skip: 0,
        already_gone: 0,
    };
    let now = now_unix();

    // 批量任务行：先写 started_at，结束后再 UPDATE finished_at/计数。
    let task_id = match conn.execute(
        "INSERT INTO cleanup_task
         (session_id, started_at, finished_at, disk_before_bytes, disk_after_bytes,
          freed_bytes, success_count, fail_count, skip_count, dry_run_snapshot,
          restore_point_name, safebox_enabled)
         VALUES (NULL, ?1, ?1, 0, 0, 0, 0, 0, 0, ?2, ?3, ?4)",
        params![
            now,
            &dry_run_snapshot_json(conn, item_ids),
            restore_point.map(|rp| rp.name.as_str()),
            safebox_enabled as i64
        ],
    ) {
        Ok(_) => conn.last_insert_rowid(),
        Err(e) => {
            eprintln!("[executor] insert cleanup_task failed: {e}");
            -1
        }
    };

    for &id in item_ids {
        // 1. SELECT path from cleanup_item
        let path: String =
            match conn.query_row("SELECT path FROM cleanup_item WHERE id = ?1", [id], |r| {
                r.get(0)
            }) {
                Ok(p) => p,
                Err(_) => {
                    summary.skip += 1;
                    results.push(ExecResult {
                        item_id: id,
                        path: String::new(),
                        deleted: false,
                        already_gone: false,
                        bytes_freed: 0,
                        error: Some("not found".into()),
                        locking_processes: Vec::new(),
                    });
                    continue;
                }
            };

        // 2. 再过白名单（规范化 → 真实路径解析 → 内置 L3 ∪ 外部红线）
        //    task-008：必须对 canonicalize 后的真实路径做 L3 判定，
        //    否则 junction/symlink 可把 Temp 里的指针重定向到 Desktop 而绕过红线。
        //    task-086 2.3：先经 GetLongPathNameW 把 8.3 短名（如 SYSTEM~1）展开成长名，
        //    否则 `C:\Windows\SYSTEM~1\kernel32.dll` 匹配不上 system32 红线。
        let np = match normalize(&long_path_name(&path)) {
            Ok(np) => np,
            Err(_) => {
                summary.fail += 1;
                write_audit(
                    conn,
                    now,
                    &path,
                    id,
                    0,
                    "denied",
                    "PathTraversal",
                    false,
                    safebox_enabled,
                );
                results.push(ExecResult {
                    item_id: id,
                    path,
                    deleted: false,
                    already_gone: false,
                    bytes_freed: 0,
                    error: Some("blocked by L3: PathTraversal".into()),
                    locking_processes: Vec::new(),
                });
                continue;
            }
        };
        // task-086 2.2：待删目标**本身**是 symlink / junction 即拒绝（code 2009）。
        // 只检查最终组件本身（is_symlink_or_junction），不连坐中间层 junction
        //（如 AppData\Local 常是 junction，需正常穿越）。
        if is_symlink_or_junction(np.normalized()) {
            summary.fail += 1;
            write_audit(
                conn,
                now,
                &path,
                id,
                0,
                "denied",
                "SymlinkRefused",
                false,
                safebox_enabled,
            );
            results.push(ExecResult {
                item_id: id,
                path,
                deleted: false,
                already_gone: false,
                bytes_freed: 0,
                error: Some("blocked by L3: symlink/junction refused (code 2009)".into()),
                locking_processes: Vec::new(),
            });
            continue;
        }
        // 解析真实路径；NotExists 时回退到输入路径分类（幂等重删已删文件）。
        let classify_target = match resolve_to_real(&np) {
            Ok(resolved) => match normalize(&resolved.real) {
                Ok(real_np) => real_np,
                Err(_) => np.clone(),
            },
            Err(crate::execute::resolve::ResolveError::NotExists(_)) => np.clone(),
            Err(e) => {
                summary.fail += 1;
                let reason = format!("ResolveFailed({e})");
                write_audit(
                    conn,
                    now,
                    &path,
                    id,
                    0,
                    "denied",
                    &reason,
                    false,
                    safebox_enabled,
                );
                results.push(ExecResult {
                    item_id: id,
                    path,
                    deleted: false,
                    already_gone: false,
                    bytes_freed: 0,
                    error: Some(format!("blocked by L3: {reason}")),
                    locking_processes: Vec::new(),
                });
                continue;
            }
        };
        if let Err(reason) = classify_with_external(&classify_target, external_deny) {
            let reason_str = format!("{reason:?}");
            summary.fail += 1;
            write_audit(
                conn,
                now,
                &path,
                id,
                0,
                "denied",
                &reason_str,
                false,
                safebox_enabled,
            );
            results.push(ExecResult {
                item_id: id,
                path,
                deleted: false,
                already_gone: false,
                bytes_freed: 0,
                error: Some(format!("blocked by L3: {reason_str}")),
                locking_processes: Vec::new(),
            });
            continue;
        }

        // 3. 真实删除（per-item 构造 deleter，SafeBoxDeleter 需要绑定 item_id/source_task_id）
        let bytes_before = std::fs::metadata(np.normalized())
            .map(|m| m.len())
            .unwrap_or(0);
        // task-052 G3：把本次 cleanup_task.id 交给工厂，SafeBoxDeleter 据此写 source_task_id。
        // task_id < 0 表示 INSERT cleanup_task 失败，此时传 -1 让上层落 NULL（不写脏值）。
        let deleter = deleter_factory(id, task_id);
        match deleter.delete_file(&np) {
            // 真删 / 真移走：计入释放量。
            Ok(true) => {
                summary.success += 1;
                summary.freed_bytes += bytes_before as i64;
                write_audit(
                    conn,
                    now,
                    &path,
                    id,
                    bytes_before,
                    "success",
                    "",
                    false,
                    safebox_enabled,
                );
                results.push(ExecResult {
                    item_id: id,
                    path,
                    deleted: true,
                    already_gone: false,
                    bytes_freed: bytes_before,
                    error: None,
                    locking_processes: Vec::new(),
                });
            }
            // task-052 G5：文件在扫描后、清理前已被系统/其他程序删掉。
            // 幂等成功，但**没有**产生任何释放量 —— 单列计数，不算失败。
            Ok(false) => {
                summary.already_gone += 1;
                write_audit(
                    conn,
                    now,
                    &path,
                    id,
                    0,
                    "success",
                    "",
                    true,
                    safebox_enabled,
                );
                results.push(ExecResult {
                    item_id: id,
                    path,
                    deleted: false,
                    already_gone: true,
                    bytes_freed: 0,
                    error: None,
                    locking_processes: Vec::new(),
                });
            }
            Err(e) => {
                summary.fail += 1;
                // task-019：把 deleter 抛出的 FILE_IN_USE / PERMISSION_DENIED 前缀翻译成
                // audit_log.detail 稳定文案，方便前端 toast 直接展示。
                // task-021：FILE_IN_USE 时自动调 who_is_locking 查占用进程列表，
                // 拼进 detail 并填到 ExecResult.locking_processes 返回给前端。
                let (detail, locking) = if e.starts_with("FILE_IN_USE:") {
                    match who_is_locking(&path) {
                        Ok(procs) if !procs.is_empty() => {
                            let names: Vec<String> = procs
                                .iter()
                                .map(|p| format!("{} (PID {})", p.app_name, p.pid))
                                .collect();
                            (format!("file in use by: {}", names.join(", ")), procs)
                        }
                        _ => (
                            "file in use by another process (unable to identify process)"
                                .to_string(),
                            Vec::new(),
                        ),
                    }
                } else if e.starts_with("PERMISSION_DENIED:") {
                    ("permission denied, needs elevation".to_string(), Vec::new())
                } else {
                    (e.clone(), Vec::new())
                };
                write_audit(
                    conn,
                    now,
                    &path,
                    id,
                    bytes_before,
                    "fail",
                    &detail,
                    false,
                    safebox_enabled,
                );
                results.push(ExecResult {
                    item_id: id,
                    path,
                    deleted: false,
                    already_gone: false,
                    bytes_freed: 0,
                    error: Some(e),
                    locking_processes: locking,
                });
            }
        }
    }

    // 4. 回写批量任务行
    if task_id >= 0 {
        let _ = conn.execute(
            "UPDATE cleanup_task
             SET finished_at = ?1, freed_bytes = ?2, success_count = ?3, fail_count = ?4, skip_count = ?5
             WHERE id = ?6",
            params![
                now,
                summary.freed_bytes,
                summary.success as i64,
                summary.fail as i64,
                summary.skip as i64,
                task_id
            ],
        );
    }

    let deleted_count = results.iter().filter(|r| r.deleted).count() as u64;
    // task-052 G5：failed_count 必须排除「已不存在」，否则前端会把幂等跳过算成失败。
    let failed_count = results
        .iter()
        .filter(|r| !r.deleted && !r.already_gone)
        .count() as u64;
    let already_gone_count = results.iter().filter(|r| r.already_gone).count() as u64;
    let bytes_freed_total: u64 = results.iter().map(|r| r.bytes_freed).sum();

    // task-063：清理后再查一次。查不到就留 None（前端显示「—」而不是 0）。
    let disk_after_bytes = crate::report::drive_usage(&drive)
        .ok()
        .map(|u| u.used_bytes);

    ExecuteSummary {
        results,
        deleted_count,
        failed_count,
        already_gone_count,
        bytes_freed_total,
        disk_before_bytes,
        disk_after_bytes,
        restore_point_name: restore_point.map(|rp| rp.name.clone()),
        restore_point_seq: restore_point.map(|rp| rp.sequence),
    }
}

/// 从 `item_ids` 的第一条记录推断目标盘符（`"C"`）。查不到时回落 `"C"`。
///
/// 只取第一条而不是逐条检查：一次清理跨盘是极罕见的，为它做「多盘分别统计」
/// 会让报告结构复杂一个量级，收益不抵成本。
fn detect_drive(conn: &Connection, item_ids: &[i64]) -> String {
    item_ids
        .first()
        .and_then(|id| {
            conn.query_row("SELECT path FROM cleanup_item WHERE id = ?1", [id], |r| {
                r.get::<_, String>(0)
            })
            .ok()
        })
        .and_then(|p| p.chars().next())
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "C".to_string())
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 写一条 audit_log。
///
/// task-052 G5：新增 `already_gone` 参数，写进 detail JSON 便于事后取证
/// （同一 result='success' 下区分「真删了 N 字节」和「本来就不存在」）。
/// issue #54：新增 `safebox_enabled` 参数，明确本次是移入保险箱还是直接永久删除。
///
/// 参数虽多但都是审计行的扁平字段，包成结构体反而增加 6 个调用点的噪音；
/// 与 `delete.rs::push_rejected` 的处理保持一致，显式 allow。
#[allow(clippy::too_many_arguments)]
fn write_audit(
    conn: &Connection,
    ts: i64,
    target: &str,
    item_id: i64,
    bytes: u64,
    result: &str,
    denial_or_err: &str,
    already_gone: bool,
    safebox_enabled: bool,
) {
    let detail = serde_json::json!({
        "item_id": item_id,
        "bytes_freed": bytes,
        "already_gone": already_gone,
        "safebox_enabled": safebox_enabled,
        "err": if result == "fail" { Some(denial_or_err) } else { None },
    })
    .to_string();
    let denial_param: Option<&str> = if result == "denied" {
        Some(denial_or_err)
    } else {
        None
    };
    // task-086 4.2：删除审计继承条目所属扫描会话；条目已被清理时保留 NULL。
    let session_id: Option<i64> = conn
        .query_row(
            "SELECT session_id FROM cleanup_item WHERE id = ?1",
            [item_id],
            |r| r.get(0),
        )
        .ok();
    let _ = conn.execute(
        "INSERT INTO audit_log (ts, actor, action, target, detail, result, denial_reason, session_id)
         VALUES (?1, 'user', 'permanent_delete', ?2, ?3, ?4, ?5, ?6)",
        params![ts, target, detail, result, denial_param, session_id],
    );
}
