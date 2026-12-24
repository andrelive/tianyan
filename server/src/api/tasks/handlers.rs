//! 后台任务视图：GET /api/v1/tasks + POST /api/v1/tasks/{id}/cancel +
//! GET /api/v1/tasks/stream（子智能体消息流 SSE）。
//!
//! 提供 delegate_to_agent(background) 后台任务的只读列表与取消
//! （状态/结果/所属会话），供前端任务面板使用；任务生命周期由 core
//! 后台任务管理器驱动。

use std::convert::Infallible;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::Json;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::api::shared::error::ApiError;
use crate::api::shared::types::ChatMessage;
use crate::state::AppState;

/// SSE 流式通道缓冲区大小（与 chat 流一致）。
const SSE_CHANNEL_BUFFER: usize = 100;

/// 立即执行一个**内置定时任务**（`snapshot_gc` / `summary_generation` …）。
///
/// 为什么需要这个入口（实测卡点，2026-11-13）：`snapshot_gc` 是 12 小时制，想立刻
/// 回收孤儿对象只能干等；而跨进程跑运维工具（`prune_snapshot_trees --gc`）会与
/// 运行中的捕获竞态（标记-清扫期间新写入的对象被判孤儿）。**让服务自己跑**既即时
/// 又没有跨进程竞态——语义与定时触发完全一致（走同一个 `execute_task`）。
pub async fn run_scheduled_task(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Some(scheduler) = state.scheduler().await else {
        return Err(ApiError::BadRequest("任务调度器未启动".to_string()));
    };
    match scheduler.run_now(&id).await {
        Ok(Some(r)) => Ok(Json(serde_json::json!({
            "task": id,
            "success": r.success,
            "processed": r.processed_count,
            "skipped": r.skipped,
            "error": r.error.as_ref().map(|e| e.to_string()),
        }))),
        Ok(None) => Err(ApiError::NotFound(format!(
            "任务不存在或调度器尚未启动：{id}"
        ))),
        Err(e) => Err(e.into()),
    }
}

/// SSE 心跳间隔。
///
/// **两端都依赖它**（此前服务端 `Sse::new(...)` 没挂 keep-alive，全仓搜不到一处）：
/// - 客户端（gui-native 手写 `reqwest` 读流，没有读超时）靠它区分「对端没数据」和
///   「连接已死」：无心跳时半死连接会永久 `Pending`，既不报错也不重连，界面就卡在
///   某一轮中间不动（用户实测「输出完了但停在工具结果」，只有重启应用才恢复）；
/// - 反向代理 / 中间设备也靠它避免空闲超时掐断长连接。
///
/// 15s 是通行折衷（axum 默认也是 15s）：足够短让客户端在几十秒内识别死连接，
/// 又不会在长会话里刷出无意义流量。
const SSE_KEEPALIVE_SECS: u64 = 15;

/// 订阅快照的最近消息条数上限（ADR-035 §8：快照不再推全量——更早历史由前端
/// 上滚经 `GET /sessions/{id}/messages?before_seq=` 补齐）。
const SNAPSHOT_PAGE: usize = 100;

/// 快照对齐扩展的**行数上限**（比 [`SNAPSHOT_PAGE`] 宽、比不分页接口的 1000 窄）。
///
/// 上限的存在理由：首屏体积直接决定「打开会话」的观感，而首屏不必一次给全 ——
/// 更早历史本来就由上滚补齐。超出即退化为「页首未对齐」（ADR-035 §8：宁可退化，
/// 也不返回一个几 MB 的页）。
const SNAPSHOT_MAX_ROWS: usize = 300;

