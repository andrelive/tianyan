//! 应用主体：生命周期、全局事件、一次发送的完整链路。
//!
//! `struct ClientApp` 的**定义**在这里（字段见 `ClientApp`），其余文件用
//! `impl ClientApp` 扩展各自域的方法——Rust 允许同一类型在本 crate 内多个模块
//! 各有 `impl` 块，这是把 1.1 万行 impl 拆开而不引入中间层的唯一办法。

use crate::*;
// 显式导入：gpui 也导出 `View`（trait）与 `AppRef`，glob 会与我们的同名枚举/别名歧义
use crate::format::*;
use crate::msg::AppRef;
use crate::theme::colors;
use crate::types::View;
use crate::types::*;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::{ListAlignment, ListState as GpuiListState};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

/// 单帧内最多花多久处理「事件流」事件（之后让出，交给渲染）。
///
/// 4ms 是「一帧预算的零头」：够吃掉一批 delta，又不至于把渲染饿死。
const EVENT_BATCH_BUDGET: std::time::Duration = std::time::Duration::from_millis(4);

/// 每批事件之后让出多久（≈ 半帧 60Hz）。
///
/// 太短（如 0）在许多平台上等于不让出，退化成「一整批一帧处理完」
/// （就是没有打字机的那个 bug）；太长（≥16ms）会让打字机整体变慢。
const EVENT_FRAME_YIELD: std::time::Duration = std::time::Duration::from_millis(8);

/// 生成中拒绝发送时的提示语（UI toast 与自动化 `Err` 共用同一份文案）。
///
/// 必须是「说人话的一句」而不是空串：`send_draft` 把它当 `Err` 文案上抛给自动化
/// （ADR-052 D8「动作报告成功 = 真的发生」），`send_text` 把它当 toast 推给用户。
const BUSY_SEND_MSG: &str = "正在生成本轮回复，等它结束再发送";

/// 发送前的槽位准备：确定这次发送属于哪个会话，并把**会话级选择**搬进目标槽。
///
/// 抽成自由函数（而不是内联在 `send_text` 里）是因为它是「换槽顺序」的唯一守卫：
/// `ClientApp::data()` / `data_mut()` 都按 `current_session` 取槽，所以
///
/// ```text
/// 取选择（旧槽） → 换 current_session → 写选择（新槽）
/// ```
///
/// 这三步的**顺序**是硬约束，散在调用点上改一次就可能反过来。`prepare_send_slot_*`
/// 三条测试直接喂槽表，锁住这个行为。
///
/// 返回这次发送的会话 id：已有会话 ⇒ 原样返回；空会话 ⇒ `new_id()` 生成，并把
/// 草稿槽（键 `""`）里的选择搬过去、随后丢弃草稿槽（否则下一次「+ 新建」会把
/// **上一条**新会话的选择当成本次的选择读出来）。
pub(crate) fn prepare_send_slot(
    current: Option<String>,
    slots: &mut std::collections::HashMap<String, SessionData>,
    new_id: impl FnOnce() -> String,
) -> String {
    match current {
        Some(sid) => sid,
        None => {
            // 空会话的选择存在草稿槽里（键 `""`）
            let selection = slots.get("").map(|d| d.selection()).unwrap_or_default();
            let sid = new_id();
            slots.remove("");
            // 这份选择随本条消息下发、服务端据此固化 ⇒ 本地值即权威（confirmed）
            slots
                .entry(sid.clone())
                .or_default()
                .apply_selection(&selection, true);
            sid
        }
    }
}

