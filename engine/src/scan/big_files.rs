//! 大文件地图（E 模块，task-066）：**只读扫描，一个字节都不删**。
//!
//! # 为什么这一类只读
//!
//! 这四类东西的共同点是「大，但删法有讲究」：
//!
//! | 目标 | 为什么不能由本工具直接删 |
//! |---|---|
//! | `hiberfil.sys` | 系统休眠文件，被内核持有。正规做法是 `powercfg /h off`（会同时关掉快速启动），直接删会被系统立刻重建或报占用 |
//! | `Windows.old` | 回滚上一个大版本的唯一途径。正规入口是「磁盘清理 → 清理系统文件」，它有额外的安全校验 |
//! | 回收站 | 里面的东西可能是用户误删、正等着恢复的 |
//! | Top100 大文件 | 是用户自己的文件（虚拟机镜像、安装包、视频素材），**任何自动删除都是事故** |
//!
//! 所以本模块只做「量出来 + 给一条能照着做的建议」，把决定权留给用户。
//!
//! # 为什么 Top100 要跳过一堆目录
//!
//! 不跳的话 Top100 会被 `C:\Windows\WinSxS`、`C:\ProgramData\Package Cache`、
//! `C:\pagefile.sys` 这类**用户不该动的东西**占满，列出来等于误导。
//! 跳过策略见 [`should_skip_dir`] / [`should_skip_root_file`]。
//!
//! 另一个必须跳过的原因是**防循环**：目录 junction（如
//! `C:\Users\<u>\AppData\Local\Application Data` 指回自己）会让朴素递归无限转，
//! 所以遍历时对 reparse point 一律不进。

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::scan::drive_enum::{drive_letter_of_path, fixed_drives, system_drive_letter};

/// 分类标识。前端按这些值选图标 / 分组，**改动要同步 `BigFiles.tsx`**。
pub const CATEGORY_HIBERFIL: &str = "hiberfil";
/// 分类标识：`C:\Windows.old`。
pub const CATEGORY_WINDOWS_OLD: &str = "windows_old";
/// 分类标识：回收站。
pub const CATEGORY_RECYCLE_BIN: &str = "recycle_bin";
/// 分类标识：Top100 大文件。
pub const CATEGORY_TOP_FILES: &str = "top_files";
/// task-084 A1：目标空间分类 —— 用户下载目录（`%USERPROFILE%\Downloads`）。
pub const CATEGORY_TARGET_DOWNLOADS: &str = "target_downloads";
/// task-084 A1：目标空间分类 —— 文档目录大文件（`%USERPROFILE%\Documents`，>100MB）。
pub const CATEGORY_TARGET_DOCUMENTS: &str = "target_documents";
/// task-084 A1：目标空间分类 —— 桌面大文件（`%USERPROFILE%\Desktop`，>100MB）。
pub const CATEGORY_TARGET_DESKTOP: &str = "target_desktop";
/// task-084 A1：目标空间分类 —— 本地临时目录大文件（`%LOCALAPPDATA%\Temp`，>50MB）。
pub const CATEGORY_TARGET_TEMP: &str = "target_temp";

/// 目标空间各类别的阈值/条数约定（与 [`scan_target_spaces`] 一致）。
/// Downloads 按大小倒序取最新 20 个（不设大小门槛，只列最大的若干）；Documents/Desktop
/// >100MB；Temp >50MB。
pub mod target_space_cfg {
    use std::time::Duration;
    /// Downloads：取前多少条。
    pub const DOWNLOADS_TOP: usize = 20;
    /// Documents / Desktop 的门槛（100 MiB，与 Top100 默认一致）。
    pub const DOC_DESKTOP_MIN: u64 = 100 * 1024 * 1024;
    /// Temp 的门槛（50 MiB）。
    pub const TEMP_MIN: u64 = 50 * 1024 * 1024;
    /// 单目录遍历条目上限。
    pub const MAX_ENTRIES: u64 = 50_000;
    /// 单目录遍历时间预算。
    pub const BUDGET: Duration = Duration::from_secs(8);
}

