//! 占用进程查询与请求关闭（Windows Restart Manager）。
//!
//! - task-020：`who_is_locking`——只读查询（RmStartSession / RmRegisterResources /
//!   RmGetList / RmEndSession）。
//! - task-049：`shutdown_locking_processes`——在同一个会话上追加
//!   `RmShutdown(RmForceShutdown)`，把「只报告」升级为「可请求关闭」。
//!
//! 非 Windows 平台一律返回空结果，保证跨平台编译。
//!
//! ## 已知限制（不静默，调用方必须知道）
//!
//! 1. `RmShutdown` 返回成功 **不等于** 目标进程已退出：RM 只是「请求关闭」，
//!    被关闭方可能弹「是否保存」对话框而阻塞，也可能在返回后才释放文件句柄。
//!    因此调用方**必须重新尝试删除**，不得假设「关了就一定删得掉」。
//! 2. RM 的关闭粒度是**会话**，不是进程：`RmShutdown` 会关闭该会话里所有占用
//!    已注册资源的应用。本模块的会话只注册了**一个**文件路径，所以作用域就是
//!    「占用这个文件的进程」；但若同一文件同时被保护进程与普通进程占用，
//!    RM 无法只关其中一个。因此 task-049b 起采取 **mixed fail-closed**：
//!    只要枚举出的占用进程里有任何一个被护栏拒绝，整批都不调 `RmShutdown`
//!    （`closed` 为空），保证 `refused` 里写的「受保护未关闭」与事实一致。
//!    代价是这类混合占用场景点「重试」不会关闭任何进程（宁可不关）。
//! 3. 护栏的判定依据是 **PID → 进程映像文件名**（`QueryFullProcessImageNameW`），
//!    不是 `RmGetList` 的 `strAppName`——后者是**本地化 FileDescription**
//!    （`zh-CN` 下 `explorer.exe` → `Windows 资源管理器`），按它匹配在非英文
//!    系统上必然失效（task-049 评审 Bug #1）。取不到映像名时 **fail-closed**
//!    （拒绝，reason = `unknown process`）。
//! 4. 同一个 console / 进程组里的兄弟进程可能被**连带**关闭：task-049b 实测，
//!    两个共用 console 的 `powershell.exe` holder，只对 A 的文件调 `RmShutdown`，
//!    B 也会退出（exit code 1，且没走到脚本结尾）。本模块无法控制这个粒度，
//!    调用方若发现相邻进程被波及，原因在这里。集成用例
//!    `shutdown_only_touches_registered_path` 给每个 holder 独立 console，
//!    以便把「只关注册资源」这一性质单独测出来。
//!    **task-060 补充**：这不是「没注册进程本身」导致的——RM 的关闭粒度是
//!    console 进程组，注册 `rgapplications` 既不会开启也不会关闭这个行为
//!    （详见 [`RmSession::register`] 的注释）。confirm 文案里「同一控制台内的
//!    相关进程可能一并关闭」就是对这个事实的如实告知。
//! 5. task-057 起，本模块在 `shutdown_locking_processes(path, auto_restart)` 里
//!    按需对 `bRestartable==TRUE` 的进程调 `RmRestart`（默认 false，由设置页开关控制）。

/// 占用进程的最小可序列化视图（给前端 toast 用）。
// task-063：加 Deserialize（ExecResult 反序列化需要，前端回传清理结果给报告）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockingProcess {
    pub pid: u32,
    /// 进程可执行文件名（UTF-16 转 Rust String）。
    pub app_name: String,
    /// 如果占用方是 Windows 服务，则为短名；否则 None。
    pub service_name: Option<String>,
}

/// task-049：一次 `shutdown_locking_processes` 的结果。
///
/// task-049b（评审 Bug #2）：`RmShutdown` 是**会话级**的，只要会话里有 1 个可关
/// 进程，被护栏拒绝的保护进程也会被一并请求关闭——那样 `refused` 里写「受保护
/// 未关闭」就与事实相反。所以现在的语义是：**只要存在被拒绝的进程，整批都不关**，
/// 此时 `closed` 必为空、`refused` 就是这次枚举到的全部被拒进程。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShutdownOutcome {
    /// 已请求关闭（`RmShutdown` 返回成功）的进程。
    pub closed: Vec<LockingProcess>,
    /// 被护栏拒绝、**绝不关闭**的进程，带稳定拒绝原因。
    pub refused: Vec<RefusedProcess>,
}

/// task-049：被护栏拒绝的进程。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefusedProcess {
    pub pid: u32,
    pub app_name: String,
    /// 稳定文案，见 [`is_protected_process`]：`windows service` / `system process` /
    /// `self` / `protected process` / `unknown process`。
    pub reason: String,
}

/// task-049：`cleanup_retry_locked` 命令的响应体。
///
/// 放在 engine 侧（而不是 `app/src-tauri/src/commands.rs`）的原因：app crate 的
/// `Cargo.toml` 没有 serde 依赖，且本任务不允许改依赖清单；信封要求 `T: Serialize`，
/// 所以结构体必须落在已有 serde 的 engine 里。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryLockedResp {
    /// 请求关闭的结果（closed 已请求关闭 / refused 被护栏拒绝）。
    pub shutdown: ShutdownOutcome,
    /// 关闭后重新执行删除的汇总（与 `cleanup_execute` 同一 shape）。
    pub summary: crate::execute::executor::ExecuteSummary,
}

/// issue #59：预检中被占用的单个清理项。
///
/// `processes` 是当前枚举出的占用进程（含 pid / appName / serviceName）；
/// `refused` 是护栏判定为不可关闭的进程及稳定拒绝原因。两者都由后端算出，
/// 前端只负责展示，不自行猜测哪些进程可以关闭。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightOccupiedItem {
    pub item_id: i64,
    pub path: String,
    pub processes: Vec<LockingProcess>,
    pub refused: Vec<RefusedProcess>,
}

/// issue #59：`cleanup_preflight` 命令的响应体。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPreflightResp {
    /// 本次提交清理的规范化条目总数。
    pub total_items: usize,
    /// 被占用条目及占用进程明细（按 itemId 升序）。
    pub occupied_items: Vec<PreflightOccupiedItem>,
    /// 被占用条目 id（升序）。
    pub occupied_item_ids: Vec<i64>,
    /// 剔除被占用项后仍可继续清理的条目 id（升序）。
    pub remaining_item_ids: Vec<i64>,
    /// 是否所有条目均被占用（跳过将无任何可清理项）。
    pub all_occupied: bool,
    /// 全批次去重后的受保护/未知进程（任何一项非空都意味着不能自动关闭整批）。
    pub refused_processes: Vec<RefusedProcess>,
}

/// issue #59：`cleanup_close_locking_processes` 命令的响应体。
///
/// 只关闭占用进程，不删除任何文件；删除仍必须走 `cleanup_dry_run` →
/// `cleanup_execute` 的 DryRun 门禁链路。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseLockingResp {
    /// 已请求关闭的进程（按 pid 去重）。
    pub closed: Vec<LockingProcess>,
    /// 被护栏拒绝、绝不关闭的进程（mixed fail-closed：非空时 closed 应为空）。
    pub refused: Vec<RefusedProcess>,
    /// 查询或关闭失败的路径；非空时前端不得继续清理。
    pub failed_paths: Vec<String>,
}

// ---- 护栏拒绝原因（稳定英文文案，前端直接展示，不翻译不改写） ----

const REASON_SERVICE: &str = "windows service";
const REASON_SYSTEM: &str = "system process";
const REASON_SELF: &str = "self";
const REASON_PROTECTED: &str = "protected process";
/// task-049b：取不到进程映像名（`OpenProcess` 被拒 / 进程已退出）时的拒绝原因。
///
/// 与 `protected process` 分开是为了可排查：前者是「认不出是谁」，后者是
/// 「认出来了，但在名单里」。两者都拒绝（fail-closed），方向一致。
const REASON_UNKNOWN: &str = "unknown process";

/// 内置保护名单（小写比较；命中即拒绝关闭）。
///
/// 覆盖：桌面外壳、服务宿主、本地安全认证、会话/窗口管理、恶意软件防护，
/// 以及本应用自身（避免用户误关自己正在跑的程序）。
const PROTECTED_APP_NAMES: &[&str] = &[
    "explorer.exe",
    "svchost.exe",
    "lsass.exe",
    "csrss.exe",
    "wininit.exe",
    "services.exe",
    "winlogon.exe",
    "smss.exe",
    "dwm.exe",
    "registry",
    "msmpeng.exe",
    "cdisk-cleaner.exe",
];

