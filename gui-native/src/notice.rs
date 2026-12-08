//! 后台事件通知（`[后台命令完成]` 等 system 注入消息）的**解析与渲染**。
//!
//! # 为什么单独一条渲染路径
//!
//! 会话里会注入 system 消息：`[后台命令完成] …` / `[后台命令失败] …` /
//! `[后台命令已取消] …` / `[后台服务就绪|未就绪] …` / `[后台任务…] …`
//! （文本由 `core/src/agent/background.rs` 的 notifier 生成）。
//!
//! 它们以前按普通 Markdown 正文渲染 —— **单个换行会被 Markdown 吞掉**，
//! 于是 4KB 终端尾部挤成一整段连续文字，和上方的工具卡抢视觉权重
//! （用户实测反馈：「完全平铺、影响观感」；截图现场见 CHANGELOG 1.3.x 修复条）。
//!
//! # 形态（用户选定 N1 + N4）
//!
//! - **收起 = 一行**：状态图标 + 事件名 + 等宽对象 + 任务号 + 「还有 N 个进行中」；
//! - **展开**：命令原文 + **尾部 6 行直出**（后台命令的结论几乎都在尾部，
//!   所以不点开也能判断成功/失败），其余收进「全部 N 行」（再点一次才全量，
//!   限高 320px 滚动）。
//!
//! # 识别口径不复制字符串
//!
//! 前缀来自核心的 [`tianyan::agent::background::EVENT_NOTICE_PREFIXES`]
//! （通知生成与识别同源，T1-23 的单一事实来源）。前端只补一条
//! 「role 必须是 system」的判据（`is_event_notice` 吃的是核心的
//! `StructuredMessage`，前端手里只有投影后的 `MsgRow`，类型不同）。

use crate::theme::colors;
use crate::*;
use gpui_kit::assets::IconName;
use gpui_kit::component::scroll::ScrollableElement as _;

/// 通知来自哪一类后台对象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeKind {
    /// `[后台命令…]`：终端命令（有输出尾部与退出码）
    Command,
    /// `[后台任务…]`：委托给子智能体的任务（有结果路径/摘要，无终端尾部）
    Task,
    /// `[后台服务…]`：长驻服务的就绪探测结论
    Service,
    /// 其它以三个前缀开头、但后缀未识别的通知（形态退化为纯文本一行）
    Other,
}

/// 通知表达的状态（决定图标与状态色）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeState {
    /// 完成 / 就绪
    Done,
    /// 失败 / 未就绪（就绪探测超时也算）
    Failed,
    /// 已取消（用户停止 / 回退 / 智能体主动取消）—— **不是失败**
    Cancelled,
}

/// 一条事件通知的解析结果（纯数据，渲染只读它）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventNotice {
    /// 原始事件名（第一行 `[…]` 内的文本，如「后台命令完成」）
    pub(crate) label: String,
    pub(crate) kind: NoticeKind,
    pub(crate) state: NoticeState,
    /// 命令原文或任务描述（通知生成时已截断到 120 字符）
    pub(crate) object: String,
    /// `cmd_291` / `bt_9f3c`（历史数据可能为空）
    pub(crate) task_id: String,
    /// 仅命令类：非 0 退出码（0 在原文里是省略的）
    pub(crate) exit_code: Option<i32>,
    /// 仅服务类：就绪说明（`端口 8765 已监听` / `就绪探测超时…`）
    pub(crate) note: String,
    /// 终端输出尾部（原文字节上限 4KB；空表示命令没有输出）
    pub(crate) tail: String,
    /// 完整输出所在日志文件
    pub(crate) log_path: Option<String>,
    /// 委托任务的「结果：…」「摘要：…」行
    pub(crate) detail: Vec<String>,
    /// 「该会话还有 N 个后台命令进行中」
    pub(crate) remaining: usize,
    /// 「该会话的所有后台命令均已完成」
    pub(crate) all_done: bool,
    /// 取消说明（原文要求模型「勿重试」的那句；对用户只作为附注）
    pub(crate) cancel_note: Option<String>,
}