/// 构造订阅快照 payload（ADR-029 + ADR-035 §8）：**最近 N 条**（ChatMessage
/// 展示格式，带 seq）+ cursor + `has_more`（更早历史是否可上滚）。
///
/// 历史消息走**完整转换**（[`ChatMessage::messages_from_structured`]，与
/// `SessionService::get_session_detail` 同源）——跨消息合并工具执行结果。
/// 快照是前端打开/重连会话时的 **replace 权威兜底**：若此处走轻量转换
/// （`from_structured_light`，`tool_calls: None`），历史工具卡片会丢结果
/// 并被渲染成永久"运行中"转圈（T0-7）。
///
/// 体积约束（ADR-035 §8）：长会话全量快照会让"打开会话"付出全链推送 + 渲染
/// 成本；改为最近 `SNAPSHOT_PAGE` 条 + `has_more`，前端据 `next_before_seq`
/// 上滚。`seq` 随消息下发（前端按位置对齐）。
/// `turn` 为该会话的**轮状态权威值**（纯通知状态模型的快照校正来源）：
/// `{{"state":"running"|"idle","auto":bool}}`。
///
/// `clarification` 为该会话**挂起的追问**（`ask_user` 的问题原文；`null` = 没有在等）。
/// 为什么放进快照：追问此前只由流式 `tool_call` 事件带到前端，事件一旦错过（会话从没
/// 打开过 / 断线重连 / 应用重启），界面就永远看不到问题，而那一轮会一直挂着等回答
/// ——用户侧表现就是「任务凭空停住」。快照是「打开 / 切回 / 重连」时唯一的一次对齐
/// 机会，所以问答复原也必须走这里。
pub(crate) fn build_snapshot_payload(
    session_id: &str,
    messages: Vec<(i64, tianyan::common::types::StructuredMessage)>,
    cursor: i64,
    has_more: bool,
    turn: serde_json::Value,
    clarification: serde_json::Value,
    artifacts: Vec<tianyan::agent::TurnArtifacts>,
) -> serde_json::Value {
    let next_before_seq = messages.first().map(|(seq, _)| *seq).filter(|seq| *seq > 0);
    let messages = ChatMessage::messages_from_structured_with_seq(messages);
    serde_json::json!({
        "type": "snapshot",
        "session_id": session_id,
        "cursor": cursor,
        "has_more": has_more,
        "next_before_seq": next_before_seq,
        "messages": messages,
        "turn": turn,
        "clarification": clarification,
        // 产物与消息窗口**同源**：前端拿一帧就是完整首屏（含轮末产出物块），
        // 不再依赖分页请求是否被「epoch 作废」分支丢掉。
        "artifacts": artifacts,
    })
}

/// 事件订阅请求（ADR-029：快照恢复的触发点）。
#[derive(Debug, Deserialize)]
pub struct SubscribeRequest {
    /// 要订阅的会话 ID。
    pub session_id: String,
}