/// 判断一个名字是否命中保护名单。
///
/// 两处调用：
/// 1. **主判定**（task-049b 起）：传入 `image_file_name(pid)` 的结果——真实的
///    exe 文件名，与系统语言无关，这是唯一可信的判据；
/// 2. **兜底判定**：传入 RM 的 `strAppName`。它是**应用友好名**（实测
///    `powershell.exe` → `Windows PowerShell`，`zh-CN` 下 `explorer.exe` →
///    `Windows 资源管理器`），只能覆盖「RM 直接返回 exe 名」的情形，不能作为
///    唯一防线（task-049 评审 Bug #1 的成因）。
///
/// 三条规则（任一命中即算命中）：
/// 1. 全名相等（`explorer.exe`）；
/// 2. 去掉 `.exe` 后相等（`EXPLORER.EXE` → `explorer`）；
/// 3. 去掉 `.exe` 后以名单基名结尾（`Windows Explorer` → `explorer`）。
///
/// 第 3 条会带来极少数误伤（名字恰好以保护名结尾的第三方程序），但方向是
/// 「宁可不关」——保护类判断的误伤代价远低于误杀系统进程。
fn matches_protected_name(app_name: &str) -> bool {
    let name = app_name.trim().to_lowercase();
    if name.is_empty() {
        return false;
    }
    let base = name.strip_suffix(".exe").unwrap_or(&name);
    PROTECTED_APP_NAMES.iter().any(|p| {
        let p_base = p.strip_suffix(".exe").unwrap_or(p);
        name == *p || base == p_base || base.ends_with(p_base)
    })
}

/// 单个占用进程的判定核心（纯函数，映像名由调用方注入，便于单测穷举）。
///
/// `image_name` 为 `None` 表示「取不到映像名」，此时 **fail-closed**（拒绝）。
///
/// 判定顺序（先命中先返回，避免同一进程给出模棱两可的原因）：
/// 1. `pid == self_pid` → `self`（不自杀，优先级最高）；
/// 2. `pid <= 4` → `system process`（Idle / System）；
/// 3. `service_name` 非空 → `windows service`（服务一律不碰）；
/// 4. `image_name` 命中内置名单 → `protected process`（**主判据，与语言无关**）；
/// 5. 取不到 `image_name` → `unknown process`（**fail-closed**，认不出就不关）；
/// 6. `app_name` 为空 → `system process`（保守）；
/// 7. `app_name` 命中内置名单 → `protected process`（兜底，覆盖 RM 直接返回
///    exe 名的情形）。
fn decide(
    app_name: &str,
    service_name: Option<&str>,
    pid: u32,
    self_pid: u32,
    image_name: Option<&str>,
) -> Option<&'static str> {
    if pid == self_pid {
        return Some(REASON_SELF);
    }
    if pid <= 4 {
        return Some(REASON_SYSTEM);
    }
    if let Some(svc) = service_name {
        if !svc.trim().is_empty() {
            return Some(REASON_SERVICE);
        }
    }
    match image_name {
        Some(img) => {
            if matches_protected_name(img) {
                return Some(REASON_PROTECTED);
            }
        }
        // 取不到映像名：认不出是谁，宁可不关。
        None => return Some(REASON_UNKNOWN),
    }
    let name = app_name.trim();
    if name.is_empty() {
        return Some(REASON_SYSTEM);
    }
    if matches_protected_name(name) {
        return Some(REASON_PROTECTED);
    }
    None
}

/// 判断一个占用进程是否**禁止关闭**（对外入口，映像名由 PID 实时查询）。
///
/// 返回 `Some(reason)` 表示拒绝（reason 为稳定文案之一），`None` 表示可关。
pub(crate) fn is_protected_process(
    app_name: &str,
    service_name: Option<&str>,
    pid: u32,
    self_pid: u32,
) -> Option<&'static str> {
    let image = image_file_name(pid);
    decide(app_name, service_name, pid, self_pid, image.as_deref())
}

/// 公共只读护栏判定入口（issue #59）：给定一条占用记录，返回拒绝原因或 `None`。
///
/// 内部复用 `is_protected_process`（PID → 映像名，失败 fail-closed）；调用方无需
/// 也无法绕过护栏。仅用于扫描预检展示，不会触发任何关闭动作。
pub fn locking_process_refusal_reason(process: &LockingProcess) -> Option<&'static str> {
    is_protected_process(
        &process.app_name,
        process.service_name.as_deref(),
        process.pid,
        std::process::id(),
    )
}

/// 一批占用进程的护栏评估（issue #59）：
///
/// - 全部可关闭 → `(closable, [])`；
/// - 存在任何受保护/未知进程 → `([], refused)`（mixed fail-closed：整批不关）。
///
/// 这是只读分类入口，不执行 `RmShutdown`；真正关闭仍必须走
/// [`shutdown_locking_processes`]，那里会再次执行同一护栏。
pub fn evaluate_locking_processes(
    lockers: &[LockingProcess],
) -> (Vec<LockingProcess>, Vec<RefusedProcess>) {
    let self_pid = std::process::id();
    let mut closable = Vec::new();
    let mut refused = Vec::new();
    for lp in lockers {
        match is_protected_process(&lp.app_name, lp.service_name.as_deref(), lp.pid, self_pid) {
            Some(reason) => refused.push(RefusedProcess {
                pid: lp.pid,
                app_name: lp.app_name.clone(),
                reason: reason.to_string(),
            }),
            None => closable.push(lp.clone()),
        }
    }
    apply_mixed_fail_closed(closable, refused)
}

/// 批量判定的收口：落实 mixed fail-closed。
///
/// mixed fail-closed（task-049b，评审 Bug #2）：`RmShutdown` 是会话级的，
/// 会话里只要有一个可关进程，被拒绝的保护进程也会被一并请求关闭。为了不让
/// `refused` 的「受保护未关闭」变成假话，**只要有任何一个进程被拒绝，整批都不关**
/// （`closable` 清空 → 调用方不调 `RmShutdown`）。
///
/// 被清掉的可关进程不会静默消失：前端的失败明细里仍然列着它们
/// （`execute_items` 返回的 `lockingProcesses`）。
fn apply_mixed_fail_closed(
    closable: Vec<LockingProcess>,
    refused: Vec<RefusedProcess>,
) -> (Vec<LockingProcess>, Vec<RefusedProcess>) {
    if !closable.is_empty() && !refused.is_empty() {
        return (Vec::new(), refused);
    }
    (closable, refused)
}

