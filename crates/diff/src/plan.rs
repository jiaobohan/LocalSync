//! 动作矩阵（`doc/StateMachine.md` 第三节）。
//!
//! 严格与宽松的差异**只在"本机有、源端无"**：严格删除（先入回收站），宽松保留。
//! 其余动作完全相同。冲突未决策时不覆盖，落为待定。

use localsync_proto::SyncMode;

use crate::{ChangeSide, DiffClass};

/// 冲突三选项（`doc/StateMachine.md` 第四节）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConflictChoice {
    /// 保留对方：本机旧版先入回收站，再拉取源端版本。
    KeepRemote,
    /// 两边都留：本机版本移入 `.localsync/conflicts/`，再拉取源端版本。
    KeepBoth,
    /// 保留本地：跳过拉取并标为待定。
    KeepLocal,
}

/// 一条差异要执行的动作。
///
/// `Pull*` 只声明意图，落盘、回收站与校验由 `engine` 执行；`diff` 不碰文件系统。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// 一致，跳过。
    Skip,
    /// 源端有、本机无：拉取。
    Pull,
    /// 严格模式：本机独有，移入回收站。
    TrashLocal,
    /// 宽松模式：本机独有，保留。
    KeepLocal,
    /// 本机旧版先入回收站，再拉取源端版本（单方修改或 `KeepRemote`）。
    PullOverwrite,
    /// 本机版本移入 `.localsync/conflicts/` 后拉取源端版本（`KeepBoth`）。
    PullAfterArchivingLocal,
    /// 冲突未决策：不覆盖、不改基线，会话结论计入待定。
    Conflict,
    /// `KeepLocal`：跳过并写 `sync_state.status = 1`。
    MarkPending,
    /// 折叠碰撞：跳过本轮回合并上报 `Fault`。
    SkipCollision,
}

impl Action {
    /// 是否需要访问文件系统（拉取 / 移动 / 删除）。
    #[must_use]
    pub const fn is_effect(self) -> bool {
        matches!(
            self,
            Self::Pull | Self::TrashLocal | Self::PullOverwrite | Self::PullAfterArchivingLocal
        )
    }

    /// 是否会让本机会话结论变为"未完全一致"。
    #[must_use]
    pub const fn is_pending(self) -> bool {
        matches!(self, Self::Conflict | Self::MarkPending)
    }

    /// 是否删除本机条目（严格模式唯一会删数据的动作）。
    #[must_use]
    pub const fn deletes_local(self) -> bool {
        matches!(self, Self::TrashLocal)
    }

    /// 覆盖前是否必须先把本机旧版放进回收站。
    #[must_use]
    pub const fn archives_before_overwrite(self) -> bool {
        matches!(self, Self::PullOverwrite | Self::PullAfterArchivingLocal)
    }
}

/// 按差异类、模式与冲突选择给出动作。
///
/// 未提供 `choice` 的冲突返回 [`Action::Conflict`]：不默认覆盖，由 `engine`
/// 决定是询问用户还是按待定收尾。
#[must_use]
pub fn plan(class: DiffClass, mode: SyncMode, choice: Option<ConflictChoice>) -> Action {
    match class {
        DiffClass::Same => Action::Skip,
        DiffClass::RemoteOnly => Action::Pull,
        DiffClass::LocalOnly => match mode {
            SyncMode::Strict => Action::TrashLocal,
            SyncMode::Loose => Action::KeepLocal,
        },
        DiffClass::Different(side) => match side {
            ChangeSide::RemoteChanged | ChangeSide::LocalChanged => Action::PullOverwrite,
            ChangeSide::Both => match choice {
                None => Action::Conflict,
                Some(ConflictChoice::KeepRemote) => Action::PullOverwrite,
                Some(ConflictChoice::KeepBoth) => Action::PullAfterArchivingLocal,
                Some(ConflictChoice::KeepLocal) => Action::MarkPending,
            },
        },
        DiffClass::PathCollision => Action::SkipCollision,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn strict_and_loose_differ_only_on_local_only() {
        for side in [
            ChangeSide::RemoteChanged,
            ChangeSide::LocalChanged,
            ChangeSide::Both,
        ] {
            assert_eq!(
                plan(DiffClass::Different(side), SyncMode::Strict, None),
                plan(DiffClass::Different(side), SyncMode::Loose, None)
            );
        }
        assert_eq!(
            plan(DiffClass::LocalOnly, SyncMode::Strict, None),
            Action::TrashLocal
        );
        assert_eq!(
            plan(DiffClass::LocalOnly, SyncMode::Loose, None),
            Action::KeepLocal
        );
    }

    #[test]
    fn unresolved_conflict_never_overwrites() {
        let action = plan(
            DiffClass::Different(ChangeSide::Both),
            SyncMode::Loose,
            None,
        );
        assert_eq!(action, Action::Conflict);
        assert!(!action.is_effect());
        assert!(action.is_pending());
    }

    #[test]
    fn every_effect_action_that_overwrites_archives_first() {
        assert!(Action::PullOverwrite.archives_before_overwrite());
        assert!(!Action::Pull.archives_before_overwrite());
        assert!(Action::TrashLocal.deletes_local());
    }
}