/// 事件订阅（ADR-029）：把会话快照（完整历史 + cursor）推入统一事件通道。
///
/// 快照与后续实时事件同一条流（`GET /events`），顺序由服务端保证——
/// 前端收到快照后 replace 窗口，合并竞态（fetch 历史 + 广播事件两条路径）
/// 消失。
///
/// resident 语义：打开过的会话保持订阅（不取消），切回零延迟；流式会话
/// 切走保持订阅（未落库增量不能丢）。会话从列表删除时前端 unsubscribe。
///
/// ADR-031 后消息不再广播（落库即广播移除），订阅集合随之移除——本端点
/// 仅承担快照推送（前端打开/重连时的权威兜底）。
pub async fn subscribe_events(
    State(state): State<Arc<AppState>>,
    Json(request): Json<SubscribeRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let session_manager = state.session_manager();
    if !session_manager.session_exists(&request.session_id).await? {
        return Err(ApiError::NotFound(format!(
            "会话不存在：{}",
            request.session_id
        )));
    }

    // 快照：完整历史（ChatMessage 展示格式）+ cursor（最新持久化 seq）
    // ADR-035 §8：只推最近 SNAPSHOT_PAGE 条（带 seq）+ has_more——更早历史由
    // 前端上滚经 /sessions/{id}/messages?before_seq= 补齐。
    // 读取失败不得折叠为空快照：前端 applySnapshot 是 replace 语义，推空快照
    // 会静默清空界面消息（无提示）；读错误照常上抛（映射 500，快照不推）
    let last_seq = state.session_store().last_seq(&request.session_id).await?;
    // 窗口边界与分页接口**共用**同一份实现（`load_aligned_page`：页首对齐到真
    // user）。各自取窗的实测后果见该函数文档：首屏首条不是 user、压缩点被切掉，
    // 且与「上滚补回来的页」边界错位。
    let page = crate::api::sessions::services::load_aligned_page(
        &session_manager,
        &request.session_id,
        last_seq + 1,
        SNAPSHOT_PAGE,
        SNAPSHOT_MAX_ROWS,
    )
    .await?;
    let has_more = page.first().map(|(seq, _)| *seq > 0).unwrap_or(false);
    // 轮状态权威（快照校正，纯通知模型）：用户轮 = Stream 租约在跑；自动轮
    // （唤醒轮/后台轮）= Agent 活动轮槽（不经过用户轮租约）。二者互斥（轮锁）。
    let user_turn = state.session_leases().stream_active(&request.session_id);
    let auto_turn = if user_turn {
        false
    } else {
        state
            .agent()
            .await
            .has_active_turn(&request.session_id)
            .await
    };
    let turn = if user_turn {
        serde_json::json!({ "state": "running", "auto": false })
    } else if auto_turn {
        serde_json::json!({ "state": "running", "auto": true })
    } else {
        serde_json::json!({ "state": "idle", "auto": false })
    };
    // 挂起追问：快照里带上「这个会话在等什么」，错过事件的客户端也能还原卡片
    let clarification = state
        .user_questions()
        .pending_questions(&request.session_id)
        .await
        .unwrap_or(serde_json::Value::Null);
    // 本页各轮的产出物：与消息窗口用**同一份 page** 算出，随帧一起下发。
    // 产物与窗口同源之后，前端首屏只认这一帧，不再依赖分页请求（那条会被
    // 「期间快照已对齐」整页作废）。
    let agent = state.agent().await;
    let artifacts = crate::api::sessions::services::artifacts_for_page(
        Some(&agent),
        &request.session_id,
        &page,
    )
    .await;
    let payload = build_snapshot_payload(
        &request.session_id,
        page,
        last_seq.max(0),
        has_more,
        turn,
        clarification,
        artifacts,
    );
    if let Ok(json) = serde_json::to_string(&payload) {
        let _ = state.task_event_tx.send(json);
    }

    Ok(Json(serde_json::json!({ "status": "ok" })))
}

/// 后台任务列表。
pub async fn list_tasks(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<tianyan::agent::background::BackgroundTask>>, ApiError> {
    let agent = state.agent().await;
    let tasks = agent.background_tasks().await;
    Ok(Json(tasks))
}

/// 子智能体消息流 SSE（ADR-026）：订阅全部委托任务的事件，
/// 事件为 ChatStreamEvent 同构 JSON（带 task_id 归集），前端面板按
/// task_id 渲染到对应任务卡片。客户端断开时静默结束。
pub async fn stream_tasks(
    State(state): State<Arc<AppState>>,
) -> Sse<axum::response::sse::KeepAliveStream<ReceiverStream<Result<Event, Infallible>>>> {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_BUFFER);
    let mut event_rx = state.task_event_tx.subscribe();
    let shutdown_flag = state.shutdown_flag();
    tokio::spawn(async move {
        // 服务关停时退出（与 chat 流 forwarder 同模式）：本流是前端常驻订阅
        // （EventSource 不关闭），若死等 broadcast 则 axum 优雅关停
        // （with_graceful_shutdown 等待所有连接结束）永不完成，托盘退出卡死。
        let mut shutdown_poll = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                event = event_rx.recv() => {
                    match event {
                        Ok(json) => {
                            if tx.send(Ok(Event::default().data(json))).await.is_err() {
                                break; // 客户端断开
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            // 有界 broadcast 的背压：客户端消费慢时旧事件被挤出。
                            // 不静默——任务状态/命令输出事件是「尽力而为」，
                            // 权威数据在 SQLite 与命令日志文件中（重连快照可补）。
                            tracing::warn!(
                                skipped,
                                "任务事件流消费落后：事件被丢弃（重连快照可补齐权威状态）"
                            );
                            continue;
                        }
                        Err(_) => break,
                    }
                }
                _ = shutdown_poll.tick() => {
                    if shutdown_flag.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }
        }
    });
    Sse::new(ReceiverStream::new(rx)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(SSE_KEEPALIVE_SECS))
            .text("keep-alive"),
    )
}

