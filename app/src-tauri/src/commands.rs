//! Tauri command 薄包装：把 engine 纯函数挂到 IPC 边界。
//!
//! 本层只做「前端参数 → engine 入参结构 → 信封」的透传；
//! 业务判定全部在 engine::ipc::commands 里，方便纯内存单测。
//! （Tauri 2 规则：带 State 引用的 async command 必须返回 Result。）
//!
//! debt-cleanup-003 Bug-2：所有路径从 `tauri::State<AppPaths>` 取，
//! 不再用 `std::env::current_dir()`（perMachine 安装后 current_dir 指向只读
//! Program Files，DB/safe_box/rules 更新全部 EACCES）。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use engine::audit_log::{
    cleanup_stats, list_audit_log, list_scan_sessions, AuditLogEntry, AuditLogFilter, CleanupStats,
    ScanSessionOption,
};
use engine::execute::list_pending::{list_pending_page_by_drive, PendingPage, DEFAULT_PAGE_SIZE};
use engine::ipc::commands::dry_run::{handle_dry_run, DryRunReq, DryRunResp};
use engine::ipc::envelope::Envelope;
use engine::ipc::error_codes::{
    ELEVATION_DENIED, INTERNAL, REG_BACKUP_FAILED, RULE_CHECKSUM_MISMATCH, RULE_NETWORK_ERROR,
    WHITELIST_DENIED,
};
use engine::rules::external_deny_list;
use engine::rules::loader::load as load_rules;
use engine::rules::meta_store::{get_active_rules_meta, upsert_active_rules_meta};
use engine::rules::remote::fetch_remote_meta;
use engine::rules::{
    apply_update, fetch_remote_rules_bytes, has_backup, rollback, ApplyError, ApplyResult,
    CheckUpdateResult, RollbackResult, REMOTE_RULES_META_URL,
};
use engine::scan::registry_health::{
    assess_run_target, insert_registry_backup, run_value_exists, target_display_path,
    update_registry_backup_result, write_run_backup, RegistryBackupEntry, RegistryBackupExport,
    RegistryDeleteFailure, RegistryDeleteResult, RunTarget, RunTargetAssessment, RunTargetReady,
};
use engine::scan::ScanOrchestrator;

use crate::paths::AppPaths;
use crate::progress::ProgressState;

/// 加载 rules/ 并取出已展开的外部红线绝对路径列表。
///
/// rules_dir 由 AppPaths 在 setup 时定位（prod 从 bundled 复制到 data_root，
/// dev 回退仓库根 rules/）。加载失败一律保守返回 Err，由调用方转 5001。
pub(crate) fn load_external_deny(rules_dir: &Path) -> Result<Vec<String>, String> {
    let loaded = load_rules(rules_dir).map_err(|e| format!("rules load failed: {e}"))?;
    Ok(external_deny_list(&loaded))
}

// task-077：`validate_scan_input` 已删除。
//
// 它原来只管「scope 合法 + target_drive 形如 C:」，且校验完**不使用**这个值。
// 多盘入参（`drives: ["C","D"]`）它有四种写法认不全（"C" / "c" / "C:" / "c:"），
// 校验逻辑已收敛到 `engine::ipc::commands::scan_start::resolve_drives`
// ——纯函数、有 6 条单测、且返回值直接喂给编排层。两份校验留着必然分叉。

/// task-063：扫描取消标志（全局单例，setup 里注入）。
///
/// 用 `Arc<AtomicBool>` 而不是 `Mutex<bool>`：只需要「置位 / 读取」两个原子操作，
/// 且 `scan_cancel` 必须**立刻**生效（不能被正在跑的扫描持有锁挡住）。
#[derive(Default)]
pub struct ScanCancelState(pub std::sync::Arc<std::sync::atomic::AtomicBool>);

/// `scan_cancel`：请求取消当前扫描（task-063）。
///
/// **立即返回**，不等扫描真的停下——真正的停止由编排器与各扫描模块内的取消
/// 检查响应（模块之间、目录遍历与条目循环中都会读取标志）。这样 IPC 不会卡住 UI。
///
/// 取消后**已扫描的结果保留**（`cleanup_item` 的行不删），用户刷新列表就能看到。
#[tauri::command]
pub fn scan_cancel(cancel: tauri::State<'_, ScanCancelState>) -> Result<Envelope<bool>, String> {
    cancel.0.store(true, std::sync::atomic::Ordering::Relaxed);
    eprintln!("[scan_cancel] 已置取消标志");
    Ok(Envelope::ok(true))
}

