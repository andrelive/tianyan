//! 快照垃圾回收任务。
//!
//! 定期调用 [`SnapshotManager::gc`] 清理工作区快照中的孤儿对象
//! （对象级标记-清除 + 孤儿重做缓存清理）。
//! 快照存储独立于 VFS（ADR-006 例外），故依赖通过构造器注入，
//! 而非从 [`TaskContext`] 读取。

use std::sync::Arc;

use async_trait::async_trait;

use tianyan::common::error::TianyanError;
use tianyan::scheduler::{TaskContext, TaskHandler, TaskResult};
use tianyan::snapshot::SnapshotManager;

/// 快照垃圾回收任务。
pub struct SnapshotGcTask {
    /// 快照管理器（必须注入——`TaskContext` 不携带快照依赖）。
    snapshot_manager: Arc<SnapshotManager>,
}

impl SnapshotGcTask {
    /// 创建新的快照垃圾回收任务。
    ///
    /// 快照管理器为强依赖，不提供 `Default`。
    pub fn new(snapshot_manager: Arc<SnapshotManager>) -> Self {
        Self { snapshot_manager }
    }
}

#[async_trait]
impl TaskHandler for SnapshotGcTask {
    async fn execute(&self, _ctx: &TaskContext) -> TaskResult {
        tracing::info!("开始执行快照垃圾回收...");

        match self.snapshot_manager.gc().await {
            Ok(stats) => {
                // 计数的三项都是「真的删掉了文件」的动作：对象、孤儿缓存、过期重做数据、
                // 超龄快照树。漏掉 tree_files_removed 会让 `processed` 少报一截
                // （实测 2026-11-13 一次 GC 删了 523 棵树却没计入）。
                let removed = stats.objects_removed
                    + stats.cache_files_removed
                    + stats.redo_files_removed
                    + stats.tree_files_removed;
                tracing::info!(
                    objects_removed = stats.objects_removed,
                    objects_retained = stats.objects_retained,
                    cache_files_removed = stats.cache_files_removed,
                    redo_files_removed = stats.redo_files_removed,
                    tree_files_removed = stats.tree_files_removed,
                    total_objects = stats.total_objects,
                    "快照垃圾回收完成"
                );
                TaskResult::success(removed)
            }
            Err(e) => {
                tracing::warn!(error = %e, "快照垃圾回收失败");
                TaskResult::failed(TianyanError::Custom(format!(
                    "scheduler: snapshot_gc: {}",
                    e
                )))
            }
        }
    }

    fn name(&self) -> &str {
        "snapshot_gc"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    use tianyan::model::ChatService;
    use tianyan::test_utils::{MockChatService, MockVfs};
    use tianyan::vfs::SummaryEngine;

    /// 构造快照 GC 测试上下文（MockVfs + mock 服务；任务本身不读取上下文）。
    fn make_context(vfs: Arc<MockVfs>) -> TaskContext {
        let chat: Arc<dyn ChatService> = Arc::new(MockChatService::new());
        let summary_engine = Arc::new(SummaryEngine::new(chat.clone(), "test-model"));
        let config = Arc::new(tianyan::config::TianyanConfig::default());
        TaskContext::new(vfs, summary_engine, None, config)
    }

    /// 构造隔离的 SnapshotManager（临时目录，模式同 `snapshot::tests::setup`）。
    fn make_manager() -> (tempfile::TempDir, Arc<SnapshotManager>) {
        let dir = tempdir().unwrap();
        let workdir = dir.path().join("work");
        let snap_root = dir.path().join("snapshots");
        std::fs::create_dir_all(&workdir).unwrap();
        (dir, Arc::new(SnapshotManager::new(snap_root, workdir)))
    }

    fn write(workdir: &std::path::Path, rel: &str, content: &str) {
        let path = workdir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn test_snapshot_gc_task_name() {
        let (_dir, mgr) = make_manager();
        let task = SnapshotGcTask::new(mgr);
        assert_eq!(task.name(), "snapshot_gc");
    }

    #[tokio::test]
    async fn test_snapshot_gc_execute_removes_orphan_objects() {
        let (_dir, mgr) = make_manager();
        write(mgr.workdir(), "keep.txt", "保留内容");
        mgr.capture("s1", "0").await.unwrap();
        write(mgr.workdir(), "drop.txt", "将被丢弃的内容");
        mgr.capture("s2", "0").await.unwrap();

        // 模拟删除会话 s2：整个会话目录被移除 → drop.txt 的对象成为孤儿
        std::fs::remove_dir_all(mgr.root().join("s2")).unwrap();

        let task = SnapshotGcTask::new(mgr);
        let result = task.execute(&make_context(Arc::new(MockVfs::new()))).await;

        assert!(result.success, "GC 应成功");
        assert_eq!(result.processed_count, 1, "应回收 1 个孤儿对象");
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn test_snapshot_gc_execute_removes_orphaned_redo_cache() {
        let (_dir, mgr) = make_manager();
        write(mgr.workdir(), "a.txt", "原始");
        mgr.capture("s1", "0").await.unwrap();

        // 模拟存量泄漏：`redo/` 下留有 tree 的缓存副产物、而 tree 本体已不在
        // （旧版本重做消费 tree 后遗留的常态）。重做子系统已移除，但这类残留
        // 仍需由 GC 兜底清理。
        let redo_dir = mgr.root().join("s1/redo");
        std::fs::create_dir_all(&redo_dir).unwrap();
        std::fs::write(redo_dir.join("tree-msg_0.cache.json"), "{}").unwrap();
        assert!(
            mgr.root().join("s1/redo/tree-msg_0.cache.json").exists(),
            "孤儿重做缓存必须存在"
        );

        let task = SnapshotGcTask::new(mgr);
        let result = task.execute(&make_context(Arc::new(MockVfs::new()))).await;

        assert!(result.success, "GC 应成功");
        assert_eq!(result.processed_count, 1, "应回收 1 个孤儿重做缓存");
    }

    #[tokio::test]
    async fn test_snapshot_gc_execute_clean_workspace_succeeds() {
        let (_dir, mgr) = make_manager();
        write(mgr.workdir(), "a.txt", "内容");
        mgr.capture("s1", "0").await.unwrap();

        let task = SnapshotGcTask::new(mgr);
        let result = task.execute(&make_context(Arc::new(MockVfs::new()))).await;

        assert!(result.success, "干净工作区 GC 应成功");
        assert_eq!(result.processed_count, 0, "无可回收内容");
        assert!(result.error.is_none());
    }
}
