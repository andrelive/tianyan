//! 主动提醒任务（T1 路线）。
//!
//! 定时评估记忆与规则：命中"当前值得告知用户"的内容时，经
//! [`NotificationSink`] 推送系统通知，并可注入最新会话（ADR-013 消息通路）。
//! 评估失败静默（下一次调度自然重试，不重试、不堆积）。
use async_trait::async_trait;
use std::sync::Arc;
use tianyan::common::types::{system_paths, ContentLevel, ContextNamespace, TianyanUri};
use tianyan::model::ChatService;
use tianyan::notification::SharedNotificationSink;
use tianyan::scheduler::{TaskContext, TaskHandler, TaskResult};
use tianyan::session::SessionManager;
use tianyan::vfs::ContextEntry;
/// 每次评估采样的记忆条目数上限。
const MAX_MEMORY_SAMPLES: usize = 10;
/// 记忆递归采集的深度上限（`memory/<category>/<sub>/<entry>` 足够；防失控）。
const MAX_MEMORY_DEPTH: usize = 4;
/// 单条记忆文本截断字符数。
const MEMORY_SAMPLE_CHARS: usize = 200;
/// 提醒文本注入会话时的角色消息构建（复用 SessionTaskNotifier 模式）。
const REMINDER_TITLE: &str = "天演提醒";
/// LLM 评估 prompt：输出 EMPTY 表示无值得提醒的内容。
const EVAL_SYSTEM_PROMPT: &str = "\
你是一个本地智能体助手的主动提醒评估器。以下是近期记忆与规则：
{context}
判断其中是否有当前值得主动告知用户的事项（例如：用户明确要求提醒的事项、到期任务、需要用户注意的规则触发）。
若没有值得提醒的内容，只输出 EMPTY 四个字母。
若有，输出最多 {max_per_run} 条提醒，每条单独一行，以「提醒：」开头，简明扼要（每行不超过 100 字）。";
/// 主动提醒任务。
///
/// 依赖注入：model_service 做评估、notification 推送、
/// session_manager 注入会话；vfs 从 [`TaskContext`] 读取记忆。
pub struct ReminderTask {
    /// 评估用聊天模型服务。
    model_service: Arc<dyn ChatService>,
    /// 评估模型名称。
    model_name: String,
    /// 系统通知通道（未装配时静默）。
    notification: SharedNotificationSink,
    /// 会话管理器（提醒注入最新会话；读路径：选最新会话）。
    session_manager: Arc<dyn SessionManager>,
    /// 会话工作集（ADR-039：提醒注入的唯一写入口；未装配 = 不注入，仅告警）。
    working_sets: Option<Arc<tianyan::agent::working_set::WorkingSetRegistry>>,
    /// 每次运行最多提醒条数。
    max_per_run: usize,
    /// 是否注入到最新会话。
    inject_to_session: bool,
}
impl ReminderTask {
    /// 创建主动提醒任务。
    pub fn new(
        model_service: Arc<dyn ChatService>,
        model_name: impl Into<String>,
        notification: SharedNotificationSink,
        session_manager: Arc<dyn SessionManager>,
        max_per_run: usize,
        inject_to_session: bool,
    ) -> Self {
        Self {
            model_service,
            model_name: model_name.into(),
            notification,
            session_manager,
            working_sets: None,
            max_per_run: max_per_run.max(1),
            inject_to_session,
        }
    }

