//! 左栏会话列表：一条全局时间线（搜索 / 查看更多）、增删改、多会话 Tab。
//!
//! 派生关系：`sessions_data`（服务端原样）+ 搜索词 + 展开计数 + 选中态 →
//! `session_rows`（渲染用的行）。任何一项变化都要 `rebuild_session_rows` 重算，
//! 不就地改行。
//!
//! 1.2.17 起**不再按工作区分组**：分组把全局时间线打散了（实测 62 条会话里，
//! 时间线第 2 名的会话在分组列表里排第 21 名）。工作区身份改为会话行副行的标签。

use crate::*;
// 显式导入：gpui 也导出 `View`（trait）与 `AppRef`，glob 会与我们的同名枚举/别名歧义
use crate::format::*;
use crate::theme::colors;
use crate::types::*;
use gpui_kit::assets::IconName;
use gpui_kit::component::input::InputState;

/// 首开等订阅快照帧的超时（毫秒）：超时即回退 HTTP 拉一页。
///
/// 见 `open_session` 的 Miss 分支：首屏改由订阅帧喂（消息 + 轮状态 + 产物一次给全），
/// 不再与 HTTP 抢同一份数据；这一档只兜「订阅失败 / 帧丢失」的情况。
const SNAPSHOT_FIRST_FRAME_TIMEOUT_MS: u64 = 1500;

/// [`ClientApp::restore_view_state`] 的结果：调用方据此决定「要不要去服务端拉一页」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestoreOutcome {
    /// 没有快照（首次打开该会话 / 被 LRU 挤掉）—— 本地什么都没有，必须拉。
    Miss,
    /// 有快照，但**不能**当权威内容用（跨代：断线重连过，或此刻就是断开态）—— 必须拉。
    Stale,
    /// 快照就是当前内容（同代 + 在线 + 消息非空）—— 切回零请求，直接用投影。
    Fresh,
}

/// 「切回会话能否直接用本地投影」的判据（纯函数，便于单测钉住三个条件）。
///
/// 三个条件缺一不可：
/// - `snap_epoch == stream_epoch`：事件流**没换代** —— 切走期间的增量都由
///   `apply_event_offline`（以及非当前会话的快照帧）写进了这份快照，一条不少；
/// - `connected`：此刻在线 —— 断开态下「断线期间没丢事件」这个前提不成立；
/// - `message_count > 0`：快照真有内容 —— 空投影渲染出来就是「进会话什么都没有」。
///
/// 为什么不能只判「有快照」：那正是 (63) 那条被实测推翻的旧口径
/// （「切回只看到部分工具步骤」—— 快照因 LRU 或断线停在旧位置却一直显示）。
pub(crate) fn projection_usable(
    snap_epoch: u64,
    stream_epoch: u64,
    connected: bool,
    message_count: usize,
) -> bool {
    connected && snap_epoch == stream_epoch && message_count > 0
}

/// 「切回会话时按**像素锚点**精确恢复，还是直接贴底」的唯一判据（纯函数）。
///
/// 贴底语义是「对齐内容末尾」，不是「停在某个像素」：内容一变，两者的落点就分开。
/// 所以**贴底一律不精确恢复**。
///
/// `followed_tail_at_park` 是 park 那一刻引擎的跟随状态（唯一权威，见
/// `SessionSnapshot::followed_tail`）。剩下两个条件只服务「非贴底」的情形：
/// - `scrolled_up_at_park`：用户离开时确实在上滚看历史；
/// - `anchor_offset > 0`：视口顶部落在某条消息**内部**（长回复的典型形态）——
///   只带 `seq` 恢复会把它钉到该消息顶部，切回就整体上移。
///
/// ⚠️ 历史（1.3.x 回归的真根因）：早先没有 `followed_tail` 这一条，判据是
/// `scrolled_up_at_park || anchor_offset > px(0.)`。gpui-pre 0.3.6 时代贴底的锚点
/// 是 `(count, 0)`（偏移恒为 0），所以「偏移 > 0」等价于「用户上滚过」。0.3.15
/// 把贴底改成归一化后的具体项（`(11, 1860px)`，偏移必然 > 0）——判据于是把
/// 「在底部」读成「在上滚」，走像素精确恢复：切走期间最后几条长高多少，切回就偏
/// 多少（实测 200px）。贴底必须由引擎状态判定，不能用偏移数值反推。
///
/// ⚠️ 修订（2026-12-10）：判据进一步收敛到**只留引擎状态**，去掉另两个旁路输入。
///
/// 触发这次的现场：用户切回会话，位置落在「长输出中间附近」而不是离开处，且
/// **不能 100% 复现**。链条是
/// `msg_scrolled_up`（应用层旁路标志）**只由 `scroll()` 的滚动回调更新** ——
/// 滚动条拖动（`set_offset_from_scrollbar`）与 `scroll_by()` 都不经过那条路；
/// 而「视口顶恰好对齐某条消息顶部」时 `anchor_offset == 0`，两个条件同时为假，
/// 判据于是宣布「他没上滚过」→ 走 `scroll_to_end()` → 贴到会话最底部，而那里
/// 往往正是最后一条长输出的中下部。
///
/// 偏移恰好为 0 在真实使用里不罕见：拖动滚动条、`scroll_to_reveal_item`、
/// 以及**上一次恢复本身就是偏移 0**（于是每次切走都存 0，每次切回都贴底，
/// 表现为「越切越靠下」）。判据每多依赖一个旁路状态，就多一次静默回归。
pub(crate) fn restore_is_exact(followed_tail_at_park: bool) -> bool {
    !followed_tail_at_park
}
/// 在 **parked 快照**上删掉锚点消息及其后（服务端回退已生效，但前端当时已切走）。
///
/// 为什么必须动快照：切回时 [`projection_usable`] 判据只看「代际 + 在线 + 条数 > 0」，
/// 而回退**不会**换代（事件流没断）—— 跳过快照修正就等于让那份「含已删消息」的投影
/// 继续当权威内容，切回后既不重拉、也点不动（再点回退 = 服务端 404，用户实测）。
///
/// 返回 `false` = 快照里没有这条锚点（快照比锚点更旧）：什么都不做，切回时按条数
/// 判据重拉一页。
pub(crate) fn truncate_data_at(data: &mut SessionData, anchor_id: &str) -> bool {
    let Some(ix) = data.messages.iter().position(|m| m.id == anchor_id) else {
        return false;
    };
    Rc::make_mut(&mut data.messages).truncate(ix);
    let n = data.messages.len();
    data.message_total = n;
    data.current_title = if data.has_more_history {
        format!("会话消息（已加载 {n} 条 · 还有更早）")
    } else {
        format!("会话消息（{n} 条）")
    };
    true
}

/// 把 `Option<&mut Window>` 重新借出来一次（`&mut` 不能复制）。
///
/// 为什么需要它：`open_session` / `start_new_session` 要把同一个窗口连着借给两个
/// 方法（`restore_input` 恢复输入框实体，`ensure_clarify_inputs` 补建追问的编辑框）。
/// 两条惯用写法在 clippy 下互相打架 —— `window.as_deref_mut()` 被判
/// `needless_option_as_deref`（说它「多余」），换成 `as_mut().map(|w| &mut **w)`
/// 又被 `option_as_ref_deref`（说「该改用 as_deref_mut」）建议回去。这里显式写
/// reborrow 并就地关掉这条 lint，比在每个调用点各写一遍更清楚。
#[allow(clippy::option_as_ref_deref)]
fn reborrow_window<'a>(window: &'a mut Option<&mut Window>) -> Option<&'a mut Window> {
    window.as_mut().map(|w| &mut **w)
}

