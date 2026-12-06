use std::sync::Arc;

use tracing::{info, warn};

use tianyan::session::SessionManager;

use crate::api::sessions::types::{
    ArchiveSessionResponse, DeleteSessionResponse, ListSessionsResponse, Session, SessionDetail,
    SessionMessagesResponse, UpdateSessionModelRequest, UpdateTitleRequest,
};
use crate::api::shared::error::ApiError;
use crate::api::shared::types::ChatMessage;
use tianyan::snapshot::SnapshotManager;
/// 分页**基准量**（`?base=`，ADR-035 §8）：先取这么多条，再继续向前对齐到 user。
///
/// 刻意不叫 `limit` —— 一页实际返回条数**一定 ≥ base**（除链头收束），因为页首
/// 还要继续向前找到一条真 user 为止（见 `get_messages_page` 的页首对齐）。
const DEFAULT_MESSAGE_BASE: usize = 50;
/// 请求的基准量上限（`?base=` 的合法上界）。
const MAX_MESSAGE_BASE: usize = 200;
/// 一页**实际返回**条数的硬上限（对齐扩展时用）：两个 user 之间隔了超长工具段时，
/// 宁可退化为「不对齐」也不返回一个几 MB 的页。
const MAX_MESSAGE_PAGE_ROWS: usize = 1000;

/// 取一页「页首对齐到真 user」的消息窗口（ADR-035 §8，2026-11 定稿语义）。
///
/// **分页接口（[`SessionService::get_messages_page`]）与订阅快照
/// （`tasks::handlers::subscribe_events`）必须共用这一份实现。** 两处各自取窗的
/// 实测后果：快照按固定行数取最近 N 行、页首落在压缩点之后的 assistant/tool 上 ——
/// 打开会话看到的首屏既没有压缩点卡片、又把那一轮从中间切开；而同一时刻分页接口
/// 从压缩点**之前**的真 user 起，两份窗口边界相差数条。前端以快照 replace 首屏、
/// 再用快照的 `next_before_seq` 上滚 —— 拼接结果取决于两条不同的边界策略。
///
/// 语义（用户裁定）：`base` 只是**基准量** —— 不管窗口里有没有 user、有几个 user，
/// 都要**继续向前**找到最近的一条「真 user」为止，页从它起。
///
/// 因此一页实际行数**一定 ≥ base**（除链头收束：向前找不到 user 时整段从链头起）。
/// 为什么必须"继续向前"、而不是"窗口里有 user 就用它"：
/// 1. 页首会随窗口滑动漂移 —— 同样是"最新一页"，两次请求可能从不同 user 起；
/// 2. 窗口里的 user 可能全是**压缩点**（ADR-053：压缩点 user 锚定），压缩点之后
///    还没有新消息时，旧实现整页塌成「只剩压缩点一条」，前面几十条历史全丢
///    （用户实测：切回会话只剩一张摘要卡）。
///
/// `last_user_seq_before` 已排除压缩点；链头无 user → `lo = 0` → 整段从链头起。
/// 两个 user 相隔超过 `max_rows`（超长工具段）时触顶退化 —— 宁可返回页首未对齐的
/// 一页，也不返回一个几 MB 的页。调用方按用途给上限：分页 [`MAX_MESSAGE_PAGE_ROWS`]，
/// 订阅快照取更紧的值（首屏不必一次给全，更早历史由上滚补齐）。
pub(crate) async fn load_aligned_page(
    manager: &Arc<dyn SessionManager>,
    session_id: &str,
    before_seq: i64,
    base: usize,
    max_rows: usize,
) -> Result<Vec<(i64, tianyan::common::types::StructuredMessage)>, ApiError> {
    // 基准窗口（`seq < before_seq` 里最近 base 行）
    let window = manager.load_before(session_id, before_seq, base).await?;
    match window.first().map(|(seq, _)| *seq) {
        Some(head) => {
            let lo = manager
                .last_user_seq_before(session_id, head)
                .await?
                .unwrap_or(0);
            let span = (before_seq - lo).max(1) as usize;
            Ok(manager
                .load_before(session_id, before_seq, span.min(max_rows))
                .await?)
        }
        // 空窗口（无更早消息）
        None => Ok(window),
    }
}

/// 会话服务，管理对话会话
pub struct SessionService {
    session_manager: Arc<dyn SessionManager>,
    /// 工作区快照管理器（配置了 working_directory 时启用）。
    snapshot_manager: Option<Arc<SnapshotManager>>,
    /// 会话工作集注册表（ADR-035 §3：写侧收口唯一通道；测试桩为 None 时回退直写）。
    working_sets: Option<Arc<tianyan::agent::working_set::WorkingSetRegistry>>,
    /// 智能体（产出物重算委托给它：会话工作区解析与快照比较只有一份实现）。
    ///
    /// 不挂载时产出物一律为空数组。只做会话 CRUD 的构造点（20 余处）不需要产出物，
    /// 挂上反而迫使它们先取 agent；真正需要的一处分页端点显式
    /// [`Self::with_agent`]。
    agent: Option<Arc<dyn tianyan::agent::AgentCoordinator>>,
}

impl SessionService {
    /// 创建新的会话服务
    pub fn new(
        session_manager: Arc<dyn SessionManager>,
        snapshot_manager: Option<Arc<SnapshotManager>>,
        working_sets: Option<Arc<tianyan::agent::working_set::WorkingSetRegistry>>,
    ) -> Self {
        Self {
            session_manager,
            snapshot_manager,
            working_sets,
            agent: None,
        }
    }

    /// 挂载智能体（产出物重算的唯一入口，见 [`Self::turn_artifacts_for_page`]）。
    pub fn with_agent(mut self, agent: Arc<dyn tianyan::agent::AgentCoordinator>) -> Self {
        self.agent = Some(agent);
        self
    }

    /// 写入收口 ③（ADR-035 §3）：会话头部元数据经工作集读改镜像后落库。
    ///
    /// 相对旧的 `update_session(&session)` 的改进：作用于**库中最新 header
    /// 镜像**，不会用 server 侧读到的旧 header 覆盖并发写入的字段
    /// （如 Agent 刚固化的 `injectable_snapshot`）。
    async fn persist_meta(&self, session: &tianyan::session::Session) -> Result<(), ApiError> {
        // ADR-039 §4：唯一写入口（未装配 = 装配缺陷 → 显式报错，不再回退直写）
        let reg = self.working_sets.as_ref().ok_or_else(|| {
            ApiError::Internal("会话服务：未装配会话工作集（ADR-039 写侧收口缺失）".to_string())
        })?;
        let title = session.title.clone();
        let ended_at = session.ended_at;
        let created_at = session.created_at;
        reg.ensure(&session.session_id)
            .await?
            .update_header(|h| {
                h.title = title;
                h.ended_at = ended_at;
                h.created_at = Some(created_at);
            })
            .await?;
        Ok(())
    }

