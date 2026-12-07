//! 会话保留任务（ADR-061）。
//!
//! 两级治理，都是「先软后硬」：
//!
//! 1. **归档**：最后活动早于 `storage.session_archive_after_days`（默认 90 天）
//!    的主会话 → 写入 `session_meta.archived_at`，从主列表消失、数据完整保留；
//! 2. **删除**：归档早于 `storage.session_delete_after_days`（默认 180 天）的
//!    会话 → 消息链 + FTS 物理删除（**不可逆**）。
//!
//! ## 为什么分两级而不是「未活动 N 天直接删」
//!
//! 删除是唯一不可逆的动作，中间必须有一个人能找回的窗口。归档就是那个窗口：
//! 用户在「已归档」里看得到它、能取消归档；只有 180 天没人认领的会话才真的
//! 清掉。两级阈值由用户配置（[`StorageConfig::session_archive_after_days`] /
//! [`StorageConfig::session_delete_after_days`]），`validate` 保证删除阈值大于
//! 归档阈值——否则归档窗口为 0，等于直接删。
//!
//! ## `auto_cleanup = false` 时两级都不做
//!
//! 这个开关是用户对「自动清理我的数据」的总否决，不该按任务分别解释。
//! 任务报 `skipped`（而不是失败）：用户关掉了它，不是系统出错。
//!
//! ## 删除时连带清快照
//!
//! 会话快照目录（`{data_dir}/snapshots/{session_id}`，ADR-006 例外）不随
//! `session_messages` 级联消失——会话删了而快照目录还在，其引用的对象会被
//! 快照 GC 视为可达、磁盘单调增长。任务因此注入 [`SnapshotManager`] 并在每个
//! 会话删除后 `remove_session`；清理失败只告警（权威数据已删，残留对象由
//! 快照 GC 的孤儿清扫兜底）。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;

use tianyan::common::error::TianyanError;
use tianyan::config::StorageConfig;
use tianyan::scheduler::{TaskContext, TaskHandler, TaskResult};
use tianyan::session::SessionManager;
use tianyan::snapshot::SnapshotManager;

/// 会话保留任务：长期未活动 → 归档；归档过期 → 物理删除。
pub struct SessionRetentionTask {
    /// 会话管理器（归档 / 清理的唯一入口；`PersistentSessionManager` 写权威存储）。
    session_manager: Arc<dyn SessionManager>,
    /// 快照管理器（`None` = 未配置工作区，无需清理快照目录）。
    snapshot_manager: Option<Arc<SnapshotManager>>,
    /// 是否启用自动清理（`storage.auto_cleanup`；总开关）。
    auto_cleanup: bool,
    /// 未活动归档阈值（天；0 = 不自动归档）。
    archive_after_days: u32,
    /// 归档后删除阈值（天；0 = 永不删除）。
    delete_after_days: u32,
}

impl SessionRetentionTask {
    /// 创建会话保留任务。
    pub fn new(
        session_manager: Arc<dyn SessionManager>,
        snapshot_manager: Option<Arc<SnapshotManager>>,
        config: &StorageConfig,
    ) -> Self {
        Self {
            session_manager,
            snapshot_manager,
            auto_cleanup: config.auto_cleanup,
            archive_after_days: config.session_archive_after_days,
            delete_after_days: config.session_delete_after_days,
        }
    }

    /// `days` 天前的时间戳（epoch 毫秒；与会话表的时间列同单位）。
    fn cutoff_ms(days: u32) -> i64 {
        let back = Duration::from_secs(u64::from(days) * 86_400);
        Utc::now().timestamp_millis() - back.as_millis() as i64
    }
}