impl ClientApp {
    pub(crate) fn load_sessions(&self, cx: &mut Context<Self>) {
        let port = self.port;
        // ADR-061：视图切换只影响这一个查询参数（主列表 / 已归档），解析逻辑同一份。
        let mut url = format!("http://{SERVER_HOST}:{port}/api/v1/sessions");
        if self.session_archived_view {
            url.push_str("?archived=true");
        }
        cx.spawn(async move |this, cx| match fetch_json(url).await {
            Ok(body) => {
                let arr = body
                    .get("sessions")
                    .and_then(|v| v.as_array())
                    .or_else(|| body.as_array())
                    .cloned()
                    .unwrap_or_default();
                let rows: Vec<SessionRow> = arr
                    .iter()
                    .map(|s| SessionRow {
                        id: s
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        title: s
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        working_directory: s
                            .get("working_directory")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        updated_at: s
                            .get("updated_at")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        first_request_tokens: s
                            .get("first_request_tokens")
                            .and_then(|v| v.as_u64()),
                        archived_at: s
                            .get("archived_at")
                            .and_then(|v| v.as_str())
                            .map(|t| t.to_string()),
                    })
                    .collect();
                let n = rows.len();
                println!("[会话] 拉到 {n} 条");
                cx.update(|app| {
                    let _ = this.update(app, |this, cx| {
                        this.sessions_data = rows;
                        this.session_count = n;
                        // 状态栏文案跟随视图：归档视图里说「会话 N 条」会让人以为
                        // 主列表只剩 N 条（ADR-061 两个视图互斥）。
                        let label = if this.session_archived_view {
                            "已归档"
                        } else {
                            "会话"
                        };
                        this.set_status(format!("127.0.0.1:{port} · {label} {n} 条"));
                        this.rebuild_session_rows(cx);
                    });
                });
            }
            Err(e) => {
                println!("[会话] 拉取失败: {e}");
                cx.update(|app| {
                    let _ = this.update(app, |this, cx| {
                        this.set_error(format!("拉取会话失败：{e}"));
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    /// 重建左栏行（会话 / 查看更多）。
    ///
    /// 1.2.17 起左栏是**一条全局时间线**：不按工作区分组、不折叠分组。
    ///
    /// 三个约束：
    /// 1. 顺序按 `updated_at` 倒序（= 最后一条消息时间）。服务端 `list_meta` 已按
    ///    它排序，这里再排一次是为了不依赖上游顺序；**排序键只有一处口径**，
    ///    这次改造不动它（换成「最后一条 user 消息」实测只影响 2/62 条换位）；
    /// 2. 初始 `SESSIONS_INITIAL_VISIBLE` 条 +「查看更多」每次 `SESSIONS_LOAD_STEP`；
    ///    **搜索态不折叠**（搜了还要翻页就不是搜索）；
    /// 3. 当前会话始终可见（从深处切进来时不被上限藏住）。
    ///
    /// 工作区标签只表示「用户给这个会话选过哪个目录」：未绑定给 `None`（渲染侧虚线
    /// 兜底「未绑定工作区」）。**不要**在这里填 `[agent] working_directory`——那是
    /// 执行期兜底，不是历史事实（老会话当年的默认目录可能和今天不同）。
    pub(crate) fn rebuild_session_rows(&mut self, cx: &mut Context<Self>) {
        let q = self.session_query.trim().to_lowercase();
        let mut list: Vec<SessionRow> = self
            .sessions_data
            .iter()
            .filter(|s| {
                q.is_empty()
                    || s.title.to_lowercase().contains(&q)
                    || s.working_directory.to_lowercase().contains(&q)
            })
            .cloned()
            .collect();
        list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));

        let visible = if q.is_empty() {
            let base = SESSIONS_INITIAL_VISIBLE + self.sessions_shown;
            match self
                .current_session
                .as_deref()
                .and_then(|id| list.iter().position(|s| s.id == id))
            {
                Some(pos) if pos >= base => pos + 1,
                _ => base,
            }
            .min(list.len())
        } else {
            list.len()
        };

        let mut rows: Vec<SessionListRow> = Vec::with_capacity(visible + 1);
        for s in list.iter().take(visible) {
            rows.push(SessionListRow::Session {
                id: s.id.clone(),
                title: s.title.clone(),
                ws: if s.working_directory.trim().is_empty() {
                    None
                } else {
                    Some(group_label(&s.working_directory))
                },
                // 副行时间：主列表 = 最后消息时间；归档视图 = **归档时间**
                // （服务端该视图按 `archived_at DESC` 排序，显示最后消息时间
                // 会得到一个「按时间排却不按显示时间排」的列表）。
                meta: if self.session_archived_view {
                    s.archived_at
                        .as_deref()
                        .map(|t| format!("归档于 {}", format_relative(t)))
                        .unwrap_or_else(|| format_relative(&s.updated_at))
                } else {
                    format_relative(&s.updated_at)
                },
                tasks: self.running_tasks_of(&s.id),
                awaiting: self.session_awaiting_answer(&s.id),
                selected: self.current_session.as_deref() == Some(s.id.as_str()),
                // 归档状态是**视图属性**：整个列表要么全在主列表、要么全在归档
                // （服务端两个视图互斥返回），所以直接取当前视图标记即可
                archived: self.session_archived_view,
            });
        }
        let hidden = list.len().saturating_sub(visible);
        if hidden > 0 {
            rows.push(SessionListRow::More { hidden });
        }
        // 行数据没变就不重渲染：本函数在 **3s 轮询 tick** 里每轮都跑（任务列表
        // 无条件轮询，左栏角标要跨会话聚合），无条件 `notify()` 等于静置时每 3s
        // 把整窗（含消息列那几百条）重画一遍 —— 用户看到的是「什么都没干，风扇
        // 在转」。比较的是最终行数据（含时间文案 / 角标 / 选中态），而不是入参，
        // 所以「会话列表变了」这类调用点不必各自判断。
        let changed = self.session_rows != rows;
        self.session_rows = rows;
        if changed {
            cx.notify();
        }
    }

    /// 该会话正在跑的后台任务数（`pending` / `running` 计）。
    pub(crate) fn running_tasks_of(&self, session_id: &str) -> usize {
        self.all_tasks
            .iter()
            .filter(|t| {
                t.parent_session_id == session_id
                    && (t.status == "pending" || t.status == "running")
            })
            .count()
    }

    /// 该会话此刻是否在等用户回答追问（`ask_user` 是同步工具，执行会挂起）。
    ///
    /// 两处来源：当前会话看 `self.data().clarification`；**切走过**的会话看它自己那份
    /// 快照（`parked`）—— 追问态随 `SessionSnapshot` 走，所以切回来还在，
    /// 左栏那一行上那个「等待你的回答」问号也要能看见（vite `SessionTabBar`
    /// 的 `pendingAsk` 同语义）。
    pub(crate) fn session_awaiting_answer(&self, id: &str) -> bool {
        // 数据已按会话分区：**不分当前 / 其它**，一律读那个会话自己的槽。
        // 分区前这里是「当前看 self、切走的看 parked 快照」两套判据——快照不更新时
        // 问号就消失（1.3.1 用户报的那个）。
        self.data_of(id)
            .map(|d| d.clarification.is_some())
            .unwrap_or(false)
    }

    /// 把这个会话记进「已打开集合」（去重 + 超上限丢最早的**非当前**项）。
    ///
    /// 1.3.1 删掉顶部 Tab 条后它不再被渲染，但仍是 parked 快照 LRU 与
    /// `close_tab` 的判据：集合里没有的会话，其视图状态就没有保留的上限约束。
    ///
    /// 两个调用点必须共用这一份逻辑：`open_session`（点会话）与 `send_text`
    /// （**新会话首轮直接发消息**——它没走过 `open_session`）。早先漏了后者，
    /// 于是新会话期间顶部只剩一行标题，「运行中」绿点无处显示 ——
    /// 用户报的「顶部没有活跃提示」正是这条。
    pub(crate) fn ensure_tab(&mut self, id: &str) {
        if self.open_tabs.iter().any(|t| t == id) {
            return;
        }
        self.open_tabs.push(id.to_string());
        while self.open_tabs.len() > MAX_SESSION_TABS {
            let victim = self
                .open_tabs
                .iter()
                .find(|t| t.as_str() != id)
                .cloned()
                .unwrap_or_else(|| self.open_tabs[0].clone());
            self.open_tabs.retain(|t| t != &victim);
        }
    }

    /// 「查看更多」：再展开 `SESSIONS_LOAD_STEP` 条。
    ///
    /// 全局一条时间线，展开量是**一个全局计数**（不再按工作区组各记一份）。
    pub(crate) fn expand_sessions(&mut self, cx: &mut Context<Self>) {
        self.sessions_shown += SESSIONS_LOAD_STEP;
        self.rebuild_session_rows(cx);
    }

    /// 切会话时收起**与会话/输入框绑定**的弹窗。
    ///
    /// 为什么必须收：`DeleteSession` / `RenameSession` / `RollbackMessage` 都带具体的
    /// `session_id`，留在界面上会让用户以为在操作当前会话——**点确认删的却是上一个**
    /// （实测过的坑：开着「删除会话 A」的框切到 B，框还在）。`WorkspacePicker` 与
    /// `FilePicker` 的目标是「当前会话 / 当前输入框」，切完会话语义已变，同样要收。
    /// `ResetRole` / `DeleteRole` 是角色页的，与会话无关，**不清**。
    fn dismiss_session_scoped_dialogs(&mut self) {
        if matches!(
            self.dialog,
            Some(Dialog::DeleteSession { .. })
                | Some(Dialog::RenameSession { .. })
                | Some(Dialog::RollbackMessage { .. })
                | Some(Dialog::WorkspacePicker { .. })
                | Some(Dialog::FilePicker)
        ) {
            self.dialog = None;
            self.dialog_input = None;
        }
    }

    // ────────────────────────────────────────────────────────────────────
    // 会话视图状态：park / restore（机制与理由见 `SessionSnapshot` 的文档注释）
    // ────────────────────────────────────────────────────────────────────

    /// 把当前会话的视图状态搬进 `parked`，并把这些字段清回默认。
    ///
    /// 必须在**切走之前**调用。键 = `current_session`（`None` = 还没发首条消息的
    /// 新会话——它同样有主屏/面板状态，不能因为没 id 就丢）。
    pub(crate) fn park_view_state(&mut self) {
        // ⚠️ 新会话（`current_session == None`）**不 park**。
        // `start_new_session` 是「先 park 本会话、再按新键 restore」：两次都命中
        // `None` 键就等于自存自读，界面还是上一份内容。旧 `drafts` 方案栽过同一个
        // 坑（「点新建会话，输入框里还是上一段文字」），换实现时这条结论**必须**
        // 跟着搬过来——实测：实体化后忘搬，同一 bug 立刻复现。
        let Some(key) = self.current_session.clone() else {
            self.reset_view_state();
            return;
        };
        // 完全空的会话不值得占 LRU 槽位（空白会话之间来回切时别把有用的挤掉）
        let empty = self.data().messages.is_empty()
            && self.data_mut().message_total == 0
            && self.data().todos.is_empty()
            && self.data().goals.is_empty()
            && self.data().pending_approvals.is_empty()
            && self.data().ws_root.is_empty();
        if empty {
            self.reset_view_state();
            return;
        }
        // ⚠️ 穷尽构造：新增 per-session 字段若不加进 `SessionSnapshot`，这里编译报错
        // ——这是「漏一个补一个」的机制性防线，**不要**改成 `..Default::default()`。
        // ⚠️ 必须在构造 `SessionSnapshot` **之前**取值。
        //
        // 结构体字面量的字段按**书写顺序**求值，而下面 `msg_list_state` 那一格会调
        // `new_msg_list_state(0, …)` —— 它内部会 `scrolled_up.set(false)`（新列表
        // 一律贴底）。字段顺序若写成「先 replace 再读」，读到的就是已经被清掉的
        // false，于是"用户滚离过底部"这个事实在 park 时就被抹掉，切回必然贴底。
        // park 那一刻引擎的贴底状态 —— `restore_view_state` 的唯一权威判据
        // （见 `restore_is_exact`）。同样必须在下面 `mem::replace` **之前**取：
        // 换进来的是一个全新列表（`new_msg_list_state`），它没有「用户在哪」的信息。
        let msg_followed_tail = self.msg_list_state.is_following_tail();
        let snap = SessionSnapshot {
            // 记下 park 时的事件流代际：切回时据此判断这份投影还能不能当权威内容
            // （见 `projection_usable`；跨代说明断线重连过，缺口不可恢复）。
            epoch: self.stream_epoch,
            // `ListState` 内部是 `Rc<RefCell<..>>`：clone 会共享滚动位置，必须换走
            msg_list_state: Some(std::mem::replace(
                &mut self.msg_list_state,
                crate::app::new_msg_list_state(
                    0,
                    self.msg_scrolled_up.clone(),
                    self.last_viewport_h,
                ),
            )),
            followed_tail: msg_followed_tail,
            composer_images: std::mem::take(&mut self.composer_images),
        };
        // LRU：同键先丢弃旧快照，最近使用的排到末尾
        self.parked
            .retain(|(k, _)| k.as_deref() != Some(key.as_str()));
        self.parked.push((Some(key), snap));
        if self.parked.len() > MAX_PARKED_SESSIONS {
            // **成对淘汰**：数据槽（`session_state` 里的一整份消息 Rc + 39 个字段）与
            // 视图快照是同一会话的两半，只丢一半会留下「有滚动锚点没消息」这种半份状态。
            // 输入框实体（`inputs`）同理 —— 留着只会占一个 Entity。
            let (evicted, _) = self.parked.remove(0);
            if let Some(id) = evicted {
                self.session_state.remove(&id);
                self.inputs
                    .retain(|(k, _)| k.as_deref() != Some(id.as_str()));
            }
        }
        self.streaming = false;
        self.turn_running = false;
    }

    /// 把视图状态清回默认（首次进入某会话 / park 完一个空会话）。
    pub(crate) fn reset_view_state(&mut self) {
        self.msg_list_state =
            crate::app::new_msg_list_state(0, self.msg_scrolled_up.clone(), self.last_viewport_h);
        self.composer_images.clear();
        // 消息 / 会话模型 / 思考强度 / 产出物 / 待办 / 任务面板 / 待审批 / 追问 / 文件页
        // 全都是**会话事实**，按 id 存在 `session_state` 里；「首次进入某会话」时
        // 那个槽本就不存在，读出即空 —— 所以这里一个都不清。
        // 只清视图态：追问的编辑框实体（随后由 `ensure_clarify_inputs` 按问题数重建）。
        self.clarify_inputs.clear();
        self.streaming = false;
        self.turn_running = false;
    }

    /// 取回目标会话的快照并填入 `self`。
    ///
    /// 返回值说明这份快照**能不能当权威内容用**（见 [`RestoreOutcome`]）：
    /// `Fresh` = 状态已恢复且投影完整（调用方**不应**再 `load_messages`，否则
    /// `scroll_to_end` 会把刚恢复的滚动位置冲掉，还要白等一次往返）；
    /// `Miss` / `Stale` = 状态尽力恢复了，但调用方**必须**去服务端拉一页消息。
    pub(crate) fn restore_view_state(&mut self) -> RestoreOutcome {
        let key = self.current_session.clone();
        let Some(i) = self.parked.iter().position(|(k, _)| k == &key) else {
            self.reset_view_state();
            return RestoreOutcome::Miss;
        };
        let (_, snap) = self.parked.remove(i);
        // 判据必须在把 `snap` 拆开搬进 `self` **之前**算（代际与条数都在 snap 上）
        let outcome = if projection_usable(
            snap.epoch,
            self.stream_epoch,
            self.events_connected,
            self.data().messages.len(),
        ) {
            RestoreOutcome::Fresh
        } else {
            RestoreOutcome::Stale
        };
        // ⚠️ **不信任快照里的 `ListState`**（这是一个会让内容「凭空消失」的坑）：
        //
        // 它的 `item_count` 是 **park 那一刻**的条数，而切走期间
        // `apply_event_offline` 会往这份 `messages` 里继续追加消息 —— 条数变了、
        // `item_count` 没变，虚拟列表就只渲染旧条数那么多项：**新内容明明在数据里，
        // 界面上却看不见**。用户实测的现象正是「输出完了又丢数据，新输入一条消息
        // 之后就恢复正常」（发送路径会 `reset()` 重建列表，所以一输入就好了）。
        //
        // 因此这里一律按当前条数**重建**（重建不丢阅读位置：下面用 park 时视线
        // 所在那条的 `seq` 找回来）。
        // 锚点 = (**消息 seq**, **该消息内的滚动偏移**)。
        //
        // 两个都要：只带 seq 时 `scroll_to(ix, 0)` 会把视口钉在那条消息的**顶部**——
        // 用户切走时若正看一条长回复的中段，切回来就整体上移（实测「切走时在底部、
        // 切回来比底部高一点」「位置越高偏得越多」）。`Top` 对齐下渲染只依赖
        // `(item_ix, offset_in_item)`，两者齐全才是像素级还原。
        let anchor = snap
            .msg_list_state
            .as_ref()
            .map(|ls| ls.logical_scroll_top());
        // `seq` 之外的**备用锚点**：窗口内索引。
        //
        // 为什么需要它：`seq` 可能是 0（流式占位消息在权威消息到达前就是 0），而下面
        // 那句 `filter(|s| *s > 0)` 会把它丢掉 —— 于是「视口顶部正好停在占位消息上」
        // 的切走被视为「没有锚点」，切回来直接 `scroll_to_end()`（用户实测：切走时在
        // 红框那条长回复上，切回来到底了）。索引在新窗口里语义可能偏，但比"整段跳到底"
        // 好得多：它至少落在同一会话的相近位置。
        let anchor_ix = anchor.map(|off| off.item_ix);
        let anchor_seq = anchor
            .and_then(|off| self.data().messages.get(off.item_ix))
            .map(|m| m.seq)
            .filter(|s| *s > 0);
        let anchor_offset = anchor.map_or(px(0.), |off| off.offset_in_item);
        // 偏移**不再钳到 1200px**（曾经的做法）：`offset_in_item` 是「视口顶部在那条
        // 消息内多深」。早先钳位的理由是「那条消息可能变矮，旧偏移超出自身高度会让
        // `layout_items` 把该项顶到负 y 之外」，但钳位本身制造了一个更常见的坏情况：
        //
        //   视口顶部落在**一条很长的消息内部**（工具卡片密集的会话，单条几千 px），
        //   上滚一屏后偏移常达数千；钳到 1200 之后，切回来就落在该消息的中下部 ——
        //   而这条消息往往就是最后一条，于是**看起来就是"又贴底了"**。
        //   （实测日志：len=151 / anchor_ix=150 / anchor_off=1200.0，钳位值原样出现）
        //
        // 现在用 `seq` 定位而不是 `item_ix`，即使偏移真的超界，最坏结果也只是
        // 「那条消息被顶出视口」，不会错位到别的消息上；而不钳位能保住长消息内部的
        // 真实位置。两害相权，不钳更稳。
        let anchor_offset = anchor_offset.max(px(0.));
        println!(
            "[消息] 切回定位: seq={anchor_seq:?} offset={:?} 条数={}",
            anchor_offset,
            self.data().messages.len()
        );
        // 消息数据不在这里搬：它一直留在 `session_state` 那个槽里（切走时没被搬走）
        // park 那一刻是否贴底跟随（引擎状态，唯一权威；判据见 `restore_is_exact`）。
        // 必须在下面把 `snap` 拆开之前取 —— `snap.msg_list_state` 会被 `match` 移走。
        let followed_tail_at_park = snap.followed_tail;
        // 锚点定位：`seq` 优先（窗口整体换过也能找回那条消息），退而用窗口索引
        // （`seq == 0` 的流式占位消息走这一条，见 `anchor_ix` 的注释）。
        let restored_ix = anchor_seq
            .and_then(|seq| self.data().messages.iter().position(|m| m.seq == seq))
            .or_else(|| anchor_ix.filter(|ix| *ix < self.data().messages.len()));
        // 「要不要精确恢复位置」：**贴底一律不精确恢复，其余一律精确恢复**。
        // 只看引擎的跟随状态一条（判据与两次静默回归的缘由见 `restore_is_exact`）。
        //
        // 精确恢复的代价是这一次不再自动跟底（`scroll_to` 会 `stop_following`），
        // 但那正是「保持我离开时看的东西」的语义；要继续看最新，滚到底即可。
        let restore_exact = restore_is_exact(followed_tail_at_park);
        // ⚠️ **复用**快照里那个 `ListState`，不要新建。
        //
        // 这是「上滚一屏后切回必贴底」的根因所在，也是唯一不需要任何补帧动作的修法。
        // 引擎在 `List::request_layout` 里这样取首帧的视口高：
        //
        //     let available_height = state.last_layout_bounds
        //         .map(|b| b.size.height)     // 有上一次布局 → 真实视口高（实测 540px）
        //         .unwrap_or(state.overdraw); // 首帧没有它 → 拿 overdraw 顶替（我们传 1200px）
        //
        // 而 `layout_items` 末尾那条「回到尾部就恢复跟随」的判据是
        //
        //     if scroll_offset + available_height >= total_height - 1 { start_following() }
        //
        // 代入「视口顶落在最后一条内 `off` 处」的情形，它等价于 `off + available >= h_last - 1`。
        // 真实视口 540 下，只有真贴底（`off >= h_last - 540`）才成立；换成 1200 之后，
        // 实测值 `off=956 / h_last=2156` 给出 `956 + 1200 = 2156 >= 2155` —— **恰好成立**，
        // 引擎据此认定「用户已回到底部」并 `start_following()`。而 `is_following` 一旦为真，
        // 之后每帧都在 `layout_items` 开头把 `scroll_top` 设成「末尾之后」，整表贴底、
        // 再也不会自己回去。
        //
        // 这也解释了那个精确的阈值：中招区间是「距底 <= overdraw - 真实视口 = 660px」，
        // 所以**上滚一屏（540px）必现、多滚几屏反而正常**。
        //
        // 新建实例没有 `last_layout_bounds`，必然落进 overdraw 分支；复用快照实例则
        // 天然带着上一次布局的视口高与各项测量缓存 —— 首帧画出来就是对的，不需要
        // 「先不跟随、两帧后再钉一次」那种补丁（那会在屏幕上闪一下）。
        let n = self.data().messages.len();
        self.msg_list_state = match snap.msg_list_state {
            Some(ls) => {
                // 只对齐条数：等价于「末尾追加 / 末尾截断」，**不碰**已有项的测量缓存。
                // 不能用 `reset` / `reset_with_uniform_height` —— 它们走
                // `splice(0..old, n)`，会把每一项重建成 `Unmeasured`，测量缓存与首帧
                // 视口高一起没了（那正是上面那条 overdraw 分支被走到的原因）。
                let old = ls.item_count();
                if n > old {
                    ls.splice(old..old, n - old);
                } else if n < old {
                    ls.splice(n..old, 0);
                }
                // **不** `remeasure_all()`：官方 `MessageScroller` 从不整表重测，
                // 它只在 splice 后重测「新末行 + 相邻行」。整表重测会让一帧里所有
                // 项的高度同时从估值切成真值（`summary().height` 突变），位置随之
                // 跳一下 —— 这正是「有时跳有时不跳」「不丝滑」的来源。
                // 复用实例带着上一次的测量缓存正好，未测量项由布局期按需补测。
                ls
            }
            None => crate::app::new_msg_list_state(
                n,
                self.msg_scrolled_up.clone(),
                self.last_viewport_h,
            ),
        };
        if restored_ix.is_some() {
            if let Some(ix) = restored_ix {
                // 后续新内容/流式增量不得把用户拉回底部 —— 依据是**他切走前就在
                // 滚离状态**，不是"这条消息是不是最后一条"。
                //
                // 早先这里写的是 `set(ix + 1 < len)`：视口顶部落在最后一条长消息
                // 内部时 `ix == len - 1`，推导出 false，等于宣布"他在底部"，
                // 切回后任何跟随都会贴底（用户实测：上滚一屏必现，多滚几屏反而正常）。
                self.msg_scrolled_up.set(restore_exact);
                // 定位分三步，顺序不能换（每步都在拆掉下一步的坑）：
                //
                // ① 重测锚点那条及它后面的。它们的测量缓存可能停在「内容还没长成
                //    现在这样」的那一刻（折叠态变过 / 异步渲染 / 流式中间态都算），
                //    而首帧 layout 会拿这个旧高度同时算 `rendered_height`（视口顶那条
                //    到末尾的累计）和 `summary().height`（总高）。两个一起偏小，于是
                //    「距底还有一屏」被读成「已经到底」：既把位置归一化成底部对齐，
                //    又 `start_following()` 开启跟随 ⇒ 下一帧整表贴底。
                //    实测就是 `(150, 836)` 在首帧被算成 `(147, 9.3)`。
                //
                // ② 清掉 ① 埋下的 `pending_scroll`。`remeasure_items` 会把它设成
                //    「当前锚点 + 像素偏移」，而首帧 layout 里有一句
                //        scroll_top.offset_in_item = offset.min(element_size.height);
                //    —— 拿**首帧渲染出的**高度去钳偏移。那个高度可能小于稳定高度
                //    （折叠态还没恢复 / 内容异步），一钳偏移就变小，接着又触发第 ① 条
                //    说的归一化。`scroll_to_end()` 是唯一会 `pending_scroll = None` 的
                //    公开入口。
                //
                // ③ 再定位。此时 `pending_scroll` 已是 None，`scroll_to` 的
                //    `rebase_pending_scroll` 对 None 是空操作，首帧拿到的偏移原样生效。
                //
                // 切走时本就在底部（`scrolled_up_at_park == false`）就停在 ② 的结果上：
                // 「末尾之后」既贴底又**不**停跟随（不能换成 `scroll_to` —— 它落在末尾
                // 之前会 `stop_following()`，之后新内容到达就不再自动贴底了）。
                if ix < n {
                    self.msg_list_state.remeasure_items(ix..n);
                }
                self.msg_list_state.scroll_to_end();
                if restore_exact {
                    self.msg_list_state.scroll_to(gpui_kit::ListOffset {
                        item_ix: ix,
                        offset_in_item: anchor_offset,
                    });
                }
            } else {
                // 锚点那条已被压缩点替代/删掉：退回底部（`Top` 对齐不自动贴底）
                self.msg_list_state.scroll_to_end();
                self.msg_scrolled_up.set(false);
            }
        } else {
            // 无锚点 = 切走时停在底部（`logical_scroll_top` 指向末尾之后，取不到消息）：
            // 显式到底。**不能省**：`Top` 对齐下未指定位置等于「停在顶部」，
            // 这正是「切回会话停在中间/顶部」那个回归的来源。
            self.msg_list_state.scroll_to_end();
            self.msg_scrolled_up.set(false);
        }
        // 0.3.15 起**不再手动抑制 autoscroll**（原来靠 vendor patch 的
        // `suppress_autoscroll_once`）：上游把「子元素 autoscroll 与 pending anchor 的
        // 先后关系」写进了引擎（`test_child_autoscroll_overrides_pending_and_release_
        // fills_viewport`）。先按官方口径跑；若「切回会话位置被拽一下」复现，
        // 再评估重打该 patch。
        self.composer_images = snap.composer_images;
        // 恢复是「换了一份权威值」，不接上一个会话的动画中间帧
        self.data_mut().usage_shown = None;
        // 编辑框实体不进快照（Entity 不是可序列化/可复制的状态）：清空后由调用方
        // 的 `ensure_clarify_inputs(cx)` 按当前问题数重建（它需要 cx，而本函数只有 &mut self）
        self.clarify_inputs.clear();
        // `streaming` 不随快照走：它由全局 `running_sessions` 决定，调用方设置
        outcome
    }

    /// 作废某个**已切走**会话的文件页（工作目录变了 / 目录树已失效）。
    ///
    /// 只清它数据槽里的 `ws_*`：其它事实（消息 / 用量）照旧，文件页留空、由页面重新拉
    /// —— 与「目录变了就重拉树」同一结果，区别是不碰当前视图。
    pub(crate) fn invalidate_session_workspace(&mut self, session_id: &str) {
        let Some(d) = self.session_state.get_mut(session_id) else {
            return;
        };
        d.ws_root.clear();
        d.ws_path.clear();
        d.ws_entries.clear();
        d.ws_file = None;
        d.ws_status.clear();
        d.ws_diff_open = false;
        d.ws_diff_files.clear();
        d.ws_diff = None;
        d.ws_diff_status.clear();
    }

    /// 把当前输入框实体存进 `inputs`（`Entity` 是句柄，拷贝不复制状态）。
    ///
    /// 必须在**切走之前**调用。键 = `current_session`（`None` = 未落库的新会话，
    /// 它同样有自己的输入框）。
    pub(crate) fn park_input(&mut self) {
        // 同上：新会话不 park（否则「新建会话 → 输入 → 再点新建」会读回自己）。
        let Some(key) = self.current_session.clone() else {
            return;
        };
        self.inputs
            .retain(|(k, _)| k.as_deref() != Some(key.as_str()));
        self.inputs.push((Some(key), self.input.clone()));
        if self.inputs.len() > MAX_PARKED_SESSIONS {
            self.inputs.remove(0);
        }
    }

    /// 换到目标会话的输入框实体。
    ///
    /// **没有就新建** —— 不能复用当前实体，否则两个会话共享同一份文本（那正是旧
    /// `drafts` 方案要绕开的坑）。新建后若切换前焦点在输入框，把焦点还回去，
    /// 否则用户切一次会话就得重新点一下输入框。
    pub(crate) fn restore_input(
        &mut self,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        // 切换前焦点是否在输入框。
        // 走 `FocusHandle::is_focused(&Window)`：`InputBaseState` 本身没有 `is_focused`
        // （实测 `no method named is_focused`），但它有固有的 `focus_handle()`。
        let had_focus = window
            .as_ref()
            .map(|w| self.input.read(cx).focus_handle.clone().is_focused(w))
            .unwrap_or(false);
        let key = self.current_session.clone();
        if let Some(i) = self.inputs.iter().position(|(k, _)| k == &key) {
            // 有现成实体：换句柄（文本 / 光标 / undo 历史都在里面）
            let (_, entity) = self.inputs.remove(i);
            self.input = entity;
            self.draft_restore_path = "restored".to_string();
        } else {
            // 新建：每个会话必须有自己的实体（自研输入框，高度自适应 1~8 行）
            // 注意用 `as_mut()`（借而不是 move）：后面恢复焦点还要再用一次
            if let Some(w) = window.as_mut() {
                let _w: &mut Window = w;
                self.input = cx.new(ComposerState::new);
                self.draft_restore_path = "created-window".to_string();
            } else {
                // 自动化/后台路径没有 `&mut Window`（也不在窗口借用中）→ 现取
                let handle = self.window_handle;
                let mut created: Option<Entity<ComposerState>> = None;
                if let Err(e) = handle.update(cx, |_, w, cx| {
                    let _ = w;
                    created = Some(cx.new(ComposerState::new));
                }) {
                    self.set_error(format!("输入框创建失败（窗口不可用）：{e}"));
                }
                if let Some(e) = created {
                    self.input = e;
                    self.draft_restore_path = "created-handle".to_string();
                }
            }
        }
        if had_focus {
            if let Some(w) = window.as_mut() {
                let w: &mut Window = w;
                self.input.update(cx, |state, cx| state.focus(w, cx));
            }
        }
        // 订阅必须跟着**当前**这个实体走：上面可能刚换了实体（取回或新建），
        // 旧订阅挂在被弃用的那个上，Enter 就会只换行、不发送（见 `bind_composer_submit`）。
        self.bind_composer_submit(window, cx);
    }

    /// 新建会话：清空选中与消息。真正的会话记录由服务端在首条消息时按本地
    /// 生成的 id 创建（事件按 `session_id` 路由，id 必须发起前就确定）。
    pub(crate) fn start_new_session(
        &mut self,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        // 先存草稿：切走再切回写了一半的内容还在（与 Web 版 ChatInput 同语义）
        self.park_input();
        // park 旧会话的视图状态（键 = 旧的 current_session），再切到「新会话」
        self.park_view_state();
        self.dismiss_session_scoped_dialogs();
        self.current_session = None;
        // 「新会话」的数据槽要清：视图态（键 `None`）有 park/restore 语义，允许恢复
        // 上一次「输入到一半的新会话」；但**数据**属于会话事实，不能跟着复用 ——
        // 否则新建第二个会话时，上一条新会话的用量 / 上下文占用会被当成它的事实读出来。
        //
        // 会话级选择也回到缺省（模型 = 设置里的默认对话模型、思考 = default）：
        // 用户口径（2026-12-15）「新会话打开时，显示设置里的默认模型 + default」
        // ——不再从上一个会话继承模型 / 思考档位。
        self.session_state.remove("");
        // 「新会话」也有一份自己的视图状态（键 = None）：之前 park 过就恢复，
        // 首次则清默认。这样「新建会话 → 输入 → 切走 → 再点新建」不会带着上一次
        // 新建会话的面板/折叠状态。
        let restored = self.restore_view_state();
        // `Miss` = 没有快照（首次点新建）→ 用默认标题；`Fresh` / `Stale` 都有标题
        // （`Stale` 只是消息要重拉，标题仍是这个会话的）
        if matches!(restored, RestoreOutcome::Miss) || self.data().current_title.trim().is_empty() {
            self.data_mut().current_title = "新会话（发送首条消息后创建）".to_string();
        }
        self.streaming = false;
        self.turn_running = false;
        // 新会话没有服务端选择（模型 / 思考强度在首条消息时才随 `ChatRequest`
        // 固化到会话头）：`thinking = None` 就是真实的 default，不是「未加载」。
        // 不置 true 的话选择器会一直卡在「…」（`start_new_session` 不走
        // `open_session`，没有 `load_session_model` 来收敛它）。
        if self.current_session.is_none() {
            self.data_mut().thinking_loaded = true;
        }
        // 弹层是 UI 瞬态，不随会话恢复
        self.model_menu_open = false;
        self.thinking_menu_open = false;
        // 附件也按会话存草稿（上面已 save），这里清空后由 restore 填回本档的草稿
        // ——不会把上一会话的附件误发到新会话，也不会丢掉自己写了一半的内容
        self.composer_images.clear();
        self.restore_input(reborrow_window(&mut window), cx);
        // 追问编辑框跟着这份视图状态一起补（`None` 会话也可能带着挂起追问的草稿）
        self.ensure_clarify_inputs(reborrow_window(&mut window), cx);
        // 「新建会话」= 回到默认工作区：这里重置待绑定目录。
        //
        // 位置很关键：必须放在 `park_view_state` / `restore_view_state` **之后**——
        // 选目录新建的路径是 `start_new_session()` → 再设 `new_session_workspace`，
        // 谁后写谁生效（见 `confirm_workspace_picker` 的注释）。
        self.new_session_workspace = None;
        self.rebuild_session_rows(cx);
    }

    /// 选中会话：切换路由键并拉消息
    pub(crate) fn open_session(
        &mut self,
        id: String,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        // 重复点击**当前会话**是幂等的：什么都不该重建。
        //
        // 没有这行早退时，「点两下同一个会话」会掉进 `restore_view_state` 的 Miss 分支
        // ——同一会话切过来时快照已被 `parked.remove` 取走，自然取不到——于是
        // `reset_view_state()` 把 `msg_list_state` 换成 **0 项**列表；紧随其后的服务端
        // 快照帧又被 `apply_snapshot` 的 `protect_inflight`（流式中且消息非空）跳过
        // splice，消息区就一直空白。用户侧表现：「重复点会话就空白了，再点输入框
        // 又恢复」（恢复是因为下一次快照帧恰好落到非保护分支）。
        //
        // 幂等也符合交互直觉：点已选中的行不该有任何副作用（滚动位置、折叠态、
        // 分页游标、输入框草稿都不该被重置）。
        if self.current_session.as_deref() == Some(id.as_str()) {
            return;
        }
        // 切换前先存当前会话的草稿（写了一半的 prompt 不能因为点另一个会话就没了）
        // + park 视图状态（滚动位置 / 折叠 / 分页游标 / 面板）。
        // 到这里一定是**切到不同会话**（同一会话已在函数开头早退）。
        self.park_input();
        self.park_view_state();
        // 针对具体会话的弹窗不能跟着切过去（否则会误删上一个会话）
        self.dismiss_session_scoped_dialogs();
        self.current_session = Some(id.clone());
        // 订阅用的 id 副本：下面 `load_messages(id, …)` 会把 `id` move 走
        let sid_for_subscribe = id.clone();
        // 浏览器式会话 Tab：打开过的会话留在顶部（去重；超上限丢最早且非当前的）
        self.ensure_tab(&id);
        // 恢复该会话的视图状态（滚动位置 / 消息折叠态 / 分页游标 / 上下文环 /
        // 会话面板 / 文件页目录）。**首次进入**（无快照）→ 清默认，随后由 load_* 拉。
        // 机制与「为什么必须整组搬」见 `SessionSnapshot` 的文档注释。
        let restored = self.restore_view_state();
        // 轮状态来自**全局**集合（跨会话语义），不随快照走：切走期间轮没停，
        // 切回来按钮必须还是「停止」（用户实测过它退回「发送」）
        let running = self.running_sessions.contains(&id);
        self.streaming = running;
        // 服务端权威那一路同源（与 `streaming` 并联进 `busy()`，见 `ClientApp::busy`）
        self.turn_running = running;
        // 弹层（模型 / 思考选择器）是 UI 瞬态，切会话一律收起
        self.model_menu_open = false;
        self.thinking_menu_open = false;
        // 会话级模型 / 思考强度的权威值在会话头里：拉回来覆盖快照里的旧值
        self.load_session_model(id.clone(), cx);
        // 消息：**投影可用就零请求**，否则拉一页权威内容。
        //
        // 判据在 [`RestoreOutcome`]：`Fresh` = 快照与当前事件流同一代 + 在线 + 有消息。
        // 同一代之内，切走期间的增量由 `apply_event_offline` 写回这份快照（一条不少），
        // 所以本地投影**就是**权威内容 —— 再拉一次不但白等一个往返，还会让消息区
        // 先闪一下（旧列表被整页替换、`GpuiListState` 重建）。
        //
        // 必须拉的三类：
        // - `Miss`：首开 / 被 LRU 挤掉（快照没了，本地什么都没有）；
        // - `Stale`：断线重连过 —— 断线期间的增量根本到不了客户端，快照会永久停在
        //   旧位置，不重拉就会一直显示下去（用户实测过「切回只看到部分工具步骤」）；
        // - 断开态（`Stale` 的一种）：此刻连增量都在路上不成立。
        //
        // 页边界不靠前端兜：服务端 `get_messages_page` 会把页首对齐到 user 消息
        // （整轮不会被切开，见 [`MESSAGE_BASE`] 的注释），前端只要按
        // `next_before_seq` 游标走。
        let use_projection = matches!(restored, RestoreOutcome::Fresh);
        // 历史窗口是否为空：为空说明「有订阅但没有内容」——下面要**强制重订阅**，
        // 因为 resident 幂等会把正常重发挡掉，而这个会话可能从来没拿到过快照
        // （vite `useSessionHistory` 的 `needForce` 同口径）。
        // 投影分支必为空？不 —— `Fresh` 要求消息非空，所以这里的 `history_empty`
        // 只会出现在「要拉消息」的分支上。
        let history_empty = self.data().messages.is_empty();
        if use_projection {
            println!(
                "[消息] 切回会话使用本地投影（{} 条，零请求）",
                self.data().messages.len()
            );
        } else if matches!(restored, RestoreOutcome::Stale) {
            // 跨代（断线重连过 / 断开态）：本地投影不可信，直接拉权威页。
            //
            // `anchor_seq` = 恢复出来的窗口**顶部**那条消息的 seq：重拉后按它找回
            // 阅读位置，否则每次切回都会被钉到底部。锚点必须带**消息内偏移**
            // （`offset_in_item`），只给 seq 会落到那条消息的顶部。
            let anchor = self.msg_list_state.logical_scroll_top();
            let anchor_seq = self
                .data()
                .messages
                .get(anchor.item_ix)
                .map(|m| m.seq)
                .filter(|s| *s > 0);
            self.load_messages_with(id, MESSAGE_BASE, anchor_seq, anchor.offset_in_item, cx);
        } else {
            // 首开（Miss）：消息、轮状态、挂起追问、产出物都由订阅快照帧一次给全，
            // 不再同时发一次 HTTP —— 此前那条 HTTP 几乎每次都被 epoch 判据整页
            // 作废（快照帧经 SSE 总是先到），挂在它上面的产物也就一起丢了。
            // 等不到帧由兜底任务回退 HTTP，见 `spawn_first_frame_fallback`。
            println!("[消息] 首开等待快照帧 {id}");
            self.spawn_first_frame_fallback(id, cx);
        }
        self.load_session_usage(cx);
        self.load_todos_goals(cx);
        self.load_approvals(cx);
        // 订阅该会话（ADR-029 resident）：服务端收到订阅后推一帧快照，前端 replace
        // 窗口 —— 幂等（已订阅直接返回），断线重连时由 `on_event_stream_connected`
        // 整集重放。**这行是"打开/切回就有权威内容"的触发点**，缺了它快照永远不会来。
        //
        // ⚠️ 投影分支必须传 `false`：`force` 会让服务端**再推一帧快照** replace 窗口
        // —— 那会把已经分页加载的更早历史冲回最近一窗（内容凭空变少），滚动位置也
        // 会被重建到底部。已在 `subscribed_sessions` 里的会话幂等直接返回；不在集合里
        // （订阅曾失败）的会照常补发，那正是它需要的。
        self.subscribe_session(sid_for_subscribe, !use_projection && history_empty, cx);
        // 选中态与「当前会话始终可见」都体现在左栏行上
        self.restore_input(reborrow_window(&mut window), cx);
        // 追问编辑框按恢复出来的问题数补齐（切回一个挂起追问的会话时要能继续答）。
        // **必须把窗口传下去**：`window_handle.update` 在「同一窗口更新中」（点击
        // listener 就是这种上下文）会失败，而失败以前是静默清空 ⇒ 卡片上那几块
        // 输入框直接消失（用户报的「没办法补充信息」）。
        self.ensure_clarify_inputs(reborrow_window(&mut window), cx);
        self.rebuild_session_rows(cx);
    }

    /// 首开等快照帧的超时兜底：超时仍没等到就回退 HTTP 拉一页。
    ///
    /// 为什么需要：首开不再发 HTTP（见 `open_session` 的 Miss 分支），代价是「订阅
    /// 失败 / 帧丢失」时首屏空白。本地订阅往返远小于这个阈值，真超时说明订阅这条
    /// 链路有问题，此时 HTTP 兜底仍能把内容补上（分页接口本身是好的）。
    pub(crate) fn spawn_first_frame_fallback(
        &mut self,
        session_id: String,
        cx: &mut Context<Self>,
    ) {
        self.awaiting_snapshot.insert(session_id.clone());
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(
                    SNAPSHOT_FIRST_FRAME_TIMEOUT_MS,
                ))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.awaiting_snapshot.remove(&session_id) {
                    println!("[事件] 首屏快照帧超时，回退 HTTP 拉取 {session_id}");
                    this.load_messages_with(session_id.clone(), MESSAGE_BASE, None, px(0.), cx);
                }
            });
        })
        .detach();
    }

    /// 打开「重命名会话」对话框：新建输入框实体并回填原标题。
    ///
    /// `InputState` 没有公开的 `set_value`，所以每次开弹窗新建一个实体，
    /// 而不是复用一个再回填（复用的写法编译不过）。
    pub(crate) fn open_rename(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let title = self
            .sessions_data
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.title.clone())
            .unwrap_or_default();
        self.dialog_input = Some(cx.new(|cx| InputState::new(window, cx).default_value(title)));
        self.dialog = Some(Dialog::RenameSession { id });
        cx.notify();
    }

