//! 模态层：确认框、文件/目录选择器。
//!
//! 全部是 **GPUI 自绘覆盖层**（不是 OS 对话框）：OS 级模态框自动化端口既点不到也
//! 看不到（`/state` 里没有它的位置），自绘的才能被断言与驱动。
//!
//! 文件选择器现在只服务**知识导入**（多选 + 导入选中）。原「@ 引用单选」用途
//! 已于 2026-11 随输入框的三个按钮一起移除 —— 图片 / 文件一律走 Ctrl+V。

use crate::*;
// 滚动扩展方法（.overflow_y_scrollbar()）来自这个 trait，必须 in scope
use gpui_kit::component::scroll::ScrollableElement as _;
// 显式导入：gpui 也导出 `View`（trait）与 `AppRef`，glob 会与我们的同名枚举/别名歧义
use crate::theme::colors;
use crate::types::*;
use gpui_kit::assets::IconName;
use gpui_kit::component::input::Input;

/// 模态遮罩的**唯一构造入口**：整窗半透明底 + 内容居中（内容由调用方 `.child()` 挂上）。
///
/// `.occlude()` 是滚轮不穿透的唯一保证（机制见 `render_dialog` 的文档）。收敛成
/// 一个构造函数而不是在每处弹窗里重复那串 `absolute/size_full/bg`，是为了让
/// 「新增弹窗忘了 occlude」在结构上不可能发生。
pub(crate) fn modal_overlay() -> Div {
    div()
        .absolute()
        .top(px(0.))
        .left(px(0.))
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x000000a0))
        .occlude()
}

impl ClientApp {
    /// 打开「编辑后批准」弹窗（回填原命令）。
    ///
    /// 复用 `dialog_input`（与重命名同一个实体槽）：每次新建实体，因为
    /// `InputState` 没有公开的 `set_value` 可用来回填（同 `open_rename` 的理由）。
    pub(crate) fn open_edit_approval(
        &mut self,
        request_id: String,
        command: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prefill = command.clone();
        self.dialog_input = Some(cx.new(|cx| InputState::new(window, cx).default_value(prefill)));
        self.dialog = Some(Dialog::EditApproval { request_id });
        cx.notify();
    }

    /// 「编辑后批准」提交：读输入框内容当 `edited_command`，再按 `approve` 提交。
    pub(crate) fn confirm_edit_approval(&mut self, request_id: String, cx: &mut Context<Self>) {
        let edited = self
            .dialog_input
            .as_ref()
            .map(|i| i.read(cx).value().to_string())
            .unwrap_or_default();
        self.dialog = None;
        self.dialog_input = None;
        self.respond_approval(request_id, "approve", Some(edited), cx);
    }

    /// 关掉当前模态对话框（Esc / 点「取消」的唯一入口）。
    ///
    /// 收成一处而不是各按钮各写两行：对话框有两个**必须一起**清掉的字段
    /// （`dialog` 与 `dialog_input` 实体，后者残留会让下次重命名沿用旧文本）。
    /// Esc 关闭走同一条路，于是「按 Esc」与「点取消」不可能清出两种状态。
    pub(crate) fn close_dialog(&mut self, cx: &mut Context<Self>) {
        if self.dialog.is_none() && self.dialog_input.is_none() {
            return;
        }
        self.dialog = None;
        self.dialog_input = None;
        cx.notify();
    }