/// 取进程映像文件名（小写，含扩展名）；取不到返回 `None`。
///
/// 用 `QueryFullProcessImageNameW` 而不是 RM 的 `strAppName`：前者返回真实的
/// 可执行文件路径，与系统语言无关；后者是本地化的 FileDescription。
///
/// 失败分支（一律返回 `None`，由 [`decide`] fail-closed 兜住）：
/// - `OpenProcess` 被拒（权限不足 / 进程已退出）→ `None`；
/// - `QueryFullProcessImageNameW` 失败（进程刚退出 / 缓冲区不足）→ `None`；
/// - 路径末段为空 → `None`。
#[cfg(windows)]
fn image_file_name(pid: u32) -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    /// 句柄 RAII：任何提前 return 都会 `CloseHandle`，不新增泄漏点。
    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: 句柄由 OpenProcess 返回，且只被这一个 OwnedHandle 持有。
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    if pid == 0 {
        return None;
    }
    // SAFETY: 只请求查询权限（PROCESS_QUERY_LIMITED_INFORMATION），不改变目标
    // 进程状态；失败返回 Err，由 `?` 转成 None（fail-closed）。
    let handle =
        OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);

    // 32768 u16 覆盖 \\?\ 长路径上限，避免 ERROR_INSUFFICIENT_BUFFER。
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    // SAFETY: buf 整块可写且容量由 len 声明；handle 由 OwnedHandle 保证有效。
    unsafe {
        QueryFullProcessImageNameW(
            handle.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;

    let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    let name = path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// 非 Windows：没有「进程映像」概念，恒返回 `None`（调用方 fail-closed）。
#[cfg(not(windows))]
fn image_file_name(_pid: u32) -> Option<String> {
    None
}

/// 查询 `path` 被哪些进程占用。
///
/// Windows：走 Restart Manager 会话，返回占用进程列表。
/// 非 Windows：返回空 Vec（跨平台编译兜底）。
pub fn who_is_locking(path: &str) -> Result<Vec<LockingProcess>, String> {
    #[cfg(windows)]
    {
        let session = RmSession::start()?;
        session.register(path)?;
        Ok(session.list()?.iter().map(to_locking_process).collect())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(Vec::new())
    }
}

/// 解析 `cleanup_item.occupied_by` 里的 JSON。空值或损坏 JSON 一律静默降级为空表。
pub fn parse_occupied_by(raw: Option<&str>) -> Vec<LockingProcess> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<LockingProcess>>(raw).unwrap_or_default()
}

/// 序列化占用进程用于落库；空列表返回 `None`（保持 `occupied_by` 为 NULL）。
pub fn serialize_occupied_by(lockers: &[LockingProcess]) -> Option<String> {
    if lockers.is_empty() {
        return None;
    }
    serde_json::to_string(lockers).ok()
}

/// issue #59：占用探测回调。
///
/// - `path` / `size_bytes`：待探测文件及大小；
/// - `prefer_rm`：调用方已知该条目可能被占用（例如扫描预检复核旧标记），希望尽量
///   用 Restart Manager 拿到完整进程列表；
/// - 返回 `Some(lockers)` 表示探测成功（空数组 = 未占用），`None` 表示当前平台
///   不支持 / 查询失败 / 预算耗尽，调用方应静默降级。
pub type LockingProbeCallback =
    std::sync::Arc<dyn Fn(&str, i64, bool) -> Option<Vec<LockingProcess>> + Send + Sync>;

/// issue #59：探测层数量/时间预算，防止全量扫描被占用查询拖慢。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockingProbeBudget {
    pub max_items: usize,
    pub max_duration: std::time::Duration,
}

impl Default for LockingProbeBudget {
    fn default() -> Self {
        Self {
            max_items: 4096,
            max_duration: std::time::Duration::from_millis(600),
        }
    }
}

/// 给任意探测回调套一层统一的「最多探测 N 项 / 最多耗时 T」预算。
///
/// 预算耗尽后继续返回 `None`（静默降级），不会让扫描失败；每个回调实例共享
/// 同一份计数，因此编排器在一次扫描里只需包一次。
pub fn budgeted_locking_probe(
    inner: LockingProbeCallback,
    budget: LockingProbeBudget,
) -> LockingProbeCallback {
    #[derive(Debug)]
    struct BudgetState {
        probed: usize,
        /// 累计消耗在探测回调内部的耗时；扫描本身耗时不计入预算，
        /// 否则多模块长扫描会在真正开始探测前就把预算耗尽。
        spent: std::time::Duration,
    }

    let state = std::sync::Arc::new(std::sync::Mutex::new(BudgetState {
        probed: 0,
        spent: std::time::Duration::ZERO,
    }));
    std::sync::Arc::new(move |path, size_bytes, prefer_rm| {
        {
            let mut guard = state.lock().ok()?;
            if guard.probed >= budget.max_items || guard.spent >= budget.max_duration {
                return None;
            }
            guard.probed += 1;
        }
        let started = std::time::Instant::now();
        let result = inner(path, size_bytes, prefer_rm);
        if let Ok(mut guard) = state.lock() {
            guard.spent = guard.spent.saturating_add(started.elapsed());
        }
        result
    })
}

/// issue #59：扫描/预检占用探测策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockingScanPolicy {
    pub budget: LockingProbeBudget,
    /// Restart Manager 查询次数上限（快速独占句柄探测不计入）。
    pub max_rm_queries: usize,
    /// 达到该大小的大项即使快速探测通过也会尝试 RM（受 `max_rm_queries` 约束）。
    pub large_item_bytes: i64,
}

impl LockingScanPolicy {
    pub fn scan_default() -> Self {
        Self {
            budget: LockingProbeBudget::default(),
            max_rm_queries: 24,
            large_item_bytes: 64 * 1024 * 1024,
        }
    }

    pub fn preflight_default() -> Self {
        Self {
            budget: LockingProbeBudget {
                max_items: 4096,
                max_duration: std::time::Duration::from_millis(800),
            },
            max_rm_queries: 32,
            large_item_bytes: 32 * 1024 * 1024,
        }
    }
}

impl Default for LockingScanPolicy {
    fn default() -> Self {
        Self::scan_default()
    }
}

#[derive(Debug)]
struct ScanProbeState {
    probed: usize,
    rm_queries: usize,
    /// 累计消耗在快速探测 / RM 查询上的耗时（不含扫描本身）。
    spent: std::time::Duration,
}

type QuickLockProbeFn = std::sync::Arc<dyn Fn(&str) -> Option<bool> + Send + Sync>;
type RmQueryFn = std::sync::Arc<dyn Fn(&str) -> Result<Vec<LockingProcess>, String> + Send + Sync>;

/// issue #59：带预算的默认占用探测器。
///
/// 先用「不共享句柄的独占打开」做快速预筛（微秒级，不触发 RM）；只有命中共享
/// 冲突的候选、或大项、或调用方要求复核时才查询 Restart Manager。查询次数与
/// 总耗时都有上限；非 Windows、查询失败、预算耗尽都静默返回 `None`。
pub struct ScanLockingProbe {
    policy: LockingScanPolicy,
    state: std::sync::Mutex<ScanProbeState>,
    quick: QuickLockProbeFn,
    rm_query: RmQueryFn,
}

impl ScanLockingProbe {
    pub fn new(policy: LockingScanPolicy) -> Self {
        Self {
            policy,
            state: std::sync::Mutex::new(ScanProbeState {
                probed: 0,
                rm_queries: 0,
                spent: std::time::Duration::ZERO,
            }),
            quick: std::sync::Arc::new(quick_exclusive_lock_probe),
            rm_query: std::sync::Arc::new(who_is_locking),
        }
    }

    /// 探测一个路径。返回 `None` 表示降级/预算耗尽，不代表「未占用」。
    pub fn probe(
        &self,
        path: &str,
        size_bytes: i64,
        prefer_rm: bool,
    ) -> Option<Vec<LockingProcess>> {
        #[cfg(not(windows))]
        {
            let _ = (path, size_bytes, prefer_rm, self);
            None
        }
        #[cfg(windows)]
        {
            self.probe_inner(path, size_bytes, prefer_rm)
        }
    }

    #[cfg(any(windows, test))]
    fn probe_inner(
        &self,
        path: &str,
        size_bytes: i64,
        prefer_rm: bool,
    ) -> Option<Vec<LockingProcess>> {
        {
            let mut st = self.state.lock().ok()?;
            if st.probed >= self.policy.budget.max_items
                || st.spent >= self.policy.budget.max_duration
            {
                return None;
            }
            st.probed += 1;
        }

        let quick_started = std::time::Instant::now();
        let quick = (self.quick)(path);
        if let Ok(mut st) = self.state.lock() {
            st.spent = st.spent.saturating_add(quick_started.elapsed());
        }
        if quick.is_none() && !prefer_rm {
            return None;
        }
        let locked_candidate = quick.unwrap_or(false);
        let need_rm = prefer_rm || locked_candidate || size_bytes >= self.policy.large_item_bytes;
        if !need_rm {
            return Some(Vec::new());
        }

        {
            let mut st = self.state.lock().ok()?;
            if st.rm_queries >= self.policy.max_rm_queries
                || st.spent >= self.policy.budget.max_duration
            {
                // 大项且快速探测显示未占用：可安全降级为空；候选 / 需复核项
                // 缺少 RM 结论时返回 None，让预检回退到扫描阶段的旧标记。
                return if prefer_rm || locked_candidate {
                    None
                } else {
                    Some(Vec::new())
                };
            }
            st.rm_queries += 1;
        }

        let rm_started = std::time::Instant::now();
        let rm_result = (self.rm_query)(path);
        if let Ok(mut st) = self.state.lock() {
            st.spent = st.spent.saturating_add(rm_started.elapsed());
        }
        match rm_result {
            Ok(lockers) => Some(lockers),
            Err(e) => {
                eprintln!("[locking-probe] Restart Manager 查询失败，静默降级 {path}: {e}");
                None
            }
        }
    }

    /// 转成编排器/runner 使用的回调。
    pub fn into_callback(self) -> LockingProbeCallback {
        let probe = std::sync::Arc::new(self);
        std::sync::Arc::new(move |path, size_bytes, prefer_rm| {
            probe.probe(path, size_bytes, prefer_rm)
        })
    }
}

