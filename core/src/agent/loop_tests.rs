use super::*;
use crate::common::error::Result;
use crate::common::types::StructuredMessage;
use crate::session::Session;
use async_trait::async_trait;
use std::sync::atomic::AtomicUsize;

struct MockSessionManager {
    /// 最近一次 push_message 的实测输入（模拟 SQLite 持久化：
    /// run_turns 从会话恢复实测输入的数据源；None = 无 usage，走估算）。
    last_usage: Arc<std::sync::Mutex<Option<usize>>>,
}
#[async_trait]
impl SessionManager for MockSessionManager {
    // ADR-039：破坏性写不在 trait 上（写路径唯一入口 = 会话工作集）；
    // `get_session` 仍以 `last_usage` 模拟「从会话恢复实测输入」的数据源。
    async fn create_session(&self, _id: &str, _message: Message) -> Result<Session> {
        Ok(Session::new(_id))
    }
    async fn get_session(&self, _id: &str) -> Result<Option<Session>> {
        // 有 usage 时返回带最后一条 assistant 消息的会话（run_turns 恢复实测输入）
        if let Ok(guard) = self.last_usage.lock() {
            if let Some(tokens) = *guard {
                let mut session = Session::new(_id);
                let mut sm = StructuredMessage::from_message(
                    &Message::assistant("last"),
                    _id,
                    None,
                    Some(TokenUsage::new(tokens, 0)),
                );
                // 模拟持久化 model_id（run_turns 按模型过滤实测输入）
                sm.model_id = Some("test-model".to_string());
                session.messages.push(sm);
                return Ok(Some(session));
            }
        }
        Ok(None)
    }
    async fn list_sessions(&self) -> Result<Vec<Session>> {
        Ok(vec![])
    }
}

#[test]
fn test_agent_loop_config_default() {
    let config = AgentLoopConfig::default();
    assert_eq!(config.max_turns, 200);
    // Touch the mock to keep it "constructed" (dead-code lint).
    let _mgr = MockSessionManager {
        last_usage: Arc::new(std::sync::Mutex::new(None)),
    };
}

#[test]
fn test_with_chat_spec_chain() {
    // 链式注入：with_chat_spec(Some(spec)) 设置 chat_spec，
    // with_chat_spec(None) 清除；默认 new() 为 None。
    let spec = ModelSpec {
        context_length: 100_000,
        max_output_tokens: 8_192,
        max_input_tokens: 91_808,
    };
    let base = make_loop(MockChatService::new(), 5);
    assert_eq!(
        base.chat_spec, None,
        "新建 AgentLoop 的 chat_spec 应为 None"
    );

    let with_spec = base.with_chat_spec(Some(spec));
    assert_eq!(
        with_spec.chat_spec,
        Some(spec),
        "注入 spec 后 chat_spec 应为 Some(spec)"
    );

    let cleared = with_spec.with_chat_spec(None);
    assert_eq!(cleared.chat_spec, None, "with_chat_spec(None) 应清除 spec");
}

#[test]
fn test_agent_loop_error_display() {
    let err = TianyanError::Custom(format!("agent_loop: 达到最大轮数限制：{}", 5));
    assert!(err.to_string().contains("5"));
}

// ── 完整循环测试（MockChatService + 真实 ToolRegistry） ────

use crate::common::types::TokenUsage as CommonTokenUsage;
use crate::common::types::{FunctionCall, Part, ToolCall, ToolCallType};
use crate::executor::SecurityPolicy;
use crate::model::types::{
    ChatChoice, ChatCompletionChunk, ChatCompletionResponse, ChunkChoice, DeltaContent,
    ToolCallDelta, ToolCallFunctionDelta,
};
use crate::model::MockChatService;

// 流式回归测试：AgentStreamChunk / StreamChunkType
use crate::agent::types::{AgentStreamChunk, StreamChunkType};

fn response_with(assistant: Message) -> ChatCompletionResponse {
    ChatCompletionResponse {
        id: "resp-1".to_string(),
        object: "chat.completion".to_string(),
        created: 0,
        model: "test".to_string(),
        choices: vec![ChatChoice {
            index: 0,
            message: assistant,
            finish_reason: Some("stop".to_string()),
        }],
        usage: CommonTokenUsage::default(),
    }
}

