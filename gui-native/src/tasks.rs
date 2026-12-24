//! 会话侧边任务视图：后台任务面板、追问卡片、审批横幅、待办/目标窄条、子代理活动流。
//!
//! 这五块都是「主对话之外的异步状态」，共同点是要在空态时返回 0 高元素（不占位）——
//! 所以放一起，改占位逻辑时一处能看到全部。

use crate::*;
// 滚动扩展方法（.overflow_y_scrollbar()）来自这个 trait，必须 in scope
use gpui_kit::component::scroll::ScrollableElement as _;
// 显式导入：gpui 也导出 `View`（trait）与 `AppRef`，glob 会与我们的同名枚举/别名歧义
use crate::format::*;
use crate::theme::colors;
use crate::types::*;
use gpui_kit::assets::IconName;

/// 任务是否仍「活跃」（`pending` / `running`）。
///
/// 面板分组（活跃在上、已结束沉底）、折叠条计数、左栏会话角标都用这一处判据——
/// 三处各写一遍 match 迟早漂移成「角标有数但面板里没卡片」。
pub(crate) fn task_active(status: &str) -> bool {
    matches!(status, "pending" | "running")
}

/// 追问回答提交（`POST /api/v1/chat/answer`）的响应语义。
///
/// 服务端在「该会话没有等待中的追问」时**也回 200**（幂等空操作的约定），用
/// `no_pending: true` 表达「回答没有交给任何工具」。客户端早先只看 HTTP 是否成功，
/// 于是把「送了也没人要」当成功、顺手把卡片撤掉 —— 用户看到的是「提示提交成功，
/// 模型却毫无反应」，而那一轮其实仍在服务端挂着等回答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClarifySubmit {
    /// 服务端找到了等待通道：回答已交给工具，模型会继续。
    Submitted,
    /// 这个会话此刻没有在等回答（已在别处回答 / 已取消 / 卡片不属于这个会话）。
    NoPending,
}

/// 解读提交响应（纯函数：可单测，不依赖网络与视图）。
pub(crate) fn clarify_submit_outcome(resp: &serde_json::Value) -> ClarifySubmit {
    if resp
        .get("no_pending")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        ClarifySubmit::NoPending
    } else {
        ClarifySubmit::Submitted
    }
}