/// 默认扫描占用探测回调（带预算 + Restart Manager 次数上限）。
pub fn default_scan_locking_probe() -> LockingProbeCallback {
    ScanLockingProbe::new(LockingScanPolicy::scan_default()).into_callback()
}

/// 快速独占句柄探测（Windows）：以 `dwDesiredAccess = 0`、`dwShareMode = 0` 打开。
///
/// - 打开成功 → `Some(false)`（当前没有与之冲突的句柄）；
/// - 共享冲突 / 锁冲突 → `Some(true)`（候选占用，转交 Restart Manager 取进程明细）；
/// - 文件不存在 → `Some(false)`；
/// - 其他错误（权限不足等）→ `None`（无法判断，静默降级）。
#[cfg(windows)]
fn quick_exclusive_lock_probe(path: &str) -> Option<bool> {
    use std::os::windows::fs::OpenOptionsExt;

    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_PATH_NOT_FOUND: i32 = 3;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;

    let mut opts = std::fs::OpenOptions::new();
    opts.access_mode(0).share_mode(0);
    match opts.open(path) {
        Ok(_) => Some(false),
        Err(e) => match e.raw_os_error() {
            Some(ERROR_SHARING_VIOLATION) | Some(ERROR_LOCK_VIOLATION) => Some(true),
            Some(ERROR_FILE_NOT_FOUND) | Some(ERROR_PATH_NOT_FOUND) => Some(false),
            _ => None,
        },
    }
}

#[cfg(not(windows))]
fn quick_exclusive_lock_probe(_path: &str) -> Option<bool> {
    None
}

/// 关闭进度的回调类型（task-060）：参数是「已等待的秒数」（从调 `RmShutdown` 起算）。
///
/// 用 `Arc<dyn Fn + Send + Sync>` 而不是 `&dyn Fn`，因为要把它 move 进计时线程。
/// engine 不认识 Tauri，这里只负责「每秒喊一次」，怎么展示（emit 事件 / 打日志）
/// 由调用方决定——保持 engine 与 UI 层解耦。
pub type ProgressCallback = std::sync::Arc<dyn Fn(u32) + Send + Sync>;

