//! 默认模型工具条：按能力各选一个默认模型（对话 / 视觉 / 嵌入）。
//!
//! ## 为什么单独一块，而不是在模型行上「设为默认」
//!
//! 行上「设为默认」有两个问题：① 每行都摆一个按钮，行本身的信息被挤扁（右侧按钮
//! 一多，中间留一大片空白）；② 用户看不出「当前默认到底是谁」—— 得逐行找哪个有
//! 「当前对话」小字。默认是**全局设置**，放在顶部一行看全：三个能力各一个下拉。
//!
//! 视觉（`preferences.vision`）此前被当作「第三个默认」容易误解。它其实只有一个
//! 用途：**知识库导入图片时生成描述**（`KnowledgeIngestor → ImageAnalyzer → VlmService`）。
//! 所以它的默认项是「跟随默认对话模型」——会话里贴图本来就用会话自己的模型，
//! 这里只是让导入路径保持一致；需要单独指定时再选具体模型。
//!
//! ## 为什么候选是**浮层下拉**，不是按钮下方摊开的 chips
//!
//! 第一版把候选 chips 直接铺在工具条下面（`flex_wrap` 一行）：卡片高度随候选数抖动，
//! 宽度撑满整行后右边还剩一大片空白，而且「点开」和「当前值」在视觉上不构成一个
//! 控件——用户看到的是「一排按钮 + 一排标签」，读不出「这是个下拉框」（2026-12-03
//! 用户原话：「这里我要下拉框，而不是这种摊开的选项」）。
//!
//! 现在与输入卡片里的模型 / 思考选择器同一种形态（见 `chat.rs::render_thinking_select`）：
//! 触发按钮 + `deferred` 浮层（贴按钮下方左对齐、与按钮同宽），每行
//! 「勾选标记 + 模型名 … 供应商」。供应商必须在行内：现网就有跨供应商的同名模型
//! （`opencode/glm-5.3-flash` 与 `ollama/glm-5.3-flash`），只显示模型名分不出是谁。
//!
//! 关闭路径与输入卡片那三个浮层同源：`.on_mouse_down_out()`（点别处即收，不用再点
//! 一次按钮）+ 触发按钮上的 `capture_any_mouse_down` 标记（否则「按下被浮层判成点外面
//! 关掉、抬起又被按钮 toggle 打开」——用户看到的是点按钮关不掉，chat.rs 里踩过）。

use crate::theme::colors;
use crate::types::*;
use crate::*;
use gpui_kit::assets::IconName;
use gpui_kit::deferred;

/// 默认模型的三种能力（`kind` 就是写进 `models.preferences` 的键）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrefKind {
    /// 默认对话模型（`preferences.chat`）
    Chat,
    /// 默认视觉模型（`preferences.vision`；知识库导入图片时用）
    Vision,
    /// 默认嵌入模型（`preferences.embedding`）
    Embedding,
}

impl PrefKind {
    /// 写进配置 `models.preferences` 的键名（与后端 serde 口径一致）。
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Vision => "vision",
            Self::Embedding => "embedding",
        }
    }

    /// 工具条上的标签。
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Chat => "默认对话",
            Self::Vision => "默认视觉",
            Self::Embedding => "默认嵌入",
        }
    }

    /// 该模型是否具备这个能力（决定它出现在哪个下拉里）。
    pub(crate) fn matches(self, m: &ModelRow) -> bool {
        match self {
            // 视觉模型同时也是对话模型（`chat`）——这里只按 `vision` 能力筛，
            // 因为「能用图片」才是这条偏好的判据
            Self::Chat => m.caps.iter().any(|c| c == "chat"),
            Self::Vision => m.caps.iter().any(|c| c == "vision"),
            Self::Embedding => m
                .caps
                .iter()
                .any(|c| c == "text-embedding" || c == "multimodal-embedding"),
        }
    }
}

/// 下拉里的一项：`(provider, model)`。
pub(crate) type PrefChoice = (String, String);

/// 某个能力的候选模型（按 `provider/model` 排序，保证选项顺序稳定）。
pub(crate) fn pref_choices(models: &[ModelRow], kind: PrefKind) -> Vec<PrefChoice> {
    let mut out: Vec<PrefChoice> = models
        .iter()
        .filter(|m| kind.matches(m))
        .map(|m| (m.provider.clone(), m.name.clone()))
        .collect();
    out.sort();
    out
}