/// 取消后台任务（终态任务幂等；任务不存在返回 404）。
pub async fn cancel_task(
    State(state): State<Arc<AppState>>,
    Path(task_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let agent = state.agent().await;
    // ? 传播：保留 core 错误语义（ApiError 变体保真，不吞成 Internal）
    let cancelled = agent.cancel_background_task(&task_id).await?;
    if !cancelled {
        return Err(ApiError::NotFound(format!("任务不存在：{}", task_id)));
    }
    Ok(Json(serde_json::json!({
        "task_id": task_id,
        "status": "cancelled",
    })))
}

/// 分页 `limit` 下限（字节）。
///
/// `limit=0` 必须钳到 1：旧实现只 `min(1MB)` 没有下限，`vec![0u8; 0]` 读出 `n = 0` →
/// `next = offset + 0 = offset` 且 `offset < total` → 返回 `next_offset == offset`，
/// 按 `next_offset` 循环翻页的客户端会**原地打转**（无限重复同一段）。
const MIN_LOG_SLICE_BYTES: usize = 1;

/// 分页 `limit` 上限（字节）：单次响应体不超过 1MB。
const MAX_LOG_SLICE_BYTES: usize = 1024 * 1024;

/// 分页 `limit` 缺省（字节）。
const DEFAULT_LOG_SLICE_BYTES: usize = 64 * 1024;

/// 一次日志分页读取的结果（把「读哪一段」与「HTTP 响应怎么拼」分开，钳制可单测）。
struct LogSlice {
    /// 本段文本（UTF-8 有损解码）。
    content: String,
    /// 本次实际起始偏移（已钳到 `0..=total`）。
    offset: u64,
    /// 下次起始偏移；已到文件尾时为 `None`。
    next_offset: Option<u64>,
    /// 文件总字节数。
    total: u64,
}

/// `offset` 钳制：越界（大于文件长度）时收敛到文件尾（读取返回空段、`next_offset = None`），
/// 不再把 `u64::MAX` 之类的值原样回显给客户端。
fn clamp_log_offset(offset: u64, total: u64) -> u64 {
    offset.min(total)
}

/// 读取日志文件的一段（分页窗口）：`limit` 钳到 `[1, 1MB]`，`offset` 钳到 `[0, total]`。
async fn read_log_slice(
    path: &std::path::Path,
    offset: u64,
    limit: usize,
) -> Result<LogSlice, ApiError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| ApiError::Internal(format!("打开日志失败：{e}")))?;
    let total = file
        .metadata()
        .await
        .map_err(|e| ApiError::Internal(format!("读取日志元数据失败：{e}")))?
        .len();
    let offset = clamp_log_offset(offset, total);
    let limit = limit.clamp(MIN_LOG_SLICE_BYTES, MAX_LOG_SLICE_BYTES);
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| ApiError::Internal(format!("定位日志失败：{e}")))?;
    let mut buf = vec![0u8; limit];
    let n = file
        .read(&mut buf)
        .await
        .map_err(|e| ApiError::Internal(format!("读取日志失败：{e}")))?;
    buf.truncate(n);
    let content = String::from_utf8_lossy(&buf).into_owned();
    let next = offset + n as u64;
    Ok(LogSlice {
        content,
        offset,
        // next == total 即文件尾（含空文件 offset=total=0 的情形）→ 没有下一页
        next_offset: (next < total).then_some(next),
        total,
    })
}