    /// 写入收口 ③（`working_directory` 变体，ADR-035 §3）。
    async fn persist_working_directory(
        &self,
        session_id: &str,
        working_directory: Option<String>,
    ) -> Result<(), ApiError> {
        // ADR-039 §4：唯一写入口（未装配 = 装配缺陷 → 显式报错，不再回退直写）
        let reg = self.working_sets.as_ref().ok_or_else(|| {
            ApiError::Internal("会话服务：未装配会话工作集（ADR-039 写侧收口缺失）".to_string())
        })?;
        // 存在性检查保持 404 语义（写路径不再经 `get_session` 读改）
        if !self.session_manager.session_exists(session_id).await? {
            return Err(ApiError::NotFound(format!("会话未找到: {session_id}")));
        }
        reg.ensure(session_id)
            .await?
            .update_header(|h| h.working_directory = working_directory.clone())
            .await?;
        Ok(())
    }

    /// 列出会话（`archived` 选择视图；ADR-061）。
    ///
    /// `false`（默认）= 主列表，**不含**已归档；`true` = 「已归档」视图。
    /// 两个视图互斥、不提供混合：归档的意义就是「从时间线里拿掉但数据还在」，
    /// 混在一起排会让用户分不清哪些是真的还在用。
    pub async fn list_sessions(&self, archived: bool) -> Result<ListSessionsResponse, ApiError> {
        // 从会话管理器获取对应视图
        let core_sessions = if archived {
            self.session_manager.list_archived_sessions().await?
        } else {
            self.session_manager.list_sessions().await?
        };

        // 将核心 Session 转换为 API Session
        let sessions: Vec<Session> = core_sessions.iter().map(Session::from_core).collect();

        let total = sessions.len();

        Ok(ListSessionsResponse { sessions, total })
    }

    /// 归档 / 取消归档会话（幂等；ADR-061）。
    ///
    /// **不经会话工作集**：归档列（`session_meta.archived_at`）不参与工作集缓存
    /// （它只缓存消息链与 header 镜像），改它没有需要失效的内存状态；而
    /// `WorkingSetRegistry::ensure` 会把整条消息链读进内存（长会话实测 190 ms
    /// 级），为一次状态位改动付这个代价没有意义。归档也不改消息链，不存在与
    /// 追加写竞争的不变式。
    pub async fn archive_session(
        &self,
        session_id: &str,
        archived: bool,
    ) -> Result<ArchiveSessionResponse, ApiError> {
        info!(session = %session_id, archived, "会话归档状态变更");

        if !self.session_manager.session_exists(session_id).await? {
            return Err(ApiError::NotFound(format!("会话未找到: {session_id}")));
        }
        self.session_manager
            .set_session_archived(session_id, archived)
            .await?;
        Ok(ArchiveSessionResponse {
            success: true,
            archived,
        })
    }

