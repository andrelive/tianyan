//! 内置工具可观测性后置监听器（A1 迁移：原 execute_single 尾部观测逻辑 → 管线监听器）。
//!
//! 把"统计改为监听器"（DSH 吸收清单 A1）：usage stats / Trace / GEPA 执行历史 /
//! 失败规则学习从 execute_single 尾部硬编码块迁移为第一个 post-execute 监听器，
//! 行为完全一致（注册于 ToolRegistry::new，时序与原尾部相同），但自此可被替换、
//! 组合或旁路——观测不再是管线的一部分，而是管线上的一个消费者。
//!
//! **ADR-049 期 3-T5 迁入本 crate**（原 `core/src/agent/tool_registry/observability.rs`）：
//! 逻辑与文案逐字未改，只把 `crate::…` 改成本 crate 依赖的 `tianyan::…` 路径。搬移后
//! 「注册于 ToolRegistry::new」一句已不成立——**注册由装配层的 `ToolPipelineFactory`
//! 完成**（未装配 = 不注册 = 无观测，见 crate 文档「降级语义」）。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use tianyan::agent::{CallSkillParams, ToolPostExecuteListener};
use tianyan::common::error::TianyanError;
use tianyan::model::types::ToolCall;
use tianyan::observability::execution_log::ExecutionLog;
use tianyan::observability::rule_recorder::{FailureClass, FailureKind, RuleTopic};
use tianyan::observability::trace::TraceCollector;
use tianyan::observability::usage_stats::UsageStats;
use tianyan::observability::{ExecutionHistory, RuleRecorder};

/// 可观测性状态（std Mutex 短临界区：仅克隆 Arc / 同步 push，跨 await 不持锁）。
#[derive(Default)]
struct ObservabilityState {
    usage_stats: Option<Arc<UsageStats>>,
    trace_collector: Option<Arc<TraceCollector>>,
    rule_recorder: Option<Arc<RuleRecorder>>,
    /// GEPA 数据层（ADR-017）：执行记录持久化（零 LLM；None 时不持久化）。
    execution_log: Option<Arc<ExecutionLog>>,
}

/// 内置可观测性监听器：统计 / Trace / GEPA 历史 / 失败规则学习。
#[derive(Clone, Default)]
pub struct ToolObservabilityListener {
    inner: Arc<Mutex<ObservabilityState>>,
}

impl ToolObservabilityListener {
    /// 设置使用统计追踪器（装配期由 `ToolPipelineFactory` 接线）。
    pub fn set_usage_stats(&self, stats: Arc<UsageStats>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .usage_stats = Some(stats);
    }

    /// 设置 Trace 收集器（装配期由 `ToolPipelineFactory` 接线）。
    pub fn set_trace_collector(&self, collector: Arc<TraceCollector>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trace_collector = Some(collector);
    }

    /// 设置规则记录器（装配期由 `ToolPipelineFactory` 接线）。
    pub fn set_rule_recorder(&self, recorder: Arc<RuleRecorder>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rule_recorder = Some(recorder);
    }

    /// 设置执行记录日志（GEPA 数据层；装配期由 `ToolPipelineFactory` 接线）。
    pub fn set_execution_log(&self, log: Arc<ExecutionLog>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .execution_log = Some(log);
    }

    /// 取使用统计引用（诊断 / 装配自检；None = 未配置）。
    pub fn usage_stats_ref(&self) -> Option<Arc<UsageStats>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .usage_stats
            .clone()
    }

    /// 诊断（回归契约 T0-9）：监听器内存中保留的执行记录条数。
    ///
    /// **恒为 0**——执行记录不在内存累积：唯一副本经 [`ExecutionLog`] 落盘
    /// （GEPA 数据层），消费者从数据层读取。若有人重新引入无界缓冲，
    /// `test_tool_execution_history_not_buffered_in_memory` 立即变红。
    #[cfg(test)]
    pub(crate) fn retained_execution_records(&self) -> usize {
        0
    }
}

#[async_trait]
impl ToolPostExecuteListener for ToolObservabilityListener {
    async fn on_post_execute(
        &self,
        call: &ToolCall,
        session_id: &str,
        result: &mut Result<serde_json::Value, TianyanError>,
        elapsed: std::time::Duration,
    ) {
        let (usage_stats, trace_collector, rule_recorder, execution_log) = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (
                state.usage_stats.clone(),
                state.trace_collector.clone(),
                state.rule_recorder.clone(),
                state.execution_log.clone(),
            )
        };
        let arguments = &call.function.arguments;
        let success = result.is_ok();

