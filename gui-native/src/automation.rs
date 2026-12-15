//! GUI 自动化端口（ADR-052）。
//!
//! 让 agent 用 HTTP 直接读界面状态、触发界面语义动作，替代「DPI 抓屏 + 坐标点击」
//! 那套进程外方案。三条边界（ADR-052 原文）：
//!
//! - **默认关闭**：只有 `TIANYAN_GUI_AUTOMATION_PORT` 能解析成端口时才监听，
//!   生产 MSI 不带这个环境变量 → 端口不存在，代码路径也不执行。
//! - **只绑回环**：`127.0.0.1`，不对外暴露（与内嵌 server 同口径）。
//! - **不是存储**：这是 IPC seam，不碰 VFS，不新增任何持久化（AGENTS.md 硬块约束）。
//!
//! ## 线程模型
//!
//! GPUI 的 `App`/`View` 只能在 UI 线程碰，而 HTTP 在 tokio 线程。做法是**主线程独占**：
//! 主线程跑一个 `mpsc` 消费循环，每次指令回传一个 `oneshot`；HTTP handler 只做
//! 「投递 + 等结果」。这样不需要 `AsyncApp::update` 的 park 机制参与跨线程借用，
//! 也天然把「动作 → 读状态」串行化（`POST /act` 带回的状态一定在该动作之后）。
//!
//! ## 为什么不走 MCP
//!
//! 调用方是**能执行命令的 agent**（`curl` 已是最薄客户端），MCP 只在它之上多一层
//! JSON-RPC 编解码；而 MCP 的 request/response 模型表达不了「等一帧/等一等再读」，
//! UI 自动化恰恰离不开这个（本文件用 `settle_ms` 表达）。
//!
//! ## 纪律
//!
//! `automation_act` 的每个动作都**转发现有方法**（`open_session` / `load_*` /
//! `confirm_*`），不新造逻辑。否则自动化路径会和真实点击路径行为分叉，那么
//! 「用它验证过 = 用户点过也一样」这个前提就不成立，验证结论随即作废。

use std::sync::Arc;

use axum::{
    extract::{RawQuery, State as AxumState},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use gpui_kit::component::input::InputState;
use gpui_kit::Entity;
// `Focusable` 提供 `focus_handle(cx)`（`InputBaseState` **没有**同名固有方法，
// 实测过）：键盘类回归要把焦点放进输入框，必须先拿到焦点句柄。
use gpui_kit::{App, AsyncApp, WeakEntity};
use tokio::sync::{mpsc, oneshot};

use crate::{
    decode_data_url, pages::settings::fields::FIELDS, stream_pending, thinking_chars,
    tokens_per_sec, ClientApp, Dialog, PickerTarget, Seg, SessionListRow, SettingsTab,
    StreamPending, View, SERVER_HOST,
};

/// 自动化端口的环境变量名：存在且能解析成端口才监听。
const PORT_ENV: &str = "TIANYAN_GUI_AUTOMATION_PORT";

/// `settle_ms` 的上限：单次请求最多等这么久（防止一个请求把端口占住）。
const MAX_SETTLE_MS: u64 = 10_000;

/// 主线程要执行的一条指令。
enum Cmd {
    /// 读界面状态（`ClientApp::automation_state`）
    State,
    /// 触发一个动作（`{action, ...}`，交给 `ClientApp::automation_act`）
    Act(serde_json::Value),
}

/// 一次调用：指令 + 回传通道（`Err` = 主线程侧拿不到状态，由 HTTP 层转 503）。
struct Envelope {
    cmd: Cmd,
    reply: oneshot::Sender<Result<serde_json::Value, String>>,
}

/// HTTP 层 → UI 主线程的单向桥。
#[derive(Clone)]
struct Bridge {
    tx: mpsc::UnboundedSender<Envelope>,
}

impl Bridge {
    /// 投递一条指令并等主线程回结果；UI 已退出（接收端 drop）时报错。
    async fn call(&self, cmd: Cmd) -> Result<serde_json::Value, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Envelope { cmd, reply })
            .map_err(|_| "UI 主线程已退出".to_string())?;
        rx.await.map_err(|_| "UI 主线程已退出".to_string())?
    }
}

/// 按环境变量决定是否启动自动化端口（未设置 → 直接返回，零副作用）。
pub fn maybe_start(cx: &AsyncApp, view: WeakEntity<ClientApp>) {
    let Some(port) = std::env::var(PORT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
    else {
        return;
    };

    let (tx, mut rx) = mpsc::unbounded_channel::<Envelope>();
    // 主线程串行消费（`cx.spawn` 的 future 由 GPUI 的 foreground executor 驱动）
    cx.spawn(async move |cx| {
        while let Some(env) = rx.recv().await {
            // `WeakEntity::update` 返回 `Result`：实体已释放（窗口关掉）时如实上抛
            let out = match env.cmd {
                Cmd::State => view.update(cx, |this, cx| this.automation_state(cx)),
                Cmd::Act(body) => view.update(cx, |this, cx| this.automation_act(&body, cx)),
            }
            .map_err(|e| format!("UI 实体已释放：{e}"));
            // 请求方已断开（超时/取消）不算错误，结果丢掉即可
            let _ = env.reply.send(out);
        }
    })
    .detach();

    let bridge = Arc::new(Bridge { tx });
    crate::runtime().spawn(async move {
        let app = Router::new()
            .route("/health", get(health))
            .route("/state", get(state))
            .route("/act", post(act))
            .with_state(bridge);
        match tokio::net::TcpListener::bind((SERVER_HOST, port)).await {
            Ok(listener) => {
                println!(
                    "[自动化] 已监听 http://127.0.0.1:{port}  \
                     (GET /state · POST /act · GET /health)"
                );
                if let Err(e) = axum::serve(listener, app).await {
                    eprintln!("[自动化] 服务异常退出：{e}");
                }
            }
            Err(e) => eprintln!("[自动化] 端口 {port} 绑定失败：{e}"),
        }
    });
}

/// `GET /health`：探活（agent 用它确认端口上跑的确实是 GUI，而不是别的服务）。
async fn health() -> impl IntoResponse {
    Json(serde_json::json!({ "ok": true, "service": "tianyan-gui", "pid": std::process::id() }))
}

/// `GET /state[?settle_ms=N]`：界面状态快照。
///
/// `settle_ms` 在 **tokio 侧**睡（不阻塞 UI），用于「刚点完、等异步数据落地」的场景。
async fn state(AxumState(bridge): AxumState<Arc<Bridge>>, RawQuery(raw): RawQuery) -> Response {
    settle_sleep(parse_settle(raw.as_deref())).await;
    match bridge.call(Cmd::State).await {
        Ok(state) => Json(serde_json::json!({ "ok": true, "state": state })).into_response(),
        Err(e) => unavailable(&e),
    }
}

/// `POST /act`：执行一个语义动作，返回**动作之后**的状态（省一次往返）。
///
/// 载荷：`{"action": "...", ...参数, "settle_ms": 300}`
async fn act(
    AxumState(bridge): AxumState<Arc<Bridge>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let settle = body
        .get("settle_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .min(MAX_SETTLE_MS);
    let acted = match bridge.call(Cmd::Act(body)).await {
        Ok(v) => v,
        Err(e) => return unavailable(&e),
    };
    settle_sleep(settle).await;
    let after = bridge.call(Cmd::State).await.ok();
    let ok = acted.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut out = serde_json::json!({ "ok": ok, "state": after });
    if let Some(err) = acted.get("error") {
        out["error"] = err.clone();
    }
    Json(out).into_response()
}

/// UI 主线程已经不在了（窗口关闭 / 进程退出中）。
fn unavailable(reason: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({ "ok": false, "error": reason })),
    )
        .into_response()
}

/// 从原始 query 串里取 `settle_ms`（不引 `serde::Deserialize`：只有一个可选整型）。
fn parse_settle(raw: Option<&str>) -> u64 {
    raw.unwrap_or_default()
        .split('&')
        .find_map(|kv| kv.strip_prefix("settle_ms="))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
        .min(MAX_SETTLE_MS)
}

/// 等 `settle_ms` 毫秒（0 = 不睡）。
async fn settle_sleep(ms: u64) {
    if ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }
}

// ===== 视图侧：状态快照与语义动作 =====

/// 取必填字符串参数（缺失即报错，报错文本直接回给调用方）。
fn arg_str(cmd: &serde_json::Value, key: &str) -> Result<String, String> {
    cmd.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("缺少参数 {key}（字符串）"))
}

