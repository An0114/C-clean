//! 内置 L3 红线白名单匹配器（硬编码，永不被外部规则移除）。
//!
//! 对应 ARCHITECTURE R3「规则更新不得移除内置红线」与 PRD P0-7：
//! 用户个人目录 / 浏览器个人数据 / 系统关键路径 / 动作级禁令。
//! 匹配全部用字符串比较 + 前缀判断，不引入 regex。

use std::sync::OnceLock;

use super::normalize::{normalize, NormalizedPath};

/// 用户个人目录（文件系统真实名 + 中文本地化别名，补充匹配）。
/// 取「users/<任意用户名>/<本列表>」结构，不写死真实用户名；
/// OneDrive 等 Known Folder 重定向路径另由 [`is_personal_dir_path`] 与
/// [`known_personal_roots`] 覆盖。
const PERSONAL_DIRS: [&str; 12] = [
    "desktop",
    "documents",
    "downloads",
    "pictures",
    "videos",
    "music",
    // 中文本地化文件夹名（Windows 显示名；NTFS 真实名仍为英文，
    // 这里作补充匹配，防御某些工具直接用显示名当路径传上来）。
    "桌面",
    "文档",
    "下载",
    "图片",
    "视频",
    "音乐",
];

/// 8.3 短名截断源：Windows 在长名超过 8 字符时取前 6 字符 + `~N`
/// （如 `Documents` → `DOCUME~1`、`OneDrive - Contoso` → `ONEDRI~1`）。
const PERSONAL_DIR_83_SOURCES: [&str; 6] = [
    "desktop",
    "documents",
    "downloads",
    "pictures",
    "videos",
    "music",
];

/// 浏览器敏感文件（精确文件名，不分父目录）。
const BROWSER_SENSITIVE_FILES: [&str; 3] = ["bookmarks", "login data", "history"];

/// 内置红线的具体命中原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuiltinRedlineReason {
    /// 桌面 / 文档 / 下载 / 图片 / 视频 / 音乐（含中文本地化文件夹名）。
    L3PersonalDir,
    /// 浏览器 User Data / Firefox Profiles 主目录（前缀命中即拒）。
    L3BrowserProfile,
    /// 任意路径下名为 Bookmarks / Login Data / History 的敏感文件。
    L3BrowserSensitive,
    /// System32 / Windows\Installer / pagefile.sys / swapfile.sys。
    L3SystemPath,
    /// 动作级禁令（如 DISM `/ResetBase`）。
    L3ReservedAction,
}

/// 路径被拒绝时的结构化原因，明确区分内置红线、外部红线和用户规则。
///
/// `PathTraversal` 表示规范化阶段已拒绝（不会出现在 execute 返回的路径决策里，
/// 仅作为枚举保留，便于上层把「规范化失败」与「命中 L3」区分统计）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenialReason {
    /// 应用内置、不可被规则更新移除的红线，保留具体命中原因。
    BuiltinRedline(BuiltinRedlineReason),
    /// 外部规则库提供的拒绝路径。
    ExternalRedline,
    /// 预留给未来的用户自定义拒绝规则；现有用户清理规则不产生拒绝决策。
    UserRule,
    /// 规范化阶段已拒（枚举保留，正常不出现在返回结果中）。
    PathTraversal,
    /// 真实路径解析失败（task-008：canonicalize / junction 解析 / UNC 等）。
    ResolveFailed(String),
}

fn builtin(reason: BuiltinRedlineReason) -> DenialReason {
    DenialReason::BuiltinRedline(reason)
}

/// 判断组件是否匹配长名的 8.3 短名形式（长名截断到 6 字符 + `~数字`）。
fn is_83_alias(seg: &str, long_name: &str) -> bool {
    let Some((prefix, suffix)) = seg.split_once('~') else {
        return false;
    };
    let truncated = long_name.get(..long_name.len().min(6)).unwrap_or(long_name);
    let prefix_match = prefix == long_name || prefix == truncated;
    prefix_match && !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
}

/// 个人目录组件：英文真实名 / 中文别名 / 8.3 短名。
fn is_personal_dir_segment(seg: &str) -> bool {
    let seg = seg.trim();
    PERSONAL_DIRS.contains(&seg)
        || PERSONAL_DIR_83_SOURCES
            .iter()
            .any(|long| is_83_alias(seg, long))
}