/// 起一个「每秒回调一次」的计时线程，返回 (停止标志, 线程句柄)。
///
/// 为什么要单独起线程：`RmShutdown` 是**同步阻塞的 FFI**，它没有超时参数、
/// 也没有可用的进度回调（`pfnProgress` 需要裸函数指针，捕获不了上下文）。
/// 阻塞期间主线程没法做任何事，所以只能另起线程计时。
///
/// 停止粒度 100ms：`RmShutdown` 常常 1–2s 就返回，如果 ticker 每次 sleep 满 1s
/// 才检查停止标志，前端会多显示 1s 的「关闭中」——虽然无害，但没必要。
#[cfg(windows)]
fn spawn_shutdown_ticker(
    cb: Option<ProgressCallback>,
) -> (
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    Option<std::thread::JoinHandle<()>>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    let stop = Arc::new(AtomicBool::new(false));
    let Some(cb) = cb else {
        return (stop, None);
    };

    let stop_flag = stop.clone();
    let handle = std::thread::spawn(move || {
        let mut secs: u32 = 0;
        loop {
            // 10 × 100ms = 1s，期间随时可被 stop 打断。
            for _ in 0..10 {
                if stop_flag.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            secs += 1;
            // 超过 30s 仍继续回调（secs > 30），前端据此提示「已超过预期，仍在等待」。
            // 不在这里主动放弃：`RmShutdown` 无法中断，线程提前退出只会让用户
            // 看不到「还在等」，误以为已经卡死。
            cb(secs);
        }
    });

    (stop, Some(handle))
}

/// 请求关闭占用 `path` 的进程（task-049），可选在关闭后自动重启被关进程（task-057 / 058）。
///
/// 流程：`RmStartSession → RmRegisterResources(只注册这一个文件) → RmGetList →
/// 护栏过滤（PID → 映像名）→ RmShutdown(RmForceShutdown) → RmRestart(bRestartable) → RmEndSession`。
///
/// - 无占用进程：不调 `RmShutdown`，返回空结果（幂等，重复点「重试」不报错）；
/// - 有占用但**任何一个**被护栏拒绝：不调 `RmShutdown`，`closed` 为空、`refused` 完整
///   （mixed fail-closed，见 [`apply_mixed_fail_closed`]）；
/// - 全部可关：调 `RmShutdown`，成功后把这些进程放进 `closed`；
/// - `auto_restart=true` 时，在 `RmShutdown` 之后对 `bRestartable==TRUE` 的 pid
///   调 `RmRestart`（总超时 10s，失败仅 warning 不阻塞删除）。**默认 false**。
/// - `restart_whitelist`（task-058）：非空时，只有「被关闭的可重启进程**全部**命中
///   白名单」才调 `RmRestart`，否则整体跳过（理由见 [`crate::prefs::whitelist_allows_restart`]）。
///
/// 会话由 [`RmSession`] 的 `Drop` 收尾，任何提前返回都不会泄漏 handle。
pub fn shutdown_locking_processes(
    path: &str,
    auto_restart: bool,
    restart_whitelist: &[String],
    on_progress: Option<ProgressCallback>,
) -> Result<ShutdownOutcome, String> {
    #[cfg(windows)]
    {
        let session = RmSession::start()?;
        session.register(path)?;
        let infos = session.list()?;
        if infos.is_empty() {
            // 幂等：没有占用方就直接收工，不碰 RmShutdown。
            return Ok(ShutdownOutcome::default());
        }

        let lockers: Vec<LockingProcess> = infos.iter().map(to_locking_process).collect();
        let self_pid = std::process::id();
        let mut closable: Vec<LockingProcess> = Vec::new();
        let mut refused: Vec<RefusedProcess> = Vec::new();
        for lp in &lockers {
            match is_protected_process(&lp.app_name, lp.service_name.as_deref(), lp.pid, self_pid) {
                Some(reason) => refused.push(RefusedProcess {
                    pid: lp.pid,
                    app_name: lp.app_name.clone(),
                    reason: reason.to_string(),
                }),
                None => closable.push(lp.clone()),
            }
        }
        let (closable, refused) = apply_mixed_fail_closed(closable, refused);

        if closable.is_empty() {
            // 全被护栏拒绝（或 mixed fail-closed）：连 RmShutdown 都不调（绝不关闭）。
            return Ok(ShutdownOutcome {
                closed: Vec::new(),
                refused,
            });
        }

        // task-057 / 058：在 RmShutdown **之前**先把「要重启谁」算好。
        //
        // 两个原因：
        // 1. 白名单要用**映像名**匹配，而 RM 的 strAppName 是本地化 FileDescription
        //    （中文系统下 `notepad.exe` 显示为「记事本」）→ 必须走 `image_file_name`；
        // 2. `image_file_name` 内部 `OpenProcess` 在进程被杀掉后必然失败，此时再查
        //    只能得到空串 → 白名单会永远不命中，自动重启静默失效。
        //
        // `restartable` 依赖 `infos`（shutdown 前快照）与 `closable`，两者此刻都可用。
        let restart_plan: Option<(Vec<u32>, Vec<String>)> = if auto_restart {
            let closable_pids: std::collections::HashSet<u32> =
                closable.iter().map(|lp| lp.pid).collect();
            let restartable = restartable_pids(&closable_pids, &infos);
            if restartable.is_empty() {
                eprintln!("[rm-restart] 被关闭的进程中没有可重启的，跳过 RmRestart");
                None
            } else {
                let names: Vec<String> = restartable
                    .iter()
                    .map(|pid| image_file_name(*pid).unwrap_or_default())
                    .collect();
                Some((restartable, names))
            }
        } else {
            None
        };

        // task-060：RmShutdown 是同步阻塞的 FFI（实测最坏可等 30s），期间前端
        // 只能干等。这里起一个 1s 计时线程，每秒把「已等 Xs」回调出去，让 UI
        // 能显示进度而不是像卡死。
        //
        // 注意 `RmShutdown` **没有超时参数**，也无法中断——所谓「30s」是 RM 内部
        // 对每个应用的处理上限（经验值），不是我们能设的。所以这里**不做超时中断**，
        // 只在 secs > 30 时继续回调，由前端提示「已超过预期，仍在等待」。
        let (stop_ticker, ticker) = spawn_shutdown_ticker(on_progress);
        let shutdown_result = session.shutdown();
        // 无论成功失败都先停 ticker，避免 `?` 提前返回导致线程泄漏（线程持有 cb，
        // 泄漏会让前端一直收到进度事件）。
        {
            use std::sync::atomic::Ordering;
            stop_ticker.store(true, Ordering::Relaxed);
            if let Some(h) = ticker {
                let _ = h.join();
            }
        }
        shutdown_result?;

        // task-057：可选自动重启。
        //
        // Windows Restart Manager 的 RmRestart **没有按 pid 重启的参数**——一次调用
        // 会自动重启本会话内所有「注册了可重启（bRestartable==TRUE）」的应用，是否
        // 可重启由 RM 内核侧判定，调用方无需也无法逐 pid 选择。其第二参
        // `dwRestartFlags` 是保留位，**必须为 0**（官方示例 RmRestart(h, 0, NULL)）。
        //
        // 测试轮修复：旧实现误把 `pid` 当 flags 传入并按 pid 循环调用，非零 flags
        // 会让每次 RmRestart 都失败（ERROR_INVALID_PARAMETER），自动重启从不生效。
        //
        // task-058：因为「全有或全无」，「只重启白名单内的」无法直接实现；改为
        // fail-closed——只有被关闭的可重启进程全部命中白名单才调 RmRestart。
        if let Some((restartable, restartable_names)) = restart_plan {
            if !crate::prefs::whitelist_allows_restart(restart_whitelist, &restartable_names) {
                // 只要有一个可重启进程不在白名单内，就整体不重启，否则一次
                // RmRestart 会把用户明确排除的进程也拉起来。
                eprintln!(
                    "[rm-restart] 白名单不允许：可重启进程 {:?} 未全部命中白名单 {:?}，跳过 RmRestart",
                    restartable_names, restart_whitelist
                );
            } else {
                eprintln!(
                    "[rm-restart] 将尝试自动重启 {} 个可重启进程: pids={restartable:?}",
                    restartable.len()
                );
                if let Err(e) = session.restart_all() {
                    // 失败不阻塞主流程（删除在 RmShutdown 后已立即进行）。
                    eprintln!("[rm-restart] RmRestart 失败: {e}");
                }
            }
        }

        Ok(ShutdownOutcome {
            closed: closable,
            refused,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (path, auto_restart, restart_whitelist, on_progress);
        Ok(ShutdownOutcome::default())
    }
}

/// 纯函数：根据 RM_PROCESS_INFO 的 `bRestartable` 字段判断是否可被 RmRestart 拉起。
///
/// 抽成独立函数是为了单测：windows crate 的 `BOOL` 包了 i32，TRUE=1。
#[cfg(windows)]
fn rm_restartable(info: &RM_PROCESS_INFO) -> bool {
    info.bRestartable.as_bool()
}

/// 诊断用：列出「被我们关闭（在 closable 集合内）且 RM 标记为可重启」的 pid。
///
/// 真正是否重启由 Restart Manager 内核侧决定（`bRestartable==TRUE` 才会被拉起），
/// 这里只为日志可观察 + 单测守住「bRestartable=FALSE / 不在 closable 内的不进列表」。
#[cfg(windows)]
fn restartable_pids(
    closable: &std::collections::HashSet<u32>,
    infos: &[RM_PROCESS_INFO],
) -> Vec<u32> {
    infos
        .iter()
        .filter(|i| closable.contains(&i.Process.dwProcessId) && rm_restartable(i))
        .map(|i| i.Process.dwProcessId)
        .collect()
}

#[cfg(windows)]
fn to_locking_process(p: &RM_PROCESS_INFO) -> LockingProcess {
    let app_name = u16_to_string(&p.strAppName);
    let svc_raw = u16_to_string(&p.strServiceShortName);
    let service_name = if svc_raw.is_empty() {
        None
    } else {
        Some(svc_raw)
    };
    LockingProcess {
        pid: p.Process.dwProcessId,
        app_name,
        service_name,
    }
}

#[cfg(windows)]
use windows::Win32::System::RestartManager::RM_PROCESS_INFO;

/// Restart Manager 会话的 RAII 包装。
///
/// `RmEndSession` 放在 `Drop` 里，保证「成功 / 失败 / 提前返回」三条路径都会释放
/// 会话句柄——这是 task-049 验收项 A2「会话不泄漏」的实现方式。
#[cfg(windows)]
struct RmSession {
    handle: u32,
}

#[cfg(windows)]
impl RmSession {
    fn start() -> Result<Self, String> {
        use windows::core::PWSTR;
        use windows::Win32::System::RestartManager::RmStartSession;

        let mut handle: u32 = 0;
        let mut key = [0u16; 33];
        // SAFETY: handle / key 都是本函数栈上的有效可写内存；key 长度 33 是
        // CCH_RM_SESSION_KEY + 1，符合 RmStartSession 对 szSessionKey 的要求。
        unsafe { RmStartSession(&mut handle, 0, PWSTR(key.as_mut_ptr())) }
            .ok()
            .map_err(|e| format!("RmStartSession: {e}"))?;
        Ok(Self { handle })
    }

    /// 只注册**文件路径**，不注册 `rgapplications`（task-060 核实后的结论）。
    ///
    /// 任务书曾提议「`RmRegisterResources` 再注册进程本身（`&[pid]`），让
    /// `RmShutdown` 连带关闭兄弟进程」。核实后**不采纳**，理由四条：
    ///
    /// 1. **参数类型不是 pid**。`RmRegisterResources` 第二组是
    ///    `Option<&[RM_UNIQUE_PROCESS]>`（`{ dwProcessId, ProcessStartTime }`），
    ///    传裸 pid 编译不过；要正确构造还得额外调 `GetProcessTimes` 拿启动时间。
    /// 2. **注册锁文件的进程是冗余的**。`RmGetList` 已经通过「文件被谁占用」把它
    ///    枚举出来了，再按进程注册一遍不会让结果集合变大，`RmShutdown` 的行为
    ///    完全一致——零收益。
    /// 3. **连带关闭兄弟进程已经在发生**，且与本参数无关。见文件头「已知限制」第 4 条：
    ///    task-049b 实测，两个共用 console 的 `powershell.exe`，只对 A 的文件调
    ///    `RmShutdown`，B 也退出。这是 RM 按 console 进程组的内部行为，**注册参数
    ///    控制不了**（既不能开启也不能关闭）。
    /// 4. **强行注册有负面风险**。若把「同名应用」注册进去，`RmGetList` 会返回
    ///    所有同名进程（跨用户、跨无关任务），扩大关闭面；而其中只要有一个命中
    ///    护栏（受保护进程），mixed fail-closed 会让**整批都不关**，反而把原本
    ///    能关的也关不掉——功能倒退。
    ///
    /// 因此保持「只注册一个文件」，让 `RmShutdown` 的作用域严格等于「占用这个
    /// 文件的进程（及其 console 兄弟）」。若将来要收窄连带范围，只能放弃 RM、
    /// 改用逐进程 `TerminateProcess`，代价是丢掉「请求式关闭、给用户保存机会」。
    fn register(&self, path: &str) -> Result<(), String> {
        use windows::core::PCWSTR;
        use windows::Win32::System::RestartManager::RmRegisterResources;

        let path_w: Vec<u16> = path.encode_utf16().chain([0]).collect();
        let files = [PCWSTR(path_w.as_ptr())];
        // SAFETY: path_w 在调用期间存活；files 指向它的首元素；
        // 只注册一个文件资源，保证 RmShutdown 的作用域就是「占用这个文件的进程」。
        unsafe { RmRegisterResources(self.handle, Some(&files), None, None) }
            .ok()
            .map_err(|e| format!("RmRegisterResources: {e}"))
    }

    /// `RmGetList` 两段式：先 probe 拿所需条数，再按条数取真实数据。
    fn list(&self) -> Result<Vec<RM_PROCESS_INFO>, String> {
        use windows::Win32::Foundation::ERROR_MORE_DATA;
        use windows::Win32::System::RestartManager::RmGetList;

        let mut needed: u32 = 0;
        let mut count: u32 = 0;
        let mut reboot_reason: u32 = 0;
        // SAFETY: 三个 &mut 均指向本函数栈上有效变量；rgaffectedapps 传 None 是
        // RmGetList 文档规定的 probe 用法（返回 ERROR_MORE_DATA + 所需条数）。
        let probe = unsafe {
            RmGetList(
                self.handle,
                &mut needed,
                &mut count,
                None,
                &mut reboot_reason,
            )
        };
        // 注意：这里必须比 WIN32_ERROR 的原始码（probe.0），不能用
        // `Error::code()`——那是 HRESULT，ERROR_MORE_DATA 会变成 0x800700EA
        // （task-049 修：旧实现按 234 比较，导致「真有进程占用」时直接报错，
        // who_is_locking 在 task-020/021 里实际上从未返回过占用进程）。
        if probe.0 != 0 && probe.0 != ERROR_MORE_DATA.0 {
            return Err(format!(
                "RmGetList (probe, code={}): {}",
                probe.0,
                std::io::Error::from_raw_os_error(probe.0 as i32)
            ));
        }

        if needed == 0 {
            return Ok(Vec::new());
        }

        // 直接用 RM_PROCESS_INFO 数组接收，保证内存对齐（不用 Vec<u8> 手工算偏移）。
        let mut buf: Vec<RM_PROCESS_INFO> = vec![RM_PROCESS_INFO::default(); needed as usize];
        count = needed;
        // SAFETY: buf 至少有 needed 个元素，容量足够；needed 是入参上限，
        // count 由系统写回实际条数（≤ needed）。
        unsafe {
            RmGetList(
                self.handle,
                &mut needed,
                &mut count,
                Some(buf.as_mut_ptr()),
                &mut reboot_reason,
            )
        }
        .ok()
        .map_err(|e| format!("RmGetList (fetch): {e}"))?;

        buf.truncate(count.min(buf.len() as u32) as usize);
        Ok(buf)
    }

    /// 请求关闭会话内所有占用进程（`RmForceShutdown`）。
    fn shutdown(&self) -> Result<(), String> {
        use windows::Win32::System::RestartManager::{RmForceShutdown, RmShutdown};

        // SAFETY: handle 来自 RmStartSession 且由 Drop 保证只 End 一次；
        // 回调传 None（不关心关闭进度）；RmForceShutdown 让被关方走强制关闭流程。
        unsafe { RmShutdown(self.handle, RmForceShutdown.0 as u32, None) }
            .ok()
            .map_err(|e| format!("RmShutdown: {e}"))
    }

    /// task-057：重启本会话内所有可重启应用（一次 `RmRestart(flags=0)`）。
    ///
    /// RmRestart 是同步阻塞调用（要逐个拉起 GUI 进程），用后台线程 + 10s 收包超时
    /// 包住：超时只放弃等待、不阻塞已完成的删除主流程，工作线程稍后自行结束。
    /// 失败仅记 warning，不影响用户已完成的清理。
    fn restart_all(&self) -> Result<(), String> {
        use windows::Win32::System::RestartManager::RmRestart;

        let handle = self.handle;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: handle 来自 RmStartSession；flags 按官方文档必须为 0（保留位）；
            // 状态回调传 None（不关心重启进度）。
            let r = unsafe { RmRestart(handle, 0, None) };
            let _ = tx.send(r);
        });
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(winerr) => winerr.ok().map_err(|e| format!("RmRestart: {e}")),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                eprintln!("[rm-restart] RmRestart 超过 10s，放弃等待（不阻塞删除）");
                Ok(())
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err("RmRestart 工作线程异常结束".to_string())
            }
        }
    }
}