    /// 注入会话工作集（ADR-039：写路径装配；未装配时提醒不落库，由单点告警）。
    pub fn with_working_sets(
        mut self,
        working_sets: Option<Arc<tianyan::agent::working_set::WorkingSetRegistry>>,
    ) -> Self {
        self.working_sets = working_sets;
        self
    }
    /// 采样最近记忆（memory 命名空间**递归**采集，按 `updated_at` 取最新 N 条）。
    ///
    /// 历史缺陷（两面对立）：旧实现只列 `memory/` 顶层、再对每个「category」取
    /// 其下最后一个**非目录条目**——但 `memory/` 顶层是 `facts` / `cases` /
    /// `events` / `archive` 等**目录**，深层条目（`memory/facts/*.md`）取不到 ⇒
    /// 采样常为空（任务空转）；一旦 `memory/archive/` 下存在文件，它反而是唯一
    /// 的「非目录条目」⇒ 提醒素材来自**已退役条目**。
    ///
    /// 现口径：递归采集叶子条目，路径过滤复用 [`system_paths::is_system_path`]
    /// （判定单一真相源，含 `memory/archive/` 软删归档与记忆运维子域）——
    /// 已退役内容不得复活注入提醒；再按 `updated_at` 取最新
    /// [`MAX_MEMORY_SAMPLES`] 条（旧条目对「当前值得提醒」无意义）。
    async fn sample_memories(&self, ctx: &TaskContext) -> Vec<String> {
        let root = TianyanUri::new(ContextNamespace::Memory, vec![]);
        let mut leaves: Vec<ContextEntry> = Vec::new();
        collect_memory_leaves(ctx, &root, 0, &mut leaves).await;
        leaves.sort_by_key(|e| std::cmp::Reverse(e.metadata.updated_at));
        leaves.truncate(MAX_MEMORY_SAMPLES);

        let mut samples = Vec::new();
        for entry in &leaves {
            let uri = entry.uri();
            if let Ok(content) = ctx.vfs.read_content(uri, ContentLevel::Detail).await {
                let truncated: String = content.chars().take(MEMORY_SAMPLE_CHARS).collect();
                samples.push(format!("- {}: {}", uri, truncated));
            }
        }
        samples
    }
    /// LLM 评估：返回提醒文本列表（无提醒时为空）。
    async fn evaluate(
        &self,
        memories: &[String],
    ) -> Result<Vec<String>, tianyan::common::error::TianyanError> {
        if memories.is_empty() {
            return Ok(Vec::new());
        }
        let context = memories.join("\n");
        let system_prompt = EVAL_SYSTEM_PROMPT
            .replace("{context}", &context)
            .replace("{max_per_run}", &self.max_per_run.to_string());
        let request = tianyan::model::types::ChatCompletionRequest::new(
            &self.model_name,
            vec![
                tianyan::common::types::Message::system(system_prompt),
                tianyan::common::types::Message::user("请评估上述记忆，输出提醒或 EMPTY。"),
            ],
        );
        let response = self
            .model_service
            .chat_completion(request)
            .await
            .map_err(|e| {
                tianyan::common::error::TianyanError::Custom(format!(
                    "reminder: LLM 评估失败：{}",
                    e
                ))
            })?;
        let content = response
            .choices
            .into_iter()
            .next()
            .map(|c| c.message.content)
            .unwrap_or_default();
        let content = content.trim();
        if content.is_empty() || content == "EMPTY" || content.starts_with("EMPTY") {
            return Ok(Vec::new());
        }
        Ok(content
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && l.starts_with("提醒："))
            .take(self.max_per_run)
            .collect())
    }
    /// 注入提醒到最新会话（System 消息，随历史进入下一轮上下文组装）。
    async fn inject_to_latest_session(&self, text: &str) {
        let Ok(sessions) = self.session_manager.list_sessions().await else {
            return;
        };
        let Some(latest) = sessions.into_iter().max_by_key(|s| s.created_at) else {
            return;
        };
        // ADR-039 收口 ①：唯一写入口（未装配 = 不注入，由单点告警）
        tianyan::agent::background::persist_system_message(
            self.working_sets.as_ref(),
            &latest.session_id,
            format!("[主动提醒]\n{}", text),
        )
        .await;
    }
}
/// 递归采集记忆叶子条目（系统/运维/归档路径一律跳过，深度上限防失控）。
///
/// 过滤复用 [`system_paths::is_system_path`]（与摘要任务、语义检索同一判定
/// 单点）：记忆运维子域（含 `memory/archive/` 软删归档）与已退役内容不得
/// 作为提醒素材。
async fn collect_memory_leaves(
    ctx: &TaskContext,
    dir: &TianyanUri,
    depth: usize,
    out: &mut Vec<ContextEntry>,
) {
    if depth > MAX_MEMORY_DEPTH {
        return;
    }
    let Ok(entries) = ctx.vfs.list(dir).await else {
        return;
    };
    for entry in entries {
        if system_paths::is_system_path(entry.uri()) {
            continue;
        }
        if entry.is_directory() {
            Box::pin(collect_memory_leaves(ctx, entry.uri(), depth + 1, out)).await;
            continue;
        }
        out.push(entry);
    }
}

