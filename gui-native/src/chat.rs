//! 会话页：消息列 + 输入卡片 + 上下文环 + 模型/思考选择器。
//!
//! 布局三段平级挂 `flex_row`（左列表 / 右聊天 / 右任务面板），任务面板不是右栏的
//! 子节点——改挂载点前先跑括号栈快照，编译通过不代表挂对了父节点。

use crate::*;
// 滚动扩展方法（.overflow_y_scrollbar()）来自这个 trait，必须 in scope
use gpui_kit::component::scroll::ScrollableElement as _;
// 显式导入：gpui 也导出 `View`（trait）与 `AppRef`，glob 会与我们的同名枚举/别名歧义
use crate::format::*;
use crate::theme::colors;
use crate::types::View;
use crate::types::*;
use gpui_kit::assets::IconName;
use gpui_kit::component::input::Input;
use gpui_kit::component::progress::ProgressCircle;
use gpui_kit::list as gpui_list;
// `Sizable`（`.small()` / `.with_size()`）是 gpui-component 的尺寸 trait，
// 只在 `styled::*` 里 re-export —— 不进作用域就报「no method named `small`」
use gpui_kit::component::Sizable as _;

/// 输入卡片下方统计行的高度（恒定，含无数据时的占位）。
///
/// 旧值是 `pt_2`(8) + 11px 文字行高(≈16) ≈ 24，这里取整为 24 并**固定**：
/// 切换会话时 `session_usage` 会被清空等新数据，若整行随之消失，
/// 输入区高度就抖一下（用户实测「多会话切换上下抖动」）。
const USAGE_LINE_H: f32 = 24.0;

/// 轮末产出物块默认列出的文件数，超出的折进「还有 N 个 · 展开全部」。
///
/// 3 个是用户在多方案原型里定的：三行以内块不撑长会话，剩下的点一下就能看全。
pub(crate) const ARTIFACTS_PREVIEW: usize = 3;

/// 「↑ 加载更早的消息」入口此刻是否可见（判据单点：渲染 / 滚轮监听 / `/state` 三处共用）。
///
/// **到顶判据带 4px 容差**。只认 `item_ix == 0` 不够：视口顶部可能刚陷进第一条
/// 内部一点点——滚轮一格、快照帧 `splice`、未测量项按 `size_hint` 重估，都会让
/// `logical_scroll_top()` 的 `item_ix` 在 0/1 之间漂移；而滚轮监听里的
/// `want != older_btn_shown` 会据此 `notify()`，于是同一个「到顶」状态反复判真判假，
/// 按钮就在到底之后闪。给 4px 容差把亚像素漂移挡在判据外；真要离开顶部，用户至少
/// 得滚过 4px。
///
/// **已到第一条时必须为 false**：`has_more` 的取反就是「这条链前面没有了」（服务端
/// `has_more = 本页最早那条 seq > 0`），所以不需要第二个「到底」标志——真正要保证的
/// 是这个值**不被错误来源覆盖**（见 `app::paging_after_snapshot`）。
pub(crate) fn older_entry_visible_for(
    has_more: bool,
    messages_empty: bool,
    dialog_open: bool,
    top: gpui_kit::ListOffset,
) -> bool {
    has_more && !messages_empty && !dialog_open && top.item_ix == 0 && top.offset_in_item <= px(4.)
}

/// chip 状态点的颜色。**刻意不复用主题的 `SUCCESS` / `WARNING` / `ERROR`**：那三个是给
/// 大面积色块调的（羊皮纸主题下偏灰），落在 9px 小圆点上辨识度不够（用户实测提出）。
/// 只在 chip 里用，改主题不影响它们。
const ART_DOT_ADDED: u32 = 0x2b8a3e;
const ART_DOT_MODIFIED: u32 = 0xe08b1a;
const ART_DOT_REMOVED: u32 = 0xd13b2a;
/// 开发期强制显示「思考中…」（`TIANYAN_GUI_HINT_FORCE=1`），供**静态截图核对位置**用
/// （真实触发要等模型首 token 前的静默，时机不可控）。
///
/// **只在 debug 构建存在**：release 里函数恒 `false`，没有开关也没有这段代码。
#[cfg(debug_assertions)]
fn hint_forced() -> bool {
    use std::sync::OnceLock;
    static FORCED: OnceLock<bool> = OnceLock::new();
    *FORCED.get_or_init(|| matches!(std::env::var("TIANYAN_GUI_HINT_FORCE").as_deref(), Ok("1")))
}

#[cfg(not(debug_assertions))]
fn hint_forced() -> bool {
    false
}

/// 待发图片张数上限（与 Web 版 `ChatInput.tsx` 同数：4 张）。
///
/// 再多既撑上下文，也会让模型抓不到重点；Web 版在选图按钮满 4 张时禁用，
/// 这里在粘贴通道拦截并给出提示（粘贴没有「按钮禁用」这个信号）。
pub(crate) const MAX_COMPOSER_IMAGES: usize = 4;

/// 一次粘贴最多引用多少个文件（与 Web 版同数：20 个）。
pub(crate) const MAX_COMPOSER_FILES: usize = 20;

impl ClientApp {
    /// 最近一轮请求的用量 → 上下文占用的分子。
    ///
    /// 两条来源（与 原 Web 端 `lib/token-usage.lastMessageUsage` 同口径）：
    /// ① 流式 `usage` 上报（`ctx_live`，最新一轮；切会话即清）；
    /// ② 消息链里每条消息自带的 `usage`——从末尾向前找第一条，让**切会话 /
    ///    重开应用**也能立刻显示占用，而不必等下一轮对话才开始有数。
    ///
    /// 压缩摘要消息特殊处理：它的 `prompt_tokens` 是压缩请求的输入（≈ 压缩前
    /// 上下文），不能当占用；改用「系统前缀基线（会话首条请求 input）+ 摘要输出」
    /// 估算压缩后占用。
    pub(crate) fn ctx_usage(&self) -> Option<MsgUsage> {
        // 流式实时值优先：它比库里最后一条更「当轮」（本轮 tool 循环的最后一跳）
        if let Some(u) = self.data().ctx_live {
            return Some(u);
        }
        for m in self.data().messages.iter().rev() {
            let Some(u) = m.usage else { continue };
            if !m.compression {
                return Some(u);
            }
            let baseline = self
                .sessions_data
                .iter()
                .find(|s| Some(&s.id) == self.current_session.as_ref())
                .and_then(|s| s.first_request_tokens)
                .or_else(|| {
                    // 后端没给基线（旧接口）时退回「窗口内第一条 assistant 的
                    // prompt_tokens」——仅当窗口包含会话开头才近似成立
                    self.data()
                        .messages
                        .iter()
                        .find(|x| x.role == "assistant" && x.usage.is_some())
                        .and_then(|x| x.usage)
                        .map(|x| x.prompt_tokens)
                })
                .unwrap_or(0);
            return Some(MsgUsage {
                prompt_tokens: baseline + u.completion_tokens,
                completion_tokens: u.completion_tokens,
                cache_read: u.cache_read,
            });
        }
        None
    }

    /// 上下文窗口（分母）：优先当前 chat 模型声明的 `context_length`（vite 同口径
    /// `chatModels.context_length`），否则用流式上报的窗口兜底。
    pub(crate) fn ctx_window(&self) -> u64 {
        self.current_model_context()
            .unwrap_or(self.data().ctx_window_live)
    }

    /// 当前 chat 模型的声明上下文窗口：会话级模型优先，回退 `preferences.chat`
    /// （`load_models` 已把默认 chat 模型标成 `is_chat`）。
    pub(crate) fn current_model_context(&self) -> Option<u64> {
        if let Some((provider, model)) = &self.data().session_model {
            if let Some(row) = self
                .models
                .iter()
                .find(|m| &m.provider == provider && &m.name == model)
            {
                return row.context;
            }
        }
        self.models
            .iter()
            .find(|m| m.is_chat)
            .and_then(|m| m.context)
    }

    /// 上下文占用百分比（0-100；无用量时也是 0，用 `ctx_usage()` 区分「没有数据」）。
    ///
    /// 超过窗口时夹到 100、并按四舍五入取整（与 vite `ContextRing` 的
    /// `Math.round(Math.min(100, …))` 同口径）——截断会把 0.9% 显示成 0%，
    /// 看着像「还没有数据」。
    pub(crate) fn ctx_pct(&self) -> u64 {
        let window = self.ctx_window();
        let Some(used) = self.ctx_usage() else {
            return 0;
        };
        if window == 0 {
            return 0;
        }
        let capped = used
            .prompt_tokens
            .saturating_mul(100)
            .min(window.saturating_mul(100));
        (capped + window / 2) / window
    }

    /// 上下文占用配色（对齐 DSH ContextMeter / vite `ContextRing`）：
    /// 临界 80% → error，高 50% → warning，正常 → success。
    pub(crate) fn ctx_color(&self) -> u32 {
        let pct = self.ctx_pct();
        if pct >= 80 {
            colors::ERROR()
        } else if pct >= 50 {
            colors::WARNING()
        } else {
            colors::SUCCESS()
        }
    }