fn tool_call_msg(name: &str) -> Message {
    Message::assistant_with_tools(
        "",
        vec![ToolCall {
            id: format!("call_{}", name),
            call_type: ToolCallType::Function,
            function: FunctionCall {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        }],
    )
}

fn make_loop(mock: MockChatService, max_turns: usize) -> AgentLoop {
    let registry = ToolRegistry::new(SecurityPolicy::default());
    AgentLoop::new(
        Arc::new(mock),
        registry,
        Arc::new(MockSessionManager {
            last_usage: Arc::new(std::sync::Mutex::new(None)),
        }),
        AgentLoopConfig { max_turns },
    )
}
/// 构造带**真实 SessionStore + 工作集**的 AgentLoop（ADR-039：写路径经工作集，
/// 读路径经 store——落库断言与 usage 校准的数据源都是真实存储）。
///
/// 取代旧的「mock SessionManager 记录落库」辅助：直写路径已下线，落库观测必须
/// 走真实存储（否则测试永远观测不到消息，判别力归零）。
async fn make_loop_with_store_and_mock(
    mock: MockChatService,
    max_turns: usize,
    session_id: &str,
) -> (AgentLoop, Arc<crate::session::store::SessionStore>) {
    let db = crate::db::Database::open_in_memory().unwrap();
    db.init_schemas().await.unwrap();
    let store = crate::session::store::SessionStore::new(db).unwrap();
    store
        .create(session_id, &crate::session::types::SessionHeader::default())
        .await
        .unwrap();
    let working_sets = crate::agent::working_set::WorkingSetRegistry::new(Some(store.clone()));
    let registry = ToolRegistry::new(SecurityPolicy::default())
        .with_session_store(store.clone())
        .with_working_sets(working_sets);
    let agent_loop = AgentLoop::new(
        Arc::new(mock),
        registry,
        Arc::new(crate::session::PersistentSessionManager::new(store.clone())),
        AgentLoopConfig { max_turns },
    );
    (agent_loop, store)
}

/// 读取会话落库消息（断言数据源：真实存储）。
async fn load_persisted(
    store: &Arc<crate::session::store::SessionStore>,
    session_id: &str,
) -> Vec<StructuredMessage> {
    store
        .load(session_id)
        .await
        .unwrap()
        .map(|(_, msgs)| msgs)
        .unwrap_or_default()
}

/// 会话级模型选择的路由与用量归属回归（2026-09-29）：
/// - `provider` 命中的 per-provider 客户端池必须被使用（默认客户端零调用）；
/// - `usage_logs.provider` 记**本轮实际路由的 provider**（修复同名模型记错）。
#[tokio::test]
async fn test_loop_routes_chat_clients_and_usage_records_actual_provider() {
    let db = crate::db::Database::open_in_memory().unwrap();
    db.init_schemas().await.unwrap();
    let store = crate::session::store::SessionStore::new(db.clone()).unwrap();
    store
        .create("s-route", &crate::session::types::SessionHeader::default())
        .await
        .unwrap();
    let working_sets = crate::agent::working_set::WorkingSetRegistry::new(Some(store.clone()));
    let registry = ToolRegistry::new(SecurityPolicy::default())
        .with_session_store(store.clone())
        .with_working_sets(working_sets);
    let usage_log = UsageLog::new(db.clone()).unwrap();

    // 默认 mock 不可被调用（路由未命中即红）；provider "px" 的 mock 恰被调用一次
    let mut default_mock = MockChatService::new();
    default_mock.expect_chat_completion().times(0);
    let mut px_mock = MockChatService::new();
    px_mock
        .expect_chat_completion()
        .times(1)
        .returning(|_| Ok(response_with(Message::assistant("来自 px"))));

    let mut clients: HashMap<String, SharedChatService> = HashMap::new();
    let px_service: SharedChatService = Arc::new(px_mock);
    clients.insert("px".to_string(), px_service);

    let agent_loop = AgentLoop::new(
        Arc::new(default_mock),
        registry,
        Arc::new(crate::session::PersistentSessionManager::new(store.clone())),
        AgentLoopConfig { max_turns: 3 },
    )
    .with_usage_log(usage_log.clone())
    .with_default_chat_provider(Some("p0".to_string()))
    .with_chat_clients(clients);

    let mut messages = vec![Message::user("走 px")];
    let result = agent_loop
        .run(
            &mut messages,
            "s-route",
            None,
            "test-model",
            None,
            None,
            Some("px".to_string()),
        )
        .await
        .unwrap();
    match result {
        AgentLoopResult::Answer { content, .. } => assert_eq!(content, "来自 px"),
        other => panic!("期望 Answer，得到 {:?}", other),
    }

    // usage_logs：provider 归属 = 本轮路由的 provider（问题 2 回归）
    let conn = db.lock().await;
    let mut stmt = conn
        .prepare("SELECT provider, model FROM usage_logs ORDER BY id DESC LIMIT 1")
        .unwrap();
    let (provider, model): (String, String) =
        stmt.query_row([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(
        provider, "px",
        "usage 应记实际路由 provider（而非映射猜测）"
    );
    assert_eq!(model, "test-model");
}

#[tokio::test]
async fn test_run_completes_tool_loop() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion().returning(|req| {
        // 第一轮：仅 user 消息 → 返回工具调用（未知工具 → 工具错误结果）
        // 第二轮：user + assistant + tool → 返回最终回答
        if req.messages.len() <= 1 {
            Ok(response_with(tool_call_msg("nonexistent_tool")))
        } else {
            Ok(response_with(Message::assistant("最终回答")))
        }
    });
    let agent_loop = make_loop(mock, 5);

    let mut messages = vec![Message::user("帮我做点事")];
    let result = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();

    match result {
        AgentLoopResult::Answer { content, turns, .. } => {
            assert_eq!(content, "最终回答");
            assert_eq!(turns, 2);
        }
        other => panic!("期望 Answer，得到 {:?}", other),
    }
    // 循环结束后消息历史包含 user + assistant + tool + assistant
    assert!(messages.len() >= 4);
}

#[tokio::test]
async fn test_run_ask_user_executes_as_sync_tool() {
    // ask_user 是普通同步工具（对齐 DSH）：工具执行挂起等待用户回答，
    // 回答作为普通工具结果返回，loop 继续——无拦截/无独立澄清轮。
    use crate::agent::user_questions::UserQuestionService;

    let mut mock = MockChatService::new();
    mock.expect_chat_completion().times(2).returning(|req| {
        // 第一轮：ask_user 工具调用；第二轮：模型看到回答（工具结果）后给出最终答案
        let has_tool_result = req.messages.iter().any(|m| m.role == MessageRole::Tool);
        if has_tool_result {
            Ok(response_with(Message::assistant("最终回答")))
        } else {
            Ok(response_with(Message::assistant_with_tools(
                "",
                vec![ToolCall {
                    id: "call_ask".to_string(),
                    call_type: ToolCallType::Function,
                    function: FunctionCall {
                        name: "ask_user".to_string(),
                        arguments: r#"{"questions": [{"question": "你希望我怎么处理？"}]}"#
                            .to_string(),
                    },
                }],
            )))
        }
    });

    let service = Arc::new(UserQuestionService::new());
    let mut registry = ToolRegistry::new(SecurityPolicy::default());
    registry = registry.with_user_questions(service.clone());
    let agent_loop = AgentLoop::new(
        Arc::new(mock),
        registry,
        Arc::new(MockSessionManager {
            last_usage: Arc::new(std::sync::Mutex::new(None)),
        }),
        AgentLoopConfig { max_turns: 5 },
    );

    let mut messages = vec![Message::user("帮我决定一下")];
    let run_handle = tokio::spawn(async move {
        agent_loop
            .run(
                &mut messages,
                "session-1",
                None,
                "test-model",
                None,
                None,
                None,
            )
            .await
    });
    // 等 ask_user 工具执行注册等待通道，然后提交用户回答
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let submitted = service
        .submit(
            "session-1",
            serde_json::json!({
                "answers": [{"question": "你希望我怎么处理？", "answer": "方案A"}],
                "extra": "",
            }),
        )
        .await;
    assert!(submitted, "等待中的 ask_user 应收到回答");
    let result = run_handle.await.unwrap().unwrap();

    match result {
        AgentLoopResult::Answer { content, .. } => {
            assert_eq!(content, "最终回答", "模型看到回答后应给出最终答案");
        }
        other => panic!("期望 Answer，得到 {:?}", other),
    }
}

/// 回归测试：审批门控拒绝不再降级为追问——工具失败结果入史，
/// 模型看到错误后自行决策（可调用 ask_user 确认——模型自律，对齐 DSH）。
#[tokio::test]
async fn test_run_approval_denied_returns_tool_error() {
    use crate::config::ApprovalMode;
    use crate::executor::approval::{ApprovalWorkflow, ApprovalWorkflowConfig};
    use std::sync::Arc as StdArc;

    let mut mock = MockChatService::new();
    mock.expect_chat_completion().times(2).returning(|req| {
        // 第一轮：write_file 调用（Medium 风险 → 审批拒绝 → 工具失败结果）；
        // 第二轮：模型看到失败结果后给出最终回答（不再调用工具）
        let has_tool_result = req.messages.iter().any(|m| m.role == MessageRole::Tool);
        if has_tool_result {
            Ok(response_with(Message::assistant(
                "已了解，该操作需要用户确认",
            )))
        } else {
            Ok(response_with(Message::assistant_with_tools(
                "",
                vec![ToolCall {
                    id: "call_write".to_string(),
                    call_type: ToolCallType::Function,
                    function: FunctionCall {
                        name: "write_file".to_string(),
                        arguments: r#"{"path": "project/src/main.rs", "content": "fn main() {}"}"#
                            .to_string(),
                    },
                }],
            )))
        }
    });

    let mut registry = ToolRegistry::new(SecurityPolicy::default());
    registry =
        registry.with_approval_gate(StdArc::new(ApprovalWorkflow::new(ApprovalWorkflowConfig {
            // 确认模式（ADR-033）：Medium 风险无确认时拒绝（工具错误入史）。
            mode: ApprovalMode::Confirm,
            ..Default::default()
        })));
    let agent_loop = AgentLoop::new(
        Arc::new(mock),
        registry,
        Arc::new(MockSessionManager {
            last_usage: Arc::new(std::sync::Mutex::new(None)),
        }),
        AgentLoopConfig { max_turns: 5 },
    );

    let mut messages = vec![Message::user("请帮我写入文件")];
    let result = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();

    match result {
        AgentLoopResult::Answer { content, .. } => {
            assert_eq!(content, "已了解，该操作需要用户确认");
            // 工具失败结果已入史（模型看到了审批拒绝错误）
            assert!(
                messages.iter().any(|m| m.role == MessageRole::Tool),
                "审批拒绝的工具失败结果应入史"
            );
        }
        other => panic!("期望 Answer，得到 {:?}", other),
    }
}

#[tokio::test]
async fn test_run_empty_response_retries_then_completes() {
    // 空输出 = 正常结束（对齐 DSH：无工具调用即 completed）：
    // 普通轮重试一次（恢复机会），重试仍空 → Answer(空) 而非报错。
    let mut mock = MockChatService::new();
    mock.expect_chat_completion()
        .times(2)
        .returning(|_| Ok(response_with(Message::assistant(""))));
    let agent_loop = make_loop(mock, 5);

    let mut messages = vec![Message::user("你好")];
    let result = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    match result {
        AgentLoopResult::Answer { content, turns, .. } => {
            assert_eq!(content, "", "空输出应作为空回答结束");
            // 重试在同一轮内（turn 计数不增加）；mock times(2) 已验证 2 次 LLM 调用
            assert_eq!(turns, 1);
        }
        other => panic!("期望 Answer(空)，得到 {:?}", other),
    }
}

#[tokio::test]
async fn test_run_empty_response_wake_turn_retries_once() {
    // 唤醒轮与用户轮同构（统一循环框架）：空响应重试一次，
    // 重试仍空才按正常结束处理（不再有 allow_empty_answer 豁免）
    let mut mock = MockChatService::new();
    mock.expect_chat_completion()
        .times(2)
        .returning(|_| Ok(response_with(Message::assistant(""))));
    let agent_loop = make_loop(mock, 5);

    let mut messages = vec![Message::user("你好")];
    let result = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    match result {
        AgentLoopResult::Answer { content, turns, .. } => {
            assert_eq!(content, "");
            // 重试在同一轮内（turn 计数不增加）；mock times(2) 已验证 2 次 LLM 调用
            assert_eq!(turns, 1, "空响应重试一次后仍空才结束（同轮内重试）");
        }
        other => panic!("期望 Answer(空)，得到 {:?}", other),
    }
}

#[tokio::test]
async fn test_run_max_turns_exceeded() {
    let mut mock = MockChatService::new();
    // 每轮都返回工具调用 → 永远不结束 → 达到 max_turns 报错
    mock.expect_chat_completion()
        .returning(|_| Ok(response_with(tool_call_msg("nonexistent_tool"))));
    let agent_loop = make_loop(mock, 2);

    let mut messages = vec![Message::user("循环测试")];
    let err = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("最大轮数"));
}

#[tokio::test]
async fn test_run_llm_error_propagates() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion()
        .returning(|_| Err(TianyanError::Custom("模型服务错误：连接超时".to_string())));
    let agent_loop = make_loop(mock, 5);

    let mut messages = vec![Message::user("测试")];
    let err = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("LLM 调用失败"));
}

// ── 取消路径（cancel 标志） ──────────────────────────────────────

/// 预置取消标志：run 应在轮顶立即返回 Cancelled（不发起 LLM 调用）。
#[tokio::test]
async fn test_run_returns_cancelled_when_flag_pre_set() {
    // 不配置任何 LLM expectation：若循环发起调用会 panic
    let agent_loop = make_loop(MockChatService::new(), 5);
    let cancel = AtomicBool::new(true);

    let mut messages = vec![Message::user("测试")];
    let result = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            Some(&cancel),
            None,
            None,
        )
        .await
        .unwrap();

    assert!(
        matches!(result, AgentLoopResult::Cancelled { turns: 0, .. }),
        "预置取消应返回 Cancelled，实际: {:?}",
        result
    );
}