/// OneDrive 同步根组件：`OneDrive` / `OneDrive - <组织>`，兼容对应 8.3 短名。
fn is_onedrive_segment(seg: &str) -> bool {
    let seg = seg.trim();
    if seg == "onedrive" {
        return true;
    }
    if let Some(rest) = seg.strip_prefix("onedrive") {
        let rest = rest.trim_start();
        if rest.starts_with('-') || rest.starts_with('–') || rest.starts_with('—') {
            return true;
        }
    }
    is_83_alias(seg, "onedrive")
}

/// OneDrive 客户端自身在 AppData 下的缓存/配置目录（不是用户同步根）。
fn is_onedrive_app_data(comps: &[String], idx: usize) -> bool {
    idx >= 2 && comps[idx - 1] == "microsoft" && comps[..idx].iter().any(|c| c == "appdata")
}

/// 判断组件序列是否落在用户个人目录（含重定向）。
///
/// - `users/<用户>/<个人目录>`：传统用户目录；
/// - `OneDrive` / `OneDrive - <组织>` 同步根下全部路径（客户端 AppData 缓存除外）：
///   Known Folder Move 会把桌面 / 文档 / 图片等重定向到同步根下；
/// - 任意位置 OneDrive 根之下的个人目录名（覆盖自定义 OneDrive 安装位置）。
fn is_personal_dir_path(comps: &[String]) -> bool {
    for (i, seg) in comps.iter().enumerate() {
        if is_personal_dir_segment(seg) && i >= 2 && comps[i - 2] == "users" {
            return true;
        }
    }
    for (i, seg) in comps.iter().enumerate() {
        if is_onedrive_segment(seg) && !is_onedrive_app_data(comps, i) {
            return true;
        }
    }
    for (i, seg) in comps.iter().enumerate() {
        if is_personal_dir_segment(seg) && comps[..i].iter().any(|anc| is_onedrive_segment(anc)) {
            return true;
        }
    }
    false
}

/// 当前用户实际配置的个人目录 / OneDrive 根，首次调用时解析并缓存。
///
/// 优先使用 Windows Known Folder（`SHGetKnownFolderPath`）：即使用户把
/// 「文档」重定向到 `D:\Desktop\文档`、把 OneDrive 放在 `D:\新建文件夹\OneDrive`，
/// 也能识别。OneDrive 环境变量作为兜底；canonicalize 后的真实路径一并收录，
/// 覆盖 Known Folder 本身是 junction/symlink 的情况。
fn known_personal_roots() -> &'static [String] {
    static ROOTS: OnceLock<Vec<String>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let mut roots = Vec::new();
        #[cfg(windows)]
        collect_windows_known_folders(&mut roots);
        for key in ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"] {
            if let Ok(path) = std::env::var(key) {
                push_root(&mut roots, &path);
            }
        }
        roots.sort();
        roots.dedup();
        roots
    })
}

fn strip_trailing_sep(mut path: String) -> String {
    while path.ends_with('\\') && !path.ends_with(":\\") {
        path.pop();
    }
    path
}

fn is_safe_root(np: &NormalizedPath, lower: &str) -> bool {
    if np.is_unc() {
        !np.lower_components().is_empty()
    } else {
        lower.len() > 3
    }
}

fn push_root(roots: &mut Vec<String>, raw: &str) {
    let Ok(np) = normalize(raw) else {
        return;
    };
    let lower = strip_trailing_sep(np.normalized().to_lowercase());
    if !is_safe_root(&np, &lower) {
        return;
    }
    roots.push(lower);
    if let Ok(canonical) = std::fs::canonicalize(raw) {
        if let Some(real) = canonical.to_str() {
            if let Ok(real_np) = normalize(real) {
                let real_lower = strip_trailing_sep(real_np.normalized().to_lowercase());
                if is_safe_root(&real_np, &real_lower) {
                    roots.push(real_lower);
                }
            }
        }
    }
}

fn in_known_root(lower: &str, roots: &[String]) -> bool {
    roots.iter().any(|root| {
        lower
            .strip_prefix(root.as_str())
            .map(|rest| rest.is_empty() || rest.starts_with('\\'))
            .unwrap_or(false)
    })
}