/// 展开态里「直出尾部」的行数（N4：后台命令的结论几乎都在尾部）。
const TAIL_PREVIEW_LINES: usize = 6;
/// 展开「全部 N 行」时的限高（超出滚动，与压缩点摘要同一档）。
const TAIL_ALL_MAX_H: f32 = 320.0;

/// 正文是否以事件通知前缀开头（前缀表来自核心，见模块注释）。
pub(crate) fn has_notice_prefix(text: &str) -> bool {
    let head = text.trim_start();
    tianyan::agent::background::EVENT_NOTICE_PREFIXES
        .iter()
        .any(|prefix| head.starts_with(prefix))
}

/// 解析一条事件通知；不是事件通知时返回 `None`（走普通消息渲染）。
///
/// 纯函数（无 IO、无全局态）：解析口径的回归靠单测钉住，见模块底部
/// `notice_tests`。原文形态由 `build_command_notification_text` /
/// `build_task_notification_text` / `on_command_ready` 三处生成。
pub(crate) fn parse_event_notice(role: &str, text: &str) -> Option<EventNotice> {
    // 判据的第一半：注入消息的角色恒为 system（用户/助手正文里即便出现
    // `[后台命令完成]` 字样，也只是文字，不该被吸进事件行）。
    if role != "system" || !has_notice_prefix(text) {
        return None;
    }
    let mut lines = text.trim_start().lines();
    let first = lines.next()?.trim_end();
    // 第一行形如：`[后台命令完成] <对象>（<task_id>[，退出码 N]）[——<就绪说明>]`
    let close = first.find(']')?;
    let label = first.get(1..close)?.trim().to_string();
    let mut rest = first.get(close + 1..).unwrap_or("").trim();

    // 就绪说明在 `）——` 之后（全角括号 + 两个 em dash）
    let mut note = String::new();
    if let Some((head, tail)) = rest.split_once("）——") {
        note = tail.trim().to_string();
        // 把 `）` 补回去，下面按「最后一个全角左括号」切对象与 id
        rest = head;
    }
    let (object, inside) = match rest.rfind('（') {
        Some(open) => (
            rest.get(..open).unwrap_or("").trim().to_string(),
            rest.get(open + '（'.len_utf8()..)
                .unwrap_or("")
                .trim()
                .trim_end_matches('）')
                .trim()
                .to_string(),
        ),
        // 没有 id 括号（历史通知 / 手写文案）：整段当对象
        None => (
            rest.trim_end_matches('）').trim().to_string(),
            String::new(),
        ),
    };
    let (task_id, exit_code) = match inside.split_once('，') {
        Some((id, tail)) => (id.trim().to_string(), parse_exit_code(tail)),
        None => (inside, None),
    };

    let kind = if label.starts_with("后台命令") {
        NoticeKind::Command
    } else if label.starts_with("后台任务") {
        NoticeKind::Task
    } else if label.starts_with("后台服务") {
        NoticeKind::Service
    } else {
        NoticeKind::Other
    };
    let state = if label.ends_with("已取消") {
        NoticeState::Cancelled
    } else if label.ends_with("失败") || label.ends_with("未就绪") {
        NoticeState::Failed
    } else {
        // 完成 / 就绪 / 结束 都按「正常结束」画（绿色）
        NoticeState::Done
    };

    let mut tail: Vec<&str> = Vec::new();
    let mut in_tail = false;
    let mut log_path = None;
    let mut detail: Vec<String> = Vec::new();
    let mut remaining = 0usize;
    let mut all_done = false;
    let mut cancel_note = None;

    for raw in lines {
        let line = raw.trim_end();
        if line.starts_with("输出尾部") {
            in_tail = true;
            continue;
        }
        if in_tail {
            // 尾部到此结束的行：日志路径、汇总提示、取消说明、委托结果
            if is_tail_boundary(line) {
                in_tail = false;
            } else {
                tail.push(line);
                continue;
            }
        }
        if let Some(rest) = line.strip_prefix("日志：") {
            let path = rest.trim_end_matches("（完整输出）").trim();
            if !path.is_empty() {
                log_path = Some(path.to_string());
            }
        } else if line.starts_with("结果：") || line.starts_with("摘要：") {
            detail.push(line.to_string());
        } else if line.contains("该会话还有") && line.contains("进行中") {
            remaining = first_number(line).unwrap_or(0);
        } else if line.contains("该会话的所有后台") {
            all_done = true;
        } else if line.starts_with("该命令已") || line.starts_with("该任务已") {
            cancel_note = Some(line.to_string());
        }
    }

    Some(EventNotice {
        label,
        kind,
        state,
        object,
        task_id,
        exit_code,
        note,
        tail: tail.join("\n"),
        log_path,
        detail,
        remaining,
        all_done,
        cancel_note,
    })
}

