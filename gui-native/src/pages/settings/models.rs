//! 设置页「模型服务」栏目：提供商（端点/密钥/增删）+ 模型（偏好切换/增删）。
//!
//! 比 Web 版强在哪（都是它「不大好使」的地方）：
//! - **偏好切换即时生效**：vite 要改三个 select 再滚到底点「保存设置」（整份提交）；
//!   这里每个模型直接给「设为对话 / 设为嵌入 / 设为视觉」按钮，点击即时落库
//!   （同一套「读完整配置 → 只改这个字段 → 整份 PUT」，窗口一次往返）。
//! - **偏好可见**：行内直接标「当前对话 / 当前嵌入 / 当前视觉」，不用回头对三个下拉。
//! - **能增删**：提供商与模型都能加、能删（行内二次确认），vite 只有加模型。
//! - **规格可改**：每个模型都能改上下文窗口 / 单次输出上限 / 嵌入输入上限
//!   （vite 的三个输入框随 Web 端退役而消失，native 重写时漏掉，1.3.1 补回）。
//!   行内显示的是**生效值**（`GET /config` 的 `model_specs`），编辑器按生效值预填，
//!   清空某一项 = 不覆盖该字段（回落到内置规格表 / 默认值）。
//!
//! ⚠️ `/config/models/switch` 只覆盖 `preferences.chat`（服务端实现里 capability
//! 参数不参与写入），所以嵌入/视觉偏好统一走 `/config` 的整份 PUT，不新增接口。

use crate::theme::colors;
use crate::types::*;
use crate::widgets::field_wrap;
use crate::*;
use gpui_kit::component::input::Textarea;
// 滚动扩展方法（.overflow_y_scrollbar()）
use gpui_kit::component::scroll::ScrollableElement as _;

/// 模型能力标签（kebab-case，与 `core::config::ModelCapability` 的序列化口径一致）。
pub(crate) const CAPS: [(&str, &str); 4] = [
    ("chat", "对话"),
    ("vision", "视觉"),
    ("text-embedding", "文本嵌入"),
    ("multimodal-embedding", "多模态嵌入"),
];
/// 规格三项在配置文件里的字段名（与 `core::config::ModelEntry` 的 serde 口径一致）。
///
/// 写回与解析共用这一份常量：字段名散落成字符串字面量时，改名只会在某一处漏掉。
pub(crate) const SPEC_FIELDS: [(&str, &str); 3] = [
    ("context_length", "上下文窗口"),
    ("max_output_tokens", "单次输出上限"),
    ("max_input_tokens", "嵌入输入上限"),
];

/// 三项规格的可选值：`(上下文窗口, 单次输出上限, 嵌入输入上限)`，`None` = 不覆盖。
///
/// 具名类型而不是裸三元组：三处签名各写一遍容易把顺序抄错，`Result<(Option<u64>,
/// Option<u64>, Option<u64>), String>` 也会被 clippy 判为类型过于复杂。
pub(crate) type SpecFields = (Option<u64>, Option<u64>, Option<u64>);

/// 「思考」按钮的文案：把已配置档位压成一行摘要（`思考 low·high` / `思考 关`）。
///
/// 为什么空档位要显示「思考 关」而不是不显示按钮：档位是**显式配置**才生效的
/// （会话右侧选择器按 `reasoning_efforts` 渲染，内置目录只是建议），所以「这个
/// 模型没有档位」就是一条要让人看见的事实 —— 藏起来的结果是用户以为「天演没有
/// 思考强度这个设置」。
pub(crate) fn thinking_button_label(efforts: &[String]) -> String {
    if efforts.is_empty() {
        return "思考 关".to_string();
    }
    const MAX_SHOWN: usize = 4;
    let shown: Vec<&str> = efforts.iter().take(MAX_SHOWN).map(|s| s.as_str()).collect();
    let mut label = format!("思考 {}", shown.join("·"));
    if efforts.len() > MAX_SHOWN {
        label.push('…');
    }
    label
}

/// 把档位输入框的文本解析成档位列表。
///
/// 分隔符接受逗号（半角 / 全角）、顿号与空白（用户抄厂商文档时形态各异）；
/// 空项与 `off` 被剔除 —— `off`（会话里显示 default）是**恒可用**的，不该靠配置
/// 提供，写进去也会被会话选择器过滤掉。
///
/// 非法值直接报错：档位会原样进请求（`reasoning_effort: <值>`）或映射预算
/// （`thinking_budget`），写错是**静默失效**（上游忽略未知值、请求照常成功）。
pub(crate) fn parse_efforts_input(text: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.split(|c: char| c == ',' || c == '，' || c == '、' || c.is_whitespace()) {
        let value = raw.trim();
        if value.is_empty() || value.eq_ignore_ascii_case("off") {
            continue;
        }
        if value.chars().count() > 32 {
            return Err(format!("档位值过长（≤32 字符）：{value}"));
        }
        if !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!("档位值只能含字母 / 数字 / _ / -：{value}"));
        }
        if !out.iter().any(|x| x.eq_ignore_ascii_case(value)) {
            out.push(value.to_string());
        }
    }
    Ok(out)
}

/// 会话里的「思考」选择器会长什么样（面板底部的效果预览）。
///
/// `off` 固定在最前并显示成 `default`，与 [`ClientApp::thinking_options`] /
/// [`ClientApp::thinking_label`] 同一口径 —— 面板上看到的就是会话里会出现的。
pub(crate) fn efforts_preview_text(efforts: &[String]) -> String {
    if efforts.is_empty() {
        return "档位为空 → 会话里不显示思考选择器".to_string();
    }
    let mut parts = vec!["default".to_string()];
    parts.extend(efforts.iter().cloned());
    format!("会话里将显示：{}", parts.join(" · "))
}