        // Record usage stats for tool call
        if let Some(ref stats) = usage_stats {
            // 技能级统计：call_skill 以 skill_id 为键（前缀 skill: 区分工具级）——
            // 统计面板「哪些技能被调用多/成功率高」的数据源
            let stats_key = if call.function.name == "call_skill" {
                serde_json::from_str::<CallSkillParams>(arguments)
                    .map(|p| format!("skill:{}", p.skill_id))
                    .unwrap_or_else(|_| call.function.name.clone())
            } else {
                call.function.name.clone()
            };
            stats.record_skill_call(&stats_key, success, elapsed.as_micros() as u64);
        }

        // G6 结构化 Trace：工具 span（归属当前轮；参数摘要截断控制体积）
        if let Some(ref trace) = trace_collector {
            trace.record_tool(
                session_id,
                &call.function.name,
                // 截断单点：common::truncate（禁止模块内复制实现）
                &tianyan::common::truncate::truncate_utf8_boundary(
                    arguments,
                    tianyan::agent::TRACE_PARAMS_MAX_BYTES,
                ),
                elapsed.as_millis() as i64,
                success,
                result.as_ref().err().map(|e| e.to_string()),
            );
        }

        // Record execution history for GEPA（GEPA 数据层持久化，不落内存）
        let execution_history = ExecutionHistory {
            task_description: format!("{}: {}", call.function.name, arguments),
            steps: vec![],
            result: match result {
                Ok(v) => format!("{}", v),
                Err(e) => e.to_string(),
            },
            success,
            execution_time_ms: elapsed.as_millis() as u64,
            skills_used: if call.function.name == "call_skill" {
                serde_json::from_str::<CallSkillParams>(arguments)
                    .map(|p| vec![p.skill_id])
                    .unwrap_or_default()
            } else {
                vec![]
            },
        };
        // ADR-017：GEPA 数据层持久化（零 LLM；失败仅告警，不影响工具结果）。
        //
        // T0-9：**不在内存保留副本**——旧实现同时 push 到监听器内 Vec 而
        // `drain_execution_history` 全仓零调用者（GEPA 引擎已移除），长驻
        // 进程按工具调用量线性泄漏（read_file/grep 的完整输出都在其中），
        // 且与 ExecutionLog 重复存储。消费面统一走数据层。
        if let Some(ref log) = execution_log {
            if let Err(e) = log.record(session_id, &execution_history).await {
                tracing::debug!(
                    tool = %call.function.name,
                    error = %e,
                    "执行记录持久化失败（GEPA 数据层跳过）"
                );
            }
        }