/// 尾部正文到此为止的判据（这些行属于通知的元信息，不属于命令输出）。
fn is_tail_boundary(line: &str) -> bool {
    line.starts_with("日志：")
        || line.starts_with("该会话")
        || line.starts_with("该命令")
        || line.starts_with("该任务")
        || line.starts_with("结果：")
        || line.starts_with("摘要：")
}

/// 从「，退出码 101」这类片段里取退出码。
fn parse_exit_code(segment: &str) -> Option<i32> {
    let idx = segment.find("退出码")?;
    let digits: String = segment[idx..]
        .chars()
        .skip_while(|c| !c.is_ascii_digit() && *c != '-')
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    digits.parse().ok()
}

/// 取文本里第一个数字（「该会话还有 2 个后台命令进行中」→ 2）。
fn first_number(text: &str) -> Option<usize> {
    let digits: String = text
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// 字节数 → 人读大小（12 B / 8.4 KB / 1.2 MB）。
pub(crate) fn human_bytes(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{:.1} MB", b / (KB * KB))
    }
}

/// 渲染一条事件通知（N1 单行事件行 + N4 尾部直出）。
///
/// 与工具卡同一套视觉语言（圆角、边框、13/12/11px 三级字号），但**不带卡片底**：
/// 它是消息流里的「事件」，不该再套一层容器与工具卡争层级（N2 被排除的原因）。
pub(crate) fn render_event_notice(
    mi: usize,
    notice: &EventNotice,
    expand: &ExpandRef,
    app: &AppRef,
) -> AnyElement {
    let key = format!("n:{mi}");
    let all_key = format!("na:{mi}");
    let (open, all_open) = {
        let state = expand.borrow();
        (
            state.notice.contains(&key),
            state.notice_all.contains(&all_key),
        )
    };

    let (status_icon, status_color) = match notice.state {
        NoticeState::Done => (Some(IconName::CircleCheck), colors::SUCCESS()),
        NoticeState::Failed => (Some(IconName::CircleX), colors::ERROR()),
        // 取消不是失败：用中性色 + 单独符号，避免与红色错误混读
        NoticeState::Cancelled => (None, colors::TEXT_TERTIARY()),
    };
    // 头部按**统一栅格**摆：chevron 槽 + 语义图标槽 + 名称 + 弹性对象 + 尾部。
    // 早先它把 chevron 与状态图标直接平铺，两个图标槽让文字比思考块 / 工具卡靠右
    // （用户截图里的"没对齐"之一）。栅格定义见 `msg::head_chevron`。
    let mut head = div()
        .id(("notice-head", mi))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(crate::msg::HEAD_GAP))
        .cursor_pointer()
        .child(crate::msg::head_chevron(open));
    head = match status_icon {
        Some(icon) => head.child(crate::msg::head_icon(icon, status_color)),
        None => head.child(crate::msg::head_icon_text("⊘", status_color)),
    };
    head = head
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(13.))
                .text_color(rgb(colors::TEXT_SECONDARY()))
                .child(notice.label.clone()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_nowrap()
                .text_ellipsis()
                .overflow_hidden()
                .text_size(px(12.))
                .font_family("Consolas")
                .text_color(rgb(colors::TEXT_SECONDARY()))
                .child(notice.object.clone()),
        );
    // 状态胶囊：非 0 退出码 / 就绪说明 / 取消标记
    if let Some(code) = notice.exit_code {
        head = head.child(
            div()
                .flex_shrink_0()
                .text_size(px(11.))
                .text_color(rgb(if code == 0 {
                    colors::TEXT_TERTIARY()
                } else {
                    colors::ERROR()
                }))
                .child(format!("退出码 {code}")),
        );
    }
    if !notice.note.is_empty() {
        head = head.child(
            div()
                .flex_shrink_0()
                .text_size(px(11.))
                .text_color(rgb(status_color))
                .child(notice.note.clone()),
        );
    }
    if !notice.task_id.is_empty() {
        head = head.child(
            div()
                .flex_shrink_0()
                .text_size(px(11.))
                .font_family("Consolas")
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child(notice.task_id.clone()),
        );
    }
    if notice.remaining > 0 {
        head = head.child(
            div()
                .flex_shrink_0()
                .text_size(px(11.))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child(format!("还有 {} 个进行中", notice.remaining)),
        );
    }
    let app_head = app.clone();
    let key_head = key.clone();
    let head = head.on_click(move |_, _, cx| {
        toggle_expand(&app_head, key_head.clone(), |s| &mut s.notice, cx);
    });

    // 外壳交给 `render_block_shell`：事件行、工具卡、思考块共用同一条皮肤 —
    // 改造前事件行自成一套（无底无框），与旁边有边框的工具卡互相衬得难看
    // （用户截图："三种可折叠块三种长相"）。
    //
    // 皮肤默认是 U1 扁平时仍**不加底色**，事件行继续融进消息流（N1 的形态）；
    // 换 U2/U3 时它跟着变成细边框 / 竖线轨道，与工具卡保持一致。
    let mut body_opt = None;
    if open {
        let mut body = div().flex().flex_col().gap_2();

        // ① 命令原文（服务/任务类把它当「对象」展示，命令类才有这一行）
        if notice.kind == NoticeKind::Command && !notice.object.is_empty() {
            body = body.child(
                div()
                    .rounded_md()
                    .bg(rgb(colors::BG_TERTIARY()))
                    .px_2()
                    .py_1()
                    .text_size(px(12.))
                    .font_family("Consolas")
                    .text_color(rgb(colors::TEXT_PRIMARY()))
                    .child(notice.object.clone()),
            );
        }

        // ② 尾部（N4：默认直出最后 6 行；全部行收在「全部 N 行」里）
        let tail_text = notice.tail.trim_end();
        if !tail_text.is_empty() {
            let lines: Vec<&str> = tail_text.lines().collect();
            let total = lines.len();
            let shown: &[&str] = if all_open || total <= TAIL_PREVIEW_LINES {
                &lines
            } else {
                &lines[total - TAIL_PREVIEW_LINES..]
            };
            let mut stack = div().flex().flex_col();
            for line in shown {
                stack = stack.child(
                    div()
                        .whitespace_normal()
                        .text_size(px(12.))
                        .font_family("Consolas")
                        .text_color(rgb(colors::TEXT_SECONDARY()))
                        .child((*line).to_string()),
                );
            }
            let tail_block = div()
                .rounded_md()
                .bg(rgb(colors::BG_TERTIARY()))
                .px_2()
                .py_1()
                .child(stack);
            body = body.child(if all_open && total > TAIL_PREVIEW_LINES {
                // 全量：外层给确定高度、内层滚动（与压缩点摘要同一条结论：
                // `max_h` 与 `overflow_y_scrollbar` 不能落在同一个元素上）
                div().h(px(TAIL_ALL_MAX_H)).min_h_0().child(
                    div()
                        .id(("notice-scroll", mi))
                        .overflow_y_scrollbar()
                        .child(tail_block),
                )
            } else {
                tail_block
            });

            // ③ 底部条：行数 / 大小 / 日志 / 展开全部
            let mut bar = div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .text_size(px(11.))
                .text_color(rgb(colors::TEXT_TERTIARY()));
            bar = bar.child(div().child(format!(
                "{} {} 行 · {}{}",
                if all_open { "全部" } else { "尾部" },
                if all_open { total } else { shown.len() },
                human_bytes(notice.tail.len()),
                if total > shown.len() {
                    format!("（共 {total} 行）")
                } else {
                    String::new()
                }
            )));
            bar = bar.child(div().flex_1());
            if let Some(path) = &notice.log_path {
                bar = bar.child(
                    div()
                        .flex_shrink_0()
                        .font_family("Consolas")
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child(format!("日志：{path}")),
                );
            }
            if total > TAIL_PREVIEW_LINES {
                let app_more = app.clone();
                let key_more = all_key.clone();
                bar = bar.child(
                    div()
                        .id(("notice-more", mi))
                        .flex_shrink_0()
                        .cursor_pointer()
                        .text_color(rgb(colors::ACCENT()))
                        .child(if all_open { "收起" } else { "全部" })
                        .on_click(move |_, _, cx| {
                            toggle_expand(&app_more, key_more.clone(), |s| &mut s.notice_all, cx);
                        }),
                );
            }
            body = body.child(bar);
        } else if let Some(path) = &notice.log_path {
            body = body.child(
                div()
                    .text_size(px(11.))
                    .font_family("Consolas")
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(format!("日志：{path}")),
            );
        }

        // ④ 委托任务的「结果/摘要」
        for line in &notice.detail {
            body = body.child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child(line.clone()),
            );
        }

        // ⑤ 取消说明 / 全部完成（原文是给模型看的指令，这里压成一行附注）
        if let Some(note) = &notice.cancel_note {
            body = body.child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(note.clone()),
            );
        } else if notice.all_done && notice.remaining == 0 {
            body = body.child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child("该会话的后台命令均已完成"),
            );
        }

        body_opt = Some(body.into_any_element());
    }

    let status = match notice.state {
        NoticeState::Done => BlockStatus::Ok,
        NoticeState::Failed => BlockStatus::Err,
        NoticeState::Cancelled => BlockStatus::Neutral,
    };
    render_block_shell(current_skin(), status, head.into_any_element(), body_opt)
}