    /// 获取会话详情
    pub async fn get_session_detail(&self, session_id: &str) -> Result<SessionDetail, ApiError> {
        info!("获取会话详情: {}", session_id);

        let core_session = self
            .session_manager
            .get_session(session_id)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("会话未找到: {}", session_id)))?;

        // 完整转换（与事件订阅快照 `subscribe_events` 同源）：跨消息合并
        // 工具结果（result / duration_ms / error）、Tool→Assistant 映射、
        // 无展示内容的 tool 消息跳过。两条路径必须同源——否则订阅快照
        // 的 replace 会把富消息覆盖成贫消息（工具卡片永久"运行中"）。
        //
        // 携带链上位置（ADR-035 §4）：全量链按 seq 升序，位置即 seq——
        // 前端按 seq 对齐（rewrite 后的重排由 `MessagesRewritten` 事件
        // 整体替换窗口处理）。
        let messages = ChatMessage::messages_from_structured_with_seq(
            core_session
                .messages
                .into_iter()
                .enumerate()
                .map(|(i, m)| (i as i64, m))
                .collect(),
        );

        Ok(SessionDetail {
            id: core_session.session_id,
            title: core_session.title.unwrap_or_else(|| "新对话".to_string()),
            created_at: core_session.created_at.to_rfc3339(),
            updated_at: core_session
                .last_message_at
                .or(core_session.ended_at)
                .unwrap_or(core_session.created_at)
                .to_rfc3339(),
            messages,
        })
    }

    /// 获取会话**全量**消息（`next_before_seq = None` / `has_more = false`）。
    ///
    /// ⚠️ **不要用在 HTTP 响应里**：大会话全量可达数十 MB（实测 1650 条 25 MB），
    /// 序列化 + 传输 + 客户端解析都是净成本。HTTP 端点（含回退 / 重做响应）一律走
    /// [`Self::get_messages_page`]；全量语义只留给内部需要整条链的场景与测试。
    pub async fn get_messages(
        &self,
        session_id: &str,
    ) -> Result<SessionMessagesResponse, ApiError> {
        info!("获取会话消息: {}", session_id);

        let detail = self.get_session_detail(session_id).await?;

        let last_seq = detail.messages.len() as i64 - 1;
        Ok(SessionMessagesResponse {
            session_id: detail.id,
            messages: detail.messages,
            next_before_seq: None,
            has_more: false,
            last_seq,
            artifacts: Vec::new(),
        })
    }

    /// 分段加载（ADR-035 §8）：只查目标区间，不全量加载——长会话打开/上滚
    /// 不付全链成本。
    ///
    /// `before_seq` 省略 = 最近一页；给出 = 该位置之前一页（上滚游标取上一页的
    /// `next_before_seq`）。每条消息携带 `seq`（链上位置，前端按 seq 对齐）。
    ///
    /// **页边界对齐用户消息（ADR-035 §8 修订）**：以 50 条为基准取窗口后，页从
    /// 「窗口内由远及近第一条 `user`」起；窗口内没有则直接向前找最近一条更早的
    /// `user`（一次查询，不按批扩展）；到链头仍无则整段兜底。页首恒为用户消息
    /// → 工具调用与其结果不会被分页切开（消除跨页"孤立结果卡 / 缺结果调用"）。
    pub async fn get_messages_page(
        &self,
        session_id: &str,
        before_seq: Option<i64>,
        base: Option<usize>,
    ) -> Result<SessionMessagesResponse, ApiError> {
        if !self.session_manager.session_exists(session_id).await? {
            return Err(ApiError::NotFound(format!("会话未找到: {session_id}")));
        }
        let base = base
            .unwrap_or(DEFAULT_MESSAGE_BASE)
            .clamp(1, MAX_MESSAGE_BASE);
        let last_seq = self.session_manager.last_seq(session_id).await?;
        let before = before_seq.unwrap_or(last_seq + 1);
        let rows = load_aligned_page(
            &self.session_manager,
            session_id,
            before,
            base,
            MAX_MESSAGE_PAGE_ROWS,
        )
        .await?;
        // 上滚游标 = 本页最早一条的 seq（=0 表示已到链首，无更早）
        let next_before_seq = rows.first().map(|(seq, _)| *seq).filter(|seq| *seq > 0);
        // 产出物只在**本页含链尾**时计算：链尾那一轮用「树 vs 当前工作区」，其余轮用
        // 「树 vs 下一棵树」。上滚加载更早的历史页不算（那一段的产出物按需重算没有
        // 收益，还会在每次滚动时多读 2N 棵树）。
        let includes_tail = rows.last().map(|(seq, _)| *seq) == Some(last_seq);
        let artifacts = if includes_tail {
            self.turn_artifacts_for_page(session_id, &rows).await
        } else {
            Vec::new()
        };
        Ok(SessionMessagesResponse {
            session_id: session_id.to_string(),
            messages: ChatMessage::messages_from_structured_with_seq(rows),
            next_before_seq,
            has_more: next_before_seq.is_some(),
            last_seq,
            artifacts,
        })
    }

    /// 算一页内各轮的产出物（锚点 = 真用户消息；压缩点是 user 角色但不是轮起点）。
    ///
    /// 单轮失败（树已被 GC / 无工作目录）只跳过该轮：产出物是展示数据，不能因为
    /// 某个老会话缺树就让整个分页请求失败。
    async fn turn_artifacts_for_page(
        &self,
        session_id: &str,
        rows: &[(i64, tianyan::common::types::StructuredMessage)],
    ) -> Vec<tianyan::agent::TurnArtifacts> {
        artifacts_for_page(self.agent.as_ref(), session_id, rows).await
    }

    /// 删除会话
    pub async fn delete_session(
        &self,
        session_id: &str,
    ) -> Result<DeleteSessionResponse, ApiError> {
        info!("删除会话: {}", session_id);

        // 存在性检查：不存在的会话删除 → 404（幂等语义，避免 500）
        //
        // 用 `session_exists`（`SELECT EXISTS`）而不是 `get_session`：后者为回答
        // 「有没有」会把整条消息链读出来，大会话多付约 180ms，纯属白读。
        if !self.session_manager.session_exists(session_id).await? {
            return Err(ApiError::NotFound(format!("会话未找到: {}", session_id)));
        }

        // 写侧收口 ④（ADR-039 §4）：唯一写入口——未装配 = 装配缺陷（显式报错，
        // 不回退直写）；缓存随删除一并移除（不残留）
        let reg = self.working_sets.as_ref().ok_or_else(|| {
            ApiError::Internal("会话服务：未装配会话工作集（ADR-039 写侧收口缺失）".to_string())
        })?;
        let ws = reg.ensure(session_id).await?;
        ws.delete().await?;
        reg.remove(session_id).await;

        // T1-12：快照目录无会话级生命周期——删会话必须清 `snapshots/{id}`
        // （trees/redo/latest 缓存），否则该会话引用的对象被 GC 视为可达、
        // 磁盘单调增长。对象库全局共享，由 GC 回收。
        // 清理失败不阻断删除（权威存储已移除），但必须可见（残留长期占盘）。
        if let Some(sm) = &self.snapshot_manager {
            if let Err(e) = sm.remove_session(session_id).await {
                warn!(session = %session_id, error = %e, "会话快照清理失败");
            }
        }

        Ok(DeleteSessionResponse {
            success: true,
            message: format!("会话 {} 删除成功", session_id),
        })
    }

    /// 更新会话标题
    pub async fn update_title(
        &self,
        session_id: &str,
        request: UpdateTitleRequest,
    ) -> Result<Session, ApiError> {
        info!("更新会话标题: {} -> {}", session_id, request.title);

        let mut session = self
            .session_manager
            .get_session(session_id)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("会话未找到: {}", session_id)))?;

        session.title = Some(request.title);

        // 写侧收口 ③（ADR-035 §3）：经工作集头部镜像
        self.persist_meta(&session).await?;

        Ok(Session::from_core(&session))
    }

    /// 更新会话绑定的工作目录（工作区归属；空串清除绑定）。
    ///
    /// 目录必须存在，否则 400。
    pub async fn update_workspace(
        &self,
        session_id: &str,
        working_directory: &str,
    ) -> Result<Session, ApiError> {
        info!("更新会话工作目录: {} -> {}", session_id, working_directory);

        let mut session = self
            .session_manager
            .get_session(session_id)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("会话未找到: {}", session_id)))?;

        let trimmed = working_directory.trim();
        if trimmed.is_empty() {
            session.header.working_directory = None;
        } else {
            if !std::path::Path::new(trimmed).is_dir() {
                return Err(ApiError::BadRequest(format!("目录不存在：{trimmed}")));
            }
            session.header.working_directory = Some(trimmed.to_string());
        }
        // 写侧收口 ③（ADR-035 §3）：working_directory 属头部字段（经工作集镜像）
        self.persist_working_directory(
            &session.session_id,
            session.header.working_directory.clone(),
        )
        .await?;

        Ok(Session::from_core(&session))
    }

    /// 读取会话级模型选择（None = 使用全局默认）。
    ///
    /// **只读会话头**（`session_header` 的持久化实现是 `SELECT header_json` 单列查询）。
    /// 此前误用 `get_session`，为取一个 `model_selection` 把**整条消息链**读出来
    /// 反序列化再丢掉：实测 14,583 条的会话 177 ms，且随消息数线性增长；而这条
    /// 路径**每次打开会话都要走**（前端此时正显示思考强度的「…」，白等就是它）。
    pub async fn get_model_selection(
        &self,
        session_id: &str,
    ) -> Result<Option<tianyan::session::types::SessionModelSelection>, ApiError> {
        let header = self
            .session_manager
            .session_header(session_id)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("会话未找到: {}", session_id)))?;
        Ok(header.model_selection)
    }

    /// 设置会话级模型选择（对齐 DSH 的 Session-local model selection）。
    ///
    /// 校验：provider 已启用且包含该模型；`thinking` 非空时须在该模型声明的
    /// 档位集合内（否则 400）。写入经工作集（ADR-039 写侧收口唯一通道）。
    pub async fn update_model_selection(
        &self,
        session_id: &str,
        request: UpdateSessionModelRequest,
        config: &tianyan::config::TianyanConfig,
    ) -> Result<tianyan::session::types::SessionModelSelection, ApiError> {
        let provider_name = request.provider.trim();
        let model_name = request.model.trim();
        if provider_name.is_empty() || model_name.is_empty() {
            return Err(ApiError::BadRequest("provider/model 不能为空".to_string()));
        }
        // 校验 provider + model（跨 provider 同名模型精确匹配）
        let provider = config
            .models
            .providers
            .iter()
            .find(|p| p.name == provider_name && p.enabled)
            .ok_or_else(|| {
                ApiError::BadRequest(format!("提供商不存在或未启用：{provider_name}"))
            })?;
        let entry = provider
            .models
            .iter()
            .find(|m| m.name == model_name)
            .ok_or_else(|| {
                ApiError::BadRequest(format!(
                    "提供商 '{}' 中未找到模型 '{}'",
                    provider_name, model_name
                ))
            })?;
        // 思考档位归一：None/空/"off" = 关闭（None）；非空必须在该模型档位集合内
        let thinking = request
            .thinking
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty() && *t != "off")
            .map(str::to_string);
        if let Some(t) = &thinking {
            let declared = entry.reasoning_efforts.as_deref().unwrap_or(&[]);
            if !declared.iter().any(|e| e == t) {
                return Err(ApiError::BadRequest(format!(
                    "模型 '{model_name}' 不支持思考档位 '{t}'（声明：{declared:?}）"
                )));
            }
        }
        let selection = tianyan::session::types::SessionModelSelection {
            provider: provider_name.to_string(),
            model: model_name.to_string(),
            thinking,
        };
        // 写侧收口 ③（ADR-035 §3）：model_selection 属头部字段（经工作集镜像）
        let reg = self.working_sets.as_ref().ok_or_else(|| {
            ApiError::Internal("会话服务：未装配会话工作集（ADR-039 写侧收口缺失）".to_string())
        })?;
        if !self.session_manager.session_exists(session_id).await? {
            return Err(ApiError::NotFound(format!("会话未找到: {session_id}")));
        }
        reg.ensure(session_id)
            .await?
            .update_header(|h| h.model_selection = Some(selection.clone()))
            .await?;
        Ok(selection)
    }
}