    /// 手动压缩当前会话（`POST /sessions/{id}/compress`）。
    ///
    /// 与 vite `ChatPanel.handleCompress` 同语义：流式中 / 已压缩中不重入；
    /// 完成后刷新消息链（压缩点消息 + 上下文变短）与会话 token 汇总。
    pub(crate) fn compress_session(&mut self, cx: &mut Context<Self>) {
        let Some(sid) = self.current_session.clone() else {
            return;
        };
        if self.ctx_compressing || self.busy() {
            return;
        }
        self.ctx_compressing = true;
        self.data_mut().ctx_compress = None;
        cx.notify();
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/sessions/{sid}/compress");
            let res = post_json(url, serde_json::json!({})).await;
            let _ = this.update(cx, |this, cx| {
                this.ctx_compressing = false;
                match res {
                    Ok(body) => {
                        let compressed = body
                            .get("compressed")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        this.data_mut().ctx_compress = Some((
                            true,
                            if compressed {
                                "已压缩".to_string()
                            } else {
                                "无需压缩（消息太少）".to_string()
                            },
                        ));
                        // 压缩改的是消息链：重拉消息 / 汇总 / 会话列表（首条基线）
                        this.load_messages(sid.clone(), cx);
                        this.load_session_usage(cx);
                        this.load_sessions(cx);
                    }
                    Err(e) => {
                        this.data_mut().ctx_compress = Some((false, format!("压缩失败：{e}")))
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 输入卡片底部显示的当前 chat 模型（`模型 · provider`）。
    ///
    /// 口径与 Tauri 版 `ModelSelector` 一致：未选中时回退到 `preferences.chat`
    /// （`load_models` 已把它标成 `is_chat`），再没有就显示占位。
    pub(crate) fn current_model_label(&self) -> String {
        match self.current_model_pair() {
            Some((provider, model)) => format!("{model} · {provider}"),
            None => "未选择模型".to_string(),
        }
    }

    /// 当前会话生效的 `(provider, model)`：会话选择优先，回退默认 chat 模型。
    pub(crate) fn current_model_pair(&self) -> Option<(String, String)> {
        if let Some(pair) = &self.data().session_model {
            return Some(pair.clone());
        }
        let m = self.models.iter().find(|m| m.is_chat)?;
        Some((m.provider.clone(), m.name.clone()))
    }

    /// 当前 chat 模型行（思考档位 / 上下文窗口都从这里取）。
    pub(crate) fn current_chat_model(&self) -> Option<&ModelRow> {
        if let Some((provider, model)) = &self.data().session_model {
            if let Some(row) = self
                .models
                .iter()
                .find(|m| &m.provider == provider && &m.name == model)
            {
                return Some(row);
            }
        }
        self.models.iter().find(|m| m.is_chat)
    }

    /// 思考强度候选档位；`None` = 当前模型不支持思考 → 选择器整体隐藏。
    ///
    /// 顺序 = 「default」（值 `off`）+ 模型声明的档位（去掉重复的 `off`）。
    /// 档位值**原样展示不翻译**——厂商可能给 low / high / max / think 等任意值。
    pub(crate) fn thinking_options(&self) -> Option<Vec<String>> {
        let declared: Vec<String> = self
            .current_chat_model()?
            .reasoning_efforts
            .iter()
            .filter(|v| v.as_str() != "off")
            .cloned()
            .collect();
        if declared.is_empty() {
            return None;
        }
        let mut out = vec!["off".to_string()];
        out.extend(declared);
        Some(out)
    }

    /// 思考强度展示名：`off` 如实显示为「default」
    /// （不附加思考参数，是否思考由模型决定——思考模型缺省仍会输出推理）。
    ///
    /// **还没从服务端拿到值时显示「…」**，不显示 default：`None` 既可能是
    /// 「用户选了 default」，也可能是「`GET /sessions/{id}/model` 还在路上」，
    /// 把后者显示成 default 等于替用户断言了一个他不一定选过的事实
    /// （实测反馈：冷启动打开设了 `max` 的会话，先显示 default 再跳成 max）。
    pub(crate) fn thinking_label(&self) -> String {
        // 空会话（还没创建会话记录）没有服务端值可等：`thinking == None` 就是**确定的**
        // default，不存在「未加载」。只有「已选中某个会话、`GET /sessions/{id}/model`
        // 还在路上」才该显示「…」——那条判据（1.2.17）针对的是「冷启动打开设了 max
        // 的会话先显示 default 再跳成 max」，与空会话无关。
        //
        // 漏掉这个分支的后果：应用启动直接进入的空会话不经过 `start_new_session`，
        // `thinking_loaded` 一直是默认的 `false`，于是**不管选哪个档位都显示「…」**
        // （用户实测）。
        if self.current_session.is_none() {
            return self
                .data()
                .thinking
                .clone()
                .unwrap_or_else(|| "default".to_string());
        }
        if !self.data().thinking_loaded {
            return "…".to_string();
        }
        self.data()
            .thinking
            .clone()
            .unwrap_or_else(|| "default".to_string())
    }

    /// 选择思考强度：写**当前会话**的模型选择（与模型选择同一个对象，
    /// `PUT /sessions/{id}/model` 带 `thinking`）。未创建会话时只记本地，
    /// 首条消息的 `ChatRequest` 会带上并固化。
    pub(crate) fn select_thinking(&mut self, effort: Option<String>, cx: &mut Context<Self>) {
        self.thinking_menu_open = false;
        self.model_menu_open = false;
        self.data_mut().thinking = effort.clone();
        // 用户**显式选择**即权威值：「未知」只该存在于「还没选、也还没从服务端
        // 读到」的那段时间。选择动作本身就把这段时间结束了 —— 若等加载路径来收敛，
        // 空会话（没有 `load_session_model` 可跑）会一直卡在「…」，用户会以为
        // 自己的选择没生效。
        self.data_mut().thinking_loaded = true;
        let Some(sid) = self.current_session.clone() else {
            cx.notify();
            return;
        };
        let Some((provider, model)) = self.current_model_pair() else {
            cx.notify();
            return;
        };
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/sessions/{sid}/model");
            let mut body = serde_json::json!({ "provider": provider, "model": model });
            // 缺省 = off（不附加思考参数）
            if let Some(e) = effort {
                body["thinking"] = serde_json::Value::String(e);
            }
            let res = put_json(url, body).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(_) => {
                        let label = this.thinking_label();
                        this.set_status(format!("思考强度已设置：{label}"));
                    }
                    Err(e) => this.set_error(format!("设置思考强度失败：{e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 拉会话级模型选择（`GET /sessions/{id}/model`）→ 恢复模型与思考强度。
    ///
    /// 不恢复的话，切到「设过 high」的会话会显示 default——用户一改就把会话里
    /// 的档位覆盖掉（显示与实际不符，比不显示更糟）。
    pub(crate) fn load_session_model(&self, session_id: String, cx: &mut Context<Self>) {
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/sessions/{session_id}/model");
            let body = fetch_json(url).await.ok();
            let sel = body.as_ref().and_then(|b| b.get("selection"));
            let provider = sel
                .and_then(|s| s.get("provider"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let model = sel
                .and_then(|s| s.get("model"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let thinking = sel
                .and_then(|s| s.get("thinking"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let _ = this.update(cx, |this, cx| {
                // 迟到响应不覆盖：请求在飞时会话可能已切走
                if this.current_session.as_deref() != Some(session_id.as_str()) {
                    return;
                }
                // 无论成败都收敛「已确认」：拉失败时显示 default 比一直显示「…」好
                // （失败已经有状态行错误，不再让选择器卡在未知态）
                this.data_mut().thinking_loaded = true;
                if let (Some(p), Some(m)) = (provider, model) {
                    this.data_mut().session_model = Some((p, m));
                }
                this.data_mut().thinking = thinking;
                cx.notify();
            });
        })
        .detach();
    }

    /// 选择模型：写**当前会话**的模型（`PUT /sessions/{id}/model`）。
    ///
    /// 与 Tauri 版 `ModelSelector.selectModel` 同语义——**只改会话，不改全局默认**
    /// （全局默认由设置页的 `POST /config/models/switch` 负责）。
    /// 未创建会话时先记在本地：首条消息的 `ChatRequest` 会带上 `model`/`provider`，
    /// 服务端建会话时即固化，不必等会话 id 生成后再补一次 PUT。
    pub(crate) fn select_chat_model(
        &mut self,
        provider: String,
        model: String,
        cx: &mut Context<Self>,
    ) {
        self.model_menu_open = false;
        self.thinking_menu_open = false;
        self.data_mut().ctx_panel_open = false;
        self.data_mut().session_model = Some((provider.clone(), model.clone()));
        // 新模型没声明当前档位 → 复位 default（与 vite `ThinkingSelect` 的
        // useEffect 兜底同逻辑；否则会把一个该模型不认识的档位发给后端）
        if let Some(cur) = &self.data().thinking {
            let supported = self
                .models
                .iter()
                .find(|m| m.provider == provider && m.name == model)
                .map(|m| m.reasoning_efforts.iter().any(|v| v == cur))
                .unwrap_or(false);
            if !supported {
                self.data_mut().thinking = None;
            }
        }
        let Some(sid) = self.current_session.clone() else {
            self.set_status(format!("新会话将使用 {model} · {provider}"));
            cx.notify();
            return;
        };
        let thinking = self.data().thinking.clone();
        let port = self.port;
        self.set_status(format!("正在为会话切换模型到 {model}…"));
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/sessions/{sid}/model");
            let mut body = serde_json::json!({ "provider": provider, "model": model });
            if let Some(e) = thinking {
                body["thinking"] = serde_json::Value::String(e);
            }
            let res = put_json(url, body).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(_) => this.set_status(format!("会话模型已切换：{model}")),
                    Err(e) => this.set_error(format!("设置会话模型失败：{e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 会话视图骨架：左栏会话列表 + 右栏聊天区 + 右侧任务面板。
    ///
    /// 三段**平级**挂在 `flex_row` 根节点上——任务面板是第三列，不是右栏的子节点
    /// （`ed1b8d7` 修过的挂载点；动这里先跑括号栈快照，编译通过不代表挂对了父节点）。
    ///
    /// 拆成多个 render 子函数不是为了整洁：这段曾是 810 行单函数，单帧栈占用把
    /// GPUI 的递归 prepaint 推过栈上限（`has overflowed its stack`）——加一个控件
    /// 就可能崩。新增控件请挂进对应的子函数，不要往这里堆。
    /// 布局对齐 `原 Web 端` 的 `SessionPage`（左栏 280px + 右栏 ChatPanel 撑满）。
    pub(crate) fn render_chat(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_row()
            .child(self.render_chat_sidebar(cx))
            .child(self.render_chat_main(cx))
            .child(self.render_tasks_panel(cx))
            .into_any_element()
    }

    /// 左栏：头部（状态行 + 新建会话）+ 搜索框 + 待创建会话行 + 时间线列表 +
    /// 底部文件视图入口。
    ///
    /// 1.3.1 起这里是**唯一的会话导航**（右栏顶部 Tab 条已删）：切换、选中高亮、
    /// 运行中/等待回答/任务角标全在行内，「待创建的新会话」在时间线上方单独一行。
    pub(crate) fn render_chat_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .w(px(colors::LIST_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(colors::BG_SECONDARY()))
            .border_r_1()
            .border_color(rgb(colors::BORDER()))
            // 头部：状态行 + 新建会话（对齐 Tauri 版 `SessionList` 头部；
            // 「＋ 新目录」要目录选择器弹窗，留到 workspace 页一起做）
            .child(
                div()
                    .px_3()
                    .py_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(rgb(colors::BORDER()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(rgb(colors::TEXT_SECONDARY()))
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .overflow_hidden()
                            .child(self.status.clone()),
                    )
                    // 新建会话 = **先选工作目录**（目录在首条消息时随
                    // `working_directory` 下发并固化）。
                    //
                    // 早先这里是两个按钮：`+` 直接新建（落配置里的默认工作目录）、
                    // `📁+` 才弹目录选择器 —— 结果用户点 `+` 会"凭空"多出一个绑在
                    // 默认目录的会话，看起来像"没法选工作区"（实测反馈）。合并成一个：
                    // 点 `+` 就进选择器，且默认停在**当前会话的目录**上（一次确认
                    // 即可快速新建，想换目录再浏览）。
                    .child(
                        div()
                            .id("new-session")
                            .size(px(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .cursor_pointer()
                            .child(
                                svg()
                                    .path(IconName::Plus.path())
                                    .size(px(14.))
                                    .text_color(rgb(colors::TEXT_SECONDARY())),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                let _ = window;
                                this.open_workspace_picker(PickerTarget::NewSession, cx);
                            })),
                    ),
            )
            // 搜索框：本地过滤标题与工作目录（62 条全在内存，零往返）。
            // 搜索态**不折叠**（见 `rebuild_session_rows`）——搜了还要翻页就不是搜索。
            //
            // 高度：`Input` 默认 Size::Medium（上下各 8px padding，整框约 36px），
            // 在 280px 左栏里比会话行还高、压住列表；`.small()` 收到 2px（整框约 26px）。
            .child(
                div().px_2().pt_1().child(
                    div()
                        .w_full()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(colors::BORDER()))
                        .bg(rgb(colors::BG_PRIMARY()))
                        .px(px(6.))
                        .py(px(1.))
                        .child(Input::new(&self.session_search).appearance(false).small()),
                ),
            )
            // 会话列表：一条全局时间线（1.2.17 起不再按工作区分组）
            // 待创建的新会话（已选工作区、还没发首条消息）住在时间线上方
            .child(self.render_pending_session_row(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px_2()
                    .py_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(if self.session_rows.is_empty() {
                        vec![self.render_session_list_empty()]
                    } else {
                        (0..self.session_rows.len())
                            .map(|ix| self.render_session_row(ix, cx))
                            .collect::<Vec<_>>()
                    })
                    .overflow_y_scrollbar(),
            )
            // 底部：文件视图入口（占位页；与 Tauri 版同位置）
            .child(
                div()
                    .border_t_1()
                    .border_color(rgb(colors::BORDER()))
                    .px_2()
                    .py_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    // 「已归档」入口（ADR-061）：左栏视图切换。归档视图里变成
                    // 「返回会话列表」——同一位置的同一个按钮，不额外占空间。
                    .child(
                        div()
                            .id("toggle-archived")
                            .w_full()
                            .px_2()
                            .py_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .rounded_md()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(if self.session_archived_view {
                                colors::ACCENT()
                            } else {
                                colors::TEXT_SECONDARY()
                            }))
                            .child(
                                svg()
                                    .path(if self.session_archived_view {
                                        IconName::ArchiveRestore.path()
                                    } else {
                                        IconName::Archive.path()
                                    })
                                    .size(px(14.))
                                    .text_color(rgb(colors::TEXT_SECONDARY())),
                            )
                            .child(if self.session_archived_view {
                                "返回会话列表"
                            } else {
                                "已归档"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_archived_view(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("open-workspace")
                            .w_full()
                            .px_2()
                            .py_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .rounded_md()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(colors::TEXT_SECONDARY()))
                            .child(
                                svg()
                                    .path(IconName::FileText.path())
                                    .size(px(14.))
                                    .text_color(rgb(colors::TEXT_SECONDARY())),
                            )
                            .child("文件视图")
                            .on_click(cx.listener(|this, _, _, cx| {
                                // 与左栏同一入口：切页的加载口径只住在 `switch_view`
                                this.switch_view(View::Workspace, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    /// 左栏顶部：待创建的新会话（`new_session_workspace`）那一行。
    ///
    /// 为什么需要它：新建会话在**发首条消息之前**服务端没有记录，左栏时间线里
    /// 根本没有这一项。1.3.1 删掉顶部 Tab 条后，这张「虚拟会话」只能住在这里——
    /// 否则用户点 `+` 选完目录、又切去别的会话，就再也找不回那个准备建在哪儿的会话。
    ///
    /// 三种状态与原顶部 Tab 一致：当前就停在它上面（高亮边框）、切走了（灰着但仍在）、
    /// 点 × 丢弃所选目录（[`Self::dismiss_pending_session`]）。
    fn render_pending_session_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(ws) = self.new_session_workspace.clone() else {
            // 没有待创建会话 → 整行不出现（不占高度）
            return div().into_any_element();
        };
        let is_cur = self.current_session.is_none();
        div()
            .px_2()
            .pt_2()
            .child(
                div()
                    .id("pending-session-row")
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .border_1()
                    .border_color(rgb(if is_cur {
                        colors::ACCENT()
                    } else {
                        colors::BORDER()
                    }))
                    .bg(rgb(if is_cur {
                        colors::BG_TERTIARY()
                    } else {
                        colors::BG_PRIMARY()
                    }))
                    .text_size(px(12.))
                    .text_color(rgb(if is_cur {
                        colors::TEXT_PRIMARY()
                    } else {
                        colors::TEXT_SECONDARY()
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child("＋"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .overflow_hidden()
                            .child(format!("新会话 · {}", group_label(&ws))),
                    )
                    .child(
                        div()
                            .id("pending-session-row-x")
                            .px_1()
                            .rounded_md()
                            .cursor_pointer()
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(10.))
                                    .text_color(rgb(colors::TEXT_TERTIARY())),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                // 不吞冒泡会顺带触发外层的「切回空态」
                                cx.stop_propagation();
                                this.dismiss_pending_session(cx);
                            })),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.activate_pending_session(Some(window), cx);
                    })),
            )
            .into_any_element()
    }

    /// 左栏空态：没有会话，或搜索没有命中。
    ///
    /// 两种空态必须分开说：前者要指路（点 `+` 选目录），后者要说明「是过滤没命中，
    /// 不是会话没了」——否则用户会以为数据丢了（左栏空白本来就是最吓人的形态，
    /// 1.2.7 那次「侧边栏全空白」就是这么被用户察觉的）。
    fn render_session_list_empty(&self) -> AnyElement {
        let q = self.session_query.trim();
        let (title, hint) = if !q.is_empty() {
            ("没有匹配的会话", "换个关键词，或清空搜索框")
        } else if self.session_archived_view {
            (
                "还没有已归档的会话",
                "长期不用的会话可点行内归档按钮收进来（也可在设置里自动归档）",
            )
        } else {
            ("还没有会话", "点右上角 ＋，选一个目录开始")
        };
        let mut col = div()
            .w_full()
            .px_2()
            .py(px(28.))
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(hint),
            );
        if !q.is_empty() {
            col = col.child(
                div()
                    .mt_1()
                    .px_1()
                    .rounded_md()
                    .bg(rgb(colors::BG_TERTIARY()))
                    .text_size(px(10.))
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child(ellipsis(q, 16)),
            );
        }
        col.into_any_element()
    }

    /// 右栏：消息列 + 三条横幅 + 输入卡片 + 统计行。
    ///
    /// 1.3.1 起**没有顶部会话 Tab 条**：左栏已是一条全局时间线（切换、选中高亮、
    /// 运行中/等待回答/任务角标全在行内），顶部再排一遍"打开的会话"只是把同一份
    /// 信息说两次。待创建的新会话（服务端还没有记录）改住左栏顶部一行，
    /// 见 [`Self::render_pending_session_row`]。
    pub(crate) fn render_chat_main(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_row()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(self.render_message_column(cx))
                    .child(self.render_banners(cx))
                    .child(self.render_composer(cx))
                    .child(self.render_usage_line()),
            )
            .into_any_element()
    }

    /// 「↑ 加载更早的消息」此刻是否可见。
    ///
    /// **判据单点**：三处必须同口径——
    /// 1. 渲染（[`Self::render_message_column`] 决定要不要挂那颗浮层按钮）；
    /// 2. 滚轮重渲染判定（`on_scroll_wheel` 里比较 `want != older_btn_shown`）；
    /// 3. 自动化状态（`/state` 的 `older_button_visible`，回归断言靠它）。
    ///
    /// 一旦这三处任何一处自己写一遍条件，就会出现「`want` 与 `shown` 永远不等」→
    /// 每次滚轮事件都 `notify()` → 反复重渲染（用户看到的按钮闪烁），或者自动化断言
    /// 与真实界面脱节（测过的东西不是用户看到的东西）。
    ///
    /// 四个条件都是「此刻这个入口没有意义」：
    /// - 没有更早历史；
    /// - 列表没滚到最前项；
    /// - **列表为空**（空列表不存在"更早的消息"）；
    /// - **有模态对话框打开**（目录选择器/确认框）：对话框开合会让主区重渲染、
    ///   `logical_scroll_top()` 在两次读取之间抖动 → 按钮反复出现/消失；而且模态
    ///   期间用户本来就点不到主区。
    pub(crate) fn older_entry_visible(&self) -> bool {
        older_entry_visible_for(
            self.data().has_more_history,
            self.data().messages.is_empty(),
            self.dialog.is_some(),
            self.msg_list_state.logical_scroll_top(),
        )
    }

    /// 消息列：限宽 896 居中（与输入卡片同宽、同左边界）。
    ///
    /// 父级用 `flex_col + items_center` 让限宽块水平居中；限宽块自身
    /// `w_full + max_w` 才会在宽窗口下取 896。
    pub(crate) fn render_message_column(&self, cx: &mut Context<Self>) -> AnyElement {
        let col = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .items_center();
        // 更早历史入口：**只在滚到列表顶部时出现**。
        //
        // 早先是 `has_more` 为真就常驻在消息区上方——用户实测「一直出现，不符合
        // 预期，应该在滚到顶部时再出现」。Web 版更彻底（滚到顶**自动加载**），
        // 这里仍保留显式按钮：GPUI 的 `ListState` 没有滚动回调，自动加载要额外
        // 造节流/防连击，而按钮语义明确、还能显示加载中状态。
        //
        // 怎么拿到「到顶」：`ListState` 没有事件，但 `logical_scroll_top()` 给出
        // `ListOffset { item_ix, offset_in_item }`，`item_ix == 0` 即已滚到最前项。
        // 缺的那半环是**滚动后重新渲染**——在列表容器上挂 `on_scroll_wheel`
        // （见下），滚轮到达时 `cx.notify()`。它不消费事件，列表自身照常滚动。
        // 入口**只在滚到顶部时出现**（早先常驻时用户抱怨「一直出现，不符合预期」）。
        // 但它必须做成**浮层**（见下方 `list_area` 的绝对定位）：按"到顶"出现/消失
        // 的东西一旦参与纵向布局，就会在滚到顶的那一刻改变列表的可用高度 → 内容整体
        // 位移（用户实测「向上滚到最前面那两轮对话时会跳一下、不平滑」）。
        //
        // 判据单点见 [`Self::older_entry_visible`]（渲染 / 滚轮 / `/state` 三处同源）。
        let show_older = self.older_entry_visible();
        // 记录本次渲染的按钮可见性：滚动监听据此判断「要不要重渲染」（见
        // `on_scroll_wheel`）。
        self.older_btn_shown.set(show_older);
        let mut list_area = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .max_w(px(colors::CHAT_MAX_W))
            // 浮层定位基准（「加载更早」按钮挂在上方，不占布局）
            .relative()
            // 滚轮到达：**只在「加载更早」浮层该出现/该消失时**才重渲染。
            //
            // 早先这里无条件 `cx.notify()` —— 每收到一个滚轮事件就把整列重渲染一遍
            // （含 overdraw 区内已测量的项，每项都是 markdown 文本），滚动因此发涩；
            // 而它唯一的目的只是让那颗浮层按钮按位置出现/消失，判据本身极便宜。
            // 不 stop_propagation：列表自己还要滚。
            .on_scroll(
                cx.listener(|this, _ev: &gpui_kit::ScrollEvent, _window, cx| {
                    // 与渲染同口径（单点见 [`ClientApp::older_entry_visible`]）。
                    let want = this.older_entry_visible();
                    if want != this.older_btn_shown.get() {
                        cx.notify();
                    }
                }),
            )
            .child({
                let items = self.data().messages.clone();
                // ── 派生值：消息表换过没有 ──────────────────────────────────
                //
                // 判据一次算好，给下面三处共用（缓存与判据的来由见 `MsgDerived`）。
                // 消息表 `Rc` 指向变了 / 长度变了 ⇒ 派生值全失效。
                let derived = self.data().msg_derived.clone();
                let table_changed = {
                    let mut d = derived.borrow_mut();
                    if d.matches(&items) {
                        false
                    } else {
                        d.adopt(&items);
                        // 时间锚点跟着消息表重算（与 `adopt` 同一处，不会漏）
                        d.ts_flags = std::rc::Rc::new(ts_anchor_flags(&items));
                        // 分桶兜底值的输入是「消息表 × 尺寸表」，跟着失效
                        d.bucket = None;
                        true
                    }
                };
                // ── 尺寸表：回写 + 注入 ────────────────────────────────────────
                //
                // 列表是 measure-as-you-scroll 的：未测量项在上游按 `px(0.)` 计入累计
                // 高度，而滚轮滚动是「绝对像素 ⇄ item」换算 ⇒ 上滚经过「短消息 +
                // 长输出」这种高度差极大的区域时落点错项，测量完成后位置跳一下
                // （用户实测）。这里维护一份 `(seq, role 桶) → 高度` 的尺寸表，等价于官方
                // `VirtualList` 的"预先提供每项尺寸"（见 `SessionData::msg_heights`）。
                let w = f32::from(self.msg_list_state.viewport_bounds().size.width);
                let last_w = self.data().msg_heights_w.get();
                let width_changed = last_w > 0. && (w - last_w).abs() > 0.5;
                if width_changed {
                    // 宽度变了 ⇒ 换行行数变了 ⇒ 整表高度失效。本帧不回写（这批高度是
                    // 按旧宽度测的），等下一帧新布局出来再记。
                    self.data().msg_heights.borrow_mut().clear();
                    let mut d = derived.borrow_mut();
                    d.heights_seen.clear();
                    d.heights_rev = d.heights_rev.wrapping_add(1);
                }
                self.data().msg_heights_w.set(w);
                if !width_changed {
                    // 回写：上一帧 layout 出来的真实高度。`known_heights()` 一次取全表
                    // （O(n)，n 受 `MAX_LOADED_MESSAGES` 约束）。
                    let heights = self.msg_list_state.known_heights();
                    let cache = self.data().msg_heights.clone();
                    let mut d = derived.borrow_mut();
                    // **跳过同构的一帧**：没换表、测量结果也没变 ⇒ 这一遍 `insert` 与
                    // 上一帧完全一样（600 条 = 600 次哈希插入，静置时每帧白做）。
                    if table_changed || d.heights_seen != heights {
                        {
                            let mut c = cache.borrow_mut();
                            for (ix, h) in heights.iter().enumerate() {
                                if let (Some(h), Some(m)) = (h, items.get(ix)) {
                                    c.insert(msg_height_key(m), f32::from(*h));
                                }
                            }
                        }
                        d.heights_rev = d.heights_rev.wrapping_add(1);
                        d.heights_seen = heights;
                    }
                }
                // 注入：新 splice 进来的项按尺寸表设初始高度；从未渲染过的项用已有
                // 样本兜底（官方口径："compute a good estimate"）。
                //
                // 兜底取**同类项的最大高度**，不取全局均值：`VirtualList` 先按 hint
                // 布局，实际高度更大时**会画到相邻项的区域**（gpui 不裁剪子元素）——
                // 用户看到的就是「工具卡片高度过高、正文串进卡片里」。高估的代价只是
                // 一点留白，低估的代价是布局错乱，两者代价不对称。
                //
                // 按 role 分桶：工具卡（40–200px）与正文（40–300px）量级不同，
                // 用一个全局均值会让两类互相污染。
                {
                    let items_for_hint = items.clone();
                    let cache = self.data().msg_heights.clone();
                    // 分桶兜底值按 `(消息表身份, 尺寸表版本)` 缓存：每帧重算就是
                    // n 次哈希查表（同「回写」那一族的开销）。
                    let (max_user, max_asst, max_other) = {
                        let mut d = derived.borrow_mut();
                        let rev = d.heights_rev;
                        match d.bucket {
                            Some((cached_rev, v)) if cached_rev == rev => v,
                            _ => {
                                let v = size_bucket_maxes(&items_for_hint, &cache);
                                d.bucket = Some((rev, v));
                                v
                            }
                        }
                    };
                    self.msg_list_state.set_size_hint_provider(move |ix| {
                        let m = items_for_hint.get(ix)?;
                        if let Some(h) = cache.borrow().get(&msg_height_key(m)) {
                            return Some(px(*h));
                        }
                        let bucket = match m.role.as_str() {
                            "user" => max_user,
                            "assistant" => max_asst,
                            _ => max_other,
                        };
                        (bucket > 0.).then(|| px(bucket))
                    });
                }
                let expand = self.data().expand.clone();
                let app = self.app_ref.clone();
                // 回退需要会话 id（消息操作按钮用）
                let sid = self.current_session.clone().unwrap_or_default();
                // 「思考中」指示器的两个输入：本轮是否在跑、哪条是末尾。
                // 判定本身在 `msg::stream_pending` 一处（气泡内与输入卡片控件行
                // 共用），这里只负责把「是不是末尾」喂进去。
                let streaming = self.busy();
                let tail_ix = self.data().messages.len().saturating_sub(1);
                // 时间戳落点预计算：本轮最后一条**有正文**的 assistant；整轮没有正文
                // （纯工具调用就结束）则兜底到最后一条 assistant。语义判据见
                // `msg::ts_anchor_flags` —— 不再用「下一条是不是 assistant」这句几何
                // 判据（`tool` 的 role 也不是 assistant，会把中间步误判成轮末）。
                // 值来自上面那份跨帧缓存（消息表没换就只是 Rc 拷贝）。
                let ts_flags = derived.borrow().ts_flags.clone();
                // 产出物：整表本身就是 `Rc`（缓存一份，不再每帧深拷贝整张表）
                let artifacts_map = self.data().turn_artifacts.clone();
                let artifacts_workdir = std::rc::Rc::new(self.data().artifacts_workdir.clone());
                gpui_list(self.msg_list_state.clone(), move |ix, _window, _cx| {
                    let Some(m) = items.get(ix) else {
                        return div().into_any_element();
                    };
                    // 这条是否属于**同一轮**的后续步骤（一轮多步 → 每步一条
                    // assistant 消息），用于弱化渲染与压紧留白。判据（含压缩点
                    // 例外）收敛在 `msg::same_turn_continuation` 一处。
                    let is_continuation = same_turn_continuation(&items, ix);
                    // 本条是不是这一轮的时间锚点（预计算，见上方 `ts_flags`）。
                    let show_ts = ts_flags.get(ix).copied().unwrap_or(false);
                    // 段渲染口径见 `render_msg_body`（思考块 / 工具卡可折叠，
                    // 结果按 `tool_calls` 的 id 关联）
                    let body = render_msg_body(
                        m,
                        ix,
                        &expand,
                        &app,
                        &sid,
                        is_continuation,
                        show_ts,
                        stream_pending(m, streaming && ix == tail_ix),
                    );
                    // 轮末产出物：挂在本轮最后一条消息下方（不新增列表 item，
                    // `seq` 不变式与滚动锚点算法都不碰）
                    let item = match artifact_files_for(&items, ix, &artifacts_map) {
                        Some(files) => div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .child(body)
                            .child(render_artifacts_block(
                                files,
                                artifacts_workdir.clone(),
                                &expand,
                                &app,
                                ix,
                            ))
                            .into_any_element(),
                        None => body,
                    };
                    // 兜底裁剪：hint 偏小或字体度量有误差时，溢出**只能被裁掉**，
                    // 不许画到相邻项的区域（gpui 默认不裁剪子元素，串位看着像
                    // 「工具卡片变高、正文串进卡片」）。
                    div()
                        .w_full()
                        .overflow_hidden()
                        .child(item)
                        .into_any_element()
                })
                .size_full()
            });
        if show_older {
            list_area = list_area.child(
                div()
                    .absolute()
                    .top_2()
                    .left_0()
                    .right_0()
                    .flex()
                    .flex_row()
                    .justify_center()
                    .child(
                        div()
                            .id("load-older")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .px_3()
                            .py_1()
                            .rounded_full()
                            .border_1()
                            .border_color(rgb(colors::BORDER()))
                            .bg(rgb(colors::BG_SECONDARY()))
                            .text_size(px(11.))
                            .text_color(rgb(colors::TEXT_SECONDARY()))
                            .cursor_pointer()
                            // 箭头用图标不用「↑」文本：项目里所有折叠 / 方向指示都是
                            // `IconName::*`（思考块、工具卡、待办条都如此），文本箭头在
                            // 不同字体下粗细与基线都对不齐。
                            .child(
                                svg()
                                    .path(IconName::ArrowUp.path())
                                    .size(px(11.))
                                    .text_color(rgb(colors::TEXT_SECONDARY())),
                            )
                            .child(if self.data().loading_older {
                                "正在加载更早的消息…".to_string()
                            } else {
                                "加载更早的消息".to_string()
                            })
                            .on_click(
                                cx.listener(|this, _, _window, cx| this.load_older_messages(cx)),
                            ),
                    ),
            );
        }
        col.child(list_area).into_any_element()
    }

    /// 事件流断线横幅：只在 `events_connected == false` 时出现。
    ///
    /// 为什么必须有：断线时界面会**停在某一轮中间不动**（按钮已回到「发送」、正文缺
    /// 最后一段），用户唯一的判断依据就是这条横幅 —— 否则只能怀疑应用卡死然后重启
    /// （用户实测就是这样恢复的）。重连成功后横幅自动消失，快照帧会把窗口对齐。
    pub(crate) fn render_connection_banner(&self) -> AnyElement {
        if self.events_connected {
            return div().into_any_element();
        }
        div()
            .px_4()
            .pb_2()
            .child(
                div()
                    .w_full()
                    .max_w(px(colors::CHAT_MAX_W))
                    .mx_auto()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(colors::WARNING()))
                    .bg(rgb(colors::BG_SECONDARY()))
                    .px_3()
                    .py_2()
                    .text_xs()
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child("与服务端的连接已断开，正在自动重连…（消息不会丢，恢复后会自动对齐）"),
            )
            .into_any_element()
    }

    /// 审批横幅 / 追问卡片 / 待办窄条：与消息列、输入卡片同宽居中。
    /// 三者空时各自返回 0 高元素，不占位。
    pub(crate) fn render_banners(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(colors::CHAT_MAX_W))
                    .child(self.render_approval_banner(cx)),
            )
            .child(
                div()
                    .w_full()
                    .max_w(px(colors::CHAT_MAX_W))
                    .child(self.render_connection_banner()),
            )
            // 追问面板**不在这里**：它替换输入框（见 `render_composer` 开头），
            // 与 vite `ChatInput` 同位置。
            //
            // 横向口径 = **消息列**，不是输入卡片：`w_full + max_w(896)` 再左右各 16，
            // 于是卡片宽 = 896-32 = 864，左边界与消息项里的正文 / 工具卡 / 产出物一致。
            // 输入卡片则宽 896（它没有这一层 `px_4`），这是刻意的：输入区单独宽一格
            // （2026-11 用户在原型里选定的 D 形态）。
            //
            // 两次实测都栽在这两层的关系上，别再动：
            // ① 本层漏了 `max_w(896)` → 卡片变成 896，比上面所有块宽 32（用户报「待办比会话宽」）；
            // ② 本层与 `render_todo_bar` 内层都写 `px_4` → 叠成 832，比输入框窄 64（用户报「待办变窄了」）。
            .child(
                div()
                    .w_full()
                    .max_w(px(colors::CHAT_MAX_W))
                    .px_4()
                    .child(self.render_todo_bar(cx)),
            )
            .into_any_element()
    }

    /// 「思考中…」此刻该不该出现。
    ///
    /// 判据仍收敛在 `msg::stream_pending` 一处（三态互斥）：只有**首 token 之前**
    /// （正文空、思考也空）算这里；思考内容一开始就切成气泡内的「思考中 · N 字」，
    /// 本函数随即返回 `false`（`StreamPending::Bubble`）。
    ///
    /// 落点 = **输入卡片底部控件行最左**（模型 / 思考 / 上下文环那一行的左端；
    /// 2026-11 用户从四个原型里选定）：① 不占额外高度；② 输入卡片高度恒定、
    /// 不随「忙 / 闲」抖动；③ 消息流末尾保持干净 —— 待办、工具卡下面不再挂一行
    /// 状态字（用户报的「思考中在待办下面」正是旧落点：列表下方、距卡片仅 8px）。
    fn hint_wanted(&self) -> bool {
        if hint_forced() {
            return true;
        }
        if !self.busy() {
            return false;
        }
        // **两态都归这里**（首 token 前 `Below`、思考已开始 `Bubble`）：思考内容一出现
        // 就把它挪到气泡内，会让提示从控件行「跳」到消息流末尾（左对齐 = 用户看到的
        // 「左下角」）。落点恒定的唯一办法是只留一处 —— 判据仍由 `stream_pending` 单点给。
        self.data()
            .messages
            .last()
            .map(|m| {
                matches!(
                    stream_pending(m, true),
                    StreamPending::Below | StreamPending::Bubble
                )
            })
            .unwrap_or(false)
    }

    /// 输入卡片内部的「思考中…」一行（控件行最左）。
    fn render_hint_inline(&self) -> Option<AnyElement> {
        if !self.hint_wanted() {
            return None;
        }
        // 有思考内容就把字数带上（原来这条信息在气泡里，现在并到控件行）
        let label = self
            .data()
            .messages
            .last()
            .map(thinking_chars)
            .filter(|n| *n > 0)
            .map(|n| format!("思考中 · {n} 字"))
            .unwrap_or_else(|| "思考中…".to_string());
        Some(
            div()
                .px_1()
                .child(render_stream_hint("stream-hint-composer", label))
                .into_any_element(),
        )
    }

    // 输入框高度**不再自己算**：`TextareaState::auto_grow(1, 8)` 按真实字形宽度测量
    // （见 `ClientApp::new` 里那段注释）。手写估算（"一行 58 个半角字符"）比真实
    // 宽度保守一半，导致「还没换行、光标走到一半」输入框就提前变高（用户实测）。

    /// 输入卡片 = **一体式卡片**（对齐 Tauri 版 `ChatInput`）：
    /// 外框限宽 896 居中、bg-secondary、rounded-2xl；卡片内 = 编辑器 + 底部控件行。
    pub(crate) fn render_composer(&self, cx: &mut Context<Self>) -> AnyElement {
        // 模型在追问时，问询面板**替换输入框**（对齐 vite `ChatInput` 的位置）：
        // 这一刻用户唯一该做的动作是回答问题，两个面板并排会让人不知道该点哪边。
        // 早先它挂在消息列下方当横幅（与 vite 不同形），用户实测指出「不如 vite 好看」。
        if self.data().clarification.is_some() {
            return div()
                .border_t_1()
                .border_color(rgb(colors::BORDER()))
                .bg(rgb(colors::BG_PRIMARY()))
                .px_4()
                .pt_3()
                // 与下方统计行贴紧（原 12px 会把那行文字推到窗口底边上）
                .pb_2()
                .child(self.render_clarification(cx))
                .into_any_element();
        }
        let ctx_pct = self.ctx_pct();
        let ctx_color = self.ctx_color();
        let ctx_has_usage = self.ctx_usage().is_some() && self.ctx_window() > 0;
        let ctx_center_text = if ctx_has_usage {
            format!("{ctx_pct}%")
        } else {
            "–".to_string()
        };
        div()
            .border_t_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_PRIMARY()))
            .px_4()
            .pt_3()
            // 与统计行贴紧：统计行是页面最末一个元素，这里留 12px 会把那行文字
            // 推到「离输入框远、离窗口底近」的位置（用户实测反馈）。
            .pb_2()
            .child(
                div()
                    .w_full()
                    .max_w(px(896.))
                    .mx_auto()
                    .rounded_2xl()
                    .border_1()
                    .border_color(rgb(colors::BORDER()))
                    .bg(rgb(colors::BG_SECONDARY()))
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_2()
                    // 兜底路径：Textarea 的 `on_paste` 是正解（见下），但它是组件内部
                    // 钩子——万一某次 gpui-component 升级改了触发时机，用户按 Ctrl+V
                    // 就会「什么都没发生」。这里再挂一层 `on_key_down`：只有贴图成功
                    // 才吞事件，纯文本仍交给 Textarea。两条路径都命中时靠
                    // `paste_image_from_item` 里的去重保证不会贴两份。
                    .on_key_down(
                        cx.listener(|this, ev: &gpui_kit::KeyDownEvent, _window, cx| {
                            let k = &ev.keystroke;
                            if k.modifiers.control
                                && k.key == "v"
                                && this.paste_image_from_clipboard(cx)
                            {
                                cx.stop_propagation();
                            }
                        }),
                    )
                    // 编辑器自身不画边框与底色（`appearance(false)`），
                    // 由外层卡片充当「输入框」——否则会看成上下分离的
                    // 两块（上面一个输入框 + 下面一排按钮），与 Tauri
                    // 版「按钮在输入框内」的形态不符。
                    .child({
                        // 待发送**图片**缩略图：在输入框上方（对齐 vite `ChatInput` 的
                        // `{images.length > 0 && ...}`）。文件引用不在这里 —— 它是正文
                        // 行内的 chip，与文字同一行（vite 也是行内 FileChipNode）。
                        let attachments = if self.composer_images.is_empty() {
                            None
                        } else {
                            Some(self.render_composer_attachments(cx))
                        };
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .children(attachments)
                            .child({
                                // Ctrl+V 的正解是 Textarea 自己的 `on_paste` 钩子（gpui-component
                                // 专门为「粘贴图片 / 文件」留的，等价于 Web 的 `onPaste`），
                                // **不是**外层 `on_key_down`：后者在冒泡阶段根本拿不到事件
                                // （Textarea 内建的 paste action 先消费掉了），实测现象就是
                                // 「焦点在输入框里按 Ctrl+V 没反应，只能点按钮」。
                                // 返回 `false` 时文本粘贴照常走默认实现，不抢。
                                // 输入区：自研编辑器（键盘 / IME / 粘贴分流都在
                                // `ComposerState` 里；`min_h` 只是兜底，高度由
                                // `ComposerBody` 按行数算）
                                // 内边距**由外层给**：自绘元素从 bounds 原点起画，不包一层
                                // 就会像用户截图那样「光标贴着左边缘」
                                div()
                                    .min_h(px(44.))
                                    .w_full()
                                    .px_3()
                                    .py_2()
                                    .child(self.input.clone())
                            })
                    })
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            // 「思考中…」落在控件行最左（模型 / 思考 / 上下文环之前）
                            .children(self.render_hint_inline())
                            .child(div().flex_1())
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    // 控件顺序对齐 vite `ChatInput`：模型 → 思考 → 上下文环 → 发送
                                    //
                                    // 图片 / 文件一律走 **Ctrl+V**（2026-11 用户拍板）：这里不再放
                                    // 「插入图片 / 插入文件 / 从剪贴板粘贴」三个按钮。同一能力开三个
                                    // 入口只会让人猜「到底该点哪个」；而粘贴通道在 Textarea 的
                                    // `on_paste` 里已经覆盖两种载荷（图片 → `paste_image_from_item`，
                                    // 文件路径 → `paste_files_from_item` 转 `@file:"…"` 引用）。
                                    .child(
                                        // 模型选择：浮层挂在自己身上（`relative` 定位 +
                                        // `deferred` 延迟绘制）——这样它出现在**按钮正上方**，
                                        // 且画在卡片边框之后（不会透出下面的线）
                                        div()
                                            .id("model-select")
                                            .relative()
                                            // 标记「这一下按在触发按钮上」：浮层的点外关闭据此
                                            // 让路（理由见 `close_composer_popovers`）
                                            .capture_any_mouse_down(cx.listener(
                                                |this, _, _, _cx| {
                                                    this.popover_trigger_pressed = true;
                                                },
                                            ))
                                            .px_1()
                                            .py_1()
                                            .rounded_lg()
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(rgb(colors::TEXT_PRIMARY()))
                                            .child(self.current_model_label())
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                this.model_menu_open = !this.model_menu_open;
                                                this.thinking_menu_open = false;
                                                this.data_mut().ctx_panel_open = false;
                                                cx.notify();
                                            }))
                                            .children(if self.model_menu_open {
                                                Some(deferred(self.render_model_menu(cx)))
                                            } else {
                                                None
                                            }),
                                    )
                                    // 思考强度（当前模型没声明档位时这里是空）
                                    .children(self.render_thinking_select(cx))
                                    .child(
                                        // 上下文环：百分比在**圈内**（vite 同形态）。
                                        // ⚠️ 环值口径是 **0-100**（库约定），不是 0-1
                                        // ——写 0-1 时环永远是空的。
                                        div()
                                            .id("ctx-ring-btn")
                                            .relative()
                                            // 标记「这一下按在触发按钮上」（见模型按钮处的说明）
                                            .capture_any_mouse_down(cx.listener(
                                                |this, _, _, _cx| {
                                                    this.popover_trigger_pressed = true;
                                                },
                                            ))
                                            .flex()
                                            .items_center()
                                            .px_1()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .child(
                                                ProgressCircle::new("ctx-ring")
                                                    .value(ctx_pct as f32)
                                                    .size(px(30.))
                                                    .color(Hsla::from(rgb(ctx_color)))
                                                    .child(
                                                        div()
                                                            .text_size(px(9.))
                                                            .text_color(rgb(if ctx_has_usage {
                                                                colors::TEXT_SECONDARY()
                                                            } else {
                                                                colors::TEXT_TERTIARY()
                                                            }))
                                                            .child(ctx_center_text),
                                                    ),
                                            )
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                this.data_mut().ctx_panel_open =
                                                    !this.data().ctx_panel_open;
                                                // 三个浮层互斥：开一个收另外两个
                                                this.model_menu_open = false;
                                                this.thinking_menu_open = false;
                                                if !this.data().ctx_panel_open {
                                                    this.data_mut().ctx_compress = None;
                                                }
                                                cx.notify();
                                            }))
                                            .children(if self.data().ctx_panel_open {
                                                Some(deferred(self.render_ctx_panel(cx)))
                                            } else {
                                                None
                                            }),
                                    )
                                    .child({
                                        let stopping = self.busy();
                                        div()
                                            .id("send")
                                            .px_3()
                                            .py_1()
                                            .rounded_xl()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .bg(if stopping {
                                                rgb(colors::ERROR())
                                            } else {
                                                rgb(colors::ACCENT())
                                            })
                                            .text_color(rgb(0xffffff))
                                            .cursor_pointer()
                                            // 与 Tauri 版 `ChatInput` 同形：图标 + 文案
                                            // （发送 = lucide `Send`，停止 = 实心方块）
                                            .child(if stopping {
                                                // vite 版是 `<Square className="fill-current" />`
                                                // —— lucide 的描边矩形被 `fill-current` 填满，
                                                // 看起来是**实心**方块。GPUI 这边 `svg()` 渲染的是
                                                // lucide 原始 stroke 版（空心方框），改不了 fill，
                                                // 所以直接画一个白方块。尺寸照抄 lucide 的几何：
                                                // 24 视口里 `rect x=3 y=3 w=18 h=18 rx=2`，按 16px
                                                // 渲染即 12×12 的实心块、1.3px 圆角（用 12px 与
                                                // 1.5px 的圆角，放大截图核对过形状）。
                                                div()
                                                    .w(px(12.))
                                                    .h(px(12.))
                                                    .rounded(px(1.5))
                                                    .bg(rgb(0xffffff))
                                                    .into_any_element()
                                            } else {
                                                svg()
                                                    .path(IconName::Send.path())
                                                    .size(px(14.))
                                                    .text_color(rgb(0xffffff))
                                                    .into_any_element()
                                            })
                                            .child(if stopping { "停止" } else { "发送" })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                if this.busy() {
                                                    this.stop_current_turn(cx);
                                                } else {
                                                    this.send_current_input(window, cx);
                                                }
                                            }))
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// 输入卡片下方统计行：会话累计（未命中/命中/输出/命中率）+ 最近一轮性能
    /// （TTFT / tok/s）。
    ///
    /// **无数据时也占固定高度**（`USAGE_LINE_H`）。早先空数据直接返回 0 高元素，
    /// 而 `open_session` 会把 `session_usage` / `request_perf` 清空等新数据回来
    /// —— 那一瞬间整行消失，输入区矮 20 多像素、消息列表可视高度跟着变，
    /// 表现就是「多个会话间切换时上下抖动」（用户实测）。恒定高度让切换前后
    /// 布局不变。
    pub(crate) fn render_usage_line(&self) -> AnyElement {
        // 两组分开：左边「会话累计」（未命中 / 缓存命中 / 输出 / 命中率），
        // 右边「最近一轮性能」（TTFT / tok/s）。早先整行居中，一长一短互相推挤，
        // 读起来像两段不相干的话；分开后左边永远从同一条竖线起排、右边永远贴右
        // 边界，扫视时位置固定。
        let mut left = div().flex().flex_row().items_center().gap_2();
        let mut right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            // 右组不参与压缩：窗口窄时宁可让左组少显示，也不能把「TTFT」挤成两行
            .flex_shrink_0();
        // 水平内边距必须与输入卡片那一层对齐：`composer` 外层是 `px_4`，卡片在它
        // 里面按 `max_w(896)` 居中；这一行原先直接挂在内容列上，少了一层 `px_4`，
        // 屏幕一宽就比输入框每边多出 16px —— 看着像顶到了窗口两端（用户实测）。
        let inner = div()
            .w_full()
            .max_w(px(colors::CHAT_MAX_W))
            .mx_auto()
            .h(px(USAGE_LINE_H))
            .flex()
            .flex_row()
            // 贴顶而非垂直居中：整行是页面最末一个元素，居中会让文字看起来
            // 偏向窗口底部（用户实测：「离输入框远、离底部近」）。贴顶后上方
            // 只留输入卡片那一段间距，下方自然空出一截，视觉上就贴住输入框了。
            .items_start()
            .text_size(px(11.))
            .text_color(rgb(colors::TEXT_TERTIARY()));
        // 显示值优先取**动画中间帧**（`usage_shown`）：它只在数值刚变的那 260ms 里
        // 非空，其余时刻回落到权威值 `session_usage`。两者都是 `(未命中, 命中, 输出)`。
        let shown = self.data().usage_shown.or(self.data().session_usage);
        if shown.is_none() && self.data().request_perf.is_none() {
            // 空内容但**等高**：占位不留白条，也不让布局跳
            return div().px_4().child(inner).into_any_element();
        }
        let dot = || div().text_color(rgb(colors::BORDER())).child("·");
        if let Some((uncached, cached, completion)) = shown {
            let total = uncached + cached;
            let hit_rate = if total > 0 {
                (cached as f64 / total as f64 * 100.0).round() as u64
            } else {
                0
            };
            left = left
                .child(div().child(format!("未命中输入 {}", group_thousands(uncached))))
                .child(dot())
                .child(div().child(format!("缓存命中输入 {}", group_thousands(cached))))
                .child(dot())
                .child(div().child(format!("输出 {}", group_thousands(completion))))
                .child(dot())
                .child(div().child(format!("缓存命中率 {hit_rate}%")));
        }
        if let Some((ttft, duration, completion)) = self.data().request_perf {
            right = right.child(div().child(format!(
                "TTFT {}",
                ttft.map(format_ms).unwrap_or_else(|| "—".to_string())
            )));
            if let Some(tps) = tokens_per_sec(ttft, duration, completion) {
                right = right
                    .child(dot())
                    .child(div().child(format!("{tps} tok/s")));
            }
        }
        // 左组 `flex_1`：占满剩余宽度（内部仍从左排），右组因此被推到最右；
        // 左组为空时也一样（空 div 吃掉宽度），右边不会掉到左边来。
        div()
            .px_4()
            .child(inner.child(left.flex_1()).child(right))
            .into_any_element()
    }

    /// 收掉输入卡片上的三个浮层（模型 / 思考 / 上下文），返回是否真的收了。
    ///
    /// 三个浮层各自的「点浮层外面就关闭」都走这里：它们挂在 `.on_mouse_down_out()`
    /// 上——gpui 的**捕获阶段**、鼠标落在自己 bounds 之外时触发，和 gpui-component
    /// 的 `Select` / `Popover` / `PopupMenu` 是同一个手法。效果是点输入框、点侧栏、
    /// 点消息列表、点发送按钮都会顺手收掉面板，不用再点一次同一个按钮（用户实测指出
    /// 此前必须手点两下）。
    ///
    /// ⚠️ 三个**触发按钮**在浮层 bounds 之外，不处理的话「按下」先被浮层判成「点了
    /// 外面」关掉，「抬起」时按钮的 `on_click` 又按新状态 toggle 回打开——用户看到的
    /// 就是「点按钮关不掉」。这里用 `ClientApp::popover_trigger_pressed` 这条标记
    /// 把「按下点在按钮上」告诉浮层，**不能**改成在按钮上 `stop_propagation()`：
    /// gpui 的 `on_click` 要靠**同一次按下的冒泡阶段**写入 `pending_mouse_down`
    /// （见 `elements/div.rs` 里那对 `on_mouse_event`），捕获阶段一停，冒泡整段被
    /// 跳过，按钮彻底点不动（实测症状）。
    ///
    /// 关面板时连 `ctx_compress`（压缩结果提示）一起清，与点圆环关闭时的口径一致。
    pub(crate) fn close_composer_popovers(&mut self) -> bool {
        let had = self.model_menu_open || self.thinking_menu_open || self.data().ctx_panel_open;
        self.model_menu_open = false;
        self.thinking_menu_open = false;
        self.data_mut().ctx_panel_open = false;
        self.data_mut().ctx_compress = None;
        had
    }

    /// 上下文详情浮层（点圆环弹出）：占用 / 缓存命中 / 输出 +「压缩会话」。
    /// 环本身只是缩略，口径（最近一轮 vs 会话累计）写在浮层里。
    pub(crate) fn render_ctx_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let ctx_pct = self.ctx_pct();
        let ctx_usage = self.ctx_usage();
        let ctx_window = self.ctx_window();
        // 「左标签 / 右值」一行（详情面板三行共用）
        let kv_row = |label: &'static str, value: String| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().text_color(rgb(colors::TEXT_TERTIARY())).child(label))
                .child(div().flex_1())
                .child(div().text_color(rgb(colors::TEXT_PRIMARY())).child(value))
        };
        // 上下文详情面板（对齐 vite `ContextRing` 的浮层）：占用 / 缓存命中 / 输出
        // +「压缩会话」。环本身只是缩略，口径（最近一轮 vs 会话累计）写在面板里。
        let mut ctx_panel = div()
            .absolute()
            // 相对**环本身**定位（环容器是 `.relative()`）：浮层贴环的正上方
            .bottom(px(34.))
            .right(px(0.))
            .w(px(300.))
            .rounded_lg()
            .border_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_PRIMARY()))
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .text_xs()
            // 点面板外面（输入框 / 侧栏 / 消息列表 / 其它按钮）就收起
            .on_mouse_down_out(cx.listener(|this, _, _window, cx| {
                // 按下点在触发按钮上 = 用户想「用按钮关面板」：让给按钮的 on_click
                if this.popover_trigger_pressed {
                    return;
                }
                if this.close_composer_popovers() {
                    cx.notify();
                }
            }))
            // 面板挡住的地方不该再让下层响应：gpui 的鼠标/滚轮是「命中链全员响应」，
            // 只有 `BlockMouse` 才截断（机制详见 `main.rs` 图片遮罩处的说明）。
            .occlude()
            .child(kv_row(
                "上下文占用",
                match ctx_usage {
                    Some(u) if ctx_window > 0 => format!(
                        "{} / {}（{ctx_pct}%）",
                        group_thousands(u.prompt_tokens),
                        group_thousands(ctx_window)
                    ),
                    Some(u) => format!("{} token（窗口未知）", group_thousands(u.prompt_tokens)),
                    None => "还没有用量数据".to_string(),
                },
            ))
            .child(kv_row(
                "缓存命中",
                match ctx_usage {
                    Some(u) if u.cache_read > 0 => format!(
                        "{} token（{}%）",
                        group_thousands(u.cache_read),
                        (u.cache_read as f64 / u.prompt_tokens.max(1) as f64 * 100.0).round()
                            as u64
                    ),
                    Some(_) => "0（提供商未返回明细）".to_string(),
                    None => "—".to_string(),
                },
            ))
            .child(kv_row(
                "输出",
                match ctx_usage {
                    Some(u) => format!("{} token", group_thousands(u.completion_tokens)),
                    None => "—".to_string(),
                },
            ))
            .child(
                div()
                    .pt_1()
                    .border_t_1()
                    .border_color(rgb(colors::BORDER()))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child("以上为最近一轮请求 · 输入框下方小字为会话累计"),
            );
        // 压缩点**可见入口**：会话链里有压缩点就在浮层里给一行，点击滚到列表顶
        // （`render_window` 已把最近一条压缩点提到窗口最前）。
        //
        // 为什么必须有：压缩点只是历史里一条很长的摘要消息，落在窗口外就完全
        // 不可见——用户实测「上下文占比从 58% 掉到 2%，一个压缩点都没找到」
        // （native 是被 60 条窗口截掉，Web 是被 50 条分页挡在第 3 页）。
        let marker_positions: Vec<usize> = self
            .data()
            .messages
            .iter()
            .enumerate()
            .filter(|(_, m)| m.compression)
            .map(|(i, _)| i)
            .collect();
        if let Some(first) = marker_positions.first().copied() {
            ctx_panel = ctx_panel.child(
                div()
                    .id("ctx-jump-marker")
                    .w_full()
                    .py(px(5.))
                    .rounded_lg()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .cursor_pointer()
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child(
                        svg()
                            .path(IconName::Minimize2.path())
                            .size(px(12.))
                            .text_color(rgb(colors::TEXT_SECONDARY())),
                    )
                    .child(format!(
                        "压缩点 {} 处 · 跳到最近一次",
                        marker_positions.len()
                    ))
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        this.msg_list_state.scroll_to(gpui_kit::ListOffset {
                            item_ix: first,
                            offset_in_item: px(0.),
                        });
                        this.data_mut().ctx_panel_open = false;
                        cx.notify();
                    })),
            );
        }
        // 压缩按钮：流式中 / 压缩中不可点（同 vite 的 disabled 口径）
        let compressing = self.ctx_compressing;
        let can_compress =
            self.current_session.is_some() && ctx_usage.is_some() && !compressing && !self.busy();
        let btn_color = if can_compress {
            colors::TEXT_SECONDARY()
        } else {
            colors::TEXT_TERTIARY()
        };
        let mut compress_btn = div()
            .id("ctx-compress")
            .w_full()
            .py(px(5.))
            .rounded_lg()
            .border_1()
            .border_color(rgb(colors::BORDER()))
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap_1()
            .text_color(rgb(btn_color))
            .child(
                svg()
                    .path(if compressing {
                        IconName::LoaderCircle.path()
                    } else {
                        IconName::Minimize2.path()
                    })
                    .size(px(12.))
                    .text_color(rgb(btn_color)),
            )
            .child(if compressing {
                "压缩中…".to_string()
            } else if ctx_usage.is_some() {
                format!("压缩会话（当前占用 {ctx_pct}%）")
            } else {
                "压缩会话".to_string()
            });
        if can_compress {
            compress_btn = compress_btn
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _window, cx| this.compress_session(cx)));
        }
        ctx_panel = ctx_panel.child(compress_btn);
        if let Some((ok, msg)) = &self.data().ctx_compress {
            ctx_panel = ctx_panel.child(
                div()
                    .text_color(rgb(if *ok {
                        colors::SUCCESS()
                    } else {
                        colors::ERROR()
                    }))
                    .child(msg.clone()),
            );
        }
        ctx_panel.into_any_element()
    }

    /// 思考强度选择器（对齐 vite `ThinkingSelect`）：档位来自当前模型声明，
    /// 模型不支持思考时**整块不渲染**（返回 None，不占位）；`off` 档显示为「default」。
    pub(crate) fn render_thinking_select(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // 思考强度选择器（vite `ThinkingSelect` 同口径）：档位来自当前模型声明，
        // 模型不支持思考时**整块不渲染**（不占位）；`off` 档如实显示为「default」。
        let thinking_open = self.thinking_menu_open;
        let thinking_label = self.thinking_label();
        let mut thinking_select: Option<AnyElement> = None;
        if let Some(opts) = self.thinking_options() {
            let mut dd = div()
                .absolute()
                .bottom(px(26.))
                .right(px(0.))
                .w(px(160.))
                .rounded_lg()
                .border_1()
                .border_color(rgb(colors::BORDER()))
                .bg(rgb(colors::BG_PRIMARY()))
                .py_1()
                .flex()
                .flex_col()
                // 点浮层外面就收起（见 `close_composer_popovers`）
                .on_mouse_down_out(cx.listener(|this, _, _window, cx| {
                    // 按下点在触发按钮上 = 用户想「用按钮关面板」：让给按钮的 on_click
                    if this.popover_trigger_pressed {
                        return;
                    }
                    if this.close_composer_popovers() {
                        cx.notify();
                    }
                }))
                // 挡住的地方不该再让下层响应
                .occlude();
            for (ix, opt) in opts.iter().enumerate() {
                // `off` = 不附加思考参数（None）；其余档位值原样发后端
                let value: Option<String> = if opt == "off" {
                    None
                } else {
                    Some(opt.clone())
                };
                let label = if opt == "off" {
                    "default".to_string()
                } else {
                    opt.clone()
                };
                let is_current = value == self.data().thinking;
                let mut row = div()
                    .id(("thinking-opt", ix))
                    .px_3()
                    .py_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .text_xs();
                row = if is_current {
                    row.text_color(rgb(colors::ACCENT()))
                } else {
                    row.text_color(rgb(colors::TEXT_PRIMARY()))
                };
                dd = dd.child(
                    row.child(div().flex_1().child(label))
                        .children(if is_current {
                            Some(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(12.))
                                    .text_color(rgb(colors::ACCENT())),
                            )
                        } else {
                            None
                        })
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            this.select_thinking(value.clone(), cx);
                        })),
                );
            }
            thinking_select = Some(
                div()
                    .id("thinking-select")
                    .relative()
                    // 标记「这一下按在触发按钮上」（见模型按钮处的说明）
                    .capture_any_mouse_down(cx.listener(|this, _, _, _cx| {
                        this.popover_trigger_pressed = true;
                    }))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded_lg()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(format!("思考 {thinking_label}"))
                    .child(
                        svg()
                            .path(IconName::ChevronDown.path())
                            .size(px(12.))
                            .text_color(rgb(colors::TEXT_TERTIARY())),
                    )
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.thinking_menu_open = !this.thinking_menu_open;
                        // 三个浮层互斥：开一个收另外两个
                        this.model_menu_open = false;
                        this.data_mut().ctx_panel_open = false;
                        cx.notify();
                    }))
                    .children(if thinking_open {
                        Some(deferred(dd))
                    } else {
                        None
                    })
                    .into_any_element(),
            );
        }
        thinking_select
    }

    /// 模型下拉浮层（按钮在输入卡片里，这里只造浮层内容）：
    /// 只列带 `chat` 能力的模型（capabilities 是 kebab-case 数组，后端拼成 `/` 分隔串）。
    pub(crate) fn render_model_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        // 模型下拉候选：只列带 `chat` 能力的模型（与 Tauri 版 `ModelSelector` 同口径，
        // capabilities 是 kebab-case 数组，后端拼成 `/` 分隔的串）
        let chat_models: Vec<(String, String)> = self
            .models
            .iter()
            .filter(|m| m.capabilities.split('/').any(|c| c == "chat"))
            .map(|m| (m.provider.clone(), m.name.clone()))
            .collect();
        let mut menu = div()
            .absolute()
            // 相对**模型按钮**定位：浮层贴在它正上方（不再统一吊在控件行右端）
            .bottom(px(30.))
            .right(px(0.))
            .w(px(256.))
            .rounded_lg()
            .border_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_PRIMARY()))
            .py_1()
            .flex()
            .flex_col()
            // 点浮层外面就收起（点输入框、点侧栏……见 `close_composer_popovers`）
            .on_mouse_down_out(cx.listener(|this, _, _window, cx| {
                // 按下点在触发按钮上 = 用户想「用按钮关面板」：让给按钮的 on_click
                if this.popover_trigger_pressed {
                    return;
                }
                if this.close_composer_popovers() {
                    cx.notify();
                }
            }))
            // 挡住的地方不该再让下层响应（gpui 鼠标/滚轮是「命中链全员响应」）
            .occlude();
        for (ix, (provider, name)) in chat_models.iter().enumerate() {
            let provider = provider.clone();
            let name = name.clone();
            let is_current = self
                .data()
                .session_model
                .as_ref()
                .map(|(p, m)| p == &provider && m == &name)
                .unwrap_or(false);
            let mut row = div()
                .id(("model-option", ix))
                .px_3()
                .py_2()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .cursor_pointer()
                .text_xs();
            if is_current {
                row = row.text_color(rgb(colors::ACCENT()));
            } else {
                row = row.text_color(rgb(colors::TEXT_PRIMARY()));
            }
            let label = name.clone();
            let prov = provider.clone();
            menu = menu.child(
                row.child(div().flex_1().child(name))
                    .child(
                        div()
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(provider),
                    )
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        this.select_chat_model(prov.clone(), label.clone(), cx);
                    })),
            );
        }
        menu.into_any_element()
    }

    /// 输入卡片里的附件条：图片缩略图 + 文件引用 chip（每个都带移除按钮）。
    ///
    /// 图片在前、文件在后（同一 `flex_wrap` 行内混排：图片 64×64、chip 单行高，
    /// 混排时按行对齐，不会出现两套列表）。
    ///
    /// 抽成独立方法只为**压 `render_chat` 的栈帧**（GPUI 递归 prepaint，单帧过大
    /// 会栈溢出）。
    pub(crate) fn render_composer_attachments(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut strip = div().w_full().flex().flex_row().flex_wrap().gap_2();
        for (i, src) in self.composer_images.iter().enumerate() {
            // 解码走**跨帧缓存**（同消息气泡那条路，见 `msg::cached_image`）：
            // 输入框一有附件就是每帧重渲染，逐帧重解 base64 白烧 CPU。
            let Some(cached) = cached_image(src) else {
                continue;
            };
            let arc = cached.image.clone();
            // 缩略图点击放大（对齐会话内图片的行为）：与消息里的图片走**同一个**
            // 全屏遮罩（`ClientApp::zoomed_image`），不再出现「会话里的图能放大、
            // 输入框里的不能」（用户实测指出）。
            let arc_for_click = arc.clone();
            strip = strip.child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap_1()
                    .child(
                        div()
                            .id(("attach-img", i))
                            .cursor_pointer()
                            // 超长图（截图长条）会撑破缩略图、压到下方文字上（用户实测）：
                            // 外层容器**也**定死 64×64 并裁剪，`object_fit(Cover)` 才有边界
                            // 可用；`flex_shrink_0` 防止它被同一行的文件 chip 挤扁。
                            .w(px(64.))
                            .h(px(64.))
                            .flex_shrink_0()
                            .overflow_hidden()
                            .rounded_md()
                            .child(
                                gpui_kit::img(gpui_kit::ImageSource::Image(arc))
                                    // 对齐 vite `ChatInput` 的 `w-16 h-16 rounded-lg object-cover`：
                                    // **定尺寸 + Cover 裁剪**，不是 `max_w/max_h` 的
                                    // Contain —— 后者元素框是 64×64 而图非正方形时会
                                    // 上下/左右留白（用户实测的「缩略图上下有白条」）。
                                    .w(px(64.))
                                    .h(px(64.))
                                    .object_fit(gpui_kit::ObjectFit::Cover),
                            )
                            .on_click(cx.listener(move |this, _, _w, cx| {
                                this.zoomed_image = Some(arc_for_click.clone());
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id(("rm-attach", i))
                            .px_1()
                            .rounded_md()
                            .cursor_pointer()
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(10.))
                                    .text_color(rgb(colors::TEXT_TERTIARY())),
                            )
                            .on_click(cx.listener(move |this, _, _w, cx| {
                                if i < this.composer_images.len() {
                                    this.composer_images.remove(i);
                                }
                                cx.notify();
                            })),
                    ),
            );
        }
        strip.into_any_element()
    }

    /// 从系统剪贴板贴图片（截图后直接 Ctrl+V / 点「粘贴图片」）。
    ///
    /// 为何必要：用户排查界面问题的方式就是**截图 → 粘贴**。没有这条路就只能
    /// 「附件 → 翻文件夹找图」，而截图往往只存在剪贴板里。
    ///
    /// GPUI 的 `ClipboardEntry::Image` 直接给原始字节 + 格式，不必落盘，
    /// 复用 [`bytes_to_data_url`] 转成后端认的 data URL。
    /// 返回是否真贴上（剪贴板没有图片时返回 `false`，调用方保留文本粘贴）。
    pub(crate) fn paste_image_from_clipboard(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(item) = cx.read_from_clipboard() else {
            return false;
        };
        self.paste_image_from_item(&item, cx)
    }

    /// 从一份剪贴板载荷里取图片贴成待发送附件（**输入框 `on_paste` 与按钮共用**）。
    ///
    /// 后端只认 PNG/JPEG/WebP/GIF，而 Windows 截图（Win+Shift+S）给的是 BMP ——
    /// 这里统一过 `normalize_image_for_api` 转码，避免「贴上去看着好好的、一发就
    /// 400 不支持的图片格式」（实测踩过）。
    /// 返回是否真贴上（没有图片时返回 `false`，文本粘贴照常走默认实现）。
    pub(crate) fn paste_image_from_item(
        &mut self,
        item: &gpui_kit::ClipboardItem,
        cx: &mut Context<Self>,
    ) -> bool {
        for entry in &item.entries {
            let gpui_kit::ClipboardEntry::Image(img) = entry else {
                continue;
            };
            let mime = match img.format {
                gpui_kit::ImageFormat::Png => "image/png",
                gpui_kit::ImageFormat::Jpeg => "image/jpeg",
                gpui_kit::ImageFormat::Gif => "image/gif",
                gpui_kit::ImageFormat::Bmp => "image/bmp",
                _ => "image/png",
            };
            let Some((mime, bytes)) = normalize_image_for_api(mime, &img.bytes) else {
                self.set_status("剪贴板图片无法解码（格式不支持），未贴上".to_string());
                cx.notify();
                return false;
            };
            let Some(url) = bytes_to_data_url(&mime, &bytes) else {
                self.set_status("剪贴板图片超过 8MB，未贴上".to_string());
                cx.notify();
                return false;
            };
            // 去重：`Textarea::on_paste` 与外层 `on_key_down` 是**两条**都可能命中的
            // 路径（见 `render_composer` 的注释），同一张图不能被贴两份。
            if self.composer_images.iter().any(|u| u == &url) {
                return true;
            }
            // 张数上限与 Web 版一致（4 张）：再多既撑上下文，也会让模型抓不到重点
            if self.composer_images.len() >= MAX_COMPOSER_IMAGES {
                self.set_status(format!(
                    "最多 {} 张图片（先删掉一些再贴）",
                    MAX_COMPOSER_IMAGES
                ));
                cx.notify();
                // 返回 true：这次粘贴算「已处理」，不让文本通道再插一遍
                return true;
            }
            self.composer_images.push(url);
            self.set_status("已从剪贴板贴上图片".to_string());
            cx.notify();
            return true;
        }
        false
    }

    /// 剪贴板里的**文件**（资源管理器 Ctrl+C / 拖入）→ 草稿区文件 chip。
    ///
    /// 与 Web 版的「路径通道」同一口径：模型拿到路径，自己决定读不读——比塞 base64
    /// 省上下文，也避免「复制的 png 变成模型读不了的二进制块」。
    ///
    /// **不再往输入框插 `` `@file:"…"` `` 原文**：`Textarea` 是纯文本编辑器，插进去
    /// 就是一长串反引号包着的路径（用户实测截图报的就是这条）。改为草稿区 chip
    /// （图标 + 文件名 + ×，见 [`render_composer_attachments`]），发送时才展开成
    /// 同一份 `@file:` 标记——序列化口径与 Web 版完全一致，后端零改动。
    ///
    /// 返回是否收下了东西（没有文件条目返回 `false`，纯文本粘贴照常走默认实现）。
    pub(crate) fn paste_files_from_item(
        &mut self,
        item: &gpui_kit::ClipboardItem,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut paths: Vec<String> = Vec::new();
        for entry in &item.entries {
            let gpui_kit::ClipboardEntry::ExternalPaths(ext) = entry else {
                continue;
            };
            for path in ext.paths() {
                paths.push(path.to_string_lossy().to_string());
            }
        }
        if paths.is_empty() {
            return false;
        }
        self.attach_files(paths, cx)
    }

    /// 收下一批文件引用（**去重 + 上限 + 状态行**的唯一实现）。
    ///
    /// 两个入口共用：剪贴板粘贴（[`Self::paste_files_from_item`]）与自动化动作
    /// （`paste_files` 带 `paths` 时直接进来）。后者存在的原因是断言不能依赖系统
    /// 剪贴板：`Clipboard::SetFileDropList` 在剪贴板被别的程序独占时会失败，那属于
    /// 环境问题，不该让界面断言假红。
    ///
    /// 落点是**编辑器里的行内 chip**（`ComposerState::insert_file_ref`）——文件引用
    /// 与文字同属一条正文流，序列化后就是 `` `@file:"…"` ``。早先这里写的是附件区的
    /// 一份独立列表（`composer_files`）：`Ctrl+V` 改走编辑器之后，那份状态只剩自动化
    /// 在写，界面却只显示编辑器里的 chip —— 两条路径各维护一份引用，收干不留第二份。
    ///
    /// 返回是否真的收下了东西。
    pub(crate) fn attach_files(&mut self, paths: Vec<String>, cx: &mut Context<Self>) -> bool {
        let input = self.input.clone();
        let mut added = 0usize;
        let mut overflow = false;
        input.update(cx, |state, cx| {
            let mut existing: Vec<String> = state
                .buffer
                .file_refs()
                .into_iter()
                .map(|r| r.path)
                .collect();
            for raw in paths {
                let p = raw.trim().to_string();
                if p.is_empty() {
                    continue;
                }
                // 去重：粘贴与外层快捷键都可能命中，同一份文件不能被引用两次
                if existing.contains(&p) {
                    continue;
                }
                // 一次粘贴最多 20 个引用（与 Web 版同数）：超了只丢多余项
                if existing.len() >= MAX_COMPOSER_FILES {
                    overflow = true;
                    continue;
                }
                state.insert_file_ref(&p, cx);
                existing.push(p);
                added += 1;
            }
        });
        if added == 0 && !overflow {
            return false;
        }
        if overflow {
            self.set_status(format!(
                "最多引用 {MAX_COMPOSER_FILES} 个文件（多余的没加进来）"
            ));
        } else {
            self.set_status(format!("已引用 {added} 个文件"));
        }
        cx.notify();
        true
    }

    /// 清空输入框。
    ///
    /// 只给自动化收尾用（测完不让残留文本污染用户下一次发送）。转的是
    /// `TextareaState::set_value` 这个既有 API，没有第二套写入口。
    pub(crate) fn clear_composer(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let input = self.input.clone();
        input.update(cx, |state, cx| state.clear(cx));
        cx.notify();
        Ok(())
    }
}