#[cfg(windows)]
impl Drop for RmSession {
    fn drop(&mut self) {
        use windows::Win32::System::RestartManager::RmEndSession;

        // SAFETY: handle 只在 RmSession 里保存，Drop 只会执行一次；
        // RmEndSession 的返回值这里无法处理（析构中），失败仅意味着会话已被系统回收。
        unsafe {
            let _ = RmEndSession(self.handle);
        }
    }
}

/// 把 [u16] UTF-16 缓冲按第一个 NUL 截断转 String。
#[cfg(windows)]
fn u16_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[cfg(test)]
mod tests {
    //! task-049 / task-049b 护栏纯函数单测。
    //!
    //! 放在模块内而不是 `engine/tests/`：`is_protected_process` / `decide` 是
    //! `pub(crate)`，跨 crate 的集成测试看不见它（见任务实现备注里的偏差说明）。
    //!
    //! task-049b 起，判定主依据是**映像文件名**，所以绝大多数用例直接调
    //! [`decide`] 并显式注入映像名——结果与跑测试的机器无关（不会因为测试机上
    //! 恰好存在某个 pid 而漂移）。只有「取不到映像名」相关的用例才走
    //! [`is_protected_process`]（真实 `OpenProcess` 路径）。

    use super::{
        apply_mixed_fail_closed, decide, is_protected_process, restartable_pids, rm_restartable,
        LockingProcess, RefusedProcess, REASON_PROTECTED, REASON_SYSTEM, REASON_UNKNOWN,
    };

    const SELF: u32 = 4242;

    /// 构造一个普通占用进程（无服务名），用于批量判定用例。
    fn lp(pid: u32, app_name: &str) -> LockingProcess {
        LockingProcess {
            pid,
            app_name: app_name.to_string(),
            service_name: None,
        }
    }

    /// 构造一条「被护栏拒绝」的记录。
    fn refused(pid: u32, app_name: &str, reason: &'static str) -> RefusedProcess {
        RefusedProcess {
            pid,
            app_name: app_name.to_string(),
            reason: reason.to_string(),
        }
    }

    #[test]
    fn allows_normal_process() {
        assert_eq!(
            decide("notepad.exe", None, 1234, SELF, Some("notepad.exe")),
            None
        );
    }

    #[test]
    fn refuses_explorer() {
        assert_eq!(
            decide("explorer.exe", None, 1234, SELF, Some("explorer.exe")),
            Some(REASON_PROTECTED)
        );
    }

    #[test]
    fn refuses_svchost() {
        assert_eq!(
            decide("svchost.exe", None, 1234, SELF, Some("svchost.exe")),
            Some(REASON_PROTECTED)
        );
    }

    #[test]
    fn refuses_protected_name_case_insensitive() {
        assert_eq!(
            decide("EXPLORER.EXE", None, 1234, SELF, Some("EXPLORER.EXE")),
            Some(REASON_PROTECTED)
        );
        assert_eq!(
            decide("MsMpEng.exe", None, 1234, SELF, Some("MsMpEng.exe")),
            Some(REASON_PROTECTED)
        );
    }

    #[test]
    fn refuses_windows_service() {
        assert_eq!(
            decide(
                "anything.exe",
                Some("wuauserv"),
                1234,
                SELF,
                Some("anything.exe")
            ),
            Some("windows service")
        );
    }

    #[test]
    fn refuses_system_pid() {
        // pid 判定先于映像名判定：即使取不到映像名，也给出 system process。
        assert_eq!(decide("System", None, 4, SELF, None), Some(REASON_SYSTEM));
        assert_eq!(decide("Idle", None, 0, SELF, None), Some(REASON_SYSTEM));
    }

    #[test]
    fn refuses_self() {
        assert_eq!(
            decide("cdisk-cleaner.exe", None, SELF, SELF, None),
            Some("self")
        );
    }

    #[test]
    fn refuses_empty_app_name() {
        assert_eq!(
            decide("   ", None, 1234, SELF, Some("notepad.exe")),
            Some(REASON_SYSTEM)
        );
    }

    #[test]
    fn refuses_rm_friendly_name_of_protected_app() {
        // 兜底规则：RM 的 strAppName 是应用友好名（实测 "Windows Explorer"），
        // 即使映像名查到了别的东西，友好名命中名单也必须拦住。
        assert_eq!(
            decide("Windows Explorer", None, 1234, SELF, Some("notepad.exe")),
            Some(REASON_PROTECTED)
        );
    }

    #[test]
    fn allows_rm_friendly_name_of_normal_app() {
        // 反例：真实 RM 输出 "Windows PowerShell"，不能被误判成受保护进程。
        assert_eq!(
            decide(
                "Windows PowerShell",
                None,
                1234,
                SELF,
                Some("powershell.exe")
            ),
            None
        );
    }

    // ---- task-049b 新增（评审 Bug #1：本地化应用名可绕过护栏） ----