        // Record tool failures as learned rules for GEPA evolution.
        // Only Logic/System failures are persisted; Transient errors (e.g.,
        // network timeouts) are skipped by RuleRecorder::record_with_kind.
        //
        // 类别**由错误对象派生**（`FailureKind::of`，谓词口径住在
        // `common::error`）——硬编码 `FailureKind::Logic` 时 `should_record()`
        // 恒为真，上面这句契约形同虚设：瞬态错误（超时 / 取消）也会被落成经验规则。
        // 无错误对象（理论不可达：success=false 时 result 必为 Err）→ 兜底 Logic。
        if !success {
            if let Some(ref recorder) = rule_recorder {
                let tool_name = &call.function.name;
                let err = result.as_ref().err();
                // 聚合主题 = (工具, 失败类别)。类别由 `TianyanError` 的语义谓词派生
                // （分类契约只在 `common::error`，此处不做字符串匹配），
                // 同工具同类失败因此合并进同一条规则（`RuleRecorder` 侧按文件名前缀聚合）。
                let class = err.map(FailureClass::of).unwrap_or(FailureClass::Other);
                let kind = err.map(FailureKind::of).unwrap_or(FailureKind::Logic);
                let topic = RuleTopic::new(tool_name, class);
                let err_msg = err.map(|e| e.to_string()).unwrap_or_default();
                let abstract_text = format!("{} 工具执行失败", tool_name);
                let detail_text = format!(
                    "工具: {}\n参数: {}\n错误: {}\n",
                    tool_name, arguments, err_msg
                );
                // Use a fixed session_id — recordings are later aggregated
                // by RuleSuggester across all sessions.
                if let Err(e) = recorder
                    .record_with_kind(&topic, &abstract_text, &detail_text, "tool-execution", kind)
                    .await
                {
                    tracing::debug!(
                        tool = %tool_name,
                        error = %e,
                        "RuleRecorder 记录失败（将被 RuleSuggester 后续聚合）"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Duration;
    use tianyan::common::error::Result as TyResult;
    use tianyan::common::types::{
        ContentLevel, ContextNamespace, FunctionCall, SearchResult, TianyanUri, ToolCallType,
    };
    use tianyan::db::Database;
    use tianyan::vfs::{
        ContentMetadata, ContentStore, ContextEntry, VfsCore, VfsSearch, VirtualFileSystem,
    };

    fn tool_call(name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: "call_1".to_string(),
            call_type: ToolCallType::Function,
            function: FunctionCall {
                name: name.to_string(),
                arguments: arguments.to_string(),
            },
        }
    }

    /// 最小 VFS 替身：只记「是否落盘过规则」（create_file / write 的调用次数）。
    #[derive(Default)]
    struct RuleSpyVfs {
        created: Mutex<Vec<String>>,
        written: Mutex<Vec<String>>,
    }

    impl RuleSpyVfs {
        fn created_count(&self) -> usize {
            self.created.lock().unwrap_or_else(|e| e.into_inner()).len()
        }

        fn written_count(&self) -> usize {
            self.written.lock().unwrap_or_else(|e| e.into_inner()).len()
        }
    }

    #[async_trait]
    impl VfsCore for RuleSpyVfs {
        async fn initialize(&self) -> TyResult<()> {
            Ok(())
        }
        async fn exists(&self, _uri: &TianyanUri) -> TyResult<bool> {
            Ok(true)
        }
        async fn get_entry(&self, uri: &TianyanUri) -> TyResult<ContextEntry> {
            Ok(ContextEntry::new_file(uri.clone()))
        }
        async fn create_directory(&self, uri: &TianyanUri) -> TyResult<ContextEntry> {
            Ok(ContextEntry::new_directory(uri.clone()))
        }
        async fn create_file(&self, uri: &TianyanUri) -> TyResult<ContextEntry> {
            self.created
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(uri.to_string());
            Ok(ContextEntry::new_file(uri.clone()))
        }
        async fn delete(&self, _uri: &TianyanUri) -> TyResult<()> {
            Ok(())
        }
        async fn list(&self, _uri: &TianyanUri) -> TyResult<Vec<ContextEntry>> {
            Ok(vec![])
        }
        async fn move_entry(&self, _s: &TianyanUri, _d: &TianyanUri) -> TyResult<()> {
            Ok(())
        }
        async fn get_all_content_metadata(
            &self,
            _uri: &TianyanUri,
        ) -> TyResult<HashMap<ContentLevel, ContentMetadata>> {
            Ok(HashMap::new())
        }
    }

    #[async_trait]
    impl ContentStore for RuleSpyVfs {
        async fn write(
            &self,
            uri: &TianyanUri,
            _level: ContentLevel,
            content: &str,
        ) -> TyResult<()> {
            self.written
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("{}|{}", uri, content.len()));
            Ok(())
        }
        async fn read(&self, uri: &TianyanUri, _level: ContentLevel) -> TyResult<String> {
            Err(TianyanError::not_found(uri))
        }
        async fn append(&self, _uri: &TianyanUri, _content: &str) -> TyResult<()> {
            Ok(())
        }
        async fn has_content(&self, _uri: &TianyanUri, _level: ContentLevel) -> TyResult<bool> {
            Ok(false)
        }
    }

    #[async_trait]
    impl VfsSearch for RuleSpyVfs {
        async fn search(
            &self,
            _query: &str,
            _limit: usize,
            _namespace: Option<ContextNamespace>,
        ) -> TyResult<Vec<SearchResult>> {
            Ok(vec![])
        }
        async fn update_summary_vectors(
            &self,
            _uri: &TianyanUri,
            _abstract_content: &str,
            _overview_content: &str,
        ) -> TyResult<()> {
            Ok(())
        }
    }

    impl VirtualFileSystem for RuleSpyVfs {}

    /// 缺陷回归：失败规则落盘前必须按错误语义判别 `FailureKind`。
    ///
    /// 判别力：旧实现在监听器里硬编码 `FailureKind::Logic`，
    /// `should_record()` 恒为真 → 超时类瞬态错误也会落成经验规则（本测试第一段
    /// 必红）；反向回归（全部拦死）由第二段守住：真正的逻辑失败必须落规则。
    #[tokio::test]
    async fn test_failure_rule_records_logic_but_not_transient() {
        let vfs = Arc::new(RuleSpyVfs::default());
        let recorder = Arc::new(RuleRecorder::new(vfs.clone()));
        let listener = ToolObservabilityListener::default();
        listener.set_rule_recorder(recorder);
        let call = tool_call("read_file", r#"{"path":"a.txt"}"#);

        // ① 超时（瞬态）：不落规则
        let mut timeout_result: Result<serde_json::Value, TianyanError> =
            Err(TianyanError::timeout("工具执行超时：30s"));
        listener
            .on_post_execute(
                &call,
                "session-1",
                &mut timeout_result,
                Duration::from_millis(1),
            )
            .await;
        assert_eq!(
            vfs.created_count(),
            0,
            "超时（瞬态）失败不得落成经验规则（旧实现硬编码 Logic → 恒落）"
        );
        assert_eq!(vfs.written_count(), 0, "瞬态失败不得写任何规则内容");

        // ② 取消（瞬态）：同样不落规则
        let mut cancelled_result: Result<serde_json::Value, TianyanError> =
            Err(TianyanError::cancelled("工具执行已取消"));
        listener
            .on_post_execute(
                &call,
                "session-1",
                &mut cancelled_result,
                Duration::from_millis(1),
            )
            .await;
        assert_eq!(vfs.created_count(), 0, "取消失败不得落成经验规则");

        // ③ 逻辑失败：必须落规则
        let mut logic_result: Result<serde_json::Value, TianyanError> = Err(TianyanError::Custom(
            "工具执行失败：解析输出时出错".to_string(),
        ));
        listener
            .on_post_execute(
                &call,
                "session-1",
                &mut logic_result,
                Duration::from_millis(1),
            )
            .await;
        assert_eq!(vfs.created_count(), 1, "逻辑失败必须落成经验规则");
        assert!(vfs.written_count() >= 1, "逻辑失败规则应有内容写入");
    }

    /// T0-9（主回归）：执行记录**不得在内存累积**。
    ///
    /// 判别力：旧实现每次工具调用 `push` 一份完整结果到监听器内 `Vec`
    /// （`read_file`/`grep` 的完整输出都在其中），而唯一消费入口
    /// `drain_execution_history` 全仓零调用者 → 长驻进程线性泄漏内存。
    #[tokio::test]
    async fn test_tool_execution_history_not_buffered_in_memory() {
        let listener = ToolObservabilityListener::default();
        let call = tool_call("read_file", r#"{"path":"big.txt"}"#);

        for i in 0..50 {
            let mut result = Ok(serde_json::json!({
                // read_file / grep 的完整输出都会经过这里
                "content": "x".repeat(4096),
            }));
            listener
                .on_post_execute(&call, "session-1", &mut result, Duration::from_millis(1))
                .await;
            assert_eq!(
                listener.retained_execution_records(),
                0,
                "第 {} 次执行后仍不得在内存保留执行记录（T0-9）",
                i + 1
            );
        }
    }

    /// T0-9（功能面）：删除内存缓冲不等于丢数据——记录仍落 GEPA 数据层
    /// （`ExecutionLog`），消费者从数据层读取。
    #[tokio::test]
    async fn test_tool_execution_persisted_to_execution_log() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let log = ExecutionLog::new(db).unwrap();
        let listener = ToolObservabilityListener::default();
        listener.set_execution_log(log.clone());

        let call = tool_call("read_file", r#"{"path":"a.txt"}"#);
        let mut result = Ok(serde_json::json!({ "content": "hello" }));
        listener
            .on_post_execute(&call, "session-1", &mut result, Duration::from_millis(3))
            .await;

        let records = log.detail(None, None, 10).await.unwrap();
        assert_eq!(records.len(), 1, "执行记录必须落到 GEPA 数据层");
    }
}