/// 流式中途取消：chunk 循环检测到 cancel 后中断，返回 Cancelled（而非错误）。
#[tokio::test]
async fn test_run_stream_returns_cancelled_mid_chunk() {
    use std::sync::atomic::Ordering;

    // mock 流式响应：发第一段后等待测试信号（期间测试置位 cancel）再发后续
    let (gate_tx, gate_rx) = tokio::sync::mpsc::channel::<()>(1);
    let mut gate_rx = Some(gate_rx);
    let mut mock = MockChatService::new();
    mock.expect_chat_completion_stream().returning(move |_| {
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(16);
        let mut gate_rx = gate_rx.take();
        tokio::spawn(async move {
            chunk_tx
                .send(Ok(stream_chunk(Some("第一段"), None, None)))
                .await
                .ok();
            if let Some(rx) = &mut gate_rx {
                rx.recv().await; // 等测试置位 cancel
            }
            chunk_tx
                .send(Ok(stream_chunk(Some("第二段"), None, None)))
                .await
                .ok();
            chunk_tx
                .send(Ok(stream_chunk(None, None, Some(TokenUsage::default()))))
                .await
                .ok();
        });
        Ok(chunk_rx)
    });
    let (agent_loop, store) = make_loop_with_store_and_mock(mock, 5, "session-1").await;

    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<AgentStreamChunk>>(8);
    let sender = StreamEventSender::new(tx);

    // 旁路任务：收到第一段 delta 后置位 cancel 并释放 mock 的 gate
    let cancel_clone = cancel.clone();
    let gate_tx = gate_tx.clone();
    let cancel_watcher = tokio::spawn(async move {
        while let Some(Ok(chunk)) = rx.recv().await {
            if chunk.chunk_type == StreamChunkType::Answer && !chunk.delta.is_empty() {
                cancel_clone.store(true, Ordering::Relaxed);
                gate_tx.send(()).await.ok();
                break;
            }
        }
    });

    let mut messages = vec![Message::user("测试")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            Some(&cancel),
            None,
            None,
        )
        .await
        .unwrap();
    cancel_watcher.await.ok();

    assert!(
        matches!(result, AgentLoopResult::Cancelled { .. }),
        "流式中途取消应返回 Cancelled，实际: {:?}",
        result
    );
    // 取消收尾（DSH“中断先于分发”对齐）：已收“第一段”以 interrupted 落库、
    // tool_calls 全丢（本测试无工具调用；工具调用丢弃见 finalize 单元测试）。
    let msgs = load_persisted(&store, "session-1").await;
    let persisted = msgs
        .iter()
        .find(|m| m.finish.as_deref() == Some("interrupted"))
        .expect("取消应落库 finish=interrupted 的 assistant 消息");
    assert_eq!(persisted.role, MessageRole::Assistant);
    assert!(
        persisted
            .parts
            .iter()
            .any(|p| matches!(p, Part::Text { text, .. } if text == "第一段")),
        "落库内容应包含取消前已交付的正文前缀"
    );
    assert!(
        !persisted
            .parts
            .iter()
            .any(|p| matches!(p, Part::ToolCall { .. })),
        "取消落库消息不得携带 tool_calls"
    );
}

/// 取消等待间隔（recv 阻塞间隙）：流已建立且已交付一段，但随后长时间无
/// 新 chunk——取消必须在等待间隔内生效（结构性取消；旧实现检查点在 recv
/// 之后，无新数据时取消不生效——本测试在旧实现下超时失败）。
#[tokio::test]
async fn test_run_stream_cancel_during_recv_wait() {
    use std::sync::atomic::Ordering;

    // mock 流式响应：发送第一段后保持通道静默（tx 不 drop——流仍"开着"、
    // 没有后续数据；模拟长思考 / 生成停顿期间的等待间隙）。
    let mut mock = MockChatService::new();
    mock.expect_chat_completion_stream().returning(|_| {
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            chunk_tx
                .send(Ok(stream_chunk(Some("第一段"), None, None)))
                .await
                .ok();
            // 静默保持：tx 存活但不发送（通道不关闭）——消费侧 recv 阻塞等待。
            std::future::pending::<()>().await;
        });
        Ok(chunk_rx)
    });
    let (agent_loop, store) = make_loop_with_store_and_mock(mock, 5, "session-1").await;

    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, _rx) = tokio::sync::mpsc::channel::<Result<AgentStreamChunk>>(8);
    let sender = StreamEventSender::new(tx);

    // 旁路：250ms 后置位取消（此时已处理完第一段、阻塞在等待下一块）。
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        cancel_clone.store(true, Ordering::Relaxed);
    });

    let mut messages = vec![Message::user("测试")];
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        agent_loop.run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            Some(&cancel),
            None,
            None,
        ),
    )
    .await
    .expect("取消应在等待间隔内生效（旧实现：recv 阻塞中取消不生效 → 超时）")
    .unwrap();

    assert!(
        matches!(result, AgentLoopResult::Cancelled { .. }),
        "流式等待间隙取消应返回 Cancelled，实际: {:?}",
        result
    );
    // 已交付前缀以 interrupted 落库（与 mid_chunk 取消同一收尾语义）
    let msgs = load_persisted(&store, "session-1").await;
    let persisted = msgs
        .iter()
        .find(|m| m.finish.as_deref() == Some("interrupted"))
        .expect("取消应落库 finish=interrupted 的 assistant 消息");
    assert!(
        persisted
            .parts
            .iter()
            .any(|p| matches!(p, Part::Text { text, .. } if text == "第一段")),
        "落库内容应包含取消前已交付的正文前缀"
    );
}

// ── 取消收尾（finalize_streamed_turn 单元测试，DSH 对齐） ─────────

/// 取消收尾：已收正文/推理保留（已交付前缀），tool_calls 全部丢弃
/// （含未闭合参数的流式半截调用）。
#[test]
fn test_finalize_cancelled_drops_tool_calls_keeps_delivered_prefix() {
    let accum = StreamAccum {
        content: "正在调用".to_string(),
        reasoning: "先读文件".to_string(),
        // 未闭合参数（流式中断在参数中途）——取消收尾仍须整体丢弃
        tool_calls: std::collections::BTreeMap::from([(
            0usize,
            (
                "call_1".to_string(),
                "read_file".to_string(),
                "{\"path\": \"src/ma".to_string(),
            ),
        )]),
        usage: None,
        stream_error: None,
        finish_reason: None,
        updated_input: None,
        cancelled: true,
        perf: Default::default(),
    };
    let (msg, _usage, finish, _input, cancelled_turn, _perf) =
        AgentLoop::finalize_streamed_turn(accum, &[Message::user("测试")], "test-model", None)
            .unwrap();
    assert!(cancelled_turn, "取消收尾标记应为 true");
    assert_eq!(msg.content, "正在调用");
    assert_eq!(msg.reasoning_content.as_deref(), Some("先读文件"));
    assert!(
        msg.tool_calls.is_none(),
        "取消收尾必须丢弃全部 tool_calls（保留就须捏造结果）"
    );
    assert_eq!(finish.as_deref(), Some("interrupted"));
}

/// 取消收尾：完全无内容（含仅有半截 tool_calls）→ 按取消上抛（不落库）。
#[test]
fn test_finalize_cancelled_without_content_is_cancel_error() {
    let accum = StreamAccum {
        content: String::new(),
        reasoning: String::new(),
        tool_calls: std::collections::BTreeMap::from([(
            0usize,
            (
                "call_1".to_string(),
                "read_file".to_string(),
                "{\"pa".to_string(),
            ),
        )]),
        usage: None,
        stream_error: None,
        finish_reason: None,
        updated_input: None,
        cancelled: true,
        perf: Default::default(),
    };
    let err =
        AgentLoop::finalize_streamed_turn(accum, &[Message::user("测试")], "test-model", None)
            .unwrap_err();
    assert!(
        err.to_string().contains("任务已取消"),
        "无内容取消应上抛取消错误，实际: {err}"
    );
}

/// 取消收尾：纯空白文本/推理按无内容处理（对齐 DSH interruptedBlocks 过滤）。
#[test]
fn test_finalize_cancelled_blank_only_dropped() {
    let accum = StreamAccum {
        content: "  \n".to_string(),
        reasoning: " ".to_string(),
        tool_calls: std::collections::BTreeMap::new(),
        usage: None,
        stream_error: None,
        finish_reason: None,
        updated_input: None,
        cancelled: true,
        perf: Default::default(),
    };
    let err =
        AgentLoop::finalize_streamed_turn(accum, &[Message::user("测试")], "test-model", None)
            .unwrap_err();
    assert!(err.to_string().contains("任务已取消"));
}

/// 取消收尾：正文非空白 + 推理纯空白 → 推理丢弃、正文保留。
#[test]
fn test_finalize_cancelled_blank_reasoning_dropped() {
    let accum = StreamAccum {
        content: "你好".to_string(),
        reasoning: "\n ".to_string(),
        tool_calls: std::collections::BTreeMap::new(),
        usage: None,
        stream_error: None,
        finish_reason: None,
        updated_input: None,
        cancelled: true,
        perf: Default::default(),
    };
    let (msg, _usage, _finish, _input, cancelled_turn, _perf) =
        AgentLoop::finalize_streamed_turn(accum, &[Message::user("测试")], "test-model", None)
            .unwrap();
    assert!(cancelled_turn);
    assert_eq!(msg.content, "你好");
    assert!(
        msg.reasoning_content.is_none(),
        "纯空白推理应被过滤（视为无内容）"
    );
}

// ── 流式回归测试（run_stream） ──────────────────────────────────

/// 构造单个流式 chunk（文本 / tool_call delta / usage 三选一组合）。
fn stream_chunk(
    content: Option<&str>,
    tool_calls: Option<Vec<ToolCallDelta>>,
    usage: Option<TokenUsage>,
) -> ChatCompletionChunk {
    stream_chunk_with_finish(content, tool_calls, usage, None)
}

/// 构造携带 finish_reason 的流式 chunk（OpenAI 语义：最终 chunk 携带）。
fn stream_chunk_with_finish(
    content: Option<&str>,
    tool_calls: Option<Vec<ToolCallDelta>>,
    usage: Option<TokenUsage>,
    finish_reason: Option<&str>,
) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: "chunk-1".to_string(),
        object: "chat.completion.chunk".to_string(),
        created: 0,
        model: "test".to_string(),
        choices: vec![ChunkChoice {
            index: 0,
            delta: DeltaContent {
                role: None,
                content: content.map(|s| s.to_string()),
                reasoning_content: None,
                tool_calls,
            },
            finish_reason: finish_reason.map(|s| s.to_string()),
        }],
        usage,
    }
}

