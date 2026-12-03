//! 模型编辑器（新增 / 编辑**共用**一个模态）。
//!
//! ## 为什么是一个模态而不是三个入口
//!
//! 之前模型行上有「规格」（三项数字）与「思考」（档位 + 下发形态）两个入口，
//! 「新增模型」又是一套内联表单 —— 结果是**字段集合各自漂移**：新增能填规格却
//! 选不了思考强度，编辑能改档位却改不了能力标签（text / vision）。而模型类型
//! （语言 / 嵌入）决定哪些字段有意义（嵌入模型没有单次输出上限，也没有思考强度），
//! 所以类型是编辑器的第一等公民。
//!
//! ## 族（语言 / 嵌入）怎么定
//!
//! 由能力标签推导（[`ModelFamily::of_caps`]），不额外存配置：含对话能力就归语言族。
//! 新增时由入口决定（语言卡 / 嵌入卡的「＋ 新增」），编辑时族**不可变**（跨族改等于
//! 换一个模型，请删除重建），族内能力（文本 / 视觉、文本嵌入 / 多模态嵌入）可改。
//!
//! ## 保存写什么
//!
//! 一次整份 PUT（与规格 / 思考强度的旧保存路径同源：`read_modify_write`）：
//! 定位条目 → 写能力、规格三项、思考两项 → **清掉该族不该有的字段**（嵌入族不写
//! `max_output_tokens` / `reasoning_efforts` / `thinking_param`）。改名不支持（会话里
//! 存着模型引用）；换提供商允许（= 把条目移到另一家，同名冲突前端先拦）。

use crate::pages::settings::models::{
    button, button_accent, button_small, button_small_text, compact_tokens, parse_efforts_input,
    parse_spec_field, read_modify_write, seed_input,
};
use crate::theme::colors;
use crate::types::*;
use crate::widgets::field_wrap;
use crate::*;
use gpui_kit::component::scroll::ScrollableElement as _;

/// 族内可选能力（顺序即展示顺序）。
const FAMILY_CAPS: [(ModelFamily, &[(&str, &str)]); 2] = [
    (ModelFamily::Llm, &[("chat", "文本"), ("vision", "视觉")]),
    (
        ModelFamily::Emb,
        &[
            ("text-embedding", "文本嵌入"),
            ("multimodal-embedding", "多模态嵌入"),
        ],
    ),
];

/// 某族可选的能力标签。
pub(crate) fn family_caps(family: ModelFamily) -> &'static [(&'static str, &'static str)] {
    FAMILY_CAPS
        .iter()
        .find(|(f, _)| *f == family)
        .map(|(_, caps)| *caps)
        .unwrap_or(&[])
}