/// 本轮产出物：按「该轮锚点（用户消息 id）」查表。
///
/// 只在 `ix` 是本轮**最后一条消息**、且下一条是 user（新一轮）或已到末尾时返回，
/// 这样块不会插在轮中间。锚点向前找最近一条真 user；压缩点是 user 角色但带
/// `compression` 标记，不算轮起点。
fn artifact_files_for(
    items: &[MsgRow],
    ix: usize,
    map: &std::collections::HashMap<String, Vec<ArtifactRow>>,
) -> Option<Vec<ArtifactRow>> {
    let m = items.get(ix)?;
    if m.role == "user" {
        return None;
    }
    if let Some(next) = items.get(ix + 1) {
        if next.role != "user" {
            return None;
        }
    }
    let anchor = items[..=ix]
        .iter()
        .rev()
        .find(|r| r.role == "user" && !r.compression)?;
    map.get(&anchor.id).cloned()
}

/// 尺寸表的**分桶兜底值**：`(user, assistant, 其它)` 三类各自的最大已测高度。
///
/// 取最大值而不是均值：`VirtualList` 先按 hint 布局，实际更高时会画到相邻项区域
/// （gpui 不裁剪子元素）；高估只是多一点留白，低估是串位，两者代价不对称。
/// 按 role 分桶是因为工具卡（40–200px）与正文（40–300px）量级不同，一个全局
/// 均值会让两类互相污染。
///
/// 抽成纯函数只为能被单测覆盖，并且让渲染闭包不再每帧扫一遍全表（调用方按
/// `(消息表身份, 尺寸表版本)` 缓存结果，见 `MsgDerived::bucket`）。
fn size_bucket_maxes(
    items: &[MsgRow],
    cache: &std::cell::RefCell<std::collections::HashMap<MsgHeightKey, f32>>,
) -> (f32, f32, f32) {
    let (mut max_user, mut max_asst, mut max_other) = (0f32, 0f32, 0f32);
    let c = cache.borrow();
    for m in items.iter() {
        let Some(h) = c.get(&msg_height_key(m)).copied() else {
            continue;
        };
        let slot = match m.role.as_str() {
            "user" => &mut max_user,
            "assistant" => &mut max_asst,
            _ => &mut max_other,
        };
        if h > *slot {
            *slot = h;
        }
    }
    (max_user, max_asst, max_other)
}