/// 构造仅携带 reasoning_content 的流式 chunk（思考模型的推理段）。
fn stream_chunk_with_reasoning(reasoning: Option<&str>) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: "chunk-r".to_string(),
        object: "chat.completion.chunk".to_string(),
        created: 0,
        model: "test".to_string(),
        choices: vec![ChunkChoice {
            index: 0,
            delta: DeltaContent {
                role: None,
                content: None,
                reasoning_content: reasoning.map(|s| s.to_string()),
                tool_calls: None,
            },
            finish_reason: None,
        }],
        usage: None,
    }
}

/// mock 固定 chunk 序列的流式响应（每次调用重放同一序列）。
fn stream_mock(chunks: Vec<ChatCompletionChunk>) -> MockChatService {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion_stream().returning(move |_| {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        for chunk in &chunks {
            tx.try_send(Ok(chunk.clone())).unwrap();
        }
        Ok(rx)
    });
    mock
}

/// 收集 stream_sender 上所有 Answer 类型 delta。
async fn collect_answer_deltas(
    mut rx: tokio::sync::mpsc::Receiver<Result<AgentStreamChunk>>,
) -> Vec<String> {
    let mut deltas = Vec::new();
    while let Some(Ok(chunk)) = rx.recv().await {
        if chunk.chunk_type == StreamChunkType::Answer {
            deltas.push(chunk.delta);
        }
    }
    deltas
}

/// 收集 stream_sender 上所有 RequestPerf 事件（TTFT / 总耗时）。
async fn collect_request_perf(
    mut rx: tokio::sync::mpsc::Receiver<Result<AgentStreamChunk>>,
) -> Vec<AgentStreamChunk> {
    let mut out = Vec::new();
    while let Some(Ok(chunk)) = rx.recv().await {
        if chunk.chunk_type == StreamChunkType::RequestPerf {
            out.push(chunk);
        }
    }
    out
}

/// 请求性能：每轮流式调用下发一次 RequestPerf（TTFT / 总耗时 / 输出 token）。
///
/// 底部统计条据此展示「最近一次请求」的 TTFT 与生成速度——缺失会导致
/// 该展示永不出现（静默降级，无报错）。
///
/// **回归点（实测 bug）**：事件必须在 usage **兜底估算之后**发送。网关不返回
/// 流式 usage 时（opencode / ollama 兼容层）`accum.usage` 为 None——若提前发送，
/// 输出 token 只能是 0，前端据此判定"无生成速度"，界面只剩 `TTFT 4.9s`。
#[tokio::test]
async fn test_run_stream_emits_request_perf() {
    let chunks = vec![
        stream_chunk(Some("你好"), None, None),
        stream_chunk(Some("！"), None, None),
    ];
    let agent_loop = make_loop(stream_mock(chunks), 5);

    let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("性能测试")];
    let _ = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let perfs = collect_request_perf(event_rx).await;
    assert_eq!(perfs.len(), 1, "每轮流式调用应下发一次 RequestPerf");
    let p = &perfs[0];
    let ttft = p.ttft_ms.expect("有内容 token 时 TTFT 必须存在");
    let duration = p.duration_ms.expect("总耗时必须存在");
    assert!(
        duration >= ttft,
        "总耗时不得小于 TTFT（{duration} vs {ttft}）"
    );
    // 网关未返回 usage → 由 finalize_streamed_turn 的估算兜底；事件必须带
    // 兜底**之后**的值（>0），否则前端不显示生成速度（本测试即该 bug 的回归）
    let completion = p.perf_completion_tokens.unwrap_or(0);
    assert!(
        completion > 0,
        "网关未返回 usage 时应带兜底估算的输出 token（提前发送会得 0 → 界面无 tok/s）"
    );
    // 会话累计：本测试的 AgentLoop 未装配 usage_log → 累计为 None
    // （前端保留旧值；装配后会带权威聚合值，见 UsageLog 单测）
    assert!(
        p.session_totals.is_none(),
        "未装配 usage_log 时不应带会话累计"
    );
}

/// 纯 tool_calls 轮的 TTFT：没有正文/思考增量，但首个 tool_call delta 就是
/// 「模型开始输出」——必须计入首 token。漏计会让界面显示 `TTFT —`
/// （实测 bug：工具轮 TTFT 恒 None，只有 tok/s 没有 TTFT）。
#[tokio::test]
async fn test_run_stream_tool_call_only_turn_records_ttft() {
    let chunks = vec![stream_chunk(
        None,
        Some(vec![ToolCallDelta {
            index: 0,
            id: Some("call_1".to_string()),
            call_type: Some("function".to_string()),
            function: Some(ToolCallFunctionDelta {
                name: Some("grep".to_string()),
                arguments: Some(r#"{"pattern":"x"}"#.to_string()),
            }),
        }]),
        None,
    )];
    // max_turns=1：一轮工具调用后达上限（不产生第二轮事件），聚焦本轮 perf
    let agent_loop = make_loop(stream_mock(chunks), 1);

    let (event_tx, event_rx) = tokio::sync::mpsc::channel(32);
    let sender = StreamEventSender::new(event_tx);
    let mut messages = vec![Message::user("工具轮性能")];
    let _ = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-tc",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await;

    let perfs = collect_request_perf(event_rx).await;
    assert_eq!(perfs.len(), 1, "工具轮也应下发一次 RequestPerf");
    assert!(
        perfs[0].ttft_ms.is_some(),
        "纯 tool_calls 轮必须记录 TTFT（首个 tool_call delta 即首 token；否则界面显示 TTFT —）"
    );
}

/// 流式路径：多 chunk 文本累积 —— 最终消息内容 = 各 chunk 拼接。
#[tokio::test]
async fn test_run_stream_accumulates_multi_chunk_content() {
    let chunks = vec![
        stream_chunk(Some("你好"), None, None),
        stream_chunk(Some("，世界"), None, None),
        stream_chunk(Some("！"), None, None),
    ];
    let agent_loop = make_loop(stream_mock(chunks), 5);

    let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("流式测试")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();

    match result {
        AgentLoopResult::Answer { content, turns, .. } => {
            assert_eq!(content, "你好，世界！");
            assert_eq!(turns, 1);
        }
        other => panic!("期望 Answer，得到 {:?}", other),
    }

    // chunk 顺序：stream_sender 收到的 answer_delta 顺序与发送一致
    let deltas = collect_answer_deltas(event_rx).await;
    assert_eq!(deltas, vec!["你好", "，世界", "！"]);
}

/// 流式路径：reasoning_content delta 累积进 assistant 消息并逐段推送
/// Thought 事件（修复思考模型推理内容被静默丢弃导致的空响应误判）。
#[tokio::test]
async fn test_run_stream_accumulates_reasoning_and_emits_thought() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion_stream().returning(|_| {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        // 思考段：仅 reasoning_content（无正文、无 tool_calls）
        tx.try_send(Ok(stream_chunk_with_reasoning(Some("先分析项目结构"))))
            .unwrap();
        tx.try_send(Ok(stream_chunk_with_reasoning(Some("再检查测试"))))
            .unwrap();
        // 正文段
        tx.try_send(Ok(stream_chunk(Some("审查完成"), None, None)))
            .unwrap();
        Ok(rx)
    });
    let agent_loop = make_loop(mock, 5);

    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("审查项目")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();

    // 最终回答不受推理段影响
    match result {
        AgentLoopResult::Answer { content, .. } => assert_eq!(content, "审查完成"),
        other => panic!("期望 Answer，得到 {:?}", other),
    }

    // assistant 消息携带累积的 reasoning_content（供后续轮次/持久化使用）
    let persisted = messages
        .iter()
        .find(|m| m.role == MessageRole::Assistant)
        .expect("应存在 assistant 消息");
    assert_eq!(
        persisted.reasoning_content.as_deref(),
        Some("先分析项目结构再检查测试")
    );

    // Thought 事件按推理段顺序实时推送（前端 thinking 渲染）
    let mut thoughts = Vec::new();
    while let Some(Ok(chunk)) = event_rx.recv().await {
        if chunk.chunk_type == StreamChunkType::Thought {
            thoughts.push(chunk.delta);
        }
    }
    assert_eq!(thoughts, vec!["先分析项目结构", "再检查测试"]);
}