#[async_trait]
impl TaskHandler for SessionRetentionTask {
    async fn execute(&self, _ctx: &TaskContext) -> TaskResult {
        if !self.auto_cleanup {
            return TaskResult::skipped("auto_cleanup 已关闭（用户关闭了自动清理）");
        }

        // 运行期防御：`StorageConfig::validate` 会拒绝「删除阈值 ≤ 归档阈值」，
        // 但用户手改 TOML 可以绕过 HTTP 校验。这里直接判并跳过——「一归档就删」
        // 等于没有软删除窗口，宁可这一轮什么都不做，也不要把归档变成删除。
        if self.delete_after_days > 0 && self.delete_after_days <= self.archive_after_days {
            tracing::warn!(
                archive_days = self.archive_after_days,
                delete_days = self.delete_after_days,
                "会话保留：删除阈值不大于归档阈值，本轮跳过（归档窗口为 0）"
            );
            return TaskResult::skipped(format!(
                "配置异常：删除阈值（{} 天）不大于归档阈值（{} 天）",
                self.delete_after_days, self.archive_after_days
            ));
        }

        // ── 归档（软删除）───────────────────────────────────────────
        let mut archived = 0usize;
        if self.archive_after_days > 0 {
            let cutoff = Self::cutoff_ms(self.archive_after_days);
            match self.session_manager.archive_idle_sessions(cutoff).await {
                Ok(ids) => {
                    archived = ids.len();
                    if archived > 0 {
                        tracing::info!(
                            count = archived,
                            days = self.archive_after_days,
                            "会话保留：已归档长期未活动的会话"
                        );
                    }
                }
                Err(e) => {
                    return TaskResult::failed(TianyanError::Custom(format!(
                        "session_retention: 归档失败：{e}"
                    )))
                }
            }
        }

        // ── 删除（不可逆）───────────────────────────────────────────
        let mut purged = 0usize;
        if self.delete_after_days > 0 {
            let cutoff = Self::cutoff_ms(self.delete_after_days);
            match self.session_manager.purge_archived_sessions(cutoff).await {
                Ok(ids) => {
                    purged = ids.len();
                    for id in &ids {
                        // 快照目录不随消息级联消失（独立文件存储）：不显式清理
                        // 会让对象被 GC 判为可达，磁盘单调增长。
                        if let Some(sm) = &self.snapshot_manager {
                            if let Err(e) = sm.remove_session(id).await {
                                tracing::warn!(
                                    session = %id,
                                    error = %e,
                                    "会话保留：删除后快照清理失败（对象由快照 GC 兜底）"
                                );
                            }
                        }
                    }
                    if purged > 0 {
                        tracing::info!(
                            count = purged,
                            days = self.delete_after_days,
                            "会话保留：已物理删除过期归档会话"
                        );
                    }
                }
                Err(e) => {
                    return TaskResult::failed(TianyanError::Custom(format!(
                        "session_retention: 删除失败：{e}"
                    )))
                }
            }
        }

        if archived == 0 && purged == 0 {
            return TaskResult::skipped("没有需要归档或删除的会话");
        }
        TaskResult::success(archived + purged)
    }

