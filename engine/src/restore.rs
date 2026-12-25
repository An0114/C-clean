//! 系统还原点统一策略（issue #58）。
//!
//! 本模块不直接调用 Windows 还原点 API，只承载三类可单测的纯逻辑：
//! 1. 何时需要创建还原点（L2+ 清理项 / 注册表 Run 删除 / WinSxS 清理 / 自动清理）
//!    以及用户开关；
//! 2. 创建成功后的结果元数据（名称 + 序号）；
//! 3. 「至少保留最新一个」的枚举/删除策略与可注入 deleter 的受校验执行函数。
//!
//! 真正的创建走 [`crate::elevation::ensure_restore_point`]，由提权 exe 的
//! 白名单命令完成；删除策略不新增 WMI / SRRemoveRestorePoint 或提权命令。

use std::fmt;

/// 风险等级是否达到还原点触发阈值（L2 及以上）。
///
/// 清理项表只允许 L0/L1/L2，但这里同时接受 L3，避免未来数据源变化时
/// 「L3 反而不触发」的语义倒挂。
pub fn risk_level_requires_restore_point(risk_level: &str) -> bool {
    matches!(risk_level.trim().to_ascii_uppercase().as_str(), "L2" | "L3")
}

/// 触发创建系统还原点的操作类型。
///
/// 所有清理路径都先构造它，再交给 [`decide_restore_point`]，避免某条路径
/// 自行写一套 `risk_level == "L2"` 判断而漏掉注册表 / WinSxS。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestorePointTrigger {
    /// 文件清理：仅当选中项包含 L2 及以上风险时才触发。
    CleanupItems { has_l2_or_above: bool },
    /// 删除注册表 Run 启动项。
    RegistryDelete,
    /// WinSxS 组件存储清理。
    WinsxsCleanup,
    /// 后台自动清理（既有行为为自动清理前建点）。
    AutoClean,
}

impl RestorePointTrigger {
    pub fn cleanup_items(has_l2_or_above: bool) -> Self {
        Self::CleanupItems { has_l2_or_above }
    }

    /// 该操作本身是否要求还原点（不考虑用户开关）。
    pub fn requires_restore_point(self) -> bool {
        match self {
            Self::CleanupItems { has_l2_or_above } => has_l2_or_above,
            Self::RegistryDelete | Self::WinsxsCleanup | Self::AutoClean => true,
        }
    }
}

/// 统一判定结果，调用方可据此区分「未命中触发范围」与「用户关闭」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestorePointDecision {
    Create,
    SkipNoTrigger,
    SkipByPreference,
}

/// 唯一入口：开关 + 触发类型 → 是否创建还原点。
///
/// 开关关闭时一律不建；开关开启时，仅当操作命中触发范围才建。
/// `CleanupItems { has_l2_or_above: false }` 不会触发，避免每次清 L1 都弹 UAC。
pub fn decide_restore_point(
    preference_enabled: bool,
    trigger: RestorePointTrigger,
) -> RestorePointDecision {
    if !preference_enabled {
        return RestorePointDecision::SkipByPreference;
    }
    if trigger.requires_restore_point() {
        RestorePointDecision::Create
    } else {
        RestorePointDecision::SkipNoTrigger
    }
}

/// 创建成功后的还原点元数据（名称 + 系统分配序号）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestorePointInfo {
    pub name: String,
    pub sequence: i64,
}

// ===================== 保留最新一个 / 禁止批量删除全部 =====================

/// 无论枚举/清理多少还原点，至少保留最新一个。
pub const MIN_RESTORE_POINTS_TO_KEEP: usize = 1;

/// 枚举得到的系统还原点。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestorePoint {
    /// 系统分配的序号（唯一标识）。
    pub sequence: i64,
    /// 显示名称。
    pub name: String,
    /// 创建时间（unix 秒）；同时间按 sequence 打破平局。
    #[serde(default)]
    pub created_at: i64,
}

/// 策略/执行错误。所有文案都直接面向用户，保持可读。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreRetentionError {
    EmptyInventory,
    NothingSelected,
    DuplicateSequence {
        sequence: i64,
    },
    UnknownSequence {
        sequence: i64,
    },
    OnlyOneRemaining {
        sequence: i64,
        name: String,
    },
    WouldDeleteAll {
        total: usize,
        requested: usize,
    },
    LatestProtected {
        sequence: i64,
        name: String,
    },
    DeletionFailed {
        sequence: i64,
        name: String,
        reason: String,
    },
}

impl fmt::Display for RestoreRetentionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyInventory => write!(f, "未找到任何系统还原点，无需清理"),
            Self::NothingSelected => write!(f, "未选择任何系统还原点，已拒绝删除"),
            Self::DuplicateSequence { sequence } => {
                write!(f, "还原点序号 #{sequence} 重复出现，已拒绝执行")
            }
            Self::UnknownSequence { sequence } => {
                write!(f, "还原点序号 #{sequence} 不存在，已拒绝执行")
            }
            Self::OnlyOneRemaining { sequence, name } => write!(
                f,
                "系统中只剩一个还原点 #{sequence}（{name}），必须至少保留最新一个，已拒绝删除"
            ),
            Self::WouldDeleteAll { total, requested } => write!(
                f,
                "本次将删除全部 {requested}/{total} 个还原点，禁止批量删除全部，至少需要保留最新一个"
            ),
            Self::LatestProtected { sequence, name } => {
                write!(f, "最新还原点 #{sequence}（{name}）受保护，不能选中删除")
            }
            Self::DeletionFailed {
                sequence,
                name,
                reason,
            } => write!(f, "删除还原点 #{sequence}（{name}）失败：{reason}"),
        }
    }
}