#[cfg(test)]
mod notice_tests {
    //! 解析口径的回归：五类真实通知各一条 + 两条「不该识别」的反例。
    //!
    //! 为什么用纯函数单测而不是界面断言：形态可以再调，**字段解析**不能漂——
    //! 一旦把尾部切错（把「日志：」吸进命令输出，或把退出码读丢），界面会安静地
    //! 少一块内容，截图很难发现。
    use crate::notice::{
        has_notice_prefix, human_bytes, parse_event_notice, NoticeKind, NoticeState,
    };

    const COMPLETE: &str =
        "[后台命令完成] pwsh -NoProfile -File installer\\build-msi.ps1（cmd_291）\n\
输出尾部（最近 4KB）：\n\
版本（Cargo.toml）: 1.3.2\n\
✅ 打包完成\n\
--- exit code: 0 ---\n\
日志：D:\\tianyan\\command_logs\\cmd_291.log（完整输出）\n\
该会话还有 1 个后台命令进行中，全部完成后请汇总各任务结果。";

    const FAILED: &str = "[后台命令失败] cargo test -p tianyan-core（cmd_17，退出码 101）\n\
输出尾部（最近 4KB）：\n\
thread 'main' panicked at core/src/vfs/backend/local.rs:118:9:\n\
error: test failed\n\
日志：D:\\tianyan\\command_logs\\cmd_17.log（完整输出）\n\
该会话的所有后台命令均已完成，请汇总并继续原有工作。";