    fn name(&self) -> &str {
        "session_retention"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

    use tianyan::common::types::Message;
    use tianyan::session::{Session, SessionHeader};

    /// 记录调用的会话管理器替身（只关心保留任务会用到的四个能力）。
    struct RecordingManager {
        archive_calls: AtomicUsize,
        purge_calls: AtomicUsize,
        archived_ids: Vec<String>,
        purged_ids: Vec<String>,
    }

    impl RecordingManager {
        fn new(archived_ids: &[&str], purged_ids: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                archive_calls: AtomicUsize::new(0),
                purge_calls: AtomicUsize::new(0),
                archived_ids: archived_ids.iter().map(|s| s.to_string()).collect(),
                purged_ids: purged_ids.iter().map(|s| s.to_string()).collect(),
            })
        }
    }

    #[async_trait]
    impl SessionManager for RecordingManager {
        async fn create_session(&self, _id: &str, _msg: Message) -> tianyan::Result<Session> {
            Err(TianyanError::Custom("未实现".to_string()))
        }
        async fn create_session_with_header(
            &self,
            _id: &str,
            _msg: Message,
            _header: SessionHeader,
        ) -> tianyan::Result<Session> {
            Err(TianyanError::Custom("未实现".to_string()))
        }
        async fn get_session(&self, _id: &str) -> tianyan::Result<Option<Session>> {
            Ok(None)
        }
        async fn list_sessions(&self) -> tianyan::Result<Vec<Session>> {
            Ok(Vec::new())
        }
        async fn archive_idle_sessions(&self, _before_ms: i64) -> tianyan::Result<Vec<String>> {
            self.archive_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.archived_ids.clone())
        }
        async fn purge_archived_sessions(&self, _before_ms: i64) -> tianyan::Result<Vec<String>> {
            self.purge_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.purged_ids.clone())
        }
    }

    fn ctx() -> TaskContext {
        use tianyan::model::ChatService;
        use tianyan::test_utils::{MockChatService, MockVfs};
        use tianyan::vfs::SummaryEngine;

        let vfs = Arc::new(MockVfs::new());
        let chat: Arc<dyn ChatService> = Arc::new(MockChatService::new());
        let summary_engine = Arc::new(SummaryEngine::new(chat, "test-model"));
        let config = Arc::new(tianyan::config::TianyanConfig::default());
        TaskContext::new(vfs, summary_engine, None, config)
    }

    fn config_with(auto_cleanup: bool, archive_days: u32, delete_days: u32) -> StorageConfig {
        StorageConfig {
            auto_cleanup,
            session_archive_after_days: archive_days,
            session_delete_after_days: delete_days,
            ..StorageConfig::default()
        }
    }

    /// `auto_cleanup = false` → 两级都不做，报 skipped（不是失败）。
    #[tokio::test]
    async fn test_disabled_auto_cleanup_skips_everything() {
        let manager = RecordingManager::new(&["s-old"], &["s-ancient"]);
        let task = SessionRetentionTask::new(manager.clone(), None, &config_with(false, 90, 180));
        let result = task.execute(&ctx()).await;

        assert!(result.success, "关闭自动清理不是错误");
        assert!(result.skipped.is_some(), "应报 skipped 说明为何没做事");
        assert_eq!(manager.archive_calls.load(Ordering::SeqCst), 0);
        assert_eq!(manager.purge_calls.load(Ordering::SeqCst), 0);
    }

    /// 归档阈值 0 = 不自动归档；删除阈值 0 = 永不删除。两个 0 都不应调用管理器。
    #[tokio::test]
    async fn test_zero_thresholds_disable_each_stage() {
        let manager = RecordingManager::new(&["a"], &["b"]);
        let task = SessionRetentionTask::new(manager.clone(), None, &config_with(true, 0, 0));
        let result = task.execute(&ctx()).await;

        assert!(result.success);
        assert_eq!(manager.archive_calls.load(Ordering::SeqCst), 0);
        assert_eq!(manager.purge_calls.load(Ordering::SeqCst), 0);
    }

    /// 正常路径：两级各调用一次，`processed` 为两个计数之和。
    #[tokio::test]
    async fn test_archives_and_purges_and_counts() {
        let manager = RecordingManager::new(&["s1", "s2"], &["s3"]);
        let task = SessionRetentionTask::new(manager.clone(), None, &config_with(true, 90, 180));
        let result = task.execute(&ctx()).await;

        assert!(result.success);
        assert_eq!(result.processed_count, 3, "2 归档 + 1 删除");
        assert_eq!(manager.archive_calls.load(Ordering::SeqCst), 1);
        assert_eq!(manager.purge_calls.load(Ordering::SeqCst), 1);
    }

    /// 阈值换算：`archive_after_days = 90` 的 cutoff 必须落在约 90 天前
    /// （容差 1 天，防「天/秒/毫秒」单位写错——那会让任务归档全库或永不归档）。
    #[tokio::test]
    async fn test_cutoff_is_in_the_past_by_the_configured_days() {
        let now = Utc::now().timestamp_millis();
        let ninety = SessionRetentionTask::cutoff_ms(90);
        let days = (now - ninety) as f64 / 86_400_000.0;
        assert!(
            (89.0..=91.0).contains(&days),
            "cutoff 应约为 90 天前，实际 {days} 天"
        );
    }

    /// 归档路径失败 → 任务失败（不静默）；删除阶段不会在归档失败后继续跑。
    #[tokio::test]
    async fn test_archive_error_fails_task() {
        struct FailingManager;
        #[async_trait]
        impl SessionManager for FailingManager {
            async fn create_session(&self, _id: &str, _msg: Message) -> tianyan::Result<Session> {
                Err(TianyanError::Custom("未实现".to_string()))
            }
            async fn create_session_with_header(
                &self,
                _id: &str,
                _msg: Message,
                _header: SessionHeader,
            ) -> tianyan::Result<Session> {
                Err(TianyanError::Custom("未实现".to_string()))
            }
            async fn get_session(&self, _id: &str) -> tianyan::Result<Option<Session>> {
                Ok(None)
            }
            async fn list_sessions(&self) -> tianyan::Result<Vec<Session>> {
                Ok(Vec::new())
            }
            async fn archive_idle_sessions(&self, _before_ms: i64) -> tianyan::Result<Vec<String>> {
                Err(TianyanError::Custom("模拟归档失败".to_string()))
            }
        }

        let task =
            SessionRetentionTask::new(Arc::new(FailingManager), None, &config_with(true, 90, 180));
        let result = task.execute(&ctx()).await;
        assert!(!result.success, "归档失败必须上报失败");
        let err = result.error.map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("归档失败"), "错误消息应说明阶段：{err}");
    }

    /// 手改 TOML 绕过配置校验时（删除阈值 ≤ 归档阈值）→ 本轮直接跳过，
    /// 不能「一归档就被下一轮删掉」。
    #[tokio::test]
    async fn test_misconfigured_thresholds_skip_everything() {
        let manager = RecordingManager::new(&["s1"], &["s2"]);
        // 删除阈值 = 归档阈值：归档窗口为 0
        let task = SessionRetentionTask::new(manager.clone(), None, &config_with(true, 90, 90));
        let result = task.execute(&ctx()).await;

        assert!(result.success, "配置异常是跳过而非失败");
        assert!(
            result
                .skipped
                .as_deref()
                .unwrap_or_default()
                .contains("不大于归档阈值"),
            "应说明跳过原因：{:?}",
            result.skipped
        );
        assert_eq!(manager.archive_calls.load(Ordering::SeqCst), 0);
        assert_eq!(manager.purge_calls.load(Ordering::SeqCst), 0);
    }
}