#[cfg(windows)]
#[link(name = "ole32")]
extern "system" {
    fn CoTaskMemFree(pv: *const std::ffi::c_void);
}

#[cfg(windows)]
fn query_known_folder(id: &windows::core::GUID) -> Option<String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};

    match unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, HANDLE::default()) } {
        Ok(pwstr) => {
            let text = unsafe { pwstr.to_string() }.ok();
            unsafe { CoTaskMemFree(pwstr.0 as *const std::ffi::c_void) };
            text
        }
        Err(_) => None,
    }
}

#[cfg(windows)]
fn collect_windows_known_folders(roots: &mut Vec<String>) {
    use windows::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music,
        FOLDERID_OneDrive, FOLDERID_Pictures, FOLDERID_Videos,
    };

    for id in [
        &FOLDERID_Desktop,
        &FOLDERID_Documents,
        &FOLDERID_Downloads,
        &FOLDERID_Pictures,
        &FOLDERID_Videos,
        &FOLDERID_Music,
        &FOLDERID_OneDrive,
    ] {
        if let Some(path) = query_known_folder(id) {
            push_root(roots, &path);
        }
    }
}

/// 对一条已规范化路径跑全部内置红线；通过返回 Ok(())，命中返回对应拒绝原因。
pub fn classify(p: &NormalizedPath) -> Result<(), DenialReason> {
    classify_with_roots(p, known_personal_roots())
}