/// 展开/收起「全部产出物」用的字段选择器（`toggle_expand` 要 `fn` 指针，闭包推导不过）。
fn arts_more_set(s: &mut crate::msg::ExpandState) -> &mut std::collections::HashSet<String> {
    &mut s.artifacts_more
}

/// 轮末产出物块（方案 E2）：头部摘要 + 文件 chips，默认只列前 `ARTIFACTS_PREVIEW` 个。
///
/// 头部：`本轮产出 N 个文件 · 新增 a · 修改 m · 删除 d`，右侧是**展开/收起入口**
/// （「还有 N 个 · 展开全部」+ ChevronDown / 「收起」+ ChevronUp，图标而非文本符号）。
/// chip：状态色点 + 文件名 + 大小，点击用默认程序打开；右侧文件夹图标在文件管理器中选中它。
/// 文件名恒为单行、超长省略（长名字换行会把整块撑高）；展开状态存
/// `ExpandState::artifacts_more`。
fn render_artifacts_block(
    files: Vec<ArtifactRow>,
    workdir: std::rc::Rc<Option<String>>,
    expand: &crate::msg::ExpandRef,
    app: &crate::msg::AppRef,
    mi: usize,
) -> AnyElement {
    // 排序：新增 → 修改 → 删除；组内保持服务端给的路径序
    let mut ordered: Vec<ArtifactRow> = Vec::with_capacity(files.len());
    for st in ["added", "modified", "removed"] {
        ordered.extend(files.iter().filter(|f| f.status == st).cloned());
    }
    let total = ordered.len();
    let n_added = ordered.iter().filter(|f| f.status == "added").count();
    let n_mod = ordered.iter().filter(|f| f.status == "modified").count();
    let n_del = ordered.iter().filter(|f| f.status == "removed").count();

    let more_key = format!("a:{mi}");
    let all_shown = expand.borrow().artifacts_more.contains(&more_key);
    let shown = if all_shown {
        total
    } else {
        total.min(ARTIFACTS_PREVIEW)
    };
    // 折起来的条数（头部右侧「还有 N 个」用；展开后为 0）
    let hidden = total - shown;

    let mut summary = format!("新增 {n_added} · 修改 {n_mod}");
    if n_del > 0 {
        summary.push_str(&format!(" · 删除 {n_del}"));
    }
    // 头部右侧 = **展开/收起入口**（取代原先的 📋「复制全部路径」图标）。
    //
    // 用户实测两条：① 那个复制图标点下去界面毫无变化，等于死入口（`write_to_clipboard`
    // 本身是生效的，但剪贴板这类操作没有界面反馈，用户就判断不了）；② 展开入口原先
    // 独占一行挂在 chips 下方（左下角），把整块又抬高一行。
    // 同一件事只留一处，且这个位置点下去**立刻改变 chips 数量**，反馈自明。
    let mut head = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            div()
                .text_size(px(11.))
                .text_color(rgb(colors::TEXT_SECONDARY()))
                .child("本轮产出"),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(rgb(colors::TEXT_PRIMARY()))
                .child(format!("{total} 个文件")),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child(format!("· {summary}")),
        )
        .child(div().flex_1());
    if total > ARTIFACTS_PREVIEW {
        // 图标而非「⌃」/「›」文本：与思考块、工具卡、待办条的折叠控件同一套
        // （`IconName::ChevronDown` 收起态 / `ChevronUp` 展开态，11px）。
        let (chevron, label) = if all_shown {
            (IconName::ChevronUp, "收起".to_string())
        } else {
            (
                IconName::ChevronDown,
                format!("还有 {hidden} 个 · 展开全部"),
            )
        };
        let app_toggle = app.clone();
        let key = more_key.clone();
        head = head.child(
            div()
                .id(SharedString::from(format!("arts-more:{mi}")))
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                // 头部一行排满时不许被压扁（`flex_1` 的空档已占满剩余空间）
                .flex_shrink_0()
                .whitespace_nowrap()
                .px_1()
                .rounded_sm()
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(rgb(colors::TEXT_SECONDARY()))
                .child(label)
                .child(
                    svg()
                        .path(chevron.path())
                        .size(px(11.))
                        .text_color(rgb(colors::TEXT_TERTIARY())),
                )
                .on_click(move |_, _, cx| {
                    crate::msg::toggle_expand(&app_toggle, key.clone(), arts_more_set, cx);
                }),
        );
    }

    let mut chips = div().w_full().flex().flex_row().flex_wrap().gap_1();
    for f in ordered.into_iter().take(shown) {
        chips = chips.child(render_artifact_chip(f, workdir.clone()));
    }

    let col = div()
        .w_full()
        // 与消息正文同一左边界（16）：它挂在消息项里，而那一层没有 `px_4`
        // （正文的内边距写在 `render_msg_body` 自己的根节点上），所以这里自己补。
        // 少了这一行，chips 会从列的最左边缘起步，比正文宽 32px —— 用户实测点出来的。
        .px_4()
        .flex()
        .flex_col()
        .gap_2()
        .mt_1()
        .mb_1()
        .child(head)
        .child(chips);

    col.into_any_element()
}