impl std::error::Error for RestoreRetentionError {}

/// 找到「最新一个」还原点：优先 created_at 最大，其次 sequence 最大。
pub fn latest_restore_point(points: &[RestorePoint]) -> Option<&RestorePoint> {
    points.iter().max_by_key(|p| (p.created_at, p.sequence))
}

fn validate_requested_sequences(requested: &[i64]) -> Result<(), RestoreRetentionError> {
    if requested.is_empty() {
        return Err(RestoreRetentionError::NothingSelected);
    }
    let mut sorted = requested.to_vec();
    sorted.sort_unstable();
    for pair in sorted.windows(2) {
        if pair[0] == pair[1] {
            return Err(RestoreRetentionError::DuplicateSequence { sequence: pair[0] });
        }
    }
    Ok(())
}

/// 校验并计算本次允许删除的还原点集合。
///
/// 顺序：
/// 1. 枚举为空 / 未选任何项 / 重复序号 / 未知序号 → 拒绝；
/// 2. 只剩一个且被选中 → 拒绝；
/// 3. 选中数量等于全部 → 拒绝（禁止批量删除全部）；
/// 4. 选中最新一个 → 拒绝（最新一个永不被删除）；
/// 5. 仅返回通过校验的旧还原点，保持枚举顺序。
pub fn plan_restore_point_deletion(
    all: &[RestorePoint],
    requested_sequences: &[i64],
) -> Result<Vec<RestorePoint>, RestoreRetentionError> {
    if all.is_empty() {
        return Err(RestoreRetentionError::EmptyInventory);
    }
    validate_requested_sequences(requested_sequences)?;

    for &seq in requested_sequences {
        if !all.iter().any(|p| p.sequence == seq) {
            return Err(RestoreRetentionError::UnknownSequence { sequence: seq });
        }
    }

    if all.len() <= MIN_RESTORE_POINTS_TO_KEEP {
        let only = &all[0];
        return Err(RestoreRetentionError::OnlyOneRemaining {
            sequence: only.sequence,
            name: only.name.clone(),
        });
    }

    if requested_sequences.len() >= all.len() {
        return Err(RestoreRetentionError::WouldDeleteAll {
            total: all.len(),
            requested: requested_sequences.len(),
        });
    }

    let latest = latest_restore_point(all).expect("all is non-empty");
    if requested_sequences.contains(&latest.sequence) {
        return Err(RestoreRetentionError::LatestProtected {
            sequence: latest.sequence,
            name: latest.name.clone(),
        });
    }

    if all.len().saturating_sub(requested_sequences.len()) < MIN_RESTORE_POINTS_TO_KEEP {
        return Err(RestoreRetentionError::WouldDeleteAll {
            total: all.len(),
            requested: requested_sequences.len(),
        });
    }

    let requested = requested_sequences
        .iter()
        .copied()
        .collect::<std::collections::HashSet<_>>();
    Ok(all
        .iter()
        .filter(|p| requested.contains(&p.sequence))
        .cloned()
        .collect())
}