/// 流式路径：同一 chunk 同时携带 reasoning_content 与 content（推理→正文
/// 切换边界）时，Thought 事件必须先于 Answer 事件——否则前端出现
/// "思考未结束正文已插入"的乱序。
#[tokio::test]
async fn test_run_stream_reasoning_before_content_in_same_chunk() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion_stream().returning(|_| {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        // 边界 chunk：同一 delta 同时携带 reasoning 结尾与正文开头
        tx.try_send(Ok(ChatCompletionChunk {
            id: "chunk-edge".to_string(),
            object: "chat.completion.chunk".to_string(),
            created: 0,
            model: "test".to_string(),
            choices: vec![ChunkChoice {
                index: 0,
                delta: DeltaContent {
                    role: None,
                    content: Some("正文开头".to_string()),
                    reasoning_content: Some("思考结尾".to_string()),
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        }))
        .unwrap();
        tx.try_send(Ok(stream_chunk(Some("正文继续"), None, None)))
            .unwrap();
        tx.try_send(Ok(stream_chunk(None, None, Some(TokenUsage::default()))))
            .unwrap();
        Ok(rx)
    });
    let agent_loop = make_loop(mock, 5);

    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("测试")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    match result {
        AgentLoopResult::Answer { content, .. } => assert_eq!(content, "正文开头正文继续"),
        other => panic!("期望 Answer，得到 {:?}", other),
    }

    // 事件顺序：Thought 必须先于 Answer（同一 chunk 内 reasoning 先发）
    let mut order = Vec::new();
    while let Some(Ok(chunk)) = event_rx.recv().await {
        match chunk.chunk_type {
            StreamChunkType::Thought => order.push("thought"),
            StreamChunkType::Answer => order.push("answer"),
            _ => {}
        }
    }
    assert_eq!(order, vec!["thought", "answer", "answer"]);
}

/// 流式路径：tool_calls delta 按 index 累积 —— 分片 id/name/arguments 最终完整。
#[tokio::test]
async fn test_run_stream_accumulates_tool_call_deltas() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion_stream().returning(|req| {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        if req.messages.len() <= 1 {
            // 第一轮：tool_call 分片 —— id/name 在首个 delta，arguments 分两次累积
            let chunks = [
                stream_chunk(
                    None,
                    Some(vec![ToolCallDelta {
                        index: 0,
                        id: Some("call_abc".to_string()),
                        call_type: Some("function".to_string()),
                        function: Some(ToolCallFunctionDelta {
                            name: Some("get_weather".to_string()),
                            arguments: Some(String::new()),
                        }),
                    }]),
                    None,
                ),
                stream_chunk(
                    None,
                    Some(vec![ToolCallDelta {
                        index: 0,
                        id: None,
                        call_type: None,
                        function: Some(ToolCallFunctionDelta {
                            name: None,
                            arguments: Some(r#"{"city":"#.to_string()),
                        }),
                    }]),
                    None,
                ),
                stream_chunk(
                    None,
                    Some(vec![ToolCallDelta {
                        index: 0,
                        id: None,
                        call_type: None,
                        function: Some(ToolCallFunctionDelta {
                            name: None,
                            arguments: Some("\"北京\"}".to_string()),
                        }),
                    }]),
                    None,
                ),
            ];
            for chunk in chunks {
                tx.try_send(Ok(chunk)).unwrap();
            }
        } else {
            // 第二轮：最终回答
            tx.try_send(Ok(stream_chunk(Some("天气：晴"), None, None)))
                .unwrap();
        }
        Ok(rx)
    });
    let agent_loop = make_loop(mock, 5);

    let (event_tx, _event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("北京天气如何？")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();

    match result {
        AgentLoopResult::Answer { content, turns, .. } => {
            assert_eq!(content, "天气：晴");
            assert_eq!(turns, 2);
        }
        other => panic!("期望 Answer，得到 {:?}", other),
    }

    // 第一轮累积的 assistant 消息应包含完整的 ToolCall（id/name/arguments 拼接）
    let assistant_msg = &messages[1];
    let tool_calls = assistant_msg
        .tool_calls
        .as_ref()
        .expect("第一轮应有 tool_calls");
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].id, "call_abc");
    assert_eq!(tool_calls[0].function.name, "get_weather");
    assert_eq!(tool_calls[0].function.arguments, r#"{"city":"北京"}"#);
}

/// 流式路径：工具轮 usage 事件逐轮下发——前端本地消息每轮都带 usage，
/// 会话消耗汇总（sumSessionUsage）不漏计中间轮输入（每轮都是完整上下文
/// 重发，O(n²) 量级）。工具轮事件 delta 为空、is_complete=false，
/// 最终轮仍由 send_complete 携带 usage。
#[tokio::test]
async fn test_run_stream_emits_usage_per_tool_turn() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion_stream().returning(|req| {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        if req.messages.len() <= 1 {
            // 第一轮：工具调用 + usage（完整上下文输入 1000，缓存命中 800）
            tx.try_send(Ok(stream_chunk(
                None,
                Some(vec![ToolCallDelta {
                    index: 0,
                    id: Some("call_abc".to_string()),
                    call_type: Some("function".to_string()),
                    function: Some(ToolCallFunctionDelta {
                        name: Some("get_weather".to_string()),
                        arguments: Some("{}".to_string()),
                    }),
                }]),
                None,
            )))
            .unwrap();
            tx.try_send(Ok(stream_chunk(
                None,
                None,
                Some(TokenUsage::new(1000, 20)),
            )))
            .unwrap();
        } else {
            // 第二轮：最终回答 + usage（上下文增长到 1200）
            tx.try_send(Ok(stream_chunk(Some("天气：晴"), None, None)))
                .unwrap();
            tx.try_send(Ok(stream_chunk(
                None,
                None,
                Some(TokenUsage::new(1200, 30)),
            )))
            .unwrap();
        }
        Ok(rx)
    });
    let agent_loop = make_loop(mock, 5);

    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("北京天气如何？")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();

    match result {
        AgentLoopResult::Answer { content, turns, .. } => {
            assert_eq!(content, "天气：晴");
            assert_eq!(turns, 2);
        }
        other => panic!("期望 Answer，得到 {:?}", other),
    }

    // 收集全部 usage 事件：工具轮（delta 空、非 complete）在 loop 内部下发；
    // 最终轮 complete 事件由上层 run_agent_turn::apply_loop_result 发送
    // （不在 run_stream 范围内），此处只断言工具轮事件。
    let mut usage_events: Vec<(bool, usize)> = Vec::new();
    while let Some(Ok(chunk)) = event_rx.recv().await {
        if let Some(u) = chunk.token_usage {
            usage_events.push((chunk.is_complete, u.prompt_tokens));
        }
    }
    assert_eq!(
        usage_events,
        vec![(false, 1000)],
        "工具轮应下发 usage 事件（非 complete）；最终轮由上层 send_complete 下发"
    );
}

/// 流式路径：已有部分内容后流中断 —— 保留已收内容为截断输出
/// （finish=length），不再整体报错（对齐 DSH 中断不丢内容）。
#[tokio::test]
async fn test_run_stream_mid_stream_error_keeps_partial() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion_stream().returning(|_| {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tx.try_send(Ok(stream_chunk(Some("部分回答"), None, None)))
            .unwrap();
        tx.try_send(Ok(stream_chunk(Some("继续"), None, None)))
            .unwrap();
        // 第 2 个 chunk 之后流中断
        tx.try_send(Err(TianyanError::Custom("网络中断".to_string())))
            .unwrap();
        Ok(rx)
    });
    let agent_loop = make_loop(mock, 5);

    let (event_tx, _event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("测试")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    match result {
        AgentLoopResult::Answer { content, .. } => {
            assert_eq!(content, "部分回答继续", "应保留已收内容");
        }
        other => panic!("应返回 Answer（保留部分内容），得到 {other:?}"),
    }
}

/// 流式路径：无任何内容时流中断 —— 按失败上报（无内容可保留）。
#[tokio::test]
async fn test_run_stream_immediate_error_returns_custom() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion_stream().returning(|_| {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tx.try_send(Err(TianyanError::Custom("网络中断".to_string())))
            .unwrap();
        Ok(rx)
    });
    let agent_loop = make_loop(mock, 5);

    let (event_tx, _event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("测试")];
    let err = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("agent_loop"), "应含 agent_loop 前缀：{msg}");
    assert!(msg.contains("LLM 调用失败"), "应含 LLM 调用失败：{msg}");
    assert!(msg.contains("流式接收中断"), "应含流式接收中断：{msg}");
}

/// 流式路径：usage 在最后 chunk —— 最终 token 统计正确。
#[tokio::test]
async fn test_run_stream_usage_from_final_chunk() {
    let chunks = vec![
        stream_chunk(Some("你好"), None, None),
        stream_chunk(Some("世界"), None, Some(TokenUsage::new(100, 50))),
    ];
    let agent_loop = make_loop(stream_mock(chunks), 5);

    let (event_tx, _event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("流式测试")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();

    match result {
        AgentLoopResult::Answer { total_tokens, .. } => {
            assert_eq!(total_tokens.prompt_tokens, 100);
            assert_eq!(total_tokens.completion_tokens, 50);
            assert_eq!(total_tokens.total_tokens, 150);
        }
        other => panic!("期望 Answer，得到 {:?}", other),
    }
}

/// 流式路径：answer_delta 顺序与发送 chunk 顺序一致。
#[tokio::test]
async fn test_run_stream_answer_delta_order_preserved() {
    let chunks = vec![
        stream_chunk(Some("A"), None, None),
        stream_chunk(Some("B"), None, None),
        stream_chunk(Some("C"), None, None),
        stream_chunk(Some("D"), None, None),
    ];
    let agent_loop = make_loop(stream_mock(chunks), 5);

    let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("顺序测试")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(result, AgentLoopResult::Answer { .. }));

    let deltas = collect_answer_deltas(event_rx).await;
    assert_eq!(deltas, vec!["A", "B", "C", "D"]);
}

// ── finish_reason 链路（T4） ─────────────────────────────────

/// 非流式路径：响应 choice 的 finish_reason → 持久化 StructuredMessage.finish。
#[tokio::test]
async fn test_run_persists_finish_reason() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion().returning(|_| {
        let mut resp = response_with(Message::assistant("完成"));
        resp.choices[0].finish_reason = Some("length".to_string());
        Ok(resp)
    });
    let agent_loop = make_loop(mock, 5);

    let mut messages = vec![Message::user("测试")];
    let result = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();

    match result {
        AgentLoopResult::Answer {
            persisted_message, ..
        } => {
            assert_eq!(persisted_message.finish.as_deref(), Some("length"));
        }
        other => panic!("期望 Answer，得到 {:?}", other),
    }
}