/// 当前生效的默认模型（由 `/config/models` 的 `is_*` 标记反查）。
///
/// 返回 `None` 有两种含义：**视觉**下 = 「跟随默认对话」（未显式指定）；
/// 其余能力下 = 配置里还没有偏好（后端会自动匹配第一个可用模型）。
pub(crate) fn current_pref(models: &[ModelRow], kind: PrefKind) -> Option<PrefChoice> {
    models
        .iter()
        .find(|m| match kind {
            PrefKind::Chat => m.is_chat,
            PrefKind::Vision => m.is_vision,
            PrefKind::Embedding => m.is_embedding,
        })
        .map(|m| (m.provider.clone(), m.name.clone()))
}

/// 工具条上一个下拉的显示文案。
pub(crate) fn pref_display(models: &[ModelRow], kind: PrefKind) -> String {
    match current_pref(models, kind) {
        Some((provider, name)) => format!("{provider}/{name}"),
        None if kind == PrefKind::Vision => "未设置（跟随默认对话）".to_string(),
        None => "（未设置）".to_string(),
    }
}

/// 触发按钮的最小宽度。
///
/// 三个下拉排一行、每个都要装下 `provider/model`（最长的是 `ollama/deepseek-v4.1-flash:1017`），
/// 240 是实测能装下的下限；超过就由内容自己撑宽（浮层跟着按钮宽走）。
pub(crate) const PREF_DROPDOWN_MIN_W: f32 = 240.;

/// 浮层最小宽度。
///
/// 浮层挂在按钮的**内容框**里（按钮有 `px_2` = 8px 内边距），`w_full` 取不到外框宽；
/// 用「按钮最小宽 - 内边距」兜底，短值时浮层才不至于比按钮窄一圈。
const PREF_MENU_MIN_W: f32 = PREF_DROPDOWN_MIN_W - 16.;

impl ClientApp {
    /// 展开/收起某个下拉的候选列表（再点同一个即收起；开一个自动收另外两个）。
    pub(crate) fn toggle_prefs_menu(&mut self, kind: PrefKind, cx: &mut Context<Self>) {
        self.prefs_open = if self.prefs_open == Some(kind) {
            None
        } else {
            Some(kind)
        };
        cx.notify();
    }

    /// 收掉默认模型下拉（返回是否真的收了）。
    ///
    /// 与 `chat.rs::close_composer_popovers` 同一个关闭语义：点浮层外面即收，
    /// 调用方负责 `cx.notify()`。
    pub(crate) fn close_prefs_menu(&mut self) -> bool {
        if self.prefs_open.is_none() {
            return false;
        }
        self.prefs_open = None;
        true
    }

    /// 选中某个默认模型（写入 `models.preferences.<kind>`）。
    pub(crate) fn choose_pref(
        &mut self,
        provider: String,
        model: String,
        kind: PrefKind,
        cx: &mut Context<Self>,
    ) {
        self.prefs_open = None;
        self.set_model_preference(provider, model, kind.key(), cx);
    }

