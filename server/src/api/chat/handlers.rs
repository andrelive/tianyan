use std::sync::Arc;

use axum::{
    extract::{Json, Path, State},
    Json as JsonResponse,
};
use tracing::{debug, error, info};

use crate::api::chat::services::ChatService;
use crate::api::chat::types::{AnswerRequest, ChatRequest, ChatStreamEvent};
use crate::api::shared::error::ApiError;
use crate::state::AppState;

/// 追问回答提交处理器（ask_user 同步工具：回答提交到等待通道，工具执行恢复）。
///
/// 与流式对话共用同一 SSE 流：工具执行挂起期间流保持打开，回答提交后
/// 工具结果经原流推送（模型看到 调用→结果 对，继续决策）。
pub async fn chat_answer_handler(
    State(state): State<Arc<AppState>>,
    Json(request): Json<AnswerRequest>,
) -> Json<serde_json::Value> {
    let submitted = state
        .user_questions()
        .submit(&request.session_id, request.answers)
        .await;
    if submitted {
        info!("追问回答已提交: 会话={}", request.session_id);
        Json(serde_json::json!({ "status": "ok" }))
    } else {
        // 无等待中的追问：幂等空操作（前端在无追问时提交不报错）
        debug!("追问回答提交时无等待通道: 会话={}", request.session_id);
        Json(serde_json::json!({ "status": "ok", "no_pending": true }))
    }
}

/// 对话启动处理器（ADR-028 第 3 步：收敛为开关）。
///
/// 校验 + 启动 AgentLoop + 立即返回（不再承载 SSE 响应流）。
/// 输出全部经 `GET /events` 常驻流下发：循环内把 AgentStreamChunk
/// 映射为 ChatStreamEvent JSON 转发到统一事件通道（task_event_tx），
/// 前端经 EventSource 接收（useUnifiedEvents 按 session_id 路由）。
pub async fn chat_stream_handler(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ChatRequest>,
) -> Result<JsonResponse<serde_json::Value>, ApiError> {
    request.validate().map_err(ApiError::BadRequest)?;

    // 确保 request 携带 session_id（前端可能不传，此时生成新的）
    let mut request = request;
    let session_id = request
        .session_id
        .get_or_insert_with(|| format!("session-{}", uuid::Uuid::new_v4()))
        .clone();

    info!(
        "对话启动: 会话={}, 消息长度={}",
        session_id,
        request.message.content.as_deref().unwrap_or_default().len()
    );

    let agent = state.agent().await;
    let session_manager = state.session_manager();
    let role_sync = state.role_sync();
    let config_arc = state.config();
    let config_guard = config_arc.read().await;
    // 会话级模型选择**预校验**（前端「显示什么就发什么」）：请求带了任一字段就必须
    // 合法（provider/model 成对且 provider 已启用、模型属于该 provider、thinking 在
    // 模型声明的档位内；`off`/空归一成 None）——不合法直接 400，不必等后台轮起来才报错。
    // 合法与否的同一份判定也在 core `resolve_turn_selection`（落会话头前再校验一次，
    // 覆盖非 HTTP 入口与「校验到落库之间配置被改」的窗口），这里只是让 HTTP 先给 400。
    if request.provider.is_some() || request.model.is_some() || request.thinking.is_some() {
        let (Some(provider), Some(model)) = (request.provider.as_deref(), request.model.as_deref())
        else {
            return Err(ApiError::BadRequest(
                "会话级模型选择不完整：provider 与 model 必须成对给出".to_string(),
            ));
        };
        tianyan::session::types::validate_model_selection(
            &config_guard,
            provider,
            model,
            request.thinking.as_deref(),
        )
        .map_err(ApiError::from)?;
    }
    let context_window = crate::state::resolve_chat_model_spec(&config_guard).context_length as u64;
    drop(config_guard);
    // 取消标志：服务关停时置位；客户端断开不置位（跑完再取——本地助手后台
    // 任务不应因 SSE 断线而中断），主动「停止」经会话租约端点显式触发。
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // 注册会话租约（供显式「停止」端点触发）；agent 跑完后释放。
    //
    // ADR-041：同会话已有租约（活跃流 / 控制面命令）→ 409（结构化 reason）。
    // 返回的令牌用于释放时校验 owner——流被控制面接管后，本流退出**不得**
    // 移除接管方的租约（否则回退事务会失去互斥保护）。
    let leases = state.session_leases();
    let working_sets = state.working_sets();
    let stream_token = state.acquire_stream(&session_id, cancel.clone())?;
    let session_id_for_cleanup = session_id.clone();

    // 统一事件通道（GET /events 广播源）
    let event_tx = state.task_event_tx.clone();
    let task_event_tx = state.task_event_tx.clone();

    tokio::spawn(async move {
        let service = ChatService::new(agent, session_manager, working_sets)
            .with_role_sync(role_sync)
            .with_context_window(context_window);

        // 捕获会话 id（request 随后被 move 进 process_message_stream）
        let request_session_id = request.session_id.clone().unwrap_or_default();
        // ADR-032：流式接线收敛 core 统一转发器（服务层内部建通道即消费）；
        // 本处只传入统一事件通道（广播源），不再手写转发协程。
        if let Err(e) = service
            .process_message_stream(request, event_tx, cancel)
            .await
        {
            error!("对话处理错误: {}", e);
            // 运行时错误（模型未配置 / provider 挂 / 会话失效等）广播 error 事件：
            // 前端清理占位消息并提示。
            let event = ChatStreamEvent::error(
                "chatcmpl-runtime-error",
                &request_session_id,
                format!("对话处理失败: {e}"),
            );
            if let Ok(mut payload) = serde_json::to_value(&event) {
                tianyan::agent::stream_forward::inject_stream_event_fields(
                    &mut payload,
                    &request_session_id,
                );
                if let Ok(json) = serde_json::to_string(&payload) {
                    let _ = task_event_tx.send(json);
                }
            }
        }
        // 循环结束：释放流租约（无论正常完成 / 显式取消 / 错误；令牌校验 owner——
        // 被控制面接管时只清「静默」标记、不移除接管方租约）
        leases.release_stream(&session_id_for_cleanup, stream_token);
    });

    Ok(JsonResponse(serde_json::json!({
        "status": "started",
        "session_id": session_id,
    })))
}

/// 显式取消进行中的对话流（「停止」按钮）：置位该会话的 cancel 标志。
/// 跑完再取语义下，客户端断开不取消；用户主动停止经此端点显式取消。
pub async fn chat_stream_cancel_handler(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Json<serde_json::Value> {
    // 命中流租约：置位其取消标志（ADR-041：控制面命令期间不命中——命令是原子的）
    if state.session_leases().cancel_active_stream(&session_id) {
        return Json(serde_json::json!({ "status": "cancelling", "session_id": session_id }));
    }
    // ADR-035 §9 / U10：无用户请求级标志——可能是**唤醒轮/后台轮**在跑
    // （它们自己注册会话取消槽）。经 Agent 置位；命中即返回 cancelling。
    let agent = state.agent().await;
    if agent.cancel_active_turn(&session_id).await {
        Json(serde_json::json!({ "status": "cancelling", "session_id": session_id }))
    } else {
        Json(serde_json::json!({ "status": "no_active_stream", "session_id": session_id }))
    }
}