    /// 模态对话框覆盖层（删除确认 / 重命名）：整窗半透明遮罩 + 居中卡片。
    ///
    /// 自绘而不接组件库 `Dialog`：只有两种形态，自绘更可控（遮罩色、按钮危险色
    /// 都能直接对齐深色主题），也避免为弹窗引入一套焦点/Popover 语义。
    ///
    /// **遮罩层必须 `.occlude()`**（文件选择、目录选择两处同样）：gpui 的滚轮分发
    /// 不是 DOM 那种「冒泡 + stopPropagation」，而是**命中链全员响应**——
    /// `Window::hit_test` 把所有几何上包含鼠标的 hitbox 都收进 `HitboxTest.ids`，
    /// 仅在遇到 `HitboxBehavior::BlockMouse` 时截断；而滚动容器（`List` 与
    /// `overflow_y_scroll` 的 div）的判据一律是 `hitbox.should_handle_scroll()`，
    /// 其实现就是 `ids.contains(&self)`（**整个 ids**，不是 hover 前缀）。
    /// 遮罩层只有 `bg` 时根本不产生 hitbox（行为 `Normal`），于是弹窗里的列表滚一下，
    /// 背后页面的列表也在 ids 里各自滚一遍（实测：工作目录选择器滚动时，
    /// 背后会话消息跟着滚）。`block_mouse_except_scroll()` 不能替代——它恰好
    /// **保留**滚动穿透，正是本 bug 的等价物。
    pub(crate) fn render_dialog(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(dialog) = self.dialog.clone() else {
            return div().into_any_element();
        };
        // 目录选择器是「列表 + 逐级导航」的独立形态，不走下面那条卡片骨架
        if let Dialog::WorkspacePicker { target } = dialog {
            return self.render_workspace_picker_dialog(target, cx);
        }
        // 文件选择弹窗同理：列表 + 导航 + 选中动作，独立形态
        if let Dialog::FilePicker = dialog {
            return self.render_file_picker_dialog(cx);
        }
        let (heading, message, confirm_label, danger) = match &dialog {
            Dialog::DeleteSession { title, .. } => (
                "删除会话".to_string(),
                Some(format!(
                    "确定删除会话「{title}」吗？此操作不可恢复。\
                     若只是不想让它留在列表里，用行内的归档按钮即可（数据保留，可找回）。"
                )),
                "删除".to_string(),
                true,
            ),
            Dialog::RenameSession { .. } => {
                ("重命名会话".to_string(), None, "保存".to_string(), false)
            }
            // 目录选择器是独立形态（列表 + 导航），在 `render_dialog` 开头就被分流，
            // 走不到这里；给个兜底以免新增变体时漏配
            Dialog::WorkspacePicker { .. } => {
                ("选择目录".to_string(), None, "选择".to_string(), false)
            }
            // 文件选择弹窗在 `render_dialog` 开头就分流了，走不到这里
            Dialog::FilePicker => ("选择文件".to_string(), None, "确定".to_string(), false),
            Dialog::ResetRole { name } => (
                "回退内置种子".to_string(),
                Some(format!(
                    "将 {name} 回退到内置种子定义（学习演化结果会被覆盖）？"
                )),
                "回退".to_string(),
                true,
            ),
            Dialog::DeleteRole { name } => (
                "退役删除角色".to_string(),
                Some(format!("退役并删除角色 {name}（定义与会话一并删除）？")),
                "删除".to_string(),
                true,
            ),
            Dialog::DeleteSkill { id } => (
                "归档技能".to_string(),
                Some(format!(
                    "将技能 {id} 归档到 skill/_archive/（不再参与检索与上下文注入，内容保留可恢复）？"
                )),
                "归档".to_string(),
                true,
            ),
            Dialog::DeleteSchedTask { name, .. } => (
                "删除定时任务".to_string(),
                Some(format!(
                    "确定删除定时任务「{name}」吗？此操作不可恢复，任务的指令原文与调度配置都会丢弃。"
                )),
                "删除".to_string(),
                true,
            ),
            Dialog::RollbackMessage { preview, .. } => (
                "回退到此处".to_string(),
                Some(format!(
                    "将删除「{preview}」这条消息及其之后的全部内容（含工作区文件回退），不可恢复。"
                )),
                "回退".to_string(),
                true,
            ),
            Dialog::EditApproval { .. } => (
                "编辑后批准".to_string(),
                // 后端语义必须说清：编辑值只记审计与通知，实际执行仍按原命令
                Some(
                    "改写后的命令会记入审批审计与通知，但**实际执行仍由智能体按原命令发起**。"
                        .to_string(),
                ),
                "批准".to_string(),
                false,
            ),
            Dialog::DataDirMigrate { target } => (
                "搬迁数据目录".to_string(),
                Some(format!(
                    "把当前数据目录的全部内容复制到 {target}（复制 → 校验 → 改配置 → 删源，\
                     任一步失败自动回滚、源目录不动）。开始后服务会先停止，\
                     需要**关闭并重新打开客户端**才能完成。"
                )),
                "开始搬迁".to_string(),
                true,
            ),
            Dialog::VectorIndexChange { fields } => (
                "修改向量索引配置".to_string(),
                Some(format!(
                    "将修改：{}。这会立即影响检索 —— 换集合名等于换一套空索引\
                     （现有索引不再被使用，检索暂时为空）；改维度会触发表重建并\
                     **重新嵌入全部条目**（几分钟 + 嵌入费用）。确认要写入吗？",
                    fields.join("、")
                )),
                "仍然保存".to_string(),
                true,
            ),
        };
        let mut card = div()
            .w(px(420.))
            .rounded_xl()
            .border_1()
            .border_color(rgb(colors::BORDER()))
            .bg(rgb(colors::BG_SECONDARY()))
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_size(px(15.))
                    .text_color(rgb(colors::TEXT_PRIMARY()))
                    .child(heading),
            );
        if let Some(msg) = message {
            card = card.child(
                div()
                    .text_sm()
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child(msg),
            );
        }
        // 重命名用输入框（目录选择器是独立形态，走别的分支）
        // 需要输入框的两种弹窗：重命名会话 / 审批「编辑后批准」
        if let (Dialog::RenameSession { .. } | Dialog::EditApproval { .. }, Some(input)) =
            (&dialog, self.dialog_input.as_ref())
        {
            card = card.child(
                div()
                    .w_full()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(colors::BORDER()))
                    .bg(rgb(colors::BG_PRIMARY()))
                    .px_2()
                    .py_1()
                    .child(Input::new(input).appearance(false)),
            );
        }
        card = card.child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .justify_end()
                .gap_2()
                .child(
                    div()
                        .id("dlg-cancel")
                        .px_3()
                        .py_1()
                        .rounded_lg()
                        .cursor_pointer()
                        .text_sm()
                        .text_color(rgb(colors::TEXT_SECONDARY()))
                        .child("取消")
                        .on_click(cx.listener(|this, _, _, cx| this.close_dialog(cx))),
                )
                .child(
                    div()
                        .id("dlg-confirm")
                        .px_3()
                        .py_1()
                        .rounded_lg()
                        .cursor_pointer()
                        .text_sm()
                        .bg(rgb(if danger {
                            colors::ERROR()
                        } else {
                            colors::ACCENT()
                        }))
                        .text_color(rgb(0xffffff))
                        .child(confirm_label)
                        .on_click(
                            cx.listener(move |this, _, _, cx| match this.dialog.clone() {
                                Some(Dialog::DeleteSession { .. }) => this.confirm_delete(cx),
                                Some(Dialog::RenameSession { .. }) => this.submit_rename(cx),
                                Some(Dialog::WorkspacePicker { .. }) => {}
                                // 文件选择弹窗同样是独立形态（不走这条骨架）
                                Some(Dialog::FilePicker) => {}
                                Some(Dialog::ResetRole { name }) => {
                                    this.confirm_reset_role(name, cx)
                                }
                                Some(Dialog::DeleteRole { name }) => {
                                    this.confirm_delete_role(name, cx)
                                }
                                Some(Dialog::DeleteSkill { id }) => {
                                    this.confirm_delete_skill(id, cx)
                                }
                                Some(Dialog::DeleteSchedTask { id, .. }) => {
                                    this.delete_sched_task(id, cx)
                                }
                                Some(Dialog::RollbackMessage {
                                    session_id,
                                    message_id,
                                    text,
                                    ..
                                }) => this.confirm_rollback(session_id, message_id, text, cx),
                                Some(Dialog::EditApproval { request_id, .. }) => {
                                    this.confirm_edit_approval(request_id, cx)
                                }
                                Some(Dialog::DataDirMigrate { target }) => {
                                    this.migrate_data_dir(target, cx)
                                }
                                Some(Dialog::VectorIndexChange { .. }) => {
                                    this.confirm_vector_index_change(cx)
                                }
                                None => {}
                            }),
                        ),
                ),
        );
        modal_overlay().child(card).into_any_element()
    }

    /// 角色操作栏：回退内置种子 / 退役删除（都走确认弹窗）。
    ///
    /// 「回退」在 `builtin && version == 1` 时禁用 —— 内置种子本来就是 v1，
    /// 没有可回退的内容（Web 版同口径）。
    /// 目录选择器弹窗：当前路径 + 逐级浏览 + 「选择此目录」。
    ///
    /// 浏览根（盘符列表）不允许直接选中 —— 后端要求的是具体目录。
    /// 文件选择弹窗（**GPUI 自绘**，不是 OS 对话框）：点目录进入、点文件勾选。
    ///
    /// 形态与 workspace 目录选择器一致（遮罩 + 居中卡片 + 列表），因为它们是同一类
    /// 任务（在文件系统里定位）。弹窗而不是平铺：导入 tab 的主任务只有「选文件 +
    /// 导入」，把一张常驻的文件列表铺在页面上会把主次关系拉平。
    /// 文件选择弹窗（知识导入）。
    pub(crate) fn render_file_picker_dialog(&self, cx: &mut Context<Self>) -> AnyElement {
        // 列表：上级目录 → 子目录 → 文件
        let mut list = div().flex().flex_col().gap_1().w_full();
        if !self.kb_browse_dir.is_empty() && self.kb_browse_dir != "浏览根" {
            let parent = std::path::Path::new(&self.kb_browse_dir)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            list = list.child(
                div()
                    .id("kbp-up")
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child(
                        svg()
                            .path(IconName::CornerLeftUp.path())
                            .size(px(12.))
                            .text_color(rgb(colors::TEXT_TERTIARY())),
                    )
                    .child("上级目录")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.load_kb_browse(parent.clone(), cx);
                    })),
            );
        }
        if self.kb_browse_entries.is_empty() {
            list = list.child(
                div()
                    .py_6()
                    .w_full()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(if self.kb_browse_status.is_empty() {
                        "（空目录）"
                    } else {
                        "（空目录或读取中）"
                    }),
            );
        }
        // 遇到第一个文件时插一个「文件」分隔标题：目录总在前，没有分隔时
        // 用户看不出「下面还有文件」（截图里第一屏全是目录就是这个感受）。
        let q = self.kb_pick_query.trim().to_lowercase();
        let mut files_label_drawn = false;
        for (ix, e) in self.kb_browse_entries.iter().enumerate() {
            // 默认隐藏点开头的条目：项目根目录动辄十几个 `.git`/`.cargo`/`.vscode`，
            // 第一屏全被它们占满，真正要选的文件得滚好几屏（截图实测过）。
            if !self.kb_show_hidden && e.name.starts_with('.') {
                continue;
            }
            // 过滤词：只在「按名字」上匹配（选文件的场景里，路径信息没用）
            if !q.is_empty() && !e.name.to_lowercase().contains(&q) {
                continue;
            }
            if !e.is_dir && !files_label_drawn {
                files_label_drawn = true;
                list = list.child(
                    div()
                        .px_2()
                        .pt_2()
                        .pb_1()
                        .text_size(px(10.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child("文件"),
                );
            }
            let is_picked = self.kb_picked.iter().any(|p| p == &e.path);
            let dir = e.path.clone();
            let is_dir = e.is_dir;
            let picked_path = e.path.clone();
            let icon = if is_dir {
                IconName::Folder
            } else {
                IconName::File
            };
            let size_text = e.size.map(format_size).unwrap_or_default();
            list =
                list.child(
                    div()
                        .id(("kbp-item", ix))
                        .w_full()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(if is_picked {
                            colors::BG_TERTIARY()
                        } else {
                            colors::BG_SECONDARY()
                        }))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(svg().path(icon.path()).size(px(12.)).text_color(rgb(
                            if is_picked {
                                colors::ACCENT()
                            } else {
                                colors::TEXT_TERTIARY()
                            },
                        )))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .overflow_hidden()
                                .text_size(px(12.))
                                .text_color(rgb(if is_picked {
                                    colors::ACCENT()
                                } else {
                                    colors::TEXT_SECONDARY()
                                }))
                                .child(e.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgb(colors::TEXT_TERTIARY()))
                                .child(size_text),
                        )
                        .child(
                            // 目录不给勾选位（点它就是进入），文件给一个明确的勾选标记
                            div()
                                .w(px(16.))
                                .flex()
                                .justify_center()
                                .text_size(px(11.))
                                .text_color(rgb(if is_picked {
                                    colors::SUCCESS()
                                } else {
                                    colors::TEXT_TERTIARY()
                                }))
                                .child(if is_dir {
                                    ""
                                } else if is_picked {
                                    "✓"
                                } else {
                                    "○"
                                }),
                        )
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            if is_dir {
                                this.load_kb_browse(dir.clone(), cx);
                            } else {
                                this.toggle_kb_pick(picked_path.clone());
                                cx.notify();
                            }
                        })),
                );
        }

        let card =
            div()
                .w(px(680.))
                .max_h(px(620.))
                .rounded_xl()
                .border_1()
                .border_color(rgb(colors::BORDER()))
                .bg(rgb(colors::BG_SECONDARY()))
                .flex()
                .flex_col()
                // 标题行
                .child(
                    div()
                        .px_4()
                        .py_3()
                        .border_b_1()
                        .border_color(rgb(colors::BORDER()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            svg()
                                .path(IconName::FolderOpen.path())
                                .size(px(16.))
                                .text_color(rgb(colors::TEXT_SECONDARY())),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(14.))
                                .text_color(rgb(colors::TEXT_PRIMARY()))
                                .child("选择要导入知识库的文件"),
                        )
                        .child(
                            div()
                                .id("kbp-close")
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .text_size(px(11.))
                                .text_color(rgb(colors::TEXT_TERTIARY()))
                                .child("✕")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dialog = None;
                                    cx.notify();
                                })),
                        ),
                )
                // 路径行
                .child(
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
                                .flex_1()
                                .min_w_0()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .overflow_hidden()
                                .text_size(px(11.))
                                .text_color(rgb(colors::TEXT_TERTIARY()))
                                .child(if self.kb_browse_dir.is_empty() {
                                    "浏览根".to_string()
                                } else {
                                    self.kb_browse_dir.clone()
                                }),
                        )
                        .child(
                            div()
                                .id("kbp-root")
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .text_size(px(11.))
                                .text_color(rgb(colors::ACCENT()))
                                .child("回到根")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.load_kb_browse(String::new(), cx)
                                })),
                        ),
                )
                // 隐藏项开关（默认隐藏，见列表循环里的过滤）
                .child(
                    div()
                        .px_4()
                        .pb_2()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(colors::BORDER()))
                                .bg(rgb(colors::BG_PRIMARY()))
                                .px_2()
                                .py_1()
                                .child(Input::new(&self.kb_pick_search).appearance(false)),
                        )
                        .child(
                            div()
                                .id("kbp-hidden")
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(if self.kb_show_hidden {
                                    colors::ACCENT()
                                } else {
                                    colors::BORDER()
                                }))
                                .cursor_pointer()
                                .text_size(px(10.))
                                .text_color(rgb(if self.kb_show_hidden {
                                    colors::ACCENT()
                                } else {
                                    colors::TEXT_TERTIARY()
                                }))
                                .child(if self.kb_show_hidden {
                                    "隐藏项：显示"
                                } else {
                                    "隐藏项：隐藏"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.kb_show_hidden = !this.kb_show_hidden;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgb(colors::TEXT_TERTIARY()))
                                .child(if self.kb_browse_status.is_empty() {
                                    String::new()
                                } else {
                                    self.kb_browse_status.clone()
                                }),
                        ),
                )
                // 列表（确定高度 + 自己滚动）
                .child(
                    div()
                        .h(px(400.))
                        .min_h_0()
                        .px_3()
                        .py_2()
                        .child(list.overflow_y_scrollbar()),
                )
                // 底部：已选 + 清空 / 取消 / 导入
                .child(
                    div()
                        .px_4()
                        .py_3()
                        .border_t_1()
                        .border_color(rgb(colors::BORDER()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .overflow_hidden()
                                .text_size(px(11.))
                                .text_color(rgb(colors::TEXT_TERTIARY()))
                                .child(if self.kb_picked.is_empty() {
                                    "点目录进入，点文件勾选".to_string()
                                } else {
                                    format!("已选 {} 个文件", self.kb_picked.len())
                                }),
                        )
                        .child(
                            div()
                                .id("kbp-clear")
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(colors::BORDER()))
                                .cursor_pointer()
                                .text_size(px(11.))
                                .text_color(rgb(colors::TEXT_SECONDARY()))
                                .child("清空")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.kb_picked.clear();
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("kbp-cancel")
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(colors::BORDER()))
                                .cursor_pointer()
                                .text_size(px(11.))
                                .text_color(rgb(colors::TEXT_SECONDARY()))
                                .child("取消")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dialog = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("kbp-confirm")
                                .px_4()
                                .py_2()
                                .rounded_md()
                                .bg(rgb(colors::ACCENT()))
                                .cursor_pointer()
                                .text_size(px(11.))
                                .text_color(rgb(colors::TEXT_PRIMARY()))
                                .child("导入选中")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.import_kb_picked(cx);
                                    this.dialog = None;
                                    cx.notify();
                                })),
                        ),
                );

        modal_overlay().child(card).into_any_element()
    }

    pub(crate) fn render_workspace_picker_dialog(
        &self,
        target: PickerTarget,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut list = div().flex().flex_col().gap_1().w_full();
        if let Some(parent) = self.picker_parent.clone() {
            list = list.child(
                div()
                    .id("picker-up")
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child(
                        svg()
                            .path(IconName::CornerLeftUp.path())
                            .size(px(12.))
                            .text_color(rgb(colors::TEXT_TERTIARY())),
                    )
                    .child("上级目录")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.load_picker_dirs(parent.clone(), cx);
                    })),
            );
        }
        for (ix, (name, path)) in self.picker_entries.iter().enumerate() {
            let path = path.clone();
            list = list.child(
                div()
                    .id(("picker-dir", ix))
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child(
                        svg()
                            .path(IconName::Folder.path())
                            .size(px(12.))
                            .text_color(rgb(colors::TEXT_TERTIARY())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .overflow_hidden()
                            .child(name.clone()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.load_picker_dirs(path.clone(), cx);
                    })),
            );
        }
        if self.picker_entries.is_empty() && self.picker_parent.is_none() {
            list = list.child(
                div()
                    .px_2()
                    .py_2()
                    .text_size(px(11.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(self.picker_status.clone()),
            );
        }

        let can_pick = !self.picker_current.is_empty() && self.picker_current != "浏览根";
        let pick_label = match target {
            PickerTarget::NewSession => "用它新建会话",
            PickerTarget::Session => "绑定到当前会话",
            PickerTarget::DataDir => "搬到这个目录",
        };
        // 「搬迁数据目录」用同一个浏览 UI，但要说清两件别处不存在的后果：
        // ① 这是**整库搬走**，不是「换个工作目录」；② 服务会先停，要重开客户端。
        let (heading, note) = match target {
            PickerTarget::DataDir => (
                "搬迁数据目录",
                Some(
                    "选中的目录必须为空或不存在。选定后会再确认一次：复制 → 校验 → \
                     改配置 → 删源，失败自动回滚（源目录不动）；服务会先停止，\
                     需要关闭并重新打开客户端才能完成。"
                        .to_string(),
                ),
            ),
            _ => ("选择工作目录", None),
        };

        modal_overlay()
            .child(
                div()
                    .w(px(560.))
                    .rounded_xl()
                    .border_1()
                    .border_color(rgb(colors::BORDER()))
                    .bg(rgb(colors::BG_SECONDARY()))
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .text_size(px(15.))
                            .text_color(rgb(colors::TEXT_PRIMARY()))
                            .child(heading),
                    )
                    .children(note.map(|n| {
                        div()
                            .text_size(px(10.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child(n)
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .overflow_hidden()
                                    .text_size(px(11.))
                                    .text_color(rgb(colors::TEXT_SECONDARY()))
                                    .child(self.picker_current.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(10.))
                                    .text_color(rgb(colors::TEXT_TERTIARY()))
                                    .child(self.picker_status.clone()),
                            ),
                    )
                    .child(
                        div()
                            // 必须给**确定高度**：`overflow_y_scrollbar()` 内部按父高布局，
                            // 父容器只有 `max_h` 时高度会塌成 0（实测列表区只留一条空白）。
                            .h(px(300.))
                            .min_h_0()
                            .rounded_lg()
                            .border_1()
                            .border_color(rgb(colors::BORDER()))
                            .bg(rgb(colors::BG_PRIMARY()))
                            .p_2()
                            .child(list.overflow_y_scrollbar()),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .child(
                                div()
                                    .id("picker-cancel")
                                    .px_3()
                                    .py_1()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .text_sm()
                                    .text_color(rgb(colors::TEXT_SECONDARY()))
                                    .child("取消")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dialog = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("picker-confirm")
                                    .px_3()
                                    .py_1()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .text_sm()
                                    .bg(rgb(if can_pick {
                                        colors::ACCENT()
                                    } else {
                                        colors::BG_TERTIARY()
                                    }))
                                    .text_color(rgb(if can_pick {
                                        0xffffff
                                    } else {
                                        colors::TEXT_TERTIARY()
                                    }))
                                    .child(pick_label)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if can_pick {
                                            this.confirm_workspace_picker(target, Some(window), cx);
                                        }
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// 打开目录选择器（先拉浏览根 = 盘符/家目录，再逐级进入）。
    ///
    /// 取代此前的「手输绝对路径」：路径打错不会有任何提示，浏览选择才是正常交互。
    pub(crate) fn open_workspace_picker(&mut self, target: PickerTarget, cx: &mut Context<Self>) {
        self.dialog = Some(Dialog::WorkspacePicker { target });
        self.picker_current.clear();
        self.picker_parent = None;
        self.picker_entries.clear();
        self.picker_status = "正在读取目录…".to_string();
        // 「新建会话」默认停在**当前会话的目录**：点 `+` → 直接确认就能建到同一个
        // 工作区（不想换的人少点两次），想换再往上/往下浏览。
        // 其它目标（数据目录搬迁 / 会话换目录）从浏览根开始 —— 那两处本来就该显式选。
        let start = if matches!(target, PickerTarget::NewSession) {
            // 首选：当前会话的工作目录（"点 `+` 直接确认就能建到同一个工作区"）
            let current_dir = self
                .sessions_data
                .iter()
                .find(|s| Some(s.id.as_str()) == self.current_session.as_deref())
                .map(|s| s.working_directory.clone())
                .filter(|d| !d.trim().is_empty());
            // 兜底：**基础工作目录**（`[agent] working_directory`）。这不是随手挑的
            // 一个"上次用过的目录"，而是执行侧同一个 fallback：会话未绑定目录时
            // `Session::working_directory(fallback)` 就用它跑命令/读写文件。选择器的
            // 默认值必须与执行侧同源，否则用户在这里看到的目录和实际执行目录不是一回事。
            //
            // 此前兜底是空串 → 选择器停在「浏览根」，而 `confirm_workspace_picker` 对
            // 浏览根**直接早退**（"请先进入一个目录"），表现为「点 `+` 没反应」（picker
            // 也不关）。**无工作区会话**与**空白新会话**都会踩到。
            current_dir
                .or_else(|| {
                    self.raw_config
                        .as_ref()
                        .and_then(|cfg| {
                            crate::pages::settings::fields::json_get(cfg, "agent.working_directory")
                        })
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default()
        } else {
            String::new()
        };
        self.load_picker_dirs(start, cx);
        cx.notify();
    }

    /// 拉某一级目录的子目录列表（`GET /workspace/dirs?path=`；空串 = 浏览根）。
    pub(crate) fn load_picker_dirs(&self, path: String, cx: &mut Context<Self>) {
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = if path.is_empty() {
                format!("http://{SERVER_HOST}:{port}/api/v1/workspace/dirs")
            } else {
                format!(
                    "http://{SERVER_HOST}:{port}/api/v1/workspace/dirs?path={}",
                    url_encode(&path)
                )
            };
            match fetch_json(url).await {
                Ok(body) => {
                    let current = body
                        .get("current")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let parent = body
                        .get("parent")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let entries: Vec<(String, String)> = body
                        .get("entries")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|e| {
                                    Some((
                                        e.get("name")?.as_str()?.to_string(),
                                        e.get("path")?.as_str()?.to_string(),
                                    ))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let n = entries.len();
                    let _ = this.update(cx, |this, cx| {
                        this.picker_current = current;
                        this.picker_parent = parent;
                        this.picker_entries = entries;
                        this.picker_status = format!("{n} 个子目录");
                        cx.notify();
                    });
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.picker_status = format!("读取目录失败：{e}");
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// 目录选择器「选这个目录」：按目标分派（新会话待绑定 / 绑定当前会话）。
    pub(crate) fn confirm_workspace_picker(
        &mut self,
        target: PickerTarget,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        // 浏览根（未进入任何盘符）时不可选
        if self.picker_current.is_empty() || self.picker_current == "浏览根" {
            self.picker_status = "请先进入一个目录".to_string();
            cx.notify();
            return;
        }
        let path = self.picker_current.clone();
        self.dialog = None;
        match target {
            // 选中 ≠ 生效：整库搬迁不可撤销，先弹确认框再动（见 `Dialog::DataDirMigrate`）
            PickerTarget::DataDir => {
                self.dialog = Some(Dialog::DataDirMigrate { target: path });
                cx.notify();
            }
            PickerTarget::NewSession => {
                // **顺序是语义**：先 `start_new_session`（它会把待绑定目录重置为
                // 默认工作区），再设本次选中的目录——谁后写谁生效。
                //
                // 修复前是反的（先设值再 start），而当时 `new_session_workspace`
                // 还在视图快照里，start 内部的 park 把它搬进旧会话快照、restore
                // 又覆盖成 None（无快照时走 `reset_view_state` 同样清空）——
                // 用户选的目录当场丢失，新会话落到默认工作区。
                self.start_new_session(window, cx);
                self.new_session_workspace = Some(path.clone());
                self.set_status(format!("新会话将绑定目录：{path}"));
                cx.notify();
            }
            PickerTarget::Session => {
                let Some(sid) = self.current_session.clone() else {
                    self.data_mut().ws_status = "没有活动会话，无法绑定目录".to_string();
                    cx.notify();
                    return;
                };
                let port = self.port;
                cx.spawn(async move |this, cx| {
                    let url =
                        format!("http://{SERVER_HOST}:{port}/api/v1/sessions/{sid}/workspace");
                    match put_json(url, serde_json::json!({ "working_directory": path })).await {
                        Ok(_) => {
                            let _ = this.update(cx, |this, cx| {
                                if let Some(s) = this.sessions_data.iter_mut().find(|s| s.id == sid)
                                {
                                    s.working_directory = path.clone();
                                }
                                this.rebuild_session_rows(cx);
                                // 目录变了：文件页缓存作废并重新拉树。
                                // ⚠️ 只对**当前会话**动视图 —— 请求期间切走了，那份缓存
                                // 属于那个会话（在它的快照里）：只作废它，别把当前会话的
                                // 文件页清空重拉（那是同类串台：用户在新会话里看到文件页
                                // 莫名清空，然后填上另一个会话的目录树）。
                                if this.current_session.as_deref() != Some(sid.as_str()) {
                                    this.invalidate_session_workspace(&sid);
                                    cx.notify();
                                    return;
                                }
                                this.data_mut().ws_root.clear();
                                this.data_mut().ws_entries.clear();
                                this.data_mut().ws_file = None;
                                this.data_mut().ws_path.clear();
                                this.load_workspace_tree(String::new(), cx);
                                cx.notify();
                            });
                        }
                        Err(e) => {
                            let _ = this.update(cx, |this, cx| {
                                this.data_mut().ws_status = format!("绑定目录失败：{e}");
                                cx.notify();
                            });
                        }
                    }
                })
                .detach();
            }
        }
    }

    /// 加载子智能体列表（`GET /roles`）。
    /// 加载审批页（`GET /approval/status`：工作流配置 + 待处理 + 审计）。
    ///
    /// 同时刷一次待审批列表（`load_approvals`）—— 那个走的是同一份
    /// `pending_approvals`，两个入口（对话横幅 / 审批页）必须看到同一批数据。
    /// 打开文件选择弹窗：默认定位到「当前会话的工作目录」→「用户主目录」。
    ///
    /// 直接落在盘符根是很糟的默认值 —— 一屏全是 `hiberfil.sys` / `pagefile.sys`
    /// 这类系统文件，既找不到东西也说明不了从哪开始找。
    pub(crate) fn open_kb_picker(&mut self, cx: &mut Context<Self>) {
        self.open_file_picker(cx);
    }

    /// 打开文件选择弹窗（知识导入 / @ 引用共用一套浏览 UI）。
    pub(crate) fn open_file_picker(&mut self, cx: &mut Context<Self>) {
        self.dialog = Some(Dialog::FilePicker);
        self.kb_picked.clear();
        let start = self.kb_picker_start_dir();
        self.load_kb_browse(start, cx);
        cx.notify();
    }

    /// 文件选择弹窗的起始目录。
    pub(crate) fn kb_picker_start_dir(&self) -> String {
        if let Some(sid) = &self.current_session {
            if let Some(s) = self.sessions_data.iter().find(|s| &s.id == sid) {
                if !s.working_directory.is_empty() {
                    return s.working_directory.clone();
                }
            }
        }
        std::env::var("USERPROFILE").unwrap_or_default()
    }

    /// 文件选择弹窗的数据源：列某一级（目录 + 文件，`include_files=true`）。
    ///
    /// 走 `/workspace/dirs` 而不是新接口：同一个目录遍历，只是多一个开关
    /// （目录选择器仍只要目录）。空路径 = 浏览根（盘符列表）。
    pub(crate) fn load_kb_browse(&self, path: String, cx: &mut Context<Self>) {
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let mut url =
                format!("http://{SERVER_HOST}:{port}/api/v1/workspace/dirs?include_files=true");
            if !path.is_empty() {
                url.push_str(&format!("&path={}", url_encode(&path)));
            }
            match fetch_json(url).await {
                Ok(body) => {
                    let current = body
                        .get("current")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let rows: Vec<KbBrowseEntry> = body
                        .get("entries")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|e| {
                                    Some(KbBrowseEntry {
                                        name: e.get("name")?.as_str()?.to_string(),
                                        path: e.get("path")?.as_str()?.to_string(),
                                        is_dir: e
                                            .get("is_dir")
                                            .and_then(|v| v.as_bool())
                                            .unwrap_or(false),
                                        size: e.get("size").and_then(|v| v.as_u64()),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let n = rows.len();
                    let _ = this.update(cx, |this, cx| {
                        this.kb_browse_dir = current;
                        this.kb_browse_entries = rows;
                        this.kb_browse_status = format!("{n} 项");
                        cx.notify();
                    });
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.kb_browse_status = format!("读取目录失败：{e}");
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// 勾选 / 取消勾选一个文件（目录不参与勾选，点它只是进入）。
    pub(crate) fn toggle_kb_pick(&mut self, path: String) {
        if let Some(pos) = self.kb_picked.iter().position(|p| p == &path) {
            self.kb_picked.remove(pos);
        } else {
            self.kb_picked.push(path);
        }
    }

    /// 导入已勾选的文件（浏览器路径与「按路径导入」共用 [`ClientApp::kb_ingest_paths`]）。
    pub(crate) fn import_kb_picked(&mut self, cx: &mut Context<Self>) {
        if self.kb_picked.is_empty() {
            self.kb_status = "还没勾选文件".to_string();
            cx.notify();
            return;
        }
        let paths: Vec<std::path::PathBuf> = self
            .kb_picked
            .iter()
            .map(std::path::PathBuf::from)
            .collect();
        let category = self.kb_ingest_category.read(cx).value().trim().to_string();
        self.kb_ingest_paths(paths, category, cx);
    }

    /// 回退内置种子（`POST /roles/{name}/reset`）：成功后刷新列表 / 统计 / 详情。
    ///
    /// 服务端语义是「下次会话边界生效」——已在跑的会话仍用旧定义，所以提示里
    /// 明说这一点，避免用户以为立刻变了。
    pub(crate) fn confirm_reset_role(&mut self, name: String, cx: &mut Context<Self>) {
        self.dialog = None;
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/roles/{name}/reset");
            match post_json(url, serde_json::json!({})).await {
                Ok(_) => {
                    let _ = this.update(cx, |this, cx| {
                        this.roles_action_msg =
                            Some("已回退内置种子（下次会话边界生效）".to_string());
                        this.load_roles(cx);
                        this.load_roles_stats(cx);
                        this.load_role_detail(name.clone(), cx);
                        cx.notify();
                    });
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.roles_action_msg = Some(format!("操作失败：{e}"));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// 退役删除角色（`DELETE /roles/{name}`）：成功后清空选中并刷新列表。
    pub(crate) fn confirm_delete_role(&mut self, name: String, cx: &mut Context<Self>) {
        self.dialog = None;
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/roles/{name}");
            match delete_json(url).await {
                Ok(()) => {
                    let _ = this.update(cx, |this, cx| {
                        this.roles_action_msg = Some("角色已退役删除".to_string());
                        if this.roles_selected.as_deref() == Some(name.as_str()) {
                            this.roles_selected = None;
                            this.role_detail = None;
                        }
                        this.load_roles(cx);
                        this.load_roles_stats(cx);
                        cx.notify();
                    });
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.roles_action_msg = Some(format!("操作失败：{e}"));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// 归档技能（`DELETE /skills/{id}`：软删除到 `skill/_archive/`，内容保留可恢复）。
    ///
    /// 归档后后端 `system_paths` 会把它排除在列表/检索/上下文前缀之外，所以这里
    /// 除了刷新列表，还要清掉选中项与已加载正文——否则详情区会继续显示一个
    /// 已经不在列表里的技能。
    pub(crate) fn confirm_delete_skill(&mut self, id: String, cx: &mut Context<Self>) {
        self.dialog = None;
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/skills/{id}");
            match delete_json(url).await {
                Ok(()) => {
                    let _ = this.update(cx, |this, cx| {
                        this.skills_status = "技能已归档（skill/_archive/ 下可恢复）".to_string();
                        if this.skills_selected.as_deref() == Some(id.as_str()) {
                            this.skills_selected = None;
                            this.skill_content = None;
                        }
                        this.load_skills(cx);
                        cx.notify();
                    });
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.skills_status = format!("归档失败：{e}");
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }
}