impl ClientApp {
    /// 渲染「模型服务」栏目。
    pub(crate) fn render_settings_models(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_4()
            .p_4()
            .overflow_y_scrollbar();

        // 状态行（本栏目最近一次动作的结果）
        if !self.models_msg.is_empty() {
            col = col.child(
                div()
                    .text_size(px(10.))
                    .text_color(rgb(if self.models_msg_err {
                        colors::ERROR()
                    } else {
                        colors::TEXT_SECONDARY()
                    }))
                    .child(self.models_msg.clone()),
            );
        }

        // ── 提供商 ──
        let mut prov_card = div()
            .rounded_lg()
            .border_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_SECONDARY()))
            .p_3()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .pb_1()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(colors::TEXT_PRIMARY()))
                            .child(format!("提供商（{}）", self.providers.len())),
                    )
                    .child(div().flex_1())
                    .child(button(
                        "prov-add-toggle",
                        if self.prov_form_open {
                            "收起新增"
                        } else {
                            "新增提供商"
                        },
                        cx.listener(|this, _, _w, cx| {
                            this.prov_form_open = !this.prov_form_open;
                            cx.notify();
                        }),
                    )),
            );
        for (ix, p) in self.providers.iter().enumerate() {
            let name = p.name.clone();
            let name_edit = name.clone();
            let name_del = name.clone();
            let confirming = self
                .delete_confirm
                .as_ref()
                .map(|(kind, n, _m)| kind == "provider" && *n == name)
                .unwrap_or(false);
            let mut actions = div().flex().flex_row().items_center().gap_1();
            if confirming {
                actions = actions
                    .child(button_danger(
                        ("prov-del-ok", ix),
                        "确认删除",
                        cx.listener(move |this, _, _w, cx| {
                            this.remove_provider(name_del.clone(), cx);
                        }),
                    ))
                    .child(button(
                        ("prov-del-no", ix),
                        "取消",
                        cx.listener(|this, _, _w, cx| {
                            this.delete_confirm = None;
                            cx.notify();
                        }),
                    ));
            } else {
                actions = actions
                    .child(button(
                        ("prov-edit", ix),
                        "编辑",
                        cx.listener(move |this, _, window, cx| {
                            this.open_provider_editor(name_edit.clone(), window, cx);
                        }),
                    ))
                    .child(button(
                        ("prov-del", ix),
                        "删除",
                        cx.listener(move |this, _, _w, cx| {
                            this.delete_confirm =
                                Some(("provider".to_string(), name.clone(), String::new()));
                            cx.notify();
                        }),
                    ));
            }
            prov_card = prov_card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .border_t_1()
                    .border_color(rgb(colors::BORDER()))
                    .child(
                        div()
                            .w(px(120.))
                            .min_w_0()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .overflow_hidden()
                            .text_size(px(11.))
                            .text_color(rgb(colors::TEXT_PRIMARY()))
                            .child(p.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .overflow_hidden()
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(if p.endpoint.is_empty() {
                                "（端点留空：按预置解析）".to_string()
                            } else {
                                p.endpoint.clone()
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(format!("{} 模型", p.model_count)),
                    )
                    .child(actions),
            );
        }
        if self.providers.is_empty() {
            prov_card = prov_card.child(
                div()
                    .py_2()
                    .text_size(px(11.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child("还没有配置提供商。"),
            );
        }
        if let Some(name) = self.editing_provider.clone() {
            prov_card = prov_card.child(
                div()
                    .mt_2()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(colors::BORDER()))
                    .bg(rgb(colors::BG_PRIMARY()))
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(colors::TEXT_SECONDARY()))
                            .child(format!("编辑 {name} · 端点与密钥")),
                    )
                    .child(Textarea::new(&self.edit_endpoint).h(px(36.)))
                    .child(Textarea::new(&self.edit_api_key).h(px(36.)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(button(
                                "prov-test",
                                "测试连接",
                                cx.listener(|this, _, _w, cx| {
                                    this.test_provider_connection(cx);
                                }),
                            ))
                            .child(button_accent(
                                "prov-save",
                                "保存",
                                cx.listener(|this, _, _w, cx| {
                                    this.save_provider(cx);
                                }),
                            ))
                            .child(button(
                                "prov-cancel",
                                "取消",
                                cx.listener(|this, _, _w, cx| {
                                    this.editing_provider = None;
                                    cx.notify();
                                }),
                            )),
                    ),
            );
        }
        if self.prov_form_open {
            let form = div()
                .mt_2()
                .rounded_md()
                .border_1()
                .border_color(rgb(colors::BORDER()))
                .bg(rgb(colors::BG_PRIMARY()))
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child(
                            "名称 · 端点（可留空按预置解析）· 密钥（可选）· 首个模型（必填，\
                             后端要求提供商至少有一个模型）",
                        ),
                )
                .child(field_wrap(&self.prov_form_name))
                .child(field_wrap(&self.prov_form_endpoint))
                .child(field_wrap(&self.prov_form_key))
                .child(field_wrap(&self.prov_form_model))
                .child({
                    let mut caps_row = div().flex().flex_row().gap_1().flex_wrap();
                    for (key, label) in CAPS {
                        let on = self.prov_form_caps.contains(&key);
                        caps_row = caps_row.child(
                            div()
                                .id(("prov-form-cap", key.len()))
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .border_1()
                                .border_color(rgb(if on {
                                    colors::ACCENT()
                                } else {
                                    colors::BORDER()
                                }))
                                .bg(rgb(if on {
                                    colors::BG_TERTIARY()
                                } else {
                                    colors::BG_PRIMARY()
                                }))
                                .text_size(px(10.))
                                .text_color(rgb(if on {
                                    colors::TEXT_PRIMARY()
                                } else {
                                    colors::TEXT_SECONDARY()
                                }))
                                .child(label)
                                .on_click(cx.listener(move |this, _, _w, cx| {
                                    if let Some(pos) =
                                        this.prov_form_caps.iter().position(|c| *c == key)
                                    {
                                        this.prov_form_caps.remove(pos);
                                    } else {
                                        this.prov_form_caps.push(key);
                                    }
                                    cx.notify();
                                })),
                        );
                    }
                    caps_row
                })
                .child(button_accent(
                    "prov-create",
                    "添加提供商",
                    cx.listener(|this, _, _w, cx| {
                        this.add_provider(cx);
                    }),
                ));
            prov_card = prov_card.child(form);
        }
        col = col.child(prov_card);

        // ── 模型 ──
        let mut model_card = div()
            .rounded_lg()
            .border_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_SECONDARY()))
            .p_3()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .pb_1()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(colors::TEXT_PRIMARY()))
                            .child(format!("模型（{}）", self.models.len())),
                    )
                    .child(div().flex_1())
                    .child(button(
                        "model-add-toggle",
                        if self.model_form_open {
                            "收起新增"
                        } else {
                            "新增模型"
                        },
                        cx.listener(|this, _, _w, cx| {
                            this.model_form_open = !this.model_form_open;
                            if this.model_form_provider.is_none() {
                                this.model_form_provider =
                                    this.providers.first().map(|p| p.name.clone());
                            }
                            cx.notify();
                        }),
                    )),
            );
        if self.models.is_empty() {
            model_card = model_card.child(
                div()
                    .py_2()
                    .text_size(px(11.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child("暂无模型：先在下方「新增模型」里添加。"),
            );
        }
        for (ix, m) in self.models.iter().enumerate() {
            let provider = m.provider.clone();
            let name = m.name.clone();
            let meta = {
                let mut parts: Vec<String> = Vec::new();
                if !m.capabilities.is_empty() {
                    parts.push(m.capabilities.clone());
                }
                // 展示**生效值**（后端解析后的最终预算），不是原始配置值：
                // 用户关心的是「实际会用多少」，而显式配置与内置表命中的区别
                // 在编辑器里看清空与否就够。无 spec（拉取失败）才退回显式值。
                match m.spec {
                    Some(s) => parts.push(format!(
                        "ctx {} · out {}",
                        compact_tokens(s.context),
                        compact_tokens(s.output)
                    )),
                    None => {
                        if let Some(ctx_len) = m.context {
                            parts.push(format!("ctx {ctx_len}"));
                        }
                    }
                }
                parts.join(" · ")
            };
            let has_chat = m.caps.iter().any(|c| c == "chat");
            let has_vision = m.caps.iter().any(|c| c == "vision");
            let has_embed = m
                .caps
                .iter()
                .any(|c| c == "text-embedding" || c == "multimodal-embedding");
            let mut badges = div().flex().flex_row().items_center().gap_1();
            for (flag, label) in [
                (m.is_chat, "对话"),
                (m.is_embedding, "嵌入"),
                (m.is_vision, "视觉"),
            ] {
                if flag {
                    badges = badges.child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(rgba(0xffffff14))
                            .text_size(px(9.))
                            .text_color(rgb(colors::SUCCESS()))
                            .child(format!("当前{label}")),
                    );
                }
            }
            // 偏好按钮：只在模型确实具备该能力时出现（避免「设为嵌入」把对话模型
            // 写成嵌入首选——那会让嵌入服务直接报错）
            let mut pref_actions = div().flex().flex_row().items_center().gap_1();
            if has_chat && !m.is_chat {
                pref_actions = pref_actions.child(button_small(
                    ("pref-chat", ix),
                    "设为对话",
                    cx.listener({
                        let p = provider.clone();
                        let n = name.clone();
                        move |this, _, _w, cx| {
                            this.set_model_preference(p.clone(), n.clone(), "chat", cx);
                        }
                    }),
                ));
            }
            if has_embed && !m.is_embedding {
                pref_actions = pref_actions.child(button_small(
                    ("pref-emb", ix),
                    "设为嵌入",
                    cx.listener({
                        let p = provider.clone();
                        let n = name.clone();
                        move |this, _, _w, cx| {
                            this.set_model_preference(p.clone(), n.clone(), "embedding", cx);
                        }
                    }),
                ));
            }
            if has_vision && !m.is_vision {
                pref_actions = pref_actions.child(button_small(
                    ("pref-vis", ix),
                    "设为视觉",
                    cx.listener({
                        let p = provider.clone();
                        let n = name.clone();
                        move |this, _, _w, cx| {
                            this.set_model_preference(p.clone(), n.clone(), "vision", cx);
                        }
                    }),
                ));
            }
            let confirming = self
                .delete_confirm
                .as_ref()
                .map(|(kind, p, mm)| kind == "model" && *p == provider && *mm == name)
                .unwrap_or(false);
            // 「规格」入口：与「编辑提供商」同款——开一个单实例编辑器，按生效值预填
            pref_actions = pref_actions.child(button_small(
                ("model-spec", ix),
                "规格",
                cx.listener({
                    let p = provider.clone();
                    let n = name.clone();
                    move |this, _, w, cx| {
                        this.open_model_spec_editor(p.clone(), n.clone(), Some(w), cx);
                    }
                }),
            ));
            // 「思考」入口：摘要直接写在按钮上（空 = `思考 关`），点了开独立面板。
            // 与「规格」并列而不是并进去：数字预算与枚举档位是两种语义，且档位
            // 要能一眼看到「这个模型到底配没配」。
            pref_actions = pref_actions.child(button_small_text(
                ("model-think", ix),
                thinking_button_label(&m.reasoning_efforts),
                !m.reasoning_efforts.is_empty(),
                cx.listener({
                    let p = provider.clone();
                    let n = name.clone();
                    move |this, _, w, cx| {
                        this.open_model_thinking_editor(p.clone(), n.clone(), Some(w), cx);
                    }
                }),
            ));
            if confirming {
                pref_actions = pref_actions
                    .child(button_danger(
                        ("model-del-ok", ix),
                        "确认删除",
                        cx.listener({
                            let p = provider.clone();
                            let n = name.clone();
                            move |this, _, _w, cx| {
                                this.remove_model(p.clone(), n.clone(), cx);
                            }
                        }),
                    ))
                    .child(button_small(
                        ("model-del-no", ix),
                        "取消",
                        cx.listener(|this, _, _w, cx| {
                            this.delete_confirm = None;
                            cx.notify();
                        }),
                    ));
            } else {
                pref_actions = pref_actions.child(button_small(
                    ("model-del", ix),
                    "删除",
                    cx.listener({
                        let p = provider.clone();
                        let n = name.clone();
                        move |this, _, _w, cx| {
                            this.delete_confirm = Some(("model".to_string(), p.clone(), n.clone()));
                            cx.notify();
                        }
                    }),
                ));
            }
            let mut row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .py_1()
                .border_t_1()
                .border_color(rgb(colors::BORDER()));
            if m.is_chat {
                row = row.bg(rgb(colors::BG_HOVER()));
            }
            model_card = model_card.child(
                row.child(
                    div()
                        .w(px(96.))
                        .min_w_0()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .overflow_hidden()
                        .text_size(px(10.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child(m.provider.clone()),
                )
                .child(
                    div()
                        .w(px(240.))
                        .min_w_0()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .overflow_hidden()
                        .text_size(px(11.))
                        .text_color(rgb(colors::TEXT_PRIMARY()))
                        .child(m.name.clone()),
                )
                .child(
                    div()
                        .w(px(214.))
                        .min_w_0()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .overflow_hidden()
                        .text_size(px(10.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child(meta),
                )
                .child(badges)
                .child(div().flex_1())
                .child(pref_actions),
            );
        }
        // ── 思考强度面板（单实例；与规格编辑器互斥，同一位置渲染）──
        //
        // 为什么是独立面板而不是并进「规格」：数字预算与枚举档位是两种语义、
        // 两种改动频率；且档位要能在模型行上「一眼看出配没配」（按钮自带摘要）。
        if let Some((think_provider, think_model)) = self.editing_model_thinking.clone() {
            let row = self
                .models
                .iter()
                .find(|m| m.provider == think_provider && m.name == think_model)
                .cloned();
            let declared = row
                .as_ref()
                .map(|m| m.reasoning_efforts.clone())
                .unwrap_or_default();
            let catalog_efforts = row
                .as_ref()
                .map(|m| m.catalog_efforts.clone())
                .unwrap_or_default();
            let current_line = if declared.is_empty() {
                "当前配置：未配置 —— 会话里不显示思考选择器".to_string()
            } else {
                format!(
                    "当前配置：{}（{}）",
                    declared.join(" · "),
                    efforts_preview_text(&declared)
                )
            };
            let mut param_chips = div().flex().flex_row().items_center().gap_1();
            for (value, label) in [
                (None, "自动（按模型名嗅探）"),
                (Some("reasoning_effort"), "reasoning_effort"),
                (Some("thinking_budget"), "thinking_budget"),
            ] {
                let selected = self.edit_think_param.as_deref() == value;
                param_chips = param_chips.child(
                    div()
                        .id(format!("think-param-{label}"))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(if selected {
                            colors::ACCENT()
                        } else {
                            colors::BORDER()
                        }))
                        .cursor_pointer()
                        .text_size(px(9.))
                        .text_color(rgb(if selected {
                            colors::ACCENT()
                        } else {
                            colors::TEXT_SECONDARY()
                        }))
                        .child(label.to_string())
                        .on_click(cx.listener(move |this, _, _w, cx| {
                            this.edit_think_param = value.map(|v| v.to_string());
                            cx.notify();
                        })),
                );
            }
            let mut fast_fill = div().flex().flex_row().items_center().gap_1();
            for text in ["low, high", "low, high, max", "minimal, low, medium, high"] {
                fast_fill = fast_fill.child(button_small(
                    format!("think-fill-{text}"),
                    text,
                    cx.listener(move |this, _, w, cx| {
                        this.fill_think_efforts(text.to_string(), Some(w), cx);
                    }),
                ));
            }
            if !catalog_efforts.is_empty() {
                let joined = catalog_efforts.join(", ");
                fast_fill = fast_fill.child(button_small_text(
                    "think-fill-catalog",
                    format!("内置建议 {}", catalog_efforts.join("·")),
                    false,
                    cx.listener(move |this, _, w, cx| {
                        this.fill_think_efforts(joined.clone(), Some(w), cx);
                    }),
                ));
            }
            model_card = model_card.child(
                div()
                    .mt_2()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(colors::BORDER()))
                    .bg(rgb(colors::BG_PRIMARY()))
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(colors::TEXT_SECONDARY()))
                            .child(format!("思考强度 · {think_provider}/{think_model}")),
                    )
                    .child(
                        div()
                            .text_size(px(9.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(current_line),
                    )
                    .child(
                        div()
                            .text_size(px(9.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(
                                "off（会话里显示 default）恒可用；下面只填该模型支持的档位，\
                                 值原样下发（厂商怎么写就怎么填）",
                            ),
                    )
                    .child(spec_field_row(
                        "可用档位",
                        "逗号或空格分隔；留空 = 不支持思考",
                        &self.edit_think_efforts,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(9.))
                                    .text_color(rgb(colors::TEXT_TERTIARY()))
                                    .child("快填："),
                            )
                            .child(fast_fill),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .w(px(92.))
                                    .flex_shrink_0()
                                    .text_size(px(10.))
                                    .text_color(rgb(colors::TEXT_SECONDARY()))
                                    .child("下发形态"),
                            )
                            .child(param_chips)
                            .child(div().flex_1()),
                    )
                    .child(
                        div()
                            .text_size(px(9.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(
                                "自动 = 按模型名嗅探（qwen 思考族 → thinking_budget，\
                                 其余 → reasoning_effort）",
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(button_accent(
                                "think-save",
                                "保存",
                                cx.listener(|this, _, _w, cx| {
                                    this.save_model_thinking(cx);
                                }),
                            ))
                            .child(button_small(
                                "think-clear",
                                "清空（= 不支持思考）",
                                cx.listener(|this, _, w, cx| {
                                    this.clear_model_thinking(Some(w), cx);
                                }),
                            ))
                            .child(button_small(
                                "think-cancel",
                                "取消",
                                cx.listener(|this, _, _w, cx| {
                                    this.editing_model_thinking = None;
                                    cx.notify();
                                }),
                            )),
                    ),
            );
        }
        // ── 规格编辑器（单实例：同一时刻只编辑一个模型）──
        if let Some((spec_provider, spec_model)) = self.editing_model_spec.clone() {
            // 生效值来自本次加载的 `model_specs`：用户改之前先看清「现在是多少」，
            // 否则「改窗口」与「改输出」在界面上没有对照物。
            let effective = self
                .models
                .iter()
                .find(|m| m.provider == spec_provider && m.name == spec_model)
                .and_then(|m| m.spec);
            let effective_line = match effective {
                Some(s) => format!(
                    "当前生效：ctx {} · out {} · in {}（留空 = 不覆盖，回落内置规格表/默认值）",
                    compact_tokens(s.context),
                    compact_tokens(s.output),
                    compact_tokens(s.input)
                ),
                None => "当前生效：未知（未取到 model_specs；保存后会自动刷新）".to_string(),
            };
            model_card = model_card.child(
                div()
                    .mt_2()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(colors::BORDER()))
                    .bg(rgb(colors::BG_PRIMARY()))
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(colors::TEXT_SECONDARY()))
                            .child(format!("规格 · {spec_provider}/{spec_model}")),
                    )
                    .child(
                        div()
                            .text_size(px(9.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(effective_line),
                    )
                    .child(
                        div()
                            .text_size(px(9.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(
                                "保存后三项即成为显式配置（不再跟随内置规格表）；\
                                 点「恢复自动」清空并保存可撤回",
                            ),
                    )
                    .child(spec_field_row(
                        "上下文窗口",
                        "输入+输出共享（token）",
                        &self.edit_spec_context,
                    ))
                    .child(spec_field_row(
                        "单次输出上限",
                        "含思考链（token）",
                        &self.edit_spec_output,
                    ))
                    .child(spec_field_row(
                        "嵌入输入上限",
                        "仅嵌入模型有意义",
                        &self.edit_spec_input,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(button_accent(
                                "model-spec-save",
                                "保存",
                                cx.listener(|this, _, _w, cx| {
                                    this.save_model_spec(cx);
                                }),
                            ))
                            .child(button(
                                "model-spec-reset",
                                "恢复自动（清空三项）",
                                cx.listener(|this, _, w, cx| {
                                    this.reset_model_spec(Some(w), cx);
                                }),
                            ))
                            .child(button(
                                "model-spec-cancel",
                                "取消",
                                cx.listener(|this, _, _w, cx| {
                                    this.editing_model_spec = None;
                                    cx.notify();
                                }),
                            )),
                    ),
            );
        }
        if self.model_form_open {
            let mut form = div()
                .mt_2()
                .rounded_md()
                .border_1()
                .border_color(rgb(colors::BORDER()))
                .bg(rgb(colors::BG_PRIMARY()))
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child("提供商（点选）· 模型名（与上游一致）· 能力标签 · 规格可留空走自动"),
                );
            let mut prov_row = div().flex().flex_row().gap_1().flex_wrap();
            for (ix, p) in self.providers.iter().enumerate() {
                let selected = self.model_form_provider.as_deref() == Some(p.name.as_str());
                let name = p.name.clone();
                prov_row = prov_row.child(
                    div()
                        .id(("model-form-prov", ix))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .border_1()
                        .border_color(rgb(if selected {
                            colors::ACCENT()
                        } else {
                            colors::BORDER()
                        }))
                        .bg(rgb(if selected {
                            colors::BG_TERTIARY()
                        } else {
                            colors::BG_PRIMARY()
                        }))
                        .text_size(px(10.))
                        .text_color(rgb(if selected {
                            colors::TEXT_PRIMARY()
                        } else {
                            colors::TEXT_SECONDARY()
                        }))
                        .child(p.name.clone())
                        .on_click(cx.listener(move |this, _, _w, cx| {
                            this.model_form_provider = Some(name.clone());
                            cx.notify();
                        })),
                );
            }
            form = form
                .child(prov_row)
                .child(field_wrap(&self.model_form_name));
            let mut caps_row = div().flex().flex_row().gap_1().flex_wrap();
            for (key, label) in CAPS {
                let on = self.model_form_caps.contains(&key);
                caps_row = caps_row.child(
                    div()
                        .id(("model-form-cap", key.len()))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .border_1()
                        .border_color(rgb(if on {
                            colors::ACCENT()
                        } else {
                            colors::BORDER()
                        }))
                        .bg(rgb(if on {
                            colors::BG_TERTIARY()
                        } else {
                            colors::BG_PRIMARY()
                        }))
                        .text_size(px(10.))
                        .text_color(rgb(if on {
                            colors::TEXT_PRIMARY()
                        } else {
                            colors::TEXT_SECONDARY()
                        }))
                        .child(label)
                        .on_click(cx.listener(move |this, _, _w, cx| {
                            if let Some(pos) = this.model_form_caps.iter().position(|c| *c == key) {
                                this.model_form_caps.remove(pos);
                            } else {
                                this.model_form_caps.push(key);
                            }
                            cx.notify();
                        })),
                );
            }
            form = form
                .child(caps_row)
                .child(spec_field_row(
                    "上下文窗口",
                    "留空 = 自动",
                    &self.model_form_context,
                ))
                .child(spec_field_row(
                    "单次输出上限",
                    "留空 = 自动",
                    &self.model_form_output,
                ))
                .child(spec_field_row(
                    "嵌入输入上限",
                    "留空 = 自动（仅嵌入模型）",
                    &self.model_form_input,
                ))
                .child(button_accent(
                    "model-create",
                    "添加模型",
                    cx.listener(|this, _, _w, cx| {
                        this.add_model_to_provider(cx);
                    }),
                ));
            model_card = model_card.child(form);
        }
        col = col.child(model_card);
        col.into_any_element()
    }

    /// 切换某个偏好（`chat` / `embedding` / `vision`）到指定模型。
    ///
    /// 为什么走 `/config` 整份 PUT 而不是 `/config/models/switch`：后者的服务端实现
    /// 只写 `preferences.chat`（`capability` 参数不参与写入），没法切嵌入/视觉。
    /// 这里沿用「GET 最新 → 只改这一个字段 → PUT」的保守写法。
    pub(crate) fn set_model_preference(
        &mut self,
        provider: String,
        model: String,
        kind: &str,
        cx: &mut Context<Self>,
    ) {
        let kind = kind.to_string();
        let label = match kind.as_str() {
            "chat" => "对话",
            "embedding" => "嵌入",
            "vision" => "视觉",
            other => {
                self.models_msg = format!("未知偏好：{other}");
                self.models_msg_err = true;
                cx.notify();
                return;
            }
        };
        let port = self.port;
        self.models_msg = format!("正在把 {model} 设为{label}模型…");
        self.models_msg_err = false;
        // 闭包会 move `model`（拼进 preferences），回调里还要用它做文案 → 先留一份
        let model_echo = model.clone();
        cx.spawn(async move |this, cx| {
            let base = format!("http://{SERVER_HOST}:{port}/api/v1");
            let res = read_modify_write(&base, move |cfg| {
                if let Some(prefs) = cfg
                    .get_mut("models")
                    .and_then(|m| m.get_mut("preferences"))
                    .and_then(|p| p.as_object_mut())
                {
                    prefs.insert(
                        kind.clone(),
                        serde_json::json!({ "provider": provider.clone(), "model": model.clone() }),
                    );
                    Ok(())
                } else {
                    Err("配置里没有 models.preferences".to_string())
                }
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.models_msg = format!("{model_echo} 已设为{label}模型");
                        this.models_msg_err = false;
                        this.load_models(cx);
                    }
                    Err(e) => {
                        this.models_msg = format!("切换失败：{e}");
                        this.models_msg_err = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 添加模型（`POST /config/providers/add-model`）。
    pub(crate) fn add_model_to_provider(&mut self, cx: &mut Context<Self>) {
        let Some(provider) = self.model_form_provider.clone() else {
            self.models_msg = "请先选择提供商（没有提供商就先新增一个）".to_string();
            self.models_msg_err = true;
            cx.notify();
            return;
        };
        let name = self.model_form_name.read(cx).value().trim().to_string();
        let caps: Vec<String> = self.model_form_caps.iter().map(|c| c.to_string()).collect();
        if name.is_empty() {
            self.models_msg = "模型名不能为空".to_string();
            self.models_msg_err = true;
            cx.notify();
            return;
        }
        if caps.is_empty() {
            self.models_msg = "至少选一个能力标签".to_string();
            self.models_msg_err = true;
            cx.notify();
            return;
        }
        // 规格三项：留空 = 不下发（后端保持 `None`，交给内置规格表/默认值解析）。
        // 非法值在这里就拒——省一次必然失败的往返，也避免把后端 422 的整份
        // 配置错误当成「添加失败」。
        let spec = match self.read_spec_fields(
            &self.model_form_context.clone(),
            &self.model_form_output.clone(),
            &self.model_form_input.clone(),
            cx,
        ) {
            Ok(v) => v,
            Err(e) => {
                self.models_msg = e;
                self.models_msg_err = true;
                cx.notify();
                return;
            }
        };
        let endpoint = self
            .providers
            .iter()
            .find(|p| p.name == provider)
            .map(|p| p.endpoint.clone())
            .unwrap_or_default();
        let port = self.port;
        self.models_msg = format!("正在添加 {name}…");
        self.models_msg_err = false;
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/config/providers/add-model");
            let mut body = serde_json::json!({
                "provider_name": provider,
                "endpoint": endpoint,
                "model_name": name,
                "capabilities": caps,
            });
            for (field, value) in [
                (SPEC_FIELDS[0].0, spec.0),
                (SPEC_FIELDS[1].0, spec.1),
                (SPEC_FIELDS[2].0, spec.2),
            ] {
                if let Some(v) = value {
                    body[field] = serde_json::json!(v);
                }
            }
            let res = post_json(url, body).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(_) => {
                        this.models_msg = "模型已添加".to_string();
                        this.models_msg_err = false;
                        this.model_form_open = false;
                        // 清空模型名输入框（要 `&mut Window`：经窗口句柄现取）
                        let editor = this.model_form_name.clone();
                        let handle = this.window_handle;
                        let _ = handle.update(cx, move |_, window, cx| {
                            editor
                                .update(cx, |state, cx| state.set_value(String::new(), window, cx));
                        });
                        this.load_models(cx);
                    }
                    Err(e) => {
                        this.models_msg = format!("添加失败：{e}");
                        this.models_msg_err = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开模型规格编辑器：按**生效值**预填三个输入框。
    ///
    /// 预填生效值而不是原始配置值：没配过规格的模型（走内置规格表）三个框本该是空的，
    /// 用户想「在现有基础上调大一点」时无从下手。预填后改哪项就是改哪项，保存时
    /// 三项一起写，也就不会踩「只填一项 → 其余回落 8K 默认」的坑。
    ///
    /// 窗口取法见 [`seed_input`]：**有窗口直传、没有才经 `window_handle` 现取**。
    /// 早先只走 `window_handle.update` —— 点击 listener 正处于「同一窗口更新中」，
    /// 那一步会失败且静默（预填/「恢复自动」因此可能点了没反应）。
    pub(crate) fn open_model_spec_editor(
        &mut self,
        provider: String,
        model: String,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let row = self
            .models
            .iter()
            .find(|m| m.provider == provider && m.name == model);
        let (ctx_text, out_text, in_text) = match row.and_then(|m| m.spec) {
            Some(s) => (
                s.context.to_string(),
                s.output.to_string(),
                s.input.to_string(),
            ),
            // 没取到生效值：退回显式配置的窗口，其余两项留空（不猜数字）
            None => (
                row.and_then(|m| m.context)
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
                String::new(),
                String::new(),
            ),
        };
        let seeds = [
            (self.edit_spec_context.clone(), ctx_text),
            (self.edit_spec_output.clone(), out_text),
            (self.edit_spec_input.clone(), in_text),
        ];
        for (editor, text) in seeds {
            seed_input(editor, text, window.as_deref_mut(), self.window_handle, cx);
        }
        self.editing_model_spec = Some((provider, model));
        // 与思考强度面板互斥：两者渲染在同一位置
        self.editing_model_thinking = None;
        self.models_msg = "编辑规格：改完点「保存」（会先重读配置再写）".to_string();
        self.models_msg_err = false;
        cx.notify();
    }

    /// 「恢复自动」：清空三个输入框 = 保存后三项字段全部删除，规格回落自动解析。
    ///
    /// 只清输入框、不立即写盘：用户可能只是想重填或反悔，落库统一由「保存」承担。
    pub(crate) fn reset_model_spec(
        &mut self,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let editors = [
            self.edit_spec_context.clone(),
            self.edit_spec_output.clone(),
            self.edit_spec_input.clone(),
        ];
        for editor in editors {
            seed_input(
                editor,
                String::new(),
                window.as_deref_mut(),
                self.window_handle,
                cx,
            );
        }
        self.models_msg = "已清空三项：点「保存」即恢复自动解析（内置规格表/默认值）".to_string();
        self.models_msg_err = false;
        cx.notify();
    }

    /// 保存模型规格（读最新配置 → 只改该模型三项 → 整份 PUT）。
    pub(crate) fn save_model_spec(&mut self, cx: &mut Context<Self>) {
        let Some((provider, model)) = self.editing_model_spec.clone() else {
            return;
        };
        let spec = match self.read_spec_fields(
            &self.edit_spec_context.clone(),
            &self.edit_spec_output.clone(),
            &self.edit_spec_input.clone(),
            cx,
        ) {
            Ok(v) => v,
            Err(e) => {
                self.models_msg = e;
                self.models_msg_err = true;
                cx.notify();
                return;
            }
        };
        let port = self.port;
        self.models_msg = format!("正在保存 {provider}/{model} 的规格…");
        self.models_msg_err = false;
        cx.spawn(async move |this, cx| {
            let base = format!("http://{SERVER_HOST}:{port}/api/v1");
            let p2 = provider.clone();
            let m2 = model.clone();
            let res =
                read_modify_write(&base, move |cfg| write_spec_fields(cfg, &p2, &m2, spec)).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.models_msg = format!("{provider}/{model} 规格已保存");
                        this.models_msg_err = false;
                        this.editing_model_spec = None;
                        // 重拉列表：生效值来自后端解析，不刷新就看不到改动的结果
                        this.load_models(cx);
                    }
                    Err(e) => {
                        this.models_msg = format!("保存规格失败：{e}");
                        this.models_msg_err = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 读三个规格输入框（留空 = `None`，非法值 → 错误文案）。
    fn read_spec_fields(
        &self,
        context: &Entity<InputState>,
        output: &Entity<InputState>,
        input: &Entity<InputState>,
        cx: &Context<Self>,
    ) -> Result<SpecFields, String> {
        Ok((
            parse_spec_field(SPEC_FIELDS[0].1, context.read(cx).value().as_ref())?,
            parse_spec_field(SPEC_FIELDS[1].1, output.read(cx).value().as_ref())?,
            parse_spec_field(SPEC_FIELDS[2].1, input.read(cx).value().as_ref())?,
        ))
    }

    /// 打开「思考强度」面板：预填**显式配置**的档位与下发形态。
    ///
    /// 为什么不预填「内置目录建议」：那一份是 advisory（不生效），预填进去会让人
    /// 以为已经配好了 —— 而会话里恰恰什么都不会出现。建议只在面板里做「一键填入」。
    pub(crate) fn open_model_thinking_editor(
        &mut self,
        provider: String,
        model: String,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self
            .models
            .iter()
            .find(|m| m.provider == provider && m.name == model)
            .cloned()
        else {
            return;
        };
        let seed = row.reasoning_efforts.join(", ");
        let param = row.thinking_param.clone();
        let editor = self.edit_think_efforts.clone();
        seed_input(editor, seed, window, self.window_handle, cx);
        self.edit_think_param = param;
        self.editing_model_thinking = Some((provider, model));
        // 与规格编辑器互斥：两者渲染在同一位置，同时展开只会互相挤
        self.editing_model_spec = None;
        self.models_msg = "编辑思考强度：改完点「保存」（会先重读配置再写）".to_string();
        self.models_msg_err = false;
        cx.notify();
    }

    /// 把一段档位文本填进输入框（快填 / 内置建议共用）。
    pub(crate) fn fill_think_efforts(
        &mut self,
        text: String,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let editor = self.edit_think_efforts.clone();
        seed_input(editor, text, window, self.window_handle, cx);
        self.models_msg = "已填入档位：点「保存」生效".to_string();
        self.models_msg_err = false;
        cx.notify();
    }

    /// 清空档位（= 该模型不支持思考）：只清输入框与形态，落库由「保存」承担。
    pub(crate) fn clear_model_thinking(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let editor = self.edit_think_efforts.clone();
        seed_input(editor, String::new(), window, self.window_handle, cx);
        self.edit_think_param = None;
        self.models_msg = "已清空：点「保存」后该模型不支持思考（会话里不显示选择器）".to_string();
        self.models_msg_err = false;
        cx.notify();
    }

    /// 保存思考强度（读最新配置 → 只改该模型两项 → 整份 PUT）。
    pub(crate) fn save_model_thinking(&mut self, cx: &mut Context<Self>) {
        let Some((provider, model)) = self.editing_model_thinking.clone() else {
            return;
        };
        let efforts = match parse_efforts_input(self.edit_think_efforts.read(cx).value().as_ref()) {
            Ok(v) => v,
            Err(e) => {
                self.models_msg = e;
                self.models_msg_err = true;
                cx.notify();
                return;
            }
        };
        let param = self.edit_think_param.clone();
        let port = self.port;
        self.models_msg = format!("正在保存 {provider}/{model} 的思考强度…");
        self.models_msg_err = false;
        cx.spawn(async move |this, cx| {
            let base = format!("http://{SERVER_HOST}:{port}/api/v1");
            let p2 = provider.clone();
            let m2 = model.clone();
            let efforts2 = efforts.clone();
            let param2 = param.clone();
            let res = read_modify_write(&base, move |cfg| {
                write_thinking_fields(cfg, &p2, &m2, &efforts2, param2.as_deref())
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.models_msg = if efforts.is_empty() {
                            format!("{provider}/{model} 已保存：未配置档位（不支持思考）")
                        } else {
                            format!("{provider}/{model} 思考强度已保存：{}", efforts.join(" · "))
                        };
                        this.models_msg_err = false;
                        this.editing_model_thinking = None;
                        // 重拉列表：行上的「思考」摘要按新配置重算
                        this.load_models(cx);
                    }
                    Err(e) => {
                        this.models_msg = format!("保存思考强度失败：{e}");
                        this.models_msg_err = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 删除模型：从配置里移除该 provider 下的这个模型。
    pub(crate) fn remove_model(&mut self, provider: String, model: String, cx: &mut Context<Self>) {
        let port = self.port;
        self.models_msg = format!("正在删除 {model}…");
        self.models_msg_err = false;
        cx.spawn(async move |this, cx| {
            let base = format!("http://{SERVER_HOST}:{port}/api/v1");
            let p2 = provider.clone();
            let m2 = model.clone();
            let res = read_modify_write(&base, move |cfg| {
                let arr = cfg
                    .get_mut("models")
                    .and_then(|m| m.get_mut("providers"))
                    .and_then(|p| p.as_array_mut())
                    .ok_or_else(|| "配置里没有 models.providers".to_string())?;
                let entry = arr
                    .iter_mut()
                    .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(p2.as_str()))
                    .ok_or_else(|| format!("找不到提供商 {p2}"))?;
                let models = entry
                    .get_mut("models")
                    .and_then(|m| m.as_array_mut())
                    .ok_or_else(|| "该提供商没有 models 数组".to_string())?;
                let before = models.len();
                models.retain(|m| m.get("name").and_then(|v| v.as_str()) != Some(m2.as_str()));
                if models.len() == before {
                    return Err(format!("{p2} 下没有模型 {m2}"));
                }
                Ok(())
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.models_msg = format!("{model} 已删除");
                        this.models_msg_err = false;
                        this.delete_confirm = None;
                        this.load_models(cx);
                    }
                    Err(e) => {
                        this.models_msg = format!("删除失败：{e}");
                        this.models_msg_err = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 添加提供商（只写 name/endpoint/api_key，其余字段走 serde 默认）。
    pub(crate) fn add_provider(&mut self, cx: &mut Context<Self>) {
        let name = self.prov_form_name.read(cx).value().trim().to_string();
        let endpoint = self.prov_form_endpoint.read(cx).value().trim().to_string();
        let key = self.prov_form_key.read(cx).value().trim().to_string();
        let model = self.prov_form_model.read(cx).value().trim().to_string();
        let caps: Vec<String> = self.prov_form_caps.iter().map(|c| c.to_string()).collect();
        if name.is_empty() {
            self.models_msg = "提供商名称不能为空".to_string();
            self.models_msg_err = true;
            cx.notify();
            return;
        }
        if model.is_empty() {
            self.models_msg = "首个模型名不能为空（后端要求提供商至少有一个模型）".to_string();
            self.models_msg_err = true;
            cx.notify();
            return;
        }
        if caps.is_empty() {
            self.models_msg = "请为首个模型选至少一个能力标签".to_string();
            self.models_msg_err = true;
            cx.notify();
            return;
        }
        let port = self.port;
        self.models_msg = format!("正在添加提供商 {name}…");
        self.models_msg_err = false;
        cx.spawn(async move |this, cx| {
            let base = format!("http://{SERVER_HOST}:{port}/api/v1");
            let n = name.clone();
            let res = read_modify_write(&base, move |cfg| {
                let arr = cfg
                    .get_mut("models")
                    .and_then(|m| m.get_mut("providers"))
                    .and_then(|p| p.as_array_mut())
                    .ok_or_else(|| "配置里没有 models.providers".to_string())?;
                if arr
                    .iter()
                    .any(|p| p.get("name").and_then(|v| v.as_str()) == Some(n.as_str()))
                {
                    return Err(format!("提供商 {n} 已存在"));
                }
                let mut entry = serde_json::json!({
                    "name": n,
                    "endpoint": endpoint,
                    "models": [{ "name": model, "capabilities": caps }],
                });
                if !key.is_empty() {
                    entry["api_key"] = serde_json::Value::String(key);
                }
                arr.push(entry);
                Ok(())
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.models_msg = format!("提供商 {name} 已添加（含首个模型）");
                        this.models_msg_err = false;
                        this.prov_form_open = false;
                        this.prov_form_caps.clear();
                        this.load_models(cx);
                    }
                    Err(e) => {
                        this.models_msg = format!("添加失败：{e}");
                        this.models_msg_err = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 删除提供商（连同其下模型）。
    pub(crate) fn remove_provider(&mut self, name: String, cx: &mut Context<Self>) {
        let port = self.port;
        self.models_msg = format!("正在删除提供商 {name}…");
        self.models_msg_err = false;
        cx.spawn(async move |this, cx| {
            let base = format!("http://{SERVER_HOST}:{port}/api/v1");
            let n = name.clone();
            let res = read_modify_write(&base, move |cfg| {
                let arr = cfg
                    .get_mut("models")
                    .and_then(|m| m.get_mut("providers"))
                    .and_then(|p| p.as_array_mut())
                    .ok_or_else(|| "配置里没有 models.providers".to_string())?;
                let before = arr.len();
                arr.retain(|p| p.get("name").and_then(|v| v.as_str()) != Some(n.as_str()));
                if arr.len() == before {
                    return Err(format!("没有提供商 {n}"));
                }
                Ok(())
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.models_msg = format!("提供商 {name} 已删除");
                        this.models_msg_err = false;
                        this.delete_confirm = None;
                        this.load_models(cx);
                    }
                    Err(e) => {
                        this.models_msg = format!("删除失败：{e}");
                        this.models_msg_err = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开 provider 编辑器：把该 provider 的 endpoint / api_key 回填进输入框。
    pub(crate) fn open_provider_editor(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.providers.iter().find(|p| p.name == name).cloned() else {
            return;
        };
        self.edit_endpoint
            .update(cx, |s, cx| s.set_value(row.endpoint, window, cx));
        self.edit_api_key
            .update(cx, |s, cx| s.set_value(row.api_key, window, cx));
        self.editing_provider = Some(name);
        self.models_msg = "编辑提供商：改完点「保存」（会先重读配置再写）".to_string();
        self.models_msg_err = false;
        cx.notify();
    }

    /// 测试提供商连通性（`POST /config/test-connection`，用编辑框里的值）。
    pub(crate) fn test_provider_connection(&mut self, cx: &mut Context<Self>) {
        let endpoint = self.edit_endpoint.read(cx).value().to_string();
        let api_key = self.edit_api_key.read(cx).value().to_string();
        let model = self
            .editing_provider
            .as_ref()
            .and_then(|name| {
                self.models
                    .iter()
                    .find(|m| &m.provider == name && m.caps.iter().any(|c| c == "chat"))
                    .or_else(|| self.models.iter().find(|m| &m.provider == name))
                    .map(|m| m.name.clone())
            })
            .unwrap_or_default();
        if endpoint.trim().is_empty() || api_key.trim().is_empty() || model.is_empty() {
            self.models_msg = "测试连接需要端点 / 密钥 / 模型名都不为空".to_string();
            self.models_msg_err = true;
            cx.notify();
            return;
        }
        let port = self.port;
        self.models_msg = format!("正在测试 {model}…");
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/config/test-connection");
            let body = serde_json::json!({
                "endpoint": endpoint,
                "api_key": api_key,
                "model": model,
            });
            let res = post_json(url, body).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(v) => {
                        let ok = v.get("success").and_then(|b| b.as_bool()).unwrap_or(false);
                        let msg = v
                            .get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("")
                            .to_string();
                        this.models_msg_err = !ok;
                        this.models_msg = if ok {
                            format!("连接成功：{msg}")
                        } else {
                            format!("连接失败：{msg}")
                        };
                    }
                    Err(e) => {
                        this.models_msg_err = true;
                        this.models_msg = format!("测试失败：{e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 保存 provider 的 endpoint / api_key（GET 最新 → 改两个字段 → PUT）。
    pub(crate) fn save_provider(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.editing_provider.clone() else {
            return;
        };
        let endpoint = self.edit_endpoint.read(cx).value().to_string();
        let api_key = self.edit_api_key.read(cx).value().to_string();
        let port = self.port;
        self.models_msg = format!("正在保存 {name}…");
        cx.spawn(async move |this, cx| {
            let base = format!("http://{SERVER_HOST}:{port}/api/v1");
            let n = name.clone();
            let res = read_modify_write(&base, move |cfg| {
                let arr = cfg
                    .get_mut("models")
                    .and_then(|m| m.get_mut("providers"))
                    .and_then(|p| p.as_array_mut())
                    .ok_or_else(|| "配置里没有 models.providers".to_string())?;
                let mut found = false;
                for p in arr.iter_mut() {
                    if p.get("name").and_then(|v| v.as_str()) == Some(n.as_str()) {
                        p["endpoint"] = serde_json::Value::String(endpoint.clone());
                        p["api_key"] = serde_json::Value::String(api_key.clone());
                        found = true;
                    }
                }
                if found {
                    Ok(())
                } else {
                    Err(format!("配置里没有 provider {n}"))
                }
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.models_msg = format!("{name} 已保存");
                        this.models_msg_err = false;
                        this.editing_provider = None;
                        this.load_models(cx);
                    }
                    Err(e) => {
                        this.models_msg = format!("保存失败：{e}");
                        this.models_msg_err = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 加载模型服务列表（`GET /config/models` + `GET /config` 的 providers）。
    ///
    /// 三件事一起做：
    /// 1. 模型行（含能力标签原值 `caps`、三种偏好的命中标记）；
    /// 2. provider 行（端点/密钥/模型数，供编辑回填——密钥只在 `/config` 里）；
    /// 3. 同时刷新 `raw_config`：设置页的其他栏目（字段引擎）依赖它。
    pub(crate) fn load_models(&self, cx: &mut Context<Self>) {
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let base = format!("http://{SERVER_HOST}:{port}/api/v1");
            let models_res = fetch_json(format!("{base}/config/models")).await;
            let cfg_res = fetch_json(format!("{base}/config")).await;
            let _ = this.update(cx, |this, cx| {
                match models_res {
                    Ok(body) => {
                        let pref_of = |key: &str| -> (String, String) {
                            let pref = body
                                .get("preferences")
                                .and_then(|p| p.get(key))
                                .filter(|v| !v.is_null());
                            (
                                pref.and_then(|c| c.get("model"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default()
                                    .to_string(),
                                pref.and_then(|c| c.get("provider"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default()
                                    .to_string(),
                            )
                        };
                        let (chat_model, chat_provider) = pref_of("chat");
                        let (emb_model, emb_provider) = pref_of("embedding");
                        let (vis_model, vis_provider) = pref_of("vision");
                        // 命中判定：模型名相同且（provider 缺省或也相同）
                        let hit = |m: &str, p: &str, want_model: &str, want_provider: &str| {
                            !want_model.is_empty()
                                && m == want_model
                                && (want_provider.is_empty() || p == want_provider)
                        };
                        // 生效规格（`/config` 顶层 `model_specs`，key = `provider/model`）。
                        // 行内展示与规格编辑器预填都用它：那是后端解析后的**最终**预算
                        // （显式 > 内置规格表 > 默认），也就是请求真正会用的数字。
                        let specs = parse_model_specs(cfg_res.as_ref().ok());
                        let mut rows: Vec<ModelRow> = Vec::new();
                        if let Some(models) = body.get("models").and_then(|v| v.as_array()) {
                            for m in models {
                                let name = m
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                let provider = m
                                    .get("provider")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                let caps: Vec<String> = m
                                    .get("capabilities")
                                    .and_then(|v| v.as_array())
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(|x| x.as_str())
                                            .map(|x| x.to_string())
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let context = m.get("context_length").and_then(|v| v.as_u64());
                                let reasoning_efforts = m
                                    .get("reasoning_efforts")
                                    .and_then(|v| v.as_array())
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(|x| x.as_str())
                                            .map(|x| x.to_string())
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                // 「下发形态」的显式配置（None = 按模型名嗅探）
                                let thinking_param = m
                                    .get("thinking_param")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string);
                                // 内置目录建议档位（advisory，只给面板「一键填入」用）
                                let catalog_efforts = m
                                    .get("catalog")
                                    .and_then(|c| c.get("reasoning_efforts"))
                                    .and_then(|v| v.as_array())
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(|x| x.as_str())
                                            .map(|x| x.to_string())
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                rows.push(ModelRow {
                                    is_chat: hit(&name, &provider, &chat_model, &chat_provider),
                                    is_embedding: hit(&name, &provider, &emb_model, &emb_provider),
                                    is_vision: hit(&name, &provider, &vis_model, &vis_provider),
                                    capabilities: caps.join("/"),
                                    caps,
                                    context,
                                    spec: specs.get(&spec_key(&provider, &name)).copied(),
                                    reasoning_efforts,
                                    thinking_param,
                                    catalog_efforts,
                                    name,
                                    provider,
                                });
                            }
                        }
                        let n = rows.len();
                        let mut providers: Vec<ProviderRow> = Vec::new();
                        if let Ok(body) = cfg_res {
                            let cfg = body.get("config").cloned();
                            if let Some(arr) = cfg
                                .as_ref()
                                .and_then(|c| c.get("models"))
                                .and_then(|m| m.get("providers"))
                                .and_then(|p| p.as_array())
                            {
                                for p in arr {
                                    providers.push(ProviderRow {
                                        name: p
                                            .get("name")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or_default()
                                            .to_string(),
                                        endpoint: p
                                            .get("endpoint")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or_default()
                                            .to_string(),
                                        api_key: p
                                            .get("api_key")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or_default()
                                            .to_string(),
                                        model_count: p
                                            .get("models")
                                            .and_then(|v| v.as_array())
                                            .map(|a| a.len())
                                            .unwrap_or(0),
                                    });
                                }
                            }
                            if let Some(cfg) = cfg {
                                this.raw_config = Some(cfg);
                            }
                        }
                        this.models = rows;
                        this.providers = providers;
                        if this.model_form_provider.is_none() {
                            this.model_form_provider =
                                this.providers.first().map(|p| p.name.clone());
                        }
                        this.settings_status = format!("模型 {n} 个");
                        this.settings_error = false;
                        // 首次启动引导的判据就在这里：**有没有可用对话模型**。
                        // 不用 `config/status` 的 `configured` —— 内嵌 server 起来后
                        // 配置文件可能已存在（甚至自定义 TIANYAN_CONFIG 路径根本没被
                        // 那个判据看到），而「一个对话模型都没有」才是真的不能用。
                        this.recompute_setup();
                        cx.notify();
                    }
                    Err(e) => {
                        this.settings_status = format!("加载模型列表失败：{e}");
                        this.settings_error = true;
                        this.models_msg = format!("加载失败：{e}");
                        this.models_msg_err = true;
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
}

/// 「读最新配置 → 局部修改 → 整份 PUT」的统一实现。
///
/// `PUT /config` 是整份替换（服务端 `persist_and_reload`），所以每个写操作都必须
/// 先拿最新配置再改，否则会把期间别处改过的字段冲回去。`f` 只负责改自己关心的
/// 那一小块，失败返回错误文案。
async fn read_modify_write<F>(base: &str, f: F) -> Result<(), String>
where
    F: FnOnce(&mut serde_json::Value) -> Result<(), String>,
{
    let body = fetch_json(format!("{base}/config")).await?;
    let mut cfg = body
        .get("config")
        .cloned()
        .ok_or_else(|| "后端未返回 config".to_string())?;
    if !cfg.is_object() {
        return Err("后端返回的 config 不是对象".to_string());
    }
    f(&mut cfg)?;
    put_json(
        format!("{base}/config"),
        serde_json::json!({ "config": cfg }),
    )
    .await
    .map(|_| ())
}

/// `provider/model` 键（`GET /config` 的 `model_specs` 口径）。
pub(crate) fn spec_key(provider: &str, model: &str) -> String {
    format!("{provider}/{model}")
}

/// 解析 `/config` 顶层的 `model_specs`（key = `provider/model`）为生效值表。
///
/// 任一字段缺失的条目**整体跳过**：三个数字是同一份预算，只拿到一半没有意义
/// （展示成"只生效两项"反而误导）。没有 `model_specs`（老后端/拉取失败）时返回空表，
/// 调用方回退到显式配置值。
pub(crate) fn parse_model_specs(
    body: Option<&serde_json::Value>,
) -> std::collections::HashMap<String, ModelSpecView> {
    let Some(map) = body
        .and_then(|b| b.get("model_specs"))
        .and_then(|v| v.as_object())
    else {
        return std::collections::HashMap::new();
    };
    map.iter()
        .filter_map(|(key, v)| {
            Some((
                key.clone(),
                ModelSpecView {
                    context: v.get("context_length")?.as_u64()?,
                    output: v.get("max_output_tokens")?.as_u64()?,
                    input: v.get("max_input_tokens")?.as_u64()?,
                },
            ))
        })
        .collect()
}

/// 解析规格输入框的文本：空（含纯空白）→ `None`（不覆盖该字段），
/// 正整数 → `Some`，否则（0 / 负数 / 非数字）→ 错误文案。
///
/// 0 在前端就拒：后端 `ProviderConfig::validate` 会以「整份配置」的口径报错，
/// 那串文案落到「添加失败」里读不出是哪一项填错了。
pub(crate) fn parse_spec_field(label: &str, raw: &str) -> Result<Option<u64>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let value: u64 = text
        .parse()
        .map_err(|_| format!("{label}：需要正整数（当前「{text}」）"))?;
    if value == 0 {
        return Err(format!("{label}：必须大于 0"));
    }
    Ok(Some(value))
}

/// 把三项规格写进配置 JSON 的指定模型（`None` = **删除该字段**）。
///
/// 删除而不是写 `null`：`ModelEntry` 的三个字段都是 `Option` + `serde(default)`，
/// 字段缺失才是「不配置」的正常形态；留一堆 `null` 键会让 `tianyan.toml` 里
/// 出现噪声（用户手改时也会被误导成"这三项必须显式给值"）。
pub(crate) fn write_spec_fields(
    cfg: &mut serde_json::Value,
    provider: &str,
    model: &str,
    spec: SpecFields,
) -> Result<(), String> {
    let target = cfg
        .get_mut("models")
        .and_then(|m| m.get_mut("providers"))
        .and_then(|p| p.as_array_mut())
        .ok_or_else(|| "配置里没有 models.providers".to_string())?
        .iter_mut()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(provider))
        .ok_or_else(|| format!("配置里没有提供商 {provider}"))?
        .get_mut("models")
        .and_then(|m| m.as_array_mut())
        .ok_or_else(|| format!("提供商 {provider} 缺少 models 数组"))?
        .iter_mut()
        .find(|m| m.get("name").and_then(|v| v.as_str()) == Some(model))
        .ok_or_else(|| format!("提供商 {provider} 下没有模型 {model}"))?;
    let object = target
        .as_object_mut()
        .ok_or_else(|| format!("模型 {model} 的配置不是对象"))?;
    for (field, value) in [
        (SPEC_FIELDS[0].0, spec.0),
        (SPEC_FIELDS[1].0, spec.1),
        (SPEC_FIELDS[2].0, spec.2),
    ] {
        match value {
            Some(v) => {
                object.insert(field.to_string(), serde_json::json!(v));
            }
            None => {
                object.remove(field);
            }
        }
    }
    Ok(())
}

/// 把「思考强度」两项写进整份配置的该模型条目（读-改-写闭包里调用）。
///
/// 语义与 [`write_spec_fields`] 一致（空 = 删字段、非空 = 写显式值）：
/// - `efforts` 为空 → **删除** `reasoning_efforts`（回落「未配置」，会话里不显示
///   思考选择器）；非空 → 写成显式数组。
/// - `param` 为 `None` → **删除** `thinking_param`（回落按模型名嗅探）；
///   `Some` → 显式写入形态。
///
/// 只碰这两个字段：规格三项与其它字段原样保留。
pub(crate) fn write_thinking_fields(
    cfg: &mut serde_json::Value,
    provider: &str,
    model: &str,
    efforts: &[String],
    param: Option<&str>,
) -> Result<(), String> {
    let target = cfg
        .get_mut("models")
        .and_then(|m| m.get_mut("providers"))
        .and_then(|p| p.as_array_mut())
        .ok_or_else(|| "配置里没有 models.providers".to_string())?
        .iter_mut()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(provider))
        .ok_or_else(|| format!("配置里没有提供商 {provider}"))?
        .get_mut("models")
        .and_then(|m| m.as_array_mut())
        .ok_or_else(|| format!("提供商 {provider} 缺少 models 数组"))?
        .iter_mut()
        .find(|m| m.get("name").and_then(|v| v.as_str()) == Some(model))
        .ok_or_else(|| format!("提供商 {provider} 下没有模型 {model}"))?;
    let object = target
        .as_object_mut()
        .ok_or_else(|| format!("模型 {model} 的配置不是对象"))?;
    if efforts.is_empty() {
        object.remove("reasoning_efforts");
    } else {
        object.insert("reasoning_efforts".to_string(), serde_json::json!(efforts));
    }
    match param {
        Some(value) => {
            object.insert("thinking_param".to_string(), serde_json::json!(value));
        }
        None => {
            object.remove("thinking_param");
        }
    }
    Ok(())
}

/// 把 token 数折成紧凑写法（`1000000` → `1M`、`128000` → `128K`、`8192` → `8192`）。
///
/// 只在**行内展示**用（编辑器里始终是精确数字）：一行 meta 塞 "ctx 1000000 · out 32000"
/// 会把模型名挤没，而调参时看的那个数字在编辑框里。
///
/// 折 K 的下限是 1 万：`8192` 折成 "8.2K" 反而丢精度（用户看不出这是 8192），
/// 而 3.2 万以上折 K 几乎不损失信息。
pub(crate) fn compact_tokens(v: u64) -> String {
    const M: u64 = 1_000_000;
    const K: u64 = 1_000;
    const K_MIN: u64 = 10_000;
    if v >= M {
        if v.is_multiple_of(M) {
            format!("{}M", v / M)
        } else {
            format!("{:.1}M", v as f64 / M as f64)
        }
    } else if v >= K_MIN {
        if v.is_multiple_of(K) {
            format!("{}K", v / K)
        } else {
            format!("{:.1}K", v as f64 / K as f64)
        }
    } else {
        v.to_string()
    }
}

/// 规格编辑器的一行（标签 + 输入框 + 提示）。
///
/// 三处复用（编辑面板三项、新增表单三项），所以抽出来——逐处手写会让三行的
/// 宽度/间距各歪一点。
pub(crate) fn spec_field_row(
    label: &'static str,
    hint: &'static str,
    input: &Entity<InputState>,
) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(92.))
                .flex_shrink_0()
                .text_size(px(10.))
                .text_color(rgb(colors::TEXT_SECONDARY()))
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(field_wrap(input)))
        .child(
            div()
                .w(px(150.))
                .flex_shrink_0()
                .text_size(px(9.))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child(hint),
        )
        .into_any_element()
}

/// 普通按钮（灰底）。
fn button(
    id: impl Into<gpui_kit::ElementId>,
    label: &'static str,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .bg(rgb(colors::BG_TERTIARY()))
        .cursor_pointer()
        .text_size(px(10.))
        .text_color(rgb(colors::TEXT_PRIMARY()))
        .child(label)
        .on_click(on_click)
        .into_any_element()
}

/// 给输入框设置文本：**有窗口就直传**，没有才经 `window_handle` 现取。
///
/// 为什么必须直传：`window_handle.update` 在「同一窗口正在更新中」会**失败且静默**
/// —— gpui 的点击 listener 正是这种上下文。快填按钮 2026-12-03 实测就是「点了没
/// 反应」（写的是同一套 `window_handle.update`）。打开面板时的预填、规格编辑器的
/// 「恢复自动」走的是同一条路，同一个坑。
fn seed_input(
    editor: Entity<InputState>,
    text: String,
    window: Option<&mut Window>,
    handle: gpui_kit::AnyWindowHandle,
    cx: &mut gpui_kit::App,
) {
    match window {
        Some(w) => {
            editor.update(cx, |state, cx| state.set_value(text, w, cx));
        }
        None => {
            let _ = handle.update(cx, move |_, w, cx| {
                editor.update(cx, |state, cx| state.set_value(text, w, cx));
            });
        }
    }
}

/// 行内小按钮（**可变文案** + 可高亮）。
///
/// 与 [`button_small`] 的差别只有两点，都是「思考」入口需要的：
/// 文案随配置变化（`思考 low·high` / `思考 关`），有档位时用强调色（让人一眼看出
/// 这个模型配了思考、那个没配）。
fn button_small_text(
    id: impl Into<gpui_kit::ElementId>,
    label: String,
    active: bool,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let text_color = if active {
        colors::ACCENT()
    } else {
        colors::TEXT_SECONDARY()
    };
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(rgb(colors::BORDER()))
        .cursor_pointer()
        .text_size(px(9.))
        .text_color(rgb(text_color))
        .child(label)
        .on_click(on_click)
        .into_any_element()
}

/// 主色按钮。
fn button_accent(
    id: impl Into<gpui_kit::ElementId>,
    label: &'static str,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded_md()
        .bg(rgb(colors::ACCENT()))
        .cursor_pointer()
        .text_size(px(10.))
        .text_color(rgb(0xffffff))
        .child(label)
        .on_click(on_click)
        .into_any_element()
}

/// 危险按钮（删除确认）。
fn button_danger(
    id: impl Into<gpui_kit::ElementId>,
    label: &'static str,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .bg(rgb(colors::ERROR()))
        .cursor_pointer()
        .text_size(px(10.))
        .text_color(rgb(0xffffff))
        .child(label)
        .on_click(on_click)
        .into_any_element()
}

/// 行内小按钮（偏好切换 / 取消 / 删除入口）。
fn button_small(
    id: impl Into<gpui_kit::ElementId>,
    label: &'static str,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(rgb(colors::BORDER()))
        .cursor_pointer()
        .text_size(px(9.))
        .text_color(rgb(colors::TEXT_SECONDARY()))
        .child(label)
        .on_click(on_click)
        .into_any_element()
}

#[cfg(test)]
mod spec_tests {
    // 不用 `use super::*`：bin crate 里它会把模块树与巨大泛型拉进 `#[test]` 宏展开，
    // 实测 rustc 直接 STATUS_STACK_OVERFLOW（gui-native/README.md 陷阱 22）。
    use crate::pages::settings::models::{
        compact_tokens, parse_model_specs, parse_spec_field, spec_key, write_spec_fields,
        SPEC_FIELDS,
    };
    use crate::types::ModelSpecView;

    fn cfg_with_model() -> serde_json::Value {
        serde_json::json!({
            "models": { "providers": [ {
                "name": "deepseek",
                "models": [ { "name": "deepseek-v4-flash", "capabilities": ["chat"] } ]
            } ] }
        })
    }

    #[test]
    fn empty_or_blank_spec_field_means_no_override() {
        // 留空 = 不覆盖该字段（后端 SpecOverrides 保持 None，交给内置表/默认值）
        assert_eq!(parse_spec_field("上下文窗口", "").unwrap(), None);
        assert_eq!(parse_spec_field("上下文窗口", "   ").unwrap(), None);
        assert_eq!(parse_spec_field("上下文窗口", "\t\n ").unwrap(), None);
    }

    #[test]
    fn positive_spec_field_parses_with_surrounding_space() {
        assert_eq!(
            parse_spec_field("上下文窗口", "128000").unwrap(),
            Some(128_000)
        );
        assert_eq!(
            parse_spec_field("上下文窗口", " 64000 ").unwrap(),
            Some(64_000)
        );
    }

    #[test]
    fn zero_and_non_numeric_spec_fields_are_rejected() {
        // 0 在前端就拒：后端以「整份配置」口径报错，落到「添加失败」里读不出哪一项
        let err = parse_spec_field("单次输出上限", "0").unwrap_err();
        assert!(err.contains("必须大于 0"), "err: {err}");
        let err = parse_spec_field("单次输出上限", "abc").unwrap_err();
        assert!(err.contains("需要正整数"), "err: {err}");
        assert!(parse_spec_field("单次输出上限", "-1").is_err());
    }

    #[test]
    fn write_spec_fields_inserts_and_removes() {
        let mut cfg = cfg_with_model();
        write_spec_fields(
            &mut cfg,
            "deepseek",
            "deepseek-v4-flash",
            (Some(200_000), Some(16_000), Some(184_000)),
        )
        .unwrap();
        let model = &cfg["models"]["providers"][0]["models"][0];
        assert_eq!(model["context_length"], 200_000);
        assert_eq!(model["max_output_tokens"], 16_000);
        assert_eq!(model["max_input_tokens"], 184_000);

        // 全空 = 三项字段全部删除（回落自动解析），不留下 null 噪声键
        write_spec_fields(
            &mut cfg,
            "deepseek",
            "deepseek-v4-flash",
            (None, None, None),
        )
        .unwrap();
        let model = &cfg["models"]["providers"][0]["models"][0];
        let object = model.as_object().unwrap();
        for (field, label) in SPEC_FIELDS {
            assert!(!object.contains_key(field), "{label}（{field}）应已删除");
        }
    }

    #[test]
    fn write_spec_fields_reports_missing_target() {
        let mut cfg = cfg_with_model();
        let err = write_spec_fields(&mut cfg, "nope", "m", (Some(1), None, None)).unwrap_err();
        assert!(err.contains("没有提供商 nope"), "err: {err}");
        let err =
            write_spec_fields(&mut cfg, "deepseek", "nope", (Some(1), None, None)).unwrap_err();
        assert!(err.contains("没有模型 nope"), "err: {err}");
        let mut empty = serde_json::json!({});
        assert!(write_spec_fields(&mut empty, "p", "m", (None, None, None)).is_err());
    }

    #[test]
    fn parse_model_specs_skips_incomplete_entries() {
        let body = serde_json::json!({
            "model_specs": {
                "deepseek/deepseek-v4-flash": {
                    "context_length": 1000000,
                    "max_output_tokens": 32000,
                    "max_input_tokens": 968000
                },
                "openai/gpt-4o": { "context_length": 128000 }
            }
        });
        let specs = parse_model_specs(Some(&body));
        // 只拿到一项的条目不参与展示（三个数字是同一份预算）
        assert_eq!(specs.len(), 1);
        assert_eq!(
            specs.get("deepseek/deepseek-v4-flash").copied(),
            Some(ModelSpecView {
                context: 1_000_000,
                output: 32_000,
                input: 968_000
            })
        );
        // 没有 model_specs（老后端 / 拉取失败）→ 空表，调用方回退显式值
        assert!(parse_model_specs(None).is_empty());
        assert!(parse_model_specs(Some(&serde_json::json!({}))).is_empty());
    }

    #[test]
    fn compact_tokens_folds_large_numbers() {
        assert_eq!(compact_tokens(1_000_000), "1M");
        assert_eq!(compact_tokens(2_000_000), "2M");
        assert_eq!(compact_tokens(128_000), "128K");
        assert_eq!(compact_tokens(8_192), "8192");
        assert_eq!(compact_tokens(131_072), "131.1K");
    }

    #[test]
    fn spec_key_matches_backend_convention() {
        assert_eq!(
            spec_key("deepseek", "deepseek-v4-flash"),
            "deepseek/deepseek-v4-flash"
        );
    }
}

#[cfg(test)]
mod thinking_tests {
    //! 「思考强度」入口的纯逻辑回归：档位解析 / 按钮摘要 / 写回字段。
    //!
    //! 为什么这些要单测：档位是**静默失效**字段 —— 写错值时上游直接忽略参数、
    //! 请求照常成功（没有任何报错），用户只会觉得「设了思考强度但没效果」。
    //!
    //! 不用 `use super::*`：bin crate 里它会把模块树与巨大泛型拉进 `#[test]`
    //! 宏展开（实测 STATUS_STACK_OVERFLOW，见 gui-native/README.md 陷阱 22）。
    use crate::pages::settings::models::{
        efforts_preview_text, parse_efforts_input, thinking_button_label, write_thinking_fields,
    };

    fn cfg() -> serde_json::Value {
        serde_json::json!({
            "models": { "providers": [ {
                "name": "deepseek",
                "endpoint": "https://api.deepseek.com/v1",
                "models": [ {
                    "name": "deepseek-v4-flash",
                    "capabilities": ["chat"],
                    "context_length": 1000000
                } ]
            } ] }
        })
    }

    #[test]
    fn parses_comma_space_and_cjk_separators() {
        assert_eq!(
            parse_efforts_input("low, high  max").unwrap(),
            vec!["low", "high", "max"]
        );
        assert_eq!(
            parse_efforts_input("low，high、max").unwrap(),
            vec!["low", "high", "max"],
            "全角逗号 / 顿号也要认（用户抄文档形态各异）"
        );
    }

    #[test]
    fn drops_off_and_blank_entries() {
        // `off`（会话里显示 default）恒可用，不该靠配置提供
        assert_eq!(
            parse_efforts_input("off, low, , high, ").unwrap(),
            vec!["low", "high"]
        );
        assert!(parse_efforts_input("   ").unwrap().is_empty());
    }

    #[test]
    fn deduplicates_case_insensitively() {
        assert_eq!(
            parse_efforts_input("low, LOW, high").unwrap(),
            vec!["low", "high"]
        );
    }

    #[test]
    fn rejects_illegal_values() {
        // 档位会原样进请求参数（reasoning_effort: <值>），写错是静默失效 → 必须拦住
        assert!(parse_efforts_input("low;high").is_err());
        assert!(
            parse_efforts_input("hi gh").is_ok(),
            "空格是分隔符，不是非法字符"
        );
        assert!(parse_efforts_input(&"x".repeat(33)).is_err());
    }

    #[test]
    fn button_label_shows_state() {
        assert_eq!(thinking_button_label(&[]), "思考 关");
        assert_eq!(
            thinking_button_label(&["low".to_string(), "high".to_string()]),
            "思考 low·high"
        );
        let many: Vec<String> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(thinking_button_label(&many), "思考 a·b·c·d…");
    }

    #[test]
    fn preview_matches_session_selector_shape() {
        assert!(efforts_preview_text(&[]).contains("不显示思考选择器"));
        assert_eq!(
            efforts_preview_text(&["low".to_string(), "high".to_string()]),
            "会话里将显示：default · low · high"
        );
    }

    #[test]
    fn writes_efforts_and_param_keeping_other_fields() {
        let mut cfg = cfg();
        write_thinking_fields(
            &mut cfg,
            "deepseek",
            "deepseek-v4-flash",
            &["low".to_string(), "high".to_string(), "max".to_string()],
            Some("reasoning_effort"),
        )
        .expect("写回应成功");
        let m = &cfg["models"]["providers"][0]["models"][0];
        assert_eq!(
            m["reasoning_efforts"],
            serde_json::json!(["low", "high", "max"])
        );
        assert_eq!(m["thinking_param"], serde_json::json!("reasoning_effort"));
        // 其它字段原样保留
        assert_eq!(m["context_length"], serde_json::json!(1000000));
        assert_eq!(m["capabilities"], serde_json::json!(["chat"]));
    }

    #[test]
    fn empty_efforts_and_auto_param_remove_fields() {
        // 清空 = 回到「未配置」：字段必须删掉而不是写空数组 —— 空数组
        // 与「没有这个字段」在会话选择器的判据里等价，但删掉更干净
        let mut cfg = cfg();
        write_thinking_fields(&mut cfg, "deepseek", "deepseek-v4-flash", &[], None)
            .expect("写回应成功");
        let m = &cfg["models"]["providers"][0]["models"][0];
        assert!(m.get("reasoning_efforts").is_none());
        assert!(m.get("thinking_param").is_none());
    }

    #[test]
    fn missing_model_is_reported() {
        let mut cfg = cfg();
        let err = write_thinking_fields(
            &mut cfg,
            "deepseek",
            "no-such-model",
            &["low".to_string()],
            None,
        )
        .unwrap_err();
        assert!(err.contains("no-such-model"), "{err}");
    }
}