impl ClientApp {
    /// 渲染两张模型卡：语言模型（文本 / 视觉）与嵌入模型（文本嵌入 / 多模态嵌入）。
    ///
    /// 为什么按族分卡：两族要配的字段不同（嵌入模型没有单次输出上限与思考强度），
    /// 混在一张卡里既容易配错，也让「新增」无法确定显示哪些字段。族由能力标签
    /// 推导（[`ModelFamily::of_caps`]），列表只是按它分组，不额外存配置。
    pub(crate) fn render_model_cards(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        [ModelFamily::Llm, ModelFamily::Emb]
            .iter()
            .map(|family| {
                let rows: Vec<&ModelRow> = self
                    .models
                    .iter()
                    .filter(|m| ModelFamily::of_caps(&m.caps) == *family)
                    .collect();
                let mut card = div()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(colors::BORDER()))
                    .bg(rgb(colors::BG_SECONDARY()))
                    .p_3()
                    .mb_3()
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
                                    .child(format!("{}（{}）", family_label(*family), rows.len())),
                            )
                            .child(div().flex_1())
                            .child(button(
                                format!(
                                    "model-new-{}",
                                    match family {
                                        ModelFamily::Llm => "llm",
                                        ModelFamily::Emb => "emb",
                                    }
                                ),
                                match family {
                                    ModelFamily::Llm => "＋ 新增语言模型",
                                    ModelFamily::Emb => "＋ 新增嵌入模型",
                                },
                                cx.listener(move |this, _, w, cx| {
                                    this.open_model_editor(*family, None, Some(w), cx);
                                }),
                            )),
                    );
                if rows.is_empty() {
                    card = card.child(
                        div()
                            .py_2()
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(format!("还没有{}", family_label(*family))),
                    );
                }
                if !rows.is_empty() {
                    // 表头 + 表格行：七列各占固定列位（模型列吃剩余），空白被列宽吃掉，
                    // 不再出现「名称在左、按钮在最右、中间一大片空」的弹性间隙。
                    card = card.child(render_model_table_head());
                    let total = rows.len();
                    for (ix, m) in rows.iter().enumerate() {
                        card = card.child(self.render_model_table_row(m, ix + 1 == total, cx));
                    }
                }
                card.into_any_element()
            })
            .collect()
    }

    /// 表格的一行：七列（模型 / 供应商 / 能力 / 上下文 / 输出 / 思考档位 / 操作）。
    ///
    /// 供应商是**独立一列**而不是跟在模型名后面：现网存在跨供应商的同名模型
    /// （`opencode/glm-5.3-flash` 与 `ollama/glm-5.3-flash`），列位固定才扫得清
    /// 「这条是哪个供应商的」。
    fn render_model_table_row(
        &self,
        m: &ModelRow,
        last: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let family = ModelFamily::of_caps(&m.caps);
        let provider = m.provider.clone();
        let name = m.name.clone();
        let confirming = self
            .delete_confirm
            .as_ref()
            .map(|(kind, p, n)| kind == "model" && *p == provider && *n == name)
            .unwrap_or(false);

        // 操作列（配置 / 删除；删除走行内二次确认）
        let mut actions = div().flex().flex_row().items_center().justify_end().gap_1();
        actions = actions.child(button_small(
            format!("model-config-{name}"),
            "配置",
            cx.listener({
                let p = provider.clone();
                let n = name.clone();
                move |this, _, w, cx| {
                    // 编辑态的族由模型能力推导（这里传进去只对新增有意义），传当前族
                    // 只为读起来一致——嵌入行的「配置」不该看起来像在编辑语言模型
                    this.open_model_editor(family, Some((p.clone(), n.clone())), Some(w), cx);
                }
            }),
        ));
        if confirming {
            actions = actions
                .child(button_danger_local(
                    format!("model-del-ok-{name}"),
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
                    format!("model-del-no-{name}"),
                    "取消",
                    cx.listener(|this, _, _w, cx| {
                        this.delete_confirm = None;
                        cx.notify();
                    }),
                ));
        } else {
            actions = actions.child(button_small(
                format!("model-del-{name}"),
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

        // 能力徽章（族内已具备的能力，顺序即族内声明顺序）
        let mut caps = div().flex().flex_row().items_center().gap_1();
        for (key, label) in family_caps(family) {
            if m.caps.iter().any(|c| c == key) {
                caps = caps.child(
                    div()
                        .px_1()
                        .rounded_sm()
                        .bg(rgba(0xffffff14))
                        .text_size(px(9.))
                        .text_color(rgb(colors::ACCENT()))
                        .child(*label),
                );
            }
        }

        let (ctx_txt, out_txt, think_txt) = model_row_cells(m, family);

        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_2()
            .py(px(5.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(COL_MODEL_MIN_W))
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .overflow_hidden()
                    .text_size(px(11.))
                    .text_color(rgb(colors::TEXT_PRIMARY()))
                    .child(name),
            )
            .child(text_cell(
                provider,
                COL_PROVIDER_W,
                9.5,
                colors::TEXT_TERTIARY(),
            ))
            .child(caps.w(px(COL_CAPS_W)))
            .child(text_cell(ctx_txt, COL_CTX_W, 9.5, colors::TEXT_TERTIARY()))
            .child(text_cell(out_txt, COL_OUT_W, 9.5, colors::TEXT_TERTIARY()))
            .child(text_cell(
                think_txt,
                COL_THINK_W,
                9.5,
                colors::TEXT_TERTIARY(),
            ))
            .child(actions.w(px(COL_ACTIONS_W)));
        if !last {
            row = row.border_b_1().border_color(rgb(colors::BORDER()));
        }
        row.into_any_element()
    }
}

// ── 模型表格（七列）──────────────────────────────────────────────────────────
//
// 为什么是表格，而不是「左信息 / 右按钮 + 弹性占位」的两行式：后者在宽窗口下
// 名称与按钮之间会空出五六百像素（用户实测：「中间空的问题」），删掉行内按钮也
// 不消失——弹性占位本身就在推挤。表格把整行按语义切列，列宽就是内容宽度，
// 没有可伸缩的空白。
//
// 列宽是「哪一列装什么」的一部分：改列语义要同步 [`model_row_cells`] 与
// [`MODEL_TABLE_HEADERS`]（`table_headers_lock_shape` 测试锁住列数与顺序）。

/// 模型列的最小宽度（这一列吃剩余宽度，窄窗口下先压它）。
pub(crate) const COL_MODEL_MIN_W: f32 = 150.;
/// 供应商列宽。
pub(crate) const COL_PROVIDER_W: f32 = 104.;
/// 能力徽章列宽。
pub(crate) const COL_CAPS_W: f32 = 112.;
/// 上下文窗口列宽。
pub(crate) const COL_CTX_W: f32 = 90.;
/// 输出（嵌入族为输入上限）列宽。
pub(crate) const COL_OUT_W: f32 = 90.;
/// 思考档位列宽。
pub(crate) const COL_THINK_W: f32 = 150.;
/// 操作列宽。
pub(crate) const COL_ACTIONS_W: f32 = 120.;

/// 表头文案（**顺序即渲染顺序**；第 0 列是吃剩余宽度的模型列）。
pub(crate) const MODEL_TABLE_HEADERS: [&str; 7] = [
    "模型",
    "供应商",
    "能力",
    "上下文",
    "输出",
    "思考档位",
    "操作",
];

/// 第 `ix` 列的固定宽度（`None` = 吃剩余宽度）。
pub(crate) fn table_column_width(ix: usize) -> Option<f32> {
    match ix {
        1 => Some(COL_PROVIDER_W),
        2 => Some(COL_CAPS_W),
        3 => Some(COL_CTX_W),
        4 => Some(COL_OUT_W),
        5 => Some(COL_THINK_W),
        6 => Some(COL_ACTIONS_W),
        // 第 0 列（模型名）吃剩余宽度；越界不会发生（表头与行都按 HEADERS 遍历）
        _ => None,
    }
}

/// 表格头（七列，列宽与行一一对应）。
fn render_model_table_head() -> AnyElement {
    let mut head = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px_2()
        .pb_1()
        .border_b_1()
        .border_color(rgb(colors::BORDER()))
        .text_size(px(9.))
        .text_color(rgb(colors::TEXT_TERTIARY()));
    let last_ix = MODEL_TABLE_HEADERS.len().saturating_sub(1);
    for (ix, label) in MODEL_TABLE_HEADERS.iter().enumerate() {
        let mut cell = div().child(*label);
        cell = match table_column_width(ix) {
            Some(w) => cell.w(px(w)),
            None => cell.flex_1().min_w(px(COL_MODEL_MIN_W)),
        };
        if ix == last_ix {
            cell = cell.text_right();
        }
        head = head.child(cell);
    }
    head.into_any_element()
}

/// 表格里的一个文本单元格（固定宽、单行、超长省略）。
fn text_cell(text: String, width: f32, size: f32, color: u32) -> gpui_kit::Div {
    div()
        .w(px(width))
        .whitespace_nowrap()
        .text_ellipsis()
        .overflow_hidden()
        .text_size(px(size))
        .text_color(rgb(color))
        .child(text)
}

/// 表格里三个文本列的内容：`(上下文, 输出, 思考档位)`。
///
/// 语言族：输出列 = 单次输出上限，思考列 = 已配档位（没配显示「关」）。
/// 嵌入族：没有输出上限与思考档位——输出列改为「嵌入输入上限」（前缀 `in `），
/// 思考列显示「—」。**列不随族增减**（同一张七列表，族只改列里的内容），
/// 否则两族的表头与列宽对不齐。
pub(crate) fn model_row_cells(m: &ModelRow, family: ModelFamily) -> (String, String, String) {
    let ctx = m
        .spec
        .map(|s| compact_tokens(s.context))
        .unwrap_or_else(|| "—".to_string());
    match family {
        ModelFamily::Llm => (
            ctx,
            m.spec
                .map(|s| compact_tokens(s.output))
                .unwrap_or_else(|| "—".to_string()),
            if m.reasoning_efforts.is_empty() {
                "关".to_string()
            } else {
                m.reasoning_efforts.join("·")
            },
        ),
        ModelFamily::Emb => (
            ctx,
            match m.spec {
                Some(s) => format!("in {}", compact_tokens(s.input)),
                None => "—".to_string(),
            },
            "—".to_string(),
        ),
    }
}

/// 危险按钮（删除确认）：与 models.rs 的私有版本同形，这里内联一份避免扩大
/// 跨文件可见性（本文件只用这一处）。
fn button_danger_local(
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
        .text_size(px(9.5))
        .text_color(rgb(0xffffff))
        .child(label)
        .on_click(on_click)
        .into_any_element()
}

/// 族的中文名（标题 / 按钮文案）。
pub(crate) fn family_label(family: ModelFamily) -> &'static str {
    match family {
        ModelFamily::Llm => "语言模型",
        ModelFamily::Emb => "嵌入模型",
    }
}

/// 「目标提供商下已有同名模型」的冲突文案（`None` = 无冲突）。
///
/// 纯函数：模型列表 + 编辑目标 + 目标提供商 + 名字 —— GUI 之外的唯一判据，可单测。
pub(crate) fn editor_conflict(
    models: &[ModelRow],
    target: Option<&(String, String)>,
    provider: &str,
    name: &str,
) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let hit = models.iter().any(|m| {
        m.provider == provider
            && m.name == name
            && target
                .map(|(p, n)| !(m.provider == *p && m.name == *n))
                .unwrap_or(true)
    });
    hit.then(|| format!("{provider} 下已有同名模型 {name}"))
}