/// Top 列表默认取多少条。
pub const TOP_N: usize = 100;
/// Top 列表的入围门槛（默认 100 MiB）。
///
/// 不设门槛的话，一个 20 万文件的用户目录会产出 20 万条候选，堆里全是几 KB 的
/// 噪音，既没意义又拖慢遍历。100 MiB 是「值得看一眼」的量级。
pub const DEFAULT_MIN_SIZE_BYTES: u64 = 100 * 1024 * 1024;
/// 遍历条目上限。撞到就停并标 `truncated`——宁可少列几条，也不能让一次点击
/// 变成「扫盘 10 分钟没反应」。
pub const DEFAULT_MAX_ENTRIES: u64 = 200_000;
/// 遍历时间预算（秒）。与条目上限双保险：条目少但都在慢盘上时，时间兜底。
pub const DEFAULT_BUDGET_SECS: u64 = 20;

/// 一个大文件条目（或一个分类的汇总条目）。
///
/// `serde(rename_all = "camelCase")`：前端 interface 用 camelCase，
/// 靠这条属性对齐（debt-cleanup-004 的教训：漏了就是一片 undefined）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BigFileItem {
    /// 文件或目录的完整路径。
    pub path: String,
    /// 占用字节数。
    pub size_bytes: u64,
    /// 分类标识，取 `CATEGORY_*` 常量之一。
    pub category: String,
    /// 处理建议（中文，**不含数字**——「可释放 X」由前端按实际大小拼，
    /// 后端写死数字会在不同机器上自相矛盾）。
    pub recommendation: String,
    /// 所属盘符（大写单字母，如 `"C"`）。task-084 B3 跨盘扩展：
    /// 大文件地图跨盘扫描后按此在 UI 上分组。路径没法解析出盘符时为空串。
    pub drive_letter: String,
}

/// 一次扫描的完整结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BigFilesReport {
    /// 三个固定分类的汇总条目（hiberfil / Windows.old / 回收站），**恰好 3 条**。
    ///
    /// 为什么固定 3 条而不是「有就放、没有就不放」：前端是四张卡片固定布局，
    /// 缺一张会让界面看起来像加载失败。不存在的目标用 `size_bytes = 0` +
    /// 「不存在 / 未启用」的建议表示。
    pub categories: Vec<BigFileItem>,
    /// Top100 明细（按大小降序，已跳过系统目录）。
    pub top_files: Vec<BigFileItem>,
    /// task-084 A1：目标空间大文件（Downloads/Documents/Desktop/Temp）。
    ///
    /// 各文件带 `category`（`target_downloads` 等），供前端按类别分组展示。
    /// 注意：目标空间可能与 Top100 重叠（同一个大文件两处都列），**不计入
    /// `total_bytes`**，避免双重计数。前端对目标空间单独求和。
    pub target_spaces: Vec<BigFileItem>,
    /// 合计字节数 = 三个分类之和 + Top100 之和。
    ///
    /// 不会重复计算：Top100 遍历时跳过了 `hiberfil.sys` / `pagefile.sys` 等根目录
    /// 系统文件，也跳过了 `Windows.old` 与 `$Recycle.Bin`（见 [`should_skip_dir`]）。
    pub total_bytes: u64,
    /// 实际遍历了多少个文件条目（透明度：让用户知道「扫了多少」）。
    pub scanned_entries: u64,
    /// 是否因条目/时间上限提前停止。为 true 时 Top100 不是全盘真 Top100。
    pub truncated: bool,
    /// 本次扫描耗时（毫秒）。
    pub elapsed_ms: u64,
}

/// Top100 遍历的可调参数（抽出来是为了单测能把上限压到很小）。
#[derive(Debug, Clone, Copy)]
pub struct TopFilesOptions {
    /// 取前多少条。
    pub limit: usize,
    /// 入围门槛（字节）。
    pub min_size_bytes: u64,
    /// 最多遍历多少个条目。
    pub max_entries: u64,
    /// 时间预算。
    pub budget: Duration,
}

impl Default for TopFilesOptions {
    fn default() -> Self {
        Self {
            limit: TOP_N,
            min_size_bytes: DEFAULT_MIN_SIZE_BYTES,
            max_entries: DEFAULT_MAX_ENTRIES,
            budget: Duration::from_secs(DEFAULT_BUDGET_SECS),
        }
    }
}