/// 取可选字符串参数。
fn arg_opt(cmd: &serde_json::Value, key: &str) -> Option<String> {
    cmd.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

impl ClientApp {
    /// 界面状态快照（`GET /state` 的载荷）。**只读**：不触发请求、不改状态。
    ///
    /// 字段名即对外契约。刻意**不含** `api_key`（`settings.providers` 只给名字与
    /// 端点）：自动化端口是把界面摊开给外部读，密钥没有出现在这里的理由。
    fn automation_state(&self, cx: &App) -> serde_json::Value {
        // 人设「是否等于默认」需要读编辑器（返回守卫，不能直接在 `json!` 里比较）
        let soul_same_as_default = {
            let cur = self.soul_editor.read(cx).value().to_string();
            !self.soul_default.is_empty() && cur == self.soul_default
        };
        // 左栏混排行按 `kind` 摊平：断言「某组有几条可见」「查看更多还剩几个」
        // 靠它，不必去解析渲染结果。
        let session_rows: Vec<serde_json::Value> = self
            .session_rows
            .iter()
            .map(|row| match row {
                SessionListRow::Session {
                    id,
                    title,
                    ws,
                    meta,
                    tasks,
                    awaiting,
                    selected,
                    archived,
                } => serde_json::json!({
                    "kind": "session", "id": id, "title": title,
                    "ws": ws, "meta": meta, "tasks": tasks, "selected": selected,
                    "awaiting": awaiting, "archived": archived,
                }),
                SessionListRow::More { hidden } => serde_json::json!({
                    "kind": "more", "hidden": hidden,
                }),
            })
            .collect();

        // 最后一条消息的正文头：「消息内容到底显示出来没有」不必看图即可断言。
        let last_msg = self.data().messages.last().map(|m| {
            let text: &str = m.text.as_ref();
            // 观测口径：`text` 只装**正文**（`segments_body_text`），所以「纯思考」或
            // 「纯工具调用」的消息它的 chars 为 0 —— 那是正确语义，不是空白消息。
            // 但自动化只看 chars 会把这些消息误判成没渲染出来（实测一条只有思考段的
            // 消息让 smoke 的「最后一条消息有正文」变红）。`head` 因此回退到首个分段，
            // 反映「这条消息有东西可显示」。
            let head = if !text.trim().is_empty() {
                text.chars().take(160).collect::<String>()
            } else {
                m.segs
                    .first()
                    .map(|s| match s {
                        Seg::Thinking(t) => format!("[思考] {t}"),
                        Seg::Text(t) => t.clone(),
                        Seg::Tool { name, .. } => format!("[工具] {name}"),
                    })
                    .map(|s| s.chars().take(160).collect::<String>())
                    .unwrap_or_default()
            };
            serde_json::json!({
                "role": &m.role,
                "chars": text.chars().count(),
                "head": head,
                "segs": m.segs.len(),
                "tool_calls": m.tool_calls.len(),
                "compression": m.compression,
                // 分段明细：断言「思考段与正文段是否分离」只能看这里。
                // 截图不行——长消息里思考块滚出视野，靠像素根本定位不到；
                // 而 `text` 字段是拍平后的正文，看不出分块边界。
                "segments": m.segs.iter().map(|s| match s {
                    Seg::Thinking(t) => serde_json::json!({
                        "type": "thinking",
                        "chars": t.chars().count(),
                        "head": t.chars().take(60).collect::<String>(),
                        "tail": t.chars().rev().take(40).collect::<String>()
                            .chars().rev().collect::<String>(),
                    }),
                    Seg::Text(t) => serde_json::json!({
                        "type": "text",
                        "chars": t.chars().count(),
                        "head": t.chars().take(60).collect::<String>(),
                    }),
                    Seg::Tool { name, .. } => serde_json::json!({
                        "type": "tool", "name": name,
                    }),
                }).collect::<Vec<_>>(),
            })
        });

        // 折叠态快照（在宏外先算：`json!` 里不能写 `let` 语句）
        let expanded_json = {
            let ex = self.data().expand.borrow();
            serde_json::json!({
                "thinking": ex.thinking.len(),
                "tool_args": ex.tool_args.len(),
                "tool_result": ex.tool_result.len(),
                "compression": ex.compression.iter().cloned().collect::<Vec<_>>(),
            })
        };

        // 流式思考指示器的归属（同样必须在宏外算：`json!` 里不能写 `let`）。
        // `below` = 消息区下方「思考中…」、`bubble` = 气泡内「思考中 · N 字」、
        // `none` = 都不显示。用户报的「输入之后界面上没有思考中提示」只有这条能断言
        // —— 截图看不出呼吸动画，也分不清「没渲染」和「渲染了但透明度低」。
        let (stream_pending_key, stream_thinking_chars) = match self.data().messages.last() {
            Some(m) => (
                match stream_pending(m, self.streaming) {
                    StreamPending::Bubble => "bubble",
                    // 落点 = 输入卡片底部控件行最左（2026-11 从「消息区下方」改过去：
                    // 那个位置紧贴末尾强视觉块，看起来像待办/工具卡的附属行）
                    StreamPending::Below => "composer",
                    StreamPending::None => "none",
                },
                thinking_chars(m),
            ),
            None => ("none", 0usize),
        };

        serde_json::json!({
            "view": self.view.key(),
            // 首次启动引导状态（断言「新装用户是否被正确拦到引导页」）
            "setup": {
                "needs_setup": self.needs_setup,
                "has_chat_model": self.models.iter().any(|m| m.is_chat),
                "model_count": self.models.len(),
            },
            // 内嵌 server 的端口：自动化脚本直接拿它去调后端接口做交叉验证
            // （断言「界面显示的值」确实落到了服务端配置里）。
            "server_port": self.port,
            "views": View::ALL.iter().map(|v| v.key()).collect::<Vec<_>>(),
            // 当前外观（graphite / parchment / midnight）
            "theme": crate::current_theme().key(),
            "themes": crate::ThemeKind::ALL.iter().map(|t| t.key()).collect::<Vec<_>>(),
            // 块体风格（flat / hollow / rail）：与 theme 正交的独立维度，
            // 自动化验收靠它断言「换风格不影响配色、换配色不影响几何」。
            "skin": crate::current_skin().key(),
            "skins": crate::BlockSkinKind::ALL.iter().map(|s| s.key()).collect::<Vec<_>>(),
            "status": &self.status,
            // 瞬时提示栈（断言「错误不再被状态行覆盖」看这里）
            "notices": self
                .notices
                .iter()
                .map(|n| serde_json::json!({
                    "text": n.text,
                    "is_err": n.is_err,
                    "age_ms": n.at.elapsed().as_millis() as u64,
                }))
                .collect::<Vec<_>>(),
            "port": self.port,
            "streaming": self.streaming,
            // 流式思考指示器的**归属**（`msg::stream_pending` 的可观测投影）
            "stream": {
                "pending": stream_pending_key,
                "thinking_chars": stream_thinking_chars,
            },
            "session": {
                "current": &self.current_session,
                "title": &self.data().current_title,
                "count": self.session_count,
                // 事件流的连接态与订阅集（断线可观测：`connected=false` 时界面会挂
                // 断线横幅，且重连后会自动重放订阅、由快照帧与数据库收敛）
                "events": {
                    "connected": self.events_connected,
                    "subscribed": self.subscribed_sessions.iter().cloned().collect::<Vec<_>>(),
                    // 事件流代际（每连上一次 +1）：切回会话时投影是否可直接用的判据之一
                    // （同代 + 在线 + 有消息 → 零请求）。断言「断线重连后确实重新拉了一页」
                    // 只能靠它区分「一直连着」与「断过又接上」。
                    "epoch": self.stream_epoch,
                },
                // 打开的会话集合。1.3.1 删掉了顶部 Tab 条，它不再有渲染消费者，
                // 只服务内部 LRU（parked 快照上限）与 `close_tab`；保留字段是为了
                // 「关闭会话」这条自动化路径仍可断言。
                "tabs": self.open_tabs.clone(),
                // 左栏顶部的「＋ 新会话 · 目录」行（原虚拟 Tab）：`active` = 当前就
                // 停在它上面（高亮）。判据与渲染同源（`new_session_workspace`）。
                "pending_session": self.new_session_workspace.as_ref().map(|ws| {
                    serde_json::json!({
                        "workspace": ws,
                        "active": self.current_session.is_none(),
                    })
                }),
                // 虚拟 tab（未开始的新会话）是否显示。它与渲染用**同一个判据**
                // （`new_session_workspace.is_some()`）——这张 tab 的全部身份就是这个
                // 字段，不进 `open_tabs`（服务端还没有这条会话记录）。
                "pending_tab_visible": self.new_session_workspace.is_some(),
                // 活跃标（运行中 / 等待回答 / 名下后台任务数）：左栏行的问号与绿点、
                // 以及原顶部 Tab 用的是**同一份**判据（`running_sessions` +
                // `session_awaiting_answer`）。
                "tab_marks": self
                    .open_tabs
                    .iter()
                    .map(|id| {
                        serde_json::json!({
                            "id": id,
                            "running": self.running_sessions.contains(id),
                            "awaiting": self.session_awaiting_answer(id),
                            "tasks": self.running_tasks_of(id),
                        })
                    })
                    .collect::<Vec<_>>(),
            },
            "messages": {
                "loaded": self.data().messages.len(),
                "total": self.data().message_total,
                // 上滚分页状态（断言「有没有更早的 / 加载后条数是否增加」只看这里）
                "oldest_seq": self.data().oldest_seq,
                "has_more": self.data().has_more_history,
                "loading_older": self.data().loading_older,
                // 「↑ 加载更早的消息」此刻是否可见。**判据单点**：直接调渲染用的
                // 同一个方法（`ClientApp::older_entry_visible`），不在这里重写一遍
                // 条件——否则自动化断言会与真实界面脱节（测过的不是用户看到的）。
                "older_button_visible": self.older_entry_visible(),
                // 草稿恢复走了哪条路（真实点击=window / 自动化=handle / 失败=handle-failed）
                "draft_restore_path": self.draft_restore_path,
                // 滚动锚点（列表最前项的索引）。per-session 重构的核心收益就是它：
                // 切走再切回必须保持原位置，而不是被 `load_messages` 的
                // `scroll_to_end` 冲到底部。0 = 在顶部，`loaded-1` ≈ 在底部。
                "scroll_item": self.msg_list_state.logical_scroll_top().item_ix,
                // 视口顶部在 `scroll_item` 那条消息**内部**的像素偏移。
                //
                // 断言面：`scroll_item` 只看索引，而「视口顶部落在最后一条长消息的
                // 中段」与「贴在它顶部」是同一个索引 —— 分不开就验不了「切走再切回
                // 位置保持」（2026-11-24 的 bug 正是这种情形被当成"在底部"）。
                "scroll_off": f32::from(self.msg_list_state.logical_scroll_top().offset_in_item),
                // 折叠态快照：断言「点一下摘要/思考有没有真的切过去」只能看这里
                // （截图能看出结果，但分不清「没点中」还是「点了没重绘」）
                "expanded": expanded_json,
                // 是否处于「跟随尾部」：`false` = 用户已上滚，流式增量**不会**再把他
                // 拖回底部。判据见 `ClientApp::follows_tail`（不能只用
                // `is_scrolled_to_end()`：虚拟列表滚到顶部/中部时它返回 None）。
                "following_tail": self.follows_tail(),
                // 虚拟列表的元素数与消息条数是否一致 —— 不一致就是**渲染跟不上数据**
                // （`ListState` 的 element_count 落后：新内容在 `messages` 里、界面上
                // 渲染不出来，用户看到「输出完又丢数据」）。这两个数必须恒等。
                "list_count": self.msg_list_state.item_count(),
                // 视图快照槽位占用（LRU 上限 `MAX_PARKED_SESSIONS`）
                "parked_views": self.parked.len(),
                "last": last_msg,
                // 最近几段的「骨架」：断言「一轮多步是否分成多条消息」「工具卡有没有
                // 拿到结果」只能看这里（截图看不出边界，`text` 又是拍平后的正文）。
                // `segs` 形如 ["thinking","tool","tool"]。
                "recent": self
                    .data()
                    .messages
                    .iter()
                    .rev()
                    .take(10)
                    .rev()
                    .map(|m| {
                        serde_json::json!({
                            "role": &m.role,
                            // 时序号：排查「切会话后消息重复/丢失」只能靠它对齐
                            // （库里的 seq 与界面上的条数必须一一对应）
                            "seq": m.seq,
                            // 压缩点那一行要能在这里断言出来（用户实测的
                            // 「58% → 2% 却看不到压缩点」就是这条链路断的）
                            "compression": m.compression,
                            "segs": m.segs.iter().map(|s| match s {
                                Seg::Text(_) => "text",
                                Seg::Thinking(_) => "thinking",
                                Seg::Tool { .. } => "tool",
                            }).collect::<Vec<_>>(),
                            "tool_calls": m.tool_calls.len(),
                            "tools_done": m.tool_calls.iter().filter(|t| t.result.is_some()).count(),
                            "id_empty": m.id.is_empty(),
                            // 时间戳：断言「历史消息到底有没有时间」的唯一手段
                            // （截图只能证明某一屏，翻历史核对太贵；这里直接看数据）
                            "ts": m.ts,
                            // 正文里的换行个数。Enter 发送的「凭空多一个换行」只能靠它
                            // 断言：光标在末尾时那个换行跟在最后（渲染上不显形），光标在
                            // 中间时它卡在句子里（用户实测一眼可见）—— 两种都要能回归。
                            "newlines": m.text.matches('\n').count(),
                        })
                    })
                    .collect::<Vec<_>>(),
            },
            "input": self.input.read(cx).value().to_string(),
            "sessions_rows": session_rows,
            "sessions_data": self.sessions_data.iter().map(|s| serde_json::json!({
                "id": &s.id, "title": &s.title,
                "working_directory": &s.working_directory,
                "updated_at": &s.updated_at,
            })).collect::<Vec<_>>(),
            // 1.2.17：左栏是一条全局时间线，不再有分组折叠；可见量由一个全局计数控制。
            // `session_query` 是过滤条件（自动化可直接写它，见 `session_query_set`）。
            "sessions_shown": self.sessions_shown,
            "session_query": &self.session_query,
            "dialog": self.dialog.as_ref().map(|d| {
                let mut v = serde_json::json!({ "kind": d.key() });
                if let Dialog::WorkspacePicker { target } = d {
                    v["target"] = serde_json::json!(target.key());
                }
                // 搬迁确认框：把目标路径暴露出来，否则断言不了「选中的到底是哪一个目录」
                if let Dialog::DataDirMigrate { target } = d {
                    v["target"] = serde_json::json!(target);
                }
                if let Dialog::VectorIndexChange { fields } = d {
                    v["fields"] = serde_json::json!(fields);
                }
                v
            }),
            "picker": {
                "open": matches!(self.dialog, Some(Dialog::WorkspacePicker { .. })),
                "current": &self.picker_current,
                "parent": &self.picker_parent,
                "names": self.picker_entries.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
                "entries": self.picker_entries.iter().map(|(n, p)| serde_json::json!({
                    "name": n, "path": p,
                })).collect::<Vec<_>>(),
                "status": &self.picker_status,
            },
            "workspace": {
                "root": &self.data().ws_root,
                "path": &self.data().ws_path,
                "status": &self.data().ws_status,
                "entries": self.data().ws_entries.iter().map(|e| serde_json::json!({
                    "name": &e.name, "path": &e.path, "dir": e.is_dir, "size": e.size,
                })).collect::<Vec<_>>(),
                "file": self.data().ws_file.as_ref().map(|(p, text)| serde_json::json!({
                    "path": p,
                    "lines": text.lines().count(),
                    "chars": text.chars().count(),
                })),
                "diff": {
                    "open": self.data().ws_diff_open,
                    "status": &self.data().ws_diff_status,
                    "files": self.data().ws_diff_files.iter().map(|f| serde_json::json!({
                        "path": &f.path, "status": &f.status,
                        "old_lines": f.old_lines, "new_lines": f.new_lines,
                    })).collect::<Vec<_>>(),
                    "current": self.data().ws_diff.as_ref().map(|(p, text)| serde_json::json!({
                        "path": p,
                        "lines": text.lines().count(),
                        "added": text.lines()
                            .filter(|l| l.starts_with('+') && !l.starts_with("+++")).count(),
                        "removed": text.lines()
                            .filter(|l| l.starts_with('-') && !l.starts_with("---")).count(),
                    })),
                },
            },
            "tasks": {
                "collapsed": self.data().tasks_collapsed,
                "expanded": &self.data().expanded_task,
                "visible": self.data().tasks.len(),
                "all": self.all_tasks.len(),
                "items": self.data().tasks.iter().map(|t| serde_json::json!({
                    "id": &t.id, "kind": &t.kind, "status": &t.status,
                    "description": &t.description,
                    "parent_session_id": &t.parent_session_id,
                    "output_tail_chars": t.output_tail.chars().count(),
                    "error": &t.error,
                    // 已加载的子会话消息条数（活动流是否拉到，看这个）
                    "activity": self.data().task_messages.get(&t.id).map(|m| m.len()),
                })).collect::<Vec<_>>(),
            },
            "todos": self.data().todos.iter().map(|(s, t)| serde_json::json!({
                "status": s, "title": t,
            })).collect::<Vec<_>>(),
            "goals": self.data().goals.iter().map(|g| serde_json::json!({
                "title": &g.title, "status": &g.status, "progress": g.progress,
                "todo_total": g.todo_total, "todo_done": g.todo_done,
            })).collect::<Vec<_>>(),
            // 对外仍是「是否折叠」语义（自动化脚本在用）：存储是 `expanded`
            "todo_bar_collapsed": !self.data().todo_bar_expanded,
            "approvals": self.data().pending_approvals.iter().map(|a| serde_json::json!({
                "request_id": &a.request_id,
                "description": &a.description,
                "risk": &a.risk,
            })).collect::<Vec<_>>(),
            "clarification": self.data().clarification.as_ref().map(|qs| {
                qs.iter().enumerate().map(|(i, (q, opts))| serde_json::json!({
                    "question": q, "options": opts,
                    // 最终答案口径与提交一致（编辑框优先、其次点选）
                    "answer": self.clarify_answer_of(i, cx),
                    "custom": self.clarify_inputs.get(i).map(|ed| ed.read(cx).value().to_string()),
                })).collect::<Vec<_>>()
            }),
            // 追问分步 tab（0..问题数 = 问题屏；== 问题数 = 「补充信息」屏）
            "clarify_tab": self.data().clarify_tab,
            "clarify_extra": self.clarify_extra_of(cx),
            // 编辑框实体的**实际个数**（应为 `问题数 + 1`：每问一个 + 常驻补充信息框）。
            // 断言面：卡片渲染出「补充其他信息（可选）」这块标题，不等于下面那个
            // 输入框真的存在 —— 实体没建起来时用户看到的是标题 + 一片空白
            // （2026-11-22 用户复报），只能靠这个计数把它钉成可判据。
            "clarify_editors": self.clarify_inputs.len(),
            "clarify_inputs_error": self.clarify_inputs_error.clone(),
            "tools": {
                "count": self.tools.len(),
                "query": &self.tools_query,
                "selected": &self.tools_selected,
                "names": self.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
                "items": self.tools.iter().map(|t| serde_json::json!({
                    "name": &t.name,
                    "description": &t.description,
                    // 参数名清单：断言「这个工具带什么参数」不必解析整个 schema
                    "params": t.parameters
                        .get("properties")
                        .and_then(|v| v.as_object())
                        .map(|m| m.keys().cloned().collect::<Vec<_>>())
                        .unwrap_or_default(),
                })).collect::<Vec<_>>(),
            },
            "skills": {
                "count": self.skills.len(),
                "total_calls": self.skills_total_calls,
                "query": &self.skills_query,
                "selected": &self.skills_selected,
                "status": &self.skills_status,
                "content_chars": self.skill_content.as_ref().map(|c| c.chars().count()),
                "content_head": self
                    .skill_content
                    .as_ref()
                    .map(|c| c.chars().take(160).collect::<String>()),
                "names": self.skills.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
                "items": self.skills.iter().map(|s| serde_json::json!({
                    "id": &s.id, "name": &s.name, "description": &s.description,
                    "version": &s.version, "updated_at": &s.updated_at,
                    // 领域（旧字段 category 现在承载领域）与附件数：技能页列表的
                    // 两个胶囊就是它们
                    "category": &s.category, "files_count": s.files_count,
                })).collect::<Vec<_>>(),
                // 选中技能的附件清单（真包才有）：技能页三栏的中间栏就是它
                "files": self.skill_files.iter().map(|f| serde_json::json!({
                    "path": &f.path, "hint": &f.hint, "size_bytes": f.size_bytes,
                })).collect::<Vec<_>>(),
                // 当前打开查看的附件（None = 看入口正文）与它的正文长度
                "open_file": &self.skill_open_file,
                "open_file_chars": self.skill_file_body.as_ref().map(|c| c.chars().count()),
                "stats": self.skill_stats.iter().map(|st| serde_json::json!({
                    "skill_id": &st.skill_id, "total_calls": st.total_calls,
                    "success_calls": st.success_calls, "avg_time_ms": st.avg_time_ms,
                })).collect::<Vec<_>>(),
            },
            "scheduled": {
                "count": self.sched_tasks.len(),
                "status": &self.sched_status,
                "form_open": self.sched_form_open,
                // 正在编辑的任务 id（None = 新建态；保存会走 PUT 而不是 POST）
                "editing": &self.sched_editing,
                // 表单里的启用 / 停用（仅编辑态提交；新建总是启用）
                "form_enabled": self.sched_enabled_form,
                "preset": self.sched_preset,
                "items": self.sched_tasks.iter().map(|t| serde_json::json!({
                    "id": &t.id, "name": &t.name, "interval_secs": t.interval_secs,
                    "workspace": &t.workspace, "prompt": &t.prompt, "enabled": t.enabled,
                    // 结构化生效值（编辑回填的依据；可断言「表单拿到的就是这条任务的规格」）
                    "schedule": &t.schedule, "missed": &t.missed,
                    "last_run_at": t.last_run_at, "next_run_at": t.next_run_at,
                    // 页面实际显示的那行字（与渲染同一函数生成）：把「时间戳 → 相对时间」
                    // 整条链也纳入可断言范围，否则只能靠看图确认
                    "last_run_display": t
                        .last_run_at
                        .as_deref()
                        .and_then(crate::parse_rfc3339_secs)
                        .map(|ts| format!("上次: {}", crate::relative_from_now(ts)))
                        .unwrap_or_default(),
                    "next_run_display": t
                        .next_run_at
                        .as_deref()
                        .and_then(crate::parse_rfc3339_secs)
                        .map(crate::relative_from_now)
                        .unwrap_or_else(|| "待定".to_string()),
                    "last_result": &t.last_result,
                })).collect::<Vec<_>>(),
            },
            "memory": {
                "count": self.memories.len(),
                "status": &self.memories_status,
                "selected": &self.memory_selected,
                "detail_open": self.memory_detail_open,
                "items": self.memories.iter().map(|m| serde_json::json!({
                    "uri": &m.uri, "name": &m.name, "relative_path": &m.relative_path,
                    "importance": m.importance, "updated_at": &m.updated_at,
                    "tags": &m.tags,
                    // 三层各自是否有内容（断言「记忆有 L1/L2」不必拉全文）
                    "has_l0": m.abstract_text.is_some(),
                    "has_l1": m.overview_text.is_some(),
                    "has_l2": m.detail_text.is_some(),
                })).collect::<Vec<_>>(),
            },
            "insights": {
                "status": &self.insights_status,
                "usage_days": self.usage_days,
                "scheduler": {
                    "running": self.scheduler_running,
                    "executing": &self.scheduler_executing,
                    "task_count": self.sched_status_tasks.len(),
                    "tasks": self.sched_status_tasks.iter().map(|t| serde_json::json!({
                        "id": &t.id, "name": &t.name, "interval_secs": t.interval_secs,
                        "run_count": t.run_count, "next_due_in_secs": t.next_due_in_secs,
                    })).collect::<Vec<_>>(),
                },
                "stats": self.insight_stats.as_ref().map(|s| serde_json::json!({
                    "skills_tracked": s.total_skills_tracked,
                    "skill_calls": s.total_skill_calls,
                    "tools_tracked": s.total_tools_tracked,
                    "tool_calls": s.total_tool_calls,
                    "docs_tracked": s.total_docs_tracked,
                    "searches": s.total_searches,
                })),
                "usage": self.usage_total.as_ref().map(|t| serde_json::json!({
                    "calls": t.calls, "total_tokens": t.total_tokens,
                    "cache_hit_rate": t.cache_hit_rate,
                    "uncached_input": t.uncached_input,
                    "cached_input": t.cached_input,
                    "completion_tokens": t.completion_tokens,
                })),
                "usage_groups": self.usage_grouped.iter().map(|g| serde_json::json!({
                    "group": &g.group, "calls": g.calls,
                    "total_tokens": g.total_tokens, "cache_hit_rate": g.cache_hit_rate,
                })).collect::<Vec<_>>(),
            },
            // 设置页：字段引擎（脏计数 + 每个字段的编辑态/配置态）+ 各栏目独立状态。
            // 断言直接看这里：值是否真变了、脏不脏、哪些字段需重启——都不靠截图。
            "settings_fields": {
                "tab": self.settings_tab.key(),
                "config_loaded": self.raw_config.is_some(),
                "dirty_count": self.settings_dirty_count(cx),
                "msg": &self.settings_msg,
                "msg_err": self.settings_msg_err,
                "field_count": FIELDS.len(),
                // 当前处于编辑态的卡片（`None` = 整页只读）。
                //
                // 只读态**没有**「回填」这道工序：值直接由 `raw_config` 渲染。
                // 断言要看的因此是「这张卡片进没进编辑」，而不是「编辑器填没填」。
                "edit_section": self.settings_edit_section,
                // 「+ 新建会话」选中的待绑定目录。它在**发首条消息时**被 take 掉并随
                // 请求下发（`send_text` → `body["working_directory"]`），服务端建会话时
                // 固化。这里暴露出来，是为了断言「picker 确认后确实写进去了」——
                // 只靠读代码判断不了（`start_new_session` 内部会把它重置成 None）。
                "new_session_workspace": self.new_session_workspace.clone(),
                "new_session_is_unbound": self.current_session.is_none()
                    && self.data().messages.is_empty(),
                "editable_tabs": FIELDS
                    .iter()
                    .map(|f| f.tab.key())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>(),
                "fields": self.settings_field_snapshot(cx).into_iter().map(
                    |(path, label, edit, cfg, dirty, restart)| serde_json::json!({
                        "path": path, "label": label, "value": edit,
                        "config": cfg, "dirty": dirty, "restart": restart,
                        // 编辑器原始内容：这才是界面上真正显示的字符串
                        "editor": self.field_editor_text(path, cx),
                    })
                ).collect::<Vec<_>>(),
            },
            // 命令执行底层（**运行时事实**，不是配置值）：自动化断言「切 shell 真的
            // 生效了」看这里——配置写 auto 时 `configured` 与 `kind` 本来就不同。
            "executor_shell": self.executor_shell.as_ref().map(|s| serde_json::json!({
                "configured": &s.configured,
                "kind": &s.kind,
                "executable": &s.executable,
                "args": &s.args,
                "shell_program": &s.shell_program,
                "msg": &self.executor_shell_msg,
            })),
            "settings_extras": {
                "soul": {
                    "loaded": self.soul_loaded,
                    "chars": self.soul_editor.read(cx).value().chars().count(),
                    "default_chars": self.soul_default.chars().count(),
                    "same_as_default": soul_same_as_default,
                    "msg": &self.soul_msg,
                    "msg_err": self.soul_msg_err,
                },
                "mcp": {
                    "count": self.mcp_servers.len(),
                    "form_open": self.mcp_form_open,
                    "msg": &self.mcp_msg,
                    "msg_err": self.mcp_msg_err,
                    "servers": self.mcp_servers.iter().map(|s| serde_json::json!({
                        "name": &s.name, "command": &s.command, "args": &s.args,
                        "enabled": s.enabled, "test": self.mcp_test.get(&s.name),
                    })).collect::<Vec<_>>(),
                },
                "usage_page": {
                    "days": self.usage_days,
                    "group_by": self.usage_group_by,
                    "msg": &self.usage_msg,
                },
                "health": {
                    "status": self.health_info.as_ref().map(|h| h.status.clone()),
                    "version": self.health_info.as_ref().map(|h| h.version.clone()),
                    "data_dir": self.health_info.as_ref().map(|h| h.data_dir.clone()),
                    "pid": self.health_info.as_ref().map(|h| h.pid),
                    // 配置里的数据目录与服务实际是否同一处（`\\?\` 前缀不误报）
                    "config_data_dir": self
                        .raw_config
                        .as_ref()
                        .and_then(|c| crate::pages::settings::fields::json_get(c, "storage.data_dir"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    "dir_matches_config": match (
                        self.health_info.as_ref().map(|h| h.data_dir.as_str()),
                        self.raw_config
                            .as_ref()
                            .and_then(|c| {
                                crate::pages::settings::fields::json_get(c, "storage.data_dir")
                            })
                            .and_then(|v| v.as_str()),
                    ) {
                        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => {
                            Some(crate::same_dir(a, b))
                        }
                        _ => None,
                    },
                    "msg": &self.health_msg,
                },
            },
            "approvals_page": {
                "mode": &self.approval_mode,
                "auto": self.approval_auto,
                "timeout_secs": self.approval_timeout,
                "max_pending": self.approval_max_pending,
                "prompt_commands": &self.approval_prompt_cmds,
                "rule_count": self.approval_rules.len(),
                "rules": self.approval_rules.iter().map(|r| serde_json::json!({
                    "name": &r.name, "decision": &r.decision, "enabled": r.enabled,
                })).collect::<Vec<_>>(),
                "pending_confirmations": &self.pending_confirmations,
                "confirmed_action_count": self.confirmed_action_count,
                "history_count": self.approval_history.len(),
                "history": self.approval_history.iter().take(20).map(|h| serde_json::json!({
                    "description": &h.description, "risk": &h.risk,
                    "decision": &h.decision, "session_id": &h.session_id,
                    "result": h.result,
                })).collect::<Vec<_>>(),
                "status": &self.approvals_page_status,
            },
            "knowledge": {
                "tab": self.kb_tab,
                "status": &self.kb_status,
                "path": &self.kb_path,
                "entries": self.kb_entries.iter().map(|e| serde_json::json!({
                    "uri": &e.uri, "name": &e.name, "is_dir": e.is_dir,
                    "has_l0": e.has_abstract, "has_l1": e.has_overview, "has_l2": e.has_detail,
                })).collect::<Vec<_>>(),
                "selected": &self.kb_selected,
                "content_level": self.kb_content.as_ref().map(|(l, _)| l.clone()),
                "content_chars": self.kb_content.as_ref().map(|(_, c)| c.chars().count()),
                "ingest_results": self.kb_ingest_results.iter().map(|(n, s)| serde_json::json!({
                    "filename": n, "status": s,
                })).collect::<Vec<_>>(),
                // 内嵌文件浏览器（不是 OS 对话框 → 可自动化）
                "browse": {
                    "dir": &self.kb_browse_dir,
                    "status": &self.kb_browse_status,
                    "show_hidden": self.kb_show_hidden,
                    "entries": self.kb_browse_entries.iter().map(|e| serde_json::json!({
                        "name": &e.name, "path": &e.path,
                        "is_dir": e.is_dir, "size": e.size,
                    })).collect::<Vec<_>>(),
                    "picked": &self.kb_picked,
                },
                "results": self.kb_results.iter().map(|r| serde_json::json!({
                    "id": &r.id, "source": &r.source, "score": r.score,
                    // 标题（L0 摘要）与正文预览：搜索结果卡片到底显示成什么，
                    // 只能靠这两项断言（曾经两者全空 → 一排只有分数的空卡片）
                    "title": &r.title,
                    "content_head": r.content.chars().take(120).collect::<String>(),
                })).collect::<Vec<_>>(),
            },
            "roles": {
                "count": self.roles.len(),
                "query": &self.roles_query,
                "selected": &self.roles_selected,
                "status": &self.roles_status,
                "action_msg": &self.roles_action_msg,
                "detail": self.role_detail.as_ref().map(|d| serde_json::json!({
                    "system_prompt_chars": d.system_prompt.chars().count(),
                    "system_prompt_head": d.system_prompt.chars().take(200).collect::<String>(),
                    "tools": &d.tools,
                })),
                "stats": {
                    "total_calls": self.roles_stats.total_calls,
                    "success_rate": self.roles_stats.success_rate,
                },
                "items": self.roles.iter().map(|r| serde_json::json!({
                    "name": &r.name, "source": &r.source, "status": &r.status,
                    "version": r.version, "purpose": &r.purpose,
                    "tool_count": r.tool_count, "model": &r.model, "usage": r.usage,
                })).collect::<Vec<_>>(),
            },
            "models_page": {
                "status": &self.settings_status,
                "error": self.settings_error,
                // 设置页二级栏目（14 个，与 vite `SettingsPanel` 的 TABS 同序）
                "tab": self.settings_tab.key(),
                "tabs": SettingsTab::ALL.iter().map(|t| t.key()).collect::<Vec<_>>(),
                "config_loaded": self.raw_config.is_some(),
                "menu_open": self.model_menu_open,
                "session_model": &self.data().session_model,
                "current_model": self.current_model_label(),
                "editing_provider": &self.editing_provider,
                "models": self.models.iter().map(|m| serde_json::json!({
                    "provider": &m.provider, "name": &m.name,
                    "capabilities": &m.capabilities, "context": m.context,
                    "is_chat": m.is_chat,
                    "is_embedding": m.is_embedding,
                    "is_vision": m.is_vision,
                    "caps": &m.caps,
                    // 生效规格（后端 model_specs 解析结果）：ctx/out/in 三项，
                    // 拿不到时是 null（此时行内展示回退到显式 context）
                    "spec": m.spec.map(|s| serde_json::json!({
                        "context": s.context, "output": s.output, "input": s.input,
                    })),
                    // 思考强度（显式配置；空 = 会话里不显示选择器）+ 内置目录建议
                    "reasoning_efforts": &m.reasoning_efforts,
                    "thinking_param": &m.thinking_param,
                    "catalog_efforts": &m.catalog_efforts,
                })).collect::<Vec<_>>(),
                // 默认模型工具条（按能力各一个；vision 为 None = 跟随默认对话）
                "defaults": {
                    "chat": crate::pages::settings::model_defaults::current_pref(&self.models, crate::pages::settings::model_defaults::PrefKind::Chat)
                        .map(|(p, n)| format!("{p}/{n}")),
                    "vision": crate::pages::settings::model_defaults::current_pref(&self.models, crate::pages::settings::model_defaults::PrefKind::Vision)
                        .map(|(p, n)| format!("{p}/{n}")),
                    "embedding": crate::pages::settings::model_defaults::current_pref(&self.models, crate::pages::settings::model_defaults::PrefKind::Embedding)
                        .map(|(p, n)| format!("{p}/{n}")),
                    "display": {
                        "chat": crate::pages::settings::model_defaults::pref_display(&self.models, crate::pages::settings::model_defaults::PrefKind::Chat),
                        "vision": crate::pages::settings::model_defaults::pref_display(&self.models, crate::pages::settings::model_defaults::PrefKind::Vision),
                        "embedding": crate::pages::settings::model_defaults::pref_display(&self.models, crate::pages::settings::model_defaults::PrefKind::Embedding),
                    },
                    "open": self.prefs_open.map(|k| k.key()),
                    // 下拉候选（每条 `provider/model`）：候选行里**必须带供应商**
                    // （跨供应商的同名模型只靠名字分不出来），端到端据此断言
                    "options": {
                        "chat": crate::pages::settings::model_defaults::pref_choices(&self.models, crate::pages::settings::model_defaults::PrefKind::Chat)
                            .into_iter().map(|(p, n)| format!("{p}/{n}")).collect::<Vec<_>>(),
                        "vision": crate::pages::settings::model_defaults::pref_choices(&self.models, crate::pages::settings::model_defaults::PrefKind::Vision)
                            .into_iter().map(|(p, n)| format!("{p}/{n}")).collect::<Vec<_>>(),
                        "embedding": crate::pages::settings::model_defaults::pref_choices(&self.models, crate::pages::settings::model_defaults::PrefKind::Embedding)
                            .into_iter().map(|(p, n)| format!("{p}/{n}")).collect::<Vec<_>>(),
                    },
                },
                "providers": self.providers.iter().map(|p| serde_json::json!({
                    "name": &p.name, "endpoint": &p.endpoint,
                    "model_count": p.model_count,
                })).collect::<Vec<_>>(),
                // 模型服务的增删改状态（与整页 `settings_status` 分开）
                "msg": &self.models_msg,
                "msg_err": self.models_msg_err,
                // 模型编辑器（新增 / 编辑共用）：打开时给出目标、族、能力、全部输入框与冲突
                "model_editor": self.model_editor.as_ref().map(|e| serde_json::json!({
                    "target": e.target.as_ref().map(|(p, n)| serde_json::json!({ "provider": p, "model": n })),
                    "provider": &e.provider,
                    "family": if e.family == crate::types::ModelFamily::Llm { "llm" } else { "emb" },
                    "caps": &e.caps,
                    "name": e.name.read(cx).value().to_string(),
                    "context": e.ctx.read(cx).value().to_string(),
                    "output": e.out.read(cx).value().to_string(),
                    "input": e.input.read(cx).value().to_string(),
                    "efforts": e.efforts.read(cx).value().to_string(),
                    "param": &e.param,
                    "conflict": &e.conflict,
                })),
                "prov_form_open": self.prov_form_open,
                "delete_confirm": self.delete_confirm.as_ref().map(|(k, p, m)| serde_json::json!({
                    "kind": k, "provider": p, "model": m,
                })),
            },
            "usage": {
                // 上下文环口径：分子 = 最近一轮请求的 `prompt_tokens`（不是
                // `total_tokens`），分母 = 模型声明的窗口（缺失时才用流式上报值）
                "ctx_used": self.ctx_usage().map(|u| u.prompt_tokens),
                "ctx_window": self.ctx_window(),
                "ctx_pct": self.ctx_pct(),
                "ctx_cache_read": self.ctx_usage().map(|u| u.cache_read),
                "ctx_completion": self.ctx_usage().map(|u| u.completion_tokens),
                "ctx_panel_open": self.data().ctx_panel_open,
                "ctx_compressing": self.ctx_compressing,
                // 图片放大遮罩是否打开（点击用户消息图片）
                "zoomed_image": self.zoomed_image.is_some(),
                // 待发送附件数（图片）
                "composer_images": self.composer_images.len(),
                // 输入框里**行内文件 chip** 的路径（编辑器正文扫出来的，唯一真相源）。
                // 断言靠它：① 粘贴文件后正文里的 `@file:` 标记数与这里一致；
                // ② 清空/发送后归零。早先这里暴露的是附件区那份独立列表
                // （`composer_files`）—— 已随死路径一起删除，见 `attach_files`。
                "composer_file_refs": self
                    .input
                    .read(cx)
                    .buffer
                    .file_refs()
                    .into_iter()
                    .map(|r| r.path)
                    .collect::<Vec<_>>(),
                // 输入框高度不再由前端估算（改由 `TextareaState::auto_grow(1, 8)`
                // 按真实字形测量），所以这里没有可断言的数值字段；多行输入是否真的
                // 撑高，用截图/肉眼验（自动化侧可断言的是 `composer_text` 与
                // `composer_images`）。
                // 只暴露 data URL 的 mime 前缀（`data:image/png`）。粘贴链路最常见的
                // 故障就是「格式没转」——Windows 截图是 BMP，后端只认
                // PNG/JPEG/WebP/GIF，不转直接 400。断言要看得见，又不能把图片字节
                // 塞进 state（ADR-052：state 是断言面，不是数据通道）。
                "composer_image_mimes": self
                    .composer_images
                    .iter()
                    .map(|u| u.split(',').next().unwrap_or_default().to_string())
                    .collect::<Vec<_>>(),
                // 系统托盘（D2）：是否找到了本进程的主窗口（找不到 = 托盘显隐失效）
                "tray": {
                    "available": crate::tray::is_available(),
                    "quitting": crate::tray::is_quitting(),
                    "window_visible": crate::tray::is_main_window_visible(),
                },
                // 全局快捷键（D3）：注册失败通常是组合键被其他程序占用
                "hotkey": {
                    "combo": crate::hotkey::combo(),
                    "registered": crate::hotkey::is_registered(),
                },
                // 内建截图（C）：仅 `--features screenshot` 构建会产生值。
                // 与 `scripts/ui-shot.ps1` 的区别见 `ClientApp::screenshot_to` 的文档
                "screenshot": self.last_screenshot.as_ref().map(|(p, w, h)| {
                    serde_json::json!({ "path": p, "width": w, "height": h })
                }),
                // 输入框正文（@ 引用插入后断言它含 `@file:"..."`；
                // 走 `read(cx)` 拿实体真值，不是副本——副本会和实体漂移）
                "composer_text": self.input.read(cx).value(),
                // 上一帧排版出的视觉行数（断言「长文本是否真的换行」）
                "composer_rows": self.input.read(cx).rows_cache.get(),
                // 输入的选区（字节区间；断言「按住拖动能不能选中」）
                "composer_selection": input_selection_json(&self.input, cx),
                "ctx_compress": self.data().ctx_compress.as_ref().map(|(ok, m)| serde_json::json!({
                    "ok": ok, "message": m,
                })),
                // 思考强度：档位集来自当前模型声明；`options` 为 None = 该模型不支持思考
                "thinking": self.data().thinking.clone(),
                // false = 还没从服务端确认（选择器显示「…」）。断言「未知态会收敛」
                // 靠它：`select_session` 之后立刻读是 false，settle 之后应变 true。
                "thinking_loaded": self.data().thinking_loaded,
                "thinking_label": self.thinking_label(),
                "thinking_options": self.thinking_options(),
                "thinking_menu_open": self.thinking_menu_open,
                "session": self.data().session_usage.map(|(i, c, o)| serde_json::json!({
                    "input_uncached": i, "input_cached": c, "output": o,
                })),
                // 统计行数字滚动的**中间帧**（None = 静止，直接显示权威值）：
                // 数值刚变的那 260ms 内非空 —— 断言「不是硬跳」靠它（ADR-052：
                // state 是断言面）。权威值仍是上面的 `session`。
                "session_shown": self.data().usage_shown.map(|(i, c, o)| serde_json::json!({
                    "input_uncached": i, "input_cached": c, "output": o,
                })),
                "request": self.data().request_perf.map(|(ttft, dur, completion)| serde_json::json!({
                    "ttft_ms": ttft, "duration_ms": dur,
                    "completion_tokens": completion,
                    "tokens_per_sec": tokens_per_sec(ttft, dur, completion),
                })),
            },
        })
    }

    /// 执行一个语义动作（`POST /act` 的载荷），返回 `{ok, action[, error]}`。
    fn automation_act(
        &mut self,
        cmd: &serde_json::Value,
        cx: &mut gpui_kit::Context<Self>,
    ) -> serde_json::Value {
        let action = cmd
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        match self.apply_action(action, cmd, cx) {
            Ok(()) => serde_json::json!({ "ok": true, "action": action }),
            Err(e) => serde_json::json!({ "ok": false, "action": action, "error": e }),
        }
    }

    /// 把键盘焦点放进输入框。
    ///
    /// 键盘类回归（Enter 发送 / Shift+Enter 换行 / Ctrl+V 贴图）必须真的按键，而
    /// 按键只送到**有焦点**的窗口与控件；早先这类测试只能靠「点屏幕坐标」，布局一
    /// 改就假失败。这里转手调用 `FocusHandle::focus`（与真实点击同一条路径）。
    fn composer_focus(&mut self, cx: &mut gpui_kit::Context<Self>) -> Result<(), String> {
        let handle = self.window_handle;
        let input = self.input.clone();
        handle
            .update(cx, move |_, window, cx| {
                let focus = input.read(cx).focus_handle.clone();
                focus.focus(window, cx);
            })
            .map_err(|e| format!("窗口已关闭：{e}"))?;
        cx.notify();
        Ok(())
    }

    /// 往单行输入框写值（自动化动作共用；写值要 `&mut Window`，经窗口句柄现取）。
    fn set_input_text(
        &mut self,
        entity: Entity<InputState>,
        text: String,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<(), String> {
        let handle = self.window_handle;
        handle
            .update(cx, move |_, window, cx| {
                entity.update(cx, |state, cx| state.set_value(text, window, cx));
            })
            .map_err(|e| format!("窗口已关闭：{e}"))?;
        cx.notify();
        Ok(())
    }

    /// 动作分派。每个分支只调既有方法，不新造逻辑。
    fn apply_action(
        &mut self,
        action: &str,
        cmd: &serde_json::Value,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<(), String> {
        match action {
            // ---- 导航 ----
            "switch_tab" => {
                let key = arg_str(cmd, "view")?;
                let view = View::from_key(&key).ok_or_else(|| format!("未知视图：{key}"))?;
                // 走 `switch_view`（与侧栏点击同一份）：页内首次进入的补拉住在那里，
                // 直接赋 `self.view` 会跳过它（实测：文件页树因此一直为空）
                self.switch_view(view, cx);
            }
            // ⚠️ 这里只能传 `None`：`AnyWindowHandle::update` 给的是 `&mut AnyView`
            // （窗口根视图），拿不到 `&mut ClientApp`，因此**自动化无法构造与
            // `on_click` 相同的借用上下文**。真实点击路径（`Some(window)`）的正确性
            // 因此不能靠这条自动化验证——它由「有 window 就直接用、不二次借用」
            // 这个写法本身保证（同 crate 先例：`insert_into_composer`），并且
            // `restore_composer_draft` 会在 state 里记录实际走的分支
            // （`usage.draft_restore_path`），复现时能直接看出是哪条。
            "select_session" => self.open_session(arg_str(cmd, "id")?, None, cx),
            "new_session" => self.start_new_session(None, cx),
            // 虚拟 tab（未开始的新会话）的两条真实点击路径：Tab 本体 = 激活回空态，
            // Tab 上的 × = 丢弃它选定的目录。这里调的是与按钮 **同一个方法**，
            // 不另写一套（ADR-052：动作必须复用真实交互路径，否则测过的不是用户点的）。
            "activate_pending_tab" => self.activate_pending_session(None, cx),
            "dismiss_pending_tab" => self.dismiss_pending_session(cx),
            // 关掉一个会话 Tab（与点 × 同一条路径：`close_tab`）。带 `window` 的那条
            // 路径在真实点击里走 `Some(window)`，自动化走 `None`（同其它动作口径）。
            "close_tab" => self.close_tab(arg_str(cmd, "id")?, None, cx),
            "reload" => {
                self.load_sessions(cx);
                self.load_tasks(cx);
                if self.current_session.is_some() {
                    self.load_todos_goals(cx);
                    self.load_approvals(cx);
                }
                cx.notify();
            }
            // 发草稿（正文 + 附件）：走 `send_text` 这条真实发送路径，验证「草稿区
            // chip 在发送时展开成 `@file:` 标记、消息气泡里再渲染回 chip」。
            // 与「点发送按钮」的唯一差别是少了 Enter 那个换行的清理（需要 window）
            "send_composer" => {
                self.send_draft(cx)?;
            }
            // ---- 对话 ----
            "send_message" => self.send_text(arg_str(cmd, "text")?, cx),
            "stop_turn" => self.stop_current_turn(cx),
            // 把焦点放进输入框。键盘类回归（Enter 发送、Shift+Enter 换行、Ctrl+V 贴图）
            // 必须真的按键，而按键只送到有焦点的窗口 —— 没有这个动作，脚本只能靠
            // 「点屏幕坐标」，一改布局就假失败。
            "composer_focus" => self.composer_focus(cx)?,
            // 上滚加载更早一页（与顶部「↑ 加载更早的消息」按钮同一个方法）
            "load_older" => self.load_older_messages(cx),
            // ---- 左栏 ----
            // 一条全局时间线：只剩「查看更多」（展开上限 +N）。
            "expand_sessions" | "expand_group" => self.expand_sessions(cx),
            // 写入左栏过滤条件并重算派生行（验证「搜索 → 列表」这条链路）。
            //
            // 只写 `session_query`（单一事实源）+ `rebuild_session_rows`，**不动输入框
            // 内容**：`InputState`（gpui-component 0.6.6）只有 `value()` 没有 `set_value`，
            // 无法回填视觉值。真实用户路径是「输入框 Change → 写 query → 重算」，
            // 两条路径共用的正是这一步重算。
            "session_query_set" => {
                self.session_query = arg_opt(cmd, "q").unwrap_or_default();
                self.sessions_shown = 0;
                self.rebuild_session_rows(cx);
            }
            // 归档 / 取消归档（ADR-061）：与行内归档按钮调用**同一个方法**
            // （按钮回调只多一步「从行数据取 id」），满足 ADR-052 的「动作复用真实路径」。
            "archive_session" => {
                let id = arg_str(cmd, "id")?;
                // 缺省 true = 归档；显式 `false` = 取消归档
                let archived = cmd
                    .get("archived")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                self.set_session_archived(id, archived, cx);
            }
            // 左栏「已归档 / 返回会话列表」入口的同一个方法
            "toggle_archived_view" => self.toggle_archived_view(cx),
            // ---- 目录选择器 ----
            "open_picker" => {
                let target = match arg_str(cmd, "target")?.as_str() {
                    "session" => PickerTarget::Session,
                    "new_session" => PickerTarget::NewSession,
                    other => return Err(format!("target 只能是 session / new_session：{other}")),
                };
                self.open_workspace_picker(target, cx);
            }
            "picker_enter" => {
                // 二选一：`name`（按当前层可见的子目录名）或 `path`（绝对路径）
                let path = match arg_opt(cmd, "path") {
                    Some(p) => p,
                    None => {
                        let name = arg_str(cmd, "name")?;
                        self.picker_entries
                            .iter()
                            .find(|(n, _)| n == &name)
                            .map(|(_, p)| p.clone())
                            .ok_or_else(|| format!("当前层没有目录：{name}"))?
                    }
                };
                self.load_picker_dirs(path, cx);
                cx.notify();
            }
            "picker_up" => {
                let parent = self.picker_parent.clone().ok_or("已在浏览根")?;
                self.load_picker_dirs(parent, cx);
                cx.notify();
            }
            "picker_confirm" => {
                let Some(Dialog::WorkspacePicker { target }) = self.dialog.clone() else {
                    return Err("目录选择器未打开".to_string());
                };
                self.confirm_workspace_picker(target, None, cx);
            }
            "picker_cancel" => {
                self.dialog = None;
                cx.notify();
            }
            // ---- 文件页 ----
            "ws_enter" => {
                let path = arg_opt(cmd, "path").unwrap_or_default();
                self.load_workspace_tree(path, cx);
                cx.notify();
            }
            "ws_open_file" => self.load_workspace_file(arg_str(cmd, "path")?, cx),
            // `open: true/false` 显式指定，不带才取反。
            // 只给 toggle 的话调用方无法表达「我要它开着」——实测踩过：第一次调用
            // 打开、第二次（想确认仍然开着）反而关掉了。
            "ws_diff" | "ws_diff_toggle" => {
                let open = cmd
                    .get("open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!self.data().ws_diff_open);
                self.data_mut().ws_diff_open = open;
                if open {
                    self.load_workspace_diff_list(cx);
                }
                cx.notify();
            }
            "ws_diff_open" => self.load_workspace_diff(arg_str(cmd, "path")?, cx),
            // ---- 任务面板 ----
            "expand_task" => {
                let id = arg_opt(cmd, "id");
                self.data_mut().expanded_task = id.clone();
                if let Some(id) = id {
                    self.load_task_messages(id, cx);
                }
                cx.notify();
            }
            "tasks_collapse" => {
                self.data_mut().tasks_collapsed = cmd
                    .get("collapsed")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                cx.notify();
            }
            "cancel_task" => self.cancel_task(arg_str(cmd, "id")?, cx),
            // ---- 待办 / 审批 / 追问 ----
            // 同上：`collapsed` 显式指定，不带才取反
            "todo_bar" | "toggle_todo_bar" => {
                let collapsed = cmd
                    .get("collapsed")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(self.data().todo_bar_expanded);
                self.data_mut().todo_bar_expanded = !collapsed;
                cx.notify();
            }
            // 上下文详情面板：`open` 显式指定，不带才取反（同上面两处的口径）
            "ctx_panel" => {
                self.data_mut().ctx_panel_open = cmd
                    .get("open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!self.data().ctx_panel_open);
                if !self.data().ctx_panel_open {
                    self.data_mut().ctx_compress = None;
                }
                // 两个浮层同一位置：开一收一
                self.model_menu_open = false;
                cx.notify();
            }
            // 压缩当前会话：只转既有方法（D8：动作不新造逻辑）
            "compress_session" => self.compress_session(cx),
            // 思考强度下拉：`open` 显式指定，不带才取反（同其余浮层口径）
            "thinking_menu" => {
                self.thinking_menu_open = cmd
                    .get("open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!self.thinking_menu_open);
                // 三个浮层互斥：开一收二
                self.model_menu_open = false;
                self.data_mut().ctx_panel_open = false;
                cx.notify();
            }
            // 选择思考强度：`effort` 缺省/`off` = default（不附加思考参数）
            "select_thinking" => {
                let effort = arg_opt(cmd, "effort").filter(|v| v != "off");
                self.select_thinking(effort, cx);
            }
            // 消息区滚到顶部 / 底部：验证「用户气泡」这类靠上内容时必需
            // （列表默认 `ListAlignment::Bottom`，打开会话即贴底）
            "scroll_messages" => {
                match arg_str(cmd, "to")?.as_str() {
                    "top" => {
                        // 与用户上滚等价：先把「上滚」标志置真。`scroll_to` 是**程序
                        // 滚动**，不会触发列表的滚动监听——不显式置位就等于「没上滚过」，
                        // 下一个流式增量会立刻把视图拉回底部（实测复现）。
                        self.msg_scrolled_up.set(true);
                        self.msg_list_state.scroll_to(gpui_kit::ListOffset {
                            item_ix: 0,
                            offset_in_item: gpui_kit::px(0.),
                        });
                    }
                    "end" | "bottom" => {
                        // 回到底部并恢复跟随（与用户滚到底部等价）
                        self.msg_scrolled_up.set(false);
                        self.msg_list_state.scroll_to_end();
                    }
                    other => return Err(format!("to 只能是 top / bottom：{other}")),
                }
                // ⚠️ 必须触发重绘：`scroll_to` 只改内部状态，不 notify 界面不会动
                // （此前漏了这一句，导致「滚到顶部」从没生效，验证一直在看底部）
                cx.notify();
            }
            // 模型下拉：`open` 显式指定，不带才取反（三个浮层同口径、互斥）
            // 从系统剪贴板贴图（= Ctrl+V 的同一份实现：`Textarea::on_paste` 的图片
            // 分支最终也落到 `paste_image_from_clipboard` ⇒ `composer_images`）
            "paste_image" => {
                if !self.paste_image_from_clipboard(cx) {
                    return Err("剪贴板里没有图片（先截图到剪贴板再试）".to_string());
                }
            }
            // 粘贴**文件**（资源管理器里复制的文件在剪贴板里是 CF_HDROP）：
            // 与真实 Ctrl+V 走**同一个入口** `paste_files_from_item`（`Textarea::on_paste`
            // 的文件分支就是它），只是省掉 keystroke 派发（自动化端口不抢用户焦点）。
            // 与上面的 `paste_image` 同一手法：真实路径的函数 + 自动化触发。
            "paste_files" => {
                // 给 `paths` 就直接收（验收脚本走这条：`Clipboard::SetFileDropList`
                // 在剪贴板被别的程序独占时会失败，那是环境问题，不该让界面断言假红）；
                // 不给则读真实剪贴板，走 Ctrl+V 的同一条 `paste_files_from_item`。
                if let Some(arr) = cmd.get("paths").and_then(|v| v.as_array()) {
                    let paths: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect();
                    if !self.attach_files(paths, cx) {
                        return Err("paths 里没有可收的路径（空串或已引用过）".to_string());
                    }
                } else {
                    let item = cx
                        .read_from_clipboard()
                        .ok_or_else(|| "剪贴板为空".to_string())?;
                    if !self.paste_files_from_item(&item, cx) {
                        return Err(
                            "剪贴板里没有文件（先在资源管理器复制一个文件再试）".to_string()
                        );
                    }
                }
            }
            // 图片放大（对齐 vite `ZoomableImage`）：不带 `open` 时取反；
            // 打开时取当前消息里**最近一条含图消息的第一张**（验证用）
            "zoom_image" => {
                let open = cmd
                    .get("open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(self.zoomed_image.is_none());
                if open {
                    let src = self
                        .data()
                        .messages
                        .iter()
                        .rev()
                        .flat_map(|m| m.images.iter())
                        .next()
                        .cloned();
                    self.zoomed_image =
                        src.as_deref()
                            .and_then(decode_data_url)
                            .map(|(format, bytes)| {
                                Arc::new(gpui_kit::Image::from_bytes(format, bytes))
                            });
                } else {
                    self.zoomed_image = None;
                }
                cx.notify();
            }
            "model_menu" => {
                self.model_menu_open = cmd
                    .get("open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!self.model_menu_open);
                self.thinking_menu_open = false;
                self.data_mut().ctx_panel_open = false;
                cx.notify();
            }
            "respond_approval" => {
                let decision = arg_str(cmd, "decision")?;
                let request_id = match arg_opt(cmd, "request_id") {
                    Some(id) => id,
                    None => self
                        .data()
                        .pending_approvals
                        .first()
                        .map(|a| a.request_id.clone())
                        .ok_or("没有待审批项")?,
                };
                // `respond_approval` 收 `&'static str`，只能走这两个字面量
                match decision.as_str() {
                    "approve" => self.respond_approval(request_id, "approve", None, cx),
                    "deny" => self.respond_approval(request_id, "deny", None, cx),
                    other => return Err(format!("decision 只能是 approve / deny：{other}")),
                }
            }
            // 点追问某题的某个选项（复用真实点击路径：会写入答案并自动跳到下一屏）
            "pick_clarify_option" => {
                let qi: usize = arg_str(cmd, "index")?
                    .parse()
                    .map_err(|_| "index 必须是数字".to_string())?;
                let Some(questions) = self.data().clarification.clone() else {
                    return Err("当前没有待回答的追问".to_string());
                };
                let tab = self
                    .data()
                    .clarify_tab
                    .min(questions.len().saturating_sub(1));
                let option = questions[tab]
                    .1
                    .get(qi)
                    .cloned()
                    .ok_or_else(|| format!("第 {} 题没有第 {} 个选项", tab + 1, qi + 1))?;
                self.pick_clarify_option(tab, option, cx);
            }
            // 切追问的某一屏（0..问题数 = 问题屏；== 问题数 = 补充信息）
            "clarify_tab" => {
                let tab: usize = arg_str(cmd, "tab")?
                    .parse()
                    .map_err(|_| "tab 必须是数字".to_string())?;
                let max = self
                    .data()
                    .clarification
                    .as_ref()
                    .map(|q| q.len())
                    .unwrap_or(0);
                self.data_mut().clarify_tab = tab.min(max);
                cx.notify();
            }
            // 写追问编辑框正文（多行输入的布局验收用）：与用户键入落到同一个
            // `TextareaState::set_value`，不另造路径。`index == 问题数` 是「补充信息」框。
            //
            // 为什么需要它：多行输入的**抖动**只有在「内容变化 → 重排」时才出现，
            // 而 `/state` 里读不到编辑器的行高/滚动位置；靠真实键盘敲字无法自动化。
            // 有了这个入口就能「逐字递增地写 + 每步截图」，把「渲染是否稳定」变成
            // 可比较的像素事实。
            "clarify_set" => {
                let ix: usize = arg_str(cmd, "index")?
                    .parse()
                    .map_err(|_| "index 必须是数字".to_string())?;
                let text = arg_str(cmd, "text")?;
                let Some(ed) = self.clarify_inputs.get(ix).cloned() else {
                    return Err(format!(
                        "第 {ix} 个追问编辑框不存在（clarify_editors 共 {}）",
                        self.clarify_inputs.len()
                    ));
                };
                let handle = self.window_handle;
                let ok = handle
                    .update(cx, |_, window, cx| {
                        ed.update(cx, |state, cx| state.set_value(text, window, cx));
                    })
                    .is_ok();
                if !ok {
                    return Err("写入追问编辑框失败（窗口不可用）".to_string());
                }
                cx.notify();
            }
            "answer_clarification" => {
                let answers: Vec<String> = cmd
                    .get("answers")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str())
                            .map(|s| s.to_string())
                            .collect()
                    })
                    .ok_or("缺少参数 answers（字符串数组）")?;
                let expect = self
                    .data()
                    .clarification
                    .as_ref()
                    .map(|q| q.len())
                    .unwrap_or(0);
                if expect == 0 {
                    return Err("当前没有待回答的追问".to_string());
                }
                if answers.len() != expect {
                    return Err(format!("answers 长度应为 {expect}，实际 {}", answers.len()));
                }
                self.data_mut().clarify_answers = answers;
                self.submit_clarification(cx);
            }
            // ---- 子智能体 ----
            "select_role" => {
                let name = arg_str(cmd, "name")?;
                self.roles_selected = Some(name.clone());
                self.load_role_detail(name, cx);
                cx.notify();
            }
            // ---- 工具 ----
            "select_tool" => {
                let name = arg_str(cmd, "name")?;
                if !self.tools.iter().any(|t| t.name == name) {
                    return Err(format!("没有该工具：{name}"));
                }
                self.tools_selected = Some(name);
                cx.notify();
            }
            // ---- 技能 ----
            "select_skill" => {
                let key = arg_str(cmd, "name")?;
                let Some(skill) = self
                    .skills
                    .iter()
                    .find(|s| s.name == key || s.id == key)
                    .cloned()
                else {
                    return Err(format!("没有该技能：{key}"));
                };
                self.skills_selected = Some(skill.id.clone());
                self.skill_content = None;
                self.skills_status = "正在加载技能内容…".to_string();
                self.load_skill_detail(skill.id, cx);
                cx.notify();
            }
            "reload_skills" => self.load_skills(cx),
            // 选中技能 / 记忆（与列表点击同一个方法）：详情到底能不能看到，
            // 只有走完整链路才验得出来
            "skill_select" => self.select_skill(arg_str(cmd, "id")?, cx),
            // 打开技能包里的一个附件（与文件树里点击同一条路径）
            "skill_open_file" => {
                self.open_skill_file(arg_str(cmd, "path")?, cx);
            }
            // 回到入口正文（清掉当前打开的附件）
            "skill_close_file" => {
                self.skill_open_file = None;
                self.skill_file_body = None;
                cx.notify();
            }
            "memory_select" => self.select_memory(arg_str(cmd, "uri")?, cx),
            // ---- 定时任务 ----
            "sched_form" => {
                self.sched_form_open = cmd
                    .get("open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!self.sched_form_open);
                cx.notify();
            }
            "sched_preset" => {
                let secs = cmd
                    .get("secs")
                    .and_then(|v| v.as_u64())
                    .ok_or("缺少参数 secs（秒）")?;
                if !crate::SCHED_PRESETS.iter().any(|(s, _)| *s == secs) {
                    return Err(format!(
                        "非法预设：{secs}（可选 1800/3600/21600/43200/86400/604800/0）"
                    ));
                }
                self.sched_preset = secs;
                cx.notify();
            }
            "sched_create" => {
                let name = arg_str(cmd, "name")?;
                let prompt = arg_str(cmd, "prompt")?;
                let secs = cmd
                    .get("interval_secs")
                    .and_then(|v| v.as_u64())
                    .ok_or("缺少参数 interval_secs（秒，最小 60）")?;
                if secs < 60 {
                    return Err("间隔至少 60 秒".to_string());
                }
                let workspace = arg_opt(cmd, "workspace").unwrap_or_default();
                self.create_sched_task_direct(name, secs, workspace, prompt, cx);
            }
            // 编辑已有任务：与「卡片上的编辑按钮」同一条路径（把现值回填进表单）
            "sched_edit" => {
                let id = arg_str(cmd, "id")?;
                let Some(row) = self.sched_tasks.iter().find(|t| t.id == id).cloned() else {
                    return Err(format!("没有该定时任务：{id}"));
                };
                // 数据半（编辑态 / 模式 / 星期 / 错过策略）就地设置；
                // 文本半要 `&mut Window`，只能借窗口句柄现取（与 `set_input_text` 同手法）
                let fill = self.apply_sched_edit(&row);
                let name_input = self.sched_name.clone();
                let workspace_input = self.sched_workspace.clone();
                let prompt_input = self.sched_prompt.clone();
                let at_input = self.sched_at.clone();
                let secs_input = self.sched_custom_secs.clone();
                let grace_input = self.sched_grace.clone();
                let handle = self.window_handle;
                handle
                    .update(cx, move |view, window, cx| {
                        // `&mut *window` 是**重借用**：闭包被多次调用，不能把 window 移进去
                        name_input.update(cx, |s, cx| {
                            s.set_value(fill.name.as_str(), &mut *window, cx)
                        });
                        workspace_input.update(cx, |s, cx| {
                            s.set_value(fill.workspace.as_str(), &mut *window, cx)
                        });
                        prompt_input.update(cx, |s, cx| {
                            s.set_value(fill.prompt.as_str(), &mut *window, cx)
                        });
                        at_input
                            .update(cx, |s, cx| s.set_value(fill.at.as_str(), &mut *window, cx));
                        secs_input.update(cx, |s, cx| {
                            s.set_value(fill.custom_secs.as_str(), &mut *window, cx)
                        });
                        grace_input.update(cx, |s, cx| {
                            s.set_value(fill.grace_hours.as_str(), &mut *window, cx)
                        });
                        // `AnyWindowHandle::update` 给的是 `&mut AnyView`（拿不到 `ClientApp`），
                        // 状态刷新由闭包外的 `cx.notify()` 负责
                        let _ = view;
                    })
                    .map_err(|e| format!("窗口已关闭：{e}"))?;
                cx.notify();
            }
            // 改已有任务（部分字段：只改传了的项；间隔走间隔制）
            "sched_update" => {
                let id = arg_str(cmd, "id")?;
                let name = arg_opt(cmd, "name");
                let secs = cmd.get("interval_secs").and_then(|v| v.as_u64());
                if let Some(secs) = secs {
                    if secs < 60 {
                        return Err("间隔至少 60 秒".to_string());
                    }
                }
                let workspace = arg_opt(cmd, "workspace");
                let prompt = arg_opt(cmd, "prompt");
                if name.is_none() && secs.is_none() && workspace.is_none() && prompt.is_none() {
                    return Err(
                        "至少要给一个要改的字段（name / interval_secs / workspace / prompt）"
                            .to_string(),
                    );
                }
                self.update_sched_task_direct(id, name, secs, workspace, prompt, cx);
            }
            // 启用 / 停用（保留定义，不触发）
            "sched_enabled" => {
                let id = arg_str(cmd, "id")?;
                let enabled = cmd
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .ok_or("缺少参数 enabled（true / false）")?;
                self.set_sched_enabled(id, enabled, cx);
            }
            "sched_delete" => self.delete_sched_task(arg_str(cmd, "id")?, cx),
            // ---- 外观 ----
            "set_theme" => {
                let key = arg_str(cmd, "theme")?;
                let kind = crate::ThemeKind::from_key(&key).ok_or_else(|| {
                    format!("未知主题：{key}（可选 graphite / parchment / midnight）")
                })?;
                // 与设置页点击共用同一份（要同步组件库 ThemeMode + 持久化）；
                // 自动化上下文没有 `&mut Window`，传 None 只改全局主题
                self.apply_theme_with(kind, None, cx);
            }
            // 设置页二级栏目：与界面点击**同一条**路径（切栏目 + 需要配置段时懒加载）
            "settings_tab" => {
                let key = arg_str(cmd, "tab")?;
                let tab = SettingsTab::from_key(&key).ok_or_else(|| {
                    format!(
                        "未知设置栏目：{key}（可选 {}）",
                        SettingsTab::ALL
                            .iter()
                            .map(|t| t.key())
                            .collect::<Vec<_>>()
                            .join(" / ")
                    )
                })?;
                // 与界面点击**同一条**路径（切栏目 + 懒加载 + 回填）；自动化路径
                // 不得分叉，否则新增栏目时总有一边漏掉。
                self.enter_settings_tab(tab, cx);
            }
            // ---- 设置页字段引擎（写操作与界面共用同一条保存管线）----
            // ---- 设置页「模型服务」（偏好切换 / 增删）----
            "pref_set" => {
                let provider = arg_str(cmd, "provider")?;
                let model = arg_str(cmd, "model")?;
                let kind = arg_str(cmd, "kind")?;
                self.set_model_preference(provider, model, &kind, cx);
            }
            "reload_models" => self.load_models(cx),
            // 首次启动引导：重跑检测（= 重拉模型列表 + 重算判据）/ 逃生舱放行
            "check_setup" => {
                self.load_models(cx);
                self.recompute_setup();
                cx.notify();
            }
            "setup_enter" => {
                self.setup_dismissed = true;
                self.recompute_setup();
                cx.notify();
            }
            // ---- 模型编辑器（新增 / 编辑共用同一个模态）----
            "model_editor_open" => {
                // family = llm / emb（新增必填）；provider + model 同时给出 = 编辑既有模型
                let fam = match cmd.get("family").and_then(|v| v.as_str()).unwrap_or("llm") {
                    "emb" => crate::types::ModelFamily::Emb,
                    _ => crate::types::ModelFamily::Llm,
                };
                let target = match (
                    cmd.get("provider").and_then(|v| v.as_str()),
                    cmd.get("model").and_then(|v| v.as_str()),
                ) {
                    (Some(p), Some(m)) => Some((p.to_string(), m.to_string())),
                    _ => None,
                };
                self.open_model_editor(fam, target, None, cx);
            }
            "model_editor_set" => {
                let field = arg_str(cmd, "field")?;
                let value = arg_str(cmd, "value")?;
                match field.as_str() {
                    "provider" => self.set_model_editor_provider(value, cx),
                    "name" => {
                        let entity = self.edit_model_name.clone();
                        self.set_input_text(entity, value, cx)?;
                        self.refresh_editor_conflict(cx);
                    }
                    "context" => {
                        let entity = self.edit_model_ctx.clone();
                        self.set_input_text(entity, value, cx)?;
                    }
                    "output" => {
                        let entity = self.edit_model_out.clone();
                        self.set_input_text(entity, value, cx)?;
                    }
                    "input" => {
                        let entity = self.edit_model_input.clone();
                        self.set_input_text(entity, value, cx)?;
                    }
                    "efforts" => {
                        let entity = self.edit_model_efforts.clone();
                        self.set_input_text(entity, value, cx)?;
                    }
                    "param" => {
                        let param = if value.eq_ignore_ascii_case("auto") {
                            None
                        } else if value == "reasoning_effort" || value == "thinking_budget" {
                            Some(value)
                        } else {
                            return Err(format!(
                                "param 只能是 auto / reasoning_effort / thinking_budget：{value}"
                            ));
                        };
                        self.set_model_editor_param(param, cx);
                    }
                    "cap" => self.toggle_model_cap(&value, cx),
                    other => {
                        return Err(format!(
                            "field 只能是 provider / name / context / output / input / efforts / param / cap：{other}"
                        ))
                    }
                }
            }
            // 快填：与界面上的「快填 / 内置建议」按钮同一条代码路径
            "model_editor_fill" => {
                let value = arg_str(cmd, "value")?;
                self.fill_model_efforts(value, None, cx);
            }
            "model_editor_reset" => self.reset_model_editor(None, cx),
            "model_editor_save" => {
                self.save_model_editor(cx)?;
            }
            "model_editor_close" => self.close_model_editor(cx),
            // ---- 默认模型（按能力各一个；vision 可「跟随默认对话」）----
            "defaults_open" => {
                let kind = match arg_str(cmd, "kind")?.as_str() {
                    "chat" => crate::pages::settings::model_defaults::PrefKind::Chat,
                    "vision" => crate::pages::settings::model_defaults::PrefKind::Vision,
                    "embedding" => crate::pages::settings::model_defaults::PrefKind::Embedding,
                    other => return Err(format!("kind 只能是 chat / vision / embedding：{other}")),
                };
                self.toggle_prefs_menu(kind, cx);
            }
            "preference_set" => {
                let kind = match arg_str(cmd, "kind")?.as_str() {
                    "chat" => crate::pages::settings::model_defaults::PrefKind::Chat,
                    "vision" => crate::pages::settings::model_defaults::PrefKind::Vision,
                    "embedding" => crate::pages::settings::model_defaults::PrefKind::Embedding,
                    other => return Err(format!("kind 只能是 chat / vision / embedding：{other}")),
                };
                let provider = arg_str(cmd, "provider")?;
                let model = arg_str(cmd, "model")?;
                self.choose_pref(provider, model, kind, cx);
            }
            "model_remove" => {
                let provider = arg_str(cmd, "provider")?;
                let model = arg_str(cmd, "model")?;
                self.remove_model(provider, model, cx);
            }
            "prov_form" => {
                self.prov_form_open = cmd
                    .get("open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!self.prov_form_open);
                cx.notify();
            }
            "prov_form_set" => {
                let field = arg_str(cmd, "field")?;
                let value = arg_str(cmd, "value")?;
                match field.as_str() {
                    "name" | "endpoint" | "key" | "model" => {
                        let entity = match field.as_str() {
                            "name" => self.prov_form_name.clone(),
                            "endpoint" => self.prov_form_endpoint.clone(),
                            "key" => self.prov_form_key.clone(),
                            _ => self.prov_form_model.clone(),
                        };
                        self.set_input_text(entity, value, cx)?;
                    }
                    "cap" => {
                        let key = crate::pages::settings::models::CAPS
                            .iter()
                            .find(|(k, _)| *k == value.as_str())
                            .map(|(k, _)| *k)
                            .ok_or_else(|| format!("未知能力：{value}"))?;
                        if let Some(pos) = self.prov_form_caps.iter().position(|c| *c == key) {
                            self.prov_form_caps.remove(pos);
                        } else {
                            self.prov_form_caps.push(key);
                        }
                        cx.notify();
                    }
                    other => {
                        return Err(format!(
                            "field 只能是 name / endpoint / key / model / cap：{other}"
                        ))
                    }
                }
            }
            "prov_add" => self.add_provider(cx),
            "prov_remove" => {
                let name = arg_str(cmd, "name")?;
                self.remove_provider(name, cx);
            }
            "settings_save" => self.save_settings_fields(cx),
            // 进入 / 退出某张卡片的编辑态。与界面点「编辑」「取消」同一条路径——
            // 只读态不渲染编辑器，脚本不先进编辑就没法写字段（这是新交互的硬前置）。
            "settings_edit" => {
                // 两种给法：`path` 给字段路径（反查所属卡片，脚本用这个）或
                // `section` 直接给卡片标题。前者更稳——标题是给人看的文案，会改名。
                let section = if let Some(path) = cmd.get("path").and_then(|v| v.as_str()) {
                    FIELDS
                        .iter()
                        .find(|d| d.path == path)
                        .map(|d| d.section)
                        .ok_or_else(|| format!("未知字段：{path}"))?
                } else {
                    let want = arg_str(cmd, "section")?;
                    FIELDS
                        .iter()
                        .map(|d| d.section)
                        .find(|s| *s == want)
                        .ok_or_else(|| {
                            let all = FIELDS
                                .iter()
                                .map(|d| d.section)
                                .collect::<std::collections::BTreeSet<_>>()
                                .into_iter()
                                .collect::<Vec<_>>()
                                .join(" / ");
                            format!("未知 section：{want}（可选 {all}）")
                        })?
                };
                // 自动化在窗口更新之外执行，拿不到 `&mut Window` → 走 `window_handle`
                self.start_settings_edit(section, None, cx);
            }
            "settings_edit_cancel" => self.cancel_settings_edit(cx),
            // 向量索引改动的确认框（「仍然保存」）：与界面点按钮同一条路径
            "settings_save_confirm" => self.confirm_vector_index_change(cx),
            "settings_discard" => {
                // 与界面「放弃」按钮同一条路径
                self.discard_settings_changes(cx);
            }
            "settings_set" => {
                let path = arg_str(cmd, "path")?;
                let value = cmd
                    .get("value")
                    .cloned()
                    .ok_or("缺少参数 value（布尔 / 枚举字符串）")?;
                self.set_settings_direct_value(&path, value, cx)?;
            }
            "settings_text" => {
                let path = arg_str(cmd, "path")?;
                let text = arg_str(cmd, "value")?;
                self.set_settings_text(&path, text, cx)?;
            }
            // ---- 设置页「用量统计」----
            "usage_range" => {
                let d = cmd
                    .get("days")
                    .and_then(|v| v.as_i64())
                    .ok_or("缺少参数 days（0 = 全部）")?;
                if !matches!(d, 0 | 1 | 3 | 7 | 30) {
                    return Err(format!("days 只能是 0 / 1 / 3 / 7 / 30：{d}"));
                }
                self.usage_days = d;
                self.load_settings_usage(cx);
            }
            "usage_group" => {
                let g = arg_str(cmd, "group_by")?;
                self.usage_group_by = match g.as_str() {
                    "model" => "model",
                    "provider" => "provider",
                    other => return Err(format!("group_by 只能是 model / provider：{other}")),
                };
                self.load_settings_usage(cx);
            }
            // ---- 设置页「人设」----
            "soul_load" => {
                self.soul_loaded = false;
                self.load_soul(cx);
            }
            "soul_set" => {
                let content = arg_str(cmd, "content")?;
                // 走与「加载人设」同一条写编辑器路径（经窗口句柄，不依赖渲染）
                self.set_soul_content(content, cx);
            }
            "soul_fill_default" => {
                if self.soul_default.is_empty() {
                    return Err("默认人设尚未加载（先 soul_load）".to_string());
                }
                self.fill_soul_default(cx);
            }
            "soul_save" => self.save_soul(cx),
            // ---- 设置页「MCP」----
            "mcp_load" => self.load_mcp_servers(cx),
            "mcp_form" => {
                self.mcp_form_open = cmd
                    .get("open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!self.mcp_form_open);
                cx.notify();
            }
            "mcp_form_set" => {
                let field = arg_str(cmd, "field")?;
                let text = arg_str(cmd, "value")?;
                let entity = match field.as_str() {
                    "name" => self.mcp_name.clone(),
                    "command" => self.mcp_command.clone(),
                    "args" => self.mcp_args.clone(),
                    "desc" => self.mcp_desc.clone(),
                    other => {
                        return Err(format!(
                            "field 只能是 name / command / args / desc：{other}"
                        ))
                    }
                };
                let handle = self.window_handle;
                handle
                    .update(cx, move |_, window, cx| {
                        entity.update(cx, |state, cx| state.set_value(text, window, cx));
                    })
                    .map_err(|e| format!("窗口已关闭：{e}"))?;
                cx.notify();
            }
            "mcp_add" => self.add_mcp_server(cx),
            "mcp_toggle" => {
                let name = arg_str(cmd, "name")?;
                let enabled = cmd
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .ok_or("缺少参数 enabled（布尔）")?;
                self.toggle_mcp_server(name, enabled, cx);
            }
            "mcp_test" => {
                let name = arg_str(cmd, "name")?;
                self.test_mcp_server(name, cx);
            }
            "mcp_remove" => {
                let name = arg_str(cmd, "name")?;
                self.remove_mcp_server(name, cx);
            }
            // ---- 设置页「数据存储」/「连接」----
            // 搬迁三步与界面点击**同一路径**（ADR-052 D8）：字段上的「搬迁…」→
            // 目录选择器选目录 → 确认框「开始搬迁」。不再有「手输目标路径」的直通动作。
            "storage_migrate_open" => self.open_workspace_picker(PickerTarget::DataDir, cx),
            "storage_migrate_pick" => {
                self.confirm_workspace_picker(PickerTarget::DataDir, None, cx)
            }
            "storage_migrate_apply" => {
                let Some(Dialog::DataDirMigrate { target }) = self.dialog.clone() else {
                    return Err("没有待确认的搬迁（先 open → pick 选目录）".to_string());
                };
                self.migrate_data_dir(target, cx);
            }
            "health_refresh" => self.load_health(cx),
            "reload_scheduled" => self.load_sched_tasks(cx),
            // ---- 记忆 ----
            "select_memory" => {
                let key = arg_str(cmd, "name")?;
                let Some(m) = self
                    .memories
                    .iter()
                    .find(|m| m.name == key || m.uri == key)
                    .cloned()
                else {
                    return Err(format!("没有该记忆：{key}"));
                };
                self.memory_selected = Some(m.uri);
                self.memory_detail_open = false;
                cx.notify();
            }
            "memory_detail" => {
                self.memory_detail_open = cmd
                    .get("open")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!self.memory_detail_open);
                cx.notify();
            }
            "reload_memory" => self.load_memories(cx),
            // ---- 洞察 ----
            "insights_days" => {
                let d = cmd
                    .get("days")
                    .and_then(|v| v.as_i64())
                    .ok_or("缺少参数 days")?;
                if !matches!(d, 1 | 3 | 7 | 30) {
                    return Err(format!("days 只能是 1 / 3 / 7 / 30：{d}"));
                }
                self.usage_days = d;
                self.load_insights(cx);
            }
            "reload_insights" => self.load_insights(cx),
            // ---- 审批页 ----
            "reload_approvals_page" => self.load_approval_page(cx),
            // ---- 知识页 ----
            "kb_tab" => {
                let t = cmd
                    .get("tab")
                    .and_then(|v| v.as_u64())
                    .ok_or("缺少参数 tab（0 浏览 / 1 导入 / 2 搜索）")?;
                if t > 2 {
                    return Err(format!("tab 只能是 0 / 1 / 2：{t}"));
                }
                self.kb_tab = t as u8;
                if t == 0 && self.kb_entries.is_empty() {
                    self.load_kb_entries(String::new(), cx);
                }
                if t == 1 && self.kb_browse_entries.is_empty() {
                    self.load_kb_browse(String::new(), cx);
                }
                cx.notify();
            }
            // ---- 知识页·内嵌文件浏览器（非 OS 对话框 → 可自动化）----
            "kb_browse" => {
                let path = arg_opt(cmd, "path").unwrap_or_default();
                self.load_kb_browse(path, cx);
                cx.notify();
            }
            "kb_open_picker" => {
                // 打开文件选择弹窗（GPUI 自绘、非 OS 对话框）：默认定位到会话工作目录
                self.open_kb_picker(cx);
            }
            // 清空输入框（测试收尾；真实路径里发送成功后也会清）
            "composer_clear" => {
                self.clear_composer(cx)?;
                // 附件也算「草稿的一部分」：只清正文会留下上一轮的图片，验收脚本
                // 收尾清理后若还挂着附件，下一条断言就会被旧状态干扰。
                // （文件引用不用单独清：它就在正文里，`clear_composer` 已经清掉。）
                self.composer_images.clear();
                cx.notify();
            }
            // 把一条外部事件直接喂给事件处理器 —— 只验证「事件 → 界面归约」这一段。
            // 事件本身的**生产侧**由 `server/src/event_push.rs` 的测试保证
            // （`push_boundary_event` 把 `System || compression_marker` 的落库消息
            // 映射成 chat_stream/message 帧），这里不伪造业务数据、只回放同一形状。
            // 需要它是因为：真实压缩要 LLM 生成摘要 + 消息数阈值，隐藏窗口验收里
            // 造不出稳定前置条件，而「压缩点被丢弃」恰恰是用户实测的 bug。
            "_inject_event" => {
                let ev = cmd.get("event").cloned().unwrap_or(serde_json::Value::Null);
                self.handle_event(&ev, cx);
            }
            // 写输入框正文（断言「多行自动增高」等依赖文本内容的渲染行为用；
            // 与真实键入同一个 `TextareaState::set_value`，不另造路径）
            "composer_set" => {
                let text = arg_str(cmd, "text")?;
                let input = self.input.clone();
                input.update(cx, |state, cx| state.set_value(text, cx));
                cx.notify();
            }
            // 模拟一次 IME 组合 → 上屏（验收用）：真实输入法只能在真机上敲，
            // 但「组合串必须被替换、不能一路追加」这条逻辑可以在这里断言。
            "ime_probe" => {
                let input = self.input.clone();
                input.update(cx, |state, cx| state.ime_probe(cx));
                cx.notify();
            }
            // 系统通知：走全局通道发一条，验证「注册 → 全局包装 → WinRT」整条链路
            // （通知是否真的弹出来只能人眼/截图确认，这里保证调用链没断）
            "test_notification" => {
                crate::notify::send_test_notification();
            }
            // 托盘：显隐主窗口走的是托盘菜单**同一对**自由函数（不新造路径）
            "tray_hide" => {
                crate::tray::hide_main_window();
                cx.notify();
            }
            "tray_show" => {
                crate::tray::show_main_window();
                cx.notify();
            }
            // 等价于点标题栏的关闭按钮（WM_CLOSE）：验证「关闭 → 藏托盘、进程不退」
            "window_close" => {
                crate::tray::post_close();
            }
            // 真正退出进程（与托盘菜单「退出天演」同一条路径）。
            //
            // 为什么必须有：`window_close` 只是发 `WM_CLOSE`，而本应用把「关闭按钮」
            // 拦成**藏到托盘**（`tray::post_close` 里拦截，进程继续活着、占着 exe）。
            // 验收脚本以前用 `window_close` 收尾，结果每跑一次就留一个僵尸进程在
            // 托盘里——既让 exe 无法被覆盖（`cargo build --release` 报「拒绝访问」），
            // 也会攒出一堆隐形实例。
            "quit" => {
                crate::tray::begin_quit();
                let handle = self.window_handle;
                let _ = handle.update(cx, |_, window, _cx| window.remove_window());
            }
            // 全局快捷键的**动作**（不是按键本身）：热键线程收到 WM_HOTKEY 后
            // 调的就是这个函数。真正的按键路径由 `simulate_hotkey.ps1` 端到端验证。
            "hotkey_toggle" => {
                crate::hotkey::toggle_main_window();
                cx.notify();
            }
            // 内建截图：写 PNG 到指定路径（需 `--features screenshot` 构建；
            // 生产构建里这个动作返回明确错误，而不是静默什么都不做）
            "screenshot" => {
                let path = arg_str(cmd, "path")?;
                // 先把窗口提到前台：`render_to_image` 取的是**最近一次绘制的帧**，
                // 而窗口被完全遮挡时 GPUI 会跳过重绘 —— 表现为「切了栏目但截图没变」
                // （实测：连续截 3 个栏目拿到同一张图，sha256 完全相同）。提前台后
                // 才会产生新帧。隐藏窗口（START_HIDDEN=1）拿不到可用帧（1×1），
                // 所以截图核对必须用可见窗口跑。
                crate::tray::show_main_window();
                #[cfg(feature = "screenshot")]
                self.screenshot_to(path, cx)?;
                #[cfg(not(feature = "screenshot"))]
                {
                    let _ = path;
                    return Err(
                        "本二进制未启用截图（需 `cargo build --features screenshot`）".to_string(),
                    );
                }
            }
            "kb_close_picker" => {
                self.dialog = None;
                cx.notify();
            }
            "kb_toggle_hidden" => {
                self.kb_show_hidden = cmd
                    .get("show")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!self.kb_show_hidden);
                cx.notify();
            }
            "kb_pick" => {
                let path = arg_str(cmd, "path")?;
                if let Some(pos) = self.kb_picked.iter().position(|p| p == &path) {
                    self.kb_picked.remove(pos);
                } else {
                    self.kb_picked.push(path);
                }
                cx.notify();
            }
            "kb_pick_clear" => {
                self.kb_picked.clear();
                cx.notify();
            }
            "kb_import_picked" => self.import_kb_picked(cx),
            "kb_enter" => {
                let path = arg_opt(cmd, "path").unwrap_or_default();
                self.load_kb_entries(path, cx);
                cx.notify();
            }
            "kb_open" => {
                let uri = arg_str(cmd, "uri")?;
                let level = arg_opt(cmd, "level").unwrap_or_else(|| "detail".to_string());
                self.kb_selected = Some(uri.clone());
                self.read_kb_entry(uri, level, cx);
                cx.notify();
            }
            "kb_delete" => self.delete_kb_entry(arg_str(cmd, "uri")?, cx),
            "kb_search" => self.search_kb(arg_str(cmd, "q")?, cx),
            "kb_ingest" => {
                // 自动化路径：直接给路径与分类，不经过输入框（InputState 没有 set_value）
                let path = arg_str(cmd, "path")?;
                let category = arg_opt(cmd, "category").unwrap_or_default();
                self.kb_ingest_direct(path, category, cx);
            }
            "reset_role" => self.confirm_reset_role(arg_str(cmd, "name")?, cx),
            "delete_role" => self.confirm_delete_role(arg_str(cmd, "name")?, cx),
            other => return Err(format!("未知动作：{other}")),
        }
        Ok(())
    }
}

/// 当前输入框的选区（字节区间；无选区为 None）——/state 断言用。
fn input_selection_json(input: &Entity<crate::ComposerState>, cx: &App) -> Option<(usize, usize)> {
    let sel = input.read(cx).buffer.selection();
    (sel.start != sel.end).then_some((sel.start, sel.end))
}