fn classify_with_roots(p: &NormalizedPath, known_roots: &[String]) -> Result<(), DenialReason> {
    let lower = p.normalized().to_lowercase();
    let comps = p.lower_components();

    // 1. 系统关键路径：System32 及后代 / Installer 及后代 / pagefile / swapfile 本体。
    //
    // UNC（task-086 5.4）没有盘符，组件序列以共享内目录开头；用子串判定覆盖
    // `\\server\share\Windows\System32\...`，避免网络路径绕过系统红线。
    if comps.starts_with(&["windows".into(), "system32".into()])
        || comps.starts_with(&["windows".into(), "installer".into()])
        || lower.contains(r"\windows\system32\")
        || lower.ends_with(r"\windows\system32")
        || lower.contains(r"\windows\installer\")
        || lower.ends_with(r"\windows\installer")
        || comps == vec!["pagefile.sys".to_string()]
        || comps == vec!["swapfile.sys".to_string()]
    {
        return Err(builtin(BuiltinRedlineReason::L3SystemPath));
    }

    // 2. 浏览器主目录前缀：Chrome/Edge 的 User Data（可作路径本身）、Firefox 的 Profiles。
    if lower.contains(r"\user data\")
        || lower.ends_with(r"\user data")
        || lower.contains(r"\mozilla\firefox\")
    {
        return Err(builtin(BuiltinRedlineReason::L3BrowserProfile));
    }

    // 3. 用户个人目录：users/<用户名>/<个人目录>、OneDrive 等重定向同步根，
    //    以及 Known Folder 解析出的实际位置（任意盘符 / 任意文件夹名）。
    if in_known_root(&lower, known_roots) || is_personal_dir_path(&comps) {
        return Err(builtin(BuiltinRedlineReason::L3PersonalDir));
    }

    // 4. 浏览器敏感文件：任意父目录下的 Bookmarks / Login Data / History。
    if let Some(file) = comps.last() {
        if BROWSER_SENSITIVE_FILES.contains(&file.as_str()) {
            return Err(builtin(BuiltinRedlineReason::L3BrowserSensitive));
        }
    }

    Ok(())
}

/// 动作级禁令检查：拒绝 DISM `/ResetBase` 等高危动作字符串。
/// （`/ResetBase` 字面量只允许出现在本拒绝分支与测试代码中。）
pub fn check_action(action: &str) -> Result<(), DenialReason> {
    if action.to_lowercase().contains("/resetbase") {
        return Err(builtin(BuiltinRedlineReason::L3ReservedAction));
    }
    Ok(())
}

/// 内置红线 + 外部红线并集匹配（task-005 §F 最小扩展）。
///
/// 先跑内置 [`classify`]（行为不变），再跑 `external` 前缀匹配：
/// 外部红线只能**新增**拒绝，不能放宽内置红线。`external` 元素为已展开的
/// 绝对路径（反斜杠），比较大小写不敏感，要求路径等于该前缀或以 `\` 延伸。
/// 外部命中统一归为 [`DenialReason::ExternalRedline`]，不再混入内置系统路径原因。
pub fn classify_with_external(p: &NormalizedPath, external: &[String]) -> Result<(), DenialReason> {
    classify(p)?;
    let lower = p.normalized().to_lowercase();
    for ext in external {
        let ext_lower = ext.to_lowercase();
        if lower == ext_lower || lower.starts_with(&format!("{ext_lower}\\")) {
            return Err(DenialReason::ExternalRedline);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execute::normalize::normalize;

    fn classify_of(raw: &str) -> Result<(), DenialReason> {
        classify(&normalize(raw).unwrap())
    }

    #[test]
    fn personal_dirs_are_blocked() {
        assert_eq!(
            classify_of(r"C:\Users\alice\Desktop\a.docx"),
            Err(builtin(BuiltinRedlineReason::L3PersonalDir))
        );
        assert_eq!(
            classify_of(r"D:\Users\bob\Downloads\a.exe"),
            Err(builtin(BuiltinRedlineReason::L3PersonalDir))
        );
    }

    #[test]
    fn system_paths_are_blocked() {
        assert_eq!(
            classify_of(r"C:\Windows\System32\kernel32.dll"),
            Err(builtin(BuiltinRedlineReason::L3SystemPath))
        );
        assert_eq!(
            classify_of(r"C:\pagefile.sys"),
            Err(builtin(BuiltinRedlineReason::L3SystemPath))
        );
    }

    #[test]
    fn cache_dir_is_allowed() {
        assert!(classify_of(r"C:\Windows\Temp\update.log").is_ok());
    }

    #[test]
    fn resetbase_action_is_blocked() {
        assert_eq!(
            check_action("dism /ResetBase"),
            Err(builtin(BuiltinRedlineReason::L3ReservedAction))
        );
        assert!(check_action("dism /cleanup-image").is_ok());
    }

    // ===== task-086 5.4：UNC 仍受内置红线保护 =====

    #[test]
    fn unc_personal_dirs_are_blocked() {
        assert_eq!(
            classify_of(r"\\nas\backup\Users\alice\Desktop\a.docx"),
            Err(builtin(BuiltinRedlineReason::L3PersonalDir))
        );
        assert_eq!(
            classify_of(r"\\nas\backup\Users\alice\Downloads\a.exe"),
            Err(builtin(BuiltinRedlineReason::L3PersonalDir))
        );
    }

    #[test]
    fn unc_system_paths_and_browser_files_are_blocked() {
        assert_eq!(
            classify_of(r"\\nas\backup\Windows\System32\kernel32.dll"),
            Err(builtin(BuiltinRedlineReason::L3SystemPath))
        );
        assert_eq!(
            classify_of(r"\\nas\backup\profiles\Bookmarks"),
            Err(builtin(BuiltinRedlineReason::L3BrowserSensitive))
        );
    }

    #[test]
    fn unc_plain_cache_dir_is_allowed() {
        assert!(classify_of(r"\\nas\backup\Games\cache\a.bin").is_ok());
    }

    // ===== issue #52：OneDrive / Known Folder 重定向个人目录 =====

    #[test]
    fn onedrive_personal_dirs_are_blocked() {
        for raw in [
            r"C:\Users\alice\OneDrive\Desktop\a.docx",
            r"C:\Users\alice\OneDrive\Documents\tax.pdf",
            r"C:\Users\alice\OneDrive\Downloads\setup.exe",
            r"C:\Users\alice\OneDrive - Contoso\Documents\tax.pdf",
            r"C:\Users\alice\OneDrive - Contoso\Pictures\Photo.jpg",
            r"C:\Users\alice\OneDrive\secret.docx",
            r"D:\OneDrive\Desktop\a.docx",
            r"D:\OneDrive - Contoso\Documents\tax.pdf",
            r"\\nas\backup\Users\alice\OneDrive\Desktop\a.docx",
            r"\\nas\backup\Users\alice\OneDrive - Contoso\Documents\tax.pdf",
        ] {
            assert_eq!(
                classify_of(raw),
                Err(builtin(BuiltinRedlineReason::L3PersonalDir)),
                "OneDrive 重定向路径必须命中 L3: {raw}"
            );
        }
    }

    #[test]
    fn onedrive_chinese_aliases_are_blocked() {
        for raw in [
            r"C:\Users\alice\OneDrive\桌面\a.docx",
            r"C:\Users\alice\OneDrive\文档\tax.pdf",
            r"C:\Users\alice\OneDrive - 组织\文档\tax.pdf",
            r"D:\OneDrive\下载\a.exe",
            r"D:\OneDrive - 组织\文档",
        ] {
            assert_eq!(
                classify_of(raw),
                Err(builtin(BuiltinRedlineReason::L3PersonalDir)),
                "OneDrive 中文别名路径必须命中 L3: {raw}"
            );
        }
    }

    #[test]
    fn onedrive_83_short_names_are_blocked() {
        for raw in [
            r"C:\Users\alice\ONEDRI~1\Desktop\a.docx",
            r"C:\Users\alice\ONEDRI~2\Documents\tax.pdf",
            r"C:\Users\alice\OneDrive\DOCUME~1\tax.pdf",
            r"C:\Users\alice\DOCUME~1\tax.pdf",
            r"D:\ONEDRI~1\DOWNLO~1\a.exe",
        ] {
            assert_eq!(
                classify_of(raw),
                Err(builtin(BuiltinRedlineReason::L3PersonalDir)),
                "8.3 短名重定向路径必须命中 L3: {raw}"
            );
        }
    }

    #[test]
    fn onedrive_and_user_caches_are_allowed() {
        for raw in [
            r"C:\Users\alice\AppData\Local\Temp\foo.tmp",
            r"C:\Users\alice\AppData\Local\Microsoft\OneDrive\cache\data.bin",
            r"C:\Users\alice\AppData\Local\Microsoft\OneDrive\settings\Personal\Global.ini",
            r"C:\Users\alice\AppData\Local\npm-cache\_cacache\index-v5\abc",
            r"D:\Games\cache\OneDriveCache\a.bin",
        ] {
            assert!(
                classify_of(raw).is_ok(),
                "合法缓存目录不应被误判为个人目录: {raw}"
            );
        }
    }

    #[test]
    fn known_folder_redirections_are_blocked_without_users_layout() {
        let roots = vec![
            r"d:\desktop\desktop".to_string(),
            r"d:\desktop\文档".to_string(),
            r"d:\新建文件夹\onedrive".to_string(),
        ];
        for raw in [
            r"D:\Desktop\Desktop\a.docx",
            r"D:\Desktop\文档\tax.pdf",
            r"D:\新建文件夹\OneDrive\file.docx",
            r"D:\新建文件夹\OneDrive\Desktop\a.docx",
        ] {
            assert_eq!(
                classify_with_roots(&normalize(raw).unwrap(), &roots),
                Err(builtin(BuiltinRedlineReason::L3PersonalDir)),
                "Known Folder 重定向路径必须命中 L3: {raw}"
            );
        }
        for raw in [
            r"D:\Desktop\DesktopCache\a.bin",
            r"D:\Desktop\文档备份\a.bin",
            r"D:\新建文件夹\OneDriveBackup\a.bin",
            r"C:\Users\alice\AppData\Local\Temp\foo.tmp",
        ] {
            assert!(
                classify_with_roots(&normalize(raw).unwrap(), &roots).is_ok(),
                "仅前缀相同 / 合法缓存不应被误判: {raw}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_known_folders_are_resolved_and_blocked() {
        let roots = known_personal_roots();
        assert!(
            !roots.is_empty(),
            "SHGetKnownFolderPath 应至少解析出一个个人目录根"
        );
        for root in roots {
            let child = format!(r"{root}\probe.tmp");
            assert_eq!(
                classify_of(&child),
                Err(builtin(BuiltinRedlineReason::L3PersonalDir)),
                "Known Folder 根下的路径必须命中 L3: {child}"
            );
        }
    }
}