/// 流式路径：最终 chunk 的 finish_reason=stop → 持久化消息 finish。
#[tokio::test]
async fn test_run_stream_persists_finish_reason() {
    let chunks = vec![
        stream_chunk(Some("你好"), None, None),
        stream_chunk_with_finish(Some("世界"), None, None, Some("stop")),
    ];
    let agent_loop = make_loop(stream_mock(chunks), 5);

    let (event_tx, _event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("流式测试")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();

    match result {
        AgentLoopResult::Answer {
            persisted_message, ..
        } => {
            assert_eq!(persisted_message.finish.as_deref(), Some("stop"));
        }
        other => panic!("期望 Answer，得到 {:?}", other),
    }
}

/// 流式路径：全部 chunk 无 finish_reason → finish 为 None（行为不变兼容）。
#[tokio::test]
async fn test_run_stream_no_finish_reason_keeps_none() {
    let chunks = vec![
        stream_chunk(Some("你好"), None, None),
        stream_chunk(Some("世界"), None, None),
    ];
    let agent_loop = make_loop(stream_mock(chunks), 5);

    let (event_tx, _event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("流式测试")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();

    match result {
        AgentLoopResult::Answer {
            persisted_message, ..
        } => {
            assert_eq!(persisted_message.finish, None);
        }
        other => panic!("期望 Answer，得到 {:?}", other),
    }
}

// ── 动态 max_tokens（T6） ────────────────────────────────────

/// 128k/16k 规格的模型规格，供 T6 测试复用。
fn spec_128k_16k() -> ModelSpec {
    ModelSpec {
        context_length: 128_000,
        max_output_tokens: 16_000,
        max_input_tokens: 112_000,
    }
}

/// 事故配置（ollama/deepseek-v4.1-flash）：1M 窗口 / 384K 输出上限。
fn spec_1m_384k() -> ModelSpec {
    ModelSpec {
        context_length: 1_000_000,
        max_output_tokens: 384_000,
        max_input_tokens: 968_000,
    }
}

/// 非流式：小消息 + 128k 规格 → 请求带 max_tokens = Some(16_000)（预算远超 cap）。
#[tokio::test]
async fn test_run_sets_dynamic_max_tokens_with_spec() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion().returning(|req| {
        assert_eq!(
            req.max_tokens,
            Some(16_000),
            "小消息 + 128k 窗口应达到输出上限 16_000"
        );
        Ok(response_with(Message::assistant("回答")))
    });
    let agent_loop = make_loop(mock, 5).with_chat_spec(Some(spec_128k_16k()));

    let mut messages = vec![Message::user("帮我做点事")];
    let result = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(result, AgentLoopResult::Answer { .. }));
}

/// 校准跨轮：首轮响应 usage.prompt_tokens=120_000 → 次轮 max_tokens=4096
/// （剩余 8_000×0.9=7_200 → pow2_floor=4096）。
#[tokio::test]
async fn test_run_calibrates_max_tokens_from_prior_usage() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in_mock = calls.clone();
    let mut mock = MockChatService::new();
    mock.expect_chat_completion()
        .times(2)
        .returning(
            move |req| match calls_in_mock.fetch_add(1, Ordering::Relaxed) {
                0 => {
                    assert_eq!(
                        req.max_tokens,
                        Some(16_000),
                        "首轮无实测输入 → 估算 → 达到输出上限"
                    );
                    let mut resp = response_with(Message::assistant("第一轮"));
                    resp.usage = CommonTokenUsage::new(120_000, 0);
                    Ok(resp)
                }
                _ => {
                    assert_eq!(
                        req.max_tokens,
                        Some(4_096),
                        "120_000 实测 → 剩余 8_000×0.9=7_200 → pow2_floor=4096"
                    );
                    Ok(response_with(Message::assistant("第二轮")))
                }
            },
        );
    // ADR-039：写路径经工作集 + 读路径经真实 store（usage 校准的数据源）
    let (agent_loop, _store) = make_loop_with_store_and_mock(mock, 5, "session-1").await;
    let agent_loop = agent_loop.with_chat_spec(Some(spec_128k_16k()));

    let mut messages = vec![Message::user("帮我做点事")];
    let r1 = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let r2 = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(r1, AgentLoopResult::Answer { .. }));
    assert!(matches!(r2, AgentLoopResult::Answer { .. }));
    assert_eq!(calls.load(Ordering::Relaxed), 2, "应恰好发起两次请求");
}

/// 换 model 后旧实测值失效（对齐 DSH token-meter：header 不匹配时全量重估）：
/// model A 记录实测 120_000 → 切到 model B 后 max_tokens 应回到估算值（16_000），
/// 而不是复用 A 的实测值（不同模型分词/计费口径不同）。
#[tokio::test]
async fn test_run_prior_usage_invalidated_on_model_switch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in_mock = calls.clone();
    let mut mock = MockChatService::new();
    mock.expect_chat_completion()
        .times(2)
        .returning(
            move |req| match calls_in_mock.fetch_add(1, Ordering::Relaxed) {
                0 => {
                    assert_eq!(
                        req.max_tokens,
                        Some(16_000),
                        "model A 首轮无实测 → 估算 → 达到输出上限"
                    );
                    let mut resp = response_with(Message::assistant("A 轮"));
                    resp.usage = CommonTokenUsage::new(120_000, 0);
                    Ok(resp)
                }
                _ => {
                    assert_eq!(
                        req.max_tokens,
                        Some(16_000),
                        "切到 model B 后旧实测值失效 → 回到估算上限，而非 4096"
                    );
                    Ok(response_with(Message::assistant("B 轮")))
                }
            },
        );
    let agent_loop = make_loop(mock, 5).with_chat_spec(Some(spec_128k_16k()));

    let mut messages = vec![Message::user("帮我做点事")];
    let r1 = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "model-a",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let r2 = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "model-b",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(r1, AgentLoopResult::Answer { .. }));
    assert!(matches!(r2, AgentLoopResult::Answer { .. }));
    assert_eq!(calls.load(Ordering::Relaxed), 2, "应恰好发起两次请求");
}

/// 流式：with_stream(true) 请求同样携带 max_tokens = Some(16_000)。
#[tokio::test]
async fn test_run_stream_sets_dynamic_max_tokens_with_spec() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion_stream().returning(|req| {
        assert_eq!(
            req.max_tokens,
            Some(16_000),
            "流式请求应携带动态 max_tokens"
        );
        assert_eq!(req.stream, Some(true));
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tx.try_send(Ok(stream_chunk(Some("你好"), None, None)))
            .unwrap();
        Ok(rx)
    });
    let agent_loop = make_loop(mock, 5).with_chat_spec(Some(spec_128k_16k()));

    let (event_tx, _event_rx) = tokio::sync::mpsc::channel(16);
    let sender = StreamEventSender::new(event_tx);

    let mut messages = vec![Message::user("流式测试")];
    let result = agent_loop
        .run_stream(
            &mut messages,
            sender,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(result, AgentLoopResult::Answer { .. }));
}

/// 1024 门槛：会话恢复的实测输入使剩余预算 < 1024 → 返回 Err 且不发送请求。
#[tokio::test]
async fn test_run_errors_when_budget_below_min() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion()
        .returning(|_| panic!("预算不足时不应发送请求"));
    // 会话最后一条消息带 usage（实测输入恢复源）：
    // 剩余 1137 × 0.9 = 1023 → pow2_floor = 512 < 1024 → dynamic_max_tokens 返回 None
    let registry = ToolRegistry::new(SecurityPolicy::default());
    let agent_loop = AgentLoop::new(
        Arc::new(mock),
        registry,
        Arc::new(MockSessionManager {
            last_usage: Arc::new(std::sync::Mutex::new(Some(128_000 - 1137))),
        }),
        AgentLoopConfig { max_turns: 5 },
    )
    .with_chat_spec(Some(spec_128k_16k()));

    let mut messages = vec![Message::user("测试")];
    let err = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("上下文预算不足"),
        "错误应提示预算不足，实际: {err}"
    );
}

/// 无规格：chat_spec=None → 不设 max_tokens、不报错（行为保持现状）。
#[tokio::test]
async fn test_run_without_spec_skips_max_tokens() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion().returning(|req| {
        assert_eq!(req.max_tokens, None, "无 chat_spec 时不应设置 max_tokens");
        Ok(response_with(Message::assistant("回答")))
    });
    let agent_loop = make_loop(mock, 5); // 默认 chat_spec = None

    let mut messages = vec![Message::user("测试")];
    let result = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(result, AgentLoopResult::Answer { .. }));
}

/// 会话返回固定消息列表的 SessionManager（实测输入恢复回归的注入点；
/// 与 `MockSessionManager` 不同——可直接构造带压缩点的消息序列）。
struct FixedSessionManager {
    messages: Vec<StructuredMessage>,
}

#[async_trait]
impl SessionManager for FixedSessionManager {
    // ADR-039：破坏性写不在 trait 上（写路径唯一入口 = 会话工作集）
    async fn create_session(&self, id: &str, _message: Message) -> Result<Session> {
        Ok(Session::new(id))
    }
    async fn get_session(&self, id: &str) -> Result<Option<Session>> {
        let mut session = Session::new(id);
        session.messages = self.messages.clone();
        Ok(Some(session))
    }
    async fn list_sessions(&self) -> Result<Vec<Session>> {
        Ok(vec![])
    }
}

/// 回归（"预算不足 1024"事故，double count）：实测输入恢复取 prompt 侧
/// input（已含缓存命中，`cache.read` 为其子集）——旧口径 `input + cache.read`
/// 把缓存命中重复计一遍（≈真实×2）。事故数据：input=593_399、cache.read=
/// 592_128 → 旧口径 1_185_527 越过 1M 窗口 → dynamic_max_tokens 返回 None →
/// "上下文预算不足（不足 1024 tokens）"。修复后剩余 406_601 × 0.9 = 365_940
/// → pow2_floor = 262_144，请求正常携带 max_tokens 发出。
#[tokio::test]
async fn test_run_recovery_does_not_double_count_cached_input() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion().returning(|req| {
        assert_eq!(
            req.max_tokens,
            Some(262_144),
            "input=593_399（含 592_128 缓存）→ 预算 262_144；旧口径会误报预算不足"
        );
        Ok(response_with(Message::assistant("回答")))
    });

    let mut sm = StructuredMessage::from_message(
        &Message::assistant("历史回复"),
        "session-1",
        None,
        Some(CommonTokenUsage::new(593_399, 0)),
    );
    sm.tokens.cache.read = 592_128;
    sm.model_id = Some("test-model".to_string());

    let agent_loop = AgentLoop::new(
        Arc::new(mock),
        ToolRegistry::new(SecurityPolicy::default()),
        Arc::new(FixedSessionManager { messages: vec![sm] }),
        AgentLoopConfig { max_turns: 5 },
    )
    .with_chat_spec(Some(spec_1m_384k()));

    let mut messages = vec![Message::user("继续")];
    let result = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(result, AgentLoopResult::Answer { .. }));
}