/// 后台命令日志分页读取（ADR-028：精确回看——滚动查看器按需加载）。
///
/// 参数：offset（字节偏移，默认 0；越界钳到文件尾）、limit（最大字节数，默认
/// 64KB，钳到 1 字节 ～ 1MB——`limit=0` 不再让翻页游标原地打转）。
/// 返回：content（该段文本）、offset（本次起始）、next_offset（下次起始，
/// 文件尾时为 None）、total（文件总字节数）。
pub async fn get_task_log(
    State(state): State<Arc<AppState>>,
    Path(task_id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let agent = state.agent().await;
    let task = agent
        .background_tasks()
        .await
        .into_iter()
        .find(|t| t.id == task_id)
        .ok_or_else(|| ApiError::NotFound(format!("任务不存在：{}", task_id)))?;
    let Some(path) = task.log_file else {
        return Err(ApiError::NotFound(format!("任务无日志文件：{}", task_id)));
    };
    let offset: u64 = params
        .get("offset")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let limit: usize = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_LOG_SLICE_BYTES);
    let slice = read_log_slice(std::path::Path::new(&path), offset, limit).await?;
    Ok(Json(serde_json::json!({
        "task_id": task_id,
        "content": slice.content,
        "offset": slice.offset,
        "next_offset": match slice.next_offset {
            Some(next) => serde_json::json!(next),
            None => serde_json::Value::Null,
        },
        "total": slice.total,
    })))
}

#[cfg(test)]
mod log_paging_tests {
    use super::*;

    /// 审查 Q1-1：`limit=0` 不得让翻页游标原地打转。
    ///
    /// 判别力：旧实现 `limit` 只 `min(1MB)`、无下限 → `limit=0` 时 `n = 0` →
    /// `next_offset == offset`（且非 None），按它循环拉取会无限重复同一段。
    #[tokio::test]
    async fn zero_limit_still_advances_cursor() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("cmd_1.log");
        std::fs::write(&path, "hello world").expect("写测试日志");

        let slice = read_log_slice(&path, 0, 0).await.expect("limit=0 应可读");
        assert_eq!(slice.offset, 0);
        assert_eq!(
            slice.content.len(),
            MIN_LOG_SLICE_BYTES,
            "limit=0 必须钳到至少 1 字节（否则 content 为空 → 游标不动）"
        );
        assert_eq!(
            slice.next_offset,
            Some(MIN_LOG_SLICE_BYTES as u64),
            "next_offset 必须严格大于 offset（翻页才前进）"
        );
        assert_eq!(slice.total, 11);
    }

    /// 上限不变、默认值不变；`offset` 越界钳到文件尾（不给客户端回显离谱偏移）。
    #[tokio::test]
    async fn limit_upper_bound_and_offset_clamp() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("cmd_2.log");
        std::fs::write(&path, "abc").expect("写测试日志");

        let slice = read_log_slice(&path, 0, usize::MAX)
            .await
            .expect("读取应成功");
        assert_eq!(slice.content, "abc", "一次读完");
        assert_eq!(slice.next_offset, None, "文件尾 → 没有下一页");

        let slice = read_log_slice(&path, u64::MAX, DEFAULT_LOG_SLICE_BYTES)
            .await
            .expect("越界 offset 应可读");
        assert_eq!(slice.offset, 3, "offset 钳到文件尾（= total）");
        assert_eq!(slice.content, "");
        assert_eq!(slice.next_offset, None, "越界不得回显 next_offset");
    }
}