/// 能力标签是否合法：**族内至少一个**，且不含跨族标签。
pub(crate) fn caps_valid(family: ModelFamily, caps: &[String]) -> bool {
    let allowed = family_caps(family);
    if caps.is_empty() {
        return false;
    }
    caps.iter().all(|c| allowed.iter().any(|(key, _)| key == c))
}

/// 写进配置的模型字段集合（收成一个参数，避免 `write_model_entry` 参数过多）。
pub(crate) struct ModelPayload<'a> {
    /// 能力标签（族内多选）
    pub(crate) caps: &'a [String],
    /// 规格三项：`(上下文窗口, 单次输出上限, 嵌入输入上限)`，`None` = 删字段回落自动
    pub(crate) spec: (Option<u64>, Option<u64>, Option<u64>),
    /// 可用思考档位（空 = 不支持思考 → 删字段）
    pub(crate) efforts: &'a [String],
    /// 下发形态（`None` = 按模型名嗅探 → 删字段）
    pub(crate) param: Option<&'a str>,
}

/// 把编辑器结果写进整份配置（新增 / 编辑 / 换提供商三种情形共用）。
///
/// 语义：
/// - `target = None` → 在目标提供商下追加新条目（同 provider 同名视为冲突）；
/// - `target = Some((p, n))` → 取出旧条目、改字段后放回；`provider` 变了就是**移动**
///   （从原提供商数组移除、追加到新提供商），模型名保持；
/// - 规格三项与思考两项一律「有值就写、空就删字段」（空 = 回落内置规格表 / 自动嗅探）；
/// - 族不该有的字段由调用方传 `None` 清掉（嵌入族不写输出上限与思考）。
pub(crate) fn write_model_entry(
    cfg: &mut serde_json::Value,
    target: Option<&(String, String)>,
    provider: &str,
    name: &str,
    payload: ModelPayload<'_>,
) -> Result<(), String> {
    let providers = cfg
        .get_mut("models")
        .and_then(|m| m.get_mut("providers"))
        .and_then(|p| p.as_array_mut())
        .ok_or_else(|| "配置里没有 models.providers".to_string())?;

    // 1) 编辑：把旧条目摘出来（换 provider 时它必须离开原数组）
    let mut entry: serde_json::Value = match target {
        Some((old_provider, old_name)) => {
            let pi = providers
                .iter()
                .position(|p| p.get("name").and_then(|v| v.as_str()) == Some(old_provider.as_str()))
                .ok_or_else(|| format!("配置里没有提供商 {old_provider}"))?;
            let models = providers[pi]
                .get_mut("models")
                .and_then(|m| m.as_array_mut())
                .ok_or_else(|| format!("提供商 {old_provider} 缺少 models 数组"))?;
            let mi = models
                .iter()
                .position(|m| m.get("name").and_then(|v| v.as_str()) == Some(old_name.as_str()))
                .ok_or_else(|| format!("提供商 {old_provider} 下没有模型 {old_name}"))?;
            models.remove(mi)
        }
        None => serde_json::json!({}),
    };

    // 2) 目标提供商（不存在直接报错：此时内存里的 cfg 已被改动，但闭包返回 Err
    //    就不会落盘，整份 PUT 不会发生）
    let tgt = providers
        .iter_mut()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(provider))
        .ok_or_else(|| format!("配置里没有提供商 {provider}"))?;
    let models = tgt
        .get_mut("models")
        .and_then(|m| m.as_array_mut())
        .ok_or_else(|| format!("提供商 {provider} 缺少 models 数组"))?;
    if models
        .iter()
        .any(|m| m.get("name").and_then(|v| v.as_str()) == Some(name))
    {
        return Err(format!("{provider} 下已有同名模型 {name}"));
    }

    // 3) 写字段（空 = 删字段，回落自动解析）
    let obj = entry
        .as_object_mut()
        .ok_or_else(|| "模型条目不是对象".to_string())?;
    obj.insert("name".to_string(), serde_json::json!(name));
    obj.insert("capabilities".to_string(), serde_json::json!(payload.caps));
    for (field, value) in [
        ("context_length", payload.spec.0),
        ("max_output_tokens", payload.spec.1),
        ("max_input_tokens", payload.spec.2),
    ] {
        match value {
            Some(v) => {
                obj.insert(field.to_string(), serde_json::json!(v));
            }
            None => {
                obj.remove(field);
            }
        }
    }
    if payload.efforts.is_empty() {
        obj.remove("reasoning_efforts");
    } else {
        obj.insert(
            "reasoning_efforts".to_string(),
            serde_json::json!(payload.efforts),
        );
    }
    match payload.param {
        Some(v) => {
            obj.insert("thinking_param".to_string(), serde_json::json!(v));
        }
        None => {
            obj.remove("thinking_param");
        }
    }

    models.push(entry);
    Ok(())
}

