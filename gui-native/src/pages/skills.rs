//! 技能页：已学习方法论技能的列表 + 使用统计 + L2 详情。
//!

use crate::*;
// 滚动扩展方法（.overflow_y_scrollbar()）来自这个 trait，必须 in scope
use gpui_kit::component::scroll::ScrollableElement as _;
// 显式导入：gpui 也导出 `View`（trait）与 `AppRef`，glob 会与我们的同名枚举/别名歧义
use crate::format::*;
use crate::theme::colors;
use crate::types::*;
use gpui_kit::assets::IconName;
use gpui_kit::component::input::Input;
use gpui_kit::component::text::TextView;

/// 把技能附件按**首段目录**分组（`references/a.md` → 组 `references`）。
///
/// 组顺序 = 首次出现顺序，与后端 `list_attachments` 的字典序一致（稳定，不随
/// 点击变化）。没有目录前缀的文件（如 `NOTES.md`）自成一组。
///
/// 抽成纯函数：渲染分支本身要处理"有没有目录前缀 / 空列表"，分组这块只有这一
/// 个职责，单独可测。
pub(crate) fn group_skill_files(files: &[SkillFileRow]) -> Vec<(String, Vec<&SkillFileRow>)> {
    let mut groups: Vec<(String, Vec<&SkillFileRow>)> = Vec::new();
    for f in files {
        let key = f.path.split('/').next().unwrap_or_default().to_string();
        match groups.iter_mut().find(|(name, _)| *name == key) {
            Some((_, items)) => items.push(f),
            None => groups.push((key, vec![f])),
        }
    }
    groups
}

/// 附件正文的渲染形态：`.md` 原样当 markdown，其余包进围栏代码块。
///
/// 不包会怎样：markdown 把源码里的单换行当**软换行**合并成一段——实测
/// `assets/starter/world/world.go`（4,919 字符）在右栏挤成一整块，行号、缩进、
/// 函数边界全部消失。围栏代码块保留所有换行并按等宽渲染。
///
/// 内容自带三反引号时（markdown 文档里常见）围栏加长到四个，避免提前闭合。
pub(crate) fn render_attachment_body(path: &str, content: &str) -> String {
    let ext = path.rsplit('.').next().unwrap_or_default();
    if ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown") {
        return content.to_string();
    }
    let fence = if content.contains("```") {
        "````"
    } else {
        "```"
    };
    format!("{fence}\n{content}\n{fence}")
}