/// 单个文件 chip：状态色点 + 文件名 + （大小）；点击打开文件，右侧文件夹图标
/// 在文件管理器中定位它。
///
/// **状态怎么表达**（2026-11 用户在原型里选定）：只靠颜色 + 删除项的删除线，不写状态字。
/// 色点 9px，且用一组 chip 专用的鲜色（`ART_DOT_*`）—— 主题的 `SUCCESS` / `WARNING` /
/// `ERROR` 是为大面积色块调的，落在 9px 圆点上偏灰、认不出来。
///
/// 三个坑，都是实测撞出来的：
/// 1. **不能拿 `size == 0` 推断「已删除」**。历史轮的产出物走「两棵快照树比较」，树里
///    只存哈希没有大小，`size` 恒为 0（见 `SnapshotManager::diff_trees` 的文档）。按
///    size 判就会出现「头部说修改 1、chip 说已删除」的自相矛盾（用户实测截图）。
/// 2. 文件夹按钮必须 `stop_propagation`：chip 自身的 `on_click` 是「用默认程序打开」，
///    不拦事件，一次点击会同时打开文件夹和文件（用户实测）。
/// 3. 已删除的文件没有可定位的目标，不渲染文件夹按钮。
fn render_artifact_chip(f: ArtifactRow, workdir: std::rc::Rc<Option<String>>) -> AnyElement {
    let name = f.path.rsplit('/').next().unwrap_or(&f.path).to_string();
    let removed = f.status == "removed";
    let dot_color = match f.status.as_str() {
        "added" => ART_DOT_ADDED,
        "removed" => ART_DOT_REMOVED,
        _ => ART_DOT_MODIFIED,
    };
    let text_color = if removed {
        colors::TEXT_TERTIARY()
    } else {
        colors::TEXT_PRIMARY()
    };
    // 大小只在**知道**的时候写。历史轮走两棵树比较，树里没存大小（`size == 0`），
    // 那时什么都不显示，不要编一个数出来，也不要因此判成「已删除」。
    let meta = if !removed && f.size > 0 {
        Some(format_bytes(f.size))
    } else {
        None
    };
    let wd_open = (*workdir).clone();
    let wd_reveal = (*workdir).clone();
    let p_open = f.path.clone();
    let p_reveal = f.path.clone();

    // 文件名：删除项加删除线并淡化。`Styled::line_through()` 是 gpui 自带的
    // （`src/styled.rs`，给 `text_style().strikethrough` 设 1px 厚度），会级联到该元素内的文字。
    let mut name_el = div()
        .max_w(px(220.))
        // 文件名一律单行 + 超长省略：长名字换行会把 chip 撑成两行高，
        // 同一行其余 chip 也跟着变高（用户实测「容器被撑高」）。
        // `text_ellipsis` 只在单行生效，必须配 `whitespace_nowrap`。
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .text_size(px(11.))
        .text_color(rgb(text_color));
    if removed {
        name_el = name_el.line_through();
    }

    let mut chip = div()
        .id(SharedString::from(format!("art:{}", f.path)))
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .px_2()
        .py_1()
        .rounded_full()
        .bg(rgb(colors::BG_SECONDARY()))
        .cursor_pointer()
        // 9px：5px 太小、颜色语义要靠记（用户实测「看不出来哪个是新增哪个是修改」）
        .child(div().w(px(9.)).h(px(9.)).rounded_full().bg(rgb(dot_color)))
        .child(name_el.child(name));
    if let Some(meta) = meta {
        chip = chip.child(
            div()
                .whitespace_nowrap()
                .text_size(px(10.))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child(meta),
        );
    }
    if !removed {
        chip = chip.child(
            div()
                .id(SharedString::from(format!("art-reveal:{}", f.path)))
                .px_1()
                .rounded_sm()
                .cursor_pointer()
                // 用 Lucide 图标而不是 📂：emoji 在不同机器上走各自的彩色字体，
                // 与其它一律单色描边的图标摆在一起风格不搭（用户实测）。
                .child(
                    svg()
                        .path(IconName::FolderOpen.path())
                        .size(px(11.))
                        .text_color(rgb(colors::TEXT_TERTIARY())),
                )
                .on_click(move |_, _, cx: &mut App| {
                    // chip 自身的 `on_click` 是「打开文件」，不拦会一次点击触发两个动作
                    cx.stop_propagation();
                    reveal_in_folder(wd_reveal.as_deref(), &p_reveal);
                }),
        );
    }
    chip.on_click(move |_, _, _| {
        open_with_default(wd_open.as_deref(), &p_open);
    })
    .into_any_element()
}