/// 算一页内各轮的产出物（锚点 = 真用户消息；压缩点是 user 角色但不是轮起点）。
///
/// 自由函数而不是 `SessionService` 方法：分页接口与订阅快照帧（`tasks::handlers`）
/// 必须同一份口径，而后者没有 `SessionService` 实例。
///
/// 单轮失败（树已被 GC / 无工作目录）只跳过该轮：产出物是展示数据，不能因为
/// 某个老会话缺树就让整个请求失败。
pub(crate) async fn artifacts_for_page(
    agent: Option<&Arc<dyn tianyan::agent::AgentCoordinator>>,
    session_id: &str,
    rows: &[(i64, tianyan::common::types::StructuredMessage)],
) -> Vec<tianyan::agent::TurnArtifacts> {
    let Some(agent) = agent else {
        return Vec::new();
    };
    let anchors: Vec<String> = rows
        .iter()
        .filter(|(_, m)| {
            m.role == tianyan::common::types::MessageRole::User && !m.compression_marker
        })
        .map(|(_, m)| m.id.clone())
        .collect();
    let mut out = Vec::new();
    for (i, anchor) in anchors.iter().enumerate() {
        let next = anchors.get(i + 1).map(String::as_str);
        match agent.turn_artifacts_at(session_id, anchor, next).await {
            Ok(a) if !a.files.is_empty() => out.push(a),
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(
                    error = %e,
                    session = %session_id,
                    anchor = %anchor,
                    "历史轮产出物跳过（树缺失或无工作目录）"
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use tianyan::common::types::{MessageRole, Part, PartTime, StructuredMessage};
    use tianyan::session::{Session, SessionManager};

    use crate::api::sessions::services::SessionService;

    /// 内存会话管理器 mock（get_session_detail 回归测试用）。
    struct MockSessionManager {
        sessions: Mutex<HashMap<String, Session>>,
        /// `session_header` 调用次数（读单列）
        header_calls: std::sync::atomic::AtomicUsize,
        /// `get_session` 调用次数（加载整条消息链）——用来钉「读单个头部字段
        /// 不该把整条链读出来」这条不变量
        full_calls: std::sync::atomic::AtomicUsize,
    }

    impl MockSessionManager {
        fn with_sessions(sessions: Vec<Session>) -> Self {
            let map = sessions
                .into_iter()
                .map(|s| (s.session_id.clone(), s))
                .collect();
            Self {
                sessions: Mutex::new(map),
                header_calls: std::sync::atomic::AtomicUsize::new(0),
                full_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl SessionManager for MockSessionManager {
        async fn create_session(
            &self,
            id: &str,
            _message: tianyan::Message,
        ) -> tianyan::Result<Session> {
            let session = Session::new(id);
            self.sessions
                .lock()
                .unwrap()
                .insert(id.to_string(), session.clone());
            Ok(session)
        }

        async fn get_session(&self, id: &str) -> tianyan::Result<Option<Session>> {
            self.full_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self.sessions.lock().unwrap().get(id).cloned())
        }

        /// 读单个头部字段的路径（生产实现是 `SELECT header_json` 单列查询）。
        async fn session_header(
            &self,
            id: &str,
        ) -> tianyan::Result<Option<tianyan::session::SessionHeader>> {
            self.header_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let guard = self
                .sessions
                .lock()
                .map_err(|e| tianyan::TianyanError::Custom(format!("mock 锁中毒：{e}")))?;
            Ok(guard.get(id).map(|s| s.header.clone()))
        }

        // ADR-039：破坏性写不在 trait 上（写路径唯一入口 = 会话工作集）
        async fn list_sessions(&self) -> tianyan::Result<Vec<Session>> {
            Ok(self.sessions.lock().unwrap().values().cloned().collect())
        }
    }

    #[test]
    fn test_session_service_creation() {
        // 编译时测试
    }

    /// ADR-061：归档把会话从一个视图搬到另一个视图，取消归档搬回来。
    ///
    /// 用**真实存储**（内存 SQLite）而不是 mock：归档的真值是
    /// `session_meta.archived_at`，mock 返回空列表只能证明「方法被调了」，
    /// 证明不了「两个列表真的分开了」。
    #[tokio::test]
    async fn test_archive_moves_session_between_views() {
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = tianyan::session::store::SessionStore::new(db).unwrap();
        store
            .create("s1", &tianyan::session::SessionHeader::default())
            .await
            .unwrap();
        store
            .create("s2", &tianyan::session::SessionHeader::default())
            .await
            .unwrap();
        let manager: Arc<dyn SessionManager> =
            Arc::new(tianyan::session::PersistentSessionManager::new(store));
        let service = SessionService::new(manager, None, None);

        assert_eq!(service.list_sessions(false).await.unwrap().total, 2);
        assert_eq!(service.list_sessions(true).await.unwrap().total, 0);

        let resp = service.archive_session("s1", true).await.unwrap();
        assert!(resp.success && resp.archived);

        let main = service.list_sessions(false).await.unwrap();
        assert_eq!(main.total, 1, "归档会话必须离开主列表");
        assert_eq!(main.sessions[0].id, "s2");
        let archived = service.list_sessions(true).await.unwrap();
        assert_eq!(archived.total, 1, "归档视图应只含归档会话");
        assert_eq!(archived.sessions[0].id, "s1");
        assert!(
            archived.sessions[0].archived_at.is_some(),
            "API 响应必须带归档时间（前端要显示『归档于…』）"
        );

        service.archive_session("s1", false).await.unwrap();
        assert_eq!(service.list_sessions(false).await.unwrap().total, 2);
        assert_eq!(service.list_sessions(true).await.unwrap().total, 0);
    }

    /// 归档不存在的会话 → 404（幂等语义：不静默成功，否则前端以为归档了）。
    #[tokio::test]
    async fn test_archive_missing_session_is_not_found() {
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = tianyan::session::store::SessionStore::new(db).unwrap();
        let manager: Arc<dyn SessionManager> =
            Arc::new(tianyan::session::PersistentSessionManager::new(store));
        let service = SessionService::new(manager, None, None);

        let err = service
            .archive_session("missing", true)
            .await
            .expect_err("不存在的会话应报 404");
        assert!(
            matches!(err, crate::api::shared::error::ApiError::NotFound(_)),
            "应为 NotFound 语义：{err:?}"
        );
    }

    /// 回归：读会话级模型选择**只读 header**，不加载整条消息链。
    ///
    /// 这条路径**每次打开会话都要走**（前端此时正显示思考强度的「…」）。
    /// 曾经误用 `get_session`：为取一个 `model_selection` 把整条消息链读出来
    /// 反序列化再丢掉——实测 14,750 条的会话 HTTP 177ms，而单列查询 0.01ms
    /// （相差 34,000×）。谁把这里改回 `get_session`，本测试立刻红。
    #[tokio::test]
    async fn test_get_model_selection_reads_header_only() {
        use std::sync::atomic::Ordering;
        use tianyan::session::types::SessionModelSelection;

        let mut session = Session::new("s-model");
        session.header.model_selection = Some(SessionModelSelection {
            provider: "ollama".to_string(),
            model: "deepseek-v4.1-flash:1017".to_string(),
            thinking: Some("max".to_string()),
        });
        let manager = Arc::new(MockSessionManager::with_sessions(vec![session]));
        let service = SessionService::new(manager.clone(), None, None);

        let sel = service
            .get_model_selection("s-model")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sel.thinking.as_deref(), Some("max"));
        assert_eq!(
            manager.header_calls.load(Ordering::Relaxed),
            1,
            "应经 session_header 读单列"
        );
        assert_eq!(
            manager.full_calls.load(Ordering::Relaxed),
            0,
            "不该为读一个头部字段加载整条消息链"
        );
    }

    /// T1-12：删除会话必须清理其快照目录（此前残留 → GC 视为可达 → 磁盘单调增长）。
    #[tokio::test]
    async fn test_delete_session_removes_snapshot_dir() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path().join("work");
        let snap_root = dir.path().join("snapshots");
        std::fs::create_dir_all(&workdir).unwrap();
        let manager = Arc::new(tianyan::snapshot::SnapshotManager::new(
            snap_root.clone(),
            workdir.clone(),
        ));
        std::fs::write(workdir.join("a.txt"), "内容").unwrap();
        manager.capture("session-del", "0").await.unwrap();
        assert!(
            snap_root.join("session-del").is_dir(),
            "前置：快照目录已产生"
        );

        // ADR-039：删除经工作集（唯一写入口）→ 测试注入内存 store 的工作集
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = tianyan::session::store::SessionStore::new(db).unwrap();
        store
            .create("session-del", &tianyan::session::SessionHeader::default())
            .await
            .unwrap();
        let service = SessionService::new(
            Arc::new(MockSessionManager::with_sessions(vec![Session::new(
                "session-del",
            )])),
            Some(manager),
            Some(tianyan::agent::working_set::WorkingSetRegistry::new(Some(
                store,
            ))),
        );
        service.delete_session("session-del").await.unwrap();
        assert!(
            !snap_root.join("session-del").exists(),
            "删会话应清理快照目录（T1-12）"
        );
    }

    /// 回归：历史消息结构化转换 —— 工具调用/结果独立字段输出，
    /// 工具结果保持完整内容不截断（多字节 UTF-8 中文内容完整保留，
    /// 且不再有按字节切片导致的 panic，此前会导致 GET /sessions/{id}/messages 500）。
    #[tokio::test]
    async fn test_get_session_detail_structured_tool_parts_with_multibyte_content() {
        let chinese_result = "中文结果".repeat(300); // 900 字符 ≈ 2700 字节
        let chinese_args = "中文参数".repeat(150); // 450 字符 ≈ 1350 字节
        let msg = StructuredMessage {
            id: "msg_1".to_string(),
            parent_id: None,
            role: MessageRole::Assistant,
            parts: vec![
                Part::ToolCall {
                    id: "call_1".to_string(),
                    name: "read_file".to_string(),
                    arguments: chinese_args,
                    time: PartTime::default(),
                },
                Part::ToolResult {
                    tool_call_id: "call_1".to_string(),
                    content: chinese_result,
                    error: None,
                    time: PartTime::default(),
                },
            ],
            tokens: Default::default(),
            cost: 0.0,
            model_id: None,
            time: Default::default(),
            session_id: "session-test".to_string(),
            finish: None,
            compression_marker: false,
        };
        let mut session = Session::new("session-test");
        session.messages.push(msg);

        let service = SessionService::new(
            Arc::new(MockSessionManager::with_sessions(vec![session])),
            None,
            None,
        );

        // 不 panic；结构化输出：正文不含工具文本，工具调用与结果按 id 合并
        // 进同一张卡片，工具结果保持完整内容（不做展示层截断）
        let detail = service
            .get_session_detail("session-test")
            .await
            .expect("get_session_detail 不应失败");
        let msg = &detail.messages[0];
        assert!(
            msg.content.is_none(),
            "响应方向无纯文本字段（正文在 segments）"
        );
        assert!(msg.thinking.is_none(), "无思考 parts 时 thinking 为空");

        let calls = msg.tool_calls.as_ref().expect("应输出 tool_calls");
        assert_eq!(calls.len(), 1, "调用与结果合并为一张卡片");
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments.len(), 1800, "参数保持完整不截断");
        assert_eq!(calls[0].presentation, "read", "展示意图来自 core 默认映射");
        let result = calls[0].result.as_ref().expect("结果应合并进调用卡片");
        assert_eq!(result.len(), 3600, "工具结果保持完整内容（不截断）");
        assert!(result.starts_with("中文结果"), "中文内容完整保留");
    }

    /// 孤立工具结果（无对应 ToolCall part）仍以结果-only 卡片保留。
    #[tokio::test]
    async fn test_get_session_detail_keeps_orphan_tool_result() {
        let msg = StructuredMessage {
            id: "msg_1".to_string(),
            parent_id: None,
            role: MessageRole::Assistant,
            parts: vec![Part::ToolResult {
                tool_call_id: "call_x".to_string(),
                content: "孤立结果".to_string(),
                error: None,
                time: PartTime::default(),
            }],
            tokens: Default::default(),
            cost: 0.0,
            model_id: None,
            time: Default::default(),
            session_id: "session-test".to_string(),
            finish: None,
            compression_marker: false,
        };
        let mut session = Session::new("session-test");
        session.messages.push(msg);

        let service = SessionService::new(
            Arc::new(MockSessionManager::with_sessions(vec![session])),
            None,
            None,
        );
        let detail = service
            .get_session_detail("session-test")
            .await
            .expect("get_session_detail 不应失败");
        let calls = detail.messages[0]
            .tool_calls
            .as_ref()
            .expect("应输出 tool_calls");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_x");
        assert_eq!(calls[0].name, "", "孤立结果无工具名");
        assert_eq!(calls[0].result.as_deref(), Some("孤立结果"));
    }

    /// 跨消息合并：工具结果位于独立的 role=tool 消息（工具执行后单独
    /// 持久化），应上挂到前一条 assistant 消息的调用卡片，且原 tool 消息
    /// 不再产生空气泡。
    #[tokio::test]
    async fn test_get_session_detail_merges_result_across_messages() {
        let call_msg = StructuredMessage {
            id: "msg_1".to_string(),
            parent_id: None,
            role: MessageRole::Assistant,
            parts: vec![
                Part::Text {
                    text: "先看看目录".to_string(),
                    time: PartTime::default(),
                },
                Part::ToolCall {
                    id: "call_1".to_string(),
                    name: "list_dir".to_string(),
                    arguments: r#"{"path":"."}"#.to_string(),
                    time: PartTime::default(),
                },
            ],
            tokens: Default::default(),
            cost: 0.0,
            model_id: None,
            time: Default::default(),
            session_id: "session-test".to_string(),
            finish: None,
            compression_marker: false,
        };
        let result_msg = StructuredMessage {
            id: "msg_2".to_string(),
            parent_id: Some("msg_1".to_string()),
            role: MessageRole::Tool,
            parts: vec![Part::ToolResult {
                tool_call_id: "call_1".to_string(),
                content: r#"{"count":2}"#.to_string(),
                error: None,
                time: PartTime::default(),
            }],
            tokens: Default::default(),
            cost: 0.0,
            model_id: None,
            time: Default::default(),
            session_id: "session-test".to_string(),
            finish: None,
            compression_marker: false,
        };
        let mut session = Session::new("session-test");
        session.messages.push(call_msg);
        session.messages.push(result_msg);

        let service = SessionService::new(
            Arc::new(MockSessionManager::with_sessions(vec![session])),
            None,
            None,
        );
        let detail = service
            .get_session_detail("session-test")
            .await
            .expect("get_session_detail 不应失败");

        // 只有 1 条消息（role=tool 消息被合并消费后跳过）
        assert_eq!(detail.messages.len(), 1, "tool 结果消息应被合并后跳过");
        let msg = &detail.messages[0];
        // 正文在 segments 的 Text 段（响应方向无纯文本字段）
        let text: Vec<&str> = msg
            .segments
            .as_ref()
            .map(|s| {
                s.iter()
                    .filter_map(|x| match x {
                        crate::api::shared::types::MessageSegment::Text { text } => {
                            Some(text.as_str())
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(text, vec!["先看看目录"]);
        let calls = msg.tool_calls.as_ref().expect("应输出 tool_calls");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "list_dir");
        assert_eq!(calls[0].presentation, "search");
        assert_eq!(
            calls[0].result.as_deref(),
            Some(r#"{"count":2}"#),
            "结果应跨消息合并进调用卡片"
        );
    }

    /// 回归：assistant 空消息（唤醒轮空输出）必须保留——前端唤醒轮询以
    /// "出现新的 assistant 消息"为停止信号，过滤掉会导致轮询永不停止
    /// （指示器卡死）。渲染层 MessageBubble 已跳过空消息，保留不影响展示。
    #[tokio::test]
    async fn test_get_session_detail_keeps_empty_assistant() {
        let empty_assistant = StructuredMessage {
            id: "msg_empty".to_string(),
            parent_id: None,
            role: MessageRole::Assistant,
            parts: vec![],
            tokens: Default::default(),
            cost: 0.0,
            model_id: None,
            time: Default::default(),
            session_id: "session-test".to_string(),
            finish: None,
            compression_marker: false,
        };
        let mut session = Session::new("session-test");
        session.messages.push(empty_assistant);

        let service = SessionService::new(
            Arc::new(MockSessionManager::with_sessions(vec![session])),
            None,
            None,
        );
        let detail = service
            .get_session_detail("session-test")
            .await
            .expect("get_session_detail 不应失败");

        assert_eq!(
            detail.messages.len(),
            1,
            "assistant 空消息应保留（前端轮询停止信号）"
        );
        assert_eq!(detail.messages[0].role, MessageRole::Assistant);
        assert!(
            detail.messages[0].content.is_none(),
            "空 assistant 消息：无纯文本字段"
        );
    }

    /// 分段加载（ADR-035 §8）：游标逐页走完整链 → 拼接与全量一致（无缺、无重、
    /// 顺序正确），且每页消息携带各自链上 seq。
    #[tokio::test]
    async fn test_get_messages_page_cursor_walks_full_chain() {
        let mut session = Session::new("s1");
        for i in 0..5 {
            session.push_message(StructuredMessage::user("s1", format!("m{i}")));
        }
        let service = SessionService::new(
            Arc::new(MockSessionManager::with_sessions(vec![session])),
            None,
            None,
        );

        // 第一页（无游标 = 最近一页）：base=2 先取 [3,4]，再**继续向前**对齐到
        // 最近的 user(2) → 页 [2,3,4]（3 条 > base，页首对齐的必然结果）
        let p1 = service
            .get_messages_page("s1", None, Some(2))
            .await
            .expect("第一页");
        assert_eq!(p1.last_seq, 4);
        assert_eq!(p1.messages.len(), 3, "页必须 > base（页首继续向前找 user）");
        assert_eq!(p1.messages[0].seq, Some(2), "页首 = 真 user(2)");
        assert_eq!(p1.messages[1].seq, Some(3), "每条消息携带链上位置");
        assert_eq!(p1.messages[2].seq, Some(4));
        assert!(p1.has_more);
        assert_eq!(p1.next_before_seq, Some(2), "游标 = 本页最早一条的 seq");

        // 第二页：before=2 → base 取 [0,1] → 向前已到链头（无更早 user）→ 页 [0,1]
        let p2 = service
            .get_messages_page("s1", p1.next_before_seq, Some(2))
            .await
            .expect("第二页");
        assert_eq!(
            p2.messages.iter().map(|m| m.seq).collect::<Vec<_>>(),
            vec![Some(0), Some(1)]
        );
        assert!(!p2.has_more, "页首 0 = 已到链首，无更早历史");
        assert_eq!(p2.next_before_seq, None);

        // 拼接（由早到晚）== 全量
        let full = service.get_messages("s1").await.expect("全量");
        let mut walked: Vec<Option<i64>> = Vec::new();
        walked.extend(p2.messages.iter().map(|m| m.seq));
        walked.extend(p1.messages.iter().map(|m| m.seq));
        let full_seqs: Vec<Option<i64>> = full.messages.iter().map(|m| m.seq).collect();
        assert_eq!(walked, full_seqs, "分页拼接应与全量一致（无缺无重）");
    }

    /// 分段加载：不存在的会话 → 404（与全量路径一致）。
    ///
    /// ## （下方新增）快照与分页共用的取窗：对齐 + 触顶退化
    #[tokio::test]
    async fn test_aligned_page_aligns_to_user_and_respects_max_rows() {
        use super::{load_aligned_page, MAX_MESSAGE_PAGE_ROWS};

        // 链：u0, a1..a8, u9, a10, a11 —— 一个 user 后面挂了 8 条 assistant
        // （模拟「超长工具段」：对齐跨度可能远大于 base）
        let mut session = Session::new("s1");
        session.push_message(StructuredMessage::user("s1", "u0"));
        for i in 1..=8 {
            session.push_message(StructuredMessage::assistant("s1", format!("a{i}")));
        }
        session.push_message(StructuredMessage::user("s1", "u9"));
        session.push_message(StructuredMessage::assistant("s1", "a10"));
        session.push_message(StructuredMessage::assistant("s1", "a11"));
        let manager: Arc<dyn SessionManager> =
            Arc::new(MockSessionManager::with_sessions(vec![session]));

        // ① 分页视角（base=2，上限宽）：窗口 [a10,a11] → 继续向前对齐到 u9
        //    → 页 [u9,a10,a11]，页首是真 user（不是窗口里最早的非 user 行）。
        let page = load_aligned_page(&manager, "s1", 12, 2, MAX_MESSAGE_PAGE_ROWS)
            .await
            .expect("分页取窗");
        let seqs: Vec<i64> = page.iter().map(|(s, _)| *s).collect();
        assert_eq!(seqs, vec![9, 10, 11], "页首必须继续向前对齐到真 user");

        // ② 快照视角（上限紧到 2 行）：同一 before 位置 → 触顶退化为「最近 2 行」，
        //    页首不再对齐。快照宁可页首不对齐，也不返回一个几 MB 的页
        //    （ADR-035 §8：体积优先，更早历史由上滚补齐）。
        let snap = load_aligned_page(&manager, "s1", 12, 5, 2)
            .await
            .expect("快照取窗");
        let snap_seqs: Vec<i64> = snap.iter().map(|(s, _)| *s).collect();
        assert_eq!(snap_seqs, vec![10, 11], "触顶退化为最近 max_rows 行");
        assert!(snap.len() <= 2, "max_rows 是硬上限");
    }

    #[tokio::test]
    async fn test_get_messages_page_missing_session_not_found() {
        let service = SessionService::new(
            Arc::new(MockSessionManager::with_sessions(vec![])),
            None,
            None,
        );
        let err = service
            .get_messages_page("ghost", None, Some(10))
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::api::shared::error::ApiError::NotFound(_)),
            "不存在的会话应 404: {err:?}"
        );
    }
    /// 带工具调用的 assistant 消息（与 `tool_result_msg` 按 call_id 配对）。
    fn assistant_with_call(sid: &str, call_id: &str, text: &str) -> StructuredMessage {
        let mut msg = StructuredMessage::assistant(sid, text);
        msg.parts.push(Part::ToolCall {
            id: call_id.to_string(),
            name: "read_file".to_string(),
            arguments: "{}".to_string(),
            time: PartTime::default(),
        });
        msg
    }

    /// 工具结果消息（role=tool + ToolResult part）。
    fn tool_result_msg(sid: &str, call_id: &str, text: &str) -> StructuredMessage {
        let mut msg = StructuredMessage::assistant(sid, "");
        msg.role = MessageRole::Tool;
        msg.parts = vec![Part::ToolResult {
            tool_call_id: call_id.to_string(),
            content: text.to_string(),
            error: None,
            time: PartTime::default(),
        }];
        msg
    }

    /// 回归（用户实测：「长时间不看再切回，整个页面只剩压缩点」）。
    ///
    /// 压缩点是 **user 锚定**的（ADR-053：全 system 请求会被上游拒），但它不是
    /// 「用户发言」。页首对齐到 user 时必须跳过它 —— 否则压缩点之后还没有新消息
    /// 时，窗口里唯一的 user 就是压缩点，整页被切成「只有压缩点一条」，前面几十
    /// 条历史全被丢掉（`has_more` 虽有值，用户看到的就是一片空 + 一张摘要卡）。
    #[tokio::test]
    async fn test_get_messages_page_does_not_align_to_compression_marker() {
        use tianyan::session::store::SessionStore;
        use tianyan::session::SessionHeader;
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = SessionStore::new(db).unwrap();
        store.create("s1", &SessionHeader::default()).await.unwrap();
        let registry = tianyan::agent::working_set::WorkingSetRegistry::new(Some(store.clone()));
        let ws = registry.ensure("s1").await.unwrap();
        let mut marker = StructuredMessage::user("s1", "[对话摘要] 以下是摘要");
        marker.compression_marker = true;
        let chain = [
            StructuredMessage::user("s1", "u0"),      // seq 0
            StructuredMessage::assistant("s1", "a1"), // seq 1
            StructuredMessage::user("s1", "u2"),      // seq 2
            StructuredMessage::assistant("s1", "a3"), // seq 3
            marker,                                   // seq 4：压缩点（user 锚定）
            StructuredMessage::assistant("s1", "a5"), // seq 5
        ];
        for m in &chain {
            ws.append(m, true).await.unwrap();
        }
        let manager: Arc<dyn SessionManager> = Arc::new(
            tianyan::session::PersistentSessionManager::new(store.clone()),
        );
        let service = SessionService::new(manager, None, None);
        // 窗口 [3,4,5] 里唯一的 user 是压缩点(4)：必须跳过它、向前对齐到真 user(2)，
        // 把压缩点之前的历史一并带出来。
        let p1 = service
            .get_messages_page("s1", None, Some(3))
            .await
            .unwrap();
        let seqs: Vec<i64> = p1.messages.iter().filter_map(|m| m.seq).collect();
        assert_eq!(
            seqs,
            vec![2, 3, 4, 5],
            "页首必须是真 user(2) 而不是压缩点(4)（修复前是 [4, 5]）"
        );
        assert!(p1.has_more, "压缩点之前还有更早历史，必须可上滚");
    }

    /// 分段加载 user 对齐（ADR-035 §8 修订）：页首恒为 user；"调用|结果"对
    /// 不被分页切开（窗口内 / 跨窗口两条路径都覆盖）。
    #[tokio::test]
    async fn test_get_messages_page_aligns_to_user() {
        use tianyan::session::store::SessionStore;
        use tianyan::session::SessionHeader;
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = SessionStore::new(db).unwrap();
        store.create("s1", &SessionHeader::default()).await.unwrap();
        // ADR-039/040：写路径唯一入口 = 工作集（SessionStore 破坏性写已降 pub(crate)）
        let registry = tianyan::agent::working_set::WorkingSetRegistry::new(Some(store.clone()));
        let ws = registry.ensure("s1").await.unwrap();
        let chain = [
            StructuredMessage::user("s1", "u0"),      // seq 0
            assistant_with_call("s1", "c1", "a1"),    // seq 1
            tool_result_msg("s1", "c1", "r1"),        // seq 2
            StructuredMessage::assistant("s1", "a3"), // seq 3
            StructuredMessage::user("s1", "u4"),      // seq 4
            assistant_with_call("s1", "c2", "a5"),    // seq 5
            tool_result_msg("s1", "c2", "r2"),        // seq 6
            StructuredMessage::assistant("s1", "a7"), // seq 7
        ];
        for m in &chain {
            ws.append(m, true).await.unwrap();
        }
        let manager: Arc<dyn SessionManager> = Arc::new(
            tianyan::session::PersistentSessionManager::new(store.clone()),
        );
        let service = SessionService::new(manager, None, None);
        // 页 1：窗口 [5,6,7] 无 user → 向前找最近 user = 4 → 页 [4..7]
        let p1 = service
            .get_messages_page("s1", None, Some(3))
            .await
            .unwrap();
        let s1: Vec<i64> = p1.messages.iter().filter_map(|m| m.seq).collect();
        assert_eq!(s1, vec![4, 5, 7], "页首 = user(4)；结果(6)并入调用卡");
        let call2 = p1
            .messages
            .iter()
            .find(|m| m.seq == Some(5))
            .and_then(|m| m.tool_calls.as_deref())
            .and_then(|calls| calls.first())
            .expect("seq5 调用卡");
        assert!(
            call2.result.is_some(),
            "调用与结果必须同页合并（不被切开的直接判据）"
        );
        assert_eq!(p1.next_before_seq, Some(4));
        // 页 2：窗口 [1,2,3] 无 user → 向前找最近 user = 0 → 页 [0..3]
        let p2 = service
            .get_messages_page("s1", p1.next_before_seq, Some(3))
            .await
            .unwrap();
        let s2: Vec<i64> = p2.messages.iter().filter_map(|m| m.seq).collect();
        assert_eq!(s2, vec![0, 1, 3], "页首 = user(0)；结果(2)并入调用卡");
        let call1 = p2
            .messages
            .iter()
            .find(|m| m.seq == Some(1))
            .and_then(|m| m.tool_calls.as_deref())
            .and_then(|calls| calls.first())
            .expect("seq1 调用卡");
        assert!(call1.result.is_some(), "跨窗口查找路径同样不切开调用与结果");
        assert_eq!(p2.next_before_seq, None, "页首 0 = 已到链首");
        assert!(!p2.has_more);
    }
    /// 基准窗口头恰好是 user，也要**继续向前**找（窗口内的 user 不作数）。
    ///
    /// 链：u0,a1,a2,u3,a4,a5；base=3 → 基准窗口 [3,4,5]。旧实现"窗口里有 user
    /// 就用它"会停在 3；新语义必须越过它继续往前，找到真 user(0) → 页 = 全链。
    #[tokio::test]
    async fn test_get_messages_page_user_at_window_head() {
        use tianyan::session::store::SessionStore;
        use tianyan::session::SessionHeader;
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = SessionStore::new(db).unwrap();
        store.create("s1", &SessionHeader::default()).await.unwrap();
        // ADR-039/040：写路径唯一入口 = 工作集（SessionStore 破坏性写已降 pub(crate)）
        let registry = tianyan::agent::working_set::WorkingSetRegistry::new(Some(store.clone()));
        let ws = registry.ensure("s1").await.unwrap();
        for m in [
            StructuredMessage::user("s1", "u0"),      // seq 0
            StructuredMessage::assistant("s1", "a1"), // seq 1
            StructuredMessage::assistant("s1", "a2"), // seq 2
            StructuredMessage::user("s1", "u3"),      // seq 3
            StructuredMessage::assistant("s1", "a4"), // seq 4
            StructuredMessage::assistant("s1", "a5"), // seq 5
        ] {
            ws.append(&m, true).await.unwrap();
        }
        let manager: Arc<dyn SessionManager> = Arc::new(
            tianyan::session::PersistentSessionManager::new(store.clone()),
        );
        let service = SessionService::new(manager, None, None);
        // 基准窗口 [3,4,5]（头是 user 3）→ 继续向前找到 user(0) → 页 = [0..5]
        let p = service
            .get_messages_page("s1", None, Some(3))
            .await
            .unwrap();
        let seqs: Vec<i64> = p.messages.iter().filter_map(|m| m.seq).collect();
        assert_eq!(seqs, vec![0, 1, 2, 3, 4, 5], "页首必须是更早的那条真 user");
        assert!(!p.has_more, "页首已经到链头");
        assert_eq!(p.next_before_seq, None);
    }
    /// 全链无 user（无用户消息的会话）→ 整段兜底 + 到链首。
    #[tokio::test]
    async fn test_get_messages_page_no_user_chain_head_fallback() {
        use tianyan::session::store::SessionStore;
        use tianyan::session::SessionHeader;
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = SessionStore::new(db).unwrap();
        store.create("s1", &SessionHeader::default()).await.unwrap();
        // ADR-039/040：写路径唯一入口 = 工作集（SessionStore 破坏性写已降 pub(crate)）
        let registry = tianyan::agent::working_set::WorkingSetRegistry::new(Some(store.clone()));
        let ws = registry.ensure("s1").await.unwrap();
        for m in [
            StructuredMessage::assistant("s1", "a0"),
            StructuredMessage::assistant("s1", "a1"),
            StructuredMessage::assistant("s1", "a2"),
            StructuredMessage::assistant("s1", "a3"),
            StructuredMessage::assistant("s1", "a4"),
            StructuredMessage::assistant("s1", "a5"),
        ] {
            ws.append(&m, true).await.unwrap();
        }
        let manager: Arc<dyn SessionManager> = Arc::new(
            tianyan::session::PersistentSessionManager::new(store.clone()),
        );
        let service = SessionService::new(manager, None, None);
        // 窗口 [3,4,5] 无 user、更早亦无 user → 整段 [0..5] 兜底
        let p = service
            .get_messages_page("s1", None, Some(3))
            .await
            .unwrap();
        let seqs: Vec<i64> = p.messages.iter().filter_map(|m| m.seq).collect();
        assert_eq!(seqs, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(p.next_before_seq, None, "页首 0 = 已到链首");
        assert!(!p.has_more);
    }

    /// 会话级模型选择：校验（provider/model/thinking）+ 经工作集写入会话头部。
    #[tokio::test]
    async fn test_update_model_selection_validates_and_persists() {
        use crate::api::sessions::types::UpdateSessionModelRequest;
        use tianyan::session::store::SessionStore;
        use tianyan::session::SessionHeader;
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = SessionStore::new(db).unwrap();
        store.create("s1", &SessionHeader::default()).await.unwrap();
        let registry = tianyan::agent::working_set::WorkingSetRegistry::new(Some(store.clone()));
        let manager: Arc<dyn SessionManager> = Arc::new(
            tianyan::session::PersistentSessionManager::new(store.clone()),
        );
        let service = SessionService::new(manager.clone(), None, Some(registry));

        // mock 配置：一个 provider（含支持思考档位的 chat 模型）
        let mut config = tianyan::config::TianyanConfig::default();
        config.models = tianyan::config::ModelsConfig {
            providers: vec![tianyan::config::ProviderConfig {
                name: "mock".to_string(),
                endpoint: "http://localhost:11434/v1".to_string(),
                api_key: Some("test-key".to_string()),
                enabled: true,
                models: vec![tianyan::config::ModelEntry {
                    name: "glm-x".to_string(),
                    capabilities: vec![tianyan::config::ModelCapability::Chat],
                    reasoning_efforts: Some(vec!["low".to_string(), "high".to_string()]),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };

        // 正常路径：写会话头部（读回可见）
        let selection = service
            .update_model_selection(
                "s1",
                UpdateSessionModelRequest {
                    provider: "mock".to_string(),
                    model: "glm-x".to_string(),
                    thinking: Some("high".to_string()),
                },
                &config,
            )
            .await
            .unwrap();
        assert_eq!(selection.provider, "mock");
        assert_eq!(selection.thinking.as_deref(), Some("high"));
        let session = manager.get_session("s1").await.unwrap().unwrap();
        assert_eq!(
            session
                .header
                .model_selection
                .as_ref()
                .map(|s| s.model.as_str()),
            Some("glm-x"),
            "选择应持久化到会话头部"
        );
        let read_back = service.get_model_selection("s1").await.unwrap();
        assert_eq!(
            read_back,
            Some(selection.clone()),
            "读取接口应返回写入的选择"
        );

        // 未知 provider → 400
        let err = service
            .update_model_selection(
                "s1",
                UpdateSessionModelRequest {
                    provider: "ghost".to_string(),
                    model: "glm-x".to_string(),
                    thinking: None,
                },
                &config,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::api::shared::error::ApiError::BadRequest(_)),
            "未知 provider 应 400: {err:?}"
        );

        // 未知思考档位 → 400
        let err = service
            .update_model_selection(
                "s1",
                UpdateSessionModelRequest {
                    provider: "mock".to_string(),
                    model: "glm-x".to_string(),
                    thinking: Some("medium".to_string()),
                },
                &config,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::api::shared::error::ApiError::BadRequest(_)),
            "未声明档位应 400: {err:?}"
        );

        // 不存在会话 → 404
        let err = service
            .update_model_selection(
                "ghost-session",
                UpdateSessionModelRequest {
                    provider: "mock".to_string(),
                    model: "glm-x".to_string(),
                    thinking: None,
                },
                &config,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::api::shared::error::ApiError::NotFound(_)),
            "不存在会话应 404: {err:?}"
        );
    }
}
