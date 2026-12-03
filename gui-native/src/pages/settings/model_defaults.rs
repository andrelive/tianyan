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

use crate::theme::colors;
use crate::types::*;
use crate::*;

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

impl ClientApp {
    /// 展开/收起某个下拉的候选列表（再点同一个即收起）。
    pub(crate) fn toggle_prefs_menu(&mut self, kind: PrefKind, cx: &mut Context<Self>) {
        self.prefs_open = if self.prefs_open == Some(kind) {
            None
        } else {
            Some(kind)
        };
        cx.notify();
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

    /// 渲染「默认模型」工具条：一行三个下拉 +（展开时）候选 chips。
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
            let open = self.prefs_open == Some(kind);
            row = row.child(
                div()
                    .id(format!("pref-btn-{}", kind.key()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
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
                            .child(pref_display(&self.models, kind)),
                    )
                    .child(
                        div()
                            .text_size(px(9.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child("▾"),
                    )
                    .on_click(cx.listener(move |this, _, _w, cx| {
                        this.toggle_prefs_menu(kind, cx);
                    })),
            );
        }

        let mut card = div()
            .rounded_lg()
            .border_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_SECONDARY()))
            .p_3()
            .mb_3()
            .flex()
            .flex_col()
            .gap_2()
            .child(row);
        if let Some(kind) = self.prefs_open {
            let mut chips = div().flex().flex_row().items_center().gap_1().flex_wrap();
            // 视觉多一个「跟随默认对话」项（= 删掉 preferences.vision）
            for (provider, name) in pref_choices(&self.models, kind) {
                let selected = current_pref(&self.models, kind)
                    .map(|(p, n)| p == provider && n == name)
                    .unwrap_or(false);
                let p2 = provider.clone();
                let n2 = name.clone();
                chips = chips.child(
                    div()
                        .id(format!("pref-choice-{provider}-{name}"))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(if selected {
                            colors::ACCENT()
                        } else {
                            colors::BORDER()
                        }))
                        .bg(rgb(colors::BG_PRIMARY()))
                        .cursor_pointer()
                        .text_size(px(10.))
                        .text_color(rgb(if selected {
                            colors::ACCENT()
                        } else {
                            colors::TEXT_SECONDARY()
                        }))
                        .child(format!("{provider}/{name}"))
                        .on_click(cx.listener(move |this, _, _w, cx| {
                            this.choose_pref(p2.clone(), n2.clone(), kind, cx);
                        })),
                );
            }
            card = card.child(chips);
        }
        card.into_any_element()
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
}