impl ClientApp {
    pub(crate) fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        port: u16,
        tray_rx: tokio::sync::mpsc::UnboundedReceiver<tray::TrayCommand>,
    ) -> Self {
        let app_ref: AppRef = Arc::new(Mutex::new(None));
        let messages: Rc<Vec<MsgRow>> = Rc::new(Vec::new());
        let total: usize = 0;
        // 「用户是否上滚看历史」：由消息列表的滚动监听维护，`follows_tail()` 只读它。
        // 与 `msg_list_state` 共用同一个 `Rc`——列表每重建一次都会重新注册监听。
        let scrolled_up: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));

        // 输入框：自研 `ComposerState`（见 `composer_ui`）——`gpui-component` 的
        // `Textarea` 是纯文本控件，做不到「文件引用与正文排在同一行并渲染成 chip」
        // （vite 的 composer 形态）。高度由 `ComposerBody` 按行数自适应（1~8 行）。
        let input = cx.new(ComposerState::new);
        // 子智能体页的搜索框：改动即过滤（订阅 Change 事件）
        let roles_search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索子智能体..."));
        cx.subscribe_in(
            &roles_search,
            window,
            |this, _input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.roles_query = this.roles_search.read(cx).value().to_string();
                    cx.notify();
                }
            },
        )
        .detach();
        // 工具页的搜索框：改动即过滤（同 roles_search 的口径）
        let tools_search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索工具..."));
        cx.subscribe_in(
            &tools_search,
            window,
            |this, _input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.tools_query = this.tools_search.read(cx).value().to_string();
                    cx.notify();
                }
            },
        )
        .detach();
        // 技能页的搜索框（同口径）
        let skills_search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索技能..."));
        cx.subscribe_in(
            &skills_search,
            window,
            |this, _input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.skills_query = this.skills_search.read(cx).value().to_string();
                    cx.notify();
                }
            },
        )
        .detach();
        // 左栏会话搜索框：改动即重算派生行（`rebuild_session_rows` 里过滤 + 不折叠）
        let session_search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索会话..."));
        cx.subscribe_in(
            &session_search,
            window,
            |this, _input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.session_query = this.session_search.read(cx).value().to_string();
                    this.rebuild_session_rows(cx);
                }
            },
        )
        .detach();
        // 文件选择弹窗的过滤框：改动即过滤（同 roles/tools 搜索框的口径）
        let kb_pick_search = cx.new(|cx| InputState::new(window, cx).placeholder("按名字过滤…"));
        cx.subscribe_in(
            &kb_pick_search,
            window,
            |this, _input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.kb_pick_query = this.kb_pick_search.read(cx).value().to_string();
                    cx.notify();
                }
            },
        )
        .detach();
        // 知识页的三个输入框（导入路径 / 导入分类 / 搜索词）
        let kb_ingest_path =
            cx.new(|cx| InputState::new(window, cx).placeholder("文件或目录的绝对路径"));
        let kb_ingest_category = cx
            .new(|cx| InputState::new(window, cx).placeholder("分类（可选，如 technical / docs）"));
        let kb_search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索知识库..."));
        // 定时任务页的四个表单输入框（名称 / 自定义秒 / 工作目录 / 指令）。
        // 不订阅 Change：值只在「创建」时读一次，没必要每敲一个字就刷视图。
        let sched_name = cx.new(|cx| InputState::new(window, cx).placeholder("任务名称"));
        let sched_custom_secs =
            cx.new(|cx| InputState::new(window, cx).placeholder("自定义间隔（秒，最小 60）"));
        let sched_workspace = cx
            .new(|cx| InputState::new(window, cx).placeholder("工作目录（绝对路径，留空 = 默认）"));
        let sched_prompt = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder("给智能体的指令（每次触发让它做的事）")
        });
        // 定点任务的时刻输入（默认 15:30——收盘场景就是它）
        let sched_at = cx.new(|cx| InputState::new(window, cx).placeholder("15:30（本地时间）"));
        // 错过补跑窗口（小时；仅「窗口内补」用）
        let sched_grace =
            cx.new(|cx| InputState::new(window, cx).placeholder("补跑窗口（小时，如 8）"));
        // 设置页的两个编辑框：endpoint 与 api_key（打开编辑时从 `GET /config` 回填）
        let endpoint_input =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("API 端点（http(s)://…）"));
        let key_input = cx.new(|cx| TextareaState::new(window, cx).placeholder("API 密钥"));
        let mut app = Self {
            session_rows: Vec::new(),
            sessions_data: Vec::new(),
            last_viewport_h: px(0.),
            scroll_probe: std::cell::Cell::new(None),
            sessions_shown: 0,
            session_query: String::new(),
            session_search,
            session_archived_view: false,
            hovered_session: None,
            all_tasks: Vec::new(),
            app_ref: app_ref.clone(),
            roles: Vec::new(),
            roles_stats: RolesStats::default(),
            roles_query: String::new(),
            roles_search,
            roles_selected: None,
            role_detail: None,
            roles_status: "正在加载子智能体…".to_string(),
            roles_action_msg: None,
            tools: Vec::new(),
            tools_query: String::new(),
            tools_search,
            tools_selected: None,
            skills: Vec::new(),
            skill_stats: Vec::new(),
            skills_total_calls: 0,
            skills_query: String::new(),
            skills_search,
            skills_selected: None,
            skill_content: None,
            skill_files: Vec::new(),
            skill_open_file: None,
            skill_file_body: None,
            skills_status: "正在加载技能…".to_string(),
            sched_tasks: Vec::new(),
            sched_form_open: false,
            sched_editing: None,
            sched_enabled_form: true,
            sched_preset: 21600,
            sched_name,
            sched_custom_secs,
            sched_workspace,
            sched_prompt,
            sched_mode: SchedMode::Interval,
            sched_at,
            // 默认工作日（周一至周五）——最常用的定点组合
            sched_days: vec![1, 2, 3, 4, 5],
            sched_missed: SchedMissed::Skip,
            sched_grace,
            sched_status: String::new(),
            memories: Vec::new(),
            memories_status: "正在加载记忆…".to_string(),
            memory_selected: None,
            memory_selected_cat: None,
            memory_detail_open: false,
            insight_stats: None,
            usage_total: None,
            usage_grouped: Vec::new(),
            usage_series: Vec::new(),
            usage_days: 7,
            scheduler_running: false,
            scheduler_executing: None,
            sched_status_tasks: Vec::new(),
            insights_status: "正在加载洞察…".to_string(),
            approval_mode: String::new(),
            approval_auto: false,
            approval_timeout: 0,
            approval_max_pending: 0,
            approval_prompt_cmds: Vec::new(),
            approval_rules: Vec::new(),
            pending_confirmations: Vec::new(),
            confirmed_action_count: 0,
            approval_history: Vec::new(),
            approvals_page_status: "正在加载审批状态…".to_string(),
            kb_tab: 0,
            kb_path: String::new(),
            kb_entries: Vec::new(),
            kb_selected: None,
            kb_content: None,
            kb_status: "正在加载知识库…".to_string(),
            kb_ingest_path,
            kb_ingest_category,
            kb_ingest_results: Vec::new(),
            kb_browse_dir: String::new(),
            kb_browse_entries: Vec::new(),
            kb_browse_status: String::new(),
            kb_show_hidden: false,
            kb_pick_query: String::new(),
            kb_pick_search,
            kb_picked: Vec::new(),
            kb_search,
            kb_results: Vec::new(),
            picker_current: String::new(),
            picker_parent: None,
            picker_entries: Vec::new(),
            picker_status: String::new(),
            dialog: None,
            zoomed_image: None,
            composer_images: Vec::new(),
            inputs: Vec::new(),
            running_sessions: std::collections::HashSet::new(),
            applying_background: false,
            submit_sub: None,
            submit_for: None,
            subscribed_sessions: std::collections::HashSet::new(),
            events_connected: false,
            stream_epoch: 0,
            draft_restore_path: String::new(),
            parked: Vec::new(),
            // 启动时先给「新会话」槽（key = 空串）填上首屏消息 —— 分区后
            // 「当前会话的数据」也只从 `session_state` 读，不再有单字段副本
            session_state: {
                let mut map = std::collections::HashMap::new();
                map.insert(
                    String::new(),
                    SessionData {
                        messages,
                        message_total: total,
                        current_title: "选择左侧会话查看消息".to_string(),
                        ..Default::default()
                    },
                );
                map
            },
            empty_data: SessionData::default(),
            needs_setup: false,
            setup_dismissed: false,
            notices: Vec::new(),
            open_tabs: Vec::new(),
            new_session_workspace: None,
            dialog_input: None,
            msg_scrolled_up: scrolled_up.clone(),
            msg_list_state: new_msg_list_state(0, scrolled_up.clone(), px(0.)),
            older_btn_shown: std::cell::Cell::new(false),
            status: "正在连接后端…".to_string(),
            port,
            session_count: 0,
            current_session: None,
            input,
            streaming: false,
            turn_running: false,
            pending_composer_text: None,
            view: View::Chat,
            models: Vec::new(),
            settings_status: "正在加载模型列表…".to_string(),
            settings_error: false,
            settings_tab: SettingsTab::Models,
            raw_config: None,
            model_menu_open: false,
            thinking_menu_open: false,
            popover_trigger_pressed: false,
            ctx_compressing: false,
            usage_anim_epoch: 0,
            awaiting_snapshot: std::collections::HashSet::new(),
            clarify_inputs: Vec::new(),
            clarify_inputs_error: None,
            providers: Vec::new(),
            editing_provider: None,
            edit_endpoint: endpoint_input,
            edit_api_key: key_input,
            settings_editors: ClientApp::create_settings_editors(window, cx),
            settings_dirty: std::collections::HashMap::new(),
            settings_msg: String::new(),
            settings_msg_err: false,
            settings_edit_section: None,
            soul_editor: cx
                .new(|cx| TextareaState::new(window, cx).placeholder("智能体核心人设（Markdown）")),
            soul_default: String::new(),
            soul_loaded: false,
            soul_msg: String::new(),
            soul_msg_err: false,
            mcp_servers: Vec::new(),
            mcp_test: std::collections::HashMap::new(),
            mcp_msg: String::new(),
            mcp_msg_err: false,
            mcp_form_open: false,
            mcp_name: cx
                .new(|cx| InputState::new(window, cx).placeholder("名称（唯一，如 filesystem）")),
            mcp_command: cx
                .new(|cx| InputState::new(window, cx).placeholder("命令（如 npx / uvx / python）")),
            mcp_args: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("参数（空格分隔，如 -y @modelcontextprotocol/server-filesystem）")
            }),
            mcp_desc: cx.new(|cx| InputState::new(window, cx).placeholder("说明（可选）")),
            usage_group_by: "model",
            usage_msg: String::new(),
            health_info: None,
            health_msg: String::new(),
            executor_shell: None,
            executor_shell_msg: String::new(),
            models_msg: String::new(),
            models_msg_err: false,
            // 模型编辑器（新增 / 编辑共用）：输入框实体只建一次，打开时按目标预填
            model_editor: None,
            prefs_open: None,
            edit_model_name: cx
                .new(|cx| InputState::new(window, cx).placeholder("模型名（与上游一致）")),
            edit_model_ctx: cx.new(|cx| InputState::new(window, cx).placeholder("留空 = 自动")),
            edit_model_out: cx.new(|cx| InputState::new(window, cx).placeholder("留空 = 自动")),
            edit_model_input: cx.new(|cx| InputState::new(window, cx).placeholder("留空 = 自动")),
            edit_model_efforts: cx
                .new(|cx| InputState::new(window, cx).placeholder("如 low, high, max")),
            prov_form_open: false,
            prov_form_name: cx.new(|cx| {
                InputState::new(window, cx).placeholder("提供商名称（如 openai / ollama）")
            }),
            prov_form_endpoint: cx.new(|cx| {
                InputState::new(window, cx).placeholder("端点（可留空：命中预置时自动补齐）")
            }),
            prov_form_key: cx.new(|cx| InputState::new(window, cx).placeholder("密钥（可选）")),
            prov_form_model: cx
                .new(|cx| InputState::new(window, cx).placeholder("首个模型名（必填，如 gpt-4o）")),
            prov_form_caps: Vec::new(),
            delete_confirm: None,
            window_handle: window.window_handle(),
            last_screenshot: None,
        };
        // 回填自身弱引用：消息区折叠块的点击回调要用它 update 回 view
        if let Ok(mut g) = app_ref.lock() {
            *g = Some(cx.entity().downgrade());
        }
        // Enter 发送的订阅：挂到**当前**这个输入框实体上。
        // 必须在这里（而不是内联一句 `subscribe_in`）走同一个入口 —— 因为输入框
        // 是每会话一个实体，`restore_input` 换实体后要**重新**订阅（见方法文档）。
        app.bind_composer_submit(Some(&mut *window), cx);
        // 关闭按钮 → 藏到托盘（不是退出）。托盘「退出天演」会先 `begin_quit()`
        // 置位，这里的回调据此放行——否则用户永远关不掉这个程序。
        window.on_window_should_close(cx, |_window, _cx| {
            if tray::is_quitting() {
                true
            } else {
                tray::hide_main_window();
                false
            }
        });
        // 托盘菜单动作（主线程执行）：显隐窗口 / 退出。
        // 窗口操作走 `tray::*` 的 Win32 自由函数而不是 GPUI API —— 后者只有
        // minimize/activate，没有 hide（而托盘语义要求窗口从任务栏消失）。
        cx.spawn(async move |this, cx| {
            let mut tray_rx = tray_rx;
            while let Some(cmd) = tray_rx.recv().await {
                match cmd {
                    tray::TrayCommand::Show => tray::show_main_window(),
                    tray::TrayCommand::Quit => {
                        tray::begin_quit();
                        let _ = this.update(cx, |this, cx| {
                            let handle = this.window_handle;
                            let _ = handle.update(cx, |_, window, _cx| window.remove_window());
                        });
                        break;
                    }
                }
            }
        })
        .detach();
        // 统一事件常驻订阅（ADR-028）：订阅在窗口创建时建立，与「发送」解耦
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<EventStreamMsg>();
        spawn_event_reader(port, tx);
        // 事件消费：**按帧攒批 + 让出**。
        //
        // 为什么不能一条一条同步处理（实测定位）：`tokio::mpsc::recv()` 在通道非空时
        // **立即返回**，`await` 根本不让出 —— 于是一整批 delta 在**同一帧**里全部
        // append 完，界面只在最后重绘一次。表现就是用户报的「流式输出和打字机效果
        // 去哪了？现在变成了一轮一轮的输出」。
        //
        // 服务端是逐条发的（实测 `curl -N /api/v1/events` 抓一次回复：86 条
        // `chunk_type=answer`、2 条 message、2 条 turn_state），所以问题完全在
        // 客户端这一侧 —— 不要去改服务端节流。
        //
        // 现在的节奏：一次唤醒吃掉 ≤[`EVENT_BATCH_BUDGET`] 的事件，然后等
        // [`EVENT_FRAME_YIELD`] 再继续 —— 等效于浏览器「每个事件一个 task、
        // 帧间必渲染」，视觉上就是 60fps 打字机。
        cx.spawn(async move |this, cx| {
            // 单条事件 → 应用（批处理循环里复用；闭包不捕获环境）
            let apply = |this: &mut ClientApp, msg: EventStreamMsg, cx: &mut Context<ClientApp>| {
                match msg {
                    EventStreamMsg::Event(ev) => this.handle_event(&ev, cx),
                    EventStreamMsg::Connected => this.on_event_stream_connected(cx),
                    EventStreamMsg::Disconnected => this.on_event_stream_disconnected(cx),
                }
            };
            loop {
                let Some(first) = rx.recv().await else {
                    break;
                };
                if this.update(cx, |this, cx| apply(this, first, cx)).is_err() {
                    break;
                }
                let batch_start = std::time::Instant::now();
                let mut batch_count = 1usize;
                while batch_start.elapsed() < EVENT_BATCH_BUDGET {
                    let Ok(msg) = rx.try_recv() else {
                        break;
                    };
                    batch_count += 1;
                    if this.update(cx, |this, cx| apply(this, msg, cx)).is_err() {
                        return;
                    }
                }
                // 只在「一批攒得异常多」时记一行：正常情况 1~3 条/批（服务端逐条下发），
                // 一条一批时记日志反而会把日志文件刷满（实测一次回复 96 条批记录）。
                if batch_count > 8 {
                    tracing::info!(
                        "[事件] 一批 {batch_count} 条 / {:?}（消费落后于到达）",
                        batch_start.elapsed()
                    );
                }
                cx.background_executor().timer(EVENT_FRAME_YIELD).await;
            }
        })
        .detach();
        app.load_sessions(cx);
        app.load_models(cx);
        // 子智能体页数据预加载：等到切页时才拉会让用户先看到空白再「跳」出内容
        app.load_roles(cx);
        app.load_roles_stats(cx);
        // 后台任务面板轮询（3s，对齐 Tauri 版 `AgentTasksPanel.POLL_INTERVAL_MS`）。
        // 面板是观测面：只在有选中会话时拉，失败静默（`load_tasks` 内部处理）。
        cx.spawn(async move |this, cx| loop {
            sleep_secs(3).await;
            let alive = this.update(cx, |this, cx| {
                // 任务列表**无条件**轮询：左栏会话角标要按 `parent_session_id`
                // 聚合所有会话，未选中会话时也得更新；面板那三个只在有会话时拉。
                this.load_tasks(cx);
                // 顺手做过期提示清理（同一个 3s tick，不额外起定时器）
                this.expire_notices();
                if this.current_session.is_some() {
                    this.load_todos_goals(cx);
                    this.load_approvals(cx);
                }
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();
        app
    }

    /// 全局一级导航栏（64px 图标 rail）。
    ///
    /// 与 Tauri 版 `Sidebar.tsx` 同构：**固定宽度、不做展开/收起**——会话列表在会话页
    /// 左栏，不在 rail 里；rail 只放 11 个一级入口。未实现的入口点进去是占位页。
    pub(crate) fn render_rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut rail = div()
            .w(px(colors::RAIL_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .py_3()
            .bg(rgb(colors::BG_SECONDARY()))
            .border_r_1()
            .border_color(rgb(colors::BORDER()))
            // 品牌块（Tauri 版是「天」字方块）
            .child(
                div()
                    .w(px(36.))
                    .h(px(36.))
                    .mb_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_lg()
                    .bg(rgb(colors::BG_TERTIARY()))
                    .text_color(rgb(colors::ACCENT()))
                    .child("天"),
            );
        for (ix, entry) in NAV_ITEMS.iter().enumerate() {
            let (icon, _label, view) = *entry;
            let tint = if self.view == view {
                colors::ACCENT()
            } else {
                colors::TEXT_SECONDARY()
            };
            let mut item = div()
                .id(("nav", ix))
                .w(px(40.))
                .h(px(36.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .cursor_pointer()
                .text_sm();
            if self.view == view {
                item = item.bg(rgb(colors::BG_TERTIARY())).text_color(rgb(tint));
            } else {
                item = item.text_color(rgb(tint));
            }
            // Lucide SVG（stroke 用 currentColor → 由 text_color 上色，可随选中态换色）
            rail = rail.child(
                item.child(svg().path(icon.path()).size(px(18.)).text_color(rgb(tint)))
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        // 只走 `switch_view`：切页的加载口径只有这一处（见该方法文档）
                        this.switch_view(view, cx);
                    })),
            );
        }
        rail
    }

    pub(crate) fn switch_view(&mut self, view: View, cx: &mut Context<Self>) {
        self.view = view;
        self.load_view_data(view, cx);
        cx.notify();
    }

    /// 切页时的数据加载口径（**每个视图一次判定，别在别处再补一份**）。
    ///
    /// 历史 bug（本方法存在的理由）：左栏 `on_click` 曾经自己写了一份精简判断，
    /// 只给 `Roles` / `Workspace` 补拉；工具 / 技能 / 知识 / 记忆 / 洞察 / 审批 /
    /// 定时任务**从来没有触发过加载**（旁边注释里「数据已在启动时预加载」也不成立，
    /// 启动只拉会话与配置）—— 于是这些页面在真实点击路径上永远是空的，而自动化
    /// `/act` 的 `switch_view` 走的是另一条路：验得出来、人点不出来
    /// （ADR-052 D8 说的正是这个分叉）。
    ///
    /// 刷新口径统一为「每次进入都刷新」。`is_empty()` 守卫会让**学到的新东西看不见**
    /// （技能是演化产物、工具集随插件装配变化、记忆在会话结束后写入），而这批要修的
    /// 正是「看起来是空的」。刷新不会先空一帧 —— 旧数据留屏，新数据到了才替换。
    /// 唯一例外是文件树：每次重拉会丢展开态，只在空时拉。
    fn load_view_data(&mut self, view: View, cx: &mut Context<Self>) {
        match view {
            View::Chat => {}
            View::Settings => {
                self.load_models(cx);
                // 配置段：进设置页拉一次就够。字段引擎的只读态直接读它渲染，
                // 没有「回填进编辑器」这一步（编辑器只在进入编辑时灌种子，
                // 见 `start_settings_edit`）——旧版这条链上「窗口未就绪 → 回填失败 →
                // 标志位固化 → 整页 placeholder」的故障面已整个消失。
                if self.raw_config.is_none() {
                    self.load_config_summary(cx);
                }
            }
            View::Tools => self.load_tools(cx),
            View::Skills => self.load_skills(cx),
            View::Roles => {
                self.load_roles(cx);
                self.load_roles_stats(cx);
            }
            // 目录树每次重拉会丢失展开态，只在空时拉（工作区根 = 会话绑定目录）
            View::Workspace => {
                if self.data().ws_root.is_empty() {
                    self.load_workspace_tree(String::new(), cx);
                }
            }
            // 保留用户当前所在目录（不回根）：进入知识页不该把人踢回顶层
            View::Knowledge => {
                let path = self.kb_path.clone();
                self.load_kb_entries(path, cx);
            }
            View::Memory => self.load_memories(cx),
            View::Scheduled => self.load_sched_tasks(cx),
            View::Insights => self.load_insights(cx),
            View::Approval => self.load_approval_page(cx),
        }
    }

    /// 订阅一个会话（ADR-029）：`POST /events/subscribe` → 服务端把快照（历史 +
    /// cursor + 轮状态权威值）推进统一事件流，前端收到 `type=snapshot` 后 replace 窗口。
    ///
    /// `force` 绕过 resident 幂等：**重连之后必须强制重发** —— 服务端的「已订阅」
    /// 状态随连接一起消失，不重发就永远等不到快照，而快照正是断线丢事件后的唯一兜底
    /// （对齐 vite `onopen` 里那段强制 `doSubscribe`）。
    pub(crate) fn subscribe_session(&mut self, sid: String, force: bool, cx: &mut Context<Self>) {
        if !force && self.subscribed_sessions.contains(&sid) {
            return;
        }
        self.subscribed_sessions.insert(sid.clone());
        let port = self.port;
        let sid_on_fail = sid.clone();
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/events/subscribe");
            let body = serde_json::json!({ "session_id": sid });
            if let Err(e) = post_json(url, body).await {
                println!("[事件] 订阅 {sid} 失败（打开会话时会重试）：{e}");
                // 失败**必须把 id 从集合里撤掉**：resident 幂等会挡掉后续所有
                // `subscribe_session(sid, force=false)`，于是这个会话**永远**收不到
                // 快照（而快照是断线丢事件后的唯一兜底）。
                // 实测场景：新会话首轮发送时订阅 —— 会话还没落库，服务端 404；
                // 早先把 id 留在集合里，结果该会话此后一直没有快照。
                let _ = this.update(cx, |this, _cx| {
                    this.subscribed_sessions.remove(&sid_on_fail);
                });
            }
        })
        .detach();
    }

    /// 事件流（重新）连上了：**重放所有已打开会话的订阅**（对齐 vite `onopen`）。
    ///
    /// 服务端每收到一次订阅就推一帧快照；重连后的这批快照会把各个会话的窗口
    /// replace 成数据库里的权威内容 —— 断线期间丢掉的增量由此收敛，
    /// 不需要用户重启应用。
    pub(crate) fn on_event_stream_connected(&mut self, cx: &mut Context<Self>) {
        let was_connected = self.events_connected;
        self.events_connected = true;
        // 代际 +1：**每一次**连上都算新一代（首连也算，无所谓），因为「断过又连上」
        // 与「一直连着」在代际值上必须区分得开 —— 断线期间丢了哪些增量无从得知，
        // 所有旧快照一律作废（切回时走重新拉取，见 `RestoreOutcome::Stale`）。
        self.stream_epoch = self.stream_epoch.wrapping_add(1);
        let subs: Vec<String> = self.subscribed_sessions.iter().cloned().collect();
        let n = subs.len();
        for sid in subs {
            self.subscribe_session(sid, true, cx);
        }
        println!(
            "[事件] {}（重放 {n} 个会话订阅）",
            if was_connected {
                "已重连"
            } else {
                "已连接"
            }
        );
        cx.notify();
    }

    /// 事件流断开（进入重连退避）：标记断线态并提示用户。
    pub(crate) fn on_event_stream_disconnected(&mut self, cx: &mut Context<Self>) {
        if self.events_connected {
            self.events_connected = false;
            self.push_notice(
                "与服务端的连接断开，正在重连…（内容不会丢，恢复后会自动对齐）",
                true,
            );
        }
        cx.notify();
    }

    /// 把 `artifacts` JSON 解析成 `(anchor → files, workdir)`。
    ///
    /// 分页响应与快照帧的字段形状一致，两处共用这一份解析（少一处漂移）。
    fn parse_artifacts_json(
        items: &[serde_json::Value],
    ) -> (
        std::collections::HashMap<String, Vec<crate::types::ArtifactRow>>,
        Option<String>,
    ) {
        let mut map = std::collections::HashMap::new();
        let mut workdir: Option<String> = None;
        for item in items {
            let anchor = item
                .get("anchor_message_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if anchor.is_empty() {
                continue;
            }
            let files: Vec<crate::types::ArtifactRow> = item
                .get("files")
                .and_then(|f| f.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(crate::types::ArtifactRow::from_json)
                        .collect()
                })
                .unwrap_or_default();
            if files.is_empty() {
                continue;
            }
            if let Some(wd) = item.get("workdir").and_then(|v| v.as_str()) {
                workdir = Some(wd.to_string());
            }
            map.insert(anchor.to_string(), files);
        }
        (map, workdir)
    }

    /// 用一段 `artifacts` JSON **替换**当前会话的产出物表。
    ///
    /// 空数组直接返回：上滚分页返回空是常态（只有含链尾的那一页才算），清空会让
    /// 已显示的块凭空消失；会话切换的清空由 `reset_view_state` / park 负责。
    fn apply_artifacts_json(&mut self, items: &[serde_json::Value]) {
        if items.is_empty() {
            return;
        }
        let (map, workdir) = Self::parse_artifacts_json(items);
        if map.is_empty() {
            return;
        }
        self.data_mut().turn_artifacts = Rc::new(map);
        if workdir.is_some() {
            self.data_mut().artifacts_workdir = workdir;
        }
    }

    /// 处理订阅快照帧（`type=snapshot`，ADR-029）：replace 窗口 + 轮状态权威值。
    ///
    /// 三条口径（对齐 vite `applySnapshot`）：
    /// 1. **流式中不 replace**：那一轮增量还在长，覆盖会把占位消息冲掉；此时只校正
    ///    分页元信息与轮状态。
    /// 2. 非流式 → 整表 replace，并重建 `GpuiListState`（条数变了不重建会越界）。
    /// 3. 快照的 `turn.state` 是**权威轮状态**（ADR-045）：断线/丢事件后靠它校正
    ///    「永久 running」（否则按钮常驻「停止」、Enter 被禁发）。
    ///
    /// 非当前会话的快照帧同样处理：写回它自己那份 `parked` 快照（per-session store），
    /// 并把那份列表状态作废（条数变了，切回时重建）。
    fn apply_snapshot(&mut self, ev: &serde_json::Value, cx: &mut Context<Self>) {
        let Some(sid) = ev
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
        else {
            return;
        };
        let rows: Vec<MsgRow> = ev
            .get("messages")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().map(parse_msg_row).collect())
            .unwrap_or_default();
        let has_more = ev
            .get("has_more")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let next_before = ev.get("next_before_seq").and_then(|v| v.as_i64());
        let running = ev
            .get("turn")
            .and_then(|t| t.get("state"))
            .and_then(|v| v.as_str())
            == Some("running");
        let n = rows.len();
        // 挂起追问（快照自带「这个会话在等什么」）：`null`/缺失 = 没有在等回答。
        //
        // 为什么必须在快照里做：追问此前只由流式 `tool_call` 事件带出，事件一旦错过
        // （会话从没打开过 / 断线重连 / 应用重启），卡片就永远不出现，而服务端那一轮
        // 会一直挂着等回答（用户侧表现：任务凭空停住）。快照是「打开 / 切回 / 重连」
        // 唯一的一次对齐机会。
        let pending_questions: Option<Vec<(String, Vec<String>)>> = ev
            .get("clarification")
            .filter(|v| !v.is_null())
            .map(parse_ask_user)
            .filter(|qs| !qs.is_empty());

        // 产物与消息窗口同源：快照帧带本页各轮的产出物，是首屏的**唯一**来源
        // （分页响应经常被 `load_messages_with` 的 epoch 判据整页作废）。
        let artifacts_json: Vec<serde_json::Value> = ev
            .get("artifacts")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        // 轮状态是**会话级全局**事实（与 `handle_event` 里 `turn_state` 的记账同口径）：
        // 快照帧带的是权威值，不管是不是当前会话都要落到 `running_sessions`。
        // 漏了这一步的后果：别的会话在跑这件事只活在他自己那份 `parked` 快照里，
        // 左栏的活跃绿点/问号点不亮（当年报的是「顶部没有活跃提示」，顶部栏已删）。
        if running {
            self.running_sessions.insert(sid.clone());
        } else {
            self.running_sessions.remove(&sid);
        }
        // 服务端权威轮状态（与 `streaming` 并联进按钮判定，见 `ClientApp::busy`）
        if self.current_session.as_deref() == Some(sid.as_str()) {
            let was_running = self.turn_running;
            self.turn_running = running;
            // 回合**结束**（running → idle）是左栏时间线唯一可靠的刷新点。
            //
            // 为什么必须在这里：`session_rows` 的排序与副行时间都取自
            // `sessions_data[i].updated_at`，而那份数据**只在 `load_sessions()`
            // 时整体替换**（启动 / 切归档视图 / 增删改）。回合结束不刷新的话，
            // 刚聊过的会话会一直显示上次拉列表时的时间（用户实测：当前会话
            // 刚沟通完，左栏仍写「1 天前」），排序也不会把它顶到最上面。
            //
            // 为什么选这个时刻而不是每条消息：服务端 `updated_at` 随回合收尾
            // 才算定稿（首条消息还会**创建**会话记录与标题），逐条刷新既浪费
            // 又拿不到最终值。一次 `GET /sessions` 在服务端是 0.2ms（走
            // `seq DESC LIMIT 1` 的早期终止），代价可以忽略。
            if was_running && !running {
                self.load_sessions(cx);
            }
        }

        if self.current_session.as_deref() == Some(sid.as_str()) {
            // replace 判据：**有在飞的增量要保护** 才不 replace。
            //
            // 「有在飞」= 本地认为在跑（`streaming` / `running_sessions`）**且**
            // `messages` 非空（占位 + 增量真的在列表里）。
            //
            // 早先只判「本地认为在跑」：`turn_state(idle)` 事件一丢，`running_sessions`
            // 就永远残留 → 快照永远不 replace → 界面停在 `open_session` 刚清空的
            // 空白状态（只有 `has_more_history` / 游标被更新，于是「加载更早」按钮
            // 还在）—— 用户实测「进会话完全是空的，点加载更早才出现」正是这条。
            // 追问卡片：**不受 `protect_inflight` 影响** —— 流式中打开会话正是最需要它的
            // 场景（那一轮挂着等回答，界面却没卡片就是这里漏的）。
            match &pending_questions {
                Some(qs) => {
                    if self.data().clarification.as_ref() != Some(qs) {
                        // 走唯一入口（按 `sid` 落到这个会话自己的槽；这里 `sid`
                        // 就是当前会话，分支入口已判过）
                        self.set_clarification(&sid, Some(qs.clone()));
                        self.ensure_clarify_inputs(None, cx);
                        println!("[事件] 快照带回挂起追问 {sid}：{} 个问题", qs.len());
                    }
                }
                None => {
                    if self.data().clarification.is_some() {
                        // 服务端没有在等回答（已提交 / 已取消）→ 卡片不该留着
                        self.set_clarification(&sid, None);
                        self.clarify_inputs.clear();
                    }
                }
            }
            // 列表空着（`item_count == 0`）时「保护正在展示的流式内容」没有意义：
            // 屏幕上本来就没有任何内容可保护，而保护分支会一直跳过 splice —— 列表
            // 就永远停在 0 项。这个状态确实会被制造出来：`open_session` 的 Miss 分支
            // 会把 `msg_list_state` 换成 0 项列表（重复点击同一会话的旧路径就是这么
            // 触发的，用户实测「点两下会话 → 空白，点输入框又恢复」）。宁可让这条
            // 快照帧重建列表，也不要把「保护」用在一个空列表上。
            let protect_inflight = (self.busy() || self.running_sessions.contains(&sid))
                && !self.data().messages.is_empty()
                && self.msg_list_state.item_count() > 0;
            if !protect_inflight {
                // **保留阅读位置**：快照会把窗口整表替换，但用户可能正滚在历史里。
                //
                // 早先这里无条件 `scroll_to_end()` —— 于是 `open_session` 刚用
                // `restore_view_state` 恢复好的位置，被紧随其后的订阅快照帧一脚踢回底部。
                // 打开会话时 `subscribe_session` 必然发一次订阅，服务端随即推快照，
                // 所以这个覆盖是**每次打开都发生**的（用户实测：点了两次都跳到底部）。
                //
                // 判据用「滚离意图」而不是「位置靠上」：用户没滚过就该贴底看最新，
                // 滚过就必须原处不动 —— 与 dyad 那条 follow-intent 同口径。
                let keep = if !self.follows_tail() {
                    let a = self.msg_list_state.logical_scroll_top();
                    self.data()
                        .messages
                        .get(a.item_ix)
                        .map(|m| (m.seq, a.offset_in_item))
                        .filter(|(s, _)| *s > 0)
                } else {
                    None
                };
                self.data_mut().messages = Rc::new(rows);
                // ⚠️ 这里**不能重建** `ListState`。
                //
                // 早先的写法是「new_msg_list_state(...) 再按 seq scroll_to 找回位置」。
                // 新建实例的 `set_follow_mode(Tail)` 会把位置设成 `(count, 0)` —— 而
                // 服务端每推一帧快照就走一次，于是位置在 `(count,0)` 与找回值之间反复
                // 跳；日志里每次 `scroll_to` 的 `prev` 都是 `(151, 0.0)`、请求值却各不
                // 相同，就是这个循环的签名（用户实测：上下跳动）。
                //
                // 改为只对齐条数：`splice` 在末尾追加/截断，已有项的测量缓存与当前
                // `logical_scroll_top` 都保留（`splice` 会自动把 item_ix 跟着挪），
                // 位置完全不动 —— 快照帧于是变成一次「无感刷新」。
                let n = self.data().messages.len();
                let old_items = self.msg_list_state.item_count();
                // 只有条数真的变了才动列表状态：快照帧绝大多数时候条数不变，
                // 那时什么都不该做（每帧全量测量 151 项会把滚动拖卡）。
                if n != old_items {
                    if n > old_items {
                        self.msg_list_state
                            .splice(old_items..old_items, n - old_items);
                    } else {
                        self.msg_list_state.splice(n..old_items, 0);
                    }
                    // 不给新项补高度估值（见 `new_msg_list_state` 的「刻意不做」1–3）：
                    // 估值会让 `summary().height` 在「估值 / 真值」之间来回跳，而
                    // `scroll()` 的 `scroll_max` 与布局的 `rendered_height` 是两次独立
                    // 计算 —— 两次不一致就是用户看到的「跳跃」。跨未测量项的误差由
                    // `scroll()` 的逐项行走 patch 兜住（局限在一条之内）。
                }
                // 位置：只有「用户本来滚在历史里」且锚点还能找到、并且确实与当前值
                // 不同时才动它。在底部（`keep` 为 None）就交给跟随，一句都不必写。
                if let Some((seq, off)) = keep {
                    if let Some(ix) = self.data().messages.iter().position(|m| m.seq == seq) {
                        let cur = self.msg_list_state.logical_scroll_top();
                        let same =
                            cur.item_ix == ix && f32::from(cur.offset_in_item) == f32::from(off);
                        if !same {
                            self.msg_list_state.scroll_to(gpui_kit::ListOffset {
                                item_ix: ix,
                                offset_in_item: off,
                            });
                        }
                    }
                }
                self.data_mut().message_total = self.data().messages.len();
                // 世代号 +1：让**在飞的** `load_messages` 结果作废（见 `messages_epoch`）
                self.data_mut().messages_epoch = self.data().messages_epoch.wrapping_add(1);
            }
            // 分页元信息**只跟着「窗口真被替换」走**（判据见 `paging_after_snapshot`）。
            //
            // 流式中窗口被保护、消息没换，而这两个字段描述的是本地那个**已上滚扩展
            // 过**的窗口；用快照窗口（恒为最近 `SNAPSHOT_PAGE` 条）的值覆盖它，会出现
            // 「已经翻到会话第一条，一帧快照就把『还有更早』打回来」——用户实测：
            // 到底之后「加载更早」按钮反复闪。
            let (oldest, more) = paging_after_snapshot(
                !protect_inflight,
                (self.data().oldest_seq, self.data().has_more_history),
                (next_before, has_more),
            );
            self.data_mut().oldest_seq = oldest;
            self.data_mut().has_more_history = more;
            // 服务端权威进 `turn_running`；本地 `streaming` 只在**内容被替换**时
            // 跟着落（替换说明服务端认为这轮已结束、且拿到了权威内容）。
            self.turn_running = running;
            if !protect_inflight {
                self.streaming = false;
            }
            println!(
                "[事件] 快照 {sid}：{n} 条（replace={} running={running}）",
                !protect_inflight
            );
            // 快照帧是**权威对齐点**：顺带把底部统计行（会话累计 + 最近一次请求
            // 性能）回填一次。
            //
            // 为什么必须在这里补：`open_session` 之外没有任何回填点，而启动恢复 /
            // 断线重连走的正是这条快照路径 —— 用户实测「刚启动底部什么都没有，
            // 要等到某一轮结束才出现」。一次快照一次 GET，代价可忽略。
            self.load_session_usage(cx);
            // 首开等待解除（Y：Miss 分支的首屏靠这一帧）
            self.awaiting_snapshot.remove(&sid);
            self.apply_artifacts_json(&artifacts_json);
        } else if let Some(pos) = self
            .parked
            .iter()
            .position(|(k, _)| k.as_deref() == Some(sid.as_str()))
        {
            let (key, mut snap) = self.parked.remove(pos);
            // 数据（消息 / 条数 / 游标 / has_more）写它**自己的槽**；快照只留视图侧
            {
                let n = rows.len();
                let d = self.data_mut_of(&sid);
                d.messages = Rc::new(rows);
                d.message_total = n;
                d.oldest_seq = next_before;
                d.has_more_history = has_more;
            }
            // 内容刚被服务端权威窗口整表替换 → 这份快照对**当前这一代**事件流是完整的，
            // 记上代际让切回直接命中投影（否则断线重连后每个后台会话都被判 `Stale`
            // 白拉一次，而这批快照正是重连时 `on_event_stream_connected` 强制重放产生的）。
            snap.epoch = self.stream_epoch;
            // 后台会话的产物写它**自己的**数据槽（不再写快照：产物是服务端事实，
            // 分区后按会话 id 存，切回直接读）
            if !artifacts_json.is_empty() {
                let (map, wd) = Self::parse_artifacts_json(&artifacts_json);
                if !map.is_empty() {
                    let d = self.data_mut_of(&sid);
                    d.turn_artifacts = Rc::new(map);
                    if wd.is_some() {
                        d.artifacts_workdir = wd;
                    }
                }
            }
            // 追问态写该会话**自己的数据槽**（不再写快照：分区后按会话 id 存，
            // 切回直接读，不必等 restore 搬）
            self.set_clarification(&sid, pending_questions.clone());
            // 条数变了 → 那份列表状态作废（切回 restore 时重建，避免 item_count 越界）
            snap.msg_list_state = None;
            self.parked.insert(pos, (key, snap));
            println!("[事件] 快照 {sid}（后台会话）：{n} 条");
        } else {
            // 没打开过的会话：不常驻（切回时由 load_messages 拉一页）
            return;
        }
        cx.notify();
    }

    /// 处理一条统一事件。
    ///
    /// 只认 `type=chat_stream`（子代理事件的 `session_id` 是 `task_id`，属于任务面板，
    /// 后续接入）。`chunk_type` 语义见 `docs/architecture/event-protocol.md` §4。
    ///
    /// **两种落点**（对齐 vite 的 per-session store，这是"切走再切回"整套问题的根）：
    /// - 事件的 `session_id` == 当前会话 → 走 [`Self::apply_stream_event`] 并刷新界面；
    /// - 否则 → 走 [`Self::apply_event_offline`]，写回**它自己**那份快照消息。
    ///
    /// 早先第二种情况是直接 `return` 丢弃，于是切走期间的增量没有落点，切回只能整页
    /// 重拉 —— 重拉会丢上滚加载过的更早历史、丢滚动位置，还会把未落库的 assistant
    /// 占位删掉（流结束的权威消息要求"最后一条是 assistant"才落地，于是那轮内容
    /// 永远无处落地）。用户实测的两条现象（内容只剩思考块 / 历史没了）都源于此。
    pub(crate) fn handle_event(&mut self, ev: &serde_json::Value, cx: &mut Context<Self>) {
        match ev.get("type").and_then(|v| v.as_str()) {
            Some("chat_stream") => {}
            // 订阅快照（ADR-029）：打开/重连时的**权威兜底** → replace 窗口。
            // 早先这里一句 `!= Some("chat_stream") → return` 把快照帧直接丢掉，
            // 所以即使服务端推了快照也不会生效（更早的问题是根本不订阅）。
            Some("snapshot") => {
                self.apply_snapshot(ev, cx);
                return;
            }
            // 轮末产出物（本轮工作区净变更）：独立事件类型，自带 `files` 数组、无需
            // 归约，收到即挂到该轮末条消息下方。历史轮由分页响应补（见 `load_messages`）。
            Some("turn_artifacts") => {
                self.apply_turn_artifacts(ev, cx);
                return;
            }
            // 任务状态 / 命令输出等：任务面板另有 3s 轮询兜底，这里不接
            _ => return,
        }
        let sid = ev
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        // 轮状态是**会话级全局**事实：即使不是当前会话也要记账，否则「切走时
        // 轮还在跑、切回后按钮却回到发送」——按钮态不能只活在当前会话的渲染里。
        // 这里只维护集合（不刷新界面），当前会话的渲染仍走 `apply_stream_event`。
        if ev.get("chunk_type").and_then(|v| v.as_str()) == Some("turn_state") {
            let running = ev
                .get("turn_state")
                .and_then(|t| t.get("state"))
                .and_then(|v| v.as_str())
                == Some("running");
            if running {
                self.running_sessions.insert(sid.clone());
            } else {
                self.running_sessions.remove(&sid);
            }
        }
        if self.current_session.as_deref() != Some(sid.as_str()) {
            self.apply_event_offline(&sid, ev, cx);
            return;
        }
        self.apply_stream_event(ev, &sid, cx);
        // 单点对齐列表元素数（见 `sync_list_count`）。
        //
        // 流式路径会**反复 push 新消息**（一轮多步，每步一条 assistant，ADR-002），
        // 而 `ListState` 的 `item_count` 只在构造 / `reset` / `splice` 时变。只要有一条
        // 路径漏了同步，后续 `remeasure_items` 就作用在越界索引上 —— **新内容留在
        // 数据里、界面上渲染不出来**。用户实测现象：「输出完了又丢数据，新输入一条
        // 消息之后就恢复正常」（发送路径会 `reset()`，所以一输入就"好了"）。
        self.sync_list_count();
        cx.notify();
    }
    /// 让 `ListState` 的元素数与 `messages.len()` 对齐。
    ///
    /// 用 `splice` 而不是 `reset`：前者**保持滚动位置**（`54b04c6` 那条「流式上滚
    /// 被拖回」的教训 —— `reset()` 会清掉滚动锚点），后者只在整表替换时用。
    fn sync_list_count(&mut self) {
        let want = self.data().messages.len();
        let have = self.msg_list_state.item_count();
        if want > have {
            // 末尾新增：把「尾后」的空区间替换成新增的项
            self.splice_list(have..have, want - have);
        } else if want < have {
            // 变少（裁头/替换）：把尾部多出来的删掉，保留前 want 项
            self.splice_list(want..have, 0);
        }
    }

    /// 在列表里替换一段区间，并**重测新末行与它前面的那一项**。
    ///
    /// 为什么必须重测：行高不是均匀的 —— 行与行之间有时间戳、留白、`is_continuation`
    /// 的压紧差异，**末行**又是特例（没有下间距 / 时间戳落点不同）。追加一条消息后，
    /// 原来那条末行的身份翻转成「中间行」，它的真实高度随之变化，而测量缓存里仍是
    /// 旧值；布局拿缓存算累计高度，位置就会偏，`summary().height` 也跟着变小 ——
    /// 「内容突然跳一下」正是这一步的签名。
    ///
    /// 口径与官方 `gpui_component::message_scroller::MessageScrollerState::splice`
    /// 一致（原文注释：the default row wrapper pads every row except the last, so a
    /// row whose "last" status may have flipped carries a stale measured height。
    /// 它随后 remeasure 新末行 + 相邻那一项）。
    ///
    /// 我们此前两处 `splice`（`push_assistant_row` / `sync_list_count`）都没有这一步。
    /// 而流式一轮多步时**每一步都会新开一条 assistant 消息**（ADR-002），
    /// 「末行身份翻转」于是每隔几秒就发生一次 —— 与用户报的「流式输出时跳」同频。
    fn splice_list(&mut self, old_range: std::ops::Range<usize>, count: usize) {
        let have = self.msg_list_state.item_count();
        if old_range.start > old_range.end || old_range.end > have {
            return;
        }
        let neighbor = old_range.start.checked_sub(1);
        self.msg_list_state.splice(old_range, count);
        if let Some(last) = self.msg_list_state.item_count().checked_sub(1) {
            self.msg_list_state.remeasure_items(last..last + 1);
            if let Some(nb) = neighbor.filter(|nb| *nb != last) {
                self.msg_list_state.remeasure_items(nb..nb + 1);
            }
        }
    }

    /// 记一轮产出物（`turn_artifacts` 事件）。
    ///
    /// 当前会话直接写自己的表；别的会话写进它 park 着的快照（与 `apply_event_offline`
    /// 同一份 per-session 归属），切回时随快照恢复。没 park 过的会话忽略：它切回时
    /// 由分页响应的 `artifacts` 重算补齐。
    fn apply_turn_artifacts(&mut self, ev: &serde_json::Value, cx: &mut Context<Self>) {
        let sid = ev
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let anchor = ev
            .get("anchor_message_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if sid.is_empty() || anchor.is_empty() {
            return;
        }
        let files: Vec<crate::types::ArtifactRow> = ev
            .get("files")
            .and_then(|f| f.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(crate::types::ArtifactRow::from_json)
                    .collect()
            })
            .unwrap_or_default();
        if files.is_empty() {
            return;
        }
        let workdir = ev
            .get("workdir")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        // 数据只有一条写路径：写**事件所属会话**的槽（当前会话也一样），不再分
        // 「写当前 / 写快照」两套 —— 分区改造前这里是 if/else 双写，漏一处就串台。
        {
            let d = self.data_mut_of(sid);
            // `Rc::make_mut`：只在别处还持有整表时才复制一份，否则原地插
            Rc::make_mut(&mut d.turn_artifacts).insert(anchor.to_string(), files);
            if workdir.is_some() {
                d.artifacts_workdir = workdir;
            }
        }
        // 视图侧动作只作用于当前会话（块高度重测 / 列表条数）。
        if self.current_session.as_deref() != Some(sid) {
            return;
        }
        // 块改变了该轮末条消息的高度。不重测的话列表仍按旧高度布局：块被画在
        // 「预留高度」之外，表现为正文与块之间凭空多出一段空白，且块里的元信息
        // 与按钮要等下一次重绘才补齐（用户实测的「间距过大」「元素后到」）。
        if let Some(ix) = self.turn_end_ix(anchor) {
            self.msg_list_state.remeasure_items(ix..ix + 1);
        }
        self.sync_list_count();
        cx.notify();
    }

    /// 某轮锚点对应的「该轮末条消息」索引（产出物块挂在那一项下面）。
    ///
    /// 判据与 `chat::artifact_files_for` 一致：从锚点那条 user 起，直到下一条 user
    /// 之前。块的增删改变这一项的高度，重测必须精确到它：整列 `remeasure` 会把
    /// 已经滚过去的项全部丢掉测量缓存，长会话里能看见滚动位置跳动。
    fn turn_end_ix(&self, anchor: &str) -> Option<usize> {
        let items = &self.data().messages;
        let start = items.iter().position(|m| m.id == anchor)?;
        let mut last = start;
        for i in (start + 1)..items.len() {
            if items[i].role == "user" {
                break;
            }
            last = i;
        }
        Some(last)
    }

    /// 把一条事件写到**非当前会话**的数据槽上。
    ///
    /// 分区之后这里不再需要「把该会话状态换到 `self` 上、跑完再换回」——那是数据
    /// 只有一份时的权宜（历史上还为此踩过「两个会话各拿到对方的游标」的坑）。
    /// 现在 `apply_stream_event` 自己按 `sid` 写，`applying_background` 只负责关掉视图副作用。
    ///
    /// 没有数据槽的会话（从没打开过）直接忽略：它的消息在切回时由 `load_messages` 拉，
    /// 不需要为了它常驻内存。
    fn apply_event_offline(&mut self, sid: &str, ev: &serde_json::Value, cx: &mut Context<Self>) {
        if !self.session_state.contains_key(sid) {
            return;
        }
        self.applying_background = true;
        self.apply_stream_event(ev, sid, cx);
        self.applying_background = false;
    }

    /// 把一条事件应用到「当前正在处理的那个会话」的消息上。
    ///
    /// `applying_background` 为真时（[`Self::apply_event_offline`] 调用）跳过所有 UI 副作用。
    fn apply_stream_event(&mut self, ev: &serde_json::Value, sid: &str, cx: &mut Context<Self>) {
        match ev
            .get("chunk_type")
            .and_then(|v| v.as_str())
            .unwrap_or("answer")
        {
            "answer" => {
                let delta = ev.get("delta").and_then(|v| v.as_str()).unwrap_or_default();
                // 空 delta 帧（取消收尾 / provider 的空块）**不能**新开行：那会凭空
                // 多出一条空消息，随后被权威消息填成与上一行重复的工具卡（用户实测：
                // 点「停止」后出现两份「思考过程 + 执行命令」）。usage 仍要处理，
                // 所以这里只跳过「开新步 + 追加正文」两件事。
                if !delta.is_empty() {
                    // 工具步收尾后的第一段正文 = 新的一步（新消息），与库里「每步一条」对齐
                    self.start_new_step_after_tools(sid);
                    self.append_delta(sid, delta);
                }
                // 上下文占用（`ContextRing` 的数据源）：usage 随 answer 块下发。
                // 分子取 `prompt_tokens`（本轮上下文）——`total_tokens` 含输出，
                // 当占用会偏高；分母优先用模型声明的窗口，这里只记流式兜底值。
                // 离线应用（别的会话）时跳过：上下文环属于**当前会话**这一个视图。
                if let Some(u) = ev.get("usage").filter(|_| !self.applying_background) {
                    let prompt = u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                    if prompt > 0 {
                        self.data_mut().ctx_live = Some(MsgUsage {
                            prompt_tokens: prompt,
                            completion_tokens: u
                                .get("completion_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            cache_read: u.get("cache_read").and_then(|v| v.as_u64()).unwrap_or(0),
                        });
                    }
                    if let Some(win) = u.get("context_window").and_then(|v| v.as_u64()) {
                        self.data_mut().ctx_window_live = win;
                    }
                }
            }
            // 思考增量：取 **`thinking` 字段**（不是 `delta`）——vite
            // `chat-slice.appendThinking` 同口径：思考与正文分两个字段下发、分开渲染。
            //
            // 这行曾经是 `"thought" => {}`（注释「待独立渲染区」），于是流式期间
            // 完全看不到思考过程，只能在流结束后靠 `text` 里的 Markdown 引用块近似
            // ——那条路会踩 lazy continuation（见 `segments_body_text` 的注释）。
            "thought" => {
                let delta = ev
                    .get("thinking")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                // 上一步已产出内容（正文 / 工具都出结果）→ 这是新一步的思考，新开消息
                self.start_new_step(sid);
                self.append_thinking_delta(sid, delta);
            }
            "tool_call" => {
                // 结构化工具卡（对齐 vite `appendToolCalls`）：**不再**把工具调用塞成正文
                // 文本——那样没有参数/结果/耗时，而且会和正文混在同一个 Markdown 段里。
                let Some(tc) = ev.get("tool_call") else {
                    return;
                };
                let name = tc
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("工具")
                    .to_string();
                self.start_new_step_after_tools(sid);
                self.append_tool_call(
                    sid,
                    tc.get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    name.clone(),
                    tc.get("arguments")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    tc.get("presentation")
                        .and_then(|v| v.as_str())
                        .unwrap_or("generic")
                        .to_string(),
                );
                // ask_user 是**同步工具**：工具执行挂起等回答，输入区要被追问接管
                if name == "ask_user" {
                    if let Some(args) = ev.get("tool_call").and_then(|v| v.get("arguments")) {
                        let parsed = match args.as_str() {
                            Some(s) => serde_json::from_str::<serde_json::Value>(s)
                                .unwrap_or(serde_json::Value::Null),
                            None => args.clone(),
                        };
                        let questions = parse_ask_user(&parsed);
                        if !questions.is_empty() {
                            // 写**事件所属会话**（`sid`）的槽。早先这里写的是当前会话
                            // （`data_mut()`）：别的会话的 `ask_user` 会把卡片显示在
                            // 当前会话上，而用户对着它提交的答案送给了错误的会话
                            // （服务端 `no_pending`），真正挂着的那一轮永远等不到回答。
                            self.set_clarification(sid, Some(questions));
                            // 编辑框实体是**当前会话的视图态**：后台会话的事件不碰它
                            // （切回那个会话时由 `open_session` 的
                            // `ensure_clarify_inputs` 按它自己的问题数重建）。
                            if !self.applying_background {
                                self.ensure_clarify_inputs(None, cx);
                            }
                        }
                    }
                }
            }
            "observation" => {
                // 工具执行结果：按 `tool_call_id` 回填调用卡片（耗时 / 成败 / 结果内容）。
                // 早期这里是空实现 —— 流式期与流结束后都看不到工具结果，只能等历史重载。
                if let Some(tr) = ev.get("tool_result") {
                    let id = tr
                        .get("tool_call_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    if !id.is_empty() {
                        self.apply_tool_result(
                            sid,
                            id,
                            tr.get("duration_ms").and_then(|v| v.as_i64()).unwrap_or(-1),
                            tr.get("success").and_then(|v| v.as_bool()).unwrap_or(true),
                            tr.get("error")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            tr.get("content")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                        );
                    }
                }
            }
            // 消息边界：流末尾的 assistant 完整消息（含工具段）为权威全文，替换占位
            "message" => {
                if let Some(msg) = ev.get("message") {
                    let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or_default();
                    let is_marker = msg
                        .get("compression_marker")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    match classify_boundary_message(role, is_marker) {
                        BoundaryMessageAction::ReplaceAssistant => {
                            self.apply_authoritative_message(sid, msg)
                        }
                        // 早先这里只处理 assistant，其余一律丢弃 —— 于是后端「落库即
                        // 推送」（ADR-028 门控 `System || compression_marker`）推出的
                        // 压缩点和后台任务完成通知，在界面上一律没有。用户实测：
                        // 「上下文占比从 58% 掉到 2%，一个压缩点都没显示」。
                        BoundaryMessageAction::AppendBoundary => {
                            self.append_boundary_message(sid, msg)
                        }
                        BoundaryMessageAction::Ignore => {}
                    }
                }
            }
            "error" => {
                let msg = ev
                    .get("delta")
                    .and_then(|v| v.as_str())
                    .unwrap_or("未知错误");
                if !self.applying_background {
                    // 离线（别的会话）时不动当前会话的轮状态与提示条
                    self.streaming = false;
                    self.turn_running = false;
                    // 流式错误必须进 toast：否则下一次轮询写状态行就把它盖掉了
                    self.set_error(format!("出错：{msg}"));
                }
                self.append_delta(sid, &format!("\n\n> ⚠️ {msg}\n"));
            }
            // ADR-031：用户消息落库确认 —— 把服务端真实 id 补到本地那条乐观行上。
            // 这个 chunk_type 早先没处理（落进 `_ => {}`），于是用户消息的 id 永远
            // 是空，`msg.rs` 里「仅已落库消息才给回退入口」的判断一直为假：
            // 发完消息想「回退到此」得重开会话才行。
            "user_message_id" => {
                let real = ev
                    .get("message_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if !real.is_empty() {
                    // 按**事件所属会话**写：早先读写的都是当前会话槽，于是别的会话的
                    // 落库确认会把真实 id 打到当前会话末尾那条空 id 的 user 行上
                    // （串台；随后「回退到此」会对着错的 id 发请求）。
                    let mut next: Vec<MsgRow> = (*self.data_or_empty(sid).messages).clone();
                    // 从末尾找第一条还没 id 的 user 行（就是那条乐观渲染的占位）
                    if let Some(m) = next
                        .iter_mut()
                        .rev()
                        .find(|m| m.role == "user" && m.id.is_empty())
                    {
                        m.id = real.to_string();
                        self.data_mut_of(sid).messages = Rc::new(next);
                    }
                    // 会话**此刻才落库**：首轮 `send_text` 里的订阅必然 404（会话不存在），
                    // 这里补一次。订阅成功 → 服务端推快照 → 断线自愈/权威对齐有兜底。
                    if !self.applying_background {
                        self.subscribe_session(sid.to_string(), false, cx);
                    }
                }
            }
            // 请求性能（TTFT / 总耗时 / 输出 token）：后端**每一步** LLM 请求结束
            // 都发一次（工具轮也发），后到覆盖先到 —— 只保留最近一次。
            //
            // 早先这个 chunk_type 没人接（落进 `_ => {}`），底部统计行只能等
            // `turn_state(idle)` 那**一次**回填：整轮跑下来 TTFT / tok/s 一直停在
            // 上一轮的值，轮末才跳一下（用户实测「半天不动，跑了好几轮才变」）。
            // 现在每步一结束就刷新，与 vite `chat-stream.ts` 的 request_perf 口径一致。
            "request_perf" => {
                // 离线会话（切走）不写：`request_perf` 是**当前会话**的展示字段，
                // 切回时 `open_session` 会从 `/usage/recent` 回填，不会丢。
                if !self.applying_background {
                    if let Some(dur) = ev
                        .get("duration_ms")
                        .and_then(|v| v.as_i64())
                        .filter(|d| *d >= 0)
                    {
                        let ttft = ev
                            .get("ttft_ms")
                            .and_then(|v| v.as_i64())
                            .filter(|t| *t >= 0);
                        let completion = ev
                            .get("perf_completion_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        self.data_mut().request_perf = Some((ttft, dur, completion));
                        // 会话累计（未命中输入 / 缓存命中 / 输出 / 命中率）**同帧**
                        // 带过来：后端在 `record_usage_log` 落库后用同一事件下发，
                        // 所以这里不再发 `/usage/stats` 请求 —— 少一条刷新链路，
                        // 也不会出现「速度已是这一步、累计还是上一步」。
                        if let Some(su) = ev.get("session_usage") {
                            let pick = |k: &str| su.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
                            self.set_session_usage(
                                (
                                    pick("uncached_input"),
                                    pick("cached_input"),
                                    pick("completion_tokens"),
                                ),
                                cx,
                            );
                        }
                    }
                }
            }
            "turn_state" => {
                let state = ev
                    .get("turn_state")
                    .and_then(|v| v.get("state"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                // `auto` = 自动轮（后台任务汇总 / 压缩续跑，`TurnStateEvent::auto`）。
                // 用户轮结束后它可能紧接着起来，按钮同样显示「停止」—— 不区分的话
                // 用户会以为自己点的「停止」没生效（实测：连点两次仍在跑，其实第一
                // 次已经停了自己的轮，后两次停的是自动轮）。
                let auto = ev
                    .get("turn_state")
                    .and_then(|v| v.get("auto"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                // `kind` = 本轮来源（user / notice / continuation / scheduled）。
                // `auto` 只回答「是不是自动轮」，分不出「通知汇总」与「压缩续跑」——
                // 而这两种在用户眼里是不同的事（前者是他等的结果，后者是系统自己的活）。
                // 旧事件没有 `kind`，按空串处理并退回笼统文案。
                let kind = ev
                    .get("turn_state")
                    .and_then(|v| v.get("kind"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if self.applying_background {
                    // 别的会话的轮状态：`running_sessions` 已在 `handle_event` 里记过账，
                    // 这里不碰当前会话的 `streaming` / 状态行 / 统计行
                } else {
                    // **轮状态的唯一权威**（ADR-045）：`running` 置真、`idle` 收尾。
                    //
                    // 为什么 `idle` 要**同时**清本地 `streaming`：一轮多步里的每一步
                    // 都会推 assistant 消息边界，那条**不能**当作本轮结束（会让按钮在
                    // 轮中间回成「发送」，实测切回长轮后第 4 秒就被清、而内容一直追加
                    // 到第 30 秒）。反过来，`turn_state(idle)` 只在**整轮**结束时发，
                    // 它是"这轮真结束了"的唯一可靠信号 —— 两条都清，`busy()` 才会在
                    // 该结束的时候结束。
                    //
                    // 残留保护：万一 `idle` 事件丢了（有界通道可能挤掉），`busy()` 会
                    // 停在 true（按钮常驻「停止」）。兜底是断线重连后的**快照帧** ——
                    // `apply_snapshot` 用服务端权威 `turn.state` 覆盖这两路。
                    self.turn_running = state == "running";
                    self.streaming = state == "running";
                    if !self.turn_running && !self.streaming {
                        self.set_status(format!("空闲 · {sid}"));
                        // 回合结束 → 左栏时间线刷新（与 `apply_snapshot` 里同一处
                        // 刷新的理由一致：`sessions_data.updated_at` 只在
                        // `load_sessions()` 时整体替换，不刷新就永远显示上次拉列表
                        // 的时间——用户实测「刚聊完的会话仍写 1 天前」）。
                        //
                        // 这里放的是**服务端必发**的回合结束信号（ADR-045），比
                        // 快照帧更直接；两处都刷是刻意的冗余：`turn_state` 可能被
                        // 有界通道挤掉（事件总线 4096，尽力而为），快照帧兜底。
                        // 重复时多一次 `GET /sessions`（服务端 0.2ms，走
                        // `seq DESC LIMIT 1` 早期终止），代价可忽略。
                        self.load_sessions(cx);
                        // 底部统计行不在这里刷：`request_perf` 事件每步就刷过（含会话
                        // 累计），这里再拉一次纯属重复 —— 刷新点越少越不容易出现
                        // 「某个入口忘了刷 / 两个入口互相覆盖」。
                    } else if auto {
                        // 自动轮在跑（用户轮已结束）：按钮同样是「停止」，但停的已经
                        // 不是用户那一轮。状态行如实说明，避免读成「停止没生效」。
                        let what = match kind {
                            "notice" => "后台任务已完成，正在汇总",
                            "continuation" => "上下文压缩后继续",
                            "scheduled" => "定时任务运行中",
                            _ => "后台自动续跑中",
                        };
                        self.set_status(format!("{what} · {sid}（可再次停止）"));
                    }
                }
            }
            _ => {}
        }
    }

    /// 推入一条空的 assistant 占位（本步骤的开始）。
    ///
    /// 为什么需要新建而不是“全部堆一条”：后端一轮对话是**多步**的（LLM 响应→工具→
    /// LLM 响应…），库里每个 assistant 响应是**独立一条消息**（实测四步就是 4 条）。
    /// 早期前端把整轮所有步堆在同一条占位里，于是：工具调用只能当正文塞成
    /// `` `🔧 name` `` 文本（没有参数/结果/耗时），而一旦任何地方把这条消息换成
    /// 后端的权威消息，前面几步就一起消失了（用户报的「流式结束后工具调用都不见了」）。
    fn push_assistant_row(&mut self, sid: &str) -> usize {
        let mut next: Vec<MsgRow> = (*self.data_or_empty(sid).messages).clone();
        next.push(MsgRow {
            role: "assistant".to_string(),
            text: "".into(),
            segs: Vec::new(),
            tool_calls: Vec::new(),
            compression: false,
            usage: None,
            images: Vec::new(),
            ts: Some(now_clock()),
            id: String::new(),
            seq: 0,
        });
        self.trim_loaded_front(&mut next);
        let idx = next.len() - 1;
        self.data_mut_of(sid).messages = Rc::new(next);
        // ⚠️ 这里**不能用 `reset()`**：`ListState::reset` 会把
        // `logical_scroll_top` 清成 `None`，而它的「默认值」是**最后一项**
        // （`StateInner::logical_scroll_top` 的 `unwrap_or_else`）—— 等于把
        // 用户的滚动锚点悄悄挪到底部。于是即便随后不调 `scroll_to_end`，
        // 流式新开一步时用户的上滚位置也已经被抹掉了。
        // 改用 `splice` 在末尾**插入一项**：项数变了、现有锚点保持。
        let n = self.data_or_empty(sid).messages.len();
        self.data_mut_of(sid).message_total = n;
        if !self.applying_background {
            // 走 `splice_list`（splice + 重测新末行与邻居）：直接 `splice` 会让
            // **原来那条末行**保留旧高度 —— 它此刻已经变成中间行（多出时间戳 /
            // 下间距），见 `splice_list` 的注释。
            self.splice_list(n.saturating_sub(1)..n.saturating_sub(1), 1);
            self.scroll_to_end_if_following();
        }
        idx
    }

    /// 确保最后一条是 assistant（否则新建）。返回是否新建。
    fn ensure_assistant_tail(&mut self, sid: &str) -> bool {
        if self
            .data_or_empty(sid)
            .messages
            .last()
            .map(|m| m.role.as_str())
            == Some("assistant")
        {
            return false;
        }
        self.push_assistant_row(sid);
        true
    }

    /// 上一条 assistant 是否已经「收尾」（该给它后面开新消息了）。
    ///
    /// 判据（对齐 vite `chat-stream.ts` 的 `hasPrevTurn`，并补上「工具都已出结果」）：
    /// - 已有正文段 → 这一步的产出完成了；
    /// - 工具调用全部拿到结果 → 工具步收尾了（下一步 LLM 响应属于新消息）。
    ///
    /// 只有思考段、或有未出结果的工具 → 仍属当前步，继续往这条上追加。
    fn step_closed(m: &MsgRow) -> bool {
        if m.segs
            .iter()
            .any(|s| matches!(s, Seg::Text(t) if !t.trim().is_empty()))
        {
            return true;
        }
        !m.tool_calls.is_empty() && m.tool_calls.iter().all(|t| t.result.is_some())
    }

    /// 步边界：上一条已收尾（或根本不是 assistant）→ 新开一条 assistant 消息。
    fn start_new_step(&mut self, sid: &str) {
        let need = match self.data_or_empty(sid).messages.last() {
            None => true,
            Some(m) if m.role != "assistant" => true,
            Some(m) => Self::step_closed(m),
        };
        if need {
            self.push_assistant_row(sid);
        }
    }

    /// `answer` / `tool_call` 用的步边界判据：只有「工具步已收尾」时才新开。
    ///
    /// 为什么不复用 [`Self::start_new_step`]：正文是**逐块**流下来的，若按
    /// 「已有正文段就新开」判定，第二块 delta 就会另起一条消息——一句回复被劈成几十条。
    fn start_new_step_after_tools(&mut self, sid: &str) {
        let need = match self.data_or_empty(sid).messages.last() {
            None => true,
            Some(m) if m.role != "assistant" => true,
            Some(m) => !m.tool_calls.is_empty() && m.tool_calls.iter().all(|t| t.result.is_some()),
        };
        if need {
            self.push_assistant_row(sid);
        }
    }

    /// 追加一条**结构化**工具调用（`tool_call` 事件）→ `Seg::Tool` + `ToolCall` 占位。
    ///
    /// 结果由 `apply_tool_result` 按 id 回填。**不要**再退回「往正文里塞
    /// `` `🔧 name` `` 文本」——那条路上工具没有参数/结果/耗时，而且会和正文
    /// 混在同一个 Markdown 段里把渲染搞乱。
    pub(crate) fn append_tool_call(
        &mut self,
        sid: &str,
        id: String,
        name: String,
        arguments: String,
        presentation: String,
    ) {
        self.ensure_assistant_tail(sid);
        if self.data_or_empty(sid).messages.last().is_none() {
            return;
        }
        let mut next: Vec<MsgRow> = (*self.data_or_empty(sid).messages).clone();
        let idx = next.len() - 1;
        next[idx].segs.push(Seg::Tool {
            id: id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
            presentation: presentation.clone(),
        });
        next[idx].tool_calls.push(ToolCall {
            id,
            name,
            arguments,
            presentation,
            result: None,
            duration_ms: None,
            error: None,
        });
        self.data_mut_of(sid).messages = Rc::new(next);
        if !self.applying_background {
            // ⚠️ **不清 `streaming`**。这里是「某一步的 assistant 权威消息」落地，
            // 不是「本轮结束」的信号：一轮多步（工具调用）里每一步都会推边界，
            // 清掉本地流状态会让按钮在**轮中间**回成「发送」——实测：切走后长轮
            // 回来，`streaming` 在第 4 秒就被这里清成 false，而消息一直追加到第
            // 30 秒（用户看到「输出完了/没在跑」但内容还在长）。
            //
            // 本轮结束只认 `turn_state(idle)`（服务端权威，见该分支）与 `error`。
            self.scroll_to_end_if_following();
        }
    }

    /// 填充工具执行结果（`observation` / `tool_result` 事件）：按 id 回填卡片状态。
    ///
    /// 从最后一条往前找：工具结果总是来自**已收尾**的那一步，而当前可能已经新开了
    /// 一条（下一步的思考先到、结果后到），只认最后一条会丢。
    pub(crate) fn apply_tool_result(
        &mut self,
        sid: &str,
        tool_call_id: &str,
        duration_ms: i64,
        success: bool,
        error: Option<String>,
        content: Option<String>,
    ) {
        let mut next: Vec<MsgRow> = (*self.data_or_empty(sid).messages).clone();
        let mut hit: Option<usize> = None;
        'outer: for (mi, m) in next.iter_mut().enumerate().rev() {
            for t in m.tool_calls.iter_mut() {
                if t.id == tool_call_id {
                    t.duration_ms = Some(duration_ms);
                    if content.is_some() {
                        t.result = content.clone();
                    }
                    t.error = if success { None } else { error.clone() };
                    hit = Some(mi);
                    break 'outer;
                }
            }
        }
        if let Some(mi) = hit {
            self.data_mut_of(sid).messages = Rc::new(next);
            if !self.applying_background {
                self.msg_list_state.remeasure_items(mi..mi + 1);
            }
        }
    }

    /// 往最后一条 assistant 消息追加**正文**增量。
    ///
    /// 两份表示必须同步更新，否则渲染会漏内容：
    /// - `text`：纯正文（宽度估算 / 纯文本回退用）；
    /// - `segs` 末尾的 `Seg::Text`：**渲染真相源**——只更新 `text` 的话，
    ///   一旦 `segs` 里已经有思考段（`thought` 增量建的），渲染就走 segs 分支，
    ///   正文根本不显示。
    ///
    /// 流式更新时「跟随尾部」：**只有视图本来就在跟随**才滚到底。
    ///
    /// 为什么：早先每个流式增量都无条件 `scroll_to_end()` —— 用户往上看历史时，
    /// 下一个 delta 就把他拖回底部，输出过程中根本没法上滚（用户实测）。
    ///
    /// 有意**不**在这里做「回到底部」按钮：用户上滚后新内容还在长，先保证不打扰；
    /// 需要提示时再加（那是纯增量）。
    ///
    /// `#[track_caller]`：诊断日志要记下**谁**在跟着滚底的真实调用点（见
    /// `scroll_diag`）。「同一处判断被写在五个地方」是这类缺陷的常见形态，
    /// 靠函数名分不清调用者。
    #[track_caller]
    pub(crate) fn scroll_to_end_if_following(&self) {
        if self.follows_tail() {
            if crate::scroll_diag::on() {
                let top = self.msg_list_state.logical_scroll_top();
                let site = std::panic::Location::caller();
                crate::scroll_diag::log(format!(
                    "[保位] autoscroll at {}:{} before=({}, {:.1}) count={}",
                    site.file(),
                    site.line(),
                    top.item_ix,
                    f32::from(top.offset_in_item),
                    self.data().messages.len(),
                ));
            }
            self.msg_list_state.scroll_to_end();
        }
    }

    /// 视图此刻是否「跟着尾部」——**直接读引擎的跟随状态**，不再自己维护一份。
    ///
    /// 唯一写者是引擎：用户上滚 ⇒ `stop_following()`；**向下滚到内容末尾** ⇒
    /// `start_following()`（见 `list.rs` 的 `scroll()` patch）；构造 / 重置 ⇒
    /// `set_follow_mode(Tail)`。应用层只读，不写。
    ///
    /// 历史（三代修法，别退回去）：
    /// 1. `is_scrolled_to_end()`：虚拟列表在中部或隐藏窗口时返回 `None`，被当成
    ///    「在底部」⇒ 永远跟随、上滚立刻被拖回底部；
    /// 2. `is_scrolled_to_end()` + `logical_scroll_top().item_ix` 兜底：流式会把最后
    ///    一条撑得很长，用户在同一条**内部**上滚时 `item_ix` 仍是最后一条 ⇒ 判据照旧
    ///    成立、每个 delta 又把他拉回底部（2026-11-02 复报）；
    /// 3. 应用层自建 `msg_scrolled_up` 标志（滚动监听维护）+ 追加内容时读它 —— 能
    ///    工作，但等于把「是否跟随」抄了一份：两处语义一旦漂移就回到「上滚被拽回 /
    ///    回底要两次」。现在标志退化为**快照旁路**（`park` / `restore` 与 `/state`
    ///    用），判定本身只问引擎。
    pub(crate) fn follows_tail(&self) -> bool {
        self.msg_list_state.is_following_tail()
    }

    pub(crate) fn append_delta(&mut self, sid: &str, delta: &str) {
        if delta.is_empty() {
            return;
        }
        // 最后一条不是 assistant（刚发的用户消息 / system 通知）→ 新开一条，
        // 而不是把正文丢掉（早期直接 `return`，表现为「模型说话了但界面什么都不显示」）
        self.ensure_assistant_tail(sid);
        if self.data_or_empty(sid).messages.last().is_none() {
            return;
        }
        let mut next: Vec<MsgRow> = (*self.data_or_empty(sid).messages).clone();
        let idx = next.len() - 1;
        next[idx].text = format!("{}{}", next[idx].text, delta).into();
        push_seg_delta(&mut next[idx].segs, delta, false);
        self.data_mut_of(sid).messages = Rc::new(next);
        if !self.applying_background {
            // 这里**不** `remeasure_items`：可见项每帧布局都会重新测量
            // （`layout_items` 对 `visible_height < available_height` 的项逐帧
            // 渲染+测量），显式重测只会把 `summary().height` 打回旧估值态，而
            // `scroll()` 的 `scroll_max` 正拿它算 —— 两次独立计算不一致就是
            // 用户看到的「跳跃」。官方 `MessageScroller` 也从不这么做。
            self.scroll_to_end_if_following();
        }
    }

    /// 往最后一条 assistant 消息追加**思考**增量（实时渲染可折叠思考块）。
    ///
    /// 思考**不进** `text`：那是正文口径（宽度估算按正文算，思考不该撑宽气泡）。
    pub(crate) fn append_thinking_delta(&mut self, sid: &str, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.ensure_assistant_tail(sid);
        if self.data_or_empty(sid).messages.last().is_none() {
            return;
        }
        let mut next: Vec<MsgRow> = (*self.data_or_empty(sid).messages).clone();
        let idx = next.len() - 1;
        push_seg_delta(&mut next[idx].segs, delta, true);
        self.data_mut_of(sid).messages = Rc::new(next);
        if !self.applying_background {
            // 这里**不** `remeasure_items`：可见项每帧布局都会重新测量
            // （`layout_items` 对 `visible_height < available_height` 的项逐帧
            // 渲染+测量），显式重测只会把 `summary().height` 打回旧估值态，而
            // `scroll()` 的 `scroll_max` 正拿它算 —— 两次独立计算不一致就是
            // 用户看到的「跳跃」。官方 `MessageScroller` 也从不这么做。
            self.scroll_to_end_if_following();
        }
    }

    /// 用流末尾的**权威消息**替换占位（ADR-002：正文真相源是 `segments`）。
    ///
    /// 必须同时换掉 `segs` / `tool_calls` / `id` / `usage`——早期只换 `text`，
    /// 于是渲染继续走「纯文本兜底」路径：思考与正文的分块信息全丢，思考块只能
    /// 靠 Markdown 引用块近似，而引用块会把紧随其后的正文第一段并进去
    /// （lazy continuation）。顺带把 `id` 补上，否则流式结束后的消息仍然没有
    /// 回退入口（占位消息的 id 是空串）。
    ///
    /// **落点是算出来的，不是「最后一条」**：一轮多步里权威消息可能晚于下一步的
    /// `thought` 到达，盲替换会把下一步的思考占位覆盖成上一步的工具卡（见
    /// [`authoritative_target`]）。
    pub(crate) fn apply_authoritative_message(&mut self, sid: &str, msg: &serde_json::Value) {
        let (segs, tool_calls) = parse_segments(msg);
        let incoming_id = msg
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let tool_ids: Vec<String> = tool_calls.iter().map(|t| t.id.clone()).collect();
        let Some(idx) =
            authoritative_target(&self.data_or_empty(sid).messages, incoming_id, &tool_ids)
        else {
            return;
        };
        let mut next: Vec<MsgRow> = (*self.data_or_empty(sid).messages).clone();
        let merged = merge_tool_results(tool_calls, &next[idx].tool_calls);
        next[idx].text = segments_body_text(msg).into();
        next[idx].segs = segs;
        next[idx].tool_calls = merged;
        if let Some(u) = parse_msg_usage(msg) {
            next[idx].usage = Some(u);
        }
        if let Some(id) = msg
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            next[idx].id = id.to_string();
        }
        if let Some(ts) = parse_msg_ts(msg) {
            next[idx].ts = Some(ts);
        }
        self.data_mut_of(sid).messages = Rc::new(next);
        if !self.applying_background {
            // 这里**不** `remeasure_items`：可见项每帧布局都会重新测量
            // （`layout_items` 对 `visible_height < available_height` 的项逐帧
            // 渲染+测量），显式重测只会把 `summary().height` 打回旧估值态，而
            // `scroll()` 的 `scroll_max` 正拿它算 —— 两次独立计算不一致就是
            // 用户看到的「跳跃」。官方 `MessageScroller` 也从不这么做。
            self.scroll_to_end_if_following();
        }
    }

    /// 边界消息（压缩点 / System 通知）→ **追加成新行**（按 id 幂等）。
    ///
    /// 为什么不复用 `apply_authoritative_message`：那个只把内容塞进「最后一条
    /// assistant 占位」，且前提是最后一条确实是 assistant。压缩点在用户刚发消息
    /// 之后到达（此时最后一条是 user），于是被整条丢弃——用户实测「上下文占比从
    /// 58% 掉到 2%，一个压缩点都没显示」。System 通知（后台任务完成）同理。
    pub(crate) fn append_boundary_message(&mut self, sid: &str, msg: &serde_json::Value) {
        let id = msg
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        // 幂等：推送可能重放（重连快照 + 实时），同 id 不重复追加
        if !id.is_empty() && self.data_or_empty(sid).messages.iter().any(|m| m.id == id) {
            return;
        }
        let row = parse_msg_row(msg);
        let mut next: Vec<MsgRow> = (*self.data_or_empty(sid).messages).clone();
        // **按 `seq` 插入，不是 push**：压缩点 / System 通知的推送与后续消息的到达
        // 顺序并不保证（切回会话时的事件重放、`落库即推` 与流式的交错）。无条件
        // 追加会让压缩点落到**它之后**的消息下面 —— 用户实测看到的「这一轮没有
        // 结束 / 时间倒挂」就是这样：压缩点(06:48) 显示在 14:53 的工具卡之下、
        // 14:52 的用户消息之上，看起来像这一轮被劈成两半。
        let pos = boundary_insert_pos(&next, row.seq);
        next.insert(pos, row);
        // 与流式追加同一口径：超窗口丢最早的（压缩点的补齐由 `render_window` 负责）
        self.trim_loaded_front(&mut next);
        self.data_mut_of(sid).messages = Rc::new(next);
        self.data_mut_of(sid).message_total = self.data_or_empty(sid).messages.len();
        if !self.applying_background {
            // ⚠️ 这里**不能**用 `reset_msg_list_state`：它内部是
            // `reset_with_uniform_height` + `scroll_to_end()` + 把「上滚」标志清零，
            // 等于**任何一条边界消息到达都把正在看历史的用户踢回底部**，而且清掉的
            // 标志让后面的 `scroll_to_end_if_following` 继续贴底。
            //
            // 实测代价：切回一个上滚过的会话（151 条、含定时任务），11ms 内位置从
            // `(150, 776)` 变成「末尾之后」，随后被判成「已在底部」并贴底。引擎侧
            // 诊断记下的 `ix=151`（= count）正是 `scroll_to_end()` 留下的签名。
            //
            // 边界消息只是往窗口里插一行：用 `splice(pos..pos, 1)` 原位插入即可 ——
            // 已有项的测量缓存不动，`logical_scroll_top.item_ix` 在 `old_range.end <= ix`
            // 时会 +1，正好跟着同一条消息走，阅读位置纹丝不动。
            let old_len = self.msg_list_state.item_count();
            if self.data_or_empty(sid).messages.len() == old_len + 1 && pos <= old_len {
                self.msg_list_state.splice(pos..pos, 1);
            } else {
                // 窗口被 `trim_loaded_front` 裁剪过（条数没按预期增长）：只能重建。
                // 这种情况本来就丢项，重建后至少让「跟随者」贴底、上滚者留在原地。
                reset_msg_list_state(
                    &self.msg_list_state,
                    self.data_or_empty(sid).messages.len(),
                    &self.msg_scrolled_up,
                );
            }
            self.scroll_to_end_if_following();
        }
    }

    /// 把「Enter 发送」的订阅挂到**当前**输入框实体上（换实体后必须重挂）。
    ///
    /// 输入框是**每会话一个 `Entity<TextareaState>`**（期 2 实体化）：`restore_input`
    /// 找不到该会话的实体时会新建一个，`self.input` 随之换人。而 `subscribe_in` 的
    /// 订阅是**绑在某个具体实体**上的 —— 早先只在 `ClientApp::new` 里挂一次，于是
    /// 「重启天演」或「打开一个从没打开过的会话」之后：`PressEnter` 照常 emit（所以
    /// 回车照样换行），但**没有订阅者在听**（所以消息不发送）。用户实测的
    /// 「重启后回车只换行、发不出去」就是这个；而所有自动化测试都是"空库冷启动、
    /// 不换实体"，用的正好是启动时那个有订阅的实体，因此一路全绿。
    ///
    /// 纪律：**任何给 `self.input` 赋值的路径，末尾都要调这里**（目前是 `new` 与
    /// `restore_input`），保证只有这一处订阅逻辑。
    pub(crate) fn bind_composer_submit(
        &mut self,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        // 先丢掉旧订阅：它挂在即将被弃用的实体上，留着只会造成"看起来挂了"的假象
        self.submit_sub = None;
        self.submit_for = None;
        if let Some(w) = window.as_mut() {
            let sub = cx.subscribe_in(
                &self.input,
                w,
                |this, _input, event: &ComposerEvent, window, cx| {
                    Self::on_composer_event(this, event, window, cx);
                },
            );
            self.submit_sub = Some(sub);
            self.submit_for = Some(self.input.entity_id());
        }
        // 没有 `&mut Window` 的路径（自动化动作 / `restore_input` 的 handle 分支）
        // 在这里挂不了订阅（`subscribe_in` 是 `Context` 的方法，`handle.update` 只给
        // `&mut App`）—— 所以把标记清成 `None`，交给下一帧 `render`（那里一定有窗口）
        // 通过 `ensure_composer_submit` 补挂。**不能静默跳过**：跳过就等于这个会话的
        // Enter 永远不发送，正是这次的 bug。
    }

    /// 每帧确认「Enter 发送」的订阅挂在**当前**输入框实体上（换了就补挂）。
    ///
    /// 兜底用途：有些换实体路径拿不到 `&mut Window`，那里只能把 `submit_for` 清空；
    /// 渲染时一定有窗口，所以在这里补上。代价是一次 `EntityId` 比较。
    pub(crate) fn ensure_composer_submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.submit_for != Some(self.input.entity_id()) {
            self.bind_composer_submit(Some(window), cx);
        }
    }

    /// 「Enter 发送」的订阅体（与「点发送按钮」走**完全同一条路**）。
    ///
    /// 曾经试过两个"更聪明"的版本，都失败并回退：
    /// ① 在这里 `set_value(fixed)` 把 Enter 插进去的换行从编辑器删掉 → 打断 IME
    ///    组合态 / 清空 undo 历史（用户实测「回车只换行、发不出去」）；
    /// ② 只在**待发送字符串**上删那个换行（不碰编辑器）→ 症状依旧 —— 因为真凶不是
    ///    字符串处理，而是**订阅根本没挂上**（见 `bind_composer_submit`）。
    /// 换行问题只在 `send_current_input` 里对**末尾**做 `trim_end`，其余一律不动。
    /// 另：也别改 `capture_key_down` 拦截 —— GPUI 的 keybinding → action 派发发生在
    /// 原始 key listener 之前（`Window::dispatch_key_event` 先 `dispatch_key`），
    /// capture 追不上 Textarea 的 InsertNewline。
    fn on_composer_event(
        &mut self,
        event: &ComposerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ComposerEvent::Submit => self.send_current_input(window, cx),
            ComposerEvent::PasteImage(item) => {
                // 图片仍走附件区（与 vite 一致：图片在输入框上方，不进正文）
                let item = item.clone();
                if !self.paste_image_from_item(&item, cx) {
                    self.set_status("这张图贴不上（格式不支持或超过 8MB）".to_string());
                    cx.notify();
                }
            }
        }
    }

    /// 发送输入框内容（Enter 或「发送」按钮）
    pub(crate) fn send_current_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            // 生成中发送被禁（与 vite `ChatInput` 的 `if (isStreaming) return` 同口径）。
            // 但必须**说话**：静默 return 时 Enter 只会让 Textarea 插一个换行，用户看到
            // 的现象就是「按回车没反应 / 发不出去」（实测就是这条被当成 bug 报上来的）。
            self.push_notice(
                "正在生成本轮回复，等它结束再发送（Enter 现在只换行）",
                false,
            );
            return;
        }
        let _ = &window;
        let text = self.input.read(cx).value();
        // 正文为空但有图片附件时**照样能发**（只发图是合法用法，Web 版同样允许）。
        // 文件引用不需要单独判：它就是正文里的 `` `@file:"…"` `` chip，已经在 text 里。
        if text.trim().is_empty() && self.composer_images.is_empty() {
            if !text.is_empty() {
                self.input.update(cx, |state, cx| state.clear(cx));
            }
            return;
        }
        // 自研输入框的 Enter **不往正文插换行**（`ComposerState::on_key_down` 里
        // 直接 emit `Submit`），所以那段「先删掉 Enter 插进去的换行」的清理不再需要
        // —— 那是 `Textarea` 固有顺序（先插入换行再 emit PressEnter）留下的特例。
        self.input.update(cx, |state, cx| state.clear(cx));
        // 文本随实体走（每会话一个 `Entity<ComposerState>`），图片被 `send_text`
        // 里的 `mem::take(&mut self.composer_images)` 取走。
        self.send_text(text, cx);
    }

    /// 发草稿区当前内容（正文 + 附件），**不含** Enter 专有的换行清理。
    ///
    /// 只给自动化用：`send_current_input` 需要 `&mut Window`（清理要读光标位置），
    /// 而自动化通道手上只有 `Context`。真正的发送语义（图片走 `images`、文件引用
    /// 展开成 `@file:` 标记、乐观渲染、SSE 订阅）全在 `send_text` 里，这里不复制。
    pub(crate) fn send_draft(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let text = self.input.read(cx).value().to_string();
        if text.trim().is_empty() && self.composer_images.is_empty() {
            return Err("输入框与附件都是空的".to_string());
        }
        // 生成中**必须报错**，不能静默成功（ADR-052 D8「动作报告成功 = 真的发生」）：
        // 此前这里无条件调 `send_text`，而 `send_text` 在 `busy()` 时直接 `return`
        // ⇒ 自动化 `send_composer` 拿到 `ok:true`、本轮什么都没发，下面还把草稿
        // 清空了（用户/脚本都看不出线索）。现在先让错误冒泡，**只有真的发出去了
        // 才清空输入框**。
        self.try_send_text(text, cx)?;
        // 与 `send_current_input` 同口径：发出去就清空输入框（否则自动化测完会在
        // 输入区留下一条「已发送的正文」，下一条断言读到的是别的场景）
        self.clear_composer(cx)?;
        Ok(())
    }

    /// 发送一段文本：`POST /chat/stream` 只是开关（ADR-028），输出走常驻 SSE。
    ///
    /// 这是**可失败**的那一份：`busy()` 时返回 `Err`（文案即 [`BUSY_SEND_MSG`]），
    /// 供 `send_draft` / `send_current_input` 这类能报错的调用方使用。
    ///
    /// 为什么另出一个 `try_send_text` 而不是直接把 `send_text` 改成 `Result`：
    /// 自动化 `apply_action` 的匹配臂写成 `"send_message" => self.send_text(..)`，
    /// 它必须与其余 `()` 的臂统一成 `()`，改签名就得连 `automation.rs` 一起动；
    /// 本轮改动面限定在 `app.rs` / `api.rs`，所以保留 `send_text` 的 `()` 壳，
    /// 由它在失败时用 toast **出声**（此前是彻底静默）。
    pub(crate) fn try_send_text(
        &mut self,
        text: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.busy() {
            return Err(BUSY_SEND_MSG.to_string());
        }
        // 待发送图片随本条消息一起走（发送即清空草稿）
        let pending_images = std::mem::take(&mut self.composer_images);
        // 文件引用**不需要在这里展开**：它一直是正文里的 `` `@file:"<路径>"` ``
        // chip（自研输入框的行内原子块），发出去的就是编辑器里的那段文本。
        // 新会话：id 必须在发起前确定（事件按 session_id 路由）。
        // 换槽与「搬会话级选择」是同一个动作，见 `prepare_send_slot`：
        // `data()` 按 `current_session` 取槽，两者分开写就会在换槽后读到默认值
        // （`session_model = None` / `thinking = None` / `thinking_loaded = false`）
        // ⇒ 首条消息不带 `model` / `provider` / `thinking`（服务端不固化，回来就是
        // default），选择器还会一直显示「…」。用户实测症状正是这两条同时出现。
        let session_id = prepare_send_slot(
            self.current_session.clone(),
            &mut self.session_state,
            new_session_id,
        );
        self.current_session = Some(session_id.clone());
        // 左栏的「运行中」绿点/问号：新会话首轮**没走过** `open_session`，
        // 不在这里补 Tab 的话顶部只剩一行标题，活跃提示无处显示。
        self.ensure_tab(&session_id);
        // 这一轮所属的会话立即订阅：服务端收到订阅会推一帧快照，断线后重连时
        // `on_event_stream_connected` 重放订阅 → 快照 replace 窗口，把丢掉的增量
        // 补齐。新会话在第一次 `open_session` 之前就走这条，否则这段窗口没有兜底。
        self.subscribe_session(session_id.clone(), false, cx);

        let mut next: Vec<MsgRow> = (*self.data().messages).clone();
        next.push(MsgRow {
            role: "user".to_string(),
            text: text.clone().into(),
            segs: Vec::new(),
            tool_calls: Vec::new(),
            compression: false,
            usage: None,
            // 本地占位直接带图：发送后立刻能看到自己贴的图（历史重载后仍可见）
            images: pending_images.clone(),
            // 用户消息发送即打点（vite 同样在本地取时间；后端 `timestamp` 恒空）
            ts: Some(now_clock()),
            // 本地占位：尚未落库，无服务端 id（回退入口据此隐藏）
            id: String::new(),
            seq: 0,
        });
        next.push(MsgRow {
            role: "assistant".to_string(),
            text: "".into(),
            segs: Vec::new(),
            tool_calls: Vec::new(),
            compression: false,
            usage: None,
            images: Vec::new(),
            // 与 vite `startNewAssistantTurn` 同口径：本轮 assistant 开始时打点
            ts: Some(now_clock()),
            id: String::new(),
            seq: 0,
        });
        self.trim_loaded_front(&mut next);
        self.data_mut().messages = Rc::new(next);
        reset_msg_list_state(
            &self.msg_list_state,
            self.data().messages.len(),
            &self.msg_scrolled_up,
        );
        self.msg_list_state.scroll_to_end();
        self.data_mut().message_total = self.data().messages.len();
        self.streaming = true;
        // 服务端权威那一路也乐观置真：`turn_state(running)` 到达前的这段窗口里，
        // 两路并联才不会因为「只有本地为真」而被别的路径覆盖（见 `busy`）。
        self.turn_running = true;
        // 与 `turn_state` 事件同一份记账：服务端的 running 事件到达前按钮就该是
        // 「停止」（否则这一小段窗口里用户点按钮会重复发送）
        self.running_sessions.insert(session_id.clone());
        // `body` 会把 `session_id` move 走，失败分支清理集合需要自己留一份
        let sid_for_cleanup = session_id.clone();
        self.set_status(format!("生成中… · {session_id}"));

        let port = self.port;
        // 图片走 `message.images`（data URL 数组；后端 `CoreMessage::user_with_images`）
        // ADR-031 乐观渲染定位键：后端落库后经 `user_message_id` 确认事件回显**真实
        // id**（回退/删除按它定位）。早先没带这个字段，后端就不发确认事件 →
        // 用户消息的 id 永远是空 → 「回退到此」要重开会话才出现（实测：发完消息
        // 想立刻撤销做不到）。
        let local_umid = format!("umid_{}", chrono::Utc::now().timestamp_millis());
        let mut message = serde_json::json!({
            "role": "user",
            "content": text,
            "user_message_id": local_umid,
        });
        if !pending_images.is_empty() {
            message["images"] = serde_json::json!(pending_images);
        }
        let mut body = serde_json::json!({
            "session_id": session_id,
            "message": message,
            "stream": true,
            "temperature": 0.7,
            "max_tokens": 2048
        });
        // 会话级模型选择（model / provider / thinking）**每一轮都带上**：
        // 「前端显示什么就发送什么」——显示的那份就是本轮选择，服务端校验后写进
        // 会话头（会话头是唯一事实，`GET /sessions/{id}/model` 反显同一份）。
        //
        // 取 `current_model_pair()`（界面显示的 `model · provider`：会话选择优先，
        // 缺省回退设置里的默认对话模型）。不能用 `data().session_model` —— 新建会话
        // 没手动选过模型时它是 `None`，而界面显示的是默认模型（带 provider）。
        //
        // 唯一的例外窗口：打开已有会话、`load_session_model` 还没回来时
        // （`thinking_loaded == false`）本地值还是空的/默认的，**不能**拿它覆盖
        // 服务端会话头 —— 这一刻不发选择字段，让服务端按会话头（唯一事实）来。
        // 新会话（`current_session == None`）没有这个等待窗口：显示的就是默认值，
        // 发送的就是默认值。
        let selection_ready = self.current_session.is_none() || self.data().thinking_loaded;
        if selection_ready {
            if let Some((provider, model)) = self.current_model_pair() {
                body["model"] = serde_json::Value::String(model);
                body["provider"] = serde_json::Value::String(provider);
                // 思考强度显示 default 时也明确发 "off"（= 不附加思考参数）：
                // 省略字段 = 未指定，服务端会回落到会话头旧值（不是「用户选了默认」）。
                let effort = self
                    .data()
                    .thinking
                    .clone()
                    .unwrap_or_else(|| "off".to_string());
                body["thinking"] = serde_json::Value::String(effort);
            }
        }
        // 「＋新目录」设置的工作目录：只作用于这一条消息——服务端建会话时固化，
        // 之后的消息再带就没意义了（所以 `take()` 掉）。
        //
        // **必须留一份供失败回滚**：`take()` 之后请求若失败（网络 / 413 / 服务端 4xx），
        // 目录就永久没了 —— 用户重发时这条消息不再带 `working_directory`，新会话于是
        // 落成「无工作区」（跑到默认目录组下），而且损失是静默的：用户只看到会话归错
        // 组，不知道原因。目录写入本身是好的（picker 确认时 `new_session_workspace`
        // 已被设为选中目录），问题只在这一处 take 与请求成败的先后关系。
        let workspace_for_retry = self.new_session_workspace.clone();
        if let Some(dir) = self.new_session_workspace.take() {
            body["working_directory"] = serde_json::Value::String(dir);
        }
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/chat/stream");
            match post_json(url, body).await {
                Ok(_) => {
                    // 新会话首轮：刷新左侧列表把新会话显示出来
                    let _ = this.update(cx, |this, cx| {
                        this.load_sessions(cx);
                        cx.notify();
                    });
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        // 首条消息没发出去 → 把待绑定目录还回去，重发时仍能绑定
                        if let Some(ws) = workspace_for_retry {
                            this.new_session_workspace = Some(ws);
                        }
                        this.streaming = false;
                        this.turn_running = false;
                        this.running_sessions.remove(&sid_for_cleanup);
                        this.set_error(format!("发送失败：{e}"));
                        this.append_delta(&sid_for_cleanup, &format!("\n\n> ⚠️ 发送失败：{e}\n"));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
        Ok(())
    }

    /// 发送一段文本的 `()` 外壳（签名与旧版一致，见 [`Self::try_send_text`] 的说明）。
    ///
    /// 失败不再静默：推一条 toast，否则自动化 `send_message` 在生成中被调用时
    /// 又是「报成功但什么都没发生」。
    pub(crate) fn send_text(&mut self, text: String, cx: &mut Context<Self>) {
        if let Err(e) = self.try_send_text(text, cx) {
            self.push_notice(e, true);
            cx.notify();
        }
    }

    /// 重算「是否该显示首次启动引导」。
    ///
    /// 判据是**有没有可用对话模型**（`models` 里 `is_chat=true` 的那个），不是
    /// `GET /config/status` 的 `configured`：
    /// - 内嵌 server 起来后配置文件往往已存在（`config_exists()` 恒真）；
    /// - 自定义 `TIANYAN_CONFIG` 路径时那个判据根本看不到这份配置（实测：
    ///   指向不存在的路径启动，`configured` 仍是 true）；
    /// - 而「一个对话模型都没有」是用户真正不能用的状态。
    ///
    /// `setup_dismissed` 是逃生舱：用户点过「仍然进入应用」就不再拦。
    pub(crate) fn recompute_setup(&mut self) {
        self.needs_setup = !self.setup_dismissed && !self.models.iter().any(|m| m.is_chat);
    }

    /// 用**服务端下发的一页消息**整页替换本地列表（`GET /messages` 的落地入口）。
    ///
    /// 只服务 [`Self::load_messages_with`]——即「整页重载」语义（进会话 / 切会话 /
    /// 恢复滚动锚点）。**回退不走这里**：回退只删末尾，走
    /// [`Self::truncate_messages_from`] 本地截断，既不需要往返，也不会把用户已经
    /// 上滚加载的更早历史整页丢掉。
    ///
    /// `body` = 服务端整包 JSON（`messages` / `next_before_seq` / `has_more`）。
    pub(crate) fn apply_message_page(
        &mut self,
        session_id: &str,
        body: &serde_json::Value,
        anchor_seq: Option<i64>,
        anchor_offset: gpui_kit::Pixels,
        cx: &mut Context<Self>,
    ) {
        let arr = body
            .get("messages")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        // 上滚游标与「还有更早」都由服务端随页下发（ADR-035 §8）。
        let cursor = body.get("next_before_seq").and_then(|v| v.as_i64());
        let more = body
            .get("has_more")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let rows: Vec<MsgRow> = arr.iter().map(parse_msg_row).collect();
        let n = rows.len();
        self.data_mut().messages = Rc::new(rows);
        // 产出物：服务端随本页下发（只在本页含链尾时算，上滚页为空数组）。
        // 空数组不清空，判据在 `apply_artifacts_json` 内部。
        if let Some(items) = body.get("artifacts").and_then(|v| v.as_array()) {
            self.apply_artifacts_json(items);
        }
        // 条数变了必须重建 list state（item_count 在构造时固定）
        self.msg_list_state =
            new_msg_list_state(n, self.msg_scrolled_up.clone(), self.last_viewport_h);
        // 整页替换后把滚动锚点找回来（只按服务端下发的 seq 查表）
        match anchor_seq.and_then(|seq| self.data().messages.iter().position(|m| m.seq == seq)) {
            Some(ix) => {
                self.msg_list_state.scroll_to(gpui_kit::ListOffset {
                    item_ix: ix,
                    offset_in_item: anchor_offset,
                });
            }
            // 无锚点（首屏 / 回退后）→ 停在最新一条
            None => self.msg_list_state.scroll_to_end(),
        }
        self.data_mut().message_total = n;
        self.data_mut().oldest_seq = cursor;
        self.data_mut().has_more_history = more;
        self.data_mut().loading_older = false;
        // 这一页成为新的基线：之后的整页加载都要以它为基准比对
        self.data_mut().messages_epoch = self.data().messages_epoch.wrapping_add(1);
        // 标题要如实说明「只是已加载的一段」：分页后 total 是当前窗口条数，
        // 不是会话总条数
        self.data_mut().current_title = if more {
            format!("会话消息（已加载 {n} 条 · 还有更早）")
        } else {
            format!("会话消息（{n} 条）")
        };
        println!("[消息] 落地 {n} 条（session={session_id} 锚点={anchor_seq:?}）");
        cx.notify();
    }

    /// 回退：**本地截断**列表（把锚点消息及其后全部移除），不发任何请求。
    ///
    /// 回退的语义就是「这条消息及其后全部删除」，而锚点就在当前列表里（用户点的
    /// 就是它）——服务端已经删完了，本地按同一个稳定键截断即可，结果与重拉一致，
    /// 但零往返、零延迟。
    ///
    /// 为什么不再拉一次（早先的实现）：响应到手只改状态行 → 再发 `GET /messages`
    /// 整页替换。代价三层：① 多一次往返，就是那个「过一会儿」；② 整页替换会把
    /// 用户**上滚加载的更早页全部丢掉**（只剩最近一页）；③ 滚动位置被重置。
    /// 本地截断不动前面已加载的历史，`oldest_seq` / `has_more_history` 照旧有效。
    ///
    /// 返回 `false` = 锚点不在当前列表（理论上不会；调用方回退到拉一页兜底）。
    pub(crate) fn truncate_messages_from(
        &mut self,
        session_id: &str,
        anchor_message_id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        // 请求期间切走了 → 什么都不用做（当前列表属于另一个会话）
        if self.is_stale_for(session_id) {
            return true;
        }
        let Some(ix) = self
            .data()
            .messages
            .iter()
            .position(|m| m.id == anchor_message_id)
        else {
            return false;
        };
        let old_items = self.data().messages.len();
        Rc::make_mut(&mut self.data_mut().messages).truncate(ix);
        let n = self.data().messages.len();
        // 条数变了必须同步列表状态（item_count 在构造时固定）
        self.msg_list_state.splice(n..old_items, 0);
        self.data_mut().message_total = n;
        // 新基线：让在飞的整页加载作废（否则它会把刚截掉的尾部又贴回来）
        self.data_mut().messages_epoch = self.data().messages_epoch.wrapping_add(1);
        // 上滚游标与 has_more 不动：回退只删末尾，更早的历史仍然有效
        self.data_mut().current_title = if self.data().has_more_history {
            format!("会话消息（已加载 {n} 条 · 还有更早）")
        } else {
            format!("会话消息（{n} 条）")
        };
        // 原本贴在底部（跟随最新）→ 截断后继续贴底；在历史中段的阅读位置不动
        if self.follows_tail() {
            self.msg_list_state.scroll_to_end();
        }
        println!("[消息] 本地截断 {old_items} → {n} 条（锚点 {anchor_message_id}）");
        cx.notify();
        true
    }

    pub(crate) fn load_messages(&mut self, session_id: String, cx: &mut Context<Self>) {
        self.load_messages_with(session_id, MESSAGE_BASE, None, px(0.), cx);
    }

    /// [`Self::load_messages`] 的完整版：自带分页条数与滚动锚点。
    ///
    /// `anchor_seq`：整页替换必须重建 `GpuiListState`（条数变了不重建，虚拟列表会
    /// 越界），滚动位置随之丢失 —— 这里用「切走时顶部那条消息的 `seq`」把它找回来。
    ///
    /// `anchor_offset`：**那条消息内部的滚动偏移**。只给 `seq` 不够 ——
    /// `scroll_to(ix, 0)` 会把视口钉在那条消息的**顶部**，用户若正看长回复的中段，
    /// 切回来就整体上移（实测「在底部切走、切回来比底部高一点」「位置越高偏得越多」）。
    ///
    /// ⚠️ `seq` 在这里只作**服务端下发值的查询键**（服务端返回的 JSON 里就有它），
    /// **不由前端推断**。前端一旦要维护「本地这条对应库里哪一条」，就必然出现
    /// 「本地 0 / 库里 2」这类错位 —— 那条路走到底是一堆补丁（vite 版反复改的就是它）。
    pub(crate) fn load_messages_with(
        &mut self,
        session_id: String,
        base: usize,
        anchor_seq: Option<i64>,
        anchor_offset: gpui_kit::Pixels,
        cx: &mut Context<Self>,
    ) {
        // 不钳位：与 `restore_view_state` 同口径（那里有完整论证）。旧实现在这里把
        // 偏移钳到 1200px，长消息内部的阅读位置会被截断成"接近底部"。
        let anchor_offset = anchor_offset.max(px(0.));
        println!(
            "[消息] 重拉定位: seq={anchor_seq:?} offset={:?} base={base}",
            anchor_offset
        );
        let port = self.port;
        println!("[消息] 加载会话 {session_id}（base={base}）");
        // 发起时的世代号：落地前必须没变过（期间若快照 replace 过，这一页就是旧的）
        let epoch_at_request = self.data().messages_epoch;
        cx.spawn(async move |this, cx| {
            let url = format!(
                "http://{SERVER_HOST}:{port}/api/v1/sessions/{session_id}/messages?base={base}"
            );
            match fetch_json(url).await {
                Ok(body) => {
                    let n = body
                        .get("messages")
                        .and_then(|v| v.as_array())
                        .map(Vec::len)
                        .unwrap_or(0);
                    let more = body
                        .get("has_more")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    println!("[消息] 首屏 {n} 条（has_more={more}）");
                    cx.update(|app| {
                        let _ = this.update(app, |this, cx| {
                            // 请求期间切走了 → 丢弃（否则上一个会话的消息会顶掉当前会话的）
                            if this.is_stale_for(&session_id) {
                                return;
                            }
                            // 请求期间快照帧已经 replace 过 → 这一页是旧的，丢弃。
                            // 不丢的话会出现「快照先到（新） → 旧页后到（旧）」的覆盖，
                            // 表现是内容闪一下又变少/变旧。
                            if this.data().messages_epoch != epoch_at_request {
                                println!("[消息] 首屏 {n} 条作废（期间快照已对齐）");
                                return;
                            }
                            // 该会话正在流式：历史页 replace 会把**未落库**的占位与
                            // 增量冲掉（vite `loadSessionHistory` 的
                            // `if (streamStatus === 'streaming') return` 同口径）。
                            if this.busy() {
                                println!("[消息] 首屏 {n} 条作废（该会话正在流式）");
                                return;
                            }
                            // 落地交给唯一入口（与回退响应的落地是同一段代码）
                            this.apply_message_page(
                                &session_id,
                                &body,
                                anchor_seq,
                                anchor_offset,
                                cx,
                            );
                        });
                    });
                }
                Err(e) => {
                    println!("[消息] 拉取失败: {e}");
                    cx.update(|app| {
                        let _ = this.update(app, |this, cx| {
                            // 请求期间切走了 → 丢弃（否则失败提示 / 分页元信息会写到
                            // 当前会话上：表现为 B 的标题变成 A 的「加载失败」、
                            // B 的「加载更早」游标被清空）
                            if this.is_stale_for(&session_id) {
                                return;
                            }
                            this.data_mut().current_title = format!("加载失败：{e}");
                            // 失败时把分页元信息清掉（vite `reloadSession` 的失败
                            // 回退同口径）：否则「加载更早」会拿着作废的游标反复请求。
                            this.data_mut().oldest_seq = None;
                            this.data_mut().has_more_history = false;
                            this.set_error(format!("加载会话失败：{e}"));
                            cx.notify();
                        });
                    });
                }
            }
        })
        .detach();
    }

    /// 上滚加载更早一页（`?before_seq=<oldest_seq>`），前插并保持阅读位置。
    ///
    /// 与 Web 版 `use-session-history.loadOlder` 同口径：页基准量 [`MESSAGE_BASE`]、
    /// 游标用服务端下发的 `next_before_seq`、`has_more=false` 就不再请求。
    /// 早先的做法是「一次拉 200 条、只渲染 60 条」——更早的历史永远看不到，
    /// 拉回来的 140 条还白费。
    pub(crate) fn load_older_messages(&mut self, cx: &mut Context<Self>) {
        if self.data().loading_older || !self.data().has_more_history {
            return;
        }
        let Some(sid) = self.current_session.clone() else {
            return;
        };
        // 到链首（游标 ≤ 0）不再请求（vite `loadOlder` 的
        // `hasMore && oldestSeq > 0` 同口径）——否则会拿着 0 当 before_seq
        // 反复拉同一页。
        // 游标缺失 / 为 0 = 已经到链首（服务端在 `seq == 0` 时把 `next_before_seq`
        // 过滤成 `null`）。这里必须把「还有更早」一并落定：否则按钮会常亮而点击
        // 无效——用户实测「到了最早一条，按钮还在」。
        let Some(cursor) = self.data().oldest_seq.filter(|s| *s > 0) else {
            if self.data().has_more_history {
                self.data_mut().has_more_history = false;
                cx.notify();
            }
            return;
        };
        if self.data().messages.len() >= MAX_LOADED_MESSAGES {
            self.set_status(format!("已加载 {MAX_LOADED_MESSAGES} 条，不再往前加载"));
            cx.notify();
            return;
        }
        self.data_mut().loading_older = true;
        let port = self.port;
        self.set_status("正在加载更早的消息…".to_string());
        cx.spawn(async move |this, cx| {
            let url = format!(
                "http://{SERVER_HOST}:{port}/api/v1/sessions/{sid}/messages?base={MESSAGE_BASE}&before_seq={cursor}"
            );
            let res = fetch_json(url).await;
            let _ = this.update(cx, |this, cx| {
                // 先按**发起时的会话槽**清零，再判 stale。
                // 顺序反了会漏掉一种情况：A 上滚请求在飞时切到 B → 响应落地时
                // `data_mut()` 写的是 B 的槽、接着 stale 就直接 return，A 的
                // `loading_older` 永远停在 true → 切回 A 后按钮卡在「正在加载…」
                // 且 `load_older_messages` 早退，再也拉不动更早的消息。
                this.data_mut_of(&sid).loading_older = false;
                // 加载期间切走了 → 丢弃这一页（否则会把上一个会话的更早消息前插进来）
                if this.is_stale_for(&sid) {
                    return;
                }
                let body = match res {
                    Ok(b) => b,
                    Err(e) => {
                        this.set_error(format!("加载更早的消息失败：{e}"));
                        cx.notify();
                        return;
                    }
                };
                let arr = body
                    .get("messages")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let older: Vec<MsgRow> = arr.iter().map(parse_msg_row).collect();
                // 按 id 去重（服务端页边界可能重叠）：保留前插的那份
                let known: std::collections::HashSet<String> = this
                    .data_or_empty(&sid)
                    .messages
                    .iter()
                    .map(|m| m.id.clone())
                    .filter(|id| !id.is_empty())
                    .collect();
                let mut merged: Vec<MsgRow> = older
                    .into_iter()
                    .filter(|m| m.id.is_empty() || !known.contains(&m.id))
                    .collect();
                let added = merged.len();
                merged.extend((*this.data().messages).iter().cloned());
                this.data_mut().oldest_seq = body.get("next_before_seq").and_then(|v| v.as_i64());
                this.data_mut().has_more_history = body
                    .get("has_more")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                this.data_mut().messages = Rc::new(merged);
                // 用 `splice` **前插**，而不是重建 `ListState`：
                // 1. 重建会丢掉**所有已测量高度** → 整列表按估算值重排 → 视口跳
                //    （用户实测「加载更早之后画面会跳一下」的根因之一）；
                // 2. `splice(0..0, added)` 由 gpui 保持滚动锚点
                //    （同 `MessageScrollerState::prepend` 的语义），不需要手动
                //    `scroll_to`——手写那版还把 `offset_in_item` 丢成 0，用户若正停在
                //    某条中间，会被对齐到条目顶部（几十~几百像素的跳变）。
                // 3. 程序 splice 不触发滚动监听，`msg_scrolled_up` 原值保持（上滚中仍是
                //    true），后续 delta 不会把视图拽回底部。
                if added > 0 {
                    // ⚠️ 用 `splice` 前插，**不要** `reset`（它会清空
                    // `logical_scroll_top` 并把所有测量缓存丢成估值，每加载一页整表
                    // 按估值重排 → 新高度测出来后位置再变一次）。
                    //
                    // `splice(0..0, added)` 会把 `logical_scroll_top.item_ix` 自动
                    // +added —— 正好跟着同一条消息走，用户正看着的那一行纹丝不动。
                    // 与官方 `MessageScrollerState::prepend` 同一语义。
                    this.msg_list_state.splice(0..0, added);
                }
                this.data_mut().message_total = this.data().messages.len();
                // 标题跟着走（「还有更早」随 has_more 出现/消失）
                this.data_mut().current_title = if this.data().has_more_history {
                    format!(
                        "会话消息（已加载 {} 条 · 还有更早）",
                        this.data().messages.len()
                    )
                } else {
                    format!("会话消息（{} 条）", this.data().messages.len())
                };
                this.set_status(if added > 0 {
                    format!("已加载 {added} 条更早的消息")
                } else {
                    "没有更早的消息了".to_string()
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// 显式停止当前轮：`POST /chat/streams/{id}/cancel`（ADR-036 的结构性取消
    /// 在服务端置位，客户端断线**不**取消——本地助手跑完再取）。
    ///
    /// 三条落地细节，缺一条用户就会觉得「点了停止没反应」：
    /// 1. **看响应体的 `status`**：`no_active_stream` = 服务端权威判定「这条会话
    ///    没有活跃轮」→ 本地 `busy()` 是脏的，必须就地校正。早先只看 HTTP 200，
    ///    于是这种情况下按钮一直停在「停止」，再点几次都一样（用户实测「点了
    ///    两次都中止不了」）。
    /// 2. **取消命中也要兜底**：`turn_state(idle)` 走有界事件总线（尽力而为，实测
    ///    高峰时大量「消费落后于到达」并被丢弃），丢一条 idle 就让按钮永久卡住。
    ///    快照帧里的 `turn.state` 是服务端权威值（ADR-045），强制重订阅即可收敛。
    /// 3. 取消后可能紧接着起**自动轮**（后台任务汇总 / 压缩续跑），按钮又会变回
    ///    「停止」——那是另一条轮，状态行如实说明（见 `turn_state` 分支），
    ///    不再让它看起来像「停止没生效」。
    pub(crate) fn stop_current_turn(&mut self, cx: &mut Context<Self>) {
        let Some(sid) = self.current_session.clone() else {
            return;
        };
        let port = self.port;
        self.set_status("正在停止…".to_string());
        let sid_for_snapshot = sid.clone();
        let sid_for_reconcile = sid.clone();
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/chat/streams/{sid}/cancel");
            let res = post_json(url, serde_json::json!({})).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(body) => {
                        let status = body
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        if status == "no_active_stream" {
                            // 服务端权威：没有活跃轮 → 本地两路状态是脏的，就地清掉
                            if this.current_session.as_deref() == Some(sid_for_snapshot.as_str()) {
                                this.streaming = false;
                                this.turn_running = false;
                            }
                            this.running_sessions.remove(&sid);
                            this.set_status(format!("没有进行中的轮（已校正本地状态）· {sid}"));
                        } else {
                            this.set_status(format!("停止中… · {sid}"));
                        }
                        // 无条件拉一帧权威快照：命中也可能是**自动轮**被停，
                        // 用户轮早已结束；不校正就只能等一条可能被丢掉的事件。
                        this.subscribe_session(sid_for_snapshot.clone(), true, cx);
                    }
                    Err(e) => this.set_error(format!("停止失败：{e}")),
                }
                cx.notify();
            });
        })
        .detach();
        self.spawn_turn_state_reconcile(sid_for_reconcile, cx);
    }

    /// 取消之后**兜底校正**轮状态：隔几秒强制重拉一帧快照，直到本地不再「忙」。
    ///
    /// 为什么必须有这条路径：`turn_state` 的唯一投递通道是有界事件总线
    /// （尽力而为，满了就丢并计数）。实测一轮长任务期间日志里满是「消费落后于
    /// 到达」，丢一条 `idle` 就让停止按钮永久停在「停止」——用户再点也只是重复
    /// 取消一条已经不存在的轮。快照帧是唯一不依赖事件必达的收敛入口。
    pub(crate) fn spawn_turn_state_reconcile(&mut self, sid: String, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for delay in [1u64, 2, 3] {
                sleep_secs(delay).await;
                let busy = this
                    .update(cx, |this, cx| {
                        let busy =
                            this.current_session.as_deref() == Some(sid.as_str()) && this.busy();
                        if busy {
                            this.subscribe_session(sid.clone(), true, cx);
                        }
                        busy
                    })
                    .unwrap_or(false);
                if !busy {
                    break;
                }
            }
        })
        .detach();
    }

    /// 切页：**侧栏点击与自动化 `switch_tab` 共用这一份**。
    ///
    /// 「首次进入才补拉」的逻辑必须住在这里。早先它内联在侧栏的 `on_click` 闭包
    /// 里，于是点侧栏会拉数据、而自动化 `switch_tab` 只改 `view` 不拉 —— 两条
    /// 路径分叉，验证结论随即失真（ADR-052 D8 的实例，实测踩过：文件页树一直空）。
    /// 切换外观：改全局色板 + 同步组件库 `ThemeMode` + 持久化 + 重绘。
    ///
    /// 组件库控件（`Input` / `Textarea` / 按钮）走它自己的 `Theme`，不同步切就会
    /// 出现「天演是羊皮纸、输入框还是深灰」的割裂。
    ///
    /// `window` 为 `None` 时（自动化端口调用）只改全局主题，不碰窗口局部状态。
    pub(crate) fn apply_theme_with(
        &mut self,
        kind: ThemeKind,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        set_theme(kind);
        Theme::change(
            match kind {
                ThemeKind::Parchment => ThemeMode::Light,
                _ => ThemeMode::Dark,
            },
            window,
            cx,
        );
        // 必须在 `Theme::change` **之后**：它内部会重装 text view 默认样式，用组件库
        // 内置色值把 Markdown 的行内代码 / 代码块底色盖回去（详见 `sync_component_theme`）。
        crate::theme::sync_component_theme(kind.palette(), cx);
        save_theme_pref(kind);
        cx.notify();
    }

    /// 切换**块体风格**（会话里的思考块 / 工具卡 / 后台事件行）。
    ///
    /// 与 [`Self::apply_theme_with`] 的区别：皮肤只影响我们自己画的会话块，组件库
    /// 控件没有"块"的概念，所以**不碰 `ThemeMode` / `sync_component_theme`**，也
    /// 不需要 `window` —— 两个维度正交的好处正在这里：换形状不必重装组件主题。
    ///
    /// 与配色共用 `gui_prefs.json`，但写的是不同的键（`block_skin`），读写都走
    /// 「读-改-写」合并，不会互相抹掉（见 `theme::load_prefs`）。
    pub(crate) fn apply_skin_with(&mut self, kind: BlockSkinKind, cx: &mut Context<Self>) {
        set_skin(kind);
        save_skin_pref(kind);
        cx.notify();
    }

    // 内建截图依赖 gpui 的 `test-support`（`Window::render_to_image` 是 cfg 门控的），
    // 所以本方法也必须同样门控 —— 否则默认构建找不到那个方法。
    #[cfg(feature = "screenshot")]
    pub(crate) fn screenshot_to(
        &mut self,
        path: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let handle = self.window_handle;
        let target = path.clone();
        let size = handle
            .update(cx, move |_, window, _cx| {
                let img = window
                    .render_to_image()
                    .map_err(|e| format!("渲染当前帧失败：{e}"))?;
                let (w, h) = (img.width(), img.height());
                img.save(&target)
                    .map_err(|e| format!("写 PNG 失败（{target}）：{e}"))?;
                Ok::<(u32, u32), String>((w, h))
            })
            .map_err(|e| format!("窗口已关闭，无法截图：{e}"))??;

        self.last_screenshot = Some((path, size.0, size.1));
        cx.notify();
        Ok(())
    }

    /// 拉本会话的 token 汇总与最近一次请求性能（输入卡片底部统计行）。
    ///
    /// 对应 Web 版两个接口：
    /// - `/usage/stats?days=0&session_id=` 按会话聚合 `usage_logs`（全时段，与消息分页无关）
    /// - `/usage/recent?limit=1&session_id=` 最近一条样本（ttft / 时长 / 输出 token）
    ///
    /// 失败**静默保留旧值**：统计条是观测面，不能因一次抖动把已有数字清空。
    /// 异步回调落地前的会话守卫。
    ///
    /// 请求发出后用户可能已经切走——此时**必须丢弃**这份结果，否则上一个会话的
    /// 数据会写进当前会话（实测场景：快速连点两个会话，第一个的响应后到，
    /// 消息列表 / 待办 / 审批 / 用量就会短暂串台，看到的是别人的内容）。
    /// 只认 `current_session`，不看 `open_tabs`：Tab 里留着不等于「还看着它」。
    pub(crate) fn is_stale_for(&self, session: &str) -> bool {
        self.current_session.as_deref() != Some(session)
    }

    /// 当前会话的数据（只读）。槽位缺失时给一份空数据。
    ///
    /// 正常流程里 `open_session` / `start_new_session` 已经插好槽位，缺失说明装配漏了；
    /// 渲染路径不 unwrap（否则整块界面空白），只退化成空值。
    pub(crate) fn data(&self) -> &SessionData {
        let key = self.current_session.as_deref().unwrap_or_default();
        self.session_state.get(key).unwrap_or(&self.empty_data)
    }

    /// 当前会话的数据（可变；槽位不存在就插入）。
    pub(crate) fn data_mut(&mut self) -> &mut SessionData {
        let key = self.current_session.clone().unwrap_or_default();
        self.session_state.entry(key).or_default()
    }

    /// **指定会话**的数据（可变；槽位不存在就插入）。
    ///
    /// 异步落地必须走这个 —— `sid` 是发起请求时捕获的会话 id。只有「写当前会话」
    /// 才用 [`Self::data_mut`]；这条约定是本次分区改动的核心：写路径一律带 `sid`，
    /// 于是「写错会话」在结构上不再可能。
    pub(crate) fn data_mut_of(&mut self, sid: &str) -> &mut SessionData {
        self.session_state.entry(sid.to_string()).or_default()
    }

    /// **指定会话**的数据（只读；没有槽位 → `None`）。
    ///
    /// 用于「读别人的会话」（左栏问号 / 后台任务角标这类跨会话说读）。
    pub(crate) fn data_of(&self, sid: &str) -> Option<&SessionData> {
        self.session_state.get(sid)
    }

    /// **指定会话**的数据（只读；没有槽位就给空数据）。
    ///
    /// 与 [`Self::data_of`] 的区别：消息处理里 90% 是「有就读、没有当空」，
    /// 让调用方写 `Option` 分支只会把代码淹掉。空数据由 `empty_data` 兜底。
    pub(crate) fn data_or_empty(&self, sid: &str) -> &SessionData {
        self.session_state.get(sid).unwrap_or(&self.empty_data)
    }

    /// 写某会话的挂起追问态（**唯一写入口**）。
    ///
    /// 三个字段必须**成组**改：`clarification` 是问题清单，`clarify_answers` 与它
    /// 等长，`clarify_tab` 指向其中某一屏 —— 任一个单独写，卡片就会「答第 2 题时
    /// 提交的是第 1 题的答案」。
    ///
    /// 为什么必须收成一个方法：追问态是**服务端事实**的镜像（`POST /chat/answer`
    /// 按 `session_id` 找等待通道）。客户端此前有 4 处各自 `data_mut()` 写入，
    /// 其中流式 `tool_call`（`ask_user`）那处写的是**当前会话**：别的会话的追问
    /// 于是显示在当前会话上；用户对着它提交，答案送给了错误的会话（服务端
    /// `no_pending` 静默 200），而**真正挂着的那一轮永远等不到回答**。
    /// 写路径统一带 `sid` 之后，「写错会话」在结构上不再可能（守卫见
    /// `mod clarify_owner_tests`）。
    ///
    /// `sid` 一律用**事件或请求自带的会话 id**；当前会话的写入也走这里（传
    /// `current_session` 的值），不另开一条「写当前」的路径。
    pub(crate) fn set_clarification(
        &mut self,
        sid: &str,
        questions: Option<Vec<(String, Vec<String>)>>,
    ) {
        apply_clarification_state(self.data_mut_of(sid), questions);
    }
    /// 当前会话是否「有轮在跑」—— 按钮 / 输入闸门的**唯一**判据。
    ///
    /// 两路**并联**（vite `isStreaming || turnRunning` 同口径）：
    /// - `streaming`：本地视角（`send_text` 置真；本轮 assistant 权威消息 / error 置假）；
    /// - `turn_running`：服务端视角（`turn_state` 事件 + 快照帧的 `turn.state`）。
    ///
    /// 为什么要并联而不是合并成一个字段：合并时后到的覆盖先到的，而这两路
    /// **到达顺序无法保证**（收尾的 `turn_state(idle)` 与 assistant 消息边界走两条
    /// 不同投递路径，实测 idle 先到）。并联之后任一说「在跑」就是跑，谁也不会
    /// 把另一个覆盖成「已结束」—— 这正是用户报的「工具执行期间按钮变回发送、
    /// 误判本轮结束」。
    pub(crate) fn busy(&self) -> bool {
        self.streaming || self.turn_running
    }

    /// 写状态行（**唯一入口**）。
    ///
    /// 为什么收成一个方法：早先 28 处直接 `self.status = …` 散落各处，其中错误路径
    /// 常被下一次轮询覆盖掉。收敛之后语义清晰——**普通状态走这里**，
    /// **错误走 [`Self::set_error`]**（同时进 toast，粘住 10s）。
    pub(crate) fn set_status(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
    }

    /// 推一条瞬时提示（右上角 toast）。
    ///
    /// 同文本去重：3s 轮询会把同一个错误反复写进来，不去重就是刷屏。
    /// 最多留 5 条（超出丢最早的）。
    pub(crate) fn push_notice(&mut self, text: impl Into<String>, is_err: bool) {
        let text = text.into();
        if text.trim().is_empty() {
            return;
        }
        if self
            .notices
            .iter()
            .any(|n| n.text == text && n.is_err == is_err)
        {
            return;
        }
        self.notices.push(Notice {
            text,
            is_err,
            at: std::time::Instant::now(),
        });
        if self.notices.len() > 5 {
            self.notices.remove(0);
        }
    }

    /// 错误：状态行**照旧更新**（既有断言/状态栏兼容）+ 进 toast 粘住 10s。
    ///
    /// 为什么两者都要：状态行会被下一次轮询覆盖，toast 不会——错误必须留得住。
    pub(crate) fn set_error(&mut self, msg: impl Into<String>) {
        let m = msg.into();
        self.set_status(m.clone());
        self.push_notice(m, true);
    }

    /// 清掉过期提示（由 3s 轮询 tick 调用）。
    pub(crate) fn expire_notices(&mut self) {
        self.notices.retain(|n| {
            let ttl = if n.is_err { 10 } else { 4 };
            n.at.elapsed() < std::time::Duration::from_secs(ttl)
        });
    }

    /// 裁掉超上限的**最早**消息，并把上滚游标同步到新的首条。
    ///
    /// 为什么必须同步游标：`oldest_seq` 是「加载更早」的 `before_seq`。头部被裁掉
    /// 后若不更新，下一次加载会用失效的老游标再拉一遍**已经被丢掉**的那段（被 id
    /// 去重挡住，但白跑一次请求，用户点「加载更早」看起来没反应）。
    /// 游标取 `MsgRow.seq`（与数据同源），而不是响应里的 `next_before_seq`
    /// —— 后者在裁剪之后就失准了。
    fn trim_loaded_front(&mut self, next: &mut Vec<MsgRow>) {
        if next.len() <= crate::MAX_LOADED_MESSAGES {
            return;
        }
        let drop_n = next.len() - crate::MAX_LOADED_MESSAGES;
        next.drain(..drop_n);
        if let Some(first) = next.first() {
            if first.seq > 0 {
                self.data_mut().oldest_seq = Some(first.seq);
                // 前面确实还有（我们刚把它裁掉了），上滚入口保持可见
                self.data_mut().has_more_history = true;
            }
        }
    }

    /// 写入会话累计并驱动统计行的**数字滚动**（260ms 缓出）。
    ///
    /// 为什么要有动画：这组数每步刷新一次（`request_perf` 事件同帧带出），直接跳变
    /// 看起来像「数据在闪」；插值滚动让眼睛跟得上「又涨了多少」。
    ///
    /// 分工：`session_usage` 始终是**权威值**（`/state` 断言与发送判据读它），
    /// `usage_shown` 只是它的插值中间帧（`None` = 直接显示权威值）。世代号
    /// `usage_anim_epoch` 让「后到的新值」顶掉正在跑的动画，不会两个任务同时写。
    pub(crate) fn set_session_usage(&mut self, next: (u64, u64, u64), cx: &mut Context<Self>) {
        let prev = {
            let d = self.data();
            d.usage_shown.or(d.session_usage).unwrap_or((0, 0, 0))
        };
        self.data_mut().session_usage = Some(next);
        if prev == next {
            // 数值没变（同一帧重复到达 / 首次回填）：不用动画，直接显示权威值
            self.data_mut().usage_shown = None;
            return;
        }
        self.usage_anim_epoch = self.usage_anim_epoch.wrapping_add(1);
        let epoch = self.usage_anim_epoch;
        self.data_mut().usage_shown = Some(prev);
        const DUR_MS: f32 = 260.0;
        cx.spawn(async move |this, cx| {
            let start = std::time::Instant::now();
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(16))
                    .await;
                let p = (start.elapsed().as_secs_f32() * 1000.0 / DUR_MS).min(1.0);
                // 缓出（ease-out cubic）：起步快、收尾稳 —— 数字滚动末尾不会「刹车」
                let e = 1.0 - (1.0 - p).powi(3);
                let done = this
                    .update(cx, |this, cx| {
                        if this.usage_anim_epoch != epoch {
                            return true; // 被新动画顶掉：这个任务自行退出
                        }
                        if p >= 1.0 {
                            this.data_mut().usage_shown = None; // 收尾：回到权威值
                        } else {
                            this.data_mut().usage_shown = Some((
                                lerp_u64(prev.0, next.0, e),
                                lerp_u64(prev.1, next.1, e),
                                lerp_u64(prev.2, next.2, e),
                            ));
                        }
                        cx.notify();
                        p >= 1.0
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn load_session_usage(&self, cx: &mut Context<Self>) {
        let Some(sid) = self.current_session.clone() else {
            return;
        };
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let stats = fetch_json(format!(
                "http://{SERVER_HOST}:{port}/api/v1/usage/stats?days=0&session_id={sid}"
            ))
            .await
            .ok();
            let recent = fetch_json(format!(
                "http://{SERVER_HOST}:{port}/api/v1/usage/recent?limit=1&session_id={sid}"
            ))
            .await
            .ok();
            let usage = stats
                .as_ref()
                .and_then(|b| b.get("total"))
                .map(|t| {
                    (
                        t.get("uncached_input")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        t.get("cached_input").and_then(|v| v.as_u64()).unwrap_or(0),
                        t.get("completion_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                    )
                })
                .filter(|(a, b, c)| a + b + c > 0);
            let perf = recent
                .as_ref()
                .and_then(|b| b.get("samples"))
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .and_then(|s| {
                    let duration = s.get("duration_ms").and_then(|v| v.as_i64())?;
                    if duration < 0 {
                        return None;
                    }
                    let ttft = s
                        .get("ttft_ms")
                        .and_then(|v| v.as_i64())
                        .filter(|v| *v >= 0);
                    let completion = s
                        .get("completion_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    Some((ttft, duration, completion))
                });
            let _ = this.update(cx, |this, cx| {
                // 切走了就丢弃（否则上一个会话的用量 / 性能写进当前会话）
                if this.is_stale_for(&sid) {
                    return;
                }
                // 回填也走动画入口：它带来的同样是「权威值变了」，两种来源
                // （每步事件 / 打开会话回填）不该走两套显示逻辑。
                match usage {
                    Some(u) => this.set_session_usage(u, cx),
                    None => {
                        this.data_mut().session_usage = None;
                        this.data_mut().usage_shown = None;
                    }
                }
                this.data_mut().request_perf = perf;
                cx.notify();
            });
        })
        .detach();
    }
}

/// 线性插值（统计行数字滚动用）：`e` 已含缓动，这里只负责取整。
/// 构造消息列表状态（**唯一入口**）。
///
/// 口径对齐 `gpui_component::message_scroller`（同仓专做「流式消息 + 前插分页」的
/// 官方实现，零 workaround）：`ListAlignment::Top` + `FollowMode::Tail` +
/// 400px overdraw，位置**全部交给引擎**，应用侧只问一个派生问题
/// （[`ClientApp::follows_tail`]）。
///
/// 刻意**不**做的三件事（都是被官方实现反证掉的旧补丁）：
///
/// 1. **不 `measure_all()`**：官方不预测量，靠布局期按需测量。全量测量会在
///    切会话 / 加载更早时把一页 50 条 markdown 全渲染一遍，`measuring_behavior`
///    还会被「宽度变化 ⇒ 重置」反复复位 —— 抖动与卡顿都从这里来。
/// 2. **不 `with_uniform_item_height()`**：给未测量项塞一个估值会让
///    `summary().height` 在「估值 / 真值」之间来回跳，而 `scroll()` 的
///    `scroll_max` 与布局的 `rendered_height` 是两次独立计算 —— 两次不一致就是
///    用户看到的「跳跃」。跨未测量项的误差由 `scroll()` 的**逐项行走** patch 兜住
///    （退回 `size_hint` / 600px 兜底，误差局限在一条之内）。
/// 3. **`overdraw` 不加大**：官方就是 400。加大只是把「边界单帧不一致」的窗口推开，
///    代价是每帧多渲染几屏 markdown；真正的病根是上面两条。
///
/// `ListAlignment::Top` 而非 `Bottom`：`Bottom` 下 `logical_scroll_top = None` 表示
/// 贴底，而 `scroll()` 里「贴底时滚一格会被吞掉」那句会让上滚的第一步失效；
/// `Top` 的位置始终是明确的 `(item_ix, offset_in_item)`，前插只需把 `item_ix` 后移
/// （渲染也只依赖 `item_ix`，不依赖前面各项的累计高度）。
///
/// 0.3.15 起**不再预置视口高**（原来靠 vendor patch 的 `seed_viewport_height`）：
/// 上游重写了 overdraw / backfill 与 pending anchor（`test_unready_overdraw_and_backfill_
/// preserve_scroll_anchor` 等一整套用例），首帧视口高的计算不再依赖「拿 overdraw 当视口高」。
/// 先按官方口径跑；若「首次打开会话闪一下」复现，再评估重打该 patch。
/// 参数 `seed_viewport_h` 保留：调用方（restore 路径）仍算真实视口高，语义不清可以随时接回。
pub(crate) const MSG_LIST_OVERDRAW: f32 = 400.;

/// 追问态写入的**数据语义**（纯函数；[`ClientApp::set_clarification`] 的唯一实现）。
///
/// 不变量：`clarify_answers` 与 `clarification` **等长**、`clarify_tab` 落在合法屏内。
/// 三个字段必须一起动 —— 只改其中一个的后果是「答第 2 题时提交的是第 1 题的答案」。
///
/// 抽成模块级纯函数是为了可测：`SessionData` 能直接 `default()` 构造，而 `ClientApp`
/// 需要 GPUI 上下文（测试里造不出来）。**会话归属不在这里**：它由调用方传进来的
/// `&mut SessionData` 决定，写入点一律是 `data_mut_of(sid)`
/// （见 `ClientApp::set_clarification` 的文档）。
fn apply_clarification_state(d: &mut SessionData, questions: Option<Vec<(String, Vec<String>)>>) {
    match questions {
        Some(qs) => {
            let n = qs.len();
            if d.clarification.as_ref() != Some(&qs) {
                d.clarification = Some(qs);
                d.clarify_answers = vec![String::new(); n];
                d.clarify_tab = 0;
            } else {
                // 同一份问题重复到达（订阅快照帧每帧都带一遍）：保留已选答案，只把
                // 长度补齐 —— 旧版本串台留下的 `clarify_answers` 可能与问题数不符，
                // 那时 `clarify_answer_of` 会取到空串（等于把空答案回给模型）。
                d.clarify_answers.resize(n, String::new());
                if d.clarify_tab > n {
                    d.clarify_tab = n;
                }
            }
        }
        None => {
            d.clarification = None;
            d.clarify_answers.clear();
            d.clarify_tab = 0;
        }
    }
}

/// 快照帧落地时，分页元信息（`oldest_seq` + `has_more_history`）取哪一份。
///
/// 规则：**只有窗口真被替换**才取服务端的；否则保持本地那份。
///
/// 为什么：这两个字段描述的是**本地已加载窗口**的头部边界，而上滚加载会把窗口往前
/// 扩展（游标跟着移到新的首条）。快照帧的窗口恒为「最近 `SNAPSHOT_PAGE` 条」，它的
/// `has_more` 是**那个窗口**的属性。窗口没被替换（流式中保护 / 消息为空）却拿它覆盖，
/// 结果就是「已经翻到会话第一条，一帧快照把『还有更早』打回来」——表现为到底之后
/// 「加载更早」按钮反复出现（用户实测）。
///
/// 参数成对传入、成对返回：这两个值**必须一起更新**。只改其中一个会留下
/// 「`has_more == true` 而游标为 `None`」的不一致态——那时按钮常亮、点了却什么都不做。
fn paging_after_snapshot(
    window_replaced: bool,
    local: (Option<i64>, bool),
    snapshot: (Option<i64>, bool),
) -> (Option<i64>, bool) {
    if window_replaced {
        snapshot
    } else {
        local
    }
}

pub(crate) fn new_msg_list_state(
    item_count: usize,
    scrolled_up: Rc<std::cell::Cell<bool>>,
    seed_viewport_h: Pixels,
) -> GpuiListState {
    let state = GpuiListState::new(item_count, ListAlignment::Top, px(MSG_LIST_OVERDRAW));
    state.set_follow_mode(gpui_kit::FollowMode::Tail);
    let _ = seed_viewport_h;
    // 新构造 / 重置后一律贴底（`scrolled_up = false`）
    scrolled_up.set(false);
    state.set_scroll_handler(move |event, _window, _cx| {
        // 「是否滚离底部」取引擎的显式意图（`FollowMode::Tail` 的开 / 关），
        // 不做任何「是否在底部」的位置推算 —— 那个推算依赖 `summary().height`，
        // 未测量项会让它失真（历史上就是这条把人反复拽回底部）。
        scrolled_up.set(!event.is_following_tail);
    });
    state
}

/// 重置项数并复位「上滚」标志（`reset` 不碰 handler，监听继续有效）。
pub(crate) fn reset_msg_list_state(
    state: &GpuiListState,
    item_count: usize,
    scrolled_up: &Rc<std::cell::Cell<bool>>,
) {
    state.reset(item_count);
    // `reset` 只清位置与测量缓存，不动 `follow_state`；显式补一次与官方
    // `MessageScrollerState::reset` 同口径（重置后必然是「跟最新」的语境）。
    state.set_follow_mode(gpui_kit::FollowMode::Tail);
    // Top 对齐不自动贴底，重置后显式回到底部（新会话/切会话的期望位置）
    state.scroll_to_end();
    scrolled_up.set(false);
}

fn lerp_u64(from: u64, to: u64, e: f32) -> u64 {
    let f = from as f64;
    let t = to as f64;
    (f + (t - f) * e as f64).round().max(0.0) as u64
}

/// 把增量并入 `segs` 末尾同类段；类型不同就新起一段。
///
/// 段合并规则与 Web 版一致（`MessageSegments.tsx`：连续 `thinking` 合并成一个
/// 折叠块、连续 `text` 合并成一个 Markdown 块）——流式增量天然是「一段连续
/// 同类型」，所以这里只需看最后一段。
fn push_seg_delta(segs: &mut Vec<Seg>, delta: &str, thinking: bool) {
    match (thinking, segs.last_mut()) {
        (true, Some(Seg::Thinking(t))) => t.push_str(delta),
        (false, Some(Seg::Text(t))) => t.push_str(delta),
        _ => segs.push(if thinking {
            Seg::Thinking(delta.to_string())
        } else {
            Seg::Text(delta.to_string())
        }),
    }
}

/// 一条服务端消息 → 界面行。
///
/// 历史首屏、上滚分页、边界事件（压缩点 / System 通知）**共用这一份**口径——
/// 三处各写一遍字段映射，迟早漂移出「历史里有、推送来的没有」这类问题。
pub(crate) fn parse_msg_row(m: &serde_json::Value) -> MsgRow {
    let (segs, tool_calls) = parse_segments(m);
    MsgRow {
        id: m
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        seq: m.get("seq").and_then(|v| v.as_i64()).unwrap_or(0),
        role: m
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("?")
            .to_string(),
        text: segments_body_text(m).into(),
        segs,
        tool_calls,
        compression: m
            .get("compression_marker")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        usage: parse_msg_usage(m),
        images: parse_msg_images(m),
        ts: parse_msg_ts(m),
    }
}

/// `message` 边界事件该走哪条路径（结构判据，单测钉住）。
///
/// 三种消息混在同一个事件名里，早先只处理了第一种，于是压缩点和 System 通知
/// 被静默丢弃（用户实测「58% → 2%，一个压缩点都没有」）。
#[derive(Debug, PartialEq)]
pub(crate) enum BoundaryMessageAction {
    /// 流末尾的 assistant 全文 → 替换最后一条占位（内容与工具段以它为准）
    ReplaceAssistant,
    /// 压缩点（user 锚定但带 `compression_marker`）/ System 通知 → **追加新行**
    AppendBoundary,
    /// 普通 user 等 → 不动（乐观渲染已经显示过一次，重复插入就是两条）
    Ignore,
}

/// 边界消息（压缩点 / System 通知）的插入位置：按 `seq` 升序插入。
///
/// 本地的「未落库占位」（`seq == 0`，流式期间刚开的那一行）永远排在末尾 ——
/// 它们是这一轮**最新**的内容，任何已落库消息（seq > 0）都在它们之前。
pub(crate) fn boundary_insert_pos(rows: &[MsgRow], seq: i64) -> usize {
    if seq <= 0 {
        return rows.len();
    }
    rows.iter()
        .position(|m| m.seq == 0 || m.seq > seq)
        .unwrap_or(rows.len())
}

/// 权威 assistant 消息该落到哪一行（`None` = 不动）。
///
/// 为什么不能盲取「最后一条 assistant」：一轮多步里 `message` 边界可能**晚于**
/// 下一步的 `thought` 到达（思考先流、落库推送后到），此时最后一条是「下一步的
/// 思考占位」；盲替换会把它覆盖成上一步的工具卡 —— 上一步的流式行残留、下一步
/// 的思考丢失，界面表现为**同一轮重复显示**（用户实测：点「停止」后多出一份
/// 「思考过程 + 执行命令」，且多出那份的工具卡停在 `...`）。
///
/// 匹配优先级：
/// 1. `id` 相同（重放 / 快照重推，天然幂等）；
/// 2. `tool_call` id 集合相同（同一步的本地流式行）；
/// 3. 最后一条是**空占位**（无 segs、无工具）；
/// 4. 其余 → 不动（宁可这次少更新，也不覆盖别的步骤）。
pub(crate) fn authoritative_target(
    rows: &[MsgRow],
    id: Option<&str>,
    tool_ids: &[String],
) -> Option<usize> {
    if let Some(id) = id {
        if let Some(ix) = rows.iter().position(|m| !m.id.is_empty() && m.id == id) {
            return Some(ix);
        }
    }
    if !tool_ids.is_empty() {
        if let Some(ix) = rows.iter().rposition(|m| {
            m.role == "assistant"
                && m.tool_calls.len() == tool_ids.len()
                && m.tool_calls
                    .iter()
                    .all(|t| tool_ids.iter().any(|i| i == &t.id))
        }) {
            return Some(ix);
        }
    }
    let last = rows.len().checked_sub(1)?;
    let m = &rows[last];
    if m.role == "assistant" && m.segs.is_empty() && m.tool_calls.is_empty() {
        return Some(last);
    }
    None
}

/// 权威消息里的工具**不带结果**（服务端把结果存成独立的 `tool` 消息），而本地
/// 已通过 `observation` 事件回填过耗时 / 错误 —— 直接覆盖会让工具卡退回「进行中」
/// （`...`）。这里只补空位，权威侧已有的值优先。
pub(crate) fn merge_tool_results(incoming: Vec<ToolCall>, local: &[ToolCall]) -> Vec<ToolCall> {
    incoming
        .into_iter()
        .map(|mut t| {
            if let Some(prev) = local.iter().find(|p| p.id == t.id) {
                if t.result.is_none() {
                    t.result = prev.result.clone();
                }
                if t.duration_ms.is_none() {
                    t.duration_ms = prev.duration_ms;
                }
                if t.error.is_none() {
                    t.error = prev.error.clone();
                }
            }
            t
        })
        .collect()
}

/// 判定一条 `message` 事件的落点。
pub(crate) fn classify_boundary_message(role: &str, is_marker: bool) -> BoundaryMessageAction {
    if role == "assistant" {
        BoundaryMessageAction::ReplaceAssistant
    } else if is_marker || role == "system" {
        BoundaryMessageAction::AppendBoundary
    } else {
        BoundaryMessageAction::Ignore
    }
}

#[cfg(test)]
mod step_boundary_tests {
    //! 「一步一条消息」判据的回归（用户报的「流式结束后工具调用全不见」的根因）。
    //!
    //! 为什么用单测而不是 UI 断言：这条逻辑只看数据结构（segs / tool_calls 的形态），
    //! 而真实流式要等 LLM 返回、还要截图比对边界，成本高且不稳定。判据本身是纯函数，
    //! 单测能钉住四类形态。
    // ⚠️ 不要写 `use super::*`：bin crate 根是 `main.rs`，glob 会拉进整棵模块树，
    // `#[test]` 宏展开时直接撞 `recursion_limit`（实测报
    // “recursion limit reached while expanding `#[test]`”）。只显式导入需要的类型。
    use crate::app::{
        authoritative_target, boundary_insert_pos, classify_boundary_message, merge_tool_results,
        BoundaryMessageAction,
    };
    use crate::types::{MsgRow, Seg, ToolCall};
    use crate::ClientApp;

    fn tool(id: &str, done: bool) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            name: "read_file".to_string(),
            arguments: "{}".to_string(),
            presentation: "read".to_string(),
            result: if done { Some("ok".to_string()) } else { None },
            duration_ms: if done { Some(12) } else { None },
            error: None,
        }
    }

    fn row(segs: Vec<Seg>, tools: Vec<ToolCall>) -> MsgRow {
        MsgRow {
            id: String::new(),
            seq: 0,
            role: "assistant".to_string(),
            text: "".into(),
            segs,
            tool_calls: tools,
            compression: false,
            usage: None,
            images: Vec::new(),
            ts: None,
        }
    }
    fn row_seq(seq: i64) -> MsgRow {
        let mut m = row(Vec::new(), Vec::new());
        m.seq = seq;
        m
    }

    /// 回归（用户实测：切回会话后「这一轮没有结束 / 时间倒挂」）。
    ///
    /// 压缩点事件可能**晚于**它之后的消息到达（切回时的事件重放、落库即推与流式
    /// 交错）。早先 `append_boundary_message` 无条件 push 到末尾 → 压缩点落在
    /// 它之后的消息下面，看起来像把这一轮劈成了两半。
    #[test]
    fn boundary_message_inserts_by_seq_not_append() {
        let mut rows = vec![row_seq(4400), row_seq(4450)];
        let pos = boundary_insert_pos(&rows, 4436);
        assert_eq!(pos, 1, "压缩点(4436) 必须落在 4450 之前，而不是追加到末尾");
        rows.insert(pos, row_seq(4436));
        let seqs: Vec<i64> = rows.iter().map(|m| m.seq).collect();
        assert_eq!(seqs, vec![4400, 4436, 4450], "插入后整表保持 seq 升序");
    }

    #[test]
    fn boundary_message_stays_before_local_placeholder() {
        // 本地未落库占位（seq=0）代表「这一轮最新内容」→ 边界消息插在它之前
        let rows = vec![row_seq(4400), row_seq(0)];
        assert_eq!(boundary_insert_pos(&rows, 4436), 1);
    }

    #[test]
    fn empty_placeholder_is_not_closed() {
        assert!(!ClientApp::step_closed(&row(Vec::new(), Vec::new())));
    }

    #[test]
    fn boundary_event_assistant_replaces_placeholder() {
        assert_eq!(
            classify_boundary_message("assistant", false),
            BoundaryMessageAction::ReplaceAssistant
        );
    }

    #[test]
    fn boundary_event_compression_marker_is_appended() {
        // 压缩点是 user 锚定的——**不能**因为它 role=user 就当成乐观渲染过的用户消息
        assert_eq!(
            classify_boundary_message("user", true),
            BoundaryMessageAction::AppendBoundary,
            "压缩点必须追加成新行，否则界面永远看不到它"
        );
    }

    #[test]
    fn boundary_event_system_notice_is_appended() {
        assert_eq!(
            classify_boundary_message("system", false),
            BoundaryMessageAction::AppendBoundary,
            "后台任务完成通知也要显示"
        );
    }

    #[test]
    fn boundary_event_plain_user_is_ignored() {
        // 普通用户消息已由乐观渲染显示过，再追加就是两条
        assert_eq!(
            classify_boundary_message("user", false),
            BoundaryMessageAction::Ignore
        );
    }
    /// 取消场景的回归（用户实测：点「停止」后多出一份「思考过程 + 执行命令」）。
    ///
    /// 时序：上一步的工具卡（A）已回填结果 → 取消收尾若推一条正文，前端会按
    /// 「工具步已收尾」新开一行（B）→ 随后上一步的权威消息若盲替换「最后一条」，
    /// 就落到 B 上，B 变成与 A 相同内容的工具卡（且无耗时）。修复后：权威消息按
    /// tool_call id 集合找到 A，B 不再被污染。
    #[test]
    fn authoritative_targets_same_tool_step_not_the_newer_placeholder() {
        let rows = vec![
            row(
                vec![Seg::Tool {
                    id: "c1".into(),
                    name: "execute_command".into(),
                    arguments: "{}".into(),
                    presentation: "terminal".into(),
                }],
                vec![tool("c1", true)],
            ),
            row(Vec::new(), Vec::new()), // 取消收尾误开的新行
        ];
        let target = authoritative_target(&rows, None, &["c1".to_string()]);
        assert_eq!(target, Some(0), "权威消息必须落到同一步，而不是最后一条");
    }

    #[test]
    fn authoritative_falls_back_to_empty_placeholder() {
        // 没有工具的一步：本地只有一条空占位 → 用它
        let rows = vec![row(Vec::new(), Vec::new())];
        assert_eq!(authoritative_target(&rows, None, &[]), Some(0));
    }

    #[test]
    fn authoritative_does_not_clobber_unrelated_step() {
        // 最后一条是「下一步的思考行」（有内容、无工具），且与权威消息不是同一步
        // → 不动（盲替换会把它覆盖成上一步的工具卡）
        let rows = vec![
            row(vec![Seg::Text("上一轮答案".into())], Vec::new()),
            row(vec![Seg::Thinking("下一步在想".into())], Vec::new()),
        ];
        assert_eq!(authoritative_target(&rows, None, &[]), None);
    }

    #[test]
    fn merge_keeps_local_tool_result_when_authoritative_has_none() {
        // 服务端的 assistant 消息只带调用（结果在独立 tool 消息里）：合并后
        // 本地已回填的耗时 / 结果必须留着，否则工具卡退回「进行中」
        let mut authoritative = tool("c1", false);
        authoritative.duration_ms = None;
        authoritative.result = None;
        let local = vec![tool("c1", true)];
        let merged = merge_tool_results(vec![authoritative], &local);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].duration_ms, Some(12), "耗时不能被清掉");
        assert_eq!(merged[0].result.as_deref(), Some("ok"), "结果不能被清掉");
    }

    #[test]
    fn thinking_only_is_not_closed() {
        let m = row(vec![Seg::Thinking("想一想".into())], Vec::new());
        assert!(!ClientApp::step_closed(&m), "思考还在流，不能开新消息");
    }

    #[test]
    fn text_closes_step() {
        let m = row(vec![Seg::Text("答案".into())], Vec::new());
        assert!(ClientApp::step_closed(&m), "已有正文 → 下一步该是新消息");
    }

    #[test]
    fn pending_tool_keeps_step_open() {
        let m = row(
            vec![Seg::Tool {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
                presentation: "read".into(),
            }],
            vec![tool("c1", false)],
        );
        assert!(
            !ClientApp::step_closed(&m),
            "工具还没出结果 → 同一批并行工具不该被拆开"
        );
    }

    #[test]
    fn finished_tools_close_step() {
        let m = row(
            vec![Seg::Tool {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
                presentation: "read".into(),
            }],
            vec![tool("c1", true)],
        );
        assert!(
            ClientApp::step_closed(&m),
            "工具出结果 → 下一步是新的 LLM 响应"
        );
    }
}

#[cfg(test)]
mod older_entry_tests {
    //! 「加载更早」入口与分页元信息的回归（1.3.0 用户实测：翻到会话第一条之后，
    //! 那颗按钮仍在反复闪）。
    //!
    //! 两个根因各有一组断言钉住：
    //! ① 快照帧在**窗口没被替换**时覆盖了 `has_more`（快照窗口恒有更早）→ 到底之后
    //!    「还有更早」被打回来，按钮复活；
    //! ② 到顶判据只认 `item_ix == 0`，顶部亚像素漂移让它在 0/1 之间抖 → 出现/消失。
    //!
    //! ⚠️ 不写 `use super::*`：bin crate 根是 `main.rs`，glob 会把整棵模块树拉进来，
    //! `#[test]` 宏展开时撞 `recursion_limit`（与 `step_boundary_tests` 同一个坑）。
    use crate::app::paging_after_snapshot;
    use crate::chat::older_entry_visible_for;
    use gpui_kit::px;
    use gpui_kit::ListOffset;

    fn top(item_ix: usize, offset: f32) -> ListOffset {
        ListOffset {
            item_ix,
            offset_in_item: px(offset),
        }
    }

    #[test]
    fn snapshot_keeps_local_paging_when_window_protected() {
        // 本地已翻到会话第一条（无游标 + 没有更早）；快照窗口恒为「最近 N 条」。
        // 注入旧行为（无条件取 snapshot）→ 这条断言必红。
        assert_eq!(
            paging_after_snapshot(false, (None, false), (Some(3806), true)),
            (None, false),
            "窗口没被替换 → 分页元信息必须保持本地的（否则到底之后按钮又回来）"
        );
    }

    #[test]
    fn snapshot_takes_server_paging_when_window_replaced() {
        assert_eq!(
            paging_after_snapshot(true, (None, false), (Some(3806), true)),
            (Some(3806), true),
            "窗口被替换 → 元信息跟着服务端窗口走"
        );
    }

    #[test]
    fn no_more_history_hides_entry_even_at_top() {
        // `has_more` 的取反就是「到第一条」：不需要第二个「到底」标志
        assert!(!older_entry_visible_for(false, false, false, top(0, 0.)));
    }

    #[test]
    fn at_top_with_history_shows_entry() {
        assert!(older_entry_visible_for(true, false, false, top(0, 0.)));
    }

    #[test]
    fn sub_pixel_jitter_at_top_stays_visible() {
        // 顶部 4px 内的漂移不该让按钮消失（消失再出现就是用户看到的「闪」）
        assert!(older_entry_visible_for(true, false, false, top(0, 3.)));
    }

    #[test]
    fn scrolled_past_tolerance_hides_entry() {
        assert!(!older_entry_visible_for(true, false, false, top(0, 8.)));
        assert!(!older_entry_visible_for(true, false, false, top(1, 0.)));
    }

    #[test]
    fn empty_list_or_dialog_hides_entry() {
        assert!(!older_entry_visible_for(true, true, false, top(0, 0.)));
        assert!(!older_entry_visible_for(true, false, true, top(0, 0.)));
    }
}

#[cfg(test)]
mod clarify_owner_tests {
    //! 追问态的**会话归属**与「回答到底有没有交给工具」的回归。
    //!
    //! 线上现象（2026-11-23 用户实测）：别的会话的追问卡片出现在当前会话上；
    //! 用户对着它回答，提示提交成功，而真正挂着的那一轮**永远等不到回答**。
    //!
    //! 两个根因各有一组断言：
    //! ① 流式 `tool_call`（`ask_user`）写追问态时用的是**当前会话**槽
    //!    （`self.data_mut()`），不是事件自带的 `sid` —— 卡片串台、答案送错会话；
    //! ② 提交响应的 `no_pending` 被忽略（服务端「没有等待通道」也回 200），
    //!    客户端按成功处理、撤掉卡片，用户看到「提交成功但模型没反应」。
    //!
    //! ⚠️ 不写 `use super::*`：bin crate 根是 `main.rs`，glob 会把整棵模块树拉进来，
    //! `#[test]` 宏展开时撞 `recursion_limit`（与 `step_boundary_tests` 同一个坑）。
    use crate::app::apply_clarification_state;
    use crate::tasks::{clarify_submit_outcome, ClarifySubmit};
    use crate::SessionData;

    fn questions(n: usize) -> Vec<(String, Vec<String>)> {
        (0..n)
            .map(|i| {
                (
                    format!("问题{}", i + 1),
                    vec!["A".to_string(), "B".to_string()],
                )
            })
            .collect()
    }

    #[test]
    fn first_questions_reset_answers_and_tab() {
        let mut d = SessionData::default();
        apply_clarification_state(&mut d, Some(questions(2)));
        assert_eq!(d.clarification.as_ref().map(|q| q.len()), Some(2));
        assert_eq!(d.clarify_answers.len(), 2, "answers 必须与问题等长");
        assert!(d.clarify_answers.iter().all(|a| a.is_empty()));
        assert_eq!(d.clarify_tab, 0);
    }

    #[test]
    fn same_questions_keep_answers() {
        // 快照帧每帧都带同一份挂起追问：用户已经选了/写了一半的答案不能被冲掉
        let mut d = SessionData::default();
        apply_clarification_state(&mut d, Some(questions(2)));
        d.clarify_answers[0] = "用户选好的答案".to_string();
        d.clarify_tab = 1;
        apply_clarification_state(&mut d, Some(questions(2)));
        assert_eq!(d.clarify_answers[0], "用户选好的答案");
        assert_eq!(d.clarify_tab, 1);
    }

    #[test]
    fn different_questions_reset_answers() {
        let mut d = SessionData::default();
        apply_clarification_state(&mut d, Some(questions(2)));
        d.clarify_answers[0] = "上一轮追问的答案".to_string();
        // 模型第二次追问（问题不同）：旧答案必须清掉，否则会回给模型错内容
        apply_clarification_state(&mut d, Some(vec![("新问题".to_string(), Vec::new())]));
        assert_eq!(d.clarify_answers, vec![String::new()]);
        assert_eq!(d.clarify_tab, 0);
    }

    #[test]
    fn stale_answers_length_is_padded() {
        // 串台残留（旧版本把别的会话的答案写进这个槽）：长度不符时补齐，
        // 否则提交的 answers 会缺项（`clarify_answer_of` 取到空串）
        let mut d = SessionData::default();
        apply_clarification_state(&mut d, Some(questions(2)));
        d.clarify_answers.truncate(1);
        apply_clarification_state(&mut d, Some(questions(2)));
        assert_eq!(d.clarify_answers.len(), 2);
    }

    #[test]
    fn clearing_questions_clears_all_three() {
        let mut d = SessionData::default();
        apply_clarification_state(&mut d, Some(questions(2)));
        d.clarify_answers[0] = "答了一半".to_string();
        apply_clarification_state(&mut d, None);
        assert!(d.clarification.is_none());
        assert!(d.clarify_answers.is_empty());
        assert_eq!(d.clarify_tab, 0);
    }

    #[test]
    fn submit_with_waiting_channel_is_submitted() {
        let resp = serde_json::json!({ "status": "ok" });
        assert_eq!(clarify_submit_outcome(&resp), ClarifySubmit::Submitted);
    }

    #[test]
    fn submit_without_waiting_channel_is_not_success() {
        // 服务端在「该会话没有等待通道」时回 200 + no_pending（幂等空操作）
        let resp = serde_json::json!({ "status": "ok", "no_pending": true });
        assert_eq!(
            clarify_submit_outcome(&resp),
            ClarifySubmit::NoPending,
            "回答没交给任何工具时不能当成功（否则卡片被撤掉、那一轮永远挂着）"
        );
    }

    #[test]
    fn explicit_no_pending_false_is_submitted() {
        let resp = serde_json::json!({ "status": "ok", "no_pending": false });
        assert_eq!(clarify_submit_outcome(&resp), ClarifySubmit::Submitted);
    }

    /// 守卫：追问态只能经 `set_clarification`（按 `sid`）写入。
    ///
    /// 这条断言锁住的是**写路径的形状**：一旦有人又直接改当前会话槽里的追问字段，
    /// 后台会话的追问就会重新串台 —— 而那种缺陷不会被任何单元测试抓到（它需要两个
    /// 会话 + 事件流才会显形，正是这次线上问题的成因）。
    ///
    /// 只拦 `clarification`（卡片本体）：`clarify_answers` / `clarify_tab` 是用户在当前
    /// 会话卡片上的**交互态**（点选项、切屏），写在当前会话槽是对的；它们的**初始化**
    /// 必须与问题清单成组完成，那由 `apply_clarification_state` 一处负责。
    #[test]
    fn clarification_is_written_only_via_sid() {
        const APP_SRC: &str = include_str!("app.rs");
        const TASKS_SRC: &str = include_str!("tasks.rs");
        // 用 `concat!` 拼出被禁字面量：源码文本本身就是被测对象，写全了会让这条
        // 断言的「目标串」自己出现在文件里，测试永远红。
        const FORBIDDEN: &str = concat!("self.", "data_mut().clarification");
        for (name, src) in [("app.rs", APP_SRC), ("tasks.rs", TASKS_SRC)] {
            assert!(
                !src.contains(FORBIDDEN),
                "{name} 出现 `{FORBIDDEN}`：追问态必须经 set_clarification(sid, …) 写，\
                 否则会写到当前会话槽（不同会话的追问串台）"
            );
        }
    }
}