    /// 提交重命名（`POST /sessions/{id}/title`），成功后就地更新左栏标题。
    pub(crate) fn submit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::RenameSession { id }) = self.dialog.clone() else {
            return;
        };
        let title = self
            .dialog_input
            .as_ref()
            .map(|input| input.read(cx).value().trim().to_string())
            .unwrap_or_default();
        self.dialog = None;
        self.dialog_input = None;
        if title.is_empty() {
            cx.notify();
            return;
        }
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/sessions/{id}/title");
            match post_json(url, serde_json::json!({ "title": title })).await {
                Ok(_) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(s) = this.sessions_data.iter_mut().find(|s| s.id == id) {
                            s.title = title.clone();
                        }
                        this.rebuild_session_rows(cx);
                    });
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.set_error(format!("重命名失败：{e}"));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// 切换左栏视图：主列表 ⇄ 已归档（ADR-061）。
    ///
    /// 数据源只有一个（`sessions_data`），切换时**先清空再重拉**：两个视图由服务端
    /// 互斥返回、不合并，所以切换瞬间列表为空是预期行为（不会出现「归档会话短暂
    /// 出现在主列表」的错乱）。
    pub(crate) fn toggle_archived_view(&mut self, cx: &mut Context<Self>) {
        self.session_archived_view = !self.session_archived_view;
        self.sessions_shown = 0;
        self.sessions_data.clear();
        self.hovered_session = None;
        self.rebuild_session_rows(cx);
        self.load_sessions(cx);
    }

    /// 归档 / 取消归档会话（ADR-061）：`POST` / `DELETE /sessions/{id}/archive`。
    ///
    /// 可逆操作，**不走确认框**；成功后从当前视图的列表里移除该行（归档离开主列表、
    /// 取消归档离开归档视图）。真正的删除仍然走 [`Self::confirm_delete`]。
    pub(crate) fn set_session_archived(
        &mut self,
        id: String,
        archived: bool,
        cx: &mut Context<Self>,
    ) {
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/sessions/{id}/archive");
            let result = if archived {
                post_json(url, serde_json::json!({})).await.map(|_| ())
            } else {
                delete_json(url).await
            };
            match result {
                Ok(()) => {
                    let _ = this.update(cx, |this, cx| {
                        this.sessions_data.retain(|s| s.id != id);
                        this.rebuild_session_rows(cx);
                        this.set_status(if archived {
                            "已归档（数据保留，可在「已归档」里找回）".to_string()
                        } else {
                            "已取消归档".to_string()
                        });
                    });
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.set_error(format!("归档操作失败：{e}"));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// 确认删除会话（`DELETE /sessions/{id}`）。
    ///
    /// 删除的是当前会话时清空主区（消息 / 统计 / 待办 / 目标），回到「选一个会话」空态。
    pub(crate) fn confirm_delete(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::DeleteSession { id, .. }) = self.dialog.clone() else {
            return;
        };
        self.dialog = None;
        let port = self.port;
        cx.spawn(async move |this, cx| {
            let url = format!("http://{SERVER_HOST}:{port}/api/v1/sessions/{id}");
            match delete_json(url).await {
                Ok(()) => {
                    let _ = this.update(cx, |this, cx| {
                        this.sessions_data.retain(|s| s.id != id);
                        // 会话删了，它的数据槽也一起清：id 若被复用（新建会话拿到同一个 id），
                        // 残留的用量 / 上下文占用会被当成"这个新会话的事实"读出来
                        this.session_state.remove(&id);
                        // 该会话的输入草稿随会话一起清掉（否则会话列表里删了、
                        // 草稿还挂在 HashMap 里，长期不退出会缓涨）
                        // 该会话的输入框实体也不能留着（否则删掉的会话还能靠它"复活"输入内容）
                        this.inputs
                            .retain(|(k, _)| k.as_deref() != Some(id.as_str()));
                        // 轮状态记账同理：会话没了，那个 id 不该再占集合
                        this.running_sessions.remove(&id);
                        // 视图快照也要清：否则删掉的会话还能靠快照"复活"一份幽灵状态，
                        // 且白占 LRU 槽位
                        this.parked
                            .retain(|(k, _)| k.as_deref() != Some(id.as_str()));
                        // 打开过的 Tab 也一并移除（否则 Tab 条上留一个点不开的幽灵）
                        this.open_tabs.retain(|t| t != &id);
                        if this.current_session.as_deref() == Some(id.as_str()) {
                            this.current_session = None;
                            this.streaming = false;
                            this.turn_running = false;
                            this.data_mut().messages = Rc::new(Vec::new());
                            this.msg_list_state = crate::app::new_msg_list_state(
                                0,
                                this.msg_scrolled_up.clone(),
                                this.last_viewport_h,
                            );
                            this.data_mut().message_total = 0;
                            this.data_mut().current_title = "选择左侧会话查看消息".to_string();
                            // 数据槽在上面已随 `session_state.remove(&id)` 一起清掉，
                            // 这里只清视图态（当前会话指针已置 None）
                        }
                        this.rebuild_session_rows(cx);
                    });
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.set_error(format!("删除失败：{e}"));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// 回退响应的**离线落地**：会话已切走时，把「删掉锚点及其后」写回它自己的
    /// 快照与输入框，而不是当前视图。
    ///
    /// 返回 `false` = 那个会话没有可用快照（没 park 过 / 被 LRU 挤掉 / 快照比锚点旧），
    /// 什么都没改 —— 切回时按 [`projection_usable`] 的条数判据重新拉一页。
    pub(crate) fn apply_rollback_offline(
        &mut self,
        session_id: &str,
        anchor_id: &str,
        text: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        // 被回退的输入回到**那个会话**的输入框：输入框是每会话一个实体（`inputs`），
        // 回填到 `self.input` 就是这次的 bug —— 文本会出现在用户正看着的另一个会话里。
        if !text.trim().is_empty() {
            if let Some((_, entity)) = self
                .inputs
                .iter()
                .find(|(k, _)| k.as_deref() == Some(session_id))
            {
                let text = text.to_string();
                entity.update(cx, |state, cx| state.set_value(text, cx));
            }
            // 实体不在（被 LRU 挤掉）→ 丢弃这段文本：切回时会新建空框。
            // 绝不 fallback 到 `self.input`，那是当前会话的框。
        }
        // 数据槽里删（不再翻 parked 快照）：切回时 `data()` 读的就是这一份
        let Some(d) = self.session_state.get_mut(session_id) else {
            return false;
        };
        truncate_data_at(d, anchor_id)
    }

    /// 请求回退到某条用户消息之前：先弹确认框（删除不可恢复）。
    pub(crate) fn request_rollback(
        &mut self,
        session_id: String,
        message_id: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        self.dialog = Some(Dialog::RollbackMessage {
            session_id,
            message_id,
            preview: ellipsis(text.trim(), 16),
            text,
        });
        cx.notify();
    }

    /// 确认回退：`POST /sessions/{id}/messages/delete`（删该消息及其后全部；
    /// ADR-040 事务内含工作区文件回退），成功后重拉消息链与会话统计。
    pub(crate) fn confirm_rollback(
        &mut self,
        session_id: String,
        message_id: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        self.dialog = None;
        let port = self.port;
        // 本地截断要按同一个稳定键定位（`message_id` 随后会被移进请求体）
        let anchor_id = message_id.clone();
        cx.spawn(async move |this, cx| {
            let url =
                format!("http://{SERVER_HOST}:{port}/api/v1/sessions/{session_id}/messages/delete");
            let res = post_json(url, serde_json::json!({ "message_id": message_id })).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(v) => {
                        // 回退结果**全量**展示（字段都在 `RollbackOutcome` 里，此前只写
                        // 「已回退」）：截断几条消息、恢复几个文件、有没有按护栏保留、
                        // 以及「未绑定工作区 → 文件根本没回退」这个必须明说的情形
                        // （否则用户以为文件也退回去了）。回退不可撤销（重做已移除），
                        // 确认框是唯一的告知点，这里不再提「可撤销」。
                        let num = |path: &str| {
                            v.pointer(path)
                                .and_then(serde_json::Value::as_u64)
                                .unwrap_or(0)
                        };
                        let truncated = num("/rollback/truncated");
                        let restored = num("/rollback/restored_files");
                        let suppressed = num("/rollback/deletion_suppressed");
                        let reason = v
                            .pointer("/rollback/suppression_reason")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("归属不明");
                        let no_workdir = v
                            .pointer("/rollback/workdir")
                            .map(serde_json::Value::is_null)
                            .unwrap_or(false);
                        let snapshot_missing = v
                            .pointer("/rollback/snapshot_missing")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);

                        let mut status = format!("已回退 {truncated} 条消息");
                        if no_workdir {
                            status.push_str("（该会话未绑定工作区，文件未回退）");
                        } else if snapshot_missing {
                            // 与「未绑定工作区」分开说：这里绑了工作区、只是该锚点没有
                            // 快照树（首条消息前 / 捕获失败过 / 树已被清理）。
                            status.push_str("（该锚点无工作区快照，文件未回退）");
                        } else {
                            status.push_str(&format!("，恢复 {restored} 个文件"));
                        }
                        if suppressed > 0 {
                            status.push_str(&format!("，{suppressed} 个按护栏保留"));
                            this.push_notice(
                                format!("回退完成，但 {suppressed} 个文件未删除：{reason}"),
                                true,
                            );
                        }
                        // 结果属于**发起回退的那个会话**。请求期间切走了，就落到它自己的
                        // 快照与输入框里——绝不能写当前视图（用户实测：切走后回退，被回退
                        // 的文本出现在新会话的输入框里，而切回原会话仍看得见已删消息，
                        // 再点一次回退直接 404（服务端早就删了））。
                        if this.is_stale_for(&session_id) {
                            let synced =
                                this.apply_rollback_offline(&session_id, &anchor_id, &text, cx);
                            status.push_str(if synced {
                                "（已同步到那个会话）"
                            } else {
                                "（那个会话切回时会重新拉取）"
                            });
                            this.set_status(status);
                            // 会话列表要跟着变（消息数 / 标题 / 最后更新时间）
                            this.load_sessions(cx);
                            return;
                        }
                        this.set_status(status);
                        // 把被回退的那条用户输入**放回输入框**（用户实测指出
                        // 「回退后没有回到输入框中，导致要重新输入」）。
                        // 异步回调拿不到 `&mut Window`，所以写进待回填槽位，
                        // 由下一次 `render` 落进编辑器（那里一定有窗口）。
                        if !text.trim().is_empty() {
                            this.pending_composer_text = Some(text);
                        }
                        // 消息列表**本地截断**（零往返）：回退语义 = 这条消息及其后
                        // 全部删除，而锚点就在当前列表里——服务端已经删完，本地按同一
                        // 稳定键截掉即可，与重拉结果一致。早先「响应后重拉」是三个代价
                        // 叠在一起：多一次往返（「过一会儿」）/ 整页替换丢掉已上滚加载
                        // 的更早历史 / 滚动位置重置。
                        // 锚点不在列表里（理论上不会）才回退到拉一页兜底。
                        if !this.truncate_messages_from(&session_id, &anchor_id, cx) {
                            this.load_messages(session_id.clone(), cx);
                        }
                        this.load_session_usage(cx);
                        this.load_sessions(cx);
                    }
                    Err(e) => this.set_error(format!("回退失败：{e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 左栏的一行（会话 / 查看更多）。
    ///
    /// 行高由内容决定，不用等高虚拟列表：两类行的高度不一样，而 `List` 的测量
    /// 缓存会把「查看更多」压到上一行标题上（实测重叠）。
    pub(crate) fn render_session_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.session_rows.get(ix).cloned() else {
            return div().into_any_element();
        };
        match row {
            SessionListRow::Session {
                id,
                title,
                ws,
                meta,
                tasks,
                awaiting,
                selected,
                archived,
            } => {
                // 行内操作按钮要带走 id / 标题（`title` 随后会被 move 进标题节点）
                let rename_id = id.clone();
                let delete_id = id.clone();
                let archive_id = id.clone();
                let hover_id = id.clone();
                let delete_title = title.clone();
                // 悬停才显示行内操作（对齐 Web 版）；容器宽度固定，
                // 避免鼠标进出时标题区反复变宽变窄
                let is_hovered = self.hovered_session.as_deref() == Some(id.as_str());
                // 运行中：呼吸绿点（vite `SessionList` 的 `session-running-<id>` 同位置）。
                // 与「运行中」的唯一真相源 `running_sessions` 同源：两处显示不一致比
                // 都不显示更糟（顶部栏删除前，两处也共用它）。
                let mut head = div().flex().flex_row().items_center().gap_2();
                // 活跃标优先级：**等待回答 > 运行中**（等待回答是要人动手的，
                // 比"它在跑"更需要被看见）。判据也是同一份 `session_awaiting_answer`，
                // 切走过的会话读它自己的 parked 快照——后台会话在等你答题时，
                // 左栏这一行同样会出现琥珀问号。
                if awaiting {
                    head = head.child(
                        svg()
                            .path(IconName::CircleQuestionMark.path())
                            .size(px(12.))
                            .flex_shrink_0()
                            .text_color(rgb(colors::WARNING())),
                    );
                } else if self.running_sessions.contains(&id) {
                    head = head.child(pulse_dot(
                        format!("session-row-pulse-{id}"),
                        colors::SUCCESS(),
                        6.0,
                    ));
                }
                head = head.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .overflow_hidden()
                        .text_sm()
                        .text_color(rgb(if selected {
                            colors::ACCENT()
                        } else {
                            colors::TEXT_PRIMARY()
                        }))
                        .child(if title.is_empty() {
                            "新对话".to_string()
                        } else {
                            title
                        }),
                );
                if tasks > 0 {
                    head = head.child(
                        div()
                            .flex_shrink_0()
                            .px_1()
                            .rounded_full()
                            .bg(rgb(colors::ERROR()))
                            .text_size(px(9.))
                            .text_color(rgb(0xffffff))
                            .child(if tasks > 99 {
                                "99+".to_string()
                            } else {
                                format!("{tasks}")
                            }),
                    );
                }
                // 行内操作：重命名 / 删除。**只在悬停这一行时渲染**（对齐 Web 版
                // `hoveredSession === session.id`），且**不预留宽度**——留着 50px
                // 空位的话，标题在非悬停时就被白占了，hover 与不 hover 看起来没差别
                // （用户指出过）。代价是悬停时标题区会窄 50px，与 Web 版一致。
                // 两个回调都 `stop_propagation()`——整行的 on_click 是「打开会话」，
                // 不拦住会把弹窗和切会话一起触发。
                head = head.child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(if is_hovered {
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                // 归档 / 取消归档（ADR-061）：**可逆**，所以不走确认框。
                                // 图标随视图切换：主列表给「归档」、归档视图给「取消归档」。
                                .child(
                                    div()
                                        .id(("archive", ix))
                                        .size(px(22.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .child(
                                            svg()
                                                .path(if archived {
                                                    IconName::ArchiveRestore.path()
                                                } else {
                                                    IconName::Archive.path()
                                                })
                                                .size(px(12.))
                                                .text_color(rgb(colors::TEXT_TERTIARY())),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.set_session_archived(
                                                archive_id.clone(),
                                                !archived,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    div()
                                        .id(("rename", ix))
                                        .size(px(22.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .child(
                                            svg()
                                                .path(IconName::Pencil.path())
                                                .size(px(12.))
                                                .text_color(rgb(colors::TEXT_TERTIARY())),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.open_rename(rename_id.clone(), window, cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id(("delete", ix))
                                        .size(px(22.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .child(
                                            svg()
                                                .path(IconName::Trash.path())
                                                .size(px(12.))
                                                .text_color(rgb(colors::TEXT_TERTIARY())),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.dialog = Some(Dialog::DeleteSession {
                                                id: delete_id.clone(),
                                                title: delete_title.clone(),
                                            });
                                            cx.notify();
                                        })),
                                )
                                .into_any_element()
                        } else {
                            div().into_any_element()
                        }),
                );
                div()
                    .id(("ws-session", ix))
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(if selected {
                        colors::BG_TERTIARY()
                    } else {
                        colors::BG_SECONDARY()
                    }))
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(head)
                    // 副行：工作区标签（绑定 → 末段名；未绑定 → 虚线兜底）+「·」+ 相对时间。
                    // 标签宽度上限 112px：末段名过长时截断（现网最长
                    // `gnss_bundle_20261022-20261026`），别让它把时间挤掉。
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(match ws.clone() {
                                Some(name) => div()
                                    .flex_shrink_0()
                                    .max_w(px(112.))
                                    .px(px(6.))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(rgb(0x4a4a55))
                                    .bg(rgb(colors::BG_TERTIARY()))
                                    .text_size(px(10.))
                                    .text_color(rgb(colors::TEXT_SECONDARY()))
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .overflow_hidden()
                                    .child(name)
                                    .into_any_element(),
                                // 从没绑定过：如实说「未绑定」，不拿默认目录冒充归属
                                None => div()
                                    .flex_shrink_0()
                                    .px(px(6.))
                                    .rounded_full()
                                    .border_1()
                                    .border_dashed()
                                    .border_color(rgb(0x45454d))
                                    .text_size(px(10.))
                                    .text_color(rgb(colors::TEXT_TERTIARY()))
                                    .whitespace_nowrap()
                                    .child("未绑定工作区")
                                    .into_any_element(),
                            })
                            .children(if meta.is_empty() {
                                None
                            } else {
                                Some(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.))
                                        .text_color(rgb(colors::TEXT_TERTIARY()))
                                        .child("·"),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.))
                                    .text_color(rgb(colors::TEXT_SECONDARY()))
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .overflow_hidden()
                                    .child(meta),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_session(id.clone(), Some(window), cx);
                    }))
                    .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                        // 行内操作按钮只在悬停这一行时渲染（对齐 Web 版口径）
                        let next = if *hovered {
                            Some(hover_id.clone())
                        } else {
                            None
                        };
                        if this.hovered_session != next {
                            this.hovered_session = next;
                            cx.notify();
                        }
                    }))
                    .into_any_element()
            }
            SessionListRow::More { hidden } => div()
                .id(("ws-more", ix))
                .w_full()
                .pl_4()
                .pr_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .text_size(px(11.))
                .text_color(rgb(colors::TEXT_SECONDARY()))
                .child("查看更多")
                .child(
                    div()
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child(format!("({hidden})")),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.expand_sessions(cx);
                }))
                .into_any_element(),
        }
    }

    /// 激活「未开始的新会话」这张虚拟 tab：从别的会话切回来。
    ///
    /// 不能直接调 `start_new_session()` —— 那是**新建**语义，结尾会把
    /// `new_session_workspace` 重置成 `None`，虚拟 tab 的身份就没了。这里保存再恢复。
    pub(crate) fn activate_pending_session(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        // 已经停在空态（没有 current_session）→ 无需重复切换
        if self.current_session.is_none() {
            return;
        }
        let ws = self.new_session_workspace.clone();
        self.start_new_session(window, cx);
        self.new_session_workspace = ws;
        cx.notify();
    }

    /// 关掉「未开始的新会话」这张虚拟 tab：丢弃它选定的目录。
    pub(crate) fn dismiss_pending_session(&mut self, cx: &mut Context<Self>) {
        if self.new_session_workspace.take().is_none() {
            return;
        }
        // 当前就停在这张 tab 上 → 回到「没有会话」的空态（标题跟着回）
        if self.current_session.is_none() {
            self.data_mut().current_title = "选择左侧会话查看消息".to_string();
        }
        cx.notify();
    }

    /// 关闭一个会话 Tab：若是当前会话则切到剩余 tab 的最后一个（没有则回空态）。
    pub(crate) fn close_tab(
        &mut self,
        id: String,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.open_tabs.retain(|t| t != &id);
        if self.current_session.as_deref() == Some(id.as_str()) {
            match self.open_tabs.last().cloned() {
                Some(next) => self.open_session(next, window, cx),
                // 没有真实 tab 了，但还有虚拟 tab → 切到它。直接 `start_new_session`
                // 会把 `new_session_workspace` 清掉，等于顺带关掉了那张 tab。
                None if self.new_session_workspace.is_some() => {
                    self.activate_pending_session(window, cx)
                }
                None => self.start_new_session(window, cx),
            }
        } else {
            cx.notify();
        }
    }
}

#[cfg(test)]
mod projection_tests {
    //! 「切回会话直接用本地投影」判据的回归。
    //!
    //! 为什么单测纯函数而不是 UI 断言：判据只看四个标量（快照代际 / 当前代际 /
    //! 连接态 / 条数），四种组合各有明确期望；而端到端要造「切走 → 断线 → 重连 →
    //! 切回」的真实时序，成本高且不稳。判据钉住了，`open_session` 的分支就只剩
    //! `matches!(restored, Fresh)` 一行。
    // ⚠️ 不要写 `use super::*`（bin crate 根是 `main.rs`，glob 会把整棵模块树拉进
    // 测试模块，`#[test]` 宏展开撞 `recursion_limit`）。只显式导入需要的项。
    use crate::sessions::{projection_usable, RestoreOutcome};

    /// 常态：同一代、在线、有内容 → 零请求直接用投影。
    #[test]
    fn same_epoch_online_nonempty_is_usable() {
        assert!(projection_usable(3, 3, true, 42));
    }

    /// 断线重连过（代际变了）→ 断线期间的增量不可恢复，必须重拉。
    ///
    /// 这是本判据存在的**唯一理由**：只判「有快照」正是被实测推翻的旧口径
    /// （切回只看到部分工具步骤，而库里一条不少）。
    #[test]
    fn epoch_mismatch_is_not_usable() {
        assert!(
            !projection_usable(2, 3, true, 42),
            "跨代必须重拉：断线期间的增量到不了客户端"
        );
    }

    /// 此刻断开（还没重连上）→ 连「增量都在路上」都不成立，必须重拉。
    #[test]
    fn disconnected_is_not_usable() {
        assert!(
            !projection_usable(3, 3, false, 42),
            "断开态下不能把本地投影当权威内容"
        );
    }

    /// 空投影不可用：渲染出来就是「进会话什么都没有」，必须重拉。
    #[test]
    fn empty_projection_is_not_usable() {
        assert!(!projection_usable(3, 3, true, 0));
    }

    // ── 第二个判据：「精确恢复 vs 贴底」（`restore_is_exact`）──
    //
    // 2026-12 用户实测回归：**在会话底部**切走再切回，落到原处附近但偏几十~几百 px
    // （1.2.13 之前正常）。根因是 1.3.0 的 gpui-pre 整代升级：贴底的锚点表示从
    // `(count, 0)` 变成归一化后的具体项（偏移必然 > 0），旧判据
    // `scrolled_up_at_park || anchor_offset > 0` 于是把「在底部」读成「在上滚」。
    use crate::sessions::restore_is_exact;

    /// 贴底（引擎跟随）park：偏移 > 0 是引擎的正常表示，**不得**据此精确恢复。
    ///
    /// 判别力：这条用例在「偏移 > 0 ⇒ 上滚过」的旧判据下必红（实测切回偏 200px）。
    #[test]
    fn pinned_bottom_park_never_restores_exactly() {
        assert!(
            !restore_is_exact(true),
            "贴底时偏移>0 是 0.3.15 正常的贴底表示，据此精确恢复会让「在底部」\
             切回后偏「切走期间内容增长量」（实测 200px）"
        );
    }

    /// 非贴底一律精确恢复：**包括视口顶恰好对齐消息边界（偏移 == 0）**。
    ///
    /// 后者是本次修复的判别点：旧判据 `scrolled_up || offset > 0` 在
    /// 「偏移 0 且旁路标志未更新」时返回 false → `scroll_to_end()` → 切回贴到
    /// 会话底部（往往正是最后一条长输出的中下部）。偏移 0 不罕见：拖滚动条、
    /// `scroll_to_reveal_item`、以及「上次恢复本身就是 0」都会停在这里。
    #[test]
    fn boundary_aligned_park_restores_exactly() {
        assert!(
            restore_is_exact(false),
            "非跟随态下偏移 0 是「视口顶对齐消息边界」的正常表示，\
             判成贴底会让切回跳到会话最底部"
        );
    }

    /// `restore_view_state` 的返回值三分：无快照 = Miss，有快照但投影不可用 = Stale。
    ///
    /// `Miss` 与 `Stale` 对调用方是同一件事（都要拉消息），但**原因不同** ——
    /// 分开是为了日志与 `/state` 能区分「首开」与「重连后补拉」。
    #[test]
    fn outcome_kinds_are_distinct() {
        assert_ne!(RestoreOutcome::Miss, RestoreOutcome::Stale);
        assert_ne!(RestoreOutcome::Miss, RestoreOutcome::Fresh);
        assert_ne!(RestoreOutcome::Stale, RestoreOutcome::Fresh);
    }

    // ── 回退在「已切走」时的数据修正（用户实测：切回仍看得见已删消息）──

    use crate::sessions::truncate_data_at;
    use crate::types::MsgRow;
    use crate::SessionData;
    use std::rc::Rc;

    fn msg(id: &str) -> MsgRow {
        MsgRow {
            id: id.to_string(),
            seq: 0,
            role: "user".to_string(),
            text: gpui_kit::SharedString::from(id.to_string()),
            segs: Vec::new(),
            tool_calls: Vec::new(),
            compression: false,
            usage: None,
            images: Vec::new(),
            ts: None,
        }
    }

    fn data_with(ids: &[&str]) -> SessionData {
        SessionData {
            messages: Rc::new(ids.iter().map(|i| msg(i)).collect()),
            message_total: ids.len(),
            has_more_history: false,
            current_title: format!("会话消息（{} 条）", ids.len()),
            ..Default::default()
        }
    }

    /// 回退锚点后的数据只留锚点之前那些 —— 切回时才不会「已删消息还在」。
    ///
    /// 判别力：把函数体改成「只返回 true 不截断」，条数断言红；改成截到 `ix + 1`，
    /// 「锚点自己也删掉」那条断言红。
    #[test]
    fn snapshot_truncates_at_anchor_exclusive() {
        let mut data = data_with(&["m1", "m2", "m3"]);
        assert!(truncate_data_at(&mut data, "m2"));
        let ids: Vec<&str> = data.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m1"], "锚点及其后全删（含锚点自己）");
        assert_eq!(data.message_total, 1, "条数要同步，否则切回的标题说 3 条");
        assert!(data.current_title.contains('1'), "{}", data.current_title);
    }

    /// 锚点是第一条 → 截成空表（回退到会话开头）。
    #[test]
    fn snapshot_truncates_to_empty_when_anchor_is_first() {
        let mut data = data_with(&["m1", "m2"]);
        assert!(truncate_data_at(&mut data, "m1"));
        assert!(data.messages.is_empty());
        assert_eq!(data.message_total, 0);
    }

    /// 锚点不在数据里（数据比锚点更旧 / 已被清）→ 不动、返回 false，切回时重拉。
    #[test]
    fn snapshot_untouched_when_anchor_missing() {
        let mut data = data_with(&["m1", "m2"]);
        assert!(!truncate_data_at(&mut data, "nope"));
        assert_eq!(data.messages.len(), 2, "找不到锚点不能顺手清空");
        assert_eq!(data.message_total, 2);
    }
}