/// 受校验的删除执行：先完整校验，再只对通过校验的旧还原点调用 deleter。
///
/// 任何校验失败都**不会**调用 deleter（包括只剩一个、批量等于全部、选中最新、
/// 未知/重复序号）；删除过程中若某条失败会立即返回
/// [`RestoreRetentionError::DeletionFailed`]，已执行的删除由调用方按错误信息审计/提示。
pub fn delete_restore_points_with<F>(
    all: &[RestorePoint],
    requested_sequences: &[i64],
    mut deleter: F,
) -> Result<Vec<RestorePoint>, RestoreRetentionError>
where
    F: FnMut(&RestorePoint) -> Result<(), String>,
{
    let planned = plan_restore_point_deletion(all, requested_sequences)?;
    let mut deleted = Vec::with_capacity(planned.len());
    for point in planned {
        if let Err(reason) = deleter(&point) {
            return Err(RestoreRetentionError::DeletionFailed {
                sequence: point.sequence,
                name: point.name,
                reason,
            });
        }
        deleted.push(point);
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rp(sequence: i64, name: &str, created_at: i64) -> RestorePoint {
        RestorePoint {
            sequence,
            name: name.to_string(),
            created_at,
        }
    }

    fn three() -> Vec<RestorePoint> {
        vec![
            rp(10, "oldest", 1_700_000_000),
            rp(20, "middle", 1_700_000_100),
            rp(30, "latest", 1_700_000_200),
        ]
    }

    #[test]
    fn risk_threshold_is_l2_and_above() {
        assert!(!risk_level_requires_restore_point("L0"));
        assert!(!risk_level_requires_restore_point("L1"));
        assert!(risk_level_requires_restore_point("L2"));
        assert!(risk_level_requires_restore_point(" l2 "));
        assert!(risk_level_requires_restore_point("L3"));
    }

    #[test]
    fn unified_decision_covers_all_trigger_paths_and_preference() {
        assert_eq!(
            decide_restore_point(true, RestorePointTrigger::cleanup_items(true)),
            RestorePointDecision::Create
        );
        assert_eq!(
            decide_restore_point(true, RestorePointTrigger::cleanup_items(false)),
            RestorePointDecision::SkipNoTrigger
        );
        for trigger in [
            RestorePointTrigger::RegistryDelete,
            RestorePointTrigger::WinsxsCleanup,
            RestorePointTrigger::AutoClean,
        ] {
            assert_eq!(
                decide_restore_point(true, trigger),
                RestorePointDecision::Create,
                "{trigger:?} 开启开关时必须触发"
            );
            assert_eq!(
                decide_restore_point(false, trigger),
                RestorePointDecision::SkipByPreference,
                "{trigger:?} 关闭开关时必须跳过"
            );
        }
    }

    #[test]
    fn latest_uses_created_at_then_sequence() {
        let points = three();
        assert_eq!(latest_restore_point(&points).unwrap().sequence, 30);
        let tied = vec![rp(5, "a", 100), rp(9, "b", 100), rp(7, "c", 99)];
        assert_eq!(latest_restore_point(&tied).unwrap().sequence, 9);
        assert!(latest_restore_point(&[]).is_none());
    }

    #[test]
    fn refuses_when_only_one_restore_point_remains_and_deleter_never_called() {
        let points = vec![rp(42, "only", 1_700_000_000)];
        let mut calls = 0;
        let err = delete_restore_points_with(&points, &[42], |_| {
            calls += 1;
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(
            err,
            RestoreRetentionError::OnlyOneRemaining { .. }
        ));
        assert!(err.to_string().contains("只剩一个"));
        assert!(err.to_string().contains("至少保留最新一个"));
        assert_eq!(calls, 0, "校验失败时绝不能调用 deleter");
    }

    #[test]
    fn refuses_deleting_all_restore_points() {
        let points = three();
        let mut calls = 0;
        let err = delete_restore_points_with(&points, &[10, 20, 30], |_| {
            calls += 1;
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, RestoreRetentionError::WouldDeleteAll { .. }));
        assert!(err.to_string().contains("禁止批量删除全部"));
        assert_eq!(calls, 0);
    }

    #[test]
    fn refuses_selecting_latest_even_with_older_points() {
        let points = three();
        let mut calls = 0;
        let err = delete_restore_points_with(&points, &[10, 30], |_| {
            calls += 1;
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, RestoreRetentionError::LatestProtected { .. }));
        assert!(err.to_string().contains("最新还原点 #30"));
        assert_eq!(calls, 0);
    }

    #[test]
    fn rejects_unknown_and_duplicate_sequence_without_calling_deleter() {
        let points = three();
        let mut calls = 0;
        let unknown = delete_restore_points_with(&points, &[10, 999], |_| {
            calls += 1;
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(
            unknown,
            RestoreRetentionError::UnknownSequence { sequence: 999 }
        ));
        assert!(unknown.to_string().contains("#999"));

        let duplicate = delete_restore_points_with(&points, &[10, 10], |_| {
            calls += 1;
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(
            duplicate,
            RestoreRetentionError::DuplicateSequence { sequence: 10 }
        ));
        assert!(duplicate.to_string().contains("重复"));
        assert_eq!(calls, 0);
    }

    #[test]
    fn only_validated_older_points_reach_deleter_and_latest_remains() {
        let points = three();
        let mut deleted = Vec::new();
        let result = delete_restore_points_with(&points, &[10, 20], |p| {
            deleted.push(p.sequence);
            Ok(())
        })
        .unwrap();
        assert_eq!(deleted, vec![10, 20]);
        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|p| p.sequence != 30));
        assert!(points.iter().any(|p| p.sequence == 30));
    }

    #[test]
    fn deletion_failure_is_readable_and_stops() {
        let points = three();
        let mut deleted = Vec::new();
        let err = delete_restore_points_with(&points, &[10, 20], |p| {
            if p.sequence == 20 {
                return Err("拒绝访问".to_string());
            }
            deleted.push(p.sequence);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(deleted, vec![10]);
        assert!(matches!(
            err,
            RestoreRetentionError::DeletionFailed { sequence: 20, .. }
        ));
        assert!(err.to_string().contains("删除还原点 #20"));
        assert!(err.to_string().contains("拒绝访问"));
    }

    #[test]
    fn empty_inventory_or_selection_is_rejected() {
        assert_eq!(
            plan_restore_point_deletion(&[], &[1]),
            Err(RestoreRetentionError::EmptyInventory)
        );
        assert_eq!(
            plan_restore_point_deletion(&three(), &[]),
            Err(RestoreRetentionError::NothingSelected)
        );
    }
}