    /// 一个默认模型下拉：触发按钮 +（展开时）贴按钮下方的候选浮层。
    fn render_pref_dropdown(&self, kind: PrefKind, cx: &mut Context<Self>) -> AnyElement {
        let open = self.prefs_open == Some(kind);
        let display = pref_display(&self.models, kind);
        let mut dd = div()
            .id(format!("pref-dd-{}", kind.key()))
            // 浮层的定位基准（浮层贴按钮下方）
            .relative()
            // 「这一下按在触发按钮上」标记：浮层的 `on_mouse_down_out` 会先于按钮的
            // `on_click` 收到这次按下，不标记就会「按下收起、抬起又打开」（见模块文档）
            .capture_any_mouse_down(cx.listener(|this, _, _, _cx| {
                this.popover_trigger_pressed = true;
            }))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .min_w(px(PREF_DROPDOWN_MIN_W))
            .rounded_md()
            .border_1()
            .border_color(rgb(if open {
                colors::ACCENT()
            } else {
                colors::BORDER()
            }))
            .bg(rgb(colors::BG_PRIMARY()))
            .cursor_pointer()
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(kind.label()),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(colors::TEXT_PRIMARY()))
                    .child(display),
            )
            .child(div().flex_1())
            .child(
                svg()
                    .path(IconName::ChevronDown.path())
                    .size(px(11.))
                    .text_color(rgb(colors::TEXT_TERTIARY())),
            )
            .on_click(cx.listener(move |this, _, _w, cx| {
                this.toggle_prefs_menu(kind, cx);
            }));
        if open {
            dd = dd.child(deferred(self.render_pref_menu(kind, cx)));
        }
        dd.into_any_element()
    }

    /// 下拉里的候选浮层（贴触发按钮正下方、与按钮同宽）。
    fn render_pref_menu(&self, kind: PrefKind, cx: &mut Context<Self>) -> AnyElement {
        let mut menu = div()
            .absolute()
            .top(px(30.))
            .left(px(0.))
            // 与触发按钮同宽（按钮宽 = 内容宽，浮层取不到外框，用 min_w 兜底）
            .w_full()
            .min_w(px(PREF_MENU_MIN_W))
            // ⚠️ 不要在这里加 `.overflow_y_scrollbar()`：它把元素包成 `Scrollable`，
            // 在 absolute 浮层里拿不到确定高度 → 整块塌陷成 0 高，浮层**完全不显示**
            // （2026-12-03 实测：状态里 `open = chat`、按钮边框也高亮了，画面上就是没有）。
            // 候选目前 9 条（≈230px）放得下；真要限高，用 `.max_h()` + 固定宽度，
            // 不要用滚动包装。
            .rounded_lg()
            .border_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_PRIMARY()))
            .py_1()
            .flex()
            .flex_col()
            // 点别处（输入框 / 别的下拉 / 模型行 / 侧栏）就收起
            .on_mouse_down_out(cx.listener(|this, _, _window, cx| {
                // 按下点在触发按钮上 = 用户想用按钮关：让给按钮的 on_click
                if this.popover_trigger_pressed {
                    return;
                }
                if this.close_prefs_menu() {
                    cx.notify();
                }
            }))
            // 挡住的地方不该再让下层响应（gpui 的鼠标/滚轮是「命中链全员响应」）
            .occlude();

        let choices = pref_choices(&self.models, kind);
        if choices.is_empty() {
            return menu
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(10.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child(format!("还没有可用的{}模型", kind.label())),
                )
                .into_any_element();
        }

        let current = current_pref(&self.models, kind);
        for (provider, name) in choices {
            let selected = current.as_ref() == Some(&(provider.clone(), name.clone()));
            let p2 = provider.clone();
            let n2 = name.clone();
            let mut pick = div()
                .id(format!("pref-opt-{}-{provider}-{name}", kind.key()))
                .px_2()
                .py(px(4.))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .child(
                    // 勾选位固定宽度：没有勾的行也要对齐模型名
                    div()
                        .w(px(12.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .children(if selected {
                            Some(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(11.))
                                    .text_color(rgb(colors::ACCENT())),
                            )
                        } else {
                            None
                        }),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(rgb(if selected {
                            colors::ACCENT()
                        } else {
                            colors::TEXT_PRIMARY()
                        }))
                        .child(name),
                )
                .child(div().flex_1())
                // 供应商：同名模型跨供应商时唯一的分辨依据
                .child(
                    div()
                        .text_size(px(9.5))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child(provider),
                )
                .on_click(cx.listener(move |this, _, _w, cx| {
                    this.choose_pref(p2.clone(), n2.clone(), kind, cx);
                }));
            pick = pick.hover(|s| s.bg(rgb(colors::BG_HOVER())));
            menu = menu.child(pick);
        }
        menu.into_any_element()
    }

    /// 渲染「默认模型」工具条：一行三个下拉（候选在浮层里，不再摊开）。
    pub(crate) fn render_defaults_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .flex_wrap()
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_PRIMARY()))
                    .child("默认模型"),
            );
        for kind in [PrefKind::Chat, PrefKind::Vision, PrefKind::Embedding] {
            row = row.child(self.render_pref_dropdown(kind, cx));
        }
        div()
            .rounded_lg()
            .border_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_SECONDARY()))
            .p_3()
            .mb_3()
            .flex()
            .flex_col()
            .gap_2()
            .child(row)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    //! 默认模型工具条的纯逻辑：候选筛选 / 当前值反查 / 显示文案。
    //!
    //! 不用 `use super::*`：bin crate 里它会把模块树与巨大泛型拉进 `#[test]`
    //! 宏展开（实测 STATUS_STACK_OVERFLOW，见 gui-native/README.md 陷阱 22）。
    use crate::pages::settings::model_defaults::{
        current_pref, pref_choices, pref_display, PrefKind,
    };
    use crate::types::ModelRow;

    fn row(
        provider: &str,
        name: &str,
        caps: &[&str],
        is_chat: bool,
        is_vision: bool,
        is_emb: bool,
    ) -> ModelRow {
        ModelRow {
            provider: provider.to_string(),
            name: name.to_string(),
            capabilities: caps.join("/"),
            caps: caps.iter().map(|c| c.to_string()).collect(),
            context: None,
            spec: None,
            reasoning_efforts: Vec::new(),
            thinking_param: None,
            catalog_efforts: Vec::new(),
            is_chat,
            is_vision,
            is_embedding: is_emb,
        }
    }

    fn models() -> Vec<ModelRow> {
        vec![
            row(
                "opencode",
                "glm-5.3-flash",
                &["chat", "vision"],
                true,
                false,
                false,
            ),
            row("ollama", "glm-5.4", &["chat", "vision"], false, true, false),
            row(
                "bailian",
                "text-embedding-v4",
                &["text-embedding"],
                false,
                false,
                true,
            ),
        ]
    }

    #[test]
    fn choices_filter_by_capability_and_sort() {
        let ms = models();
        assert_eq!(
            pref_choices(&ms, PrefKind::Chat),
            vec![
                ("ollama".to_string(), "glm-5.4".to_string()),
                ("opencode".to_string(), "glm-5.3-flash".to_string()),
            ]
        );
        assert_eq!(
            pref_choices(&ms, PrefKind::Vision),
            vec![
                ("ollama".to_string(), "glm-5.4".to_string()),
                ("opencode".to_string(), "glm-5.3-flash".to_string()),
            ],
            "视觉候选 = 带 vision 能力的模型（会话/导入都用得上）"
        );
        assert_eq!(
            pref_choices(&ms, PrefKind::Embedding),
            vec![("bailian".to_string(), "text-embedding-v4".to_string())]
        );
    }

    #[test]
    fn current_pref_uses_backend_flags() {
        let ms = models();
        assert_eq!(
            current_pref(&ms, PrefKind::Chat),
            Some(("opencode".to_string(), "glm-5.3-flash".to_string()))
        );
        // ollama/glm-5.4 被标成默认视觉
        assert_eq!(
            current_pref(&ms, PrefKind::Vision),
            Some(("ollama".to_string(), "glm-5.4".to_string()))
        );
        assert_eq!(
            current_pref(&ms, PrefKind::Embedding),
            Some(("bailian".to_string(), "text-embedding-v4".to_string()))
        );
    }

    #[test]
    fn display_follows_chat_when_vision_unset() {
        let mut ms = models();
        for m in ms.iter_mut() {
            m.is_vision = false;
        }
        assert_eq!(
            pref_display(&ms, PrefKind::Vision),
            "未设置（跟随默认对话）",
            "未显式指定视觉偏好时如实显示未设置并提示跟随对话"
        );
        // 对话没设置时如实显示未设置（后端会自动匹配，但 UI 不猜）
        for m in ms.iter_mut() {
            m.is_chat = false;
        }
        assert_eq!(pref_display(&ms, PrefKind::Chat), "（未设置）");
    }

    #[test]
    fn every_choice_carries_provider() {
        // 浮层每行都显示 provider：跨供应商的同名模型（现网真实存在）只能靠它区分
        for kind in [PrefKind::Chat, PrefKind::Vision, PrefKind::Embedding] {
            for (provider, name) in pref_choices(&models(), kind) {
                assert!(!provider.is_empty(), "{kind:?} 候选缺供应商：{name}");
                assert!(!name.is_empty(), "{kind:?} 候选缺模型名");
            }
        }
    }

    #[test]
    fn only_one_choice_is_marked_current() {
        // 浮层里同一时刻只能有一个勾：勾的判据是「与 preferences 反查值相等」
        let ms = models();
        let current = current_pref(&ms, PrefKind::Chat);
        let marked = pref_choices(&ms, PrefKind::Chat)
            .iter()
            .filter(|c| current.as_ref() == Some(*c))
            .count();
        assert_eq!(marked, 1, "应恰好有一个候选被标为当前默认");
    }
}