/// 拼绝对路径。工作目录未知或相对路径含 `..` 时返回 `None`（不做越界访问）。
fn artifact_abs_path(workdir: Option<&str>, rel: &str) -> Option<std::path::PathBuf> {
    let wd = workdir?;
    if wd.trim().is_empty() || rel.contains("..") {
        return None;
    }
    Some(std::path::Path::new(wd).join(rel))
}

/// 给系统命令行的路径字符串（Windows 上统一反斜杠）。
///
/// `rel` 来自快照树（跨平台口径，正斜杠），`Path::join` 不会转换它 →
/// `display()` 给出 `F:\wd/.scratch/x.html` 这种混合形式。**explorer 的 `/select,`
/// 把 `/` 当开关符**：正斜杠路径解析不出路径参数，explorer 静默回落到默认文件夹
/// （实测打开「桌面」，用户报的「点文件夹图标进桌面」；用纯反斜杠路径验证过
/// 同一文件能正常选中）。`cmd /c start` 对混合斜杠同样不保证，两处共用这份归一。
fn native_display(path: &std::path::Path) -> String {
    let s = path.display().to_string();
    if cfg!(target_os = "windows") {
        s.replace('/', "\\")
    } else {
        s
    }
}

/// Windows 上从 GUI 进程 spawn 控制台程序时不要弹黑窗。
///
/// 不加这个标志时，`cmd /c start` 与 `rundll32` 这类控制台宿主会各开一个命令
/// 提示符窗口闪一下（用户实测「点击文件夹图标会先弹个命令行」）。`explorer`
/// 本身是 GUI 程序，同样统一加上，避免依赖对宿主类型的判断。
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 用系统默认程序打开文件。
fn open_with_default(workdir: Option<&str>, rel: &str) {
    let Some(path) = artifact_abs_path(workdir, rel) else {
        return;
    };
    let full = native_display(&path);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .args(["/c", "start", "", &full])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(&full).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&full).spawn();
    }
}