    const CANCELLED: &str = "[后台命令已取消] python -m http.server 8765（cmd_4）\n\
日志：D:\\tianyan\\command_logs\\cmd_4.log（完整输出）\n\
该命令已由用户主动停止（非失败）——不要自动重试或重新发起；等待用户进一步指示。\n\
该会话还有 1 个后台命令进行中。";

    const READY: &str =
        "[后台服务就绪] python -m http.server 8765 --bind 127.0.0.1（cmd_4）——端口 8765 已监听";

    const DELEGATED: &str = "[后台任务完成] 调研 GPUI 虚拟列表滚动锚点（bt_9f3c）\n\
结果：已保存至 D:\\tianyan\\tool_output\\bt_9f3c.md\n\
摘要：上游 0.3.15 已内建 ScrollAnchor\n\
该会话的所有后台任务均已完成，请汇总各任务结果并继续原有工作。";

    #[test]
    fn completed_command_keeps_tail_and_log_path() {
        let n = parse_event_notice("system", COMPLETE).expect("应识别为事件通知");
        assert_eq!(n.kind, NoticeKind::Command);
        assert_eq!(n.state, NoticeState::Done);
        assert_eq!(n.task_id, "cmd_291");
        assert_eq!(n.exit_code, None, "退出码 0 在原文里是省略的");
        assert_eq!(n.remaining, 1);
        assert!(n.tail.contains("✅ 打包完成"), "尾部应包含结论行");
        assert!(
            !n.tail.contains("日志："),
            "日志路径不得被吸进尾部正文：{:?}",
            n.tail
        );
        assert_eq!(
            n.log_path.as_deref(),
            Some("D:\\tianyan\\command_logs\\cmd_291.log")
        );
    }