/// 回归（压缩后预算）：实测输入恢复按最后一个压缩点截断——压缩点之前的
/// 实测对应旧上下文（组装视图已从压缩点重新开始），不得参与压缩后请求的
/// 预算计算；压缩点后无实测 → 退回估算（而非旧实测）。
/// 事故形态：压缩前 input=593_399、压缩点后无新实测——旧实现取到压缩前
/// 消息（double count 后 1_185_527 → 预算不足误报；仅取 max 也会把输出
/// 上限错误压到 262_144）；正确行为：估算小上下文 → 达到输出上限 384_000。
#[tokio::test]
async fn test_run_recovery_scoped_after_last_compression_point() {
    let mut mock = MockChatService::new();
    mock.expect_chat_completion().returning(|req| {
        assert_eq!(
            req.max_tokens,
            Some(384_000),
            "压缩点后无实测 → 估算 → 输出上限 384_000（不得复用压缩前实测）"
        );
        Ok(response_with(Message::assistant("回答")))
    });

    let mut before = StructuredMessage::from_message(
        &Message::assistant("压缩前回复"),
        "session-1",
        None,
        Some(CommonTokenUsage::new(593_399, 0)),
    );
    before.tokens.cache.read = 592_128;
    before.model_id = Some("test-model".to_string());

    let mut marker = StructuredMessage::from_message(
        &Message::user("[对话摘要] 历史摘要"),
        "session-1",
        None,
        Some(CommonTokenUsage::new(223_112, 2_095)),
    );
    marker.compression_marker = true;

    let agent_loop = AgentLoop::new(
        Arc::new(mock),
        ToolRegistry::new(SecurityPolicy::default()),
        Arc::new(FixedSessionManager {
            messages: vec![before, marker],
        }),
        AgentLoopConfig { max_turns: 5 },
    )
    .with_chat_spec(Some(spec_1m_384k()));

    let mut messages = vec![Message::user("继续")];
    let result = agent_loop
        .run(
            &mut messages,
            "session-1",
            None,
            "test-model",
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(result, AgentLoopResult::Answer { .. }));
}

// ── T1-23：通知投递事务化（轮边界增量投递 + 投递水位 + 条件唤醒）──────────

/// 事件通知识别口径（生成与识别同源，T1-23）。
#[test]
fn test_event_notice_detection_uses_shared_prefixes() {
    use crate::agent::background::is_event_notice;
    let notice = StructuredMessage::system(
        "s1".to_string(),
        "[后台命令失败] mvn test（cmd_1）".to_string(),
    );
    assert!(is_event_notice(&notice), "后台事件通知必须被识别");
    let plain = StructuredMessage::system("s1".to_string(), "普通系统提示".to_string());
    assert!(
        !is_event_notice(&plain),
        "非事件通知的 system 消息不得被投递"
    );
    let user = StructuredMessage::user("s1".to_string(), "[后台命令失败] 引用".to_string());
    assert!(!is_event_notice(&user), "非 system 角色不得被投递");
}

/// 测试用计数唤醒器（条件唤醒断言）。
struct CountingWaker(Arc<AtomicUsize>);

#[async_trait]
impl crate::agent::background::TaskWaker for CountingWaker {
    async fn wake(&self, _session_id: &str) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// 构造带真实 SessionStore + 工作集的 AgentLoop（ADR-035 轮边界增量路径）。
async fn make_loop_with_store() -> (
    AgentLoop,
    Arc<crate::session::store::SessionStore>,
    Arc<crate::agent::working_set::WorkingSetRegistry>,
) {
    let db = crate::db::Database::open_in_memory().unwrap();
    db.init_schemas().await.unwrap();
    let store = crate::session::store::SessionStore::new(db).unwrap();
    store
        .create("s1", &crate::session::types::SessionHeader::default())
        .await
        .unwrap();
    let working_sets = crate::agent::working_set::WorkingSetRegistry::new(Some(store.clone()));
    let registry = ToolRegistry::new(SecurityPolicy::default())
        .with_session_store(store.clone())
        .with_working_sets(working_sets.clone());
    let agent_loop = AgentLoop::new(
        Arc::new(MockChatService::new()),
        registry,
        Arc::new(MockSessionManager {
            last_usage: Arc::new(std::sync::Mutex::new(None)),
        }),
        AgentLoopConfig::default(),
    );
    (agent_loop, store, working_sets)
}

/// ADR-035 §4（主回归）：活动轮的新消息必须在**轮边界**注入上下文，且恰好一次。
///
/// 取代 T1-23 的 `deliver_pending_notices` + 投递水位：判定依据改为工作集
/// 消费水位（`last_seq > last_consumed_seq`），无旁路记账。
#[tokio::test]
async fn test_turn_boundary_injects_new_message_once() {
    let (agent_loop, _store, working_sets) = make_loop_with_store().await;
    let ws = working_sets.ensure("s1").await.unwrap();
    let mut messages: Vec<Message> = vec![Message::user("继续")];

    // 轮开始组装 = 消费到库尾
    ws.mark_consumed(ws.last_seq());
    assert!(
        !agent_loop.inject_pending_if_any(&mut messages, "s1").await,
        "无新消息不应注入"
    );

    // 活动轮期间异步通知落库（经工作集，模拟 notifier）
    ws.append(
        &StructuredMessage::system(
            "s1".to_string(),
            "[后台命令完成] mvn test（cmd_1） | 日志：x".to_string(),
        ),
        true,
    )
    .await
    .unwrap();

    assert!(
        agent_loop.inject_pending_if_any(&mut messages, "s1").await,
        "有新消息应注入并返回 true（调用方据此续跑一轮）"
    );
    assert_eq!(messages.len(), 2, "新消息应追加到上下文尾部");
    assert!(messages[1].content.contains("[后台命令完成]"));

    // 恰好一次：消费水位推进后不再重复注入
    assert!(!agent_loop.inject_pending_if_any(&mut messages, "s1").await);
    assert_eq!(messages.len(), 2, "同一通知不得重复注入");
}

/// ADR-035 §4：非事件通知不注入（但标记已消费）；后续新通知仍能注入。
#[tokio::test]
async fn test_inject_skips_non_notice_and_picks_up_new_notice() {
    let (agent_loop, _store, working_sets) = make_loop_with_store().await;
    let ws = working_sets.ensure("s1").await.unwrap();
    let mut messages: Vec<Message> = Vec::new();

    ws.append(
        &StructuredMessage::system("s1".to_string(), "普通系统提示".to_string()),
        true,
    )
    .await
    .unwrap();
    assert!(
        !agent_loop.inject_pending_if_any(&mut messages, "s1").await,
        "非事件通知的 system 消息不注入"
    );
    assert!(messages.is_empty());
    assert!(
        !ws.has_unconsumed(),
        "非通知消息同样标记已消费（无需注入，但已处理到）"
    );

    ws.append(
        &StructuredMessage::system(
            "s1".to_string(),
            "[后台服务就绪] 端口 8080 已监听".to_string(),
        ),
        true,
    )
    .await
    .unwrap();
    assert!(agent_loop.inject_pending_if_any(&mut messages, "s1").await);
    assert_eq!(messages.len(), 1, "消费水位不得掩盖后续新通知");
    assert!(messages[0].content.contains("[后台服务就绪]"));
}

/// ADR-035 §4（条件唤醒）：只有「有未消费新消息」时才补唤醒。
///
/// ⚠️ 唤醒现在是**延后**发出的：`wake_if_pending_notices` 在轮内被调用、此刻会话
/// 排他锁被本轮持有，同步 `request_wake` 会被 `AgentWakeForwarder` 的 `turn_try_lock`
/// 挡掉（「后台任务完成却没有汇总」的真凶）。所以断言前必须等一小段；重试是幂等的，
/// 次数只断下界不做精确匹配。
#[tokio::test]
async fn test_wake_only_when_pending_notice() {
    let (agent_loop, _store, working_sets) = make_loop_with_store().await;
    let ws = working_sets.ensure("s1").await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    agent_loop
        .tool_registry
        .background_tasks
        .set_waker(Arc::new(CountingWaker(calls.clone())))
        .await;

    // 通知水位推到库尾（= 没有待交付通知）→ 不唤醒（9 轮风暴的直接来源之一）
    ws.commit_notice_cursor(ws.last_seq()).await.unwrap();
    agent_loop.wake_if_pending_notices("s1").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "无待交付通知时一次都不该唤醒（判据已从「有未读消息」改为「有未交付通知」）"
    );