/// 在文件管理器中定位该文件（Windows 选中该文件；其它平台打开所在目录）。
fn reveal_in_folder(workdir: Option<&str>, rel: &str) {
    let Some(path) = artifact_abs_path(workdir, rel) else {
        return;
    };
    let full = native_display(&path);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // 引号只围路径（`/select,"C:\a b\x.html"`）：Rust 的 `.arg()` 对含空格的
        // 参数会把**整个参数**包成 `"/select,C:\a b\x.html"`，explorer 不认；
        // `raw_arg` 保留我们拼的命令行片段。
        let _ = std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{full}\""))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .args(["-R", &full])
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(dir) = path.parent() {
            let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{artifact_abs_path, native_display};

    /// 判别：快照树的相对路径是正斜杠，`join` 后得到混合形式；`explorer /select`
    /// 把 `/` 当开关符 → 正斜杠路径会让 explorer 回落到默认文件夹（实测「桌面」）。
    /// 归一后传给 explorer 的路径不得含正斜杠。
    #[test]
    fn artifact_reveal_path_has_no_forward_slashes_on_windows() {
        let p = artifact_abs_path(
            Some("F:\\work\\git\\wanxiang"),
            ".scratch/world-model/index.html",
        )
        .expect("合法路径");
        let s = native_display(&p);
        if cfg!(target_os = "windows") {
            assert!(!s.contains('/'), "传给 explorer 的路径不得含 `/`：{s}");
            assert!(
                s.ends_with("\\.scratch\\world-model\\index.html"),
                "归一后应仍指向同一文件：{s}"
            );
        } else {
            assert!(s.ends_with("/.scratch/world-model/index.html"), "{s}");
        }
    }

    #[test]
    fn artifact_abs_path_rejects_empty_workdir_and_traversal() {
        assert!(artifact_abs_path(None, "a.txt").is_none());
        assert!(artifact_abs_path(Some("   "), "a.txt").is_none());
        assert!(artifact_abs_path(Some("F:\\w"), "../secret.txt").is_none());
    }
}