impl ClientApp {
    /// 打开模型编辑器。`family` 只对新增有意义（编辑由模型能力推导）。
    pub(crate) fn open_model_editor(
        &mut self,
        family: ModelFamily,
        target: Option<(String, String)>,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let row = target.as_ref().and_then(|(p, n)| {
            self.models
                .iter()
                .find(|m| m.provider == *p && m.name == *n)
                .cloned()
        });
        let family = row
            .as_ref()
            .map(|m| ModelFamily::of_caps(&m.caps))
            .unwrap_or(family);
        let provider = row.as_ref().map(|m| m.provider.clone()).unwrap_or_else(|| {
            self.providers
                .first()
                .map(|p| p.name.clone())
                .unwrap_or_default()
        });
        let name = row.as_ref().map(|m| m.name.clone()).unwrap_or_default();
        let caps = row.as_ref().map(|m| m.caps.clone()).unwrap_or_else(|| {
            vec![match family {
                ModelFamily::Llm => "chat".to_string(),
                ModelFamily::Emb => "text-embedding".to_string(),
            }]
        });
        let spec = row.as_ref().and_then(|m| m.spec);
        let efforts = row
            .as_ref()
            .map(|m| m.reasoning_efforts.join(", "))
            .unwrap_or_default();
        let param = row.as_ref().and_then(|m| m.thinking_param.clone());
        let conflict = editor_conflict(&self.models, target.as_ref(), &provider, &name);

        // 输入框实体只建一次（渲染是 `&self`，不能就地造），这里按目标预填
        let seeds = [
            (self.edit_model_name.clone(), name),
            (
                self.edit_model_ctx.clone(),
                spec.map(|s| s.context.to_string()).unwrap_or_else(|| {
                    row.as_ref()
                        .and_then(|m| m.context)
                        .map(|n| n.to_string())
                        .unwrap_or_default()
                }),
            ),
            (
                self.edit_model_out.clone(),
                spec.map(|s| s.output.to_string()).unwrap_or_default(),
            ),
            (
                self.edit_model_input.clone(),
                spec.map(|s| s.input.to_string()).unwrap_or_default(),
            ),
            (self.edit_model_efforts.clone(), efforts),
        ];
        // 预填必须**直传窗口**（点击 listener 里 `window_handle.update` 会静默失败，
        // 见 `seed_input` 的文档）；自动化路径没有窗口，那里才走句柄现取。
        for (editor, text) in seeds {
            seed_input(editor, text, window.as_deref_mut(), self.window_handle, cx);
        }

        self.model_editor = Some(ModelEditor {
            target,
            provider,
            family,
            caps,
            name: self.edit_model_name.clone(),
            ctx: self.edit_model_ctx.clone(),
            out: self.edit_model_out.clone(),
            input: self.edit_model_input.clone(),
            efforts: self.edit_model_efforts.clone(),
            param,
            conflict,
        });
        self.models_msg = if self
            .model_editor
            .as_ref()
            .map(|e| e.target.is_some())
            .unwrap_or(false)
        {
            "编辑模型：改完点「保存」".to_string()
        } else {
            format!("新增{}：填好点「添加」", family_label(family))
        };
        self.models_msg_err = false;
        cx.notify();
    }

    pub(crate) fn close_model_editor(&mut self, cx: &mut Context<Self>) {
        self.model_editor = None;
        cx.notify();
    }

    /// 重算「同名冲突」（名字输入后调用；点选提供商时由
    /// [`Self::set_model_editor_provider`] 内部算一次）。
    pub(crate) fn refresh_editor_conflict(&mut self, cx: &mut Context<Self>) {
        if let Some(ed) = self.model_editor.as_mut() {
            let name = ed.name.read(cx).value().trim().to_string();
            ed.conflict = editor_conflict(&self.models, ed.target.as_ref(), &ed.provider, &name);
        }
        cx.notify();
    }

    /// 切归属提供商（编辑时 = 把模型移到另一家；冲突即时算出来）。
    pub(crate) fn set_model_editor_provider(&mut self, provider: String, cx: &mut Context<Self>) {
        if let Some(ed) = self.model_editor.as_mut() {
            ed.provider = provider;
            let name = ed.name.read(cx).value().trim().to_string();
            ed.conflict = editor_conflict(&self.models, ed.target.as_ref(), &ed.provider, &name);
        }
        cx.notify();
    }

    /// 切换族内能力（视觉自动带上文本；不允许把能力全删）。
    pub(crate) fn toggle_model_cap(&mut self, cap: &str, cx: &mut Context<Self>) {
        let Some(ed) = self.model_editor.as_mut() else {
            return;
        };
        let family = ed.family;
        if !family_caps(family).iter().any(|(k, _)| *k == cap) {
            return;
        }
        let has = ed.caps.iter().any(|c| c == cap);
        let mut caps = ed.caps.clone();
        if has {
            caps.retain(|c| c != cap);
            // 去掉「文本」时，视觉也不能单独存在（视觉模型也是对话模型）
            if cap == "chat" {
                caps.retain(|c| c != "vision");
            }
        } else {
            caps.push(cap.to_string());
            if cap == "vision" && !caps.iter().any(|c| c == "chat") {
                caps.push("chat".to_string());
            }
        }
        if !caps_valid(family, &caps) {
            return;
        }
        ed.caps = caps;
        cx.notify();
    }

    pub(crate) fn set_model_editor_param(&mut self, param: Option<String>, cx: &mut Context<Self>) {
        if let Some(ed) = self.model_editor.as_mut() {
            ed.param = param;
        }
        cx.notify();
    }