    // 新通知落库（未消费）→ 延后补一轮唤醒
    ws.append(
        &StructuredMessage::system("s1".to_string(), "[后台任务完成] 审查（bt_1）".to_string()),
        true,
    )
    .await
    .unwrap();
    agent_loop.wake_if_pending_notices("s1").await;
    // 判别力（这条是本次修复的锁）：**调用返回时就该是 0 次**。
    // 若有人把它改回同步 `request_wake`，这一行立刻变红 —— 那正是「后台任务
    // 完成却没汇总」的根源（同步请求在轮内持锁时会被 `turn_try_lock` 挡掉）。
    // 只断「等一会儿 ≥ 1」是抓不住回退的：同步实现也满足它。
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "唤醒必须**延后**发出：同步 request_wake 在轮内持锁时会被 try_lock 挡掉"
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        calls.load(Ordering::SeqCst) >= 1,
        "有未消费通知时必须补唤醒（延后生效；同步请求会被轮内持锁挡掉）"
    );

    // 注入 **不等于** 交付（at-least-once）：注入后只记账，仍会被判为待办。
    // 先等上一段的重试链**完整**跑完：三次 `sleep` 是顺序累加的
    // （150 + 500 + 1500 = 2150ms），不是取最大值——等少了会让最后一次重试
    // 落在快照之后，把断言撞红（第一版就是这么错的）。
    tokio::time::sleep(std::time::Duration::from_millis(2300)).await;
    let after_wake = calls.load(Ordering::SeqCst);
    let mut messages: Vec<Message> = Vec::new();
    assert!(agent_loop.inject_pending_if_any(&mut messages, "s1").await);
    agent_loop.wake_if_pending_notices("s1").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        calls.load(Ordering::SeqCst) > after_wake,
        "注入 ≠ 交付：未确认前仍算待办（取消后要能重投，这正是 at-least-once）"
    );

    // 确认交付（模拟 `finish_turn` 的正常收尾）→ 之后不得再唤醒。
    let upto = ws.pending_notice_upto().expect("注入后应有待确认记账");
    ws.commit_notice_cursor(upto).await.unwrap();
    ws.clear_pending_notice();
    tokio::time::sleep(std::time::Duration::from_millis(2300)).await;
    let before = calls.load(Ordering::SeqCst);
    agent_loop.wake_if_pending_notices("s1").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        before,
        "确认交付之后不得再唤醒（判据只看未交付通知）"
    );
}

/// 注入**只记账、不推进持久水位**：取消后必须还能被重投（at-least-once）。
///
/// 判别力：把 `inject_pending_if_any` 里的 `note_notice_injected` 换回
/// `commit_notice_cursor`，这条立刻变红——那正是「注入之后、请求返回之前被取消
/// → 通知永久丢失」的形态（2026-12-14 复盘 §7.7）。
#[tokio::test]
async fn test_inject_records_pending_but_keeps_cursor() {
    let (agent_loop, _store, working_sets) = make_loop_with_store().await;
    let ws = working_sets.ensure("s1").await.unwrap();
    let seq = ws
        .append(
            &StructuredMessage::system("s1", "[后台任务完成] 汇总（bt_1）"),
            true,
        )
        .await
        .unwrap();
    let before = ws.notice_cursor();

    let mut messages: Vec<Message> = Vec::new();
    assert!(
        agent_loop.inject_pending_if_any(&mut messages, "s1").await,
        "通知应被注入上下文"
    );
    assert_eq!(
        ws.notice_cursor(),
        before,
        "注入不得前推持久水位（否则取消就会吞掉这条通知）"
    );
    assert_eq!(ws.pending_notice_upto(), Some(seq), "应记下待确认上界");
    assert!(
        ws.has_pending_notice().await,
        "未确认交付 → 仍算待办（取消后能重投）"
    );

    // 正常收尾确认：水位前推、记账清空
    let upto = ws.pending_notice_upto().unwrap();
    ws.commit_notice_cursor(upto).await.unwrap();
    ws.clear_pending_notice();
    assert!(!ws.has_pending_notice().await, "确认后不再算待办");
}

/// 取消（用户点「停止」）之后**不得**补唤醒。
///
/// 2026-12-14 用户实测「连点两次停止都中止不了，界面像在思考」：被取消的轮往往
/// 停在「还没走到轮边界注入」的位置，旧判据（`has_unconsumed`，库尾 > 读水位）必然
/// 为真 → `wake_if_pending_notices` 延后 150ms 请求唤醒 → **新的唤醒轮接手继续干活**。
/// 现在有两道保险：① 取消后直接跳过补唤醒；② 判据换成 `has_pending_notice`
/// （只认未交付的通知，自己写下的消息不算）。
/// 对用户来说这不是「停下来」，而是同一会话里又冒出「思考过程 + grep/read_file」，
/// 只能再点一次；再取消、再补唤醒。
///
/// 判别力：把 `run_turns_with_notice_check` 里的 `is_cancelled` 提前返回删掉，
/// 这条立刻变红（calls ≥ 1）。
#[tokio::test]
async fn test_cancelled_turn_does_not_wake() {
    let (agent_loop, _store, working_sets) = make_loop_with_store().await;
    let ws = working_sets.ensure("s1").await.unwrap();
    // 取消的轮收尾时就是这个状态：有未消费通知
    ws.append(
        &StructuredMessage::system("s1".to_string(), "[后台任务完成] 审查（bt_1）".to_string()),
        true,
    )
    .await
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    agent_loop
        .tool_registry
        .background_tasks
        .set_waker(Arc::new(CountingWaker(calls.clone())))
        .await;

    // 预置取消标志：轮顶即返回 Cancelled（模拟「用户已点停止」）
    let cancel = Arc::new(AtomicBool::new(true));
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<AgentStreamChunk>>(8);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let mut messages: Vec<Message> = Vec::new();
    let result = agent_loop
        .run_stream(
            &mut messages,
            StreamEventSender::new(tx),
            "s1",
            None,
            "test-model",
            Some(&cancel),
            None,
            None,
        )
        .await;
    assert!(
        matches!(result, Ok(AgentLoopResult::Cancelled { .. })),
        "预置取消应直接返回 Cancelled"
    );

    // 覆盖延后重试链的第一次（150ms）+ 余量
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "取消后不得补唤醒：否则新唤醒轮接手，用户看到的是同会话继续「思考 + 工具步骤」"
    );
}

// ── 子代理轮边界压缩（ADR-053「未做 2」补齐）─────────────────────────────
//
// 为什么值得单测：子代理走 `run_stream` 直连，不经过 `Agent::run_agent_turn`
// 的轮末压缩——长委托把工具结果一路堆到撞窗口时，上游是**直接 400**。这条路径
// 只能靠 `maybe_compress_between_turns` 兜住，而它改的是循环手里的 `messages`，
// 改错（比如切断工具对、丢尾部）会让下一轮请求直接 400。

/// 桩压缩器：预算永远「该压」，摘要固定 `SUMMARY-TEXT`。
struct StubCompressor;

#[async_trait]
impl ContextPort for StubCompressor {
    async fn load_injectable(
        &self,
        _query: &str,
        _wd: &crate::common::types::WorkingDirectory,
    ) -> Result<crate::common::types::InjectableContext> {
        Ok(crate::common::types::InjectableContext::new())
    }

    async fn compress_for_session(
        &self,
        _messages: &[Message],
        _session_id: &str,
        _recent_input_tokens: usize,
        _force: bool,
        _existing: Option<&str>,
        _handoff: Option<&str>,
    ) -> Option<StructuredMessage> {
        Some(StructuredMessage::system("s", "[对话摘要] SUMMARY-TEXT"))
    }

    fn extract_marker_summary(&self, _marker: &StructuredMessage) -> Option<String> {
        Some("SUMMARY-TEXT".to_string())
    }

    async fn compression_budget(&self, used: usize) -> Option<crate::context::CompressionBudget> {
        Some(crate::context::CompressionBudget {
            context_window: 1000,
            used_tokens: used as u64,
            // 阈值压到极小 → 任何非空上下文都「该压」，测试只关心改写行为
            threshold_tokens: 1,
            critical_tokens: 900,
            should_compress: true,
            is_critical: false,
        })
    }
}

/// 超阈值 → 前缀换成一条摘要、尾部保留（条数 = 1 + KEEP_TAIL）。
#[tokio::test]
async fn test_subagent_boundary_compression_keeps_tail_and_prepends_summary() {
    let agent_loop = make_loop(stream_mock(vec![]), 5).with_compressor(Arc::new(StubCompressor));
    let mut messages: Vec<Message> = vec![Message::system("soul")];
    for i in 0..10 {
        messages.push(Message::user(format!("u{i}")));
        messages.push(Message::user(format!("a{i}")));
    }
    let before = messages.len();
    agent_loop
        .maybe_compress_between_turns(&mut messages, "task-1")
        .await;
    assert!(
        messages.len() < before,
        "应发生压缩（{before} → {}）",
        messages.len()
    );
    assert_eq!(messages.len(), 7, "1 条摘要 + 保留尾部 6 条");
    assert_eq!(messages[0].role, MessageRole::System);
    assert!(
        messages[0].content.contains("SUMMARY-TEXT"),
        "摘要文本必须进上下文（否则模型丢了前面的工作）"
    );
}

/// 未装配压缩器（主 agent 现状）→ 一字不改。
#[tokio::test]
async fn test_subagent_boundary_compression_skips_when_not_configured() {
    let agent_loop = make_loop(stream_mock(vec![]), 5);
    let mut messages: Vec<Message> = (0..20).map(|i| Message::user(format!("m{i}"))).collect();
    let before = messages.len();
    agent_loop
        .maybe_compress_between_turns(&mut messages, "task-1")
        .await;
    assert_eq!(messages.len(), before, "未装配压缩器时不得改动上下文");
}

/// 尾部本来就没几条 → 不动（避免把仅有的上下文压成一句摘要）。
#[tokio::test]
async fn test_subagent_boundary_compression_skips_short_context() {
    let agent_loop = make_loop(stream_mock(vec![]), 5).with_compressor(Arc::new(StubCompressor));
    let mut messages: Vec<Message> = (0..5).map(|i| Message::user(format!("m{i}"))).collect();
    let before = messages.len();
    agent_loop
        .maybe_compress_between_turns(&mut messages, "task-1")
        .await;
    assert_eq!(messages.len(), before, "上下文太短时不压缩");
}