/// 从审批 `action` 的 JSON 里取出「命令 / 路径」原文（展示用 + 「编辑后批准」回填）。
///
/// `Action` 是枚举，变体多（ExecuteCommand / WriteFile / DeleteFile / …）且会演进——
/// 不逐个 match，而是**按字段名递归找** `command` / `path` / `pattern`；找不到返回
/// `None`（调用方退回整段 JSON）。后端新增变体时这里不必跟着改。
pub(crate) fn extract_action_command(v: &serde_json::Value) -> Option<String> {
    const KEYS: [&str; 3] = ["command", "path", "pattern"];
    match v {
        serde_json::Value::Object(map) => {
            for k in KEYS {
                if let Some(s) = map.get(k).and_then(|x| x.as_str()) {
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
            map.values().find_map(extract_action_command)
        }
        serde_json::Value::Array(items) => items.iter().find_map(extract_action_command),
        _ => None,
    }
}

impl ClientApp {
    /// 拉取本会话的后台任务（`GET /api/v1/tasks`，按 `parent_session_id` 归属过滤）。
    ///
    /// Tauri 版靠「3s 轮询 + `task_status` 事件唤醒」双保险；这里先做轮询
    /// （事件唤醒在 `handle_event` 里补，见 `task_status` 分支）。
    /// 失败**静默保留旧值**——面板是观测面，不能因为一次网络抖动把已有列表清空。
    pub(crate) fn load_tasks(&self, cx: &mut Context<Self>) {
        let port = self.port;
        let session = self.current_session.clone();
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/tasks");
            if let Ok(body) = fetch_json(url).await {
                let arr = body.as_array().cloned().unwrap_or_default();
                // 全量任务一次拉回来：面板只显示当前会话的，左栏会话角标要按
                // `parent_session_id` 聚合**所有**会话（同一份轮询供两处用，
                // 与 Tauri 版把 `backgroundTasks` 放进 store 同口径）。
                let all: Vec<TaskRow> = arr
                    .iter()
                    .map(|t| TaskRow {
                        id: t
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        kind: t
                            .get("kind")
                            .and_then(|v| v.as_str())
                            .unwrap_or("-")
                            .to_string(),
                        status: t
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("-")
                            .to_string(),
                        description: t
                            .get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        parent_session_id: t
                            .get("parent_session_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        output_tail: t
                            .get("output_tail")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        error: t
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                    })
                    .collect();
                let rows: Vec<TaskRow> = all
                    .iter()
                    .filter(|t| {
                        session
                            .as_deref()
                            .map(|s| s == t.parent_session_id)
                            .unwrap_or(false)
                    })
                    .cloned()
                    .collect();
                let _ = this.update(cx, |this, cx| {
                    // 请求期间切了会话 → 丢弃：`rows` 是按**那个会话**过滤出来的任务，
                    // 落到当前视图就是把别人的任务挂到这边
                    if this.current_session != session {
                        return;
                    }
                    // 值没变不写、也不必重渲染（本函数由 3s 轮询无条件调用；
                    // 静置时每 3s 一次整窗重渲染就是这么来的）
                    if this.data().tasks != rows {
                        this.data_mut().tasks = rows;
                    }
                    this.all_tasks = all;
                    // 子代理活动流缓存按 task_id 存：任务从列表消失（3 天 TTL / 会话
                    // 删除）后就该丢掉，否则缓存只增不减（长跑客户端缓涨）
                    let alive: std::collections::HashSet<String> =
                        this.all_tasks.iter().map(|t| t.id.clone()).collect();
                    this.data_mut()
                        .task_messages
                        .retain(|k, _| alive.contains(k));
                    // 左栏行自己会判「值有没有变」（见 `rebuild_session_rows`）
                    this.rebuild_session_rows(cx);
                });
            }
        })
        .detach();
    }

    /// 会话后台任务停靠条（右侧 dock）。
    ///
    /// 对齐 Tauri 版 `AgentTasksPanel`：无任务时可折叠成竖条；活跃任务在上
    /// （顺序由后端返回决定）、终态保留展示。**取消按钮暂未接**（`POST /tasks/{id}/cancel`）。
    pub(crate) fn render_tasks_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        if self.data().tasks_collapsed {
            // 折叠态：只留一条 36px 竖条。**必须带图标 + 运行中计数**——早先只写
            // 「任务」两个字，用户根本认不出那是任务面板（实测反馈「看不到后台任务」）。
            let running = self
                .data()
                .tasks
                .iter()
                .filter(|t| task_active(&t.status))
                .count();
            let mut bar = div()
                .id("tasks-expand")
                .w(px(36.))
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .py_2()
                .border_l_1()
                .border_color(rgb(colors::BORDER()))
                .bg(rgb(colors::BG_SECONDARY()))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _window, cx| {
                    this.data_mut().tasks_collapsed = false;
                    cx.notify();
                }))
                .child(
                    svg()
                        .path(IconName::Layers.path())
                        .size(px(14.))
                        .text_color(rgb(colors::TEXT_SECONDARY())),
                );
            if running > 0 {
                bar = bar.child(
                    div()
                        .px_1()
                        .rounded_full()
                        .bg(rgb(colors::ACCENT()))
                        .text_size(px(9.))
                        .text_color(rgb(colors::BG_PRIMARY()))
                        .child(running.to_string()),
                );
            }
            return bar.child(
                div()
                    .text_xs()
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child("任务"),
            );
        }
        // 活跃 / 已结束分组（与 Web 版同口径：活跃在上、已结束沉底，头部给两组计数）
        let active_ids: Vec<&TaskRow> = self
            .data()
            .tasks
            .iter()
            .filter(|t| task_active(&t.status))
            .collect();
        let done_count = self.data().tasks.len() - active_ids.len();
        // 头部：标题 + 两组计数（与 Web 版 `AgentTasksPanel` 同信息，但空组不占位——
        // 只有一项任务时也不出现「已结束 0」这种噪声）
        let mut title = div()
            .flex_1()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(rgb(colors::TEXT_SECONDARY()))
            .child("后台任务");
        if !active_ids.is_empty() {
            title = title.child(
                div()
                    .text_color(rgb(colors::ACCENT()))
                    .child(format!("运行中 {}", active_ids.len())),
            );
        }
        if done_count > 0 {
            title = title.child(
                div()
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(format!("已结束 {done_count}")),
            );
        }
        let mut panel = div()
            .w(px(300.))
            .h_full()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_SECONDARY()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .child(title)
                    .child(
                        div()
                            .id("tasks-collapse")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child("⟩")
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.data_mut().tasks_collapsed = true;
                                cx.notify();
                            })),
                    ),
            );
        if self.data().tasks.is_empty() {
            // 两种「空」要说清：没选会话（面板不知道该显示谁的任务）vs 会话没任务。
            // 前者提示去点会话，否则用户会以为面板坏了（实测反馈）。
            let hint = if self.current_session.is_none() {
                "选一个会话后显示它的后台任务"
            } else {
                "本会话暂无后台任务"
            };
            panel = panel.child(
                div()
                    .px_3()
                    .py_2()
                    .text_xs()
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(hint),
            );
        }
        // 任务卡片（对齐 Tauri 版 `AgentTasksPanel`）：头 = 箭头 + 状态 + 类型徽章 +
        // 描述 + 状态文案 + 取消；展开体 = 终端输出尾部 / 子代理消息流。
        let mut active_cards: Vec<AnyElement> = Vec::new();
        let mut done_cards: Vec<AnyElement> = Vec::new();
        for (ix, t) in self.data().tasks.iter().enumerate() {
            let open = self.data().expanded_task.as_deref() == Some(t.id.as_str());
            let terminal = matches!(
                t.status.as_str(),
                "completed" | "success" | "failed" | "cancelled" | "canceled"
            );
            let (glyph, color) = match t.status.as_str() {
                "running" | "pending" => ("●", colors::ACCENT()),
                "completed" | "success" => ("✓", colors::SUCCESS()),
                "failed" | "cancelled" | "canceled" => ("✗", colors::ERROR()),
                _ => ("○", colors::TEXT_TERTIARY()),
            };
            // 失败要带原因（截断），与 Tauri 版 `statusLabel` 同口径
            let status_label: String = match t.status.as_str() {
                "pending" => "等待中".to_string(),
                "running" => "运行中".to_string(),
                "completed" | "success" => "已完成".to_string(),
                "cancelled" | "canceled" => "已取消".to_string(),
                "failed" if !t.error.is_empty() => {
                    format!("失败（{}）", ellipsis(&t.error, 20))
                }
                "failed" => "失败".to_string(),
                other => other.to_string(),
            };
            let is_command = t.kind == "command";
            let kind_label = if is_command { "终端" } else { "委托" };
            let kind_color = if is_command {
                colors::TEXT_TERTIARY()
            } else {
                colors::ACCENT()
            };
            let chevron = if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            };
            let mut head = div()
                .id(("task-head", ix))
                .px_2()
                .py_1()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .child(
                    svg()
                        .path(chevron.path())
                        .size(px(12.))
                        .text_color(rgb(colors::TEXT_TERTIARY())),
                )
                .child(div().text_xs().text_color(rgb(color)).child(glyph))
                .child(
                    div()
                        .px_1()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(kind_color))
                        .text_size(px(10.))
                        .text_color(rgb(kind_color))
                        .child(kind_label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .overflow_hidden()
                        .text_xs()
                        .text_color(rgb(colors::TEXT_PRIMARY()))
                        .child(ellipsis(&t.description, 26)),
                )
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(if t.status == "failed" {
                            colors::ERROR()
                        } else {
                            colors::TEXT_TERTIARY()
                        }))
                        .child(status_label),
                );
            // 非终态才给「取消」；点它不能顺带把卡片展开（stop_propagation）
            if !terminal {
                let cancel_id = t.id.clone();
                head = head.child(
                    div()
                        .id(("task-cancel", ix))
                        .px_1()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(colors::BORDER()))
                        .text_size(px(10.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .cursor_pointer()
                        .child("取消")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.cancel_task(cancel_id.clone(), cx);
                        })),
                );
            }
            let open_id = t.id.clone();
            let head = head.on_click(cx.listener(move |this, _, _, cx| {
                let id = open_id.clone();
                if this.data().expanded_task.as_deref() == Some(id.as_str()) {
                    this.data_mut().expanded_task = None;
                } else {
                    this.data_mut().expanded_task = Some(id.clone());
                    // 委托任务的子代理消息按需拉一次并缓存（task_id 即子会话 id）
                    if !this.data().task_messages.contains_key(&id) {
                        this.load_task_messages(id.clone(), cx);
                    }
                }
                cx.notify();
            }));
            let mut card = div()
                .flex()
                .flex_col()
                .rounded_lg()
                .border_1()
                .border_color(rgb(if t.status == "failed" {
                    colors::ERROR()
                } else {
                    colors::BORDER()
                }))
                .bg(rgb(colors::BG_PRIMARY()))
                .overflow_hidden()
                .child(head);
            if open {
                let mut body = div()
                    .border_t_1()
                    .border_color(rgb(colors::BORDER()))
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_1();
                // 失败任务：展开体顶部给完整原因（头部只放截断版）
                if t.status == "failed" && !t.error.is_empty() {
                    body = body.child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(colors::ERROR()))
                            .child(t.error.clone()),
                    );
                }
                if is_command {
                    let text = if t.output_tail.is_empty() {
                        "（暂无输出）".to_string()
                    } else {
                        t.output_tail.clone()
                    };
                    body = body.child(
                        div()
                            .max_h(px(200.))
                            .overflow_hidden()
                            .rounded_md()
                            .bg(rgb(0x0d1117))
                            .p_2()
                            .text_size(px(11.))
                            .text_color(rgb(0xc9d1d9))
                            .child(text),
                    );
                } else {
                    // 子代理活动流：紧凑单行投影（思考 / 输出 / 工具），
                    // 不是消息气泡 —— 与 Web 版 `DelegateActivity` 同构
                    body = body.child(self.render_delegate_activity(&t.id, !terminal, cx));
                }
                card = card.child(body);
            }
            if task_active(&t.status) {
                active_cards.push(card.into_any_element());
            } else {
                done_cards.push(card.into_any_element());
            }
        }
        panel
            .child({
                let mut list = div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .overflow_y_scrollbar();
                list = list.children(active_cards);
                // 「已结束」分隔行：只在两组都有时才画（否则一条光秃秃的分隔线）
                if !done_cards.is_empty() && !active_ids.is_empty() {
                    list = list.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .pt_1()
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(rgb(colors::TEXT_TERTIARY()))
                                    .child("已结束"),
                            )
                            .child(div().flex_1().h(px(1.)).bg(rgb(colors::BORDER()))),
                    );
                }
                list.children(done_cards)
            })
            .id("tasks-panel")
    }

    /// 取消一个后台任务（`POST /tasks/{id}/cancel`），随后刷新任务列表。
    ///
    /// 失败静默：任务可能已自行结束，下一次轮询会把真实状态带回来
    /// （与 Web 版「取消失败不弹错、等轮询」同口径）。
    pub(crate) fn cancel_task(&mut self, task_id: String, cx: &mut Context<Self>) {
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/tasks/{task_id}/cancel");
            let _ = post_json(url, serde_json::json!({})).await;
            let _ = this.update(cx, |this, cx| this.load_tasks(cx));
        })
        .detach();
    }

    /// 拉子代理任务的消息（展开委托任务时用）。
    ///
    /// 子代理是**带父会话引用的独立会话**（ADR-030：`task_id` 即 `session_id`），
    /// 所以直接读它的消息接口即可，不需要另开一条流。
    pub(crate) fn load_task_messages(&self, task_id: String, cx: &mut Context<Self>) {
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url =
                format!("http://{SERVER_HOST}:{port}/api/v1/sessions/{task_id}/messages?base=20");
            if let Ok(body) = fetch_json(url).await {
                let arr = body
                    .get("messages")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                // 与主对话流同一套结构化解析：子代理的活动流要靠 segments 区分
                // 思考 / 输出 / 工具，纯文本摊平后这些结构就没了（此前正是如此）
                let rows: Vec<MsgRow> = arr
                    .iter()
                    // 与主对话历史**同一份**字段映射（`parse_msg_row`）：子代理活动流
                    // 早先自己写了一遍，漏了 `compression`/`seq` 这类后加字段——
                    // 两处实现必然漂移，直接用单点。
                    .map(crate::app::parse_msg_row)
                    .collect();
                let _ = this.update(cx, |this, cx| {
                    this.data_mut().task_messages.insert(task_id, rows);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 提交追问回答（`POST /api/v1/chat/answer`）。
    ///
    /// 载荷形态与 vite 版 `ClarificationBubble` 完全一致（模型侧看到的形态不因客户端
    /// 不同而变）：`{ answers: [{question, answer}], extra }`。
    ///
    /// 答案取值见 `clarify_answer_of`：**编辑框里有字就用编辑框的**（等价 vite 的
    /// `selected ?? customs.trim()`），否则用点选的选项。
    ///
    /// **归属**：追问态按会话存（`SessionData::clarification`），这里读的就是当前
    /// 会话那一份，因此 `session_id` 只能是 `current_session` —— 答案必须送回答出
    /// 这张卡片的那一轮。服务端按 `session_id` 找等待通道，找不到会回
    /// `no_pending`（见 [`ClarifySubmit`]），那种提交**不算成功**。
    pub(crate) fn submit_clarification(&mut self, cx: &mut Context<Self>) {
        let Some(questions) = self.data().clarification.clone() else {
            return;
        };
        let Some(sid) = self.current_session.clone() else {
            return;
        };
        let answers: Vec<serde_json::Value> = questions
            .iter()
            .enumerate()
            .map(|(i, (q, _))| {
                serde_json::json!({
                    "question": q,
                    "answer": self.clarify_answer_of(i, cx),
                })
            })
            .collect();
        let extra = self.clarify_extra_of(cx);
        let port = self.port;
        self.set_status("正在提交回答…".to_string());
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/chat/answer");
            let body = serde_json::json!({
                "session_id": sid,
                "answers": { "answers": answers, "extra": extra },
            });
            let res = post_json(url, body).await;
            let _ = this.update(cx, |this, cx| {
                // 请求期间切走 → 一律丢弃：追问卡是会话内的视图，改当前视图就是串台
                if this.current_session.as_deref() != Some(sid.as_str()) {
                    return;
                }
                match res {
                    Ok(resp) => match clarify_submit_outcome(&resp) {
                        ClarifySubmit::Submitted => {
                            this.set_status("回答已提交".to_string());
                            // 清卡走唯一入口（按会话落槽，answers / tab 一起清）
                            this.set_clarification(&sid, None);
                            this.clarify_inputs.clear();
                            this.clarify_inputs_error = None;
                        }
                        ClarifySubmit::NoPending => {
                            // 服务端没在等这个会话的回答 ⇒ 回答**没有**交给任何工具。
                            // 保留卡片（用户的输入不该凭空消失）、明说原因，并拉一帧
                            // 权威快照对齐：那一轮若已结束/取消，快照会把卡片撤掉；
                            // 若卡片其实属于别的会话，也就此对齐到真相。
                            this.set_error(
                                "提交回答无效：该会话此刻没有在等待的回答（可能已在别处回答或已取消）"
                                    .to_string(),
                            );
                            this.subscribe_session(sid.clone(), true, cx);
                        }
                    },
                    Err(e) => this.set_error(format!("提交回答失败：{e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 某问题的最终答案：编辑框优先，其次点选的选项（语义 = vite `selected ?? customs`）。
    ///
    /// 为什么要合并两个来源：native 的编辑框没有 `on_change` 回调（组件的取值是
    /// 拉取式的），所以「用户正在自己写」这件事只能在读的时候判断——写在框里的字
    /// 非空就压过选项。
    pub(crate) fn clarify_answer_of(&self, i: usize, cx: &gpui_kit::App) -> String {
        if let Some(ed) = self.clarify_inputs.get(i) {
            let text = ed.read(cx).value().trim().to_string();
            if !text.is_empty() {
                return text;
            }
        }
        self.data()
            .clarify_answers
            .get(i)
            .cloned()
            .unwrap_or_default()
    }

    /// 「补充信息」那一屏的文本（可选；空串 = 没填）。
    pub(crate) fn clarify_extra_of(&self, cx: &gpui_kit::App) -> String {
        let n = self
            .data()
            .clarification
            .as_ref()
            .map(|q| q.len())
            .unwrap_or(0);
        self.clarify_inputs
            .get(n)
            .map(|ed| ed.read(cx).value().trim().to_string())
            .unwrap_or_default()
    }

    /// 追问卡片的编辑框占位文字：`i == need - 1` 那个是**常驻**的补充信息框。
    fn clarify_placeholder(i: usize, need: usize) -> String {
        if i + 1 == need {
            "补充其他信息（可选）…".to_string()
        } else {
            "或输入自定义回答…".to_string()
        }
    }

    /// 按当前追问（N 个问题 + 末尾 1 个补充信息框）准备好编辑框实体。
    ///
    /// **两条创建路径，顺序不能反**：
    ///
    /// 1. 调用方手上有窗口（`open_session` 的点击路径、卡片上的「点此启用输入框」）
    ///    → 直接 `cx.new`。这条路径必须存在：`window_handle.update` 在「同一窗口
    ///    正在更新中」（gpui 的 listener / 事件回调正是如此）会失败，而失败就等于
    ///    **问询卡片上没有输入框** —— 用户只能点选项，想自己写一句时无处可写
    ///    （2026-11-22 用户复报「很多时候没办法补充信息」）。
    /// 2. 调用方没有窗口（SSE 事件路径 / 自动化动作）→ 走 `window_handle.update` 现取
    ///    （与 `restore_input` 的自动化分支同一手法）。
    ///
    /// 失败时**不清空已有实体**、也不再静默返回空元素：记一条错误，由渲染层显示
    /// 「点此启用输入框」。早先的写法是 `clear()` 之后什么都不说 —— 用户面对的是
    /// 「补充其他信息（可选）」下面的**一片空白**，只能得出「这个卡片不能补充信息」。
    pub(crate) fn ensure_clarify_inputs(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        use gpui_kit::component::input::TextareaState;

        // 离线会话的事件（`apply_event_offline`）不得碰当前会话的编辑框实体：
        // 那里 `self.data().clarification` 装的是**别的会话**的问题，按它建出来的框
        // 数量、占位文字都对不上，还会把用户已经写了一半的回答整批换掉。
        if self.applying_background {
            return;
        }
        let need = self
            .data()
            .clarification
            .as_ref()
            .map(|q| q.len() + 1)
            .unwrap_or(0);
        if need == 0 {
            self.clarify_inputs.clear();
            self.clarify_inputs_error = None;
            return;
        }
        if self.clarify_inputs.len() == need {
            self.clarify_inputs_error = None;
            return;
        }
        if let Some(w) = window {
            let mut created: Vec<Entity<TextareaState>> = Vec::with_capacity(need);
            for i in 0..need {
                let placeholder = Self::clarify_placeholder(i, need);
                let w: &mut Window = &mut *w;
                created.push(cx.new(|cx| {
                    TextareaState::new(w, cx)
                        .placeholder(placeholder)
                        .auto_grow(1, 8)
                }));
            }
            self.clarify_inputs = created;
            self.clarify_inputs_error = None;
            return;
        }
        let handle = self.window_handle;
        let mut created: Vec<Entity<TextareaState>> = Vec::new();
        let ok = handle
            .update(cx, |_, window, cx| {
                for i in 0..need {
                    let placeholder = Self::clarify_placeholder(i, need);
                    let w: &mut Window = &mut *window;
                    created.push(cx.new(|cx| {
                        TextareaState::new(w, cx)
                            .placeholder(placeholder)
                            .auto_grow(1, 8)
                    }));
                }
            })
            .is_ok();
        if ok && created.len() == need {
            self.clarify_inputs = created;
            self.clarify_inputs_error = None;
        } else {
            self.clarify_inputs_error = Some("回答输入框没建起来".to_string());
        }
    }

    /// 追问卡片（`ask_user` 挂起时显示在输入区上方）。
    ///
    /// 对齐 Tauri 版 `ClarificationBubble` 的**语义**（不是像素）：问题 + 选项，
    /// 全部答完才可提交。第一版只做「点选项作答」；无选项的问题给出提示让用户
    /// 用输入框里的原话补（避免为极少数场景先造一个多行富文本表单）。
    /// 选中某题的某个选项：写入答案 **并自动跳到下一屏**（与 vite 同款交互）。
    ///
    /// 点击路径与自动化动作都走这一处（ADR-052：动作必须复用真实点击路径），否则
    /// 「点一下会不会自动跳屏」在自动化下面根本测不到。
    pub(crate) fn pick_clarify_option(
        &mut self,
        qi: usize,
        option: String,
        cx: &mut Context<Self>,
    ) {
        let Some(questions) = self.data().clarification.as_ref() else {
            return;
        };
        let n = questions.len();
        if qi >= n {
            return;
        }
        if let Some(slot) = self.data_mut().clarify_answers.get_mut(qi) {
            *slot = option;
        }
        // 选完自动进下一屏（最后一题 → 「补充信息」屏）
        self.data_mut().clarify_tab = (qi + 1).min(n);
        cx.notify();
    }

    /// 追问卡片（`ask_user` 挂起时接管输入区）：**分步 tab**，与 vite 版
    /// `ClarificationBubble` 同构。
    ///
    /// 形态：`[问题 1][问题 2]…[补充信息]` 分步 tab，每屏一个问题；点选项**自动跳到
    /// 下一屏**，也可以在每屏下方自己写回答；最后一屏是「补充信息」（可选）。
    /// 全部问题答完才可提交。
    ///
    /// 这四块（题面 / 选项 / 每题的自定义回答框 / 补充信息框）**都是固定渲染的**，
    /// 与 `ask_user` 的参数长什么样无关 —— 之前「看不到、填不了」不是功能没做，
    /// 而是编辑框实体建不起来时渲染层返回了空元素（见
    /// [`Self::render_clarify_editor`] 与 [`Self::ensure_clarify_inputs`]）。
    pub(crate) fn render_clarification(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(questions) = self.data().clarification.clone() else {
            return div().into_any_element();
        };
        let n = questions.len();
        let extra_tab = n; // 最后一屏 = 补充信息
        let tab = self.data().clarify_tab.min(extra_tab);
        let is_extra = tab == extra_tab;
        let answered: Vec<bool> = (0..n)
            .map(|i| !self.clarify_answer_of(i, cx).trim().is_empty())
            .collect();
        let unanswered = answered.iter().filter(|a| !**a).count();
        let all_answered = n > 0 && unanswered == 0;

        let mut card = div()
            .w_full()
            .max_w(px(896.))
            .mx_auto()
            .rounded_2xl()
            .border_1()
            .border_color(rgb(colors::ACCENT()))
            .bg(rgb(colors::BG_SECONDARY()))
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(colors::ACCENT()))
                    .child("AI 需要确认（回答后它继续执行）"),
            );

        // ── 分步 tab：每个问题一个 + 末尾「补充信息」 ──
        let mut tabs = div().flex().flex_row().items_center().gap_1().flex_wrap();
        for (i, done) in answered.iter().enumerate() {
            let active = tab == i;
            let mut pill = div()
                .id(("clarify-tab", i))
                .px_3()
                .py_1()
                .rounded_full()
                .border_1()
                .text_xs()
                .cursor_pointer();
            pill = if active {
                pill.border_color(rgb(colors::ACCENT()))
                    .bg(rgb(colors::BG_HOVER()))
                    .text_color(rgb(colors::ACCENT()))
            } else {
                pill.border_color(rgb(colors::BORDER()))
                    .text_color(rgb(colors::TEXT_SECONDARY()))
            };
            let label = if *done {
                format!("✓ 问题 {}", i + 1)
            } else {
                format!("问题 {}", i + 1)
            };
            tabs = tabs.child(
                pill.child(label)
                    .on_click(cx.listener(move |this, _, _w, cx| {
                        this.data_mut().clarify_tab = i;
                        cx.notify();
                    })),
            );
        }
        let mut extra_pill = div()
            .id("clarify-tab-extra")
            .px_3()
            .py_1()
            .rounded_full()
            .border_1()
            .text_xs()
            .cursor_pointer();
        extra_pill = if is_extra {
            extra_pill
                .border_color(rgb(colors::ACCENT()))
                .bg(rgb(colors::BG_HOVER()))
                .text_color(rgb(colors::ACCENT()))
        } else {
            extra_pill
                .border_color(rgb(colors::BORDER()))
                .text_color(rgb(colors::TEXT_SECONDARY()))
        };
        tabs = tabs.child(extra_pill.child("补充信息").on_click(cx.listener(
            move |this, _, _w, cx| {
                this.data_mut().clarify_tab = extra_tab;
                cx.notify();
            },
        )));
        card = card.child(tabs);

        // ── 当前屏 ──
        if is_extra {
            card = card
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child("补充其他信息（可选）"),
                )
                .child(self.render_clarify_editor(extra_tab, cx));
        } else {
            let (question, options) = questions[tab].clone();
            card = card.child(
                div()
                    .text_sm()
                    .text_color(rgb(colors::TEXT_PRIMARY()))
                    .child(question),
            );
            // 编辑框里有字 = 用户在自己写 → 选项不高亮（等价 vite 打字即取消选中）
            let custom_empty = self
                .clarify_inputs
                .get(tab)
                .map(|ed| ed.read(cx).value().trim().is_empty())
                .unwrap_or(true);
            if !options.is_empty() {
                let mut list = div().flex().flex_col().gap_1();
                for (oi, option) in options.iter().enumerate() {
                    let selected = custom_empty
                        && self
                            .data()
                            .clarify_answers
                            .get(tab)
                            .map(|a| a == option)
                            .unwrap_or(false);
                    let mut row = div()
                        .id(("clarify-opt", tab * 100 + oi))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1()
                        .rounded_xl()
                        .border_1()
                        .cursor_pointer();
                    row = if selected {
                        row.border_color(rgb(colors::ACCENT()))
                            .bg(rgb(colors::BG_HOVER()))
                    } else {
                        row.border_color(rgb(colors::BORDER()))
                    };
                    let mut badge = div()
                        .w(px(18.))
                        .h(px(18.))
                        .rounded_full()
                        .border_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs();
                    badge = if selected {
                        badge
                            .border_color(rgb(colors::ACCENT()))
                            .bg(rgb(colors::ACCENT()))
                            .text_color(rgb(0xffffff))
                    } else {
                        badge
                            .border_color(rgb(colors::BORDER()))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                    };
                    let answer = option.clone();
                    row = row.child(badge.child(format!("{}", oi + 1))).child(
                        div()
                            .text_xs()
                            .text_color(rgb(colors::TEXT_PRIMARY()))
                            .child(option.clone()),
                    );
                    list = list.child(row.on_click(cx.listener(move |this, _, _w, cx| {
                        this.pick_clarify_option(tab, answer.clone(), cx);
                    })));
                }
                card = card.child(list);
            }
            card = card.child(self.render_clarify_editor(tab, cx));
        }

        // ── 底栏：进度 + 提交 ──
        let mut submit = div()
            .id("clarify-submit")
            .px_3()
            .py_1()
            .rounded_md()
            .text_xs()
            .text_color(rgb(0xffffff));
        submit = if all_answered {
            submit.bg(rgb(colors::ACCENT())).cursor_pointer()
        } else {
            submit.bg(rgb(colors::BG_TERTIARY()))
        };
        card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child(if all_answered {
                            "全部问题已回答".to_string()
                        } else {
                            format!("还有 {unanswered} 个问题未回答")
                        }),
                )
                .child(div().flex_1())
                .child(
                    submit
                        .child("提交回答")
                        .on_click(cx.listener(move |this, _, _w, cx| {
                            if this.data().clarification.is_some() {
                                let n = this
                                    .data()
                                    .clarification
                                    .as_ref()
                                    .map(|q| q.len())
                                    .unwrap_or(0);
                                let ok = (0..n)
                                    .all(|i| !this.clarify_answer_of(i, cx).trim().is_empty());
                                if ok {
                                    this.submit_clarification(cx);
                                }
                            }
                        })),
                ),
        )
        .into_any_element()
    }

    /// 追问的编辑框：`ix < questions.len()` 是第 `ix` 题的自定义回答框，
    /// `ix == questions.len()` 是**常驻**的补充信息框。
    ///
    /// 实体缺失时渲染一个**看得见**的占位 + 重试入口，**不再返回空元素**：
    /// 渲染期是 `&self` 不能现造实体，但点击回调里有 `&mut Window`，可以补建。
    /// 早先这里 `return div()` —— 用户面对「补充其他信息（可选）」下面的**一片
    /// 空白**，唯一能得出的结论就是「这个卡片没法补充信息」（2026-11-22 复报）。
    fn render_clarify_editor(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(ed) = self.clarify_inputs.get(ix) else {
            let hint = self
                .clarify_inputs_error
                .clone()
                .unwrap_or_else(|| "回答输入框没建起来".to_string());
            return div()
                .id(("clarify-ensure-input", ix))
                .w_full()
                .h(px(44.))
                .rounded_xl()
                .border_1()
                .border_color(rgb(colors::BORDER()))
                .bg(rgb(colors::BG_PRIMARY()))
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .cursor_pointer()
                .child(format!("{hint} · 点此启用"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.ensure_clarify_inputs(Some(window), cx);
                    cx.notify();
                }))
                .into_any_element();
        };
        div()
            .w_full()
            // **最小**高而不是固定高（2026-11-23 用户报「多行打字时文字疯狂上下抖、出残影」）。
            //
            // 病因：编辑器此前是多行固定行数模式，自身高度按「行数」定；外层再写死
            // `h(px(64.))`，内容一超过一屏就**溢出被裁**，`Input` 于是每帧都在「把光标滚进
            // 可见区」与「容器顶部裁切」之间做选择 —— 打字每来一个字符就重排一次，文本在
            // 两条基线之间来回落，看起来就是上下抖 + 残影。
            //
            // 修法：编辑器开 `auto_grow(1, 8)`（高度由行数决定），容器只给**最小**视觉高度。
            // max 取 8 而不是 4 —— `Input` 一旦进入**内部滚动**（内容超过 max 行），滚动位置
            // 与换行宽度会互相影响（滚动条是否出现 → 可用宽度 → 换行行数 → 是否滚动），在
            // 边界上逐帧摇摆：实测 5 行内容 + max=4 时，两次同样内容的截图里输入框高度差
            // 一整行（`%TEMP%\tianyan-scratch\ml-compare.png`）。8 行覆盖追问框的实际输入，
            // 把「内部滚动」推到很罕见的位置。
            .min_h(px(64.))
            .rounded_xl()
            .border_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_PRIMARY()))
            .px_2()
            .py_1()
            .child(gpui_kit::component::input::Textarea::new(ed).appearance(false))
            .into_any_element()
    }

    /// 拉取本会话的待审批操作（`GET /api/v1/approval/status`）。
    ///
    /// 只保留 `session_id` 匹配当前会话的项——审批是**会话内**的挂起操作，
    /// 别的会话的审批不该在本文出现（那会诱导用户给不相干的命令授权）。
    pub(crate) fn load_approvals(&self, cx: &mut Context<Self>) {
        let port = self.port;
        let session = self.current_session.clone();
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/approval/status");
            if let Ok(body) = fetch_json(url).await {
                let mut rows: Vec<ApprovalRow> = Vec::new();
                if let Some(arr) = body.get("pending_approvals").and_then(|v| v.as_array()) {
                    for a in arr {
                        let sid = a
                            .get("session_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        if session.as_deref() != Some(sid.as_str()) {
                            continue;
                        }
                        rows.push(ApprovalRow {
                            request_id: a
                                .get("request_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            description: a
                                .get("action_description")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            risk: a
                                .get("risk_level")
                                .and_then(|v| v.as_str())
                                .unwrap_or("-")
                                .to_string(),
                            // 具体操作：`action` 是 Action 枚举（ExecuteCommand /
                            // WriteFile / …），变体多且会演进 —— 不逐个 match，
                            // 直接给紧凑 JSON（截断），用户能看到「到底要执行什么」。
                            action_detail: a
                                .get("action")
                                .and_then(extract_action_command)
                                .or_else(|| {
                                    a.get("action")
                                        .map(|v| v.to_string())
                                        .map(|s| s.chars().take(400).collect())
                                })
                                .unwrap_or_default(),
                        });
                    }
                }
                let _ = this.update(cx, |this, cx| {
                    // 审批是会话内的：请求期间切走就丢弃（否则会把上一个会话的待审批
                    // 挂到当前会话上，诱导用户给不相干的命令授权）
                    if this.current_session != session {
                        return;
                    }
                    // 值没变不重渲染：3s 轮询无条件调用，静置时这是每 3s 一次整窗重画
                    if this.data().pending_approvals != rows {
                        this.data_mut().pending_approvals = rows;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// 提交审批决策（`POST /api/v1/approval/respond`，decision = approve / deny）。
    pub(crate) fn respond_approval(
        &mut self,
        request_id: String,
        decision: &'static str,
        edited: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let port = self.port;
        self.set_status(format!("正在提交审批：{decision}"));
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/approval/respond");
            let mut body = serde_json::json!({ "request_id": request_id, "decision": decision });
            // 编辑后批准：后端把 `edited_command` 记入审计与通知，
            // **实际执行仍按原命令**（见 RespondApprovalRequest 的注释）——
            // 所以 UI 上必须写明，不能让人以为改了就按新的跑。
            if let Some(cmd) = edited.filter(|s| !s.trim().is_empty()) {
                body["edited_command"] = serde_json::Value::String(cmd);
            }
            let res = post_json(url, body).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(_) => this.set_status(format!("审批已提交（{decision}）")),
                    Err(e) => this.set_error(format!("提交审批失败：{e}")),
                }
                this.load_approvals(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 审批横幅（消息区顶部）：对齐 Tauri 版 `ApprovalBanner`（琥珀色告警 + 允许/拒绝）。
    ///
    /// 只显示**第一条**待审批：审批是一个个来的，堆一屏横幅既看不出关系也不知道点哪个；
    /// 处理完一条，下一条自然顶上（轮询刷新）。
    pub(crate) fn render_approval_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(a) = self.data().pending_approvals.first() else {
            return div().into_any_element();
        };
        let rid_approve = a.request_id.clone();
        let rid_deny = a.request_id.clone();
        let rid_edit = a.request_id.clone();
        let edit_cmd = a.action_detail.clone();
        div()
            .px_4()
            .pb_2()
            .child(
                div()
                    .w_full()
                    .max_w(px(896.))
                    .mx_auto()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(colors::WARNING()))
                    .bg(rgb(colors::BG_SECONDARY()))
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(colors::WARNING()))
                                    .child("⚠ 操作等待授权"),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(colors::TEXT_TERTIARY()))
                                    .child(format!("风险：{}", a.risk)),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(colors::TEXT_PRIMARY()))
                            .child(ellipsis(&a.description, 300)),
                    )
                    // 具体操作原文：只给 description 时用户看不清「到底要执行什么」
                    // 就被要求授权——而这个横幅的存在意义就是让人看清再点。
                    .children(if a.action_detail.is_empty() {
                        None
                    } else {
                        Some(
                            div()
                                .w_full()
                                .rounded_md()
                                .bg(rgb(colors::BG_PRIMARY()))
                                .p_2()
                                .text_size(px(11.))
                                .text_color(rgb(colors::TEXT_SECONDARY()))
                                .child(ellipsis(&a.action_detail, 400)),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(
                                div()
                                    .id("approve-edit")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(colors::BORDER()))
                                    .text_color(rgb(colors::TEXT_SECONDARY()))
                                    .cursor_pointer()
                                    .text_xs()
                                    .child("编辑后批准")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_edit_approval(
                                            rid_edit.clone(),
                                            edit_cmd.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                div()
                                    .id("approve")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(colors::SUCCESS()))
                                    .text_color(rgb(0xffffff))
                                    .cursor_pointer()
                                    .text_xs()
                                    .child("允许")
                                    .on_click(cx.listener(move |this, _, _w, cx| {
                                        this.respond_approval(
                                            rid_approve.clone(),
                                            "approve",
                                            None,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                div()
                                    .id("deny")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(colors::ERROR()))
                                    .text_color(rgb(0xffffff))
                                    .cursor_pointer()
                                    .text_xs()
                                    .child("拒绝")
                                    .on_click(cx.listener(move |this, _, _w, cx| {
                                        this.respond_approval(rid_deny.clone(), "deny", None, cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// 拉取会话待办与目标（`GET /todos` + `/goals`，均按 `session_id` 过滤）。
    ///
    /// 两者都是**会话绑定**的推理辅助（ADR-022：无全局计划页），所以跟着当前会话走、
    /// 切会话即重拉。失败静默（与任务面板同口径：观测面不因抖动清空）。
    pub(crate) fn load_todos_goals(&self, cx: &mut Context<Self>) {
        let Some(sid) = self.current_session.clone() else {
            return;
        };
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let base = format!("http://{SERVER_HOST}:{port}/api/v1");
            let todos_res = fetch_json(format!("{base}/todos?session_id={sid}")).await;
            let goals_res = fetch_json(format!("{base}/goals?session_id={sid}")).await;
            let mut todos: Vec<(String, String)> = Vec::new();
            if let Ok(body) = todos_res {
                if let Some(arr) = body.get("todos").and_then(|v| v.as_array()) {
                    for t in arr {
                        todos.push((
                            t.get("status")
                                .and_then(|v| v.as_str())
                                .unwrap_or("pending")
                                .to_string(),
                            t.get("title")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string(),
                        ));
                    }
                }
            }
            let mut goals: Vec<GoalRow> = Vec::new();
            if let Ok(body) = goals_res {
                if let Some(arr) = body.get("goals").and_then(|v| v.as_array()) {
                    for g in arr {
                        // 元素是 `{ goal: {...}, progress, todo_total, todo_done }`
                        let goal = g.get("goal").unwrap_or(g);
                        goals.push(GoalRow {
                            title: goal
                                .get("title")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            status: goal
                                .get("status")
                                .and_then(|v| v.as_str())
                                .unwrap_or("active")
                                .to_string(),
                            progress: g.get("progress").and_then(|v| v.as_u64()).unwrap_or(0),
                            todo_total: g.get("todo_total").and_then(|v| v.as_u64()).unwrap_or(0),
                            todo_done: g.get("todo_done").and_then(|v| v.as_u64()).unwrap_or(0),
                        });
                    }
                }
            }
            let _ = this.update(cx, |this, cx| {
                // 切走了就丢弃（否则上一个会话的待办 / 目标写进当前会话）
                if this.is_stale_for(&sid) {
                    return;
                }
                // 两份值都没变就不重渲染（3s 轮询无条件调用本函数，静置时这一笔
                // 就是每 3s 一次整窗重画）。两份分开判、合起来 notify 一次。
                let todos_changed = this.data().todos != todos;
                let goals_changed = this.data().goals != goals;
                if todos_changed {
                    this.data_mut().todos = todos;
                }
                if goals_changed {
                    this.data_mut().goals = goals;
                }
                if todos_changed || goals_changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 会话待办 / 目标窄条（在输入卡片**上方**，限宽 896px 居中）。
    ///
    /// 对齐 原 Web 端 `SessionTodoPanel`：
    /// - 两者都空时**整条不渲染**（不占位），有内容时可折叠；
    /// - **卡片 = header + 列表同一个容器**——折叠收起的是列表，不是把列表甩到
    ///   卡片外面（那样 header 一块、条目一块，观感上是两块分开的）；
    /// - 状态用 Lucide 图标（`CircleCheck` / `LoaderCircle` / `CircleDotDashed` /
    ///   `Circle`），不用 `[x]` / `[ ]` 文本——文本形态读起来像正文，且与 vite 两套观感。
    ///
    /// 已完成项只做置灰：置灰 + 勾选图标已经足够区分，不再叠删除线。
    ///
    /// （订正：早先这里写的是「GPUI 的 `Styled` 没有对应笔画修饰」，那是错的。`Styled`
    /// 有 `line_through()` / `underline()` / `text_decoration_color()`，见 gpui
    /// `src/styled.rs`，产出物 chip 的删除项就在用它。）
    pub(crate) fn render_todo_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.data().todos.is_empty() && self.data().goals.is_empty() {
            return div().into_any_element();
        }
        // 缺省折叠（对齐 DSH TodoPanel：展开态会压掉消息区，条目一多能遮住整页）
        let collapsed = !self.data().todo_bar_expanded;
        let in_progress = self
            .data()
            .todos
            .iter()
            .filter(|(status, _)| status == "in_progress")
            .count();
        let done_count = self
            .data()
            .todos
            .iter()
            .filter(|(status, _)| status == "completed")
            .count();
        // header 计数文案对齐 vite：`待办 N 项（进行中 N）· 完成 N`
        let mut count_text = format!("{} 项", self.data().todos.len());
        if in_progress > 0 {
            count_text.push_str(&format!("（进行中 {in_progress}）"));
        }
        if done_count > 0 {
            count_text.push_str(&format!(" · 完成 {done_count}"));
        }

        // header 整行可点（vite 那一侧就是通栏 `<button>`，不是只有小箭头能点）
        let mut card = div().flex().flex_col().gap_1().child(
            div()
                .id("todo-bar-toggle")
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .child(
                    svg()
                        .path(IconName::ListTodo.path())
                        .size(px(12.))
                        .text_color(rgb(colors::TEXT_SECONDARY())),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(colors::TEXT_SECONDARY()))
                        .child("待办"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child(count_text),
                )
                .child(div().flex_1())
                .child(
                    svg()
                        .path(if collapsed {
                            IconName::ChevronDown.path()
                        } else {
                            IconName::ChevronUp.path()
                        })
                        .size(px(12.))
                        .text_color(rgb(colors::TEXT_TERTIARY())),
                )
                .on_click(cx.listener(|this, _, _window, cx| {
                    this.data_mut().todo_bar_expanded = !this.data().todo_bar_expanded;
                    cx.notify();
                })),
        );
        if !collapsed {
            // 列表落在**卡片内**（对应 vite 的 `{expanded && (...)}`）
            let mut list = div().flex().flex_col().gap_1().pt(px(2.));
            for g in &self.data().goals {
                let (icon, color) = match g.status.as_str() {
                    "completed" => (IconName::CircleCheck, colors::SUCCESS()),
                    "archived" => (IconName::Circle, colors::TEXT_TERTIARY()),
                    _ => (IconName::Target, colors::ACCENT()),
                };
                // 进度文案与 Tauri 版一致：有子待办才显示百分比，否则「进行中」
                //（`todo_total == 0` 时后端给的 progress 是 0，直接显示 0% 会误导）
                let progress_text = if g.todo_total > 0 {
                    format!("{}%（{}/{}）", g.progress, g.todo_done, g.todo_total)
                } else {
                    "进行中".to_string()
                };
                list = list.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .child(svg().path(icon.path()).size(px(12.)).text_color(rgb(color)))
                        .child(
                            div()
                                .flex_1()
                                .overflow_hidden()
                                .text_ellipsis()
                                .text_color(rgb(colors::TEXT_SECONDARY()))
                                .child(ellipsis(&g.title, 40)),
                        )
                        .child(
                            div()
                                .text_color(rgb(colors::TEXT_TERTIARY()))
                                .child(progress_text),
                        ),
                );
            }
            for (status, title) in &self.data().todos {
                let (icon, color) = match status.as_str() {
                    "completed" => (IconName::CircleCheck, colors::SUCCESS()),
                    "in_progress" => (IconName::LoaderCircle, colors::ACCENT()),
                    "pending" => (IconName::CircleDotDashed, colors::TEXT_TERTIARY()),
                    _ => (IconName::Circle, colors::TEXT_TERTIARY()),
                };
                let text_color = match status.as_str() {
                    "completed" => colors::TEXT_TERTIARY(),
                    "in_progress" => colors::TEXT_PRIMARY(),
                    _ => colors::TEXT_SECONDARY(),
                };
                let mut row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .child(svg().path(icon.path()).size(px(12.)).text_color(rgb(color)))
                    .child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(rgb(text_color))
                            .child(ellipsis(title, 48)),
                    );
                // vite 对未开始项右侧标「待开始」，这里同口径
                if status == "pending" {
                    row = row.child(
                        div()
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child("待开始"),
                    );
                }
                list = list.child(row);
            }
            // 条目多（实测 38 条全展开，把消息区压掉大半屏）→ 限高 + 内部滚动，
            // 与 DSH TodoPanel 的 `.list { max-height: 180px; overflow-y: auto }`
            // 同形状。条目少（≤ 阈值）不套滚动容器：固定高度会在短清单下留白。
            //
            // ⚠️ 外层给确定高度、内层滚动：`max_h` 与被 `overflow_y_scrollbar()`
            // 包裹的元素不能是同一个（见 `msg.rs` 压缩点摘要的同一条结论——
            // Scrollable 把尺寸样式复制到外层 root，元素自己留 `max_h` 就滚不动）。
            const TODO_LIST_MAX_H: f32 = 180.0;
            const TODO_LIST_SCROLL_THRESHOLD: usize = 6;
            let item_count = self.data().goals.len() + self.data().todos.len();
            card = card.child(if item_count > TODO_LIST_SCROLL_THRESHOLD {
                div().h(px(TODO_LIST_MAX_H)).min_h_0().child(
                    div()
                        .id("todo-bar-scroll")
                        .overflow_y_scrollbar()
                        .child(list),
                )
            } else {
                list
            });
        }
        // 卡片本体限宽居中；左右各 16 的**通栏内缩由外层给**（`chat.rs::render_banners`），
        // 与输入卡片同一口径。这里再补一层 `px_4` 会让卡片比输入框窄 32px（用户实测）。
        div()
            .pb(px(6.))
            .child({
                // 圆角**跟着折叠状态走**，不是定死一个值：
                // - 折叠态用 `rounded_full`，半径自动取高度的一半，永远是真半圆，与上方
                //   产出物 chips 的胶囊同一观感。写死不行：折叠高随字号与 DPI 变，
                //   我按 padding + 行高估成 34 写过 17px，实测高约 45，看着明显不够圆
                //   （用户指出「感觉不够」）。
                // - 展开态高度过百，全圆角会把顶边底边啃掉、列表贴边（原型那一档崩了），
                //   所以切回 17px。
                let mut shell = div().w_full().max_w(px(896.)).mx_auto();
                shell = if collapsed {
                    shell.rounded_full()
                } else {
                    shell.rounded(px(17.))
                };
                shell
                    .border_1()
                    .border_color(rgb(colors::BORDER()))
                    .bg(rgb(colors::BG_SECONDARY()))
                    .px_3()
                    .py_2()
                    .child(card)
            })
            .into_any_element()
    }

    /// 子代理活动流（对齐 Web 版 `DelegateActivity`）。
    ///
    /// **紧凑单行列表**，不是消息气泡：图标 + 标签 + 摘要 + 字数/耗时，点开看原文。
    /// 相邻同类段合并 —— 流式逐 delta 会切出大量碎片段，不合并会一行一个 token。
    pub(crate) fn render_delegate_activity(
        &self,
        task_id: &str,
        live: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(messages) = self.data().task_messages.get(task_id) else {
            return div()
                .px_1()
                .py_1()
                .text_size(px(11.))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child(if live {
                    "子智能体工作中…"
                } else {
                    "加载中…"
                })
                .into_any_element();
        };
        let mut rows: Vec<ActivityRow> = Vec::new();
        for (mi, m) in messages.iter().enumerate() {
            for (si, seg) in m.segs.iter().enumerate() {
                let key = format!("{task_id}:{mi}:{si}");
                match seg {
                    Seg::Thinking(t) => {
                        if let Some(ActivityRow::Thinking { text, .. }) = rows.last_mut() {
                            text.push_str(t);
                        } else {
                            rows.push(ActivityRow::Thinking {
                                key,
                                text: t.clone(),
                            });
                        }
                    }
                    Seg::Text(t) => {
                        if let Some(ActivityRow::Text { text, .. }) = rows.last_mut() {
                            text.push_str(t);
                        } else {
                            rows.push(ActivityRow::Text {
                                key,
                                text: t.clone(),
                            });
                        }
                    }
                    Seg::Tool { id, name, .. } => {
                        let call = m
                            .tool_calls
                            .iter()
                            .find(|c| &c.id == id)
                            .or_else(|| m.tool_calls.iter().find(|c| &c.name == name))
                            .cloned()
                            .unwrap_or_else(|| ToolCall {
                                id: id.clone(),
                                name: name.clone(),
                                arguments: String::new(),
                                presentation: "generic".to_string(),
                                result: None,
                                duration_ms: None,
                                error: None,
                            });
                        rows.push(ActivityRow::Tool { key, call });
                    }
                }
            }
        }
        if rows.is_empty() {
            return div()
                .px_1()
                .py_1()
                .text_size(px(11.))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child(if live {
                    "子智能体工作中…"
                } else {
                    "无过程记录"
                })
                .into_any_element();
        }
        let mut list = div().flex().flex_col().gap_1().w_full();
        let row_count = rows.len();
        let expanded = self.data().expand.borrow().activity.is_some();
        for (ix, row) in rows.into_iter().enumerate() {
            list = list.child(self.render_activity_row(ix, row, cx));
        }
        // 限高 + 可滚动：`max_h` **不能**放在被 `overflow_y_scrollbar()` 包裹的
        // 同一个元素上 —— `Scrollable` 会把尺寸样式复制到外层 root，元素自己仍带
        // `max_h`，内容高度被压到上限内 → 没有溢出 → 滚不动（用户实测：委托卡片
        // 只能看到最上面几行，滚轮没反应）。
        //
        // 正确形状 = 外层**确定高度** + 内层滚动。行数少且没有展开行时保持自然
        // 高度（固定 360 会在内容短时留一大片空白）。
        let need_scroll = row_count > 12 || expanded;
        if need_scroll {
            // 滚动状态按 **task_id 稳定哈希** 分条：同调用点每个任务一个滚动位置
            // （`ElementId` 只支持 `(&str, u64)` 这类组合，直接传 `&str` 会撞 id）。
            let scroll_key = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                task_id.hash(&mut h);
                h.finish()
            };
            div()
                .h(px(360.))
                .min_h_0()
                .w_full()
                .child(list.id(("act-scroll", scroll_key)).overflow_y_scrollbar())
                .into_any_element()
        } else {
            list.into_any_element()
        }
    }

    /// 活动流的一行：收起态一行（图标 + 标签 + 摘要 + meta + 箭头），展开态一块原文。
    pub(crate) fn render_activity_row(
        &self,
        ix: usize,
        row: ActivityRow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open_key = self.data().expand.borrow().activity.clone();
        let (key, is_tool) = match &row {
            ActivityRow::Thinking { key, .. } | ActivityRow::Text { key, .. } => {
                (key.clone(), false)
            }
            ActivityRow::Tool { key, .. } => (key.clone(), true),
        };
        let open = open_key.as_deref() == Some(key.as_str());
        let chevron = if open {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };

        // 头：图标 + 标签 + 摘要 + meta + 箭头
        let mut head = div()
            .id(("act", ix))
            .w_full()
            .px_1()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .text_size(px(11.));
        let mut details: Vec<AnyElement> = Vec::new();
        match row {
            ActivityRow::Tool { call, .. } => {
                let (icon, label) = presentation_of(&call.presentation);
                let failed = call.error.is_some();
                let settled = call.duration_ms.is_some() || call.result.is_some();
                let target = summarize_tool_target(&call.arguments);
                head = head
                    .child(if failed {
                        svg()
                            .path(IconName::CircleX.path())
                            .size(px(11.))
                            .text_color(rgb(colors::ERROR()))
                            .into_any_element()
                    } else {
                        svg()
                            .path(icon.path())
                            .size(px(11.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .into_any_element()
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(colors::TEXT_SECONDARY()))
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .overflow_hidden()
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(target),
                    );
                if let Some(ms) = call.duration_ms {
                    head = head.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(format_duration(ms)),
                    );
                } else if !settled {
                    head = head.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child("…"),
                    );
                }
                details.push(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(11.))
                        .text_color(rgb(colors::TEXT_SECONDARY()))
                        .child(format_arguments(&call.arguments))
                        .into_any_element(),
                );
                if let Some(err) = call.error {
                    details.push(
                        div()
                            .px_2()
                            .py_1()
                            .text_size(px(11.))
                            .text_color(rgb(colors::ERROR()))
                            .child(err)
                            .into_any_element(),
                    );
                }
                if let Some(result) = call.result.filter(|r| !r.is_empty()) {
                    details.push(
                        div()
                            .px_2()
                            .py_1()
                            .max_h(px(220.))
                            .overflow_hidden()
                            .text_size(px(11.))
                            .text_color(rgb(colors::TEXT_SECONDARY()))
                            .child(result)
                            .into_any_element(),
                    );
                }
            }
            ActivityRow::Thinking { text, .. } => {
                // 思考行摘要取**最后一行**（模型的当前念头），输出行取第一行
                let banner = text
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                head = head
                    .child(
                        svg()
                            .path(IconName::Brain.path())
                            .size(px(11.))
                            .text_color(rgb(colors::TEXT_TERTIARY())),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(colors::TEXT_SECONDARY()))
                            .child("思考"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .overflow_hidden()
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(banner),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(format!("{} 字", text.chars().count())),
                    );
                details.push(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(11.))
                        .text_color(rgb(colors::TEXT_SECONDARY()))
                        .child(text)
                        .into_any_element(),
                );
            }
            ActivityRow::Text { text, .. } => {
                let banner = text
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                head = head
                    .child(
                        svg()
                            .path(IconName::TextAlignStart.path())
                            .size(px(11.))
                            .text_color(rgb(colors::TEXT_TERTIARY())),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(colors::TEXT_SECONDARY()))
                            .child("输出"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .overflow_hidden()
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(banner),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(format!("{} 字", text.chars().count())),
                    );
                details.push(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(11.))
                        .text_color(rgb(colors::TEXT_SECONDARY()))
                        .child(text)
                        .into_any_element(),
                );
            }
        }
        head = head.child(
            svg()
                .path(chevron.path())
                .size(px(10.))
                .text_color(rgb(colors::TEXT_TERTIARY())),
        );
        let _ = is_tool;
        let head = head.on_click(cx.listener(move |this, _, _, cx| {
            let key = key.clone();
            let cur = this.data().expand.borrow().activity.clone();
            this.data().expand.borrow_mut().activity = if cur.as_deref() == Some(key.as_str()) {
                None
            } else {
                Some(key.clone())
            };
            cx.notify();
        }));

        let mut outer = div().flex().flex_col().w_full().child(head);
        if open {
            for d in details {
                outer = outer.child(d);
            }
        }
        outer.into_any_element()
    }
}