    /// 把一段档位文本填进输入框（快填 / 内置建议共用）。
    pub(crate) fn fill_model_efforts(
        &mut self,
        text: String,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let editor = self.edit_model_efforts.clone();
        seed_input(editor, text, window, self.window_handle, cx);
        self.models_msg = "已填入档位：点「保存」生效".to_string();
        self.models_msg_err = false;
        cx.notify();
    }

    /// 「恢复自动」：清空全部输入框（规格三项 + 档位）+ 形态回「自动」。
    pub(crate) fn reset_model_editor(
        &mut self,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(ed) = self.model_editor.as_ref() else {
            return;
        };
        let editors = [
            ed.ctx.clone(),
            ed.out.clone(),
            ed.input.clone(),
            ed.efforts.clone(),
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
        if let Some(ed) = self.model_editor.as_mut() {
            ed.param = None;
        }
        self.models_msg = "已清空：点「保存」后该模型全部参数回落自动".to_string();
        self.models_msg_err = false;
        cx.notify();
    }

    /// 保存（新增 / 编辑 / 换提供商共用一条 read-modify-write 路径）。
    pub(crate) fn save_model_editor(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(ed) = self.model_editor.as_ref() else {
            return Err("模型编辑器未打开".to_string());
        };
        let target = ed.target.clone();
        let provider = ed.provider.clone();
        let family = ed.family;
        let caps = ed.caps.clone();
        let param = ed.param.clone();
        let name = ed.name.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.models_msg = "模型名不能为空".to_string();
            self.models_msg_err = true;
            cx.notify();
            return Err(self.models_msg.clone());
        }
        if let Some(msg) = editor_conflict(&self.models, target.as_ref(), &provider, &name) {
            self.models_msg = msg;
            self.models_msg_err = true;
            cx.notify();
            return Err(self.models_msg.clone());
        }
        let ctx = match parse_spec_field("上下文窗口", ed.ctx.read(cx).value().as_ref()) {
            Ok(v) => v,
            Err(e) => {
                self.models_msg = e.clone();
                self.models_msg_err = true;
                cx.notify();
                return Err(e);
            }
        };
        // 族不该有的规格一律传 `None`：写回时字段被删掉（回落自动），而不是留旧值
        let out = if family == ModelFamily::Llm {
            match parse_spec_field("单次输出上限", ed.out.read(cx).value().as_ref()) {
                Ok(v) => v,
                Err(e) => {
                    self.models_msg = e.clone();
                    self.models_msg_err = true;
                    cx.notify();
                    return Err(e);
                }
            }
        } else {
            None
        };
        let input = if family == ModelFamily::Emb {
            match parse_spec_field("嵌入输入上限", ed.input.read(cx).value().as_ref()) {
                Ok(v) => v,
                Err(e) => {
                    self.models_msg = e.clone();
                    self.models_msg_err = true;
                    cx.notify();
                    return Err(e);
                }
            }
        } else {
            None
        };
        let efforts = if family == ModelFamily::Llm {
            match parse_efforts_input(ed.efforts.read(cx).value().as_ref()) {
                Ok(v) => v,
                Err(e) => {
                    self.models_msg = e.clone();
                    self.models_msg_err = true;
                    cx.notify();
                    return Err(e);
                }
            }
        } else {
            Vec::new()
        };
        let param = if family == ModelFamily::Llm {
            param
        } else {
            None
        };

        let port = self.port;
        self.models_msg = format!("正在保存 {provider}/{name}…");
        self.models_msg_err = false;
        cx.spawn(async move |this, cx| {
            let base = format!("http://{SERVER_HOST}:{port}/api/v1");
            let target2 = target.clone();
            let provider2 = provider.clone();
            let name2 = name.clone();
            let caps2 = caps.clone();
            let efforts2 = efforts.clone();
            let param2 = param.clone();
            let res = read_modify_write(&base, move |cfg| {
                write_model_entry(
                    cfg,
                    target2.as_ref(),
                    &provider2,
                    &name2,
                    ModelPayload {
                        caps: &caps2,
                        spec: (ctx, out, input),
                        efforts: &efforts2,
                        param: param2.as_deref(),
                    },
                )
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.models_msg = format!("{provider}/{name} 已保存");
                        this.models_msg_err = false;
                        this.model_editor = None;
                        // 重拉列表：族 / 能力 / 规格生效值都以后端为准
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
        Ok(())
    }

    /// 渲染模型编辑器模态（挂根层，覆盖整窗）。
    pub(crate) fn render_model_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(ed) = self.model_editor.as_ref() else {
            return div().into_any_element();
        };
        let family = ed.family;
        let is_new = ed.target.is_none();
        let name_now = ed.name.read(cx).value().trim().to_string();
        let conflict = editor_conflict(&self.models, ed.target.as_ref(), &ed.provider, &name_now);
        let can_save = !name_now.is_empty() && conflict.is_none();

        // ── 标题：能力徽章 ──
        let mut title = div().flex().flex_row().items_center().gap_2().child(
            div()
                .text_size(px(13.))
                .text_color(rgb(colors::TEXT_PRIMARY()))
                .child(if is_new {
                    format!("新增{}", family_label(family))
                } else {
                    format!("{} / {}", ed.provider, name_now)
                }),
        );
        for (key, label) in family_caps(family) {
            if ed.caps.iter().any(|c| c == key) {
                title = title.child(
                    div()
                        .px_1()
                        .rounded_sm()
                        .bg(rgba(0xffffff14))
                        .text_size(px(9.))
                        .text_color(rgb(colors::ACCENT()))
                        .child(*label),
                );
            }
        }

        // ── 归属：提供商 chips + 模型名 ──
        let mut prov_row = div().flex().flex_row().items_center().gap_1().flex_wrap();
        for (ix, p) in self.providers.iter().enumerate() {
            let selected = ed.provider == p.name;
            let pname = p.name.clone();
            prov_row = prov_row.child(
                div()
                    .id(("model-editor-prov", ix))
                    .px_2()
                    .py_1()
                    .rounded_md()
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
                    .cursor_pointer()
                    .text_size(px(10.))
                    .text_color(rgb(if selected {
                        colors::TEXT_PRIMARY()
                    } else {
                        colors::TEXT_SECONDARY()
                    }))
                    .child(p.name.clone())
                    .on_click(cx.listener(move |this, _, _w, cx| {
                        this.set_model_editor_provider(pname.clone(), cx);
                    })),
            );
        }
        let mut ident = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(editor_label("提供商"))
            .child(prov_row)
            .child(editor_label("模型名"));
        if is_new {
            ident = ident.child(field_wrap(&ed.name));
        } else {
            ident = ident.child(
                div()
                    .h(px(28.))
                    .flex()
                    .items_center()
                    .text_size(px(11.))
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child(name_now.clone()),
            );
        }
        if let Some(msg) = conflict {
            ident = ident.child(
                div()
                    .text_size(px(10.))
                    .text_color(rgb(colors::ERROR()))
                    .child(msg),
            );
        } else if !is_new && ed.provider != ed.target.clone().map(|(p, _)| p).unwrap_or_default() {
            ident = ident.child(
                div()
                    .text_size(px(10.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(format!("保存后移到 {}", ed.provider)),
            );
        }

        // ── 能力（族内多选）──
        let mut cap_row = div().flex().flex_row().items_center().gap_1().flex_wrap();
        for (key, label) in family_caps(family) {
            let on = ed.caps.iter().any(|c| c == key);
            let key2 = key.to_string();
            cap_row = cap_row.child(
                div()
                    .id(format!("model-editor-cap-{key}"))
                    .px_3()
                    .py_1()
                    .rounded_md()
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
                    .cursor_pointer()
                    .text_size(px(10.))
                    .text_color(rgb(if on {
                        colors::ACCENT()
                    } else {
                        colors::TEXT_SECONDARY()
                    }))
                    .child(*label)
                    .on_click(cx.listener(move |this, _, _w, cx| {
                        this.toggle_model_cap(&key2, cx);
                    })),
            );
        }

        // ── 参数（按族）──
        let mut params = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(editor_label(if family == ModelFamily::Llm {
                "对话参数"
            } else {
                "嵌入参数"
            }))
            .child(editor_field("上下文窗口", &ed.ctx));
        if family == ModelFamily::Llm {
            params = params.child(editor_field("单次输出上限", &ed.out));
        } else {
            params = params.child(editor_field("嵌入输入上限", &ed.input));
        }

        // ── 思考强度（仅语言族）──
        let mut think = div().flex().flex_col().gap_1();
        if family == ModelFamily::Llm {
            think = think
                .child(editor_label("思考强度"))
                .child(editor_field("可用档位", &ed.efforts));
            let mut fast = div().flex().flex_row().items_center().gap_1().flex_wrap();
            for text in ["low, high", "low, high, max", "minimal, low, medium, high"] {
                fast = fast.child(button_small(
                    format!("model-editor-fill-{text}"),
                    text,
                    cx.listener(move |this, _, w, cx| {
                        this.fill_model_efforts(text.to_string(), Some(w), cx);
                    }),
                ));
            }
            if !ed.caps.is_empty() {
                let catalog = self
                    .models
                    .iter()
                    .find(|m| m.provider == ed.provider && m.name == name_now)
                    .map(|m| m.catalog_efforts.clone())
                    .unwrap_or_default();
                if !catalog.is_empty() {
                    let joined = catalog.join(", ");
                    fast = fast.child(button_small_text(
                        "model-editor-fill-catalog",
                        format!("内置建议 {}", catalog.join("·")),
                        false,
                        cx.listener(move |this, _, w, cx| {
                            this.fill_model_efforts(joined.clone(), Some(w), cx);
                        }),
                    ));
                }
            }
            think = think.child(fast);
            let mut param_row = div().flex().flex_row().items_center().gap_1();
            for (value, label) in [
                (None, "自动"),
                (Some("reasoning_effort"), "reasoning_effort"),
                (Some("thinking_budget"), "thinking_budget"),
            ] {
                let selected = ed.param.as_deref() == value;
                let val = value.map(|v| v.to_string());
                param_row = param_row.child(
                    div()
                        .id(format!("model-editor-param-{label}"))
                        .px_2()
                        .py_1()
                        .rounded_md()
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
                        .cursor_pointer()
                        .text_size(px(10.))
                        .text_color(rgb(if selected {
                            colors::ACCENT()
                        } else {
                            colors::TEXT_SECONDARY()
                        }))
                        .child(label)
                        .on_click(cx.listener(move |this, _, _w, cx| {
                            this.set_model_editor_param(val.clone(), cx);
                        })),
                );
            }
            think = think.child(editor_label("下发形态")).child(param_row);
        }

        let card = div()
            .id("model-editor")
            .w(px(600.))
            .max_h(px(660.))
            .rounded_xl()
            .border_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_SECONDARY()))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(rgb(colors::BORDER()))
                    .child(title)
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("model-editor-close")
                            .px_2()
                            .rounded_md()
                            .cursor_pointer()
                            .text_size(px(12.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child("✕")
                            .on_click(cx.listener(|this, _, _w, cx| {
                                this.close_model_editor(cx);
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .overflow_y_scrollbar()
                    .child(ident)
                    .child(editor_label("能力"))
                    .child(cap_row)
                    .child(params)
                    .child(think),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_3()
                    .border_t_1()
                    .border_color(rgb(colors::BORDER()))
                    .bg(rgb(colors::BG_PRIMARY()))
                    .child(div().flex_1())
                    .child(if can_save {
                        button_accent(
                            "model-editor-save",
                            if is_new { "添加" } else { "保存" },
                            cx.listener(|this, _, _w, cx| {
                                let _ = this.save_model_editor(cx);
                            }),
                        )
                    } else {
                        div()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(colors::BG_TERTIARY()))
                            .opacity(0.5)
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(if is_new { "添加" } else { "保存" })
                            .into_any_element()
                    })
                    .child(button_small(
                        "model-editor-reset",
                        "恢复自动",
                        cx.listener(|this, _, w, cx| {
                            this.reset_model_editor(Some(w), cx);
                        }),
                    ))
                    .child(button_small(
                        "model-editor-cancel",
                        "取消",
                        cx.listener(|this, _, _w, cx| {
                            this.close_model_editor(cx);
                        }),
                    )),
            );

        crate::dialogs::modal_overlay()
            .child(card)
            .into_any_element()
    }
}

/// 编辑器里的小节标题。
fn editor_label(text: &'static str) -> AnyElement {
    div()
        .text_size(px(10.))
        .text_color(rgb(colors::TEXT_SECONDARY()))
        .child(text)
        .into_any_element()
}

/// 编辑器里的「标签 + 输入框」一行。
fn editor_field(label: &'static str, input: &Entity<InputState>) -> AnyElement {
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
        .into_any_element()
}

#[cfg(test)]
mod tests {
    //! 模型编辑器的纯逻辑回归：同名冲突 / 能力合法性 / 写回配置的三种情形。
    //!
    //! 为什么这些要单测：编辑器把「新增 / 编辑 / 换提供商」合成一条写路径，
    //! 三种情形都在同一个 `write_model_entry` 里分支 —— 写错会让**存量配置丢字段**
    //! 或**同名模型静默覆盖**，而这两类问题在界面上都看不见。
    //!
    //! 不用 `use super::*`：bin crate 里它会把模块树与巨大泛型拉进 `#[test]`
    //! 宏展开（实测 STATUS_STACK_OVERFLOW，见 gui-native/README.md 陷阱 22）。
    use crate::pages::settings::model_editor::{
        caps_valid, editor_conflict, family_caps, model_row_cells, table_column_width,
        write_model_entry, ModelPayload, MODEL_TABLE_HEADERS,
    };
    use crate::types::{ModelFamily, ModelRow, ModelSpecView};

    fn row(provider: &str, name: &str, caps: &[&str]) -> ModelRow {
        ModelRow {
            provider: provider.to_string(),
            name: name.to_string(),
            capabilities: caps.join("/"),
            caps: caps.iter().map(|c| c.to_string()).collect(),
            context: None,
            spec: Some(ModelSpecView {
                context: 1000,
                output: 100,
                input: 50,
            }),
            reasoning_efforts: Vec::new(),
            thinking_param: None,
            catalog_efforts: Vec::new(),
            is_chat: false,
            is_embedding: false,
            is_vision: false,
        }
    }

    fn cfg() -> serde_json::Value {
        serde_json::json!({
            "models": { "providers": [
                { "name": "deepseek", "endpoint": "https://a", "models": [
                    { "name": "deepseek-flash", "capabilities": ["chat"], "context_length": 1000000 }
                ] },
                { "name": "opencode", "endpoint": "https://b", "models": [
                    { "name": "gpt-4o", "capabilities": ["chat", "vision"] }
                ] },
                { "name": "bailian", "endpoint": "https://c", "models": [] }
            ] }
        })
    }

    fn entry(cfg: &serde_json::Value, provider: &str, name: &str) -> serde_json::Value {
        cfg["models"]["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == provider)
            .unwrap()["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .cloned()
            .unwrap_or(serde_json::Value::Null)
    }

    #[test]
    fn conflict_detected_only_in_target_provider() {
        let models = vec![
            row("deepseek", "deepseek-flash", &["chat"]),
            row("opencode", "gpt-4o", &["chat", "vision"]),
        ];
        assert!(editor_conflict(&models, None, "opencode", "gpt-4o").is_some());
        assert!(editor_conflict(&models, None, "bailian", "gpt-4o").is_none());
    }

    #[test]
    fn table_headers_lock_shape() {
        // 七列：模型 / 供应商 / 能力 / 上下文 / 输出 / 思考档位 / 操作。
        // 这条锁住**表格形态本身**：谁把它改回「两行式 + 弹性占位」，这里先红。
        assert_eq!(MODEL_TABLE_HEADERS.len(), 7);
        assert_eq!(MODEL_TABLE_HEADERS[0], "模型");
        assert_eq!(
            MODEL_TABLE_HEADERS[1], "供应商",
            "供应商必须有自己的列：跨供应商的同名模型只靠名字分不出来"
        );
        assert_eq!(MODEL_TABLE_HEADERS[6], "操作");
        // 第 0 列吃剩余宽度，其余每列都有固定宽 —— 没有「可以空出来的弹性间隙」
        assert_eq!(table_column_width(0), None);
        for (ix, label) in MODEL_TABLE_HEADERS.iter().enumerate().skip(1) {
            assert!(
                table_column_width(ix).is_some(),
                "第 {ix} 列（{label}）缺固定宽度，又会出现中间空白"
            );
        }
    }

    #[test]
    fn row_cells_llm_shows_spec_and_thinking() {
        let mut m = row("opencode", "glm-5.3-flash", &["chat", "vision"]);
        m.spec = Some(ModelSpecView {
            context: 1_000_000,
            output: 128_000,
            input: 8_192,
        });
        m.reasoning_efforts = vec!["low".to_string(), "high".to_string()];
        let (ctx, out, think) = model_row_cells(&m, ModelFamily::Llm);
        assert_eq!(ctx, "1M");
        assert_eq!(out, "128K");
        assert_eq!(think, "low·high");
    }

    #[test]
    fn row_cells_llm_without_efforts_says_off() {
        let m = row("opencode", "gpt-4o", &["chat"]);
        let (_, _, think) = model_row_cells(&m, ModelFamily::Llm);
        assert_eq!(think, "关", "没配档位时如实显示「关」，不留空");
    }

    #[test]
    fn row_cells_emb_uses_input_and_dashes_thinking() {
        let mut m = row("bailian", "text-embedding-v4", &["text-embedding"]);
        m.spec = Some(ModelSpecView {
            context: 8192,
            output: 100,
            input: 4096,
        });
        let (ctx, out, think) = model_row_cells(&m, ModelFamily::Emb);
        assert_eq!(ctx, "8192");
        assert_eq!(out, "in 4096", "嵌入族没有输出上限，这一列装输入上限");
        assert_eq!(think, "—", "嵌入族没有思考档位");
    }

    #[test]
    fn row_cells_missing_spec_falls_back_to_dash() {
        let mut m = row("opencode", "no-spec", &["chat"]);
        m.spec = None;
        let (ctx, out, _) = model_row_cells(&m, ModelFamily::Llm);
        assert_eq!(ctx, "—");
        assert_eq!(out, "—");
    }

    #[test]
    fn conflict_ignores_the_model_being_edited() {
        let models = vec![row("deepseek", "deepseek-flash", &["chat"])];
        let target = ("deepseek".to_string(), "deepseek-flash".to_string());
        assert!(
            editor_conflict(&models, Some(&target), "deepseek", "deepseek-flash").is_none(),
            "编辑自己的名字不该算冲突"
        );
        assert!(
            editor_conflict(&models, Some(&target), "bailian", "deepseek-flash").is_none(),
            "换到没有同名的提供商不算冲突"
        );
    }

    #[test]
    fn empty_name_has_no_conflict() {
        let models = vec![row("deepseek", "deepseek-flash", &["chat"])];
        assert!(editor_conflict(&models, None, "deepseek", "  ").is_none());
    }

    #[test]
    fn caps_must_stay_inside_the_family() {
        let llm = ModelFamily::Llm;
        assert!(caps_valid(llm, &["chat".to_string()]));
        assert!(caps_valid(llm, &["chat".to_string(), "vision".to_string()]));
        assert!(!caps_valid(llm, &[]), "至少一个能力");
        assert!(
            !caps_valid(llm, &["text-embedding".to_string()]),
            "跨族能力不允许"
        );
        let emb = ModelFamily::Emb;
        assert!(caps_valid(emb, &["text-embedding".to_string()]));
        assert!(caps_valid(emb, &["multimodal-embedding".to_string()]));
        assert!(!caps_valid(emb, &["chat".to_string()]));
    }

    #[test]
    fn family_caps_order_matches_ui() {
        assert_eq!(family_caps(ModelFamily::Llm)[0].0, "chat");
        assert_eq!(family_caps(ModelFamily::Llm)[1].0, "vision");
        assert_eq!(family_caps(ModelFamily::Emb)[0].0, "text-embedding");
        assert_eq!(family_caps(ModelFamily::Emb)[1].0, "multimodal-embedding");
    }

    #[test]
    fn appends_new_model_with_all_fields() {
        let mut cfg = cfg();
        write_model_entry(
            &mut cfg,
            None,
            "bailian",
            "text-embedding-v4",
            ModelPayload {
                caps: &["text-embedding".to_string()],
                spec: (Some(8192), None, Some(8192)),
                efforts: &[],
                param: None,
            },
        )
        .expect("新增应成功");
        let m = entry(&cfg, "bailian", "text-embedding-v4");
        assert_eq!(m["capabilities"], serde_json::json!(["text-embedding"]));
        assert_eq!(m["context_length"], serde_json::json!(8192));
        assert_eq!(m["max_input_tokens"], serde_json::json!(8192));
        assert!(m.get("max_output_tokens").is_none(), "没传就不写该字段");
        assert!(m.get("reasoning_efforts").is_none());
    }

    #[test]
    fn updates_in_place_and_keeps_other_fields() {
        let mut cfg = cfg();
        let target = ("deepseek".to_string(), "deepseek-flash".to_string());
        write_model_entry(
            &mut cfg,
            Some(&target),
            "deepseek",
            "deepseek-flash",
            ModelPayload {
                caps: &["chat".to_string(), "vision".to_string()],
                spec: (Some(1_000_000), Some(32_000), None),
                efforts: &["low".to_string(), "high".to_string()],
                param: Some("reasoning_effort"),
            },
        )
        .expect("编辑应成功");
        let m = entry(&cfg, "deepseek", "deepseek-flash");
        assert_eq!(m["capabilities"], serde_json::json!(["chat", "vision"]));
        assert_eq!(m["max_output_tokens"], serde_json::json!(32000));
        assert_eq!(m["reasoning_efforts"], serde_json::json!(["low", "high"]));
        assert_eq!(m["thinking_param"], serde_json::json!("reasoning_effort"));
        // 只有一个条目，没被复制
        assert_eq!(
            cfg["models"]["providers"][0]["models"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn moves_model_to_another_provider() {
        let mut cfg = cfg();
        let target = ("deepseek".to_string(), "deepseek-flash".to_string());
        write_model_entry(
            &mut cfg,
            Some(&target),
            "bailian",
            "deepseek-flash",
            ModelPayload {
                caps: &["chat".to_string()],
                spec: (None, None, None),
                efforts: &[],
                param: None,
            },
        )
        .expect("换提供商应成功");
        assert_eq!(
            entry(&cfg, "deepseek", "deepseek-flash"),
            serde_json::Value::Null,
            "原提供商下不该留着"
        );
        assert_ne!(
            entry(&cfg, "bailian", "deepseek-flash"),
            serde_json::Value::Null,
            "新提供商下应有它"
        );
    }

    #[test]
    fn rejects_duplicate_name_in_target_provider() {
        let mut cfg = cfg();
        let err = write_model_entry(
            &mut cfg,
            None,
            "opencode",
            "gpt-4o",
            ModelPayload {
                caps: &["chat".to_string()],
                spec: (None, None, None),
                efforts: &[],
                param: None,
            },
        )
        .unwrap_err();
        assert!(err.contains("同名模型"), "{err}");
    }

    #[test]
    fn embedding_family_clears_llm_only_fields() {
        // 嵌入族保存时输出上限 / 思考档位传 None → 旧值必须被删掉（而不是留着）
        let mut cfg = cfg();
        write_model_entry(
            &mut cfg,
            None,
            "bailian",
            "text-embedding-v4",
            ModelPayload {
                caps: &["text-embedding".to_string()],
                spec: (Some(8192), None, Some(8192)),
                efforts: &[],
                param: None,
            },
        )
        .unwrap();
        let target = ("bailian".to_string(), "text-embedding-v4".to_string());
        write_model_entry(
            &mut cfg,
            Some(&target),
            "bailian",
            "text-embedding-v4",
            ModelPayload {
                caps: &["text-embedding".to_string()],
                spec: (Some(8192), None, Some(8192)),
                efforts: &[],
                param: None,
            },
        )
        .unwrap();
        let m = entry(&cfg, "bailian", "text-embedding-v4");
        assert!(m.get("max_output_tokens").is_none());
        assert!(m.get("reasoning_efforts").is_none());
        assert!(m.get("thinking_param").is_none());
    }
}