/// 扫描入口：在 `root`（形如 `C:\`）下跑完四类扫描。
///
/// 单个分类失败**不会**让整次扫描失败——比如 `hiberfil.sys` 因权限读不到元数据，
/// 就把该分类标成 0 并附说明，其余三类照常返回。理由：用户点「扫描」是想看全景，
/// 因为一个文件读不到就整页报错，等于什么都看不到。
pub fn scan_all(root: &Path, opts: TopFilesOptions) -> BigFilesReport {
    scan_all_with_cancel(root, opts, || false)
}

pub fn scan_all_with_cancel<F>(
    root: &Path,
    opts: TopFilesOptions,
    mut is_cancelled: F,
) -> BigFilesReport
where
    F: FnMut() -> bool,
{
    let started = Instant::now();

    let categories = vec![
        scan_hiberfil(root),
        scan_windows_old_with_cancel(root, opts, &mut is_cancelled),
        scan_recycle_bin_with_cancel(root, &mut is_cancelled),
    ];

    let (top_files, scanned_entries, mut truncated) =
        scan_top_files_with_cancel(root, opts, &mut is_cancelled);
    truncated |= is_cancelled();

    // task-084 A1：目标空间另行扫描，独立 category 分组返回前端。
    // 目标空间**不计入** total_bytes（可能和 Top100 重复，见字段注释），
    // 元组第二项是全目标空间合计，供前端 / 后续跨盘扩展使用。
    let (target_spaces, _target_total) = if is_cancelled() {
        (Vec::new(), 0)
    } else {
        scan_target_spaces_with_cancel(&mut is_cancelled)
    };

    let mut total_bytes: u64 = categories.iter().map(|c| c.size_bytes).sum();
    for f in &top_files {
        total_bytes = total_bytes.saturating_add(f.size_bytes);
    }

    BigFilesReport {
        categories,
        top_files,
        target_spaces,
        total_bytes,
        scanned_entries,
        truncated: truncated || is_cancelled(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

/// 跨盘扫描入口（task-084 B3）：扫完所有**固定盘**，把结果合并进一份报告。
///
/// # 为什么按盘分组而不是只扫系统盘
///
/// 之前的 [`scan_all`] 只扫系统盘——用户的虚拟机镜像 / 视频素材 / 编译产物常堆在
/// D:/E: 这类数据盘上，只看系统盘会漏掉真正的「大家伙」。本函数把每个固定盘都扫一遍，
/// 每个条目都带 `drive_letter`，前端据此按盘分组展示。
///
/// # 每盘的语义
///
/// - **系统盘**：沿用 [`scan_all`] 语义——三张固定分类卡（hiberfil / Windows.old /
///   回收站）+ 用户目录 Top100 + 目标空间。这三类概念只有系统盘才有（休眠文件在系统盘、
///   Windows.old 在系统盘、回收站按盘枚举但前端固定卡片只有一套）。
/// - **非系统盘**：扫「盘顶一级目录」里的大文件（`scan_top_files` 会按
///   [`should_skip_dir`] 跳过系统目录），没有分类卡片，只有 Top 大文件。
///
/// # 合并规则
///
/// - `categories` / `target_spaces` 只取系统盘的结果（它们本就只属于系统盘）；
/// - `top_files` 合并所有盘，按盘字母分组、每个盘内部按大小降序、同盘同大小按路径，
///   保证输出确定；
/// - `total_bytes` 重算 = 分类卡之和 + Top 之和（不重复计数，跨盘也不重叠）；
/// - `scanned_entries` / `truncated` 累加/或上所有盘。
pub fn scan_all_drives(opts: TopFilesOptions) -> BigFilesReport {
    scan_all_drives_with_cancel(opts, || false)
}

/// 只扫描指定固定盘；语义与 [`scan_all_drives`] 一致，并在盘/目录/条目层级检查取消。
pub fn scan_drives_with_cancel<F>(
    drives: &[char],
    opts: TopFilesOptions,
    mut is_cancelled: F,
) -> BigFilesReport
where
    F: FnMut() -> bool,
{
    let started = Instant::now();
    let system_letter = system_drive_letter();
    let selected: Vec<_> = fixed_drives()
        .into_iter()
        .filter(|d| drives.iter().any(|x| x.eq_ignore_ascii_case(&d.letter)))
        .collect();
    let mut categories = Vec::new();
    let mut top_files = Vec::new();
    let mut target_spaces = Vec::new();
    let mut scanned_entries = 0u64;
    let mut truncated = false;
    for drive in selected {
        if is_cancelled() {
            truncated = true;
            break;
        }
        let root = PathBuf::from(format!("{}:\\", drive.letter));
        if drive.letter == system_letter {
            let report = scan_all_with_cancel(&root, opts, &mut is_cancelled);
            categories = report.categories;
            target_spaces = report.target_spaces;
            top_files.extend(report.top_files);
            scanned_entries += report.scanned_entries;
            truncated |= report.truncated;
        } else {
            let (items, scanned, was_truncated) =
                scan_top_files_with_cancel(&root, opts, &mut is_cancelled);
            top_files.extend(items);
            scanned_entries += scanned;
            truncated |= was_truncated;
        }
    }
    top_files.sort_by(|a, b| {
        a.drive_letter
            .cmp(&b.drive_letter)
            .then(b.size_bytes.cmp(&a.size_bytes))
            .then(a.path.cmp(&b.path))
    });
    let total_bytes = categories
        .iter()
        .map(|c| c.size_bytes)
        .chain(top_files.iter().map(|f| f.size_bytes))
        .fold(0u64, u64::saturating_add);
    let cancelled = is_cancelled();
    BigFilesReport {
        categories,
        top_files,
        target_spaces,
        total_bytes,
        scanned_entries,
        truncated: truncated || cancelled,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

pub fn scan_all_drives_with_cancel<F>(opts: TopFilesOptions, is_cancelled: F) -> BigFilesReport
where
    F: FnMut() -> bool,
{
    let drives: Vec<char> = fixed_drives().into_iter().map(|d| d.letter).collect();
    scan_drives_with_cancel(&drives, opts, is_cancelled)
}

/// task-084 A1：目标空间大文件扫描（**只读**，沿用 E 模块定位）。
///
/// 扫四类用户目录，命中文件按类别打 `CATEGORY_TARGET_*` 标签返回：
/// - `%USERPROFILE%\Downloads`：按大小倒序取前 [`target_space_cfg::DOWNLOADS_TOP`] 个；
/// - `%USERPROFILE%\Documents`：>100MB；
/// - `%USERPROFILE%\Desktop`：>100MB；
/// - `%LOCALAPPDATA%\Temp`：>50MB。
///
/// **只读不删**——目标空间里的可能是用户正在用的文件（下载一半的安装包、正在写的文档），
/// 任何自动删除都是事故。返回 `(Vec<BigFileItem>, 各类别子树合计)` 两组，前端按类别分组。
pub fn scan_target_spaces() -> (Vec<BigFileItem>, u64) {
    scan_target_spaces_with_cancel(|| false)
}

/// Scan selected fixed drives only while retaining the existing per drive behavior.
pub fn scan_target_spaces_with_cancel<F>(mut is_cancelled: F) -> (Vec<BigFileItem>, u64)
where
    F: FnMut() -> bool,
{
    let mut out: Vec<BigFileItem> = Vec::new();
    let mut total: u64 = 0;

    let profile = std::env::var("USERPROFILE").unwrap_or_default();
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();

    // Downloads：不设大小门槛，取最大的 20 个。
    if !profile.is_empty() && !is_cancelled() {
        let d = Path::new(&profile).join("Downloads");
        let (items, sum) = scan_target_dir_with_cancel(
            &d,
            0,
            target_space_cfg::DOWNLOADS_TOP,
            CATEGORY_TARGET_DOWNLOADS,
            "你的下载文件，确认不需要后手动删除；本工具不代删",
            &mut is_cancelled,
        );
        out.extend(items);
        total = total.saturating_add(sum);
    }

    for (root_str, min, cat, rec) in [
        (
            format!("{profile}\\Documents"),
            target_space_cfg::DOC_DESKTOP_MIN,
            CATEGORY_TARGET_DOCUMENTS,
            "文档目录大文件（>100MB），多为本地项目/文档，确认后手动管理",
        ),
        (
            format!("{profile}\\Desktop"),
            target_space_cfg::DOC_DESKTOP_MIN,
            CATEGORY_TARGET_DESKTOP,
            "桌面大文件（>100MB），整理到别处可释放系统盘空间",
        ),
    ] {
        if is_cancelled() {
            break;
        }
        let (items, sum) = scan_target_dir_with_cancel(
            Path::new(&root_str),
            min,
            TopFilesOptions::default().limit,
            cat,
            rec,
            &mut is_cancelled,
        );
        out.extend(items);
        total = total.saturating_add(sum);
    }

    // Temp 大文件：>50MB，属于可安全清理的临时生成物。
    if !local.is_empty() && !is_cancelled() {
        let d = Path::new(&local).join("Temp");
        let (items, sum) = scan_target_dir_with_cancel(
            &d,
            target_space_cfg::TEMP_MIN,
            TopFilesOptions::default().limit,
            CATEGORY_TARGET_TEMP,
            "临时目录大文件（>50MB），可安全删除，程序会用时会重建",
            &mut is_cancelled,
        );
        out.extend(items);
        total = total.saturating_add(sum);
    }

    (out, total)
}

/// 遍历单个目标空间目录，收集最大的 `top_n` 个文件（`>= min_size`）。
///
/// 遍历策略与 [`walk_collect`] 一致：显式栈 BFS + 最小堆维护 TopN + 不跟随 reparse point +
/// 读盘错误跳过。返回 `(TopN 文件列表, 该目录子树总字节)`。
fn scan_target_dir_with_cancel<F>(
    root: &Path,
    min_size_bytes: u64,
    top_n: usize,
    category: &str,
    recommendation: &str,
    is_cancelled: F,
) -> (Vec<BigFileItem>, u64)
where
    F: FnMut() -> bool,
{
    let mut total: u64 = 0;
    let mut heap: BinaryHeap<Reverse<(u64, PathBuf)>> = BinaryHeap::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    if root.is_dir() {
        queue.push_back(root.to_path_buf());
    }

    let mut scanned: u64 = 0;
    let mut is_cancelled = is_cancelled;
    while let Some(dir) = queue.pop_front() {
        if is_cancelled() {
            break;
        }
        if scanned >= target_space_cfg::MAX_ENTRIES {
            break;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            if is_cancelled() {
                break;
            }
            scanned += 1;
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                queue.push_back(path);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let size = meta.len();
            total = total.saturating_add(size);
            if size < min_size_bytes || top_n == 0 {
                continue;
            }
            if heap.len() < top_n {
                heap.push(Reverse((size, path)));
            } else if let Some(Reverse((min_size, _))) = heap.peek() {
                if size > *min_size {
                    heap.pop();
                    heap.push(Reverse((size, path)));
                }
            }
        }
    }

    let mut pairs: Vec<(u64, PathBuf)> = heap.into_iter().map(|Reverse(p)| p).collect();
    pairs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let items = pairs
        .into_iter()
        .map(|(size, path)| BigFileItem {
            drive_letter: drive_letter_str(&path),
            path: path.to_string_lossy().to_string(),
            size_bytes: size,
            category: category.to_string(),
            recommendation: recommendation.to_string(),
        })
        .collect();
    (items, total)
}

/// `C:\hiberfil.sys`：休眠文件。
///
/// 只读 `metadata().len()`——不打开文件（打开会因内核持有而失败，且完全没必要）。
pub fn scan_hiberfil(root: &Path) -> BigFileItem {
    let path = root.join("hiberfil.sys");
    let (size, recommendation) = match std::fs::metadata(&path) {
        Ok(m) if m.is_file() => (
            m.len(),
            "休眠文件。执行 `powercfg /h off` 可关闭休眠并释放（副作用：同时关闭快速启动）"
                .to_string(),
        ),
        // 不存在：说明休眠已关闭。这是好事，明确告诉用户，别让人以为扫描漏了。
        Ok(_) => (0, "不是普通文件（可能是目录），已跳过".to_string()),
        Err(_) => (
            0,
            "不存在或不可读——休眠可能已关闭；若确认已开启休眠，请用管理员身份重试".to_string(),
        ),
    };
    BigFileItem {
        drive_letter: drive_letter_str(&path),
        path: path.to_string_lossy().to_string(),
        size_bytes: size,
        category: CATEGORY_HIBERFIL.to_string(),
        recommendation,
    }
}

/// `C:\Windows.old`：上一个 Windows 版本的备份目录。
///
/// 目录可能几十 GB、几十万文件，所以**沿用 Top100 的条目/时间上限**——
/// 否则光这一项就能把扫描拖到分钟级。
pub fn scan_windows_old(root: &Path, opts: TopFilesOptions) -> BigFileItem {
    scan_windows_old_with_cancel(root, opts, || false)
}

fn scan_windows_old_with_cancel<F>(
    root: &Path,
    opts: TopFilesOptions,
    is_cancelled: F,
) -> BigFileItem
where
    F: FnMut() -> bool,
{
    let path = root.join("Windows.old");
    if !path.is_dir() {
        return BigFileItem {
            drive_letter: drive_letter_str(&path),
            path: path.to_string_lossy().to_string(),
            size_bytes: 0,
            category: CATEGORY_WINDOWS_OLD.to_string(),
            recommendation: "不存在——没有跨版本升级残留，无需处理".to_string(),
        };
    }
    let w = walk_collect(&path, &[], opts, is_cancelled);
    let recommendation = if w.truncated {
        "跨版本升级残留。目录过大未扫完，实际占用可能更多；用「磁盘清理 → 清理系统文件」删除"
            .to_string()
    } else {
        "跨版本升级残留。确认新系统稳定后，用「磁盘清理 → 清理系统文件」删除".to_string()
    };
    BigFileItem {
        drive_letter: drive_letter_str(&path),
        path: path.to_string_lossy().to_string(),
        size_bytes: w.total_bytes,
        category: CATEGORY_WINDOWS_OLD.to_string(),
        recommendation,
    }
}

/// 回收站占用。
///
/// 优先走系统 API `SHQueryRecycleBinW`（一次调用拿到大小 + 条目数，且包含
/// 所有用户拖进去的东西）；API 不可用时退回遍历 `$Recycle.Bin`（只能看到
/// 当前用户自己的，会偏小——建议文案里如实说明）。
pub fn scan_recycle_bin(root: &Path) -> BigFileItem {
    scan_recycle_bin_with_cancel(root, || false)
}

fn scan_recycle_bin_with_cancel<F>(root: &Path, is_cancelled: F) -> BigFileItem
where
    F: FnMut() -> bool,
{
    let drive = drive_root(root);

    #[cfg(windows)]
    if let Ok(size) = query_recycle_bin_api(&drive) {
        let path = format!("{drive}$Recycle.Bin");
        return BigFileItem {
            drive_letter: drive_letter_str(Path::new(&path)),
            path,
            size_bytes: size,
            category: CATEGORY_RECYCLE_BIN.to_string(),
            recommendation: "打开回收站确认无需恢复后，右键「清空回收站」".to_string(),
        };
    }

    // 退路：遍历目录。注意只能统计当前用户可读的部分。
    let bin = root.join("$Recycle.Bin");
    BigFileItem {
        drive_letter: drive_letter_str(&bin),
        path: bin.to_string_lossy().to_string(),
        size_bytes: dir_total_bytes_with_cancel(&bin, is_cancelled),
        category: CATEGORY_RECYCLE_BIN.to_string(),
        recommendation: "打开回收站确认无需恢复后，右键「清空回收站」（当前统计可能不含其他用户）"
            .to_string(),
    }
}

/// 递归统计一个目录的总占用字节数（不存在 / 无权限时返回 0）。
///
/// 公开出来是因为「量一个目录有多大」本身就是通用能力（回收站 fallback 用它，
/// 以后统计别的大目录也能用），顺带让单测能在临时目录上直接验证求和逻辑——
/// 真回收站没法在单测里伪造（`SHQueryRecycleBinW` 查的是整盘）。
pub fn dir_total_bytes(dir: &Path) -> u64 {
    dir_total_bytes_with_cancel(dir, || false)
}

/// Recursively count directory bytes while checking cancellation between entries.
pub fn dir_total_bytes_with_cancel<F>(dir: &Path, is_cancelled: F) -> u64
where
    F: FnMut() -> bool,
{
    dir_total_bytes_with_budget(dir, TopFilesOptions::default().budget, is_cancelled)
}

/// Count bytes with a caller supplied time budget and cancellation predicate.
pub fn dir_total_bytes_with_budget<F>(dir: &Path, budget: Duration, is_cancelled: F) -> u64
where
    F: FnMut() -> bool,
{
    let opts = TopFilesOptions {
        budget,
        ..TopFilesOptions::default()
    };
    walk_collect(dir, &[], opts, is_cancelled).total_bytes
}

/// 遍历结果（4 个返回值用结构体比 4 元组好读，也不容易接错位置）。
struct WalkResult {
    /// 遍历到的文件总字节数。
    total_bytes: u64,
    /// 最大的若干个文件（降序）。
    items: Vec<BigFileItem>,
    /// 实际看了多少个目录项。
    scanned_entries: u64,
    /// 是否因条目/时间上限提前停止。
    truncated: bool,
}

/// 把 `C:\` 归一化成 `C:\`（供 shell API 用）。
fn drive_root(root: &Path) -> String {
    let s = root.to_string_lossy();
    let letter = s.trim_end_matches(['\\', '/']);
    format!("{letter}\\")
}

/// 从路径取盘符字母（空串当解析不出来）。
///
/// B3 跨盘扩展：统一用 `drive_letter_of_path`（它剥 `\\?\` 前缀、小写转大写、
/// 拒绝 UNC / 相对路径），保证「同路径在模块内外算出同一个盘符」。
fn drive_letter_str(path: &Path) -> String {
    drive_letter_of_path(path)
        .map(|c| c.to_string())
        .unwrap_or_default()
}

/// 系统 API 查回收站：返回总字节数。
#[cfg(windows)]
fn query_recycle_bin_api(drive_root: &str) -> Result<u64, String> {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::{SHQueryRecycleBinW, SHQUERYRBINFO};

    let root = HSTRING::from(drive_root);
    let mut info = SHQUERYRBINFO {
        cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
        i64Size: 0,
        i64NumItems: 0,
    };

    // SAFETY: root 的 UTF-16 缓冲在本调用期间存活；info 是栈上已初始化且
    // cbSize 已按结构体实际大小填好的结构体，API 只写它的后两个字段。
    let hr = unsafe { SHQueryRecycleBinW(&root, &mut info) };
    if hr.is_err() {
        return Err(format!("SHQueryRecycleBinW 失败: {hr:?}"));
    }
    if info.i64Size < 0 {
        // 极端情况下（数据损坏）可能给负值，别让它变成天文数字。
        return Ok(0);
    }
    Ok(info.i64Size as u64)
}

#[cfg(not(windows))]
fn query_recycle_bin_api(_drive_root: &str) -> Result<u64, String> {
    Err("回收站查询仅支持 Windows".to_string())
}

/// Top100 大文件。返回 `(列表, 遍历条目数, 是否被上限截断)`。
pub fn scan_top_files(root: &Path, opts: TopFilesOptions) -> (Vec<BigFileItem>, u64, bool) {
    scan_top_files_with_cancel(root, opts, || false)
}

pub fn scan_top_files_with_cancel<F>(
    root: &Path,
    opts: TopFilesOptions,
    is_cancelled: F,
) -> (Vec<BigFileItem>, u64, bool)
where
    F: FnMut() -> bool,
{
    let w = walk_collect(root, ROOT_SKIP_FILES, opts, is_cancelled);
    (w.items, w.scanned_entries, w.truncated)
}

/// 根目录下**不作为大文件候选**的文件名（小写）。
///
/// 这些要么已被单独统计（hiberfil），要么是系统内存映射文件（pagefile/swapfile
/// 删不掉也不该删），要么是崩溃转储的临时文件。
const ROOT_SKIP_FILES: &[&str] = &[
    "hiberfil.sys",
    "pagefile.sys",
    "swapfile.sys",
    "dumpstack.log.tmp",
    "dumpstack.sys",
];

/// 遍历时**整棵跳过**的目录名（小写）。
///
/// 判据是「里面的东西用户不该手动删」：系统目录、包缓存、卷影副本、回收站、
/// 以及 Windows.old（它有自己的卡片，重复列进 Top100 会让人以为有两份）。
const SKIP_DIRS: &[&str] = &[
    "windows",
    "windows.old",
    "program files",
    "program files (x86)",
    "programdata",
    "perflogs",
    "recovery",
    "$recycle.bin",
    "system volume information",
    "$windows.~bt",
    "$windows.~ws",
    "$sysreset",
    "msocache",
    "config.msi",
];

/// 目录名是否要整棵跳过。
pub fn should_skip_dir(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SKIP_DIRS.contains(&lower.as_str())
}

/// 根目录文件名是否要跳过（只在 `root` 这一层生效）。
pub fn should_skip_root_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ROOT_SKIP_FILES.contains(&lower.as_str())
}

/// 遍历 `root`，累加总大小 + 收集最大的 `limit` 个文件。
///
/// 返回 `(总字节数, Top 列表, 是否截断)`。
///
/// 实现要点：
/// - **显式队列做 BFS**，不用递归也不用 DFS 栈：
///   - 递归会在 `node_modules` 那种十几层嵌套上爆栈；
///   - **DFS 在「时间预算用尽」时会一头扎进 `AppData` 深处**，等回过神来
///     `Desktop` / `Downloads` / `Videos` 一个都没扫到——实测本机 20 秒只覆盖了
///     `C://Users` 的一部分。BFS 先把同一层的兄弟目录全部排进队列，浅层
///     （用户真正认识的那些目录）优先被覆盖，截断时结果的可用性高得多；
/// - **最小堆**维护 Top N：`Reverse` 让堆顶是「当前 Top N 里最小的那个」，
///   新文件只要比它大就替换。内存恒定为 O(N)，不受文件总数影响；
/// - **不跟随 reparse point**：junction / symlink 会造成无限循环与重复计数；
/// - 任何 `read_dir` / `metadata` 错误都**跳过继续**，不中断整次扫描
///   （用户目录里 ACL 拒绝访问的子目录很常见，为它整次失败没有意义）。
fn walk_collect<F>(
    root: &Path,
    skip_root_files: &[&str],
    opts: TopFilesOptions,
    mut is_cancelled: F,
) -> WalkResult
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + opts.budget;
    let mut total: u64 = 0;
    let mut scanned: u64 = 0;
    let mut truncated = false;
    let mut heap: BinaryHeap<Reverse<(u64, PathBuf)>> = BinaryHeap::new();

    // 队列元素：(路径, 是否是根目录这一层)
    let mut queue: VecDeque<(PathBuf, bool)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), true));

    while let Some((dir, is_root)) = queue.pop_front() {
        if is_cancelled() {
            truncated = true;
            break;
        }
        // 每处理 512 个目录检查一次时间，`Instant::now()` 不便宜，别每次循环都调。
        if Instant::now() >= deadline {
            truncated = true;
            break;
        }

        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            // 权限不足 / 目录已删：跳过，继续扫别的
            Err(_) => continue,
        };

        for entry in entries.flatten() {
            if is_cancelled() {
                break;
            }
            scanned += 1;
            if scanned >= opts.max_entries {
                truncated = true;
                break;
            }

            let name = entry.file_name();
            let name = name.to_string_lossy();

            // `file_type()` 不跟随符号链接，正好用来识别 reparse point。
            let Ok(ft) = entry.file_type() else { continue };

            if ft.is_symlink() {
                continue;
            }

            if ft.is_dir() {
                if should_skip_dir(&name) {
                    continue;
                }
                queue.push_back((entry.path(), false));
                continue;
            }

            // 根目录的系统文件（hiberfil / pagefile / swapfile）单独统计或不统计，
            // 但绝不能出现在 Top100 里——它们是「删不掉也不该删」的东西。
            if is_root && skip_root_files.iter().any(|f| name.eq_ignore_ascii_case(f)) {
                continue;
            }

            // 非普通文件（设备 / 管道等）跳过
            if !ft.is_file() {
                continue;
            }

            let Ok(meta) = entry.metadata() else { continue };
            let size = meta.len();
            total = total.saturating_add(size);

            if size < opts.min_size_bytes || opts.limit == 0 {
                continue;
            }

            let path = entry.path();
            if heap.len() < opts.limit {
                heap.push(Reverse((size, path)));
            } else if let Some(Reverse((min_size, _))) = heap.peek() {
                if size > *min_size {
                    heap.pop();
                    heap.push(Reverse((size, path)));
                }
            }
        }

        if truncated {
            break;
        }
    }
    if is_cancelled() {
        truncated = true;
    }

    // 堆 → 降序列表
    let mut pairs: Vec<(u64, PathBuf)> = heap.into_iter().map(|Reverse(p)| p).collect();
    pairs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let items = pairs
        .into_iter()
        .map(|(size, path)| BigFileItem {
            path: path.to_string_lossy().to_string(),
            size_bytes: size,
            category: CATEGORY_TOP_FILES.to_string(),
            drive_letter: drive_letter_str(&path),
            recommendation: "确认不再需要后手动删除；本工具不代删用户文件".to_string(),
        })
        .collect();

    WalkResult {
        total_bytes: total,
        items,
        scanned_entries: scanned,
        truncated,
    }
}