/// `scan.start`：task-013 起真接通扫描；task-077 起支持多盘选择。
///
/// # 为什么不再用 `validate_scan_input`
///
/// 那个函数只认 `"C:"` 这种带冒号的单盘写法，而 task-077 的 `drives` 允许 `"C"` /
/// `"c"` / `"C:"` 三种（前端下拉框给的是 `"C:"`，文档写的是 `"C"`）。校验逻辑
/// 统一收敛到 `engine::ipc::commands::scan_start::resolve_drives`——纯函数、有单测，
/// 比在命令层再写一份字符串判断可靠（两份校验迟早会分叉）。
#[tauri::command]
pub async fn scan_start(
    scope: String,
    target_drive: Option<String>,
    drives: Option<Vec<String>>,
    progress: tauri::State<'_, ProgressState>,
    cancel: tauri::State<'_, ScanCancelState>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::scan::orchestrator::ScanStartResult>, String> {
    let req = engine::ipc::commands::scan_start::ScanStartReq {
        scope: scope.clone(),
        target_drive,
        drives,
    };
    let selected = match engine::ipc::commands::scan_start::resolve_drives(&req) {
        Ok(v) => v,
        Err(e) => {
            // 带上原因：前端只看到 5001，排障时这行日志是唯一线索。
            eprintln!("[scan_start] 盘符入参非法: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };

    // task-063：每次开始前复位取消标志，否则上一次的「取消」会让这次一启动就停。
    cancel.0.store(false, std::sync::atomic::Ordering::Relaxed);

    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO scan_session (started_at, status, scope) VALUES (unixepoch(), 'running', ?1)",
        [scope.as_str()],
    )
    .map_err(|e| e.to_string())?;
    let session_id = conn.last_insert_rowid();

    let emitter_guard = progress.0.lock().map_err(|e| e.to_string())?;
    let mut orch = ScanOrchestrator::new(session_id, &conn, &*emitter_guard)
        .with_cancel(cancel.0.clone())
        .with_supplemental_scans(true);
    // task-077：只有显式指定时才限定盘；`None` 保持「全部固定盘」的老行为。
    if let Some(list) = selected {
        eprintln!("[scan_start] 限定扫描盘: {list:?}");
        orch = orch.with_drives(list);
    }

    // task-078：内置规则的目录前缀，用于「内置优先于用户规则」的重复抑制。
    // task-083 A2：同一规则只在 `cache_rules.json` 维护一份——加载成功时把完整
    // 规则库注入编排器，5 个内置模块从 `system` 组读路径；失败时不注入，各模块
    // 退回环境变量硬编码兜底（宁可多一份路径常量也不让扫描整块失效）。
    //
    // 读失败**不影响扫描**：传空表等于不抑制（用户规则照常生效，可能产生重复条目），
    // 比「规则库坏了就整块不扫」合理——规则库校验失败时 task-005 的既定策略是
    // 沿用旧版，但这里连旧版都拿不到，只能降级。
    match load_rules(&paths.rules_dir) {
        Ok(loaded) => {
            let prefixes = engine::rules::loader::builtin_dir_prefixes(&loaded);
            eprintln!("[scan_start] 内置规则目录前缀 {} 个", prefixes.len());
            orch = orch.with_builtin_prefixes(prefixes);
            orch = orch.with_system_rules(loaded.rules);
        }
        Err(e) => {
            eprintln!(
                "[scan_start] 内置规则加载失败，用户规则不做内置优先抑制，内置模块走环境变量兜底: {e}"
            );
        }
    }

    let outcome = orch.run_all(&paths.scripts_dir);
    drop(emitter_guard);

    let status = scan_session_status(&outcome);
    conn.execute(
        "UPDATE scan_session SET status = ?1, finished_at = unixepoch() WHERE id = ?2",
        (&status, &session_id),
    )
    .map_err(|e| e.to_string())?;

    let (msg, status, summary, error) = match outcome {
        Ok(s) => {
            let status = if s.cancelled { "cancelled" } else { "finished" };
            let msg = format!(
                "items={} bytes={} cancelled={} ok=[{}] failed=[{}] skipped=[{}] per_drive=[{}]",
                s.total_items,
                s.total_bytes,
                s.cancelled,
                s.scripts_succeeded.join(","),
                s.scripts_failed.join(","),
                s.scripts_skipped.join(","),
                s.per_drive
                    .iter()
                    .map(|d| format!("{}:{}项/{}B", d.drive, d.items, d.bytes))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            (msg, status, Some(s), None)
        }
        Err(e) => (
            format!("orchestrator failed: {e}"),
            "failed",
            None,
            Some(e.to_string()),
        ),
    };
    eprintln!("[scan_start] session={session_id} {msg}");

    Ok(Envelope::ok(engine::scan::orchestrator::ScanStartResult {
        session_id,
        status,
        summary,
        error,
    }))
}

fn scan_session_status(
    outcome: &Result<engine::scan::OrchestratorSummary, engine::scan::OrchestratorError>,
) -> &'static str {
    match outcome {
        Ok(summary) if summary.cancelled => "cancelled",
        Ok(_) => "finished",
        Err(_) => "failed",
    }
}

// ===================== issue #53：GUI 清理 DryRun 预演门禁 =====================
//
// GUI 的 `cleanup_execute` 不再接受「只传 item_ids 直接删」。必须先调
// `cleanup_dry_run` 拿到一次性预演凭证（dryRunToken），执行时凭证绑定：
//   1. 未过期（DRY_RUN_TTL_SECS）；
//   2. item_ids 集合与预演时完全一致（选择变化必须重演）；
//   3. 当前 DB 的路径/大小/风险/模块与预演时完整快照一致（防止预演后条目被改）；
//   4. 只能被一次真实执行消费；还原点创建失败（2007）时归还，允许用户确认后
//      带 skipRestorePoint 重试；并发/重复点击只有一个请求能领走凭证。
//
// 凭证只存在主进程内存里：应用重启后必须重新预演，不落盘也就不存在被伪造/回放
// 的问题。CLI 不经过这里（它走 execute_items 自己的默认 dry-run 流程），行为不变。

/// 预演凭证有效期（秒）。足够用户看明细、确认选择，又不会长期留可用凭证。
const DRY_RUN_TTL_SECS: u64 = 10 * 60;
/// 内存中最多保留的未过期凭证数，防止反复预览导致无界增长。
const DRY_RUN_MAX_TICKETS: usize = 128;

/// issue #53：本地业务错误码（沿用 2xxx 段）。不改公共错误码表，避免扩大改动面。
const DRY_RUN_REQUIRED: engine::ipc::error_codes::ErrorCode = engine::ipc::error_codes::ErrorCode {
    code: 2010,
    message: "DryRun 预演无效、已过期或选择已变化，请重新预览后再清理",
};

/// 构造 `cleanup_dry_run` 的 JSON 响应：保持 `DryRunResp` 既有字段名与形状不变，
/// 只在成功时追加 `dryRunToken`（本 crate 不直接依赖 serde，故用 serde_json::Value 组装）。
fn dry_run_response_json(resp: &DryRunResp, dry_run_token: Option<&str>) -> serde_json::Value {
    let mut value = serde_json::to_value(resp).unwrap_or_else(|_| serde_json::json!({}));
    if let (Some(obj), Some(token)) = (value.as_object_mut(), dry_run_token) {
        obj.insert(
            "dryRunToken".to_string(),
            serde_json::Value::String(token.to_string()),
        );
    }
    value
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DryRunTicket {
    /// 规范化后的 item_ids（升序去重）。
    item_ids: Vec<i64>,
    /// 预演时从 DB 收集的完整清单快照（按 itemId 升序）。
    snapshot: Vec<engine::execute::executor::DryRunManifestItem>,
    /// Unix 秒；`now >= expires_at` 即失效。
    expires_at: u64,
}

#[derive(Default)]
struct DryRunGate {
    tickets: HashMap<String, DryRunTicket>,
}

fn dry_run_gate() -> &'static Mutex<DryRunGate> {
    static GATE: OnceLock<Mutex<DryRunGate>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(DryRunGate::default()))
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn canonical_item_ids(item_ids: &[i64]) -> Vec<i64> {
    let mut ids = item_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn canonical_manifest(
    mut items: Vec<engine::execute::executor::DryRunManifestItem>,
) -> Vec<engine::execute::executor::DryRunManifestItem> {
    items.sort_by_key(|it| it.item_id);
    items
}

fn next_dry_run_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("dr-{}-{}-{}", std::process::id(), seq, nanos)
}

fn prune_expired_tickets(gate: &mut DryRunGate, now: u64) {
    gate.tickets.retain(|_, t| t.expires_at > now);
}

fn issue_dry_run_ticket(
    gate: &mut DryRunGate,
    item_ids: &[i64],
    snapshot: Vec<engine::execute::executor::DryRunManifestItem>,
    now: u64,
) -> String {
    prune_expired_tickets(gate, now);
    while gate.tickets.len() >= DRY_RUN_MAX_TICKETS {
        let Some(oldest) = gate
            .tickets
            .iter()
            .min_by_key(|(_, t)| t.expires_at)
            .map(|(token, _)| token.clone())
        else {
            break;
        };
        gate.tickets.remove(&oldest);
    }
    let token = next_dry_run_token();
    gate.tickets.insert(
        token.clone(),
        DryRunTicket {
            item_ids: canonical_item_ids(item_ids),
            snapshot,
            expires_at: now.saturating_add(DRY_RUN_TTL_SECS),
        },
    );
    token
}

#[derive(Debug, PartialEq, Eq)]
enum DryRunTicketError {
    Missing,
    Expired,
    Mismatch,
}

fn validate_dry_run_ticket(
    ticket: &DryRunTicket,
    item_ids: &[i64],
    snapshot: &[engine::execute::executor::DryRunManifestItem],
    now: u64,
) -> Result<(), DryRunTicketError> {
    if now >= ticket.expires_at {
        return Err(DryRunTicketError::Expired);
    }
    if ticket.item_ids != canonical_item_ids(item_ids) {
        return Err(DryRunTicketError::Mismatch);
    }
    if ticket.snapshot != snapshot {
        return Err(DryRunTicketError::Mismatch);
    }
    Ok(())
}

/// 只校验不消费（单测用）：验证凭证与当前选择/快照/时间是否仍匹配。
#[cfg(test)]
fn check_dry_run_ticket(
    gate: &DryRunGate,
    token: &str,
    item_ids: &[i64],
    snapshot: &[engine::execute::executor::DryRunManifestItem],
    now: u64,
) -> Result<(), DryRunTicketError> {
    let ticket = gate.tickets.get(token).ok_or(DryRunTicketError::Missing)?;
    validate_dry_run_ticket(ticket, item_ids, snapshot, now)
}

/// 原子领取凭证（成功后即从表中移除，保证单次使用）。
fn claim_dry_run_ticket(
    gate: &mut DryRunGate,
    token: &str,
    item_ids: &[i64],
    snapshot: &[engine::execute::executor::DryRunManifestItem],
    now: u64,
) -> Result<DryRunTicket, DryRunTicketError> {
    prune_expired_tickets(gate, now);
    let ticket = gate.tickets.get(token).ok_or(DryRunTicketError::Missing)?;
    validate_dry_run_ticket(ticket, item_ids, snapshot, now)?;
    Ok(gate.tickets.remove(token).expect("ticket checked above"))
}

/// 还原点创建失败（2007）时归还凭证：用户点「继续」会带 skipRestorePoint 重调。
fn restore_dry_run_ticket(gate: &mut DryRunGate, token: &str, ticket: DryRunTicket) {
    gate.tickets.insert(token.to_string(), ticket);
}

/// `cleanup.dryRun`：加载 rules/ 外部红线 + 打开真实 DB，按 id 从 cleanup_item 取路径跑 dryRun。
///
/// issue #53：预演成功后签发 `dryRunToken`，并把它与本次 item_ids + DB 清单快照绑定；
/// 只有携带这个凭证的 `cleanup_execute` 才能执行。2002/2001 等失败信封不签发凭证。
#[tauri::command]
pub async fn cleanup_dry_run(
    item_ids: Vec<i64>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<serde_json::Value>, String> {
    let external_deny = match load_external_deny(&paths.rules_dir) {
        Ok(v) => v,
        Err(_) => return Ok(Envelope::err(INTERNAL)),
    };

    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let resolver = engine::db::resolver::DbItemPathResolver::new(&conn);

    let env = handle_dry_run(
        DryRunReq {
            item_ids: item_ids.clone(),
        },
        &resolver,
        &external_deny,
    );
    if env.code != 0 {
        // 2001（空）/ 2002（L3 红线，data 带 blockedByL3）原样透传，不签发凭证。
        return Ok(Envelope {
            code: env.code,
            message: env.message,
            data: env
                .data
                .as_ref()
                .map(|resp| dry_run_response_json(resp, None)),
        });
    }

    let snapshot = match engine::execute::executor::collect_dry_run_manifest(&conn, &item_ids) {
        Ok(items) => canonical_manifest(items),
        Err(e) => {
            // fail-closed：拿不到完整清单就不签发凭证，宁可让用户重试也不放行。
            eprintln!("[cleanup_dry_run] 收集预演快照失败: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    let Some(resp) = env.data else {
        return Ok(Envelope::err(INTERNAL));
    };
    let token = {
        let mut gate = match dry_run_gate().lock() {
            Ok(g) => g,
            Err(_) => return Ok(Envelope::err(INTERNAL)),
        };
        issue_dry_run_ticket(&mut gate, &item_ids, snapshot, now_unix_secs())
    };
    Ok(Envelope::ok(dry_run_response_json(&resp, Some(&token))))
}

// ===================== issue #59：清理前占用预检与关闭编排 =====================
//
// 预检只读：读取扫描阶段落库的 `cleanup_item.occupied_by`，并尝试用带预算的
// 实时探测复核；探测失败/超预算/非 Windows 时静默回退旧标记。前端拿到被占用
// 清单后由用户三选一：关闭占用进程并继续 / 跳过被占用项 / 取消。
//
// 关闭命令只关闭进程、不删除文件；关闭成功后前端必须重新走 `cleanup_dry_run`
// 获取绑定当前集合的一次性 `dryRunToken`，再调用 `cleanup_execute`，不得绕过门禁。

/// issue #59：预检输入（DB 行 + 扫描阶段落库的占用标记）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreflightEntry {
    item_id: i64,
    path: String,
    size_bytes: i64,
    stored_processes: Vec<engine::execute::locking::LockingProcess>,
}

/// issue #59：关闭占用进程前的护栏评估计划（纯函数产物，便于确定性单测）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CloseLockingPlan {
    /// 允许调用 `shutdown_locking_processes` 的路径（空 = 整批不关）。
    paths_to_shutdown: Vec<String>,
    /// 被护栏拒绝的进程（mixed fail-closed：非空时 `paths_to_shutdown` 必为空）。
    refused: Vec<engine::execute::locking::RefusedProcess>,
    /// `who_is_locking` 查询失败的路径（非空时整批不关）。
    failed_paths: Vec<String>,
}

fn dedupe_lockers(
    processes: Vec<engine::execute::locking::LockingProcess>,
) -> Vec<engine::execute::locking::LockingProcess> {
    let mut seen = HashSet::new();
    processes
        .into_iter()
        .filter(|p| seen.insert(p.pid))
        .collect()
}

/// issue #59：计算预检响应（纯函数，可注入占用 checker 与护栏分类器）。
///
/// - `checker` 返回 `Some(processes)` 表示实时探测成功（空数组 = 未占用）；
///   返回 `None` 表示降级，回退到扫描阶段的 `stored_processes`；
/// - `classify` 返回 `Some(reason)` 表示该进程受保护/未知、不可关闭；
/// - 被占用集合与剩余集合都按规范化后的 itemId 升序输出。
fn build_cleanup_preflight<F, C>(
    item_ids: &[i64],
    entries: &[PreflightEntry],
    mut checker: F,
    mut classify: C,
) -> engine::execute::locking::CleanupPreflightResp
where
    F: FnMut(&PreflightEntry) -> Option<Vec<engine::execute::locking::LockingProcess>>,
    C: FnMut(&engine::execute::locking::LockingProcess) -> Option<String>,
{
    use engine::execute::locking::{CleanupPreflightResp, PreflightOccupiedItem, RefusedProcess};

    let all_ids = canonical_item_ids(item_ids);
    let mut entries_by_id: HashMap<i64, &PreflightEntry> = HashMap::new();
    for entry in entries {
        entries_by_id.insert(entry.item_id, entry);
    }

    let mut occupied_items = Vec::new();
    let mut occupied_set = HashSet::new();
    let mut refused_processes: Vec<RefusedProcess> = Vec::new();
    let mut refused_seen = HashSet::new();

    // 按规范化 id 顺序遍历，保证响应顺序确定（前端与测试都依赖）。
    for id in &all_ids {
        let Some(entry) = entries_by_id.get(id) else {
            continue;
        };
        let processes = dedupe_lockers(match checker(entry) {
            Some(live) => live,
            None => entry.stored_processes.clone(),
        });
        if processes.is_empty() {
            continue;
        }

        let mut refused = Vec::new();
        for process in &processes {
            if let Some(reason) = classify(process) {
                let item = RefusedProcess {
                    pid: process.pid,
                    app_name: process.app_name.clone(),
                    reason,
                };
                if refused_seen.insert(process.pid) {
                    refused_processes.push(item.clone());
                }
                refused.push(item);
            }
        }

        occupied_set.insert(*id);
        occupied_items.push(PreflightOccupiedItem {
            item_id: *id,
            path: entry.path.clone(),
            processes,
            refused,
        });
    }

    let occupied_item_ids: Vec<i64> = all_ids
        .iter()
        .copied()
        .filter(|id| occupied_set.contains(id))
        .collect();
    let remaining_item_ids: Vec<i64> = all_ids
        .iter()
        .copied()
        .filter(|id| !occupied_set.contains(id))
        .collect();
    let all_occupied = !all_ids.is_empty() && remaining_item_ids.is_empty();

    CleanupPreflightResp {
        total_items: all_ids.len(),
        occupied_items,
        occupied_item_ids,
        remaining_item_ids,
        all_occupied,
        refused_processes,
    }
}

/// issue #59：关闭前护栏评估（纯函数）。
///
/// 任何路径查询失败、或任一进程被护栏拒绝，都让整批 `paths_to_shutdown` 为空，
/// 复用既有 mixed fail-closed 语义（宁可不关，绝不误杀受保护/未知进程）。
fn plan_close_locking_processes<C>(
    checks: &[(
        String,
        Result<Vec<engine::execute::locking::LockingProcess>, String>,
    )],
    mut classify: C,
) -> CloseLockingPlan
where
    C: FnMut(&engine::execute::locking::LockingProcess) -> Option<String>,
{
    use engine::execute::locking::RefusedProcess;

    let mut failed_paths = Vec::new();
    let mut paths_with_lockers = Vec::new();
    let mut closable = Vec::new();
    let mut refused: Vec<RefusedProcess> = Vec::new();
    let mut closable_seen = HashSet::new();
    let mut refused_seen = HashSet::new();

    for (path, result) in checks {
        match result {
            Ok(lockers) => {
                let lockers = dedupe_lockers(lockers.clone());
                if lockers.is_empty() {
                    continue;
                }
                paths_with_lockers.push(path.clone());
                for locker in lockers {
                    if let Some(reason) = classify(&locker) {
                        if refused_seen.insert(locker.pid) {
                            refused.push(RefusedProcess {
                                pid: locker.pid,
                                app_name: locker.app_name,
                                reason,
                            });
                        }
                    } else if closable_seen.insert(locker.pid) {
                        closable.push(locker);
                    }
                }
            }
            Err(_) => failed_paths.push(path.clone()),
        }
    }

    if !closable.is_empty() && !refused.is_empty() {
        closable.clear();
    }
    let can_shutdown = failed_paths.is_empty() && refused.is_empty() && !closable.is_empty();
    CloseLockingPlan {
        paths_to_shutdown: if can_shutdown {
            paths_with_lockers
        } else {
            Vec::new()
        },
        refused,
        failed_paths,
    }
}

/// issue #59：`cleanup.preflight`：列出本次清理中被占用的条目及占用进程。
///
/// 优先用带预算的实时探测复核；探测降级（非 Windows / RM 失败 / 预算耗尽）时
/// 回退到扫描阶段写入 `cleanup_item.occupied_by` 的标记，保证扫描标记仍然生效。
#[tauri::command]
pub async fn cleanup_preflight(
    item_ids: Vec<i64>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::execute::locking::CleanupPreflightResp>, String> {
    if item_ids.is_empty() {
        return Ok(Envelope::err(engine::ipc::error_codes::DRYRUN_EMPTY));
    }
    let canonical = canonical_item_ids(&item_ids);
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;

    let mut entries = Vec::with_capacity(canonical.len());
    for id in &canonical {
        let row = conn.query_row(
            "SELECT path, size_bytes, occupied_by FROM cleanup_item WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        );
        match row {
            Ok((path, size_bytes, occupied_raw)) => entries.push(PreflightEntry {
                item_id: *id,
                path,
                size_bytes,
                stored_processes: engine::execute::locking::parse_occupied_by(
                    occupied_raw.as_deref(),
                ),
            }),
            Err(engine::rusqlite::Error::QueryReturnedNoRows) => {}
            Err(e) => {
                eprintln!("[cleanup_preflight] 读取 id={id} 失败: {e}");
                return Ok(Envelope::err(INTERNAL));
            }
        }
    }

    let probe = engine::execute::locking::ScanLockingProbe::new(
        engine::execute::locking::LockingScanPolicy::preflight_default(),
    );
    // RM 查询是阻塞 FFI，放到 blocking 线程池，避免卡住 async runtime。
    let resp = tauri::async_runtime::spawn_blocking(move || {
        build_cleanup_preflight(
            &canonical,
            &entries,
            |entry| {
                let prefer_rm = !entry.stored_processes.is_empty();
                probe.probe(&entry.path, entry.size_bytes, prefer_rm)
            },
            |process| {
                engine::execute::locking::locking_process_refusal_reason(process)
                    .map(str::to_string)
            },
        )
    })
    .await
    .map_err(|e| format!("preflight blocking task failed: {e}"))?;
    Ok(Envelope::ok(resp))
}

/// issue #59：`cleanup.closeLockingProcesses`：只关闭占用进程，不删除文件。
///
/// 两阶段执行：
/// 1. 先只读枚举所有目标路径的占用进程并做护栏判定；任何受保护/未知进程或查询
///    失败都让整批不关闭（mixed fail-closed）；
/// 2. 全部可关时才逐个路径调用 `shutdown_locking_processes`（复用同一护栏、
///    进度回调与自动重启开关）。任一路径关闭失败/被拒立即停止后续关闭。
///
/// 删除仍必须由前端重新调用 `cleanup_dry_run` 获取绑定当前集合的新 `dryRunToken`
/// 后再走 `cleanup_execute`，本命令不提供任何绕过门禁的删除路径。
#[tauri::command]
pub async fn cleanup_close_locking_processes(
    app: tauri::AppHandle,
    item_ids: Vec<i64>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::execute::locking::CloseLockingResp>, String> {
    if item_ids.is_empty() {
        return Ok(Envelope::err(engine::ipc::error_codes::DRYRUN_EMPTY));
    }
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let auto_restart = engine::prefs::get_auto_restart(&conn);
    let restart_whitelist = engine::prefs::get_restart_whitelist(&conn);

    let mut target_paths = Vec::new();
    let mut seen_paths = HashSet::new();
    for id in canonical_item_ids(&item_ids) {
        match conn.query_row("SELECT path FROM cleanup_item WHERE id = ?1", [id], |r| {
            r.get::<_, String>(0)
        }) {
            Ok(path) => {
                if seen_paths.insert(path.clone()) {
                    target_paths.push(path);
                }
            }
            Err(engine::rusqlite::Error::QueryReturnedNoRows) => {
                eprintln!("[cleanup_close_locking_processes] id={id} not found, skipped");
            }
            Err(e) => {
                eprintln!("[cleanup_close_locking_processes] 读取 id={id} 失败: {e}");
                return Ok(Envelope::err(INTERNAL));
            }
        }
    }
    if target_paths.is_empty() {
        return Ok(Envelope::ok(
            engine::execute::locking::CloseLockingResp::default(),
        ));
    }

    // 阶段 1：只读评估。任何受保护/未知进程或查询失败都让整批不进入 RmShutdown。
    let checks = tauri::async_runtime::spawn_blocking(move || {
        target_paths
            .into_iter()
            .map(|path| {
                let result = engine::execute::locking::who_is_locking(&path);
                if let Err(e) = &result {
                    eprintln!("[cleanup_close_locking_processes] who_is_locking({path}) 失败: {e}");
                }
                (path, result)
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| format!("preflight blocking task failed: {e}"))?;

    let plan = plan_close_locking_processes(&checks, |process| {
        engine::execute::locking::locking_process_refusal_reason(process).map(str::to_string)
    });
    if plan.paths_to_shutdown.is_empty() {
        return Ok(Envelope::ok(engine::execute::locking::CloseLockingResp {
            closed: Vec::new(),
            refused: plan.refused,
            failed_paths: plan.failed_paths,
        }));
    }

    let app_for_progress = app.clone();
    let on_progress: engine::execute::locking::ProgressCallback =
        std::sync::Arc::new(move |secs: u32| {
            use tauri::Emitter;
            let _ = app_for_progress.emit(
                "shutdown://progress",
                serde_json::json!({
                    "elapsedSecs": secs,
                    "expectedMaxSecs": 30,
                }),
            );
        });

    // 阶段 2：全部通过护栏后才请求关闭；任何异常立即停止后续路径。
    let shutdown = tauri::async_runtime::spawn_blocking(move || {
        let mut resp = engine::execute::locking::CloseLockingResp::default();
        let mut seen_closed = HashSet::new();
        let mut seen_refused = HashSet::new();
        for path in plan.paths_to_shutdown {
            match engine::execute::locking::shutdown_locking_processes(
                &path,
                auto_restart,
                &restart_whitelist,
                Some(on_progress.clone()),
            ) {
                Ok(outcome) => {
                    for locker in outcome.closed {
                        if seen_closed.insert(locker.pid) {
                            resp.closed.push(locker);
                        }
                    }
                    for refused in outcome.refused {
                        if seen_refused.insert(refused.pid) {
                            resp.refused.push(refused);
                        }
                    }
                    if !resp.refused.is_empty() {
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("[cleanup_close_locking_processes] shutdown({path}) 失败: {e}");
                    resp.failed_paths.push(path);
                    break;
                }
            }
        }
        resp
    })
    .await
    .map_err(|e| format!("shutdown task failed: {e}"))?;

    Ok(Envelope::ok(shutdown))
}

/// 定位提权 exe（task-062）。`pub(crate)` 供 task-084 B1 的 auto_scan 复用。
///
/// 三个候选，按优先级：
/// 1. **安装态**：`bundle.resources` 把 `cclean-elevation.exe` 映射到安装目录**根**，
///    而 `scripts_dir` 就是 `<resource>/scripts`，所以 `parent()` 就是 resource 根；
/// 2. **本机打包后**：workspace 根的 `target/release/`；
/// 3. **dev**：`target/debug/`。
pub(crate) fn locate_elevation_exe(paths: &AppPaths) -> Option<std::path::PathBuf> {
    if let Some(root) = paths.scripts_dir.parent() {
        let p = root.join("cclean-elevation.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    // dev / 本机：从当前工作目录往上找 workspace 根的 target。
    // tauri dev 的 cwd 是 `app/src-tauri`，`tauri build` 的 cwd 是 `app/`，
    // 所以两个层级都要试。
    let mut base = std::env::current_dir().ok()?;
    for _ in 0..3 {
        for profile in ["release", "debug"] {
            let p = base
                .join("target")
                .join(profile)
                .join("cclean-elevation.exe");
            if p.is_file() {
                return Some(p);
            }
        }
        if !base.pop() {
            break;
        }
    }
    None
}

/// issue #58：清理路径的统一还原点判定（开关 + L2+ 触发策略）。
///
/// 开关关闭时直接返回 [`engine::restore::RestorePointDecision::SkipByPreference`]，
/// 不再查库；开关开启而查库失败时返回 Err，由
/// [`cleanup_should_create_restore_point`] 按 fail-closed 处理。
fn cleanup_restore_point_decision(
    conn: &engine::rusqlite::Connection,
    item_ids: &[i64],
) -> Result<engine::restore::RestorePointDecision, String> {
    let preference_enabled = engine::prefs::get_auto_create_restore_point(conn);
    if !preference_enabled {
        return Ok(engine::restore::RestorePointDecision::SkipByPreference);
    }
    let has_l2_or_above = engine::execute::executor::needs_restore_point(conn, item_ids)?;
    Ok(engine::restore::decide_restore_point(
        preference_enabled,
        engine::restore::RestorePointTrigger::cleanup_items(has_l2_or_above),
    ))
}

/// 将判定失败视为「需要还原点」（fail-closed）：查不清风险时不能裸奔清理。
fn cleanup_should_create_restore_point(
    conn: &engine::rusqlite::Connection,
    item_ids: &[i64],
) -> bool {
    match cleanup_restore_point_decision(conn, item_ids) {
        Ok(decision) => decision == engine::restore::RestorePointDecision::Create,
        Err(e) => {
            eprintln!("[restore_point] 判定查询失败，按需要处理（fail-closed）: {e}");
            true
        }
    }
}

/// issue #58：注册表 Run 值删除的统一还原点判定（触发类型固定为 RegistryDelete）。
fn registry_restore_point_decision(
    conn: &engine::rusqlite::Connection,
) -> engine::restore::RestorePointDecision {
    engine::restore::decide_restore_point(
        engine::prefs::get_auto_create_restore_point(conn),
        engine::restore::RestorePointTrigger::RegistryDelete,
    )
}

/// `cleanup.execute`：必须携带有效 DryRun 预演凭证，且用户确认 → 真删文件。
///
/// issue #53：未经 `cleanup_dry_run`（或预演过期/选择变化/凭证已用）一律返回 2010，
/// 不再允许前端直接传 itemIds 删除。凭证在还原点创建前原子领取；若还原点失败
/// （2007）则归还，用户确认后带 `skipRestorePoint=true` 可继续使用同一凭证重试。
#[tauri::command]
pub async fn cleanup_execute(
    item_ids: Vec<i64>,
    // issue #53：`cleanup_dry_run` 成功信封里返回的一次性预演凭证。
    dry_run_token: Option<String>,
    // task-062：用户在「系统还原点创建失败，是否继续清理？」确认框里点「继续」时传 true。
    // 不传 / 传 false = 需要还原点时必须先建成功。
    skip_restore_point: Option<bool>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::execute::executor::ExecuteSummary>, String> {
    if item_ids.is_empty() {
        return Ok(Envelope::err(engine::ipc::error_codes::DRYRUN_EMPTY));
    }
    let token = match dry_run_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        Some(t) => t.to_string(),
        None => return Ok(Envelope::err(DRY_RUN_REQUIRED)),
    };
    let external_deny = match load_external_deny(&paths.rules_dir) {
        Ok(v) => v,
        Err(_) => return Ok(Envelope::err(INTERNAL)),
    };
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;

    // issue #53：重新收集当前 DB 清单并与预演快照比对；同时原子领取一次性凭证。
    // 任何一项不一致都 fail-closed，要求前端重新预演。
    let snapshot = match engine::execute::executor::collect_dry_run_manifest(&conn, &item_ids) {
        Ok(items) => canonical_manifest(items),
        Err(e) => {
            eprintln!("[cleanup_execute] 收集待删清单失败: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    let ticket = {
        let mut gate = match dry_run_gate().lock() {
            Ok(g) => g,
            Err(_) => return Ok(Envelope::err(INTERNAL)),
        };
        match claim_dry_run_ticket(&mut gate, &token, &item_ids, &snapshot, now_unix_secs()) {
            Ok(ticket) => ticket,
            Err(e) => {
                eprintln!("[cleanup_execute] DryRun 凭证校验失败: {e:?}");
                return Ok(Envelope::err(DRY_RUN_REQUIRED));
            }
        }
    };

    // task-062 / issue #58：含 L2+ 风险项且开关开启时，清理前必须建系统还原点。
    // 判定统一走 cleanup_should_create_restore_point（开关 + L2+ 策略），查库失败 fail-closed。
    let restore_point = if skip_restore_point == Some(true)
        || !cleanup_should_create_restore_point(&conn, &item_ids)
    {
        None
    } else {
        let exe = match locate_elevation_exe(&paths) {
            Some(p) => p,
            None => {
                eprintln!("[cleanup_execute] 提权 exe 未找到");
                if let Ok(mut gate) = dry_run_gate().lock() {
                    restore_dry_run_ticket(&mut gate, &token, ticket);
                }
                return Ok(Envelope::err(engine::ipc::error_codes::RESTOREPOINT_FAILED));
            }
        };
        match engine::elevation::ensure_restore_point(&conn, &exe) {
            Ok(rp) => Some(rp),
            Err(msg) => {
                eprintln!("[cleanup_execute] 还原点创建失败: {msg}");
                // 2007：前端据此弹「是否继续清理？」确认框，用户点继续后带
                // skipRestorePoint=true 重调本命令。原因只在日志里——
                // Envelope 的 data 类型被 ExecuteSummary 钉死，塞不进字符串。
                // 归还预演凭证，让用户确认后的重试仍能通过门禁。
                if let Ok(mut gate) = dry_run_gate().lock() {
                    restore_dry_run_ticket(&mut gate, &token, ticket);
                }
                return Ok(Envelope::err(engine::ipc::error_codes::RESTOREPOINT_FAILED));
            }
        }
    };

    // issue #54：按用户偏好决定本次手动清理是否走保险箱，并把真实开关写入
    // cleanup_task.safebox_enabled。关闭保险箱 = 明确警告后的直接永久删除。
    let safebox_enabled = engine::prefs::get_safebox_enabled(&conn);
    let summary = if safebox_enabled {
        engine::execute::executor::execute_items_with_safebox_and_restore_point(
            &item_ids,
            &conn,
            &external_deny,
            true,
            restore_point.as_ref(),
            // task-052 G3：把本次 cleanup_task.id 传下去，SafeBoxDeleter 才能写
            // safe_box.source_task_id（原写死 None → 该列恒 NULL，前端 Session 下拉/来源列全空）。
            // task_id < 0 表示 cleanup_task 插入失败，此时仍落 NULL，不写脏值。
            |_item_id, task_id| -> Box<dyn engine::execute::delete::Deleter + '_> {
                let source = if task_id >= 0 { Some(task_id) } else { None };
                Box::new(engine::execute::safe_box::SafeBoxDeleter::new(
                    &paths.box_dir,
                    &conn,
                    source,
                ))
            },
        )
    } else {
        eprintln!("[cleanup_execute] 保险箱已关闭：按用户设置直接永久删除并逐条写审计");
        engine::execute::executor::execute_items_with_safebox_and_restore_point(
            &item_ids,
            &conn,
            &external_deny,
            false,
            restore_point.as_ref(),
            |_item_id, _task_id| -> Box<dyn engine::execute::delete::Deleter + '_> {
                Box::new(engine::execute::safe_box::PermanentDeleter)
            },
        )
    };
    Ok(Envelope::ok(summary))
}

/// `cleanup.retryLocked`：请求关闭占用进程 → 自动重试删除（task-049）。
///
/// 安全边界：
/// - 只处理 `item_ids` 里的条目，逐个按 id 反查 `cleanup_item.path`，查不到就跳过；
/// - 关闭动作走 `shutdown_locking_processes`，内置护栏（服务/系统/自身/保护名单）
///   命中即拒绝，绝不关闭；
/// - 删除仍复用 `execute_items`，**白名单二次校验照常生效**（L3 红线拦得住）；
/// - 单条 shutdown 失败只打日志，不中断整批。
#[tauri::command]
pub async fn cleanup_retry_locked(
    // task-060：需要 AppHandle 才能把「已等待 Xs」的进度事件推给前端。
    // 这是 Tauri 2 的命令注入参数，不由前端传。
    app: tauri::AppHandle,
    item_ids: Vec<i64>,
    // issue #58：还原点失败后用户确认继续时传 true，跳过建点重试。
    skip_restore_point: Option<bool>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::execute::locking::RetryLockedResp>, String> {
    if item_ids.is_empty() {
        return Ok(Envelope::err(engine::ipc::error_codes::DRYRUN_EMPTY));
    }
    let external_deny = match load_external_deny(&paths.rules_dir) {
        Ok(v) => v,
        Err(_) => return Ok(Envelope::err(INTERNAL)),
    };
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;

    // task-057：在 spawn_blocking 之前读一次偏好（默认 false），闭包按值捕获。
    // task-058：白名单同一次读好一起捕获（空 = 不限制）。
    let auto_restart = engine::prefs::get_auto_restart(&conn);
    let restart_whitelist = engine::prefs::get_restart_whitelist(&conn);
    // issue #54：重试清理同样遵循保险箱开关，并写入真实 safebox_enabled。
    let safebox_enabled = engine::prefs::get_safebox_enabled(&conn);

    // issue #58：重试删除同样走统一还原点判定（开关 + L2+ 策略），且在关闭占用进程前
    // 完成建点；失败返回 2007，前端确认后可带 skipRestorePoint 重试。
    let restore_point = if skip_restore_point == Some(true)
        || !cleanup_should_create_restore_point(&conn, &item_ids)
    {
        None
    } else {
        let Some(exe) = locate_elevation_exe(&paths) else {
            eprintln!("[cleanup_retry_locked] 提权 exe 未找到");
            return Ok(Envelope::err(engine::ipc::error_codes::RESTOREPOINT_FAILED));
        };
        match engine::elevation::ensure_restore_point(&conn, &exe) {
            Ok(rp) => Some(rp),
            Err(msg) => {
                eprintln!("[cleanup_retry_locked] 还原点创建失败: {msg}");
                return Ok(Envelope::err(engine::ipc::error_codes::RESTOREPOINT_FAILED));
            }
        }
    };

    // 1. 只收集本次 item_ids 对应的路径（查不到跳过，不中断）。
    let mut targets: Vec<String> = Vec::with_capacity(item_ids.len());
    for id in &item_ids {
        match conn.query_row("SELECT path FROM cleanup_item WHERE id = ?1", [id], |r| {
            r.get::<_, String>(0)
        }) {
            Ok(p) => targets.push(p),
            Err(_) => eprintln!("[cleanup_retry_locked] id={id} not found, skipped"),
        }
    }

    // 2. RmShutdown 是阻塞 FFI（最坏等目标进程响应，实测可达 ~30s），
    //    丢进 blocking 线程池，避免占住 async runtime 拖慢其他 IPC。
    //
    // task-060：同时把「已等待秒数」每秒推给前端。engine 不认识 Tauri，
    // 只接受一个 `Arc<dyn Fn(u32)>` 回调，emit 在这里做——保持分层干净。
    // 事件名 `shutdown://progress`，payload `{ elapsedSecs, expectedMaxSecs }`。
    let app_for_progress = app.clone();
    let on_progress: engine::execute::locking::ProgressCallback =
        std::sync::Arc::new(move |secs: u32| {
            use tauri::Emitter;
            let _ = app_for_progress.emit(
                "shutdown://progress",
                serde_json::json!({
                    "elapsedSecs": secs,
                    // 30s 是 RM 内部对每个应用的处理上限（经验值），不是我们能设的超时。
                    // 前端用它画进度条，并在 secs > 30 时提示「仍在等待」。
                    "expectedMaxSecs": 30,
                }),
            );
        });

    let shutdown = tauri::async_runtime::spawn_blocking(move || {
        let mut acc = engine::execute::locking::ShutdownOutcome::default();
        // 同一进程可能占用多个文件，按 pid 去重，避免前端计数虚高。
        let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for p in targets {
            match engine::execute::locking::shutdown_locking_processes(
                &p,
                auto_restart,
                &restart_whitelist,
                // 每个文件独立关闭，计时各自从 1s 重新开始（前端会看到重置，
                // 属预期：这是「当前这个文件等了多久」而不是「整批等了多久」）。
                Some(on_progress.clone()),
            ) {
                Ok(outcome) => {
                    for lp in outcome.closed {
                        if seen.insert(lp.pid) {
                            acc.closed.push(lp);
                        }
                    }
                    for r in outcome.refused {
                        if seen.insert(r.pid) {
                            acc.refused.push(r);
                        }
                    }
                }
                // 单条失败不中断整批（与 task-038 purge_many 风格一致）。
                Err(e) => eprintln!("[cleanup_retry_locked] shutdown failed for {p}: {e}"),
            }
        }
        acc
    })
    .await
    .map_err(|e| format!("shutdown task failed: {e}"))?;

    // 3. 复用 cleanup_execute 的同一段删除编排（禁止第二套删除逻辑）。
    let summary = if safebox_enabled {
        engine::execute::executor::execute_items_with_safebox_and_restore_point(
            &item_ids,
            &conn,
            &external_deny,
            true,
            restore_point.as_ref(),
            // task-052 G3：与 cleanup_execute 保持一致，把本次 cleanup_task.id 传给 deleter。
            |_item_id, task_id| -> Box<dyn engine::execute::delete::Deleter + '_> {
                let source = if task_id >= 0 { Some(task_id) } else { None };
                Box::new(engine::execute::safe_box::SafeBoxDeleter::new(
                    &paths.box_dir,
                    &conn,
                    source,
                ))
            },
        )
    } else {
        eprintln!("[cleanup_retry_locked] 保险箱已关闭：按用户设置直接永久删除并逐条写审计");
        engine::execute::executor::execute_items_with_safebox_and_restore_point(
            &item_ids,
            &conn,
            &external_deny,
            false,
            restore_point.as_ref(),
            |_item_id, _task_id| -> Box<dyn engine::execute::delete::Deleter + '_> {
                Box::new(engine::execute::safe_box::PermanentDeleter)
            },
        )
    };

    Ok(Envelope::ok(engine::execute::locking::RetryLockedResp {
        shutdown,
        summary,
    }))
}

/// `safe_box.restore`：按 safe_box id 把文件从保险箱 rename 回原路径。
#[tauri::command]
pub async fn safe_box_restore(
    safe_box_id: i64,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::execute::safe_box::RestoreResult>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;

    match engine::execute::safe_box::restore_from_safe_box(&conn, &paths.box_dir, safe_box_id) {
        Ok(r) => Ok(Envelope::ok(r)),
        Err(engine::execute::safe_box::RestoreError::TargetOccupied(_)) => {
            Ok(Envelope::err(engine::ipc::error_codes::FILE_OCCUPIED))
        }
        Err(e) => {
            eprintln!("[safe_box_restore] id={safe_box_id} failed: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `safe_box.list`：分页列出当前保险箱里未剔除条目（task-045 / task-051）。
///
/// - `page` 从 1 起；`page_size` 后端 clamp 到 [1,200]；
/// - `session_ids` 可选：按 safe_box.source_task_id 组合过滤（空/缺省 = 全部）；
/// - `from_ts` / `to_ts` 可选：按 quarantined_at 的闭区间过滤（Unix 秒，<=0 视为未设置）；
/// - 返回 `SafeBoxPage { items, total, page, pageSize, totalBytes }`，
///   其中 `total` / `totalBytes` 与筛选条件一致。
#[tauri::command]
pub async fn safe_box_list(
    page: u32,
    page_size: u32,
    session_ids: Option<Vec<i64>>,
    from_ts: Option<i64>,
    to_ts: Option<i64>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::execute::safe_box::SafeBoxPage>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[safe_box_list] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    let filter = engine::execute::safe_box::SafeBoxFilter {
        session_ids: session_ids.unwrap_or_default(),
        from_ts,
        to_ts,
    };
    match engine::execute::safe_box::list_paged(&conn, page, page_size, &filter) {
        Ok(r) => Ok(Envelope::ok(r)),
        Err(e) => {
            eprintln!("[safe_box_list] list_paged: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `safe_box.item_history`：按 safe_box id 查该条目原路径的审计历史（task-051，只读）。
///
/// - 入参 `safe_box_id`（前端 camelCase `safeBoxId`）；
/// - 返回 `AuditLogEntry[]`（camelCase：eventType/path/detail/createdAt/result）；
/// - 条目不存在 → `INTERNAL`（engine 侧 `safe_box item not found`）。
#[tauri::command]
pub async fn safe_box_item_history(
    safe_box_id: i64,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<Vec<engine::audit_log::AuditLogEntry>>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[safe_box_item_history] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    match engine::execute::safe_box::item_history(&conn, safe_box_id) {
        Ok(r) => Ok(Envelope::ok(r)),
        Err(e) => {
            eprintln!("[safe_box_item_history] item_history: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `safe_box.list_sessions`：按 source_task_id 分组列出有哪些 session 进过保险箱（task-046）。
#[tauri::command]
pub async fn safe_box_list_sessions(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<Vec<engine::execute::safe_box::SessionSummary>>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[safe_box_list_sessions] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    match engine::execute::safe_box::list_sessions(&conn) {
        Ok(r) => Ok(Envelope::ok(r)),
        Err(e) => {
            eprintln!("[safe_box_list_sessions] list_sessions: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `safe_box.purge`：按 safe_box id 永久删除保险箱条目（删磁盘文件 + DB 行 + audit_log）。
#[tauri::command]
pub async fn safe_box_purge(
    item_id: i64,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<bool>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[safe_box_purge] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    match engine::execute::safe_box::purge_item(&conn, &paths.box_dir, item_id) {
        Ok(()) => Ok(Envelope::ok(true)),
        Err(e) => {
            eprintln!("[safe_box_purge] id={item_id} failed: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `safe_box.purgeMany`：批量永久删除——循环调 purge_item，单个失败不中断。
#[tauri::command]
pub async fn safe_box_purge_many(
    item_ids: Vec<i64>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::execute::safe_box::PurgeManyResult>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[safe_box_purge_many] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    // 批量 purge 不抛硬错（内部已收集 failed/errors），始终返回 Envelope::ok(...)。
    let r = engine::execute::safe_box::purge_many(&conn, &paths.box_dir, &item_ids);
    Ok(Envelope::ok(r))
}

/// `safe_box.restoreMany`：批量恢复——循环调 restore_from_safe_box，单个失败不中断。
#[tauri::command]
pub async fn safe_box_restore_many(
    item_ids: Vec<i64>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::execute::safe_box::BatchOpResult>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[safe_box_restore_many] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    // 批量恢复不抛硬错（内部已收集 failed/errors），始终返回 Envelope::ok(...)。
    let r = engine::execute::safe_box::restore_many(&conn, &paths.box_dir, &item_ids);
    Ok(Envelope::ok(r))
}

/// `rules.checkUpdate`：比对本地 rules_meta 与远端 GitHub Raw 版本。
///
/// task-042：远端不可达时不再返回错误信封，而是返回
/// `Envelope::ok(CheckUpdateResult{ status: Offline, ... })`，
/// 前端据此显示黄条「离线模式：使用本地规则库 vX.Y.Z」。
#[tauri::command]
pub async fn rules_check_update(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<CheckUpdateResult>, String> {
    let local = match load_rules(&paths.rules_dir) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[rules_check_update] load local: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    let local_version = local.meta.version.clone();
    let local_sha = local.meta.checksum_sha256.clone();

    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[rules_check_update] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    if let Err(e) =
        upsert_active_rules_meta(&conn, &local_version, &local_sha, REMOTE_RULES_META_URL)
    {
        eprintln!("[rules_check_update] upsert: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    let _ = get_active_rules_meta(&conn);

    let remote = match fetch_remote_meta() {
        Ok(r) => r,
        Err(e) => {
            // task-042：离线模式——不返回错误信封，前端按 status=Offline 渲染黄条。
            eprintln!("[rules_check_update] fetch remote offline: {e}");
            return Ok(Envelope::ok(CheckUpdateResult::offline(
                local_version,
                local_sha,
                e,
            )));
        }
    };

    let result = CheckUpdateResult::classify(local_version, local_sha, &remote);
    Ok(Envelope::ok(result))
}

/// `rules.applyUpdate`：下载远端 cache_rules.json 并替换本地，SHA-256 校验通过后 upsert DB。
#[tauri::command]
pub async fn rules_apply_update(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<ApplyResult>, String> {
    let meta = match fetch_remote_meta() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[rules_apply_update] fetch meta: {e}");
            return Ok(Envelope::err(RULE_NETWORK_ERROR));
        }
    };
    let bytes = match fetch_remote_rules_bytes() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[rules_apply_update] fetch rules: {e}");
            return Ok(Envelope::err(RULE_NETWORK_ERROR));
        }
    };
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[rules_apply_update] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    match apply_update(&paths.rules_dir, &conn, &meta, &bytes) {
        Ok(r) => Ok(Envelope::ok(r)),
        Err(ApplyError::ShaMismatch { .. }) => {
            eprintln!("[rules_apply_update] sha mismatch, keeping old rules");
            Ok(Envelope::err(RULE_CHECKSUM_MISMATCH))
        }
        Err(e) => {
            eprintln!("[rules_apply_update] apply: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `rules_has_backup`：返回是否存在可回滚的 `.bak`（前端用来决定是否显示「回滚」按钮）。
#[tauri::command]
pub async fn rules_has_backup(paths: tauri::State<'_, AppPaths>) -> Result<Envelope<bool>, String> {
    Ok(Envelope::ok(has_backup(&paths.rules_dir)))
}

/// `rules_rollback`：从 `.bak` 恢复 cache_rules.json 到上一版。
///
/// 失败时返回 INTERNAL 错误信封；具体中文原因 eprintln 到 stderr。
#[tauri::command]
pub async fn rules_rollback(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<RollbackResult>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[rules_rollback] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    match rollback(&paths.rules_dir, &conn) {
        Ok(r) => Ok(Envelope::ok(r)),
        Err(e) => {
            eprintln!("[rules_rollback] {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `audit_log.list`：按 ts 倒序分页返回清理历史条目（只读）。
#[tauri::command]
pub async fn audit_log_list(
    session_id: Option<i64>,
    limit: Option<i64>,
    offset: Option<i64>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<Vec<AuditLogEntry>>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[audit_log_list] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    let filter = AuditLogFilter {
        session_id,
        limit: limit.unwrap_or(100),
        offset: offset.unwrap_or(0),
    };
    match list_audit_log(&conn, &filter) {
        Ok(v) => Ok(Envelope::ok(v)),
        Err(e) => {
            eprintln!("[audit_log_list] list: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `scan_session.list`：History 按扫描会话筛选的下拉选项（只读）。
#[tauri::command]
pub async fn scan_session_list(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<Vec<ScanSessionOption>>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[scan_session_list] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    match list_scan_sessions(&conn) {
        Ok(v) => Ok(Envelope::ok(v)),
        Err(e) => {
            eprintln!("[scan_session_list] list: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `audit_log.stats`：返回清理结果聚合数字（total_bytes / success / fail / sessions）。
#[tauri::command]
pub async fn audit_log_stats(
    session_id: Option<i64>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<CleanupStats>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[audit_log_stats] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    match cleanup_stats(&conn, session_id) {
        Ok(s) => Ok(Envelope::ok(s)),
        Err(e) => {
            eprintln!("[audit_log_stats] stats: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `audit_log.trend`：最近 N 天每日释放量（task-061 趋势图数据源）。
///
/// `days` 由前端传（默认 30），engine 侧会夹到 1..=365。
/// 只返回**有记录**的日期，缺失日期由前端补 0（理由见 `cleanup_stats_trend` 注释）。
#[tauri::command]
pub async fn cleanup_stats_trend(
    days: Option<i64>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<Vec<engine::audit_log::stats::TrendPoint>>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[cleanup_stats_trend] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    match engine::audit_log::stats::cleanup_stats_trend(&conn, days.unwrap_or(30)) {
        Ok(points) => Ok(Envelope::ok(points)),
        Err(e) => {
            eprintln!("[cleanup_stats_trend] trend: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `cleanup.listPending`：分页列出 cleanup_item 表中所有待清理项（size 倒序）。
///
/// task-052 G2：入参由 `limit/offset` 改为 `page/page_size`，返回
/// `PendingPage { items, total, page, pageSize }`。原前端硬编码 `limit: 100`
/// 导致第 101 条之后的条目在 UI 上不可见（走查 G2 缺陷）。
///
/// task-077：加可选 `drive`（`"C"` / `"C:"` / `"c"` 都认）。**必须服务端过滤**——
/// 前端只在当前页过滤的话，`total` 和分页条还是全量数字，用户会看到「共 4576 条」
/// 但每页只有 3 条匹配，翻十页也翻不完。
#[tauri::command]
pub async fn cleanup_list_pending(
    session_id: Option<i64>,
    page: Option<u32>,
    page_size: Option<u32>,
    drive: Option<String>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<PendingPage>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[cleanup_list_pending] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    match list_pending_page_by_drive(
        &conn,
        session_id,
        drive.as_deref(),
        page.unwrap_or(1),
        page_size.unwrap_or(DEFAULT_PAGE_SIZE),
    ) {
        Ok(v) => Ok(Envelope::ok(v)),
        Err(e) => {
            eprintln!("[cleanup_list_pending] list: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `recommend_plan`：目标空间推荐组合（task-086 1.3 / PRD P1-8）。
///
/// 输入用户想要的空闲空间（MB），返回「推荐勾选哪些清理项 + 预计达成度」——
/// 纯推荐，不删任何东西，前端只负责预勾选、用户照旧手动确认后才执行。
///
/// `target_mb` 由前端把「GB 输入 ×1024」换算而来（如输入 20 → 传 20480）。
#[tauri::command]
pub async fn recommend_plan(
    target_mb: i64,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::ipc::commands::recommend::RecommendPlan>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[recommend_plan] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    let target_bytes = target_mb.max(0).saturating_mul(1024 * 1024);
    match engine::ipc::commands::recommend::recommend_plan(&conn, target_bytes) {
        Ok(v) => Ok(Envelope::ok(v)),
        Err(e) => {
            eprintln!("[recommend_plan] compute: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `get_prefs`：读用户偏好（task-057）。新用户缺行时默认 auto_restart_on_close=false。
#[tauri::command]
pub async fn get_prefs(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::prefs::Prefs>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[get_prefs] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    Ok(Envelope::ok(engine::prefs::Prefs::load(&conn)))
}

/// `set_prefs`：写用户偏好（task-057）。整体覆盖写；任一字段失败即返回 INTERNAL。
///
/// issue #54：`safebox_enabled` 是高风险开关，切换时额外写一条 `safebox_toggle`
/// 审计（包含旧值与新值），确保关闭保险箱不可被静默执行。
/// issue #58：`auto_create_restore_point` 默认开启，切换时同样写审计，
/// 避免关闭还原点退路不可追溯。
#[tauri::command]
pub async fn set_prefs(
    prefs: engine::prefs::Prefs,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::prefs::Prefs>, String> {
    let conn = match engine::db::conn::open(&paths.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[set_prefs] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    let safebox_before = engine::prefs::get_safebox_enabled(&conn);
    let restore_point_before = engine::prefs::get_auto_create_restore_point(&conn);
    if let Err(e) = engine::prefs::set_auto_restart(&conn, prefs.auto_restart_on_close) {
        eprintln!("[set_prefs] write: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    if let Err(e) = engine::prefs::set_auto_check_app_updates(&conn, prefs.auto_check_app_updates) {
        eprintln!("[set_prefs] write auto_check_app_updates: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    if let Err(e) =
        engine::prefs::set_auto_check_rules_updates(&conn, prefs.auto_check_rules_updates)
    {
        eprintln!("[set_prefs] write auto_check_rules_updates: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    // task-058：白名单与开关分开两个 key 存（开关是 bool、白名单是 JSON 数组），
    // 一起写成功才算保存成功；任一步失败都返回 INTERNAL 让前端回滚 UI。
    if let Err(e) = engine::prefs::set_restart_whitelist(&conn, &prefs.restart_whitelist) {
        eprintln!("[set_prefs] write whitelist: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    // task-061：主题。非法值由 set_theme 内部归一化成 system（不报错）。
    if let Err(e) = engine::prefs::set_theme(&conn, &prefs.theme) {
        eprintln!("[set_prefs] write theme: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    // task-061：自动扫描开关与间隔。间隔非法值由 set_auto_scan_interval 归一化成 daily。
    if let Err(e) = engine::prefs::set_auto_scan_enabled(&conn, prefs.auto_scan_enabled) {
        eprintln!("[set_prefs] write auto_scan_enabled: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    if let Err(e) = engine::prefs::set_auto_scan_interval(&conn, &prefs.auto_scan_interval) {
        eprintln!("[set_prefs] write auto_scan_interval: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    // task-084 B1：自动扫描完成后自动清理 L1。bool，与 auto_scan_enabled 同层。
    if let Err(e) = engine::prefs::set_auto_clean_l1(&conn, prefs.auto_clean_l1) {
        eprintln!("[set_prefs] write auto_clean_l1: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    // B1 附表：预估释放阈值。≤0 由 get 回退默认，这里直接落库原值。
    if let Err(e) = engine::prefs::set_auto_clean_l1_threshold(&conn, prefs.auto_clean_l1_threshold)
    {
        eprintln!("[set_prefs] write auto_clean_l1_threshold: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    // task-084 B5：dev_cache 是否识别 Gradle/Maven 依赖缓存。bool，默认 false。
    if let Err(e) = engine::prefs::set_dev_cache_gradle_maven(&conn, prefs.dev_cache_gradle_maven) {
        eprintln!("[set_prefs] write dev_cache_gradle_maven: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    // issue #54：启用保险箱。默认 true；关闭后手动清理直接永久删除、自动清理跳过。
    if let Err(e) = engine::prefs::set_safebox_enabled(&conn, prefs.safebox_enabled) {
        eprintln!("[set_prefs] write safebox_enabled: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    // issue #58：清理前自动创建系统还原点。默认 true；关闭后所有清理路径都不建点。
    if let Err(e) =
        engine::prefs::set_auto_create_restore_point(&conn, prefs.auto_create_restore_point)
    {
        eprintln!("[set_prefs] write auto_create_restore_point: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    // 开关发生变化时写审计：高风险操作不允许静默切换。
    if prefs.safebox_enabled != safebox_before {
        let detail = serde_json::json!({
            "enabled": prefs.safebox_enabled,
            "previous": safebox_before,
        })
        .to_string();
        if let Err(e) = conn.execute(
            "INSERT INTO audit_log (ts, actor, action, target, detail, result)
             VALUES (?1, 'user', 'safebox_toggle', 'prefs.safebox_enabled', ?2, 'success')",
            engine::rusqlite::params![now_unix_secs() as i64, detail],
        ) {
            eprintln!("[set_prefs] audit safebox_toggle failed: {e}");
        }
    }
    if prefs.auto_create_restore_point != restore_point_before {
        let detail = serde_json::json!({
            "enabled": prefs.auto_create_restore_point,
            "previous": restore_point_before,
        })
        .to_string();
        if let Err(e) = conn.execute(
            "INSERT INTO audit_log (ts, actor, action, target, detail, result)
             VALUES (?1, 'user', 'restore_point_toggle', 'prefs.auto_create_restore_point', ?2, 'success')",
            engine::rusqlite::params![now_unix_secs() as i64, detail],
        ) {
            eprintln!("[set_prefs] audit restore_point_toggle failed: {e}");
        }
    }
    Ok(Envelope::ok(engine::prefs::Prefs::load(&conn)))
}

// ===================== task-063：报告导出 =====================

/// `report_export`：把一次清理结果渲染成 HTML / CSV 并落盘。
///
/// **入参带整个 `summary`**：清理结果只存在于前端内存（DB 里 `cleanup_item` 的
/// 行在删除后状态已变，重建不出「哪条失败、为什么」），所以由前端把结果原样传回。
/// 这也让「导出」是纯函数式的——不依赖任何后端会话状态。
///
/// **落盘位置**：`path` 给定时写到用户指定目录（目录不存在会自动创建），
/// 这是 PRD P0-6「用户自选保存位置」的能力；不传时回落到 `data_root/reports`
/// （早起版本固定目录的既有行为，前端仍可只依赖默认目录）。
///
/// 返回落盘后的**绝对路径**，前端可展示给用户「报告已保存到 …」。
#[tauri::command]
pub async fn report_export(
    format: String,
    summary: engine::execute::executor::ExecuteSummary,
    drive: Option<String>,
    path: Option<String>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<String>, String> {
    let drive = drive.unwrap_or_else(|| "C".to_string());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let snapshot = engine::report::DriveSnapshot {
        before_used_bytes: summary.disk_before_bytes,
        after_used_bytes: summary.disk_after_bytes,
    };
    let meta = engine::report::ReportMeta {
        generated_at: now,
        drive: &drive,
        snapshot,
    };

    // 只认两种格式，其余按 html 处理（前端只会传这两个值）。
    let (content, ext) = if format == "csv" {
        (engine::report::build_csv(&summary), "csv")
    } else {
        (engine::report::build_html(&summary, &meta), "html")
    };

    let filename = format!("cleanup-report-{now}.{ext}");
    // task-086 1.1：用户指定路径优先；空白 / 未传回落默认 `data_root/reports`。
    let dir = resolve_export_dir(path.as_deref(), &paths.data_root);
    match engine::report::write_report(&dir, &filename, &content) {
        Ok(p) => Ok(Envelope::ok(p.to_string_lossy().to_string())),
        Err(e) => {
            eprintln!("[report_export] {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// task-086 1.1：解析报告导出目录。
///
/// 纯函数抽出是为了可单测：`path` 给非空目录时用它（自动 trim、忽略纯空白），
/// 否则回落 `data_root/reports`（PRD P0-6 之前的固定目录行为）。
fn resolve_export_dir(path: Option<&str>, data_root: &std::path::Path) -> std::path::PathBuf {
    match path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => std::path::PathBuf::from(p),
        None => data_root.join("reports"),
    }
}

#[cfg(test)]
mod report_export_tests {
    use super::resolve_export_dir;

    fn mkdata() -> std::path::PathBuf {
        std::env::temp_dir().join("cdisk-report-test")
    }

    #[test]
    fn none_falls_back_to_default() {
        let dir = resolve_export_dir(None, &mkdata());
        assert_eq!(dir, mkdata().join("reports"));
    }

    #[test]
    fn blank_and_whitespace_fall_back() {
        let d1 = resolve_export_dir(Some("   "), &mkdata());
        assert_eq!(d1, mkdata().join("reports"));
        let d2 = resolve_export_dir(Some(""), &mkdata());
        assert_eq!(d2, mkdata().join("reports"));
    }

    #[test]
    fn custom_path_is_trimmed_and_used() {
        let dir = resolve_export_dir(Some("  D:\\my\\exports  "), &mkdata());
        assert_eq!(dir, std::path::PathBuf::from("D:\\my\\exports"));
    }

    #[test]
    fn custom_relative_path_is_preserved() {
        let dir = resolve_export_dir(Some("./out"), &mkdata());
        assert_eq!(dir, std::path::PathBuf::from("./out"));
    }
}

// ===================== task-063：磁盘空间 =====================

/// `drive_usage`：查某个盘的总量/已用/可用（仪表盘环形图数据源）。
///
/// `drive` 不传时默认 `"C"`——本工具主要面向 C 盘，前端可以只在需要时显式指定。
#[tauri::command]
pub async fn drive_usage(
    drive: Option<String>,
) -> Result<Envelope<engine::report::DriveUsage>, String> {
    let d = drive.unwrap_or_else(|| "C".to_string());
    match engine::report::drive_usage(&d) {
        Ok(u) => Ok(Envelope::ok(u)),
        Err(e) => {
            eprintln!("[drive_usage] {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `drive_list`：枚举所有**固定**磁盘（task-077 多盘 UI 的数据源）。
///
/// 与 `drive_usage` 的分工：`drive_list` 回答「有哪些盘、各剩多少」，
/// `drive_usage` 回答「某个盘现在剩多少」（清理前后对比要用它再查一次）。
///
/// **不缓存**：插拔 U 盘、挂载 / 卸载网络盘都会改变结果，缓存只会让用户看到过期的
/// 盘列表。`GetLogicalDrives` 本身是微秒级调用，前端每次进页面查一次足够。
///
/// 非 Windows 返回空数组（不是错误）：本项目只支持 Windows，但单测要在别的平台
/// 能编译运行，给空数组比给错误码更好断言。
#[tauri::command]
pub async fn drive_list() -> Result<Envelope<Vec<engine::scan::drive_enum::DriveInfo>>, String> {
    let drives = engine::scan::drive_enum::fixed_drives();
    if drives.is_empty() {
        // 空列表在 Windows 上说明枚举真的失败了（至少系统盘一定在），留日志便于排障；
        // 但仍然返回成功信封——「没有盘」不是业务错误，前端按空态渲染。
        eprintln!("[drive_list] 未枚举到任何固定盘");
    }
    Ok(Envelope::ok(drives))
}

// ===================== task-083：软件感知 =====================

/// 列出本机已安装软件（注册表 Uninstall 键，HKLM 优先去重）。
///
/// **只读、不写 DB、不依赖 AppPaths**：软件清单是纯「看一眼系统现状」，
/// 不需要会话、不需要事务，也不需要用户数据目录可写。
/// 空清单不是错误——精简系统 / CI runner 上确实可能一条都没有。
#[tauri::command]
pub async fn software_inventory(
) -> Result<Envelope<Vec<engine::scan::software_enum::SoftwareEntry>>, String> {
    let entries = engine::scan::software_enum::enumerate_installed();
    Ok(engine::ipc::commands::software_inventory::inventory_envelope(entries))
}

// ===================== task-078：用户自定义规则 =====================
//
// # 错误为什么走 `Err(String)` 而不是 `Envelope::err(...)`
//
// `Envelope.message` 是 `&'static str`（TRD §5.1 的固定文案表），装不下
// 「路径模式太宽泛：必须指定到具体目录」这种**逐条不同**的校验原因。
// 用 `Envelope::err(INTERNAL)` 的话用户只会看到「内部错误」，完全不知道
// 自己哪写错了——而这个功能的主要失败模式就是用户写错模式。
//
// 所以校验/存储失败一律 `Err(e.to_string())`：Tauri 把它变成前端 promise 的
// 拒绝值，`api()` 抛出的就是这句话，页面直接显示。这与
// `cleanup_list_pending` 里 `open(...).map_err(|e| e.to_string())?` 是同一套。

/// `user_rules_list`：列出全部用户规则（启用 + 停用，按 id 升序）。
#[tauri::command]
pub async fn user_rules_list(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<Vec<engine::ipc::commands::user_rules::UserRule>>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let rules = engine::ipc::commands::user_rules::list(&conn).map_err(|e| e.to_string())?;
    Ok(Envelope::ok(rules))
}

/// `user_rules_add`：新增一条规则。参数名走 Tauri 2 的 camelCase→snake_case。
#[tauri::command]
pub async fn user_rules_add(
    name: String,
    pattern: String,
    risk_level: String,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::ipc::commands::user_rules::UserRule>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let rule = engine::ipc::commands::user_rules::add(&conn, &name, &pattern, &risk_level)
        .map_err(|e| e.to_string())?;
    eprintln!("[user_rules_add] id={} pattern={}", rule.id, rule.pattern);
    Ok(Envelope::ok(rule))
}

/// `user_rules_update`：整条更新（名称 / 模式 / 风险等级 / 启用）。
#[tauri::command]
pub async fn user_rules_update(
    id: i64,
    name: String,
    pattern: String,
    risk_level: String,
    enabled: bool,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::ipc::commands::user_rules::UserRule>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let rule =
        engine::ipc::commands::user_rules::update(&conn, id, &name, &pattern, &risk_level, enabled)
            .map_err(|e| e.to_string())?;
    Ok(Envelope::ok(rule))
}

/// `user_rules_set_enabled`：只切启用开关。
///
/// 单独一条命令而不是让前端调 `user_rules_update`：开关是单字段高频操作，
/// 复用 update 要求前端把 name/pattern/risk 一起回传，多传一个字段就多一个
/// 「用户改了名字没保存就切开关，名字被旧值覆盖」的机会。
#[tauri::command]
pub async fn user_rules_set_enabled(
    id: i64,
    enabled: bool,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::ipc::commands::user_rules::UserRule>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let rule = engine::ipc::commands::user_rules::set_enabled(&conn, id, enabled)
        .map_err(|e| e.to_string())?;
    Ok(Envelope::ok(rule))
}

/// `user_rules_delete`：删除一条规则。返回 `true` = 真的删了。
#[tauri::command]
pub async fn user_rules_delete(
    id: i64,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<bool>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let removed =
        engine::ipc::commands::user_rules::delete(&conn, id).map_err(|e| e.to_string())?;
    eprintln!("[user_rules_delete] id={id} removed={removed}");
    Ok(Envelope::ok(removed))
}

/// 用户规则导出目录：`<data_root>/user_rules/exports/`。
///
/// 与 [`plans_export_dir`] 同样的固定目录模式：本项目没引 `tauri-plugin-dialog`，
/// 没有系统文件选择框，导出写固定目录、把完整路径返回给界面，导入时让用户把
/// 路径粘回来。
fn user_rules_exports_dir(paths: &AppPaths) -> std::path::PathBuf {
    paths.data_root.join("user_rules").join("exports")
}

/// `user_rules_export`：把全部用户规则导成一个 JSON 文件，返回落盘绝对路径。
///
/// 导出的文件带格式标记 `cclean-user-rules` + 版本号，导入侧据此校验，防止把
/// 方案或其他 JSON 当规则导进来。空规则库也照常导出（前端用「N 条」提示）——
/// 空的导出文件在下一次导入时是合法的（0 条新增，不算错误）。
#[tauri::command]
pub async fn user_rules_export(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<String>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let json = engine::ipc::commands::user_rules::export_to_json(
        &conn,
        engine::ipc::commands::plan::now_secs(),
    )
    .map_err(|e| e.to_string())?;

    let dir = user_rules_exports_dir(&paths);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建导出目录失败: {e}"))?;
    let filename = format!(
        "user-rules-{}.json",
        engine::ipc::commands::plan::now_secs()
    );
    let path = dir.join(filename);
    std::fs::write(&path, json).map_err(|e| format!("写导出文件失败: {e}"))?;

    let p = path.display().to_string();
    eprintln!("[user_rules_export] 已导出 → {p}");
    Ok(Envelope::ok(p))
}

/// `user_rules_import`：从用户给出的 JSON 文件路径导入规则，返回合并结果。
///
/// `policy` 控制撞车（库里已有同 pattern）时的行为：`"overwrite"` 用文件里的
/// 新值覆盖，其余（含缺省）一律 `"skip"`——保守，永不覆盖用户已有数据。
/// 新增的规则仍走完整校验（L1/L2、静态根、红线），不因导入而绕过。
#[tauri::command]
pub async fn user_rules_import(
    file_path: String,
    policy: String,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::ipc::commands::user_rules::ImportResult>, String> {
    let policy = match policy.to_ascii_lowercase().as_str() {
        "overwrite" => engine::ipc::commands::user_rules::ConflictPolicy::Overwrite,
        _ => engine::ipc::commands::user_rules::ConflictPolicy::Skip,
    };
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let raw =
        std::fs::read_to_string(&file_path).map_err(|e| format!("读文件 {file_path} 失败: {e}"))?;
    let result = engine::ipc::commands::user_rules::import_from_json(&conn, &raw, policy)
        .map_err(|e| e.to_string())?;
    eprintln!(
        "[user_rules_import] added={} skipped={} overwritten={} rejected={}",
        result.added, result.skipped, result.overwritten, result.rejected
    );
    Ok(Envelope::ok(result))
}

// ===================== task-062：托盘 / 开机自启 =====================

/// `quit_app`：真正退出进程。
///
/// 托盘菜单的「退出」**不会**直接调它——先 emit `tray://quit-request` 让前端弹
/// 二次确认，用户点「确定」后才调到这里。PRD 要求「退出二次确认」，而托盘菜单
/// 回调里没有 WebView，弹不了 `confirm`。
#[tauri::command]
pub fn quit_app(app: tauri::AppHandle) {
    eprintln!("[quit_app] 用户确认退出，进程结束");
    app.exit(0);
}

/// `get_autostart_enabled`：开机自启是否开启。
///
/// **真实来源是系统注册表**（插件封装了 `HKCU\...\Run`），不另存一份 prefs——
/// 否则用户在「任务管理器 → 启动」里手动禁用了，我们的 prefs 还写着 true，
/// 两边打架。读插件状态永远是对的。
#[tauri::command]
pub fn get_autostart_enabled(app: tauri::AppHandle) -> Result<Envelope<bool>, String> {
    use tauri_plugin_autostart::ManagerExt;
    match app.autolaunch().is_enabled() {
        Ok(v) => Ok(Envelope::ok(v)),
        Err(e) => {
            // 读不到不等于「没开」——但要给前端一个确定答案，按未开启处理并留日志。
            eprintln!("[autostart] is_enabled 失败: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `set_autostart_enabled`：开 / 关开机自启。返回**写入后**的真实状态。
#[tauri::command]
pub fn set_autostart_enabled(
    app: tauri::AppHandle,
    enabled: bool,
) -> Result<Envelope<bool>, String> {
    use tauri_plugin_autostart::ManagerExt;
    let mgr = app.autolaunch();
    let r = if enabled { mgr.enable() } else { mgr.disable() };
    if let Err(e) = r {
        eprintln!("[autostart] set({enabled}) 失败: {e}");
        return Ok(Envelope::err(INTERNAL));
    }
    // 回读一次，把系统真实状态返回给前端（避免 UI 与实际不一致）。
    let actual = mgr.is_enabled().unwrap_or(enabled);
    Ok(Envelope::ok(actual))
}

// ===================== task-065：WinSxS 组件存储（C 模块） =====================

/// `winsxs_analyze`：跑 `dism /online /cleanup-image /analyzecomponentstore`。
///
/// **会弹 UAC**（DISM 必须管理员权限，实测非提权返回错误 740）。所以只能由用户
/// 主动点「分析」触发，绝不能在页面加载时自动跑。
///
/// # 为什么失败走 `Err(String)` 而不是信封
///
/// DISM 的失败原因（退出码 + 输出尾部）必须让用户看到，但 `Envelope` 的
/// `message` 是 `&'static str`、`data` 被出参类型钉死，动态文本塞不进去。
/// 这与本文件里 `engine::db::conn::open(...).map_err(|e| e.to_string())?` 的
/// 处理方式一致：**环境/权限类失败走 `Err`，业务判定失败才走信封**。
#[tauri::command]
pub async fn winsxs_analyze(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::scan::winsxs::WinsxsAnalysis>, String> {
    let exe = locate_elevation_exe(&paths).ok_or_else(|| {
        eprintln!("[winsxs_analyze] 提权 exe 未找到");
        "提权组件缺失，无法分析组件存储（请重新安装）".to_string()
    })?;

    let analysis = engine::scan::winsxs::analyze(&exe).map_err(|e| {
        eprintln!("[winsxs_analyze] {e}");
        e
    })?;

    eprintln!(
        "[winsxs_analyze] reclaimable={}B packages={} recommended={}",
        analysis.reclaimable_bytes, analysis.reclaimable_packages, analysis.recommended_cleanup
    );
    Ok(Envelope::ok(analysis))
}

/// `winsxs_cleanup`：跑 `dism /online /cleanup-image /startcomponentcleanup`。
///
/// # 会弹两次 UAC
///
/// 1. 建系统还原点（提权命令 `create_restore_point`）；
/// 2. 跑 DISM（提权命令 `dism_cleanup`）。
///
/// 两个独立的提权进程——还原点必须**先落地**才动手清，合并成一个进程反而做不到
/// 「建点失败就中止」的语义。
///
/// # `skipRestorePoint`
///
/// 还原点建失败时返回 2007（RESTOREPOINT_FAILED），前端据此弹「是否继续清理？」；
/// 用户点继续 → 带 `skipRestorePoint: true` 重调本命令。
///
/// # 进度
///
/// 每读到 DISM 的一行就 emit 一个 `winsxs://progress` 事件。emit 失败（窗口已关）
/// 只打日志——进度通道绝不能影响清理本身。
#[tauri::command]
pub async fn winsxs_cleanup(
    app: tauri::AppHandle,
    skip_restore_point: Option<bool>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::scan::winsxs::WinsxsCleanupResult>, String> {
    use tauri::Emitter;

    let exe = locate_elevation_exe(&paths).ok_or_else(|| {
        eprintln!("[winsxs_cleanup] 提权 exe 未找到");
        "提权组件缺失，无法清理组件存储（请重新安装）".to_string()
    })?;
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;

    let on_line = |seq: u64, line: &str| {
        let payload = engine::scan::winsxs::WinsxsProgress {
            seq,
            line: line.to_string(),
        };
        if let Err(e) = app.emit(engine::scan::winsxs::WINSXS_PROGRESS_EVENT, payload) {
            eprintln!("[winsxs_cleanup] emit progress failed: {e}");
        }
    };

    match engine::scan::winsxs::cleanup(&conn, &exe, skip_restore_point == Some(true), &on_line) {
        Ok(r) => {
            eprintln!(
                "[winsxs_cleanup] ok={} exit={} restorePoint={:?} lines={}",
                r.ok, r.exit_code, r.restore_point_seq, r.line_count
            );
            Ok(Envelope::ok(r))
        }
        Err(engine::scan::winsxs::WinsxsCleanupError::RestorePoint(m)) => {
            // 2007：前端弹「是否继续清理？」，用户点继续后带 skipRestorePoint 重调。
            // 原因只写日志——Envelope 的 data 类型被出参钉死，塞不进字符串。
            eprintln!("[winsxs_cleanup] 还原点创建失败: {m}");
            Ok(Envelope::err(engine::ipc::error_codes::RESTOREPOINT_FAILED))
        }
        Err(e) => {
            // 提权链路失败（UAC 被取消等）：原因必须让用户看到。
            eprintln!("[winsxs_cleanup] {e}");
            Err(e.to_string())
        }
    }
}

// ===================== task-066：大文件地图（E 模块） =====================

/// `big_files_scan`：大文件地图（task-066；task-084 B3 跨盘）。
///
/// # 只读
///
/// 扫 hiberfil.sys / Windows.old / 回收站 / 各盘 Top 大文件，**一个字节都不删**。
/// 这几类的正规处理方式各不相同（`powercfg /h off`、磁盘清理、清空回收站、
/// 用户自己判断），所以本命令只负责「量出来 + 给建议」。
///
/// # task-084 B3 跨盘
///
/// v0.5.0 起覆盖所有**固定盘**：系统盘沿用用户目录语义（三分类卡 + 目标空间 + Top），
/// 非系统盘扫盘顶一级目录的 Top 大文件。每个条目带 `drive_letter`，前端据此分组展示。
///
/// # 为什么是 async
///
/// 大文件要遍历多盘，几万到几十万条目，同步跑会卡住 IPC 线程池。
/// async 让它跑在 Tauri 的异步执行器上，UI 不受影响。
///
/// # 耗时保护
///
/// engine 侧有「20 万条目 / 20 秒」双上限（每盘独立），撞到就返回 `truncated: true`——
/// 宁可少列几条，也不能让一次点击变成「转圈几分钟」。
#[tauri::command]
pub async fn big_files_scan() -> Result<Envelope<engine::scan::big_files::BigFilesReport>, String> {
    let env = engine::ipc::commands::big_files::handle_big_files_scan_all_drives();

    // 只打一行摘要：扫描结果的明细可能有 100 条，全打出来日志没法看。
    if let Some(r) = &env.data {
        eprintln!(
            "[big_files_scan] drives top={} total={}B scanned={} truncated={} {}ms",
            r.top_files.len(),
            r.total_bytes,
            r.scanned_entries,
            r.truncated,
            r.elapsed_ms
        );
    }
    Ok(env)
}

// ===================== task-066：大文件地图（E 模块） =====================

/// `big_files_folder_stats`：用户目录 Top20 文件夹分布（task-084 A3）。
///
/// 纯只读扫描 `Downloads/Documents/Desktop/AppData`，按子树总大小倒序输出 Top20。
/// 页面改造后作为「文件夹分布」tab 的数据源。
#[tauri::command]
pub async fn big_files_folder_stats(
) -> Result<Envelope<Vec<engine::scan::modules::folder_stats::FolderStat>>, String> {
    Ok(engine::ipc::commands::big_files::handle_big_files_folder_stats())
}

/// `big_files_duplicates`：>10MB 文件的 SHA-256 重复检测（task-084 A2）。
///
/// 纯只读报告，不删除；每组保留最新修改时间那份（`isKeep=true`）。
#[tauri::command]
pub async fn big_files_duplicates(
) -> Result<Envelope<Vec<engine::scan::modules::dup_files::DupGroup>>, String> {
    Ok(engine::ipc::commands::big_files::handle_big_files_duplicates())
}

// ===================== task-067：残留增强（D 模块） =====================

/// `residual_scan`：注册表卸载列表 ↔ 文件目录交叉比对。
///
/// 只读——扫注册表和目录，不改任何东西。会返回两类：
/// - **类型 A**（`confidence=high`）：注册表有 `InstallLocation` 但目录已不存在；
/// - **类型 B**（`confidence=low`）：安装目录存在但注册表找不到归属。
///
/// 类型 B 的误判率天然偏高（绿色软件/商店应用/无 `InstallLocation` 的程序都会
/// 落进来），所以后端一律标 `riskLevel=L2`，前端必须逐项确认。
#[tauri::command]
pub async fn residual_scan() -> Result<Envelope<engine::scan::residual::ResidualReport>, String> {
    let env = engine::ipc::commands::residual::handle_residual_scan();
    if let Some(r) = &env.data {
        eprintln!(
            "[residual_scan] entries={} dirs={} typeA={} typeB={} total={}B {}ms",
            r.registry_entries,
            r.dirs_scanned,
            r.registry_items.len(),
            r.file_items.len(),
            r.total_bytes,
            r.elapsed_ms
        );
    }
    Ok(env)
}

/// `residual_delete`：把勾选的残留目录**移入保险箱**（7 天可恢复）。
///
/// # 不是直接删
///
/// 先过 `engine::execute::delete::execute` 的唯一入口红线校验，再
/// `SafeBoxDeleter::delete_dir` 整体 rename 进 `%APPDATA%\...\safe_box`。
/// 目录结构完整保留，恢复后目录树原样回来；7 天后由 `purge_expired` 永久删除。
///
/// # 为什么需要 conn
///
/// `SafeBoxDeleter` 移入时要写 `safe_box` 行（7 天后 purge 靠它）。没有行
/// 就是「文件移走了但没人记得」，永远清不掉。
#[tauri::command]
pub async fn residual_delete(
    paths: Vec<String>,
    paths_ctx: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::scan::residual::ResidualDeleteResult>, String> {
    let conn = engine::db::conn::open(&paths_ctx.data_root).map_err(|e| e.to_string())?;

    let env =
        engine::ipc::commands::residual::handle_residual_delete(&paths, &conn, &paths_ctx.box_dir);
    if let Some(r) = &env.data {
        eprintln!(
            "[residual_delete] moved={} failed={} bytes={}",
            r.moved.len(),
            r.failed.len(),
            r.bytes_moved
        );
        for f in &r.failed {
            eprintln!("[residual_delete] 失败 {}: {}", f.path, f.reason);
        }
    }
    Ok(env)
}

/// `residual_locate`（task-084 A4）：调起资源管理器并**选中**目标路径。
///
/// 先用 engine 的 `handle_residual_locate` 做路径存在性校验：
/// - 路径已不存在 → 返回 **2008**（`RESIDUAL_LOCATE_NOT_FOUND`），前端提示并刷新列表；
/// - 路径存在 → `explorer.exe /select,<path>` 打开并选中该文件/目录。
///
/// `explorer` 是异步 UI 程序，`Command::spawn()` 不阻塞等待它退出（阻塞会卡住
/// 调用它的 JS）。spawn 失败（例如路径处理不当）记日志，仍返回 ok——此时
/// `handle_residual_locate` 已确认路径存在，val 承载的是待定位路径。
#[tauri::command]
pub async fn residual_locate(path: String) -> Result<Envelope<String>, String> {
    let env = engine::ipc::commands::residual::handle_residual_locate(&path);
    if env.code == engine::ipc::error_codes::RESIDUAL_LOCATE_NOT_FOUND.code {
        return Ok(env);
    }

    // 路径校验已过（exists），真正调 explorer 打开并选中。
    if let Err(e) = std::process::Command::new("explorer.exe")
        .arg(format!("/select,{}", path))
        .spawn()
    {
        eprintln!("[residual_locate] explorer 启动失败: {e}");
    }
    Ok(env)
}

// ===================== task-068：注册表健康中心（F 模块） =====================

/// 计划任务目录（`%SystemRoot%\System32\Tasks`）。
///
/// 不写死 `C:/Windows`：系统装在别的盘 / 改过 SystemRoot 的机器上会读空。
fn scheduled_tasks_dir() -> std::path::PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:/Windows".to_string());
    std::path::PathBuf::from(root)
        .join("System32")
        .join("Tasks")
}

/// `registry_health_scan`：Run 键 / 卸载残留 / 计划任务三分类体检（只读）。
///
/// `taskScanAvailable` 会如实反映计划任务目录能不能读——普通用户对该目录
/// 就是 Permission denied，前端要区分「没有任务」和「读不到」。
#[tauri::command]
pub async fn registry_health_scan(
) -> Result<Envelope<engine::scan::registry_health::RegistryHealthReport>, String> {
    let env =
        engine::ipc::commands::registry_health::handle_registry_health_scan(&scheduled_tasks_dir());
    if let Some(r) = &env.data {
        eprintln!(
            "[registry_health_scan] run={} uninstall={} task={} taskReadable={} {}ms",
            r.run_items.len(),
            r.uninstall_items.len(),
            r.task_items.len(),
            r.task_scan_available,
            r.elapsed_ms
        );
    }
    Ok(env)
}

/// `registry_health_delete`：删除 Run 启动项，**删前自动导出 `.reg` 备份**。
///
/// # 只删值不删键
///
/// `HKCU\...\Run` 下一个值对应一个程序，删键会连带干掉同键下其他所有启动项。
///
/// # fail-closed
///
/// 备份写不出来、或 `registry_backup` 记录写不进去，就不删。备份落在
/// `<data_root>\registry_backups\`，双击 `.reg` 即可还原。
///
/// # 后端独立复核
///
/// 删除前重新读值、重新判 L3，**不信前端传的 `riskLevel`**。HKLM 64/32 位
/// Run 值必须经提权 exe 白名单命令删除；HKCU 留在当前进程。每一条结果都会
/// 写入 `registry_backup` 与 `audit_log`。
#[tauri::command]
pub async fn registry_health_delete(
    targets: Vec<RunTarget>,
    // issue #58：还原点失败后用户确认继续时传 true，跳过建点重试。
    skip_restore_point: Option<bool>,
    paths_ctx: tauri::State<'_, AppPaths>,
) -> Result<Envelope<RegistryDeleteResult>, String> {
    if targets.is_empty() {
        return Ok(Envelope::ok(RegistryDeleteResult::default()));
    }
    let backup_dir = paths_ctx.data_root.join("registry_backups");
    let now = now_unix_secs() as i64;
    let conn = match engine::db::conn::open(&paths_ctx.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[registry_health_delete] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    let elevation_exe = locate_elevation_exe(&paths_ctx);
    let mut result = RegistryDeleteResult::default();

    // issue #58：删除 Run 启动项属于统一触发范围（注册表删除）；开关开启时
    // 必须在动手前创建还原点，失败返回 2007，由前端二次确认后才允许跳过。
    let restore_decision = registry_restore_point_decision(&conn);
    let restore_point = if skip_restore_point == Some(true)
        || restore_decision != engine::restore::RestorePointDecision::Create
    {
        None
    } else {
        let Some(exe) = elevation_exe.as_deref() else {
            eprintln!("[registry_health_delete] 提权 exe 未找到，无法创建还原点");
            return Ok(Envelope::err(engine::ipc::error_codes::RESTOREPOINT_FAILED));
        };
        match engine::elevation::ensure_restore_point(&conn, exe) {
            Ok(rp) => Some(rp),
            Err(msg) => {
                eprintln!("[registry_health_delete] 还原点创建失败: {msg}");
                return Ok(Envelope::err(engine::ipc::error_codes::RESTOREPOINT_FAILED));
            }
        }
    };

    let mut l3_denied = 0usize;
    let mut elevation_cancelled = 0usize;
    let mut backup_failed = 0usize;

    for target in &targets {
        let display = target_display_path(target);
        let assessment = assess_run_target(target);
        let ready = match assessment {
            RunTargetAssessment::Missing => {
                registry_audit(
                    &conn,
                    now,
                    "user",
                    "registry_delete",
                    &display,
                    &serde_json::json!({ "status": "already_absent" }),
                    "success",
                    None,
                );
                continue;
            }
            RunTargetAssessment::Invalid { reason } => {
                registry_audit(
                    &conn,
                    now,
                    "user",
                    "registry_delete",
                    &display,
                    &serde_json::json!({ "reason": reason }),
                    "fail",
                    None,
                );
                result.failed.push(RegistryDeleteFailure {
                    name: target.value_name.clone(),
                    reason,
                });
                continue;
            }
            RunTargetAssessment::DeniedL3 { reason } => {
                l3_denied += 1;
                registry_audit(
                    &conn,
                    now,
                    "user",
                    "registry_delete",
                    &display,
                    &serde_json::json!({ "reason": reason }),
                    "denied",
                    Some(reason.as_str()),
                );
                result.failed.push(RegistryDeleteFailure {
                    name: target.value_name.clone(),
                    reason,
                });
                continue;
            }
            RunTargetAssessment::Ready(r) => r,
        };

        let backup_path = match write_run_backup(&backup_dir, &ready, now) {
            Ok(p) => p,
            Err(e) => {
                backup_failed += 1;
                let reason = format!("备份失败，已中止删除：{e}");
                let detail = serde_json::json!({ "reason": reason });
                registry_audit(
                    &conn,
                    now,
                    "user",
                    "registry_backup",
                    &display,
                    &detail,
                    "fail",
                    None,
                );
                registry_audit(
                    &conn,
                    now,
                    "user",
                    "registry_delete",
                    &display,
                    &serde_json::json!({ "stage": "backup", "reason": reason }),
                    "fail",
                    None,
                );
                result.failed.push(RegistryDeleteFailure {
                    name: ready.value_name,
                    reason,
                });
                continue;
            }
        };
        let backup_path_str = backup_path.to_string_lossy().to_string();

        let backup_id = match insert_registry_backup(
            &conn,
            &ready.reg_path,
            &ready.value_name,
            &ready.value_data,
            &backup_path_str,
            now,
        ) {
            Ok(id) => id,
            Err(e) => {
                let _ = std::fs::remove_file(&backup_path);
                backup_failed += 1;
                let reason = format!("备份记录写入失败，已中止删除：{e}");
                let detail = serde_json::json!({
                    "backupPath": backup_path_str,
                    "reason": reason,
                });
                registry_audit(
                    &conn,
                    now,
                    "user",
                    "registry_backup",
                    &display,
                    &detail,
                    "fail",
                    None,
                );
                registry_audit(
                    &conn,
                    now,
                    "user",
                    "registry_delete",
                    &display,
                    &serde_json::json!({ "stage": "backup_record", "reason": reason }),
                    "fail",
                    None,
                );
                result.failed.push(RegistryDeleteFailure {
                    name: ready.value_name,
                    reason,
                });
                continue;
            }
        };
        result.backups.push(backup_path_str.clone());
        registry_audit(
            &conn,
            now,
            "user",
            "registry_backup",
            &display,
            &serde_json::json!({
                "backupId": backup_id,
                "backupPath": backup_path_str,
                "regPath": ready.reg_path,
                "valueName": ready.value_name,
            }),
            "success",
            None,
        );

        let outcome = perform_run_delete(&ready, elevation_exe.as_deref());
        let db_result = match &outcome {
            RegistryDeleteOutcome::Deleted => "success",
            RegistryDeleteOutcome::ElevationCancelled(_) => "elevation_cancelled",
            RegistryDeleteOutcome::ElevationFailed(_) => "elevation_failed",
            RegistryDeleteOutcome::LocalFailed(_) => "failed",
        };
        if let Err(e) = update_registry_backup_result(&conn, backup_id, db_result) {
            eprintln!("[registry_health_delete] update registry_backup id={backup_id}: {e}");
        }
        let audit_actor = if ready.needs_elevation {
            "elevated"
        } else {
            "user"
        };
        let base_detail = serde_json::json!({
            "backupId": backup_id,
            "backupPath": backup_path_str,
            "regPath": ready.reg_path,
            "valueName": ready.value_name,
            "elevated": ready.needs_elevation,
        });
        match outcome {
            RegistryDeleteOutcome::Deleted => {
                registry_audit(
                    &conn,
                    now,
                    audit_actor,
                    "registry_delete",
                    &display,
                    &base_detail,
                    "success",
                    None,
                );
                result.deleted.push(ready.value_name);
            }
            RegistryDeleteOutcome::ElevationCancelled(reason) => {
                elevation_cancelled += 1;
                let detail = with_reason(&base_detail, "elevation", &reason);
                registry_audit(
                    &conn,
                    now,
                    "elevated",
                    "registry_elevation",
                    &display,
                    &detail,
                    "fail",
                    None,
                );
                registry_audit(
                    &conn,
                    now,
                    audit_actor,
                    "registry_delete",
                    &display,
                    &detail,
                    "fail",
                    None,
                );
                result.failed.push(RegistryDeleteFailure {
                    name: ready.value_name,
                    reason,
                });
            }
            RegistryDeleteOutcome::ElevationFailed(reason) => {
                let detail = with_reason(&base_detail, "elevation", &reason);
                registry_audit(
                    &conn,
                    now,
                    "elevated",
                    "registry_elevation",
                    &display,
                    &detail,
                    "fail",
                    None,
                );
                registry_audit(
                    &conn,
                    now,
                    audit_actor,
                    "registry_delete",
                    &display,
                    &detail,
                    "fail",
                    None,
                );
                result.failed.push(RegistryDeleteFailure {
                    name: ready.value_name,
                    reason,
                });
            }
            RegistryDeleteOutcome::LocalFailed(reason) => {
                let detail = with_reason(&base_detail, "delete", &reason);
                registry_audit(
                    &conn,
                    now,
                    audit_actor,
                    "registry_delete",
                    &display,
                    &detail,
                    "fail",
                    None,
                );
                result.failed.push(RegistryDeleteFailure {
                    name: ready.value_name,
                    reason,
                });
            }
        }
    }

    result.restore_point_name = restore_point.as_ref().map(|rp| rp.name.clone());
    result.restore_point_seq = restore_point.as_ref().map(|rp| rp.sequence);
    eprintln!(
        "[registry_health_delete] deleted={} failed={} backups={} restorePoint={:?}",
        result.deleted.len(),
        result.failed.len(),
        result.backups.len(),
        result.restore_point_seq
    );
    for b in &result.backups {
        eprintln!("[registry_health_delete] 备份 → {b}");
    }
    for f in &result.failed {
        eprintln!("[registry_health_delete] 失败 {}: {}", f.name, f.reason);
    }

    if result.deleted.is_empty() && !result.failed.is_empty() {
        if l3_denied == result.failed.len() {
            return Ok(Envelope::err(WHITELIST_DENIED));
        }
        if elevation_cancelled == result.failed.len() {
            return Ok(Envelope::err(ELEVATION_DENIED));
        }
        if backup_failed == result.failed.len() {
            return Ok(Envelope::err(REG_BACKUP_FAILED));
        }
    }
    Ok(Envelope::ok(result))
}

/// Result of one Run value deletion attempt.
enum RegistryDeleteOutcome {
    Deleted,
    ElevationCancelled(String),
    ElevationFailed(String),
    LocalFailed(String),
}

fn perform_run_delete(
    ready: &RunTargetReady,
    elevation_exe: Option<&Path>,
) -> RegistryDeleteOutcome {
    let outcome = if ready.needs_elevation {
        let Some(exe) = elevation_exe else {
            return RegistryDeleteOutcome::ElevationFailed(
                "提权程序未找到，无法删除 HKLM 启动项".to_string(),
            );
        };
        let Some(view) = ready.elevation_view else {
            return RegistryDeleteOutcome::ElevationFailed(
                "HKLM Run 视图缺失，拒绝删除".to_string(),
            );
        };
        match engine::elevation::delete_run_value(exe, view, &ready.value_name) {
            Err(e) if e.contains("取消") => RegistryDeleteOutcome::ElevationCancelled(e),
            Err(e) => RegistryDeleteOutcome::ElevationFailed(e),
            Ok(r) if !r.ok => RegistryDeleteOutcome::ElevationFailed(if r.message.is_empty() {
                "提权删除失败".to_string()
            } else {
                r.message
            }),
            Ok(_) => RegistryDeleteOutcome::Deleted,
        }
    } else {
        match engine::scan::winreg::delete_value(ready.root, &ready.subkey, &ready.value_name) {
            Ok(()) => RegistryDeleteOutcome::Deleted,
            Err(e) => RegistryDeleteOutcome::LocalFailed(e),
        }
    };

    if matches!(outcome, RegistryDeleteOutcome::Deleted)
        && run_value_exists(ready.root, &ready.subkey, &ready.value_name)
    {
        return if ready.needs_elevation {
            RegistryDeleteOutcome::ElevationFailed(
                "提权删除后复查仍发现该值，可能权限不足".to_string(),
            )
        } else {
            RegistryDeleteOutcome::LocalFailed("删除后复查仍发现该值，可能权限不足".to_string())
        };
    }
    outcome
}

fn with_reason(base: &serde_json::Value, stage: &str, reason: &str) -> serde_json::Value {
    let mut detail = base.clone();
    detail["stage"] = serde_json::json!(stage);
    detail["reason"] = serde_json::json!(reason);
    detail
}

#[allow(clippy::too_many_arguments)]
fn registry_audit(
    conn: &engine::rusqlite::Connection,
    ts: i64,
    actor: &str,
    action: &str,
    target: &str,
    detail: &serde_json::Value,
    result: &str,
    denial_reason: Option<&str>,
) {
    if let Err(e) = conn.execute(
        "INSERT INTO audit_log (ts, actor, action, target, detail, result, denial_reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        engine::rusqlite::params![
            ts,
            actor,
            action,
            target,
            detail.to_string(),
            result,
            denial_reason
        ],
    ) {
        eprintln!("[registry_health_delete] audit {action} {result} failed: {e}");
    }
}

/// `registry_backup_list`：History 注册表备份页（只读，附缺失文件标记与预览）。
#[tauri::command]
pub async fn registry_backup_list(
    limit: Option<i64>,
    paths_ctx: tauri::State<'_, AppPaths>,
) -> Result<Envelope<Vec<RegistryBackupEntry>>, String> {
    let conn = match engine::db::conn::open(&paths_ctx.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[registry_backup_list] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    match engine::scan::registry_health::list_registry_backups(&conn, limit.unwrap_or(200)) {
        Ok(rows) => Ok(Envelope::ok(rows)),
        Err(e) => {
            eprintln!("[registry_backup_list] list: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `registry_backup_export`：把历史 `.reg` 备份复制到 `<data_root>\registry_exports\`。
#[tauri::command]
pub async fn registry_backup_export(
    id: i64,
    paths_ctx: tauri::State<'_, AppPaths>,
) -> Result<Envelope<RegistryBackupExport>, String> {
    let conn = match engine::db::conn::open(&paths_ctx.data_root) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[registry_backup_export] open db: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    let entry = match engine::scan::registry_health::get_registry_backup(&conn, id) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return Ok(Envelope::ok(RegistryBackupExport {
                exported: false,
                path: None,
                message: "备份记录不存在".to_string(),
            }));
        }
        Err(e) => {
            eprintln!("[registry_backup_export] get id={id}: {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };
    let dir = paths_ctx.data_root.join("registry_exports");
    let now = now_unix_secs() as i64;
    match engine::scan::registry_health::export_registry_backup(&entry, &dir) {
        Ok(r) => {
            let detail = serde_json::json!({
                "backupId": id,
                "exported": r.exported,
                "path": r.path,
                "message": r.message,
            });
            registry_audit(
                &conn,
                now,
                "user",
                "registry_backup_export",
                &entry.export_file_path,
                &detail,
                if r.exported { "success" } else { "fail" },
                None,
            );
            Ok(Envelope::ok(r))
        }
        Err(e) => {
            eprintln!("[registry_backup_export] id={id}: {e}");
            let detail = serde_json::json!({ "backupId": id, "reason": e });
            registry_audit(
                &conn,
                now,
                "user",
                "registry_backup_export",
                &entry.export_file_path,
                &detail,
                "fail",
                None,
            );
            Ok(Envelope::err(INTERNAL))
        }
    }
}

// ===================== task-072：清理方案模板（P1-7） =====================

/// 方案导出目录：`<data_root>/plans/exports/`。
///
/// 与 `report_export` 同一思路——不弹系统「另存为」，因为本项目没引
/// `tauri-plugin-dialog`（安装包体积与权限面都要涨）。导出后把绝对路径返回给
/// 界面，用户复制到资源管理器即可；导入时把路径粘回来。
fn plans_export_dir(paths: &AppPaths) -> std::path::PathBuf {
    paths.data_root.join("plans").join("exports")
}

/// `plan_save`：把当前勾选的清理项保存成命名方案。
///
/// 收 `itemIds` 而不是三元组：前端 `PendingItem` 里没有 `category`，拼不出完整
/// 三元组；由后端反查 `cleanup_item` 更可靠。
///
/// 一个都没勾时返回 **2001**（待清理清单为空），前端据此提示「先勾选条目」。
#[tauri::command]
pub async fn plan_save(
    name: String,
    item_ids: Vec<i64>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<i64>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let env = engine::ipc::commands::plan::handle_plan_save(
        &conn,
        &name,
        &item_ids,
        engine::ipc::commands::plan::now_secs(),
    )?;
    if let Some(id) = env.data {
        eprintln!("[plan_save] 已保存方案 id={id}，条目 {} 条", item_ids.len());
    }
    Ok(env)
}

/// `plan_list`：列出所有方案，附「本次匹配到多少条 / 多大」。
#[tauri::command]
pub async fn plan_list(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<Vec<engine::ipc::commands::plan::PlanSummary>>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let env = engine::ipc::commands::plan::handle_plan_list(&conn)?;
    if let Some(v) = &env.data {
        eprintln!("[plan_list] 共 {} 个方案", v.len());
    }
    Ok(env)
}

/// `plan_delete`：删除方案（前端已 confirm）。
#[tauri::command]
pub async fn plan_delete(
    id: i64,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<i64>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    engine::ipc::commands::plan::handle_plan_delete(&conn, id)
}

/// `plan_apply`：把方案里的三元组映射成**当前**的清理项 id，供 Items 页恢复勾选。
///
/// 返回 `itemIds` + `unmatched`：匹配不到的路径要让用户看到「有 N 条本次没找到」，
/// 不能悄悄少勾。
#[tauri::command]
pub async fn plan_apply(
    id: i64,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::ipc::commands::plan::PlanApplied>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let env = engine::ipc::commands::plan::handle_plan_apply(&conn, id)?;
    if let Some(r) = &env.data {
        eprintln!(
            "[plan_apply] 方案「{}」匹配 {} 条，未匹配 {} 条",
            r.name,
            r.item_ids.len(),
            r.unmatched.len()
        );
    }
    Ok(env)
}

/// `plan_export`：导出方案为 JSON，返回落盘绝对路径。
#[tauri::command]
pub async fn plan_export(
    id: i64,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<String>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let dir = plans_export_dir(&paths);
    let env = engine::ipc::commands::plan::handle_plan_export(
        &conn,
        id,
        &dir,
        engine::ipc::commands::plan::now_secs(),
    )?;
    if let Some(p) = &env.data {
        eprintln!("[plan_export] 已导出 → {p}");
    }
    Ok(env)
}

/// `plan_import`：从用户给定的 JSON 文件路径导入方案，返回新方案 id。
#[tauri::command]
pub async fn plan_import(
    file_path: String,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<i64>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let env = engine::ipc::commands::plan::handle_plan_import(
        &conn,
        &file_path,
        engine::ipc::commands::plan::now_secs(),
    )?;
    if let Some(id) = env.data {
        eprintln!("[plan_import] 已导入为新方案 id={id}");
    }
    Ok(env)
}

// ===================== task-073：系统级定时扫描（任务计划） =====================

/// `auto_scan_enable`：注册「每天固定时刻静默扫描」的 Windows 计划任务。
///
/// # 为什么要静默模式
///
/// 任务指向的是**主程序本身**加 `--auto-scan`。没有这个开关的话，计划任务
/// 每天拉起的就是一个完整 GUI 窗口——那不叫后台扫描，叫每天骚扰一次。
/// `lib.rs` 里 `--auto-scan` 分支会跳过建窗口/托盘/轮询，扫完直接退出。
///
/// # 为什么用 `current_exe()`
///
/// 必须是绝对路径：计划任务里的相对路径会被解析到 `System32` 下，任务永远起不来。
/// `current_exe()` 在 dev（`target/debug`）与安装态（`Program Files`）都是绝对路径。
///
/// # 时间参数
///
/// 只接受 `HH:MM`（`engine::ipc::commands::auto_scan::validate_time` 会拦掉
/// 任何额外字符，防止 `/st 09:00 /ru SYSTEM` 这类参数注入）。
#[tauri::command]
pub async fn auto_scan_enable(
    time: Option<String>,
) -> Result<Envelope<engine::ipc::commands::auto_scan::AutoScanTaskStatus>, String> {
    let exe = std::env::current_exe().map_err(|e| format!("取当前可执行文件路径失败: {e}"))?;
    let t = time.unwrap_or_else(|| engine::ipc::commands::auto_scan::DEFAULT_TIME.to_string());

    match engine::ipc::commands::auto_scan::handle_enable(&exe, &t) {
        Ok(st) => {
            eprintln!("[auto_scan_enable] 已注册任务「{}」每天 {t}", st.task_name);
            Ok(Envelope::ok(st))
        }
        Err(e) => {
            // 失败原因必须让用户看到（可能是组策略禁用任务计划 / 安全软件拦截）。
            // 这里走 Err 而不是信封：Envelope 的 message 是 &'static str，
            // 塞不进 schtasks 的原文。
            eprintln!("[auto_scan_enable] 失败: {e}");
            Err(e)
        }
    }
}

/// `auto_scan_disable`：删除定时扫描任务（任务本来不存在也算成功）。
#[tauri::command]
pub async fn auto_scan_disable(
) -> Result<Envelope<engine::ipc::commands::auto_scan::AutoScanTaskStatus>, String> {
    match engine::ipc::commands::auto_scan::handle_disable() {
        Ok(st) => {
            eprintln!("[auto_scan_disable] registered={}", st.registered);
            Ok(Envelope::ok(st))
        }
        Err(e) => {
            eprintln!("[auto_scan_disable] 失败: {e}");
            Err(e)
        }
    }
}

/// `auto_scan_status`：查询任务是否已注册（只读）。
///
/// **失败走 Err 而不是「返回未注册」**：schtasks 调不起来（被安全策略拦、
/// 系统目录异常）和「任务确实不存在」是两件事。谎报成「未注册」会让用户
/// 以为开关是关的，实际可能是开着但查不到。
#[tauri::command]
pub async fn auto_scan_status(
) -> Result<Envelope<engine::ipc::commands::auto_scan::AutoScanTaskStatus>, String> {
    match engine::ipc::commands::auto_scan::handle_status() {
        Ok(st) => Ok(Envelope::ok(st)),
        Err(e) => {
            eprintln!("[auto_scan_status] 失败: {e}");
            Err(e)
        }
    }
}

// ===================== task-084 C2：草稿暂存 =====================
//
// 三条命令对应草稿的三条核心语义：
//   - `draft_save`：勾选变更时**即时**覆盖写整张快照（重开 app 恢复的依据）；
//   - `draft_load`：重开 app 时读回上次勾选（前端据此恢复勾选态）；
//   - `draft_clear`：清理完成 / 用户手动取消勾选后清空。
//
// 出错一律走 `Err(String)`（信封的 code 会是 5001），草稿是用户低价值状态，
// 读写失败不该让前端崩溃——前端会 fail-closed 丢一次勾选。

/// `draft_save`：覆盖保存当前勾选快照。`item_paths` = 本轮选中的所有路径。
#[tauri::command(rename_all = "camelCase")]
pub async fn draft_save(
    item_paths: Vec<String>,
    scan_id: Option<i64>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<()>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    engine::ipc::commands::draft::replace_selections(&conn, scan_id, &item_paths)
        .map_err(|e| e.to_string())?;
    Ok(Envelope::ok(()))
}

/// `draft_load`：读回全部草稿勾选（按勾选时间升序）。
#[tauri::command]
pub async fn draft_load(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<Vec<engine::ipc::commands::draft::DraftSelection>>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    let list = engine::ipc::commands::draft::load_selections(&conn).map_err(|e| e.to_string())?;
    Ok(Envelope::ok(list))
}

/// `draft_clear`：清空草稿（清理完成 / 手动取消后调用）。
#[tauri::command]
pub async fn draft_clear(paths: tauri::State<'_, AppPaths>) -> Result<Envelope<()>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    engine::ipc::commands::draft::clear_selections(&conn).map_err(|e| e.to_string())?;
    Ok(Envelope::ok(()))
}

// ===================== task-086 5.7：右键菜单 + 单目录扫描 =====================
//
// 注册表写入在 engine（`context_menu`），本层只做三件事：
//   1. 把「当前 exe 路径」交给 engine；
//   2. 启动参数 `--scan-path` 暂存到 State，等前端挂载后取走（见 lib.rs）；
//   3. 单目录扫描建 session + 入库，前端切到 Items 就能看到。

/// 启动参数里的待扫描目录（`--scan-path "%1"`）。
///
/// 用 `Mutex<Option<String>>` 而不是一次性全局：前端可能在 StrictMode 下
/// 挂载两次，`take` 语义保证只有第一次拿到——重复消费会触发两次相同的扫描。
#[derive(Default)]
pub struct PendingScanPath(pub std::sync::Mutex<Option<String>>);

/// 取走启动时携带的待扫描目录（没有则返回 null）。
#[tauri::command]
pub fn take_pending_scan_path(
    pending: tauri::State<'_, PendingScanPath>,
) -> Result<Envelope<Option<String>>, String> {
    let mut guard = pending.0.lock().map_err(|e| e.to_string())?;
    Ok(Envelope::ok(guard.take()))
}

/// 右键菜单是否已注册。
#[tauri::command]
pub fn context_menu_status() -> Result<Envelope<bool>, String> {
    Ok(Envelope::ok(engine::context_menu::is_installed()))
}

/// 开启 / 关闭右键菜单注册（写 `HKCU\Software\Classes\Directory\shell\CClean`）。
#[tauri::command]
pub fn context_menu_set_enabled(enabled: bool) -> Result<Envelope<bool>, String> {
    let result = if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        engine::context_menu::install(&exe)
    } else {
        engine::context_menu::uninstall()
    };
    match result {
        Ok(()) => Ok(Envelope::ok(engine::context_menu::is_installed())),
        Err(e) => {
            eprintln!("[context_menu] 设置失败: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// `context_scan_path`：扫描右键菜单指定的目录，写入一个新扫描会话。
///
/// 风险等级固定 L2（见 `engine::context_menu`），用户仍需在 Items 页确认后清理。
#[tauri::command]
pub async fn context_scan_path(
    path: String,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<engine::context_menu::ContextScanResp>, String> {
    let items = match engine::context_menu::collect_items(&path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[context_scan_path] {e}");
            return Ok(Envelope::err(INTERNAL));
        }
    };

    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO scan_session (started_at, status, scope) VALUES (unixepoch(), 'completed', 'context_menu')",
        [],
    )
    .map_err(|e| e.to_string())?;
    let session_id = conn.last_insert_rowid();

    let emitter = engine::ipc::progress::NoopEmitter;
    let runner =
        engine::scan::ScanRunner::new(session_id, &conn, &emitter).with_percent_span(0, 100);
    match runner.insert_batch(&items) {
        Ok(s) => Ok(Envelope::ok(engine::context_menu::ContextScanResp {
            session_id,
            items: s.items_inserted,
            bytes: s.total_bytes,
        })),
        Err(e) => {
            eprintln!("[context_scan_path] 入库失败: {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

// ===================== task-086 5.8：通知历史 =====================

/// 列出最近通知（默认 50 条，最多 200 条）。
#[tauri::command]
pub async fn notification_history_list(
    limit: Option<u32>,
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<Vec<engine::notification_history::NotificationEntry>>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    match engine::notification_history::list(&conn, limit.unwrap_or(50)) {
        Ok(v) => Ok(Envelope::ok(v)),
        Err(e) => {
            eprintln!("[notification_history_list] {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// 未读条数（Settings 入口徽标）。
#[tauri::command]
pub async fn notification_history_unread_count(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<i64>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    match engine::notification_history::unread_count(&conn) {
        Ok(n) => Ok(Envelope::ok(n)),
        Err(e) => {
            eprintln!("[notification_history_unread_count] {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// 全部标记为已读。
#[tauri::command]
pub async fn notification_history_mark_read(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<usize>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    match engine::notification_history::mark_all_read(&conn) {
        Ok(n) => Ok(Envelope::ok(n)),
        Err(e) => {
            eprintln!("[notification_history_mark_read] {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

/// 清空历史。
#[tauri::command]
pub async fn notification_history_clear(
    paths: tauri::State<'_, AppPaths>,
) -> Result<Envelope<usize>, String> {
    let conn = engine::db::conn::open(&paths.data_root).map_err(|e| e.to_string())?;
    match engine::notification_history::clear(&conn) {
        Ok(n) => Ok(Envelope::ok(n)),
        Err(e) => {
            eprintln!("[notification_history_clear] {e}");
            Ok(Envelope::err(INTERNAL))
        }
    }
}

#[cfg(test)]
mod dry_run_gate_tests {
    use super::*;
    use engine::execute::executor::DryRunManifestItem;

    fn item(id: i64, path: &str, size: u64, risk: &str) -> DryRunManifestItem {
        DryRunManifestItem {
            item_id: id,
            path: path.to_string(),
            size_bytes: size,
            risk_level: risk.to_string(),
            module_code: "temp".to_string(),
            category: "user_temp".to_string(),
        }
    }

    fn seed() -> (DryRunGate, Vec<i64>, Vec<DryRunManifestItem>) {
        let gate = DryRunGate::default();
        let ids = vec![2, 1, 2];
        let snapshot = vec![
            item(1, r"C:\Temp\a.tmp", 10, "L1"),
            item(2, r"C:\Temp\b.tmp", 20, "L2"),
        ];
        (gate, ids, snapshot)
    }

    #[test]
    fn ticket_rejects_selection_change_snapshot_change_and_expiry() {
        let (mut gate, ids, snapshot) = seed();
        let token = issue_dry_run_ticket(&mut gate, &ids, snapshot.clone(), 1_000);

        // item_ids 的顺序/重复不影响集合语义。
        assert_eq!(
            check_dry_run_ticket(&gate, &token, &[2, 1], &snapshot, 1_001),
            Ok(())
        );
        // 选择变化 → 必须重新预演。
        assert_eq!(
            check_dry_run_ticket(&gate, &token, &[1], &snapshot, 1_001),
            Err(DryRunTicketError::Mismatch)
        );
        assert_eq!(
            check_dry_run_ticket(&gate, &token, &[1, 2, 3], &snapshot, 1_001),
            Err(DryRunTicketError::Mismatch)
        );
        // 预演后 DB 清单被改（路径/风险）→ 也必须重新预演。
        let mut changed_path = snapshot.clone();
        changed_path[0].path = r"C:\Windows\System32\evil.dll".into();
        assert_eq!(
            check_dry_run_ticket(&gate, &token, &ids, &changed_path, 1_001),
            Err(DryRunTicketError::Mismatch)
        );
        let mut changed_risk = snapshot.clone();
        changed_risk[1].risk_level = "L1".into();
        assert_eq!(
            check_dry_run_ticket(&gate, &token, &ids, &changed_risk, 1_001),
            Err(DryRunTicketError::Mismatch)
        );
        // 过期（边界 now == expires_at 即失效）→ 必须重新预演。
        assert_eq!(
            check_dry_run_ticket(&gate, &token, &ids, &snapshot, 1_000 + DRY_RUN_TTL_SECS),
            Err(DryRunTicketError::Expired)
        );
    }

    #[test]
    fn ticket_is_single_use_for_concurrent_or_repeated_execute() {
        let (mut gate, ids, snapshot) = seed();
        let token = issue_dry_run_ticket(&mut gate, &ids, snapshot.clone(), 1_000);
        let ticket =
            claim_dry_run_ticket(&mut gate, &token, &ids, &snapshot, 1_001).expect("first claim");

        // 第二次（并发/重复点击）拿不到凭证。
        assert_eq!(
            claim_dry_run_ticket(&mut gate, &token, &ids, &snapshot, 1_001),
            Err(DryRunTicketError::Missing)
        );

        // 2007 归还后，带 skipRestorePoint 的重试可再次领取。
        restore_dry_run_ticket(&mut gate, &token, ticket);
        assert!(claim_dry_run_ticket(&mut gate, &token, &ids, &snapshot, 1_002).is_ok());
    }

    #[test]
    fn missing_or_unknown_token_is_rejected() {
        let (mut gate, ids, snapshot) = seed();
        assert_eq!(
            check_dry_run_ticket(&gate, "nope", &ids, &snapshot, 1_000),
            Err(DryRunTicketError::Missing)
        );
        assert_eq!(
            claim_dry_run_ticket(&mut gate, "nope", &ids, &snapshot, 1_000),
            Err(DryRunTicketError::Missing)
        );
        // 失败的领取不会消费已有凭证。
        let token = issue_dry_run_ticket(&mut gate, &ids, snapshot.clone(), 1_000);
        assert!(claim_dry_run_ticket(&mut gate, &token, &ids, &snapshot, 1_001).is_ok());
    }

    #[test]
    fn issuing_prunes_expired_and_caps_ticket_store() {
        let mut gate = DryRunGate::default();
        let snapshot = vec![item(1, r"C:\Temp\a.tmp", 10, "L1")];
        let old = issue_dry_run_ticket(&mut gate, &[1], snapshot.clone(), 0);
        let _ = issue_dry_run_ticket(&mut gate, &[1], snapshot.clone(), DRY_RUN_TTL_SECS + 1);
        assert!(
            !gate.tickets.contains_key(&old),
            "过期凭证应在签发新凭证时清理"
        );
        for _ in 0..(DRY_RUN_MAX_TICKETS + 5) {
            let _ = issue_dry_run_ticket(&mut gate, &[1], snapshot.clone(), DRY_RUN_TTL_SECS + 2);
        }
        assert!(gate.tickets.len() <= DRY_RUN_MAX_TICKETS);
    }

    #[test]
    fn dry_run_response_with_token_keeps_existing_shape() {
        let resp = DryRunResp {
            total_items: 1,
            total_bytes: 10,
            breakdown: vec![],
            blocked_by_l3: vec![],
        };
        let value = dry_run_response_json(&resp, Some("token-1"));
        assert_eq!(value["totalItems"], 1);
        assert_eq!(value["totalBytes"], 10);
        assert!(value["breakdown"].is_array());
        assert!(value["blockedByL3"].is_array());
        assert_eq!(value["dryRunToken"], "token-1");

        let without_token = dry_run_response_json(&resp, None);
        assert!(without_token.get("dryRunToken").is_none());
    }
}

/// issue #58：清理 / 注册表路径统一还原点判定。
#[cfg(test)]
mod restore_point_policy_tests {
    use super::*;
    use engine::restore::RestorePointDecision;
    use engine::rusqlite::Connection;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        engine::db::migrate::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO scan_session (id, started_at, status, scope) VALUES (1, 0, 'finished', 'full')",
            [],
        )
        .unwrap();
        conn
    }

    fn insert_item(conn: &Connection, risk: &str) -> i64 {
        conn.execute(
            "INSERT INTO cleanup_item
             (session_id, module_code, category, path, size_bytes, risk_level, description)
             VALUES (1, 'A', 'test_cat', ?1, 1024, ?2, 'test')",
            engine::rusqlite::params![format!(r"C:\Temp\{risk}.tmp"), risk],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn cleanup_path_triggers_for_l2_and_respects_preference() {
        let conn = conn();
        let l2 = insert_item(&conn, "L2");
        assert_eq!(
            cleanup_restore_point_decision(&conn, &[l2]).unwrap(),
            RestorePointDecision::Create,
            "默认开启 + L2 必须建还原点"
        );

        engine::prefs::set_auto_create_restore_point(&conn, false).unwrap();
        assert_eq!(
            cleanup_restore_point_decision(&conn, &[l2]).unwrap(),
            RestorePointDecision::SkipByPreference,
            "开关关闭后即使 L2 也不建还原点"
        );
    }

    #[test]
    fn cleanup_path_does_not_trigger_for_l1() {
        let conn = conn();
        let l1 = insert_item(&conn, "L1");
        assert_eq!(
            cleanup_restore_point_decision(&conn, &[l1]).unwrap(),
            RestorePointDecision::SkipNoTrigger,
            "L1 缓存清理不弹 UAC 建还原点"
        );
    }

    #[test]
    fn cleanup_query_failure_is_fail_closed_only_when_preference_on() {
        let conn = conn();
        conn.execute("DROP TABLE cleanup_item", []).unwrap();
        assert!(
            cleanup_should_create_restore_point(&conn, &[1]),
            "查不清风险且开关开启时必须按需要处理（fail-closed）"
        );

        engine::prefs::set_auto_create_restore_point(&conn, false).unwrap();
        assert!(
            !cleanup_should_create_restore_point(&conn, &[1]),
            "开关明确关闭时不应再尝试建点"
        );
    }

    #[test]
    fn registry_delete_path_triggers_and_respects_preference() {
        let conn = conn();
        assert_eq!(
            registry_restore_point_decision(&conn),
            RestorePointDecision::Create,
            "默认开启时删除注册表 Run 值必须触发还原点"
        );
        engine::prefs::set_auto_create_restore_point(&conn, false).unwrap();
        assert_eq!(
            registry_restore_point_decision(&conn),
            RestorePointDecision::SkipByPreference,
            "开关关闭时注册表删除不建还原点"
        );
    }
}

#[cfg(test)]
mod scan_session_status_tests {
    use super::*;

    #[test]
    fn cancelled_summary_is_persisted_as_cancelled() {
        let summary = engine::scan::OrchestratorSummary {
            cancelled: true,
            ..Default::default()
        };
        assert_eq!(scan_session_status(&Ok(summary)), "cancelled");
    }

    #[test]
    fn completed_and_failed_summaries_keep_terminal_semantics() {
        assert_eq!(
            scan_session_status(&Ok(engine::scan::OrchestratorSummary::default())),
            "finished"
        );
        assert_eq!(
            scan_session_status(&Err(engine::scan::OrchestratorError::AllScriptsFailed(5))),
            "failed"
        );
    }
}

/// issue #56：HKLM Run 删除的按需提权边界与审计辅助函数。
#[cfg(test)]
mod registry_elevation_tests {
    use super::*;
    use engine::scan::registry_health::{RunTargetReady, ELEVATED_VIEW_64};
    use engine::scan::winreg::RegRoot;

    type AuditRow = (String, String, Option<String>, String, Option<String>);

    fn hklm_ready() -> RunTargetReady {
        RunTargetReady {
            root: RegRoot::LocalMachine,
            subkey: engine::scan::registry_health::RUN_SUBKEY_HKLM_64.to_string(),
            value_name: "MyApp".to_string(),
            value_data: r"C:\App\app.exe".to_string(),
            reg_path: r"HKLM\Software\Microsoft\Windows\CurrentVersion\Run".to_string(),
            needs_elevation: true,
            elevation_view: Some(ELEVATED_VIEW_64),
            backup_content: String::new(),
        }
    }

    #[test]
    fn hklm_delete_without_elevation_exe_fails_closed() {
        let ready = hklm_ready();
        match perform_run_delete(&ready, None) {
            RegistryDeleteOutcome::ElevationFailed(msg) => {
                assert!(msg.contains("提权程序未找到"), "实际: {msg}");
            }
            _ => panic!("缺提权 exe 时必须报 ElevationFailed，不能假装成功"),
        }
    }

    #[test]
    fn hklm_delete_with_missing_view_fails_before_launching_uac() {
        let mut ready = hklm_ready();
        ready.elevation_view = None;
        match perform_run_delete(&ready, Some(Path::new("Z:/nope/cclean-elevation.exe"))) {
            RegistryDeleteOutcome::ElevationFailed(msg) => {
                assert!(msg.contains("视图缺失"), "实际: {msg}");
            }
            _ => panic!("缺视图必须在拉起 UAC 前失败"),
        }
    }

    #[test]
    fn registry_audit_writes_backup_delete_and_elevation_events() {
        let conn = engine::rusqlite::Connection::open_in_memory().unwrap();
        engine::db::migrate::migrate(&conn).unwrap();

        let detail = with_reason(
            &serde_json::json!({ "valueName": "MyApp" }),
            "elevation",
            "用户取消了 UAC 提权请求",
        );
        registry_audit(
            &conn,
            1_700_000_000,
            "elevated",
            "registry_elevation",
            r"HKLM\Software\Microsoft\Windows\CurrentVersion\Run\MyApp",
            &detail,
            "fail",
            None,
        );
        registry_audit(
            &conn,
            1_700_000_001,
            "user",
            "registry_backup",
            r"HKLM\Software\Microsoft\Windows\CurrentVersion\Run\MyApp",
            &serde_json::json!({ "backupPath": r"C:\data\registry_backups\x.reg" }),
            "success",
            None,
        );
        registry_audit(
            &conn,
            1_700_000_002,
            "user",
            "registry_delete",
            r"HKLM\Software\Microsoft\Windows\CurrentVersion\Run\MyApp",
            &serde_json::json!({ "reason": "命中 L3 保护" }),
            "denied",
            Some("L3 保护"),
        );

        let mut stmt = conn
            .prepare(
                "SELECT actor, action, detail, result, denial_reason
                 FROM audit_log ORDER BY id",
            )
            .unwrap();
        let rows: Vec<AuditRow> = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].0, "elevated");
        assert_eq!(rows[0].1, "registry_elevation");
        assert_eq!(rows[0].3, "fail");
        let parsed: serde_json::Value =
            serde_json::from_str(rows[0].2.as_deref().unwrap()).unwrap();
        assert_eq!(parsed["stage"], "elevation");
        assert_eq!(parsed["reason"], "用户取消了 UAC 提权请求");

        assert_eq!(rows[1].1, "registry_backup");
        assert_eq!(rows[1].3, "success");

        assert_eq!(rows[2].1, "registry_delete");
        assert_eq!(rows[2].3, "denied");
        assert_eq!(rows[2].4.as_deref(), Some("L3 保护"));
    }
}

/// issue #59：预检 / 跳过 / 关闭决策与 DryRun 凭证重绑定的确定性单测。
#[cfg(test)]
mod preflight_tests {
    use super::*;
    use engine::execute::executor::DryRunManifestItem;
    use engine::execute::locking::{LockingProcess, RefusedProcess};

    fn lp(pid: u32, app_name: &str) -> LockingProcess {
        LockingProcess {
            pid,
            app_name: app_name.to_string(),
            service_name: None,
        }
    }

    fn pentry(item_id: i64, path: &str, stored_processes: Vec<LockingProcess>) -> PreflightEntry {
        PreflightEntry {
            item_id,
            path: path.to_string(),
            size_bytes: 10,
            stored_processes,
        }
    }

    fn manifest(id: i64, path: &str) -> DryRunManifestItem {
        DryRunManifestItem {
            item_id: id,
            path: path.to_string(),
            size_bytes: 10,
            risk_level: "L1".to_string(),
            module_code: "temp".to_string(),
            category: "user_temp".to_string(),
        }
    }

    fn protect_explorer(process: &LockingProcess) -> Option<String> {
        (process.pid == 4321).then(|| "protected process".to_string())
    }

    #[test]
    fn preflight_separates_occupied_and_remaining_and_flags_all_occupied() {
        let entries = vec![
            pentry(1, r"C:\Temp\a.tmp", Vec::new()),
            pentry(2, r"C:\Temp\b.tmp", vec![lp(1234, "notepad.exe")]),
        ];
        let resp = build_cleanup_preflight(&[2, 1], &entries, |_| None, |_| None);
        assert_eq!(resp.total_items, 2);
        assert_eq!(resp.occupied_item_ids, vec![2]);
        assert_eq!(resp.remaining_item_ids, vec![1], "跳过时应只保留未占用项");
        assert!(!resp.all_occupied);
        assert_eq!(resp.occupied_items.len(), 1);
        assert_eq!(resp.occupied_items[0].item_id, 2);
        assert_eq!(resp.occupied_items[0].path, r"C:\Temp\b.tmp");
        assert_eq!(
            resp.occupied_items[0].processes,
            vec![lp(1234, "notepad.exe")]
        );

        let all = build_cleanup_preflight(&[2], &entries[1..], |_| None, |_| None);
        assert!(all.all_occupied, "全部被占用时必须明确标记并停止跳过");
        assert!(all.remaining_item_ids.is_empty());
        assert_eq!(all.occupied_item_ids, vec![2]);
    }

    #[test]
    fn preflight_live_checker_overrides_stored_and_degrades_to_stored() {
        let stored = vec![lp(100, "stored.exe")];
        let entries = vec![
            pentry(1, r"C:\Temp\a.tmp", stored.clone()),
            pentry(2, r"C:\Temp\b.tmp", stored.clone()),
            pentry(3, r"C:\Temp\c.tmp", Vec::new()),
            pentry(4, r"C:\Temp\d.tmp", Vec::new()),
        ];
        let resp = build_cleanup_preflight(
            &[1, 2, 3, 4],
            &entries,
            |entry| match entry.item_id {
                1 => Some(Vec::new()),                  // 实时探测：已不再占用
                2 => None,                              // 探测降级：回退扫描标记
                3 => Some(vec![lp(777, "chrome.exe")]), // 实时发现新占用
                _ => None,                              // 无旧标记且探测失败 -> 未占用
            },
            |_| None,
        );
        assert_eq!(resp.occupied_item_ids, vec![2, 3]);
        assert_eq!(resp.remaining_item_ids, vec![1, 4]);
        assert_eq!(resp.occupied_items[0].processes, stored);
        assert_eq!(
            resp.occupied_items[1].processes,
            vec![lp(777, "chrome.exe")]
        );
    }

    #[test]
    fn preflight_reports_refused_processes_and_close_plan_is_mixed_fail_closed() {
        let notepad = lp(1234, "notepad.exe");
        let explorer = lp(4321, "explorer.exe");
        let entries = vec![pentry(
            1,
            r"C:\Temp\locked.tmp",
            vec![notepad.clone(), explorer.clone()],
        )];
        let resp = build_cleanup_preflight(&[1], &entries, |_| None, protect_explorer);
        assert_eq!(resp.occupied_items.len(), 1);
        assert_eq!(resp.occupied_items[0].refused.len(), 1);
        assert_eq!(resp.occupied_items[0].refused[0].pid, 4321);
        assert_eq!(
            resp.refused_processes,
            vec![RefusedProcess {
                pid: 4321,
                app_name: "explorer.exe".to_string(),
                reason: "protected process".to_string(),
            }]
        );

        let checks = vec![(
            r"C:\Temp\locked.tmp".to_string(),
            Ok(vec![notepad, explorer]),
        )];
        let plan = plan_close_locking_processes(&checks, protect_explorer);
        assert!(
            plan.paths_to_shutdown.is_empty(),
            "同批存在受保护进程时必须整批不关（mixed fail-closed）"
        );
        assert_eq!(plan.refused.len(), 1);
        assert_eq!(plan.refused[0].reason, "protected process");
        assert!(plan.failed_paths.is_empty());
    }

    #[test]
    fn close_plan_requires_every_path_checked_and_closable() {
        let p1 = r"C:\Temp\a.tmp".to_string();
        let p2 = r"C:\Temp\b.tmp".to_string();

        let ok = plan_close_locking_processes(
            &[
                (p1.clone(), Ok(vec![lp(1, "notepad.exe")])),
                (p2.clone(), Ok(Vec::new())),
            ],
            |_| None,
        );
        assert_eq!(ok.paths_to_shutdown, vec![p1.clone()]);
        assert!(ok.refused.is_empty() && ok.failed_paths.is_empty());

        let failed = plan_close_locking_processes(
            &[
                (p1.clone(), Ok(vec![lp(1, "notepad.exe")])),
                (p2.clone(), Err("rm query failed".to_string())),
            ],
            |_| None,
        );
        assert!(
            failed.paths_to_shutdown.is_empty(),
            "任一路径查询失败都不得关闭其他路径"
        );
        assert_eq!(failed.failed_paths, vec![p2]);

        let all_refused = plan_close_locking_processes(&[(p1, Ok(vec![lp(0, "System")]))], |p| {
            (p.pid == 0).then(|| "system process".to_string())
        });
        assert!(all_refused.paths_to_shutdown.is_empty());
        assert_eq!(all_refused.refused.len(), 1);
        assert_eq!(all_refused.refused[0].reason, "system process");
    }

    #[test]
    fn skip_or_close_requires_fresh_dry_run_token_rebinding() {
        let entries = vec![
            pentry(1, r"C:\Temp\a.tmp", Vec::new()),
            pentry(2, r"C:\Temp\b.tmp", vec![lp(1234, "notepad.exe")]),
        ];
        let resp = build_cleanup_preflight(&[1, 2], &entries, |_| None, |_| None);
        assert_eq!(resp.remaining_item_ids, vec![1]);

        let mut gate = DryRunGate::default();
        let full_snapshot = vec![manifest(1, r"C:\Temp\a.tmp"), manifest(2, r"C:\Temp\b.tmp")];
        let old_token = issue_dry_run_ticket(&mut gate, &[1, 2], full_snapshot.clone(), 1_000);

        // 跳过被占用项后集合从 {1,2} 变成 {1}：旧凭证必须被门禁拒绝。
        assert_eq!(
            check_dry_run_ticket(
                &gate,
                &old_token,
                &resp.remaining_item_ids,
                &full_snapshot,
                1_001
            ),
            Err(DryRunTicketError::Mismatch),
            "跳过占用项后不得复用旧集合的 dryRunToken"
        );

        // 前端必须对剩余集合重新调用 cleanup_dry_run → 签发新 token。
        let remaining_snapshot = vec![manifest(1, r"C:\Temp\a.tmp")];
        let new_token = issue_dry_run_ticket(
            &mut gate,
            &resp.remaining_item_ids,
            remaining_snapshot.clone(),
            1_001,
        );
        assert_ne!(new_token, old_token);
        assert!(
            claim_dry_run_ticket(
                &mut gate,
                &new_token,
                &resp.remaining_item_ids,
                &remaining_snapshot,
                1_002
            )
            .is_ok(),
            "重绑定后的新凭证应可执行剩余集合"
        );
        assert_eq!(
            check_dry_run_ticket(
                &gate,
                &old_token,
                &resp.remaining_item_ids,
                &remaining_snapshot,
                1_002
            ),
            Err(DryRunTicketError::Mismatch),
            "旧凭证即使在新凭证签发后也不得用于新集合"
        );

        // 关闭占用进程后集合未变，但也重新走 DryRun 绑定新凭证（一次性、不可复用）。
        let closed_token = issue_dry_run_ticket(&mut gate, &[2, 1], full_snapshot.clone(), 1_003);
        assert!(
            claim_dry_run_ticket(&mut gate, &closed_token, &[1, 2], &full_snapshot, 1_004).is_ok()
        );
    }

    #[test]
    fn preflight_and_close_responses_serialize_camel_case_contract() {
        let entries = vec![
            pentry(1, r"C:\Temp\a.tmp", vec![lp(1234, "notepad.exe")]),
            pentry(2, r"C:\Temp\b.tmp", Vec::new()),
        ];
        let resp = build_cleanup_preflight(&[1, 2], &entries, |_| None, |_| None);
        let value = serde_json::to_value(&resp).expect("预检响应应可序列化");
        assert_eq!(value["totalItems"], 2);
        assert_eq!(value["occupiedItems"][0]["itemId"], 1);
        assert_eq!(
            value["occupiedItems"][0]["processes"][0]["appName"],
            "notepad.exe"
        );
        assert_eq!(value["occupiedItemIds"][0], 1);
        assert_eq!(value["remainingItemIds"][0], 2);
        assert_eq!(value["allOccupied"], false);
        assert!(value["refusedProcesses"].is_array());

        let close = engine::execute::locking::CloseLockingResp {
            closed: vec![lp(1234, "notepad.exe")],
            refused: Vec::new(),
            failed_paths: vec![r"C:\Temp\b.tmp".to_string()],
        };
        let value = serde_json::to_value(&close).expect("关闭响应应可序列化");
        assert_eq!(value["closed"][0]["appName"], "notepad.exe");
        assert!(value["refused"].is_array());
        assert_eq!(value["failedPaths"][0], r"C:\Temp\b.tmp");
    }
}