    #[test]
    fn refuses_localized_explorer_description() {
        // 任务书 A5 的语义：本地化应用名 + 取不到映像名 → fail-closed。
        // pid 用 `u32::MAX - 1`（必然不存在）而不是 `1234`：`1234` 是合法 PID，
        // 一旦被某个普通进程占用，`OpenProcess` 就会成功、映像名不命中名单、
        // app_name 兜底也命中不了英文名单，断言随即漂移（测试轮实测本机 PID 1234
        // 当时未被占用，属偶然，不能作为用例前提）。
        assert_eq!(
            is_protected_process("Windows 资源管理器", None, u32::MAX - 1, SELF),
            Some(REASON_UNKNOWN),
            "本地化应用名 + 取不到映像名 必须 fail-closed"
        );

        // 真正的修复路径：pid 能取到映像名时，按映像名判定，与语言无关。
        // zh-CN 真机实测：explorer.exe → "Windows 资源管理器"，
        // dwm.exe → "桌面 窗口管理器"，旧的三条名字规则全部不命中。
        assert_eq!(
            decide("Windows 资源管理器", None, 1234, SELF, Some("explorer.exe")),
            Some(REASON_PROTECTED)
        );
        assert_eq!(
            decide("桌面 窗口管理器", None, 1234, SELF, Some("dwm.exe")),
            Some(REASON_PROTECTED)
        );
        // 反向确认：本地化名不是靠「往名单里加中文名」修好的。
        assert_eq!(
            decide("Windows 资源管理器", None, 1234, SELF, Some("notepad.exe")),
            None
        );
    }

    #[test]
    fn refuses_when_image_name_unavailable() {
        // 纯函数层：取不到映像名 → 拒绝（fail-closed），而不是放行。
        assert_eq!(
            decide("notepad.exe", None, 1234, SELF, None),
            Some(REASON_UNKNOWN)
        );
        // 真实 API 层：u32::MAX - 1 必然不是合法进程 → OpenProcess 失败 → 拒绝。
        assert_eq!(
            is_protected_process("notepad.exe", None, u32::MAX - 1, SELF),
            Some(REASON_UNKNOWN)
        );
    }

    // ---- task-049b 新增（评审 Bug #2：mixed 场景 fail-closed） ----

    #[test]
    fn mixed_batch_is_fail_closed() {
        // 混合占用：notepad 可关，但 explorer 被拒绝 → 一个都不关。
        let (closable, refused_list) = apply_mixed_fail_closed(
            vec![lp(1000, "notepad.exe")],
            vec![refused(1001, "Windows 资源管理器", REASON_PROTECTED)],
        );
        assert!(
            closable.is_empty(),
            "mixed 场景必须一个都不关: {closable:?}"
        );
        assert_eq!(refused_list.len(), 1, "refused={refused_list:?}");
        assert_eq!(refused_list[0].pid, 1001);
        assert_eq!(refused_list[0].reason, REASON_PROTECTED);
    }

    #[test]
    fn batch_without_protected_process_closes_all() {
        // 全是普通进程 → 全部可关（fail-closed 不能把正常场景也挡掉）。
        let lockers = vec![lp(1000, "notepad.exe"), lp(1001, "chrome.exe")];
        let (closable, refused_list) = apply_mixed_fail_closed(lockers, Vec::new());
        assert_eq!(closable.len(), 2, "closable={closable:?}");
        assert!(refused_list.is_empty(), "refused={refused_list:?}");
    }

    #[test]
    fn batch_all_refused_stays_refused() {
        // 全部被拒绝 → closable 本来就空，refused 原样保留（不重复包装）。
        let (closable, refused_list) = apply_mixed_fail_closed(
            Vec::new(),
            vec![
                refused(1000, "notepad.exe", REASON_UNKNOWN),
                refused(1001, "explorer.exe", REASON_PROTECTED),
            ],
        );
        assert!(closable.is_empty(), "closable={closable:?}");
        assert_eq!(refused_list.len(), 2, "refused={refused_list:?}");
    }

    // ---- task-057：RmRestart 纯逻辑判定 ----

    #[cfg(windows)]
    #[test]
    fn rm_restartable_只对_b_true_返回_true() {
        use windows::Win32::Foundation::BOOL;
        use windows::Win32::System::RestartManager::RM_PROCESS_INFO;

        // 用结构体字面量初始化（避免 field_reassign_with_default clippy 告警）。
        let yes = RM_PROCESS_INFO {
            bRestartable: BOOL(1),
            ..Default::default()
        };
        assert!(rm_restartable(&yes), "bRestartable=TRUE 才允许重启");

        let no = RM_PROCESS_INFO {
            bRestartable: BOOL(0),
            ..Default::default()
        };
        assert!(!rm_restartable(&no), "bRestartable=FALSE 不重启");
    }

    #[cfg(windows)]
    #[test]
    fn restartable_pids_只保留_closable_且_b_true() {
        use std::collections::HashSet;
        use windows::Win32::Foundation::BOOL;
        use windows::Win32::System::RestartManager::{RM_PROCESS_INFO, RM_UNIQUE_PROCESS};

        let mk = |pid: u32, restartable: BOOL| RM_PROCESS_INFO {
            Process: RM_UNIQUE_PROCESS {
                dwProcessId: pid,
                ..Default::default()
            },
            bRestartable: restartable,
            ..Default::default()
        };
        let infos = vec![
            mk(100, BOOL(1)), // closable + 可重启 → 保留
            mk(200, BOOL(0)), // closable 但不可重启 → 排除
            mk(300, BOOL(1)), // 可重启但不在 closable → 排除
        ];
        let closable: HashSet<u32> = [100u32, 200].iter().copied().collect();
        let got = restartable_pids(&closable, &infos);
        assert_eq!(
            got,
            vec![100u32],
            "应只保留 closable 且 bRestartable=TRUE 的 pid"
        );
    }

    // ============ task-060：关闭进度 ticker ============