impl ClientApp {
    /// 技能页：顶部采纳统计 + 左列表（搜索）+ 右详情（markdown 正文）。
    ///
    /// 与 Web 版 `SkillsPanel` 同口径：技能是方法论文档，只读；不做「运行」按钮
    /// （执行语义归工具面板与对话里的工具卡）。
    pub(crate) fn render_skills(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.skills_query.trim().to_lowercase();
        let visible: Vec<SkillRow> = self
            .skills
            .iter()
            .filter(|s| {
                query.is_empty()
                    || s.name.to_lowercase().contains(&query)
                    || s.description.to_lowercase().contains(&query)
            })
            .cloned()
            .collect();
        let selected = self
            .skills
            .iter()
            .find(|s| self.skills_selected.as_deref() == Some(s.id.as_str()))
            .cloned();

        // 顶部：累计调用 + 采纳排行（方法论技能无「执行成败」语义，只看频率）
        let mut stats_bar = div()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(rgb(colors::BORDER()))
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .flex_wrap();
        if self.skills_total_calls > 0 {
            stats_bar = stats_bar.child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child(format!(
                        "技能累计调用 {} 次",
                        group_thousands(self.skills_total_calls)
                    )),
            );
            let mut chips = div().flex().flex_row().items_center().gap_1().flex_wrap();
            for st in self.skill_stats.iter().take(8) {
                chips = chips.child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(colors::BORDER()))
                        .bg(rgb(colors::BG_SECONDARY()))
                        .text_size(px(10.))
                        .text_color(rgb(colors::TEXT_SECONDARY()))
                        .child(format!("{} {} 次", st.skill_id, st.total_calls)),
                );
            }
            stats_bar = stats_bar.child(chips);
        } else {
            stats_bar = stats_bar.child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child("暂无技能调用统计——智能体调用技能后，这里会展示采纳排行与平均耗时"),
            );
        }

        // 左：技能列表
        let mut list = div().flex_1().min_h_0().p_2().flex().flex_col().gap_1();
        if visible.is_empty() {
            list = list.child(
                div()
                    .py_8()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(
                        svg()
                            .path(IconName::Lightbulb.path())
                            .size(px(32.))
                            .text_color(rgb(colors::TEXT_TERTIARY())),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(if self.skills.is_empty() {
                                "暂无学习方法论技能"
                            } else {
                                "未找到匹配技能"
                            }),
                    ),
            );
        }
        for (ix, skill) in visible.iter().enumerate() {
            let is_sel = self.skills_selected.as_deref() == Some(skill.id.as_str());
            let id = skill.id.clone();
            let stat = self.skill_stats.iter().find(|s| s.skill_id == skill.id);
            let mut row = div()
                .id(("skill", ix))
                .w_full()
                .px_2()
                .py_2()
                .rounded_lg()
                .bg(rgb(if is_sel {
                    colors::BG_TERTIARY()
                } else {
                    colors::BG_SECONDARY()
                }))
                .cursor_pointer()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(rgb(if is_sel {
                            colors::ACCENT()
                        } else {
                            colors::TEXT_PRIMARY()
                        }))
                        .child(skill.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .overflow_hidden()
                        .child(ellipsis(&skill.description, 52)),
                );
            // 领域 + 附件数：领域是分组线索（前缀索引也按它分组），附件数告诉用户
            // 这个技能是光杆文档，还是带 references/scripts 的包（点进去才有文件树）
            let mut tags = div().flex().flex_row().items_center().gap_1();
            tags = tags.child(
                div()
                    .px_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(colors::BORDER()))
                    .text_size(px(9.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(skill.category.clone()),
            );
            if skill.files_count > 0 {
                tags = tags.child(
                    div()
                        .px_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(rgb(colors::BORDER()))
                        .text_size(px(9.))
                        .text_color(rgb(colors::SUCCESS()))
                        .child(format!("附件 {}", skill.files_count)),
                );
            }
            row = row.child(tags);
            if let Some(st) = stat.filter(|st| st.total_calls > 0) {
                let mut line = format!(
                    "调用 {} 次 · 均值 {}ms",
                    st.total_calls,
                    st.avg_time_ms.round() as u64
                );
                if st.total_calls > st.success_calls {
                    line.push_str(&format!(
                        " · 执行异常 {} 次",
                        st.total_calls - st.success_calls
                    ));
                }
                row = row.child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child(line),
                );
            }
            if let Some(t) = &skill.updated_at {
                row = row.child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child(format!("更新于 {}", short_stamp(t))),
                );
            }
            list = list.child(row.on_click(cx.listener(move |this, _, _, cx| {
                this.select_skill(id.clone(), cx);
            })));
        }

        // 右：详情
        let detail = match &selected {
            None => div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    svg()
                        .path(IconName::Lightbulb.path())
                        .size(px(40.))
                        .text_color(rgb(colors::TEXT_TERTIARY())),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child("选择一个技能查看详情"),
                )
                .into_any_element(),
            Some(skill) => {
                // 内容区显示什么：打开了附件就显示该附件正文，否则显示入口正文。
                // 两者都可能为空（加载中 / 失败），由下面的空态分支兜底。
                let open_file = self.skill_open_file.clone();
                // 附件的渲染形态按扩展名分流：`.md` 直接当 markdown，其余（源码 /
                // 配置 / 纯文本）包进围栏代码块。否则 markdown 会把源码的换行当成
                // 软换行合并——实测 `assets/starter/world/world.go` 的 4,919 字符
                // 挤成一整段，完全没法读。
                let raw = if open_file.is_some() {
                    self.skill_file_body.clone().unwrap_or_default()
                } else {
                    self.skill_content.clone().unwrap_or_default()
                };
                let content = match &open_file {
                    Some(path) if !raw.is_empty() => render_attachment_body(path, &raw),
                    _ => raw,
                };
                let archive_id = skill.id.clone();
                let mut chips = div().flex().flex_row().items_center().gap_2().flex_wrap();
                // 版本为空 = 没有版本信息（旧形态技能）→ 不画一个「v」空壳
                if !skill.version.is_empty() {
                    chips = chips.child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(colors::BORDER()))
                            .bg(rgb(colors::BG_SECONDARY()))
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(format!("v{}", skill.version)),
                    );
                }
                if let Some(t) = &skill.updated_at {
                    chips = chips.child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(format!("更新于 {}", short_stamp(t))),
                    );
                }
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px_4()
                            .py_3()
                            .border_b_1()
                            .border_color(rgb(colors::BORDER()))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(15.))
                                            .text_color(rgb(colors::TEXT_PRIMARY()))
                                            .child(skill.name.clone()),
                                    )
                                    .child(
                                        // 「归档」= 软删除（移到 skill/_archive/，可恢复）；
                                        // 二次确认走通用 Dialog 骨架，与删除会话/角色同一套。
                                        div()
                                            .id("skill-archive-btn")
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .border_1()
                                            .border_color(rgb(colors::BORDER()))
                                            .text_size(px(11.))
                                            .text_color(rgb(colors::ERROR()))
                                            .cursor_pointer()
                                            .child("归档")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.dialog = Some(Dialog::DeleteSkill {
                                                    id: archive_id.clone(),
                                                });
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(colors::TEXT_SECONDARY()))
                                    .child(skill.description.clone()),
                            )
                            .child(chips),
                    )
                    .child(if let Some(path) = open_file {
                        // 文件阅读态：一条返回入口正文的横条（面包屑 + 返回）
                        div()
                            .px_4()
                            .py_2()
                            .border_b_1()
                            .border_color(rgb(colors::BORDER()))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("skill-back-to-body")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .text_size(px(11.))
                                    .text_color(rgb(colors::TEXT_SECONDARY()))
                                    .border_1()
                                    .border_color(rgb(colors::BORDER()))
                                    .child("← 正文")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.skill_open_file = None;
                                        this.skill_file_body = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .overflow_hidden()
                                    .text_size(px(11.))
                                    .text_color(rgb(colors::TEXT_TERTIARY()))
                                    .child(path),
                            )
                            .into_any_element()
                    } else {
                        div().into_any_element()
                    })
                    .child(div().flex_1().min_h_0().p_4().child(if content.is_empty() {
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(
                                if self.skills_status.starts_with("加载技能详情失败")
                                    || self.skills_status.starts_with("正在加载")
                                {
                                    self.skills_status.clone()
                                } else {
                                    "该技能没有可查看的内容".to_string()
                                },
                            )
                            .into_any_element()
                    } else {
                        div()
                            .w_full()
                            .child(TextView::markdown(
                                ("skill-md", 0usize),
                                SharedString::from(content),
                            ))
                            .overflow_y_scrollbar()
                            .into_any_element()
                    }))
                    .into_any_element()
            }
        };

        // 三栏的中间栏：技能包文件树。只有真包（有附件）才出现——旧形态技能
        // （现网 81 个）树里只有一行 SKILL.md，多一条空栏纯属挤压正文。
        let tree_col = if self.skill_files.is_empty() {
            div().into_any_element()
        } else {
            let groups = group_skill_files(&self.skill_files);
            let mut rows = div().flex().flex_col().py_1();
            let mut ix = 0usize;
            for (group, items) in &groups {
                let nested = items.first().map(|f| f.path.contains('/')).unwrap_or(false);
                if nested {
                    rows = rows.child(
                        div()
                            .px_3()
                            .pt_2()
                            .pb_1()
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(format!("{group}/ · {}", items.len())),
                    );
                }
                for f in items {
                    let path = f.path.clone();
                    let label = if nested {
                        f.path
                            .split_once('/')
                            .map(|(_, rest)| rest.to_string())
                            .unwrap_or_else(|| f.path.clone())
                    } else {
                        f.path.clone()
                    };
                    let on = self.skill_open_file.as_deref() == Some(path.as_str());
                    let size = if f.size_bytes >= 1024 {
                        format!("{:.1}KB", f.size_bytes as f64 / 1024.0)
                    } else {
                        format!("{}B", f.size_bytes)
                    };
                    rows = rows.child(
                        div()
                            .id(("skill-file", ix))
                            .mx_1()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .bg(rgb(if on {
                                colors::BG_TERTIARY()
                            } else {
                                colors::BG_SECONDARY()
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .overflow_hidden()
                                    .text_size(px(11.))
                                    .text_color(rgb(if on {
                                        colors::ACCENT()
                                    } else {
                                        colors::TEXT_SECONDARY()
                                    }))
                                    .child(label),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(9.))
                                    .text_color(rgb(colors::TEXT_TERTIARY()))
                                    .child(size),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_skill_file(path.clone(), cx);
                            })),
                    );
                    ix += 1;
                }
            }
            div()
                .w(px(260.))
                .h_full()
                .flex()
                .flex_col()
                .border_r_1()
                .border_color(rgb(colors::BORDER()))
                .bg(rgb(colors::BG_SECONDARY()))
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(rgb(colors::BORDER()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgb(colors::TEXT_PRIMARY()))
                                .child("文件"),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgb(colors::TEXT_TERTIARY()))
                                .child(format!("{}", self.skill_files.len())),
                        ),
                )
                .child(rows.overflow_y_scrollbar())
                .into_any_element()
        };

        div().size_full().flex().flex_col().child(stats_bar).child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .child(
                    div()
                        .w(px(colors::LIST_WIDTH))
                        .h_full()
                        .flex()
                        .flex_col()
                        .border_r_1()
                        .border_color(rgb(colors::BORDER()))
                        .bg(rgb(colors::BG_SECONDARY()))
                        .child(
                            div()
                                .px_4()
                                .py_3()
                                .border_b_1()
                                .border_color(rgb(colors::BORDER()))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            svg()
                                                .path(IconName::Lightbulb.path())
                                                .size(px(16.))
                                                .text_color(rgb(colors::TEXT_SECONDARY())),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(15.))
                                                .text_color(rgb(colors::TEXT_PRIMARY()))
                                                .child("技能"),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(rgb(colors::TEXT_TERTIARY()))
                                        .child("自动学习方法论（GEPA 总结），只读查看"),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(rgb(colors::BORDER()))
                                        .bg(rgb(colors::BG_PRIMARY()))
                                        .px_2()
                                        .py_1()
                                        .child(Input::new(&self.skills_search).appearance(false)),
                                ),
                        )
                        .child(list.overflow_y_scrollbar()),
                )
                // 中间栏：文件树（无附件时是空元素，不占宽度 → 自动退化为两栏）
                .child(tree_col)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .child(detail),
                ),
        )
    }

    /// 加载学习方法论技能（`GET /skills` + `GET /skills/stats`）。
    ///
    /// 只保留 `category == "custom"`：其余类是内置能力（文件/命令/网络），
    /// 那些由工具面板覆盖（与 Web 版 `SkillsPanel` 同口径）。
    /// 统计失败不阻塞面板（只影响右上统计条与列表里的调用次数）。
    pub(crate) fn load_skills(&self, cx: &mut Context<Self>) {
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let list_url = format!("http://{SERVER_HOST}:{port}/api/v1/skills");
            let stats_url = format!("http://{SERVER_HOST}:{port}/api/v1/skills/stats");
            let list_res = fetch_json(list_url).await;
            let stats_res = fetch_json(stats_url).await;

            let rows: Vec<SkillRow> = list_res
                .ok()
                .filter(|body| body.get("skills").is_some())
                .map(|body| {
                    body.get("skills")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default()
                })
                .unwrap_or_default()
                .iter()
                // 不再按 `category == "custom"` 过滤：`/skills` 本来就只返回 VFS 技能，
                // 而 `category` 现在承载**领域**（gamedev/general/…），再按 custom 过滤
                // 会把全部技能滤掉（列表空白）。
                .filter_map(|s| {
                    Some(SkillRow {
                        id: s.get("id")?.as_str()?.to_string(),
                        name: s
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        description: s
                            .get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        category: s
                            .get("category")
                            .and_then(|v| v.as_str())
                            .unwrap_or("general")
                            .to_string(),
                        version: s
                            .get("version")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        files_count: s.get("files_count").and_then(|v| v.as_u64()).unwrap_or(0)
                            as usize,
                        updated_at: s
                            .get("updated_at")
                            .and_then(|v| v.as_str())
                            .map(|v| v.to_string()),
                    })
                })
                .collect();

            let (stats, total_calls) = match stats_res {
                Ok(body) => {
                    let total = body
                        .get("total_calls")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let stats: Vec<SkillStatRow> = body
                        .get("skills")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|s| {
                                    Some(SkillStatRow {
                                        skill_id: s.get("skill_id")?.as_str()?.to_string(),
                                        total_calls: s
                                            .get("total_calls")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0),
                                        success_calls: s
                                            .get("success_calls")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0),
                                        avg_time_ms: s
                                            .get("avg_time_ms")
                                            .and_then(|v| v.as_f64())
                                            .unwrap_or(0.0),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    (stats, total)
                }
                Err(_) => (Vec::new(), 0),
            };

            let n = rows.len();
            let _ = this.update(cx, |this, cx| {
                this.skills = rows;
                this.skill_stats = stats;
                this.skills_total_calls = total_calls;
                this.skills_status = format!("{n} 个方法论技能");
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开技能包里的一个附件（`GET /skills/{id}/file?path=…`）。
    ///
    /// 只拉被点的那个文件（单个 references 可到 12KB），不预取同目录其它文件。
    /// 回包时校验「仍是最新请求」——用户可能连着点了两个文件，先发的那个慢回包
    /// 不能盖掉后点的内容。
    pub(crate) fn open_skill_file(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(skill_id) = self.skills_selected.clone() else {
            return;
        };
        // 点入口那一行 = 回正文态：入口文件就是右栏当前显示的正文，再走一遍
        // 「文件读取」只会让面包屑多一层同名文件、正文却是同一份。
        if path == tianyan::skills::SKILL_ENTRY_FILE {
            self.skill_open_file = None;
            self.skill_file_body = None;
            cx.notify();
            return;
        }
        self.skill_open_file = Some(path.clone());
        self.skill_file_body = None;
        self.skills_status = format!("正在加载 {path}…");
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!(
                "http://{SERVER_HOST}:{port}/api/v1/skills/{}/file?path={}",
                url_encode(&skill_id),
                url_encode(&path)
            );
            let res = fetch_json(url).await;
            let _ = this.update(cx, |this, cx| {
                if this.skill_open_file.as_deref() != Some(path.as_str()) {
                    return;
                }
                match res {
                    Ok(body) => {
                        this.skill_file_body = body
                            .get("content")
                            .and_then(|v| v.as_str())
                            .map(|v| v.to_string());
                        this.skills_status = "已加载附件".to_string();
                    }
                    Err(e) => {
                        this.skill_file_body = None;
                        this.skills_status = format!("加载附件失败：{e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 拉选中技能的完整 markdown 内容（`GET /skills/{id}`）。
    /// 选中一个技能并拉详情（**列表点击与自动化共用这一份**，ADR-052 D8）：
    /// 两条路径各写一遍，就会出现「点得到、自动化验不到」或反向的分叉。
    pub(crate) fn select_skill(&mut self, id: String, cx: &mut Context<Self>) {
        self.skills_selected = Some(id.clone());
        self.skill_content = None;
        // 换技能必须清掉上一个技能的附件态：否则会短暂显示"上一个技能的
        // references 列表 + 新技能标题"这种串台组合
        self.skill_files.clear();
        self.skill_open_file = None;
        self.skill_file_body = None;
        self.skills_status = "正在加载技能内容…".to_string();
        self.load_skill_detail(id, cx);
        cx.notify();
    }

    pub(crate) fn load_skill_detail(&self, id: String, cx: &mut Context<Self>) {
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!(
                "http://{SERVER_HOST}:{port}/api/v1/skills/{}",
                url_encode(&id)
            );
            let res = fetch_json(url).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(body) => {
                        this.skill_content = body
                            .get("content")
                            .and_then(|v| v.as_str())
                            .map(|v| v.to_string());
                        this.skill_files = body
                            .get("files")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|f| {
                                        Some(crate::types::SkillFileRow {
                                            path: f.get("path")?.as_str()?.to_string(),
                                            hint: f
                                                .get("hint")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or_default()
                                                .to_string(),
                                            size_bytes: f
                                                .get("size_bytes")
                                                .and_then(|v| v.as_u64())
                                                .unwrap_or(0)
                                                as usize,
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        this.skill_open_file = None;
                        this.skill_file_body = None;
                        this.skills_status = "已加载技能内容".to_string();
                    }
                    Err(e) => {
                        this.skill_content = None;
                        this.skills_status = format!("加载技能详情失败：{e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod skill_files_tests {
    // bin crate 的测试模块**不用** `use super::*`（见 gui-native/README.md 陷阱 22：
    // 会把整棵模块树与巨大泛型拉进 `#[test]` 宏展开，rustc 直接栈溢出）。
    use crate::pages::skills::{group_skill_files, render_attachment_body};
    use crate::types::SkillFileRow;

    fn f(path: &str, size: usize) -> SkillFileRow {
        SkillFileRow {
            path: path.to_string(),
            hint: String::new(),
            size_bytes: size,
        }
    }

    /// 按首段目录分组，组顺序 = 首次出现顺序（不随点击/排序变化）。
    #[test]
    fn groups_by_first_segment_in_first_appearance_order() {
        let files = vec![
            f("references/a.md", 10),
            f("scripts/b.py", 20),
            f("references/c.md", 30),
        ];
        let g = group_skill_files(&files);
        assert_eq!(g.len(), 2, "两个目录 → 两组");
        assert_eq!(g[0].0, "references");
        assert_eq!(g[0].1.len(), 2, "同目录文件归一组");
        assert_eq!(g[1].0, "scripts");
        assert_eq!(g[1].1[0].path, "scripts/b.py");
    }

    /// 无目录前缀的文件（如 `NOTES.md`）自成一组，标签就是文件名。
    #[test]
    fn loose_file_forms_its_own_group() {
        let files = vec![f("NOTES.md", 1), f("references/a.md", 2)];
        let g = group_skill_files(&files);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].0, "NOTES.md");
        assert!(!g[0].1[0].path.contains('/'), "无目录前缀 = 自成一组");
    }

    /// 非 markdown 附件要包进围栏代码块：不包的话 md 渲染器把源码的单换行当软换行
    /// 合并，4,919 字符的 `world.go` 会挤成一整段。
    #[test]
    fn non_markdown_attachment_is_fenced_and_keeps_newlines() {
        let src = "package world\n\nfunc A() {\n\treturn\n}\n";
        let body = render_attachment_body("assets/starter/world/world.go", src);
        assert!(body.starts_with("```\n"), "要以围栏开头: {body}");
        assert!(body.ends_with("\n```"), "要以围栏结尾: {body}");
        assert!(
            body.contains("package world\n\nfunc A() {\n\treturn\n}"),
            "换行与缩进必须原样保留: {body}"
        );
    }

    /// markdown 附件原样返回（它自己就是 markdown，再包一层会把标题变成代码）。
    #[test]
    fn markdown_attachment_is_returned_raw() {
        let md = "# 标题\n\n正文段落。\n";
        assert_eq!(render_attachment_body("references/a.md", md), md);
        assert_eq!(
            render_attachment_body("NOTES.MD", md),
            md,
            "扩展名大小写不敏感"
        );
    }

    /// 内容自带三反引号时围栏加长，避免提前闭合（markdown 文档里很常见）。
    #[test]
    fn fence_grows_when_content_has_triple_fence() {
        let src = "示例：\n```rust\nfn main() {}\n```\n";
        let body = render_attachment_body("scripts/a.txt", src);
        assert!(body.starts_with("````\n"), "围栏要加长: {body}");
        assert!(body.ends_with("\n````"), "结尾要匹配: {body}");
    }

    #[test]
    fn empty_stays_empty() {
        assert!(group_skill_files(&[]).is_empty());
    }
}
