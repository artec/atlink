//! 0.2.x 根目录迁移到 0.3.0 `instances/<instanceKey>/` 布局。
//!
//! 默认只读预览。旧进程未确认退出时拒绝热搬迁。不把根 `identity.json` 复制进多个实例。

mod apply;
mod cli;
mod error;
mod inventory;
mod journal;
mod ownership;
mod preflight;
mod preview;
mod sqlite;
mod switch;

pub use apply::{
    FaultInject, MigrateOptions, MigrateOutcome, apply_migrate, refuse_snapshot_overwrite,
    restore_original, resume_migrate,
};
pub use cli::run_cli;
pub use error::{MigrateError, Result};
pub use journal::{MigrateJournal, MigrateStage, load_journal};
pub use preview::{PreviewReport, preview_migrate};
pub use sqlite::snapshot_ledger;