    #[test]
    fn failed_command_reports_exit_code() {
        let n = parse_event_notice("system", FAILED).expect("应识别为事件通知");
        assert_eq!(n.state, NoticeState::Failed);
        assert_eq!(n.exit_code, Some(101));
        assert!(n.all_done);
        assert_eq!(n.remaining, 0);
        assert!(n.tail.contains("panicked"));
    }

    #[test]
    fn cancelled_command_is_not_failure() {
        let n = parse_event_notice("system", CANCELLED).expect("应识别为事件通知");
        assert_eq!(
            n.state,
            NoticeState::Cancelled,
            "取消不是失败（原文明确写「非失败」）"
        );
        assert!(n.cancel_note.is_some());
        assert_eq!(n.remaining, 1);
        assert!(n.tail.is_empty(), "没有输出尾部时不应造出空行");
    }

    #[test]
    fn ready_service_carries_note() {
        let n = parse_event_notice("system", READY).expect("应识别为事件通知");
        assert_eq!(n.kind, NoticeKind::Service);
        assert_eq!(n.state, NoticeState::Done);
        assert_eq!(n.note, "端口 8765 已监听");
        assert_eq!(n.task_id, "cmd_4");
        assert_eq!(n.object, "python -m http.server 8765 --bind 127.0.0.1");
    }

    #[test]
    fn delegated_task_keeps_result_lines() {
        let n = parse_event_notice("system", DELEGATED).expect("应识别为事件通知");
        assert_eq!(n.kind, NoticeKind::Task);
        assert_eq!(n.task_id, "bt_9f3c");
        assert_eq!(n.detail.len(), 2, "结果 + 摘要两行");
        assert!(n.detail[0].starts_with("结果："));
        assert!(n.tail.is_empty(), "委托任务没有终端尾部");
    }

    #[test]
    fn plain_system_text_is_not_a_notice() {
        assert!(
            parse_event_notice("system", "上下文已压缩（58% → 2%）").is_none(),
            "普通 system 消息不能被当成事件通知"
        );
        assert!(!has_notice_prefix("上下文已压缩"));
    }

    #[test]
    fn user_message_with_same_wording_is_not_a_notice() {
        assert!(
            parse_event_notice("user", COMPLETE).is_none(),
            "用户正文里出现同样字样也只是文字"
        );
    }

    #[test]
    fn human_bytes_switches_units() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(8 * 1024), "8.0 KB");
        assert_eq!(human_bytes(3 * 1024 * 1024), "3.0 MB");
    }
}