    /// 计时线程每满 1s 回调一次；stop 之后不再增长。
    ///
    /// 用真实时间（约 1.3s）而不是 mock 时钟：ticker 就是靠 `sleep` 实现的，
    /// 换成假时钟反而测不到「sleep 分段 + stop 打断」这个真实行为。
    /// 等待上限设 3s，给 CI 上的调度抖动留余量。
    #[cfg(windows)]
    #[test]
    fn shutdown_ticker_reports_seconds_until_stopped() {
        use std::sync::atomic::Ordering;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let seen: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let cb: super::ProgressCallback = Arc::new(move |secs| {
            sink.lock().unwrap().push(secs);
        });

        let (stop, handle) = super::spawn_shutdown_ticker(Some(cb));
        let handle = handle.expect("传了回调就应该起线程");

        // 等到至少 1 次回调（最多 3s）
        let mut waited = 0;
        while seen.lock().unwrap().is_empty() && waited < 30 {
            std::thread::sleep(Duration::from_millis(100));
            waited += 1;
        }
        let first = seen.lock().unwrap().clone();
        assert_eq!(first, vec![1], "1s 后应只回调一次，且秒数是 1（不是 0）");

        stop.store(true, Ordering::Relaxed);
        handle.join().expect("ticker 应能正常退出");

        // join 之后再等 1.2s，确认停止后不再有新回调
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "stop 之后不应再有回调（否则线程泄漏，前端会一直收到进度事件）"
        );
    }

    /// 不传回调时不建线程（返回 None），避免无意义的线程开销。
    #[cfg(windows)]
    #[test]
    fn shutdown_ticker_is_noop_without_callback() {
        let (stop, handle) = super::spawn_shutdown_ticker(None);
        assert!(handle.is_none(), "None 回调不应起线程");
        // 停止标志仍然可用（调用方无条件 store，不应 panic）
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    // ============ issue #59：占用标记、公共护栏与预算探测 ============

    #[test]
    fn occupied_by_json_round_trips_and_corrupt_degrades() {
        let lockers = vec![
            lp(123, "notepad.exe"),
            LockingProcess {
                pid: 456,
                app_name: "spoolsv.exe".to_string(),
                service_name: Some("Spooler".to_string()),
            },
        ];
        let json = super::serialize_occupied_by(&lockers).expect("非空应序列化");
        assert!(
            json.contains("\"appName\":\"notepad.exe\""),
            "JSON 应 camelCase: {json}"
        );
        assert!(
            json.contains("\"serviceName\":\"Spooler\""),
            "服务名应保留: {json}"
        );
        assert_eq!(super::parse_occupied_by(Some(&json)), lockers);

        assert!(super::serialize_occupied_by(&[]).is_none());
        assert!(super::parse_occupied_by(None).is_empty());
        assert!(super::parse_occupied_by(Some("   ")).is_empty());
        assert!(
            super::parse_occupied_by(Some("[not-json")).is_empty(),
            "损坏 JSON 应静默降级为空列表"
        );
    }

    #[test]
    fn public_guardrail_refuses_self_system_and_service() {
        let me = lp(std::process::id(), "whatever.exe");
        assert_eq!(super::locking_process_refusal_reason(&me), Some("self"));

        let system = lp(0, "System");
        assert_eq!(
            super::locking_process_refusal_reason(&system),
            Some("system process")
        );

        let service = LockingProcess {
            pid: 987_654,
            app_name: "spoolsv.exe".to_string(),
            service_name: Some("Spooler".to_string()),
        };
        assert_eq!(
            super::locking_process_refusal_reason(&service),
            Some("windows service")
        );
    }

    #[test]
    fn evaluate_locking_processes_applies_mixed_fail_closed() {
        // pid 0 必然被拒绝；即便另一条是可关进程，mixed fail-closed 也让 closable 为空。
        let lockers = vec![lp(987_654, "notepad.exe"), lp(0, "System")];
        let (closable, refused) = super::evaluate_locking_processes(&lockers);
        assert!(
            closable.is_empty(),
            "存在受保护进程时必须整批不关: {closable:?}"
        );
        assert!(
            refused
                .iter()
                .any(|r| r.pid == 0 && r.reason == "system process"),
            "必须报告受保护进程及原因: {refused:?}"
        );
    }

    #[test]
    fn budgeted_probe_stops_after_max_items() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_inner = calls.clone();
        let inner: super::LockingProbeCallback = Arc::new(move |_path, _size, _prefer| {
            calls_inner.fetch_add(1, Ordering::Relaxed);
            Some(vec![lp(7, "notepad.exe")])
        });
        let probe = super::budgeted_locking_probe(
            inner,
            super::LockingProbeBudget {
                max_items: 2,
                max_duration: std::time::Duration::from_secs(60),
            },
        );
        assert!(probe("a.tmp", 1, false).is_some());
        assert!(probe("b.tmp", 1, false).is_some());
        assert!(probe("c.tmp", 1, false).is_none(), "超出数量上限应降级");
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "超预算后不应再调用底层探测"
        );
    }

    #[test]
    fn budgeted_probe_zero_duration_degrades_without_calling_inner() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_inner = calls.clone();
        let inner: super::LockingProbeCallback = Arc::new(move |_path, _size, _prefer| {
            calls_inner.fetch_add(1, Ordering::Relaxed);
            Some(Vec::new())
        });
        let probe = super::budgeted_locking_probe(
            inner,
            super::LockingProbeBudget {
                max_items: 10,
                max_duration: std::time::Duration::ZERO,
            },
        );
        assert!(probe("a.tmp", 1, false).is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn budgeted_probe_ignores_idle_time_between_calls() {
        use std::sync::Arc;

        let inner: super::LockingProbeCallback = Arc::new(|_path, _size, _prefer| Some(Vec::new()));
        let probe = super::budgeted_locking_probe(
            inner,
            super::LockingProbeBudget {
                max_items: 10,
                max_duration: std::time::Duration::from_millis(40),
            },
        );
        assert!(probe("a.tmp", 1, false).is_some());
        // 扫描本身耗时不消耗探测预算：空闲 80ms 后仍应允许继续探测。
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert!(
            probe("b.tmp", 1, false).is_some(),
            "空闲时间不应计入占用探测预算"
        );
    }

    #[test]
    fn budgeted_probe_stops_after_duration_spent_in_probe() {
        use std::sync::Arc;

        let inner: super::LockingProbeCallback = Arc::new(|_path, _size, _prefer| {
            std::thread::sleep(std::time::Duration::from_millis(40));
            Some(Vec::new())
        });
        let probe = super::budgeted_locking_probe(
            inner,
            super::LockingProbeBudget {
                max_items: 10,
                max_duration: std::time::Duration::from_millis(20),
            },
        );
        assert!(probe("a.tmp", 1, false).is_some());
        assert!(
            probe("b.tmp", 1, false).is_none(),
            "探测自身耗时超预算后应静默降级"
        );
    }

    fn scan_probe_with(
        policy: super::LockingScanPolicy,
        quick: impl Fn(&str) -> Option<bool> + Send + Sync + 'static,
        rm: impl Fn(&str) -> Result<Vec<LockingProcess>, String> + Send + Sync + 'static,
    ) -> super::ScanLockingProbe {
        super::ScanLockingProbe {
            policy,
            state: std::sync::Mutex::new(super::ScanProbeState {
                probed: 0,
                rm_queries: 0,
                spent: std::time::Duration::ZERO,
            }),
            quick: std::sync::Arc::new(quick),
            rm_query: std::sync::Arc::new(rm),
        }
    }

    fn tight_probe_policy(
        max_rm_queries: usize,
        large_item_bytes: i64,
    ) -> super::LockingScanPolicy {
        super::LockingScanPolicy {
            budget: super::LockingProbeBudget {
                max_items: 10,
                max_duration: std::time::Duration::from_secs(60),
            },
            max_rm_queries,
            large_item_bytes,
        }
    }

    #[test]
    fn scan_probe_skips_rm_when_quick_probe_is_clear() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let rm_calls = Arc::new(AtomicUsize::new(0));
        let rm_calls_inner = rm_calls.clone();
        let probe = scan_probe_with(
            tight_probe_policy(4, 1024),
            |_| Some(false),
            move |_| {
                rm_calls_inner.fetch_add(1, Ordering::Relaxed);
                Ok(Vec::new())
            },
        );
        assert_eq!(probe.probe_inner("small.tmp", 10, false), Some(Vec::new()));
        assert_eq!(
            rm_calls.load(Ordering::Relaxed),
            0,
            "快速探测通过时不应触发 RM"
        );
    }

    #[test]
    fn scan_probe_queries_rm_for_candidates_and_respects_rm_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let rm_calls = Arc::new(AtomicUsize::new(0));
        let rm_calls_inner = rm_calls.clone();
        let probe = scan_probe_with(
            tight_probe_policy(1, 1024),
            |_| Some(true),
            move |_| {
                rm_calls_inner.fetch_add(1, Ordering::Relaxed);
                Ok(vec![lp(42, "chrome.exe")])
            },
        );
        assert_eq!(
            probe.probe_inner("locked.tmp", 10, false),
            Some(vec![lp(42, "chrome.exe")])
        );
        assert_eq!(
            probe.probe_inner("locked2.tmp", 10, false),
            None,
            "RM 次数耗尽后候选应静默降级"
        );
        assert_eq!(rm_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn scan_probe_queries_rm_for_large_items_even_if_quick_is_clear() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let rm_calls = Arc::new(AtomicUsize::new(0));
        let rm_calls_inner = rm_calls.clone();
        let probe = scan_probe_with(
            tight_probe_policy(2, 100),
            |_| Some(false),
            move |_| {
                rm_calls_inner.fetch_add(1, Ordering::Relaxed);
                Ok(vec![lp(77, "Code.exe")])
            },
        );
        assert_eq!(
            probe.probe_inner("big.bin", 100, false),
            Some(vec![lp(77, "Code.exe")])
        );
        assert_eq!(rm_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn scan_probe_rm_failure_degrades_to_none() {
        let probe = scan_probe_with(
            tight_probe_policy(2, 100),
            |_| Some(true),
            |_| Err("RmStartSession failed".to_string()),
        );
        assert_eq!(
            probe.probe_inner("locked.tmp", 10, false),
            None,
            "RM 查询失败必须静默降级，不得让扫描失败"
        );
    }

    #[test]
    fn scan_probe_prefer_rm_rechecks_stored_occupied_items() {
        let probe = scan_probe_with(
            tight_probe_policy(2, 100),
            |_| Some(false),
            |_| Ok(vec![lp(88, "notepad.exe")]),
        );
        assert_eq!(
            probe.probe_inner("old-locked.tmp", 10, true),
            Some(vec![lp(88, "notepad.exe")])
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn scan_probe_degrades_on_non_windows() {
        let probe = super::ScanLockingProbe::new(super::LockingScanPolicy::scan_default());
        assert_eq!(
            probe.probe("anything", 1, true),
            None,
            "非 Windows 必须静默降级"
        );
    }
}