#[async_trait]
impl TaskHandler for ReminderTask {
    async fn execute(&self, ctx: &TaskContext) -> TaskResult {
        // 配置门控：未启用时跳过（scheduler 仍可能注册，执行时判定）
        if !ctx.config.reminder.enabled {
            return TaskResult::success(0);
        }
        tracing::info!("开始执行主动提醒评估...");
        let memories = self.sample_memories(ctx).await;
        if memories.is_empty() {
            tracing::debug!("没有可评估的记忆，跳过提醒");
            return TaskResult::success(0);
        }
        let reminders = match self.evaluate(&memories).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "主动提醒评估失败（静默，下次调度重试）");
                return TaskResult::failed(e);
            }
        };
        if reminders.is_empty() {
            tracing::debug!("没有值得提醒的内容");
            return TaskResult::success(0);
        }
        let text = reminders.join("\n");
        // 系统通知（桌面通知通道）
        self.notification.notify(REMINDER_TITLE, &text);
        // 注入最新会话（ADR-013 消息通路：主 LLM 下一轮可见）
        if self.inject_to_session {
            self.inject_to_latest_session(&text).await;
        }
        tracing::info!(count = reminders.len(), "主动提醒已推送");
        TaskResult::success(reminders.len())
    }
    fn name(&self) -> &str {
        "reminder"
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tianyan::common::types::Message;
    use tianyan::model::MockChatService;
    use tianyan::session::Session;
    use tianyan::test_utils::MockVfs;
    use tianyan::vfs::{ContentStore, VfsCore, VirtualFileSystem};
    /// 记录通知次数的测试通知器。
    struct RecordingSink {
        calls: Arc<AtomicUsize>,
    }
    impl tianyan::notification::NotificationSink for RecordingSink {
        fn notify(&self, _title: &str, _body: &str) {
            self.calls.fetch_add(1, AtomicOrdering::SeqCst);
        }
    }
    /// 记录注入次数的会话管理器 mock。
    struct RecordingSessionManager {
        sessions: Vec<Session>,
    }
    #[async_trait]
    impl SessionManager for RecordingSessionManager {
        // ADR-039：破坏性写不在 trait 上（写路径唯一入口 = 会话工作集）；
        // `injected` 保留为「不得经 SessionManager 直写」的反向断言载体。
        async fn create_session(
            &self,
            _id: &str,
            _m: Message,
        ) -> Result<Session, tianyan::common::error::TianyanError> {
            Ok(Session::new(_id))
        }
        async fn get_session(
            &self,
            _id: &str,
        ) -> Result<Option<Session>, tianyan::common::error::TianyanError> {
            Ok(self.sessions.iter().find(|s| s.session_id == _id).cloned())
        }
        async fn list_sessions(
            &self,
        ) -> Result<Vec<Session>, tianyan::common::error::TianyanError> {
            Ok(self.sessions.clone())
        }
    }
    fn make_ctx(vfs: Arc<dyn VirtualFileSystem>) -> TaskContext {
        let mut config = tianyan::config::TianyanConfig::default();
        config.reminder.enabled = true;
        let model_mock = Arc::new(MockChatService::new());
        let engine = Arc::new(tianyan::vfs::SummaryEngine::new(model_mock.clone(), "test"));
        TaskContext::new(vfs, engine, None, Arc::new(config))
    }
    async fn seed_memory(vfs: &MockVfs) {
        let root = TianyanUri::new(ContextNamespace::Memory, vec![]);
        let dir = TianyanUri::new(ContextNamespace::Memory, vec!["clipboard".into()]);
        let uri = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["clipboard".into(), "1".into()],
        );
        // MockVfs 不自动维护父目录关系：手动建立 根→目录→条目 层级
        let _ = vfs.create_directory(&dir).await;
        let _ = vfs.create_file(&uri).await;
        let _ = vfs
            .write_content(&uri, "用户要求每天 9 点提醒检查项目进度")
            .await;
        let _ = vfs.write_abstract(&uri, "提醒").await;
        vfs.add_directory(&root, &dir);
        vfs.add_entry(&dir, &uri);
    }
    /// 内存 store + 会话的工作集注册表（ADR-039：写路径唯一入口的测试装配）。
    async fn test_registry(
        session_id: &str,
    ) -> Arc<tianyan::agent::working_set::WorkingSetRegistry> {
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = tianyan::session::store::SessionStore::new(db).unwrap();
        store
            .create(session_id, &tianyan::session::SessionHeader::default())
            .await
            .unwrap();
        tianyan::agent::working_set::WorkingSetRegistry::new(Some(store))
    }
    fn task(notification: SharedNotificationSink, _sessions: Arc<AtomicUsize>) -> ReminderTask {
        ReminderTask::new(
            Arc::new(MockChatService::new()),
            "test".to_string(),
            notification,
            Arc::new(RecordingSessionManager { sessions: vec![] }),
            3,
            true,
        )
    }
    #[tokio::test]
    async fn test_empty_no_notification() {
        let vfs = Arc::new(MockVfs::new());
        seed_memory(&vfs).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let mut mock = MockChatService::new();
        mock.expect_chat_completion().times(1).returning(|_| {
            Ok(tianyan::model::types::ChatCompletionResponse {
                id: "r".into(),
                object: "chat.completion".into(),
                created: 0,
                model: "test".into(),
                choices: vec![tianyan::model::types::ChatChoice {
                    index: 0,
                    message: Message::assistant("EMPTY"),
                    finish_reason: Some("stop".into()),
                }],
                usage: tianyan::common::types::TokenUsage::default(),
            })
        });
        let reg = test_registry("s1").await;
        let t = ReminderTask::new(
            Arc::new(mock),
            "test".to_string(),
            Arc::new(RecordingSink {
                calls: calls.clone(),
            }),
            Arc::new(RecordingSessionManager { sessions: vec![] }),
            3,
            true,
        )
        .with_working_sets(Some(reg.clone()));
        let result = t.execute(&make_ctx(vfs)).await;
        assert!(result.success, "EMPTY 应正常结束");
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0, "无提醒不通知");
        assert!(
            reg.get("s1").await.is_none(),
            "无提醒不应经工作集落库（ADR-039 唯一写入口）"
        );
    }
    #[tokio::test]
    async fn test_reminder_notifies_and_injects() {
        let vfs = Arc::new(MockVfs::new());
        seed_memory(&vfs).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let mut mock = MockChatService::new();
        mock.expect_chat_completion().times(1).returning(|_| {
            Ok(tianyan::model::types::ChatCompletionResponse {
                id: "r".into(),
                object: "chat.completion".into(),
                created: 0,
                model: "test".into(),
                choices: vec![tianyan::model::types::ChatChoice {
                    index: 0,
                    message: Message::assistant("提醒：检查项目进度"),
                    finish_reason: Some("stop".into()),
                }],
                usage: tianyan::common::types::TokenUsage::default(),
            })
        });
        let reg = test_registry("s1").await;
        let t = ReminderTask::new(
            Arc::new(mock),
            "test".to_string(),
            Arc::new(RecordingSink {
                calls: calls.clone(),
            }),
            Arc::new(RecordingSessionManager {
                sessions: vec![Session::new("s1")],
            }),
            3,
            true,
        )
        .with_working_sets(Some(reg.clone()));
        let result = t.execute(&make_ctx(vfs)).await;
        assert!(result.success);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1, "命中应通知一次");
        let ws = reg.get("s1").await.expect("命中应经工作集落库");
        assert_eq!(ws.message_count().await, 1, "命中应注入一条提醒消息");
    }
    #[tokio::test]
    async fn test_evaluation_failure_silent() {
        let vfs = Arc::new(MockVfs::new());
        seed_memory(&vfs).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let mut mock = MockChatService::new();
        mock.expect_chat_completion().times(1).returning(|_| {
            Err(tianyan::common::error::TianyanError::Custom(
                "mock 失败".into(),
            ))
        });
        let reg = test_registry("s1").await;
        let t = ReminderTask::new(
            Arc::new(mock),
            "test".to_string(),
            Arc::new(RecordingSink {
                calls: calls.clone(),
            }),
            Arc::new(RecordingSessionManager { sessions: vec![] }),
            3,
            true,
        )
        .with_working_sets(Some(reg.clone()));
        let result = t.execute(&make_ctx(vfs)).await;
        assert!(!result.success, "评估失败返回失败（调度器记录，不重试）");
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0, "失败不通知");
        assert!(reg.get("s1").await.is_none(), "失败不落库");
    }
    #[tokio::test]
    async fn test_disabled_config_skips() {
        let vfs = Arc::new(MockVfs::new());
        seed_memory(&vfs).await;
        let mut ctx = make_ctx(vfs);
        Arc::get_mut(&mut ctx.config).unwrap().reminder.enabled = false;
        let calls = Arc::new(AtomicUsize::new(0));
        let t = task(
            Arc::new(RecordingSink {
                calls: calls.clone(),
            }),
            Arc::new(AtomicUsize::new(0)),
        );
        let result = t.execute(&ctx).await;
        assert!(result.success);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0, "禁用时跳过");
    }

    /// 回归（P2）：采样必须递归到深层条目（`memory/facts/*`），
    /// 且不得采样已归档/运维路径（`memory/archive/*`）。
    ///
    /// 判别力：旧实现只列 `memory/` 顶层（全是目录）⇒ 采样为空（任务空转）；
    /// 而 `memory/archive/` 一旦有文件，反而是它被采到（已退役条目复活）。
    #[tokio::test]
    async fn test_sample_memories_recursive_and_excludes_archive() {
        let vfs = Arc::new(MockVfs::new());
        let root = TianyanUri::new(ContextNamespace::Memory, vec![]);
        let facts = root.append("facts");
        let archive = root.append("archive");
        let live = facts.append("fact-1.md");
        let archived = archive.append("old-rule.md");
        vfs.add_directory(&root, &facts);
        vfs.add_directory(&root, &archive);
        vfs.add_entry(&facts, &live);
        vfs.add_entry(&archive, &archived);
        vfs.set_content(
            &live,
            ContentLevel::Detail,
            "用户要求每天 9 点提醒检查项目进度",
        );
        vfs.set_content(&archived, ContentLevel::Detail, "已退役的旧规则，不得复活");

        let ctx = make_ctx(vfs);
        let t = task(
            Arc::new(RecordingSink {
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Arc::new(AtomicUsize::new(0)),
        );
        let samples = t.sample_memories(&ctx).await;

        assert!(
            samples.iter().any(|s| s.contains("fact-1.md")),
            "深层条目 memory/facts/* 必须被采到（旧实现采不到 ⇒ 任务空转）：{samples:?}"
        );
        assert!(
            samples.iter().all(|s| !s.contains("archive")),
            "已归档条目不得作为提醒素材（已退役内容不得复活）：{samples:?}"
        );
    }

    /// 采样上限：深层条目多于 [`MAX_MEMORY_SAMPLES`] 时只取最新 N 条。
    #[tokio::test]
    async fn test_sample_memories_capped_at_max_samples() {
        let vfs = Arc::new(MockVfs::new());
        let root = TianyanUri::new(ContextNamespace::Memory, vec![]);
        let facts = root.append("facts");
        vfs.add_directory(&root, &facts);
        for i in 0..(MAX_MEMORY_SAMPLES + 5) {
            let uri = facts.append(&format!("f{}.md", i));
            vfs.add_entry(&facts, &uri);
            vfs.set_content(&uri, ContentLevel::Detail, "记忆条目内容");
        }

        let ctx = make_ctx(vfs);
        let t = task(
            Arc::new(RecordingSink {
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Arc::new(AtomicUsize::new(0)),
        );
        let samples = t.sample_memories(&ctx).await;

        assert_eq!(
            samples.len(),
            MAX_MEMORY_SAMPLES,
            "采样应受 MAX_MEMORY_SAMPLES 上限约束：{samples:?}"
        );
    }
}
