//! C-Disk Cleaner 引擎核心库（M0 空 crate 占位）。
//!
//! 本任务（task-001）只放一个占位函数冒烟通过即可；
//! task-002 起在此依次落地 `db/`、`execute/`、`grade/` 等子模块，
//! 本文件保持最小，不预建任何子模块目录，避免与后续任务抢写锁。

/// 占位入口：供 Tauri 壳的 `ping` 命令回连验证 workspace 链接是否正常。
pub fn hello_engine() -> &'static str {
    "engine"
}

/// 公共数据层：SQLite 连接入口与 schema 迁移（task-002）。
pub mod db;

/// 审计日志只读查询（task-024，M1-F 报表基础）。
pub mod audit_log;

/// 执行引擎：删除唯一入口与 L3 红线白名单匹配器（task-003）。
pub mod execute;

/// IPC 网关：统一信封、命令纯逻辑、进度事件通道（task-004）。
pub mod ipc;

/// 规则库：静态 JSON 模型、环境变量白名单展开、SHA-256 校验加载（task-005）。
pub mod rules;

/// 扫描子系统：消费 ps1 NDJSON 行协议，spawn 子进程、写 cleanup_item、emit 进度（task-012）。
pub mod scan;

/// 用户偏好（task-057）：复用 settings 表存 auto_restart_on_close 等开关。
pub mod prefs;

/// 通知中心历史（task-086 5.8）：系统 toast 之外的应用内可回看记录。
pub mod notification_history;

/// Windows 右键菜单集成 + 单目录一次性扫描（task-086 5.7）。
pub mod context_menu;

/// 清理报告导出 + 磁盘空间查询（task-063）。
pub mod report;

/// 提权 exe 的主进程侧封装（task-062）：`ShellExecuteExW("runas")` + 等退出 + 读结果。
pub mod elevation;

/// 系统还原点统一策略与「保留最新一个」约束（issue #58）。
pub mod restore;

/// 转发 rusqlite（task-084 B1）：Tauri 壳层不直接依赖 rusqlite，但 auto_scan
/// 的自动清理要按 session 查 L1 项。把 `params!` 等宏经 engine 转发出去，
/// 壳层用 `engine::rusqlite::params!`，避免在 app Cargo.toml 再加一个直接依赖。
pub use rusqlite;
