//! 会话工作集（ADR-035）：会话级物化上下文缓存与生命周期管理。
//!
//! 定位（ADR-035 §0）：
//! - **非第二权威**：SQLite 会话表仍是唯一权威，工作集是缓存——可随时卸载重建，
//!   任何不一致以库为准（`ensure` 每次做廉价新鲜度校验，发现库尾变化即重建）。
//! - **非新存储抽象**：不新增持久化，读写仍经 [`SessionStore`]。
//! - **per-session 锁的唯一持有者**：ADR-013 串行化的锁表由本注册表承载
//!   （`lock` 排队 / `try_lock` 幂等两种获取方式，见 [`WorkingSetRegistry`]）。
//!
//! 解决的问题（ADR-035 背景）：每轮入口全量 `load_and_build_state`、轮之间不共享、
//! 读取进度靠旁路水位记账。工作集把「会话内存态」从「一轮」提升到「一会话」，
//! 并以 `last_consumed_seq` 表达「读到哪了」（推导值，非独立水位）。
//!
//! 内存布局说明：工作集当前保留**完整链**（与 ADR-027 的「内存态不裁剪」一致——
//! 快照索引与回退依赖完整链长度）；「只物化压缩点后」的内存优化需同时改造快照
//! 索引与回退路径，留待后续批次（ADR-035 §2 修订）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex as TokioMutex, OwnedMutexGuard, RwLock};

use crate::agent::session_state::SessionState;
use crate::common::error::{Result, TianyanError};
use crate::common::types::{MessageRole, StructuredMessage};
use crate::session::store::SessionStore;

/// 工作集空闲失效时长（ADR-035 §7）：超过此时长未活动 → 卸载（纯缓存语义）。
pub const WORKING_SET_IDLE_TTL: Duration = Duration::from_secs(30 * 60);

/// 会话锁表清理阈值（超过后清理无持有者条目，防长驻服务内存泄漏）。
const LOCK_PRUNE_THRESHOLD: usize = 256;

/// 机会式空闲清扫的最小间隔（避免每次 `ensure` 都遍历工作集表）。
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// 单会话工作集：物化上下文 + 读取进度 + 活动时间。
/// 边界消息推送回调（System 通知 / 压缩点落库后触发；ADR-028「落库即推送」）。
///
/// core 不感知具体通道（ADR-028 原则）：实现由装配层注入（server 侧复用
/// `event_push` 的映射与广播）。未注入 = 不推送（纯库场景 / 单测）。
pub type BoundaryPushCallback = Arc<dyn Fn(&str, &StructuredMessage) + Send + Sync>;

/// 回调槽：注册表与**所有**工作集共享同一实例——支持「先建工作集、后注入
/// 回调」的装配顺序（server 侧 `working_sets` 早于事件通道创建），注入后
/// 对已加载与后续新建的工作集一并生效。
#[derive(Default)]
pub struct BoundaryPushSlot {
    cb: std::sync::RwLock<Option<BoundaryPushCallback>>,
}

impl BoundaryPushSlot {
    /// 取当前回调（未注入返回 `None`）。
    fn get(&self) -> Option<BoundaryPushCallback> {
        self.cb.read().ok().and_then(|g| g.clone())
    }

    /// 注入/替换回调。
    fn set(&self, cb: BoundaryPushCallback) {
        if let Ok(mut g) = self.cb.write() {
            *g = Some(cb);
        }
    }
}

/// 单会话工作集：物化上下文 + 读取进度 + 活动时间。
pub struct SessionWorkingSet {
    session_id: String,
    store: Arc<SessionStore>,
    /// 会话内存态（完整链；`load_and_build_state` 的返回源）。
    state: Arc<RwLock<SessionState>>,
    /// 会话头部镜像（title / working_directory / 前缀快照）——写入收口 ③ 的
    /// 读改写基准（与库同步的唯一副本）。
    header: RwLock<crate::session::SessionHeader>,
    /// 库尾 seq（-1 = 无消息）。与 `state.structured_messages` 同源推进。
    last_seq: AtomicI64,
    /// **段起点 seq**（ADR-035 §2：段 = 最近压缩点 → 现在；无压缩点时为 0）。
    /// 不变式：`段内第 i 条的 seq = start_seq + i`（段 = 完整链的后缀）。
    start_seq: AtomicI64,
    /// 最后一次被 loop 消费到的上界（ADR-035 §4：读取进度的推导值，
    /// 供「轮边界续跑判定」与「唤醒幂等」使用；非独立水位机制）。
    last_consumed_seq: AtomicI64,
    /// **通知已交付水位**：`seq <= notice_cursor` 的后台通知不再触发唤醒。
    ///
    /// 与 `last_consumed_seq` **分离**：那条是「读到哪」（供上下文注入与续跑判定），
    /// 这条是「已交付 / 已汇总过」（供唤醒判据）。两条分开才有 at-least-once ——
    /// 合成一条就必然在「注入之后、请求返回之前」丢通知（2026-12-14 复盘 §7.7）。
    ///
    /// `-1` = 尚未初始化；加载时按**库尾**起算（从今天算账，见 `rebuild`）。
    /// 持久化在 `session_meta.notice_cursor`（迁移 v9），重建时读回。
    notice_cursor: AtomicI64,
    /// **本轮已注入、尚未确认交付**的通知上界（`-1` = 无）。P2-3 的 in-flight 记账。
    ///
    /// 与 `notice_cursor` 的分工：这里只记账、不动持久水位；轮的收尾
    /// （`Agent::finish_turn`）才决定「确认交付」还是「丢弃重投」。
    /// 这就是 at-least-once 的实现点——注入之后请求若没返回，水位没动，
    /// 通知下次仍会被投递。
    pending_notice_upto: AtomicI64,
    /// 最后活动时间（空闲卸载判定）。
    last_activity: TokioMutex<Instant>,
    /// `append` 与 `ensure_fresh` 的串行化锁。
    ///
    /// 为什么需要：`append` 的三步（落库 → 内存 push → 推进 `last_seq`）跳越 await
    /// 点。并发写者（后台任务完成通知在会话锁外 `persist_system_message`）若在
    /// 中间触发 `ensure_fresh` 的比对，会看到 db_last 已前移而 `last_seq` 还没推进
    /// → 误报「写侧收口违规」+ 重建（段里已含该消息）→ 原 append 恢复后再 push
    /// 一次 → 重复条目 + `seq = start_seq + idx` 映射整体错位。
    /// `ensure_fresh` 的比对与重建也在这把锁内，两端就串成一条。
    append_lock: TokioMutex<()>,
    /// 边界消息推送回调槽（与注册表共享同一实例，见 [`BoundaryPushSlot`]）。
    boundary_push: Arc<BoundaryPushSlot>,
}

impl SessionWorkingSet {
    /// 创建空工作集（内部使用；加载经 [`WorkingSetRegistry::ensure`]）。
    fn new(
        session_id: &str,
        store: Arc<SessionStore>,
        boundary_push: Arc<BoundaryPushSlot>,
    ) -> Self {
        Self {
            session_id: session_id.to_string(),
            store,
            state: Arc::new(RwLock::new(SessionState::new(session_id))),
            header: RwLock::new(crate::session::SessionHeader::default()),
            last_seq: AtomicI64::new(-1),
            start_seq: AtomicI64::new(0),
            last_consumed_seq: AtomicI64::new(-1),
            notice_cursor: AtomicI64::new(-1),
            pending_notice_upto: AtomicI64::new(-1),
            last_activity: TokioMutex::new(Instant::now()),
            append_lock: TokioMutex::new(()),
            boundary_push,
        }
    }

    /// 会话 ID。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// 会话内存态句柄（`load_and_build_state` 的返回源）。
    pub fn state(&self) -> Arc<RwLock<SessionState>> {
        self.state.clone()
    }

    /// 库尾 seq（-1 = 无消息）。
    pub fn last_seq(&self) -> i64 {
        self.last_seq.load(Ordering::SeqCst)
    }

    /// 最后一次被 loop 消费到的上界。
    pub fn last_consumed_seq(&self) -> i64 {
        self.last_consumed_seq.load(Ordering::SeqCst)
    }

    /// 标记「已消费到 seq」（轮组装/增量注入后调用）。
    ///
    /// 单调不回退：并发/乱序调用不会把进度推回（防止重复投递）。
    pub fn mark_consumed(&self, seq: i64) {
        let mut current = self.last_consumed_seq.load(Ordering::SeqCst);
        while seq > current {
            match self.last_consumed_seq.compare_exchange(
                current,
                seq,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// 是否有「未被消费的新消息」（续跑判定 / 唤醒幂等的唯一依据）。
    pub fn has_unconsumed(&self) -> bool {
        self.last_seq() > self.last_consumed_seq()
    }

    /// 已交付的通知水位（`-1` = 尚未初始化）。
    pub fn notice_cursor(&self) -> i64 {
        self.notice_cursor.load(Ordering::SeqCst)
    }

    /// 是否存在「**通知类**消息尚未交付」——唤醒判据的唯一依据。
    ///
    /// 与 [`Self::has_unconsumed`] 的分工：那条回答「有没有我没读到的消息」（含本轮
    /// 自己刚写的 assistant / tool），只适合做上下文注入；**不能**用它判断要不要
    /// 起一轮。2026-12-14 实测：正常轮末也判成「有未读」，于是每轮结束都接力起一轮
    /// （41 次唤醒轮 vs 20 次用户轮）。
    ///
    /// 判据只看通知类消息（`is_event_notice`：system + `[后台任务`/`[后台命令`/
    /// `[后台服务` 前缀），其余一律不算待办。
    ///
    /// 推进它的记账点有**两处**，缺一不可：① `assemble_context`（历史已把库尾之前的
    /// 通知放进上下文 → 记为交付候选）；② `inject_pending_if_any`（组装之后新落库
    /// → 注入并记账）。两处都只记账，由 `Agent::finish_turn` 在轮成功收尾时确认。
    /// 只有 ② 而漏掉 ①，装配前落库的通知就永远确认不了 → 判据恒真 → 无限唤醒
    /// （2026-12-14 实测，见 ADR-035「组装即交付候选」）。
    pub async fn has_pending_notice(&self) -> bool {
        let cursor = self.notice_cursor();
        self.delta_since(cursor)
            .await
            .iter()
            .any(|(_, m)| crate::agent::background::is_event_notice(m))
    }

    /// 轮**成功收尾**时前推通知水位并落库（单调，不回退）。
    ///
    /// 取消 / 失败**不得**调用：那正是「注入即消费」丢通知的入口——注入之后请求
    /// 若没返回，模型从未读到通知，而水位已越过，它再也不会被投递（at-most-once）。
    ///
    /// 调用点：`Agent::finish_turn`（唯一收尾出口），参数取
    /// [`Self::pending_notice_upto`]。
    ///
    /// # Errors
    /// * 落库失败时透传（内存值已前推：宁可下次多汇总一次，也不丢）。
    pub async fn commit_notice_cursor(&self, upto: i64) -> Result<()> {
        if upto <= self.notice_cursor() {
            return Ok(());
        }
        self.notice_cursor.store(upto, Ordering::SeqCst);
        self.store.set_notice_cursor(&self.session_id, upto).await
    }

    /// 记录「本轮已注入、尚未确认交付」的通知上界（只记账，不动持久水位）。
    ///
    /// 与 [`Self::commit_notice_cursor`] 的分工就是 at-least-once 的关键：注入时
    /// 只记账，收尾时才决定确认还是丢弃。若注入即前推水位，那么「注入之后、请求
    /// 返回之前」被取消的那条通知会被永久当成已交付（at-most-once 的丢消息通道）。
    pub fn note_notice_injected(&self, seq: i64) {
        let mut current = self.pending_notice_upto.load(Ordering::SeqCst);
        while seq > current {
            match self.pending_notice_upto.compare_exchange(
                current,
                seq,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// 本轮待确认的通知上界（`None` = 本轮没有注入过通知）。
    pub fn pending_notice_upto(&self) -> Option<i64> {
        let v = self.pending_notice_upto.load(Ordering::SeqCst);
        if v < 0 {
            None
        } else {
            Some(v)
        }
    }

    /// 清空本轮记账（确认交付后 / 取消丢弃后都调，幂等）。
    pub fn clear_pending_notice(&self) {
        self.pending_notice_upto.store(-1, Ordering::SeqCst);
    }

    /// 刷新活动时间（任何读写路径调用）。
    pub async fn touch(&self) {
        *self.last_activity.lock().await = Instant::now();
    }

    /// 空闲判定（超过 ttl 未活动）。
    pub async fn is_idle(&self, ttl: Duration) -> bool {
        self.last_activity.lock().await.elapsed() > ttl
    }

    /// 空闲判定的**同步快照**（`try_lock`，不 await）。
    ///
    /// 供注册表清扫在持 `sets` 锁时调用：`is_idle().await` 会被一个正在 `touch`
    /// 的会话卡住，连带阻塞全注册表的 `ensure` / `get` / `remove`。拿不到锁
    /// （有人正在 touch）→ 视为「非空闲」。
    fn idle_snapshot(&self, ttl: Duration, now: Instant) -> bool {
        match self.last_activity.try_lock() {
            Ok(guard) => now.saturating_duration_since(*guard) > ttl,
            Err(_) => false,
        }
    }

    /// 从库重建工作集（缓存丢失/新鲜度不符时调用）。
    ///
    /// 语义：**重建即视为「已读到库尾」**（ADR-035 §4）——重启/卸载后首次组装
    /// 必然读到库尾，历史通知因此不会被当作「未消费」而重放（T1-24 的
    /// 「不重现」在这一层兑现）。
    ///
    /// **只读段，不读全链**：段 = 「最近压缩点 → 链尾」（ADR-035 §2），压缩点前的
    /// 历史本就不驻留内存。此前实现是 `store.load()` 把**全链**读出来再
    /// `split_off(start_seq)` 丢掉前缀——1300+ 条消息的会话每次 rebuild 白读一遍
    /// 全链（回退 / 压缩 / 删消息都经过这里，实测回退 465 ms 里占上百毫秒）。
    /// 现在先取链尾 seq 与最后一个压缩点，再按区间只读段。
    ///
    /// 保底：段长度与 `[压缩点, 链尾]` 不符（seq 有洞 / 压缩点定位漂移）时退回
    /// 全量加载——**正确性由位置即 seq 不变式（ADR-027）承担，这里只是省读**。
    pub(crate) async fn rebuild(&self) -> Result<()> {
        let header = self
            .store
            .header(&self.session_id)
            .await?
            .unwrap_or_default();
        let db_last = self.store.last_seq(&self.session_id).await?;
        let start_seq = self
            .store
            .last_marker_seq(&self.session_id)
            .await?
            .unwrap_or(0);
        let expect = if db_last < 0 {
            0
        } else {
            (db_last - start_seq + 1).max(0) as usize
        };
        let mut seg: Vec<StructuredMessage> = if expect == 0 {
            Vec::new()
        } else {
            self.store
                .load_from(&self.session_id, start_seq)
                .await?
                .into_iter()
                .map(|(_seq, m)| m)
                .collect()
        };
        // 保底：段读结果与区间长度不符 → 退回全量加载（慢但正确）
        let (start_seq, db_last) = if seg.len() == expect {
            (start_seq, db_last)
        } else {
            let full = self
                .store
                .load(&self.session_id)
                .await?
                .map(|(_h, m)| m)
                .unwrap_or_default();
            let start = full.iter().rposition(|m| m.compression_marker).unwrap_or(0) as i64;
            tracing::warn!(
                session = %self.session_id,
                got = seg.len(),
                expect,
                "工作集段读与链尾不一致，退回全量加载"
            );
            let last = full.len() as i64 - 1;
            seg = full[start as usize..].to_vec();
            (start, last)
        };
        let injectable = header.injectable_snapshot.clone().unwrap_or_default();
        {
            let mut st = self.state.write().await;
            // 段 = 完整链的后缀（全链按 seq 升序 → 段内索引 == seq - start_seq）
            st.structured_messages = seg;
            // 前缀快照随会话固化（ADR-012/030）：有快照则恢复，无快照留空待首轮填充
            if !injectable.soul.is_empty() || !injectable.rules_and_experiences.is_empty() {
                st.injectable_context = injectable;
            }
            st.last_activity = Instant::now();
        }
        *self.header.write().await = header;
        self.start_seq.store(start_seq, Ordering::SeqCst);
        self.last_seq.store(db_last, Ordering::SeqCst);
        self.last_consumed_seq.store(db_last, Ordering::SeqCst);
        // 通知水位：库里有就读回；没有（引入本列之前的旧会话）就按**库尾**起算并
        // 写回——「从今天算账」，不把历史通知全部当成待交付重放（否则升级后第一次
        // 打开旧会话就会冒出一串历史汇总）。读写失败只告警：内存值仍可用，
        // 下次 rebuild 会再试。
        let notice_cursor = match self.store.notice_cursor(&self.session_id).await {
            Ok(Some(c)) => c,
            Ok(None) => {
                if let Err(e) = self
                    .store
                    .set_notice_cursor(&self.session_id, db_last)
                    .await
                {
                    tracing::warn!(
                        session = %self.session_id,
                        error = %e,
                        "初始化通知水位失败（本次按库尾起算）"
                    );
                }
                db_last
            }
            Err(e) => {
                tracing::warn!(
                    session = %self.session_id,
                    error = %e,
                    "读取通知水位失败（本次按库尾起算）"
                );
                db_last
            }
        };
        self.notice_cursor.store(notice_cursor, Ordering::SeqCst);
        Ok(())
    }

    /// **违规检测器**（廉价：一次 `MAX(seq)` 查询）：库尾与缓存不符 → 重建 + 告警。
    ///
    /// 定位：写路径**全部**收口到工作集（§3 四类）后，一致性由「单一写入口」
    /// 保证——本检查不再承担正确性，只是"有写路径绕过工作集"的**架构违规
    /// 探测器**（warn 日志 + 重建兜底）。正常运行时不应触发。
    ///
    /// 已知局限（为何不能当正确性机制）：`MAX(seq)` 是弱信号——`rewrite` 到
    /// **相同长度**、或两个写操作在窗口内相互抵消（delete+redo 复原长度）时
    /// 检测不到；仅 header 变化也不在信号内。故**不得**用它替代写侧收口。
    async fn ensure_fresh(&self) -> Result<()> {
        // 与 `append` 同一把锁（见字段文档）：append 的三步跳 await 点，比对若
        // 落在中间会误判「有写路径绕过工作集」并重建（随后原 append 再 push →
        // 重复条目）。持锁后 append 要么已完成（db_last == last_seq，不重建），
        // 要么尚未开始（重建后 append 再 append 一次——顺序也正确）。
        let _guard = self.append_lock.lock().await;
        let db_last = self.store.last_seq(&self.session_id).await?;
        if db_last != self.last_seq() {
            tracing::warn!(
                session = %self.session_id,
                cached = self.last_seq(),
                db = db_last,
                "工作集与库不一致（有写路径绕过工作集？ADR-035 写侧收口违规），已重建兜底"
            );
            self.rebuild().await?;
        }
        Ok(())
    }

    /// 固化「本轮实际生效」的会话级模型选择（不存在则创建会话行）。
    ///
    /// 为什么单独一个方法而不是让调用方自己 `update_header`：会话行可能**尚未落库**
    /// —— 首轮就是这种情形（模型/思考强度在第一轮就已确定，而 `session_meta` 要等
    /// 第一条消息写入才出现）。`update_header` 走纯 UPDATE，这里会对不存在的行返回
    /// not_found，用户的选择就只留在内存里（重启回落 default）。
    ///
    /// 值未变化时**不写**：`update_header` 会落库并可能触发前缀快照同步，值没变时
    /// 不该产生写放大（每轮都会调用一次）。
    pub async fn upsert_model_selection(
        &self,
        selection: crate::session::types::SessionModelSelection,
    ) -> Result<()> {
        let mut h = self.header.write().await;
        if h.model_selection.as_ref() == Some(&selection) {
            return Ok(());
        }
        h.model_selection = Some(selection);
        self.store.upsert_header(&self.session_id, &h).await
    }

    /// 追加消息（写入收口 ①，ADR-035 §3）：落库（原子取号）→ 更新缓存 → 返回 seq。
    ///
    /// `index_fts = false` 用于子智能体会话（ADR-026：不索引 FTS）。
    pub async fn append(&self, msg: &StructuredMessage, index_fts: bool) -> Result<i64> {
        // 三步（落库 → 内存 push → 推进 last_seq）对外原子：见 `append_lock` 字段文档。
        // 锁在回调之前释放（回调可能重入工作集，如再 `ensure`，持锁回调会自死锁）。
        let seq = {
            let _guard = self.append_lock.lock().await;
            let seq = if index_fts {
                self.store.append_message(&self.session_id, msg).await?
            } else {
                self.store
                    .append_message_no_fts(&self.session_id, msg)
                    .await?
            };
            let mut st = self.state.write().await;
            st.structured_messages.push(msg.clone());
            st.last_activity = Instant::now();
            drop(st);
            // 按**库返回的**真实 seq 落位（此前自推 `last_seq()+1`：绕过工作集的
            // 直写/并发写会让自推值与库实际分配值错位）。
            //
            // `fetch_max` 而非 `store`：并发 append 完成顺序不保证与取号顺序
            // 一致——`store` 会把已推进的库尾回拨（漏判 `has_pending_notice`）。
            self.last_seq.fetch_max(seq, Ordering::SeqCst);
            seq
        };
        // ADR-028「落库即推送」（ADR-035 §3 补记）：写侧收口后所有写入经工作集，
        // 边界消息（System 通知 / 压缩点）的推送改挂此处——与旧
        // `BroadcastingSessionManager` 同门控、同映射（core 不感知通道，
        // 回调由装配层注入；见 [`BoundaryPushSlot`]）。
        if msg.role == MessageRole::System || msg.compression_marker {
            if let Some(cb) = self.boundary_push.get() {
                cb(&self.session_id, msg);
            }
        }
        Ok(seq)
    }

    /// 取「某个 seq 之后」的增量条目（轮边界续跑注入，ADR-035 §4）。
    ///
    /// 传入值早于段起点（ctx 落后于一个压缩点）时返回**整段**（下一次组装
    /// 本就以段为口径，不会重复）。
    pub async fn delta_since(&self, seq: i64) -> Vec<(i64, StructuredMessage)> {
        let st = self.state.read().await;
        let start_seq = self.start_seq();
        // 段内索引 = seq + 1 - start_seq（clamp 到 0：seq 早于段起点 → 整段）
        let start_idx = (seq + 1 - start_seq).max(0) as usize;
        if start_idx >= st.structured_messages.len() {
            return Vec::new();
        }
        st.structured_messages[start_idx..]
            .iter()
            .enumerate()
            .map(|(i, m)| ((start_seq + start_idx as i64 + i as i64), m.clone()))
            .collect()
    }

    /// 段内消息条数（组装/压缩判定口径）。
    ///
    /// 注意：段化后**不是**完整链长度——全链长度用 `last_seq() + 1`。
    pub async fn message_count(&self) -> usize {
        self.state.read().await.structured_messages.len()
    }

    /// 段起点 seq（完整链上最近压缩点的位置；无压缩点为 0）。
    pub fn start_seq(&self) -> i64 {
        self.start_seq.load(Ordering::SeqCst)
    }

    /// 读**完整链**（不受段化影响）：段只物化「最近压缩点 → 现在」，而回退 /
    /// 重做这类全链操作需要完整历史（含压缩点之前）。
    ///
    /// 供排他事务 [`WorkingSetRegistry::with_session_exclusive`] 内的读基准使用——
    /// 调用方须已持会话锁，否则读到的是库的瞬时状态、与后续写入不成事务。
    pub async fn full_chain(&self) -> Result<Vec<StructuredMessage>> {
        Ok(self
            .store
            .load(&self.session_id)
            .await?
            .map(|(_header, messages)| messages)
            .unwrap_or_default())
    }

    /// 按**消息 ID** 定位其在完整链上的 seq（`None` = 该会话无此消息）。
    ///
    /// 走覆盖索引的一条查询，**不读全链**——排他事务内的锚点定位用这个，
    /// 而不是 `full_chain().iter().position(..)`（后者要把整条链读进内存）。
    ///
    /// # Errors
    /// * 库查询失败时透传。
    pub async fn find_seq(&self, message_id: &str) -> Result<Option<i64>> {
        self.store.find_seq(&self.session_id, message_id).await
    }

    // 写入收口 ②（整表重写）随 ADR-056 退役：回退/重做改「移可见水位」（行不动），
    // 清空会话走 [`Self::clear_messages`]（物理删除）。整表替换会重排 seq 并重建
    // FTS——正是水位方案要消除的成本，保留它只会诱导未来误用。

    /// 回退到 `keep` 条之前（保留 `seq < keep`）：**移可见水位，不删行**（ADR-056）。
    ///
    /// 行留在表里（`seq >= keep` 成为待重做段），所以重做是零成本的——把水位移回
    /// `NULL` 即可（[`Self::redo_visible`]）；只有「新消息落库」时才物理清理那段
    /// （[`SessionStore::append_message`] 在插入事务内完成）。
    ///
    /// 返回 `false` = 段整体作废（`keep` 落在段起点之前，段内索引会变负）——
    /// 调用方须 [`rebuild`](Self::rebuild) 重读段。**不再是整表重写**：库里只删了
    /// 上一次回退留下的那一层待重做段，当前链一行都没动。
    ///
    /// # Errors
    /// * 库写入失败时透传（缓存不动，保持一致）。
    pub async fn rewind_to(&self, keep: usize) -> Result<bool> {
        let start_seq = self.start_seq();
        self.store
            .set_visible_from(&self.session_id, keep as i64)
            .await?;
        let last = keep.saturating_sub(1) as i64;
        if (keep as i64) <= start_seq {
            // 段整体作废：清空内存段，交给调用方 rebuild 重读（压缩点可能已被遮掉）
            let mut st = self.state.write().await;
            st.structured_messages.clear();
            st.last_activity = Instant::now();
            drop(st);
            self.last_seq.store(last, Ordering::SeqCst);
            self.last_consumed_seq.store(last, Ordering::SeqCst);
            return Ok(false);
        }
        {
            let mut st = self.state.write().await;
            st.structured_messages
                .truncate((keep as i64 - start_seq) as usize);
            st.last_activity = Instant::now();
        }
        self.last_seq.store(last, Ordering::SeqCst);
        self.last_consumed_seq.store(last, Ordering::SeqCst);
        Ok(true)
    }

    /// 清空会话消息（**物理删除**，含待重做段）——不可撤销。
    ///
    /// 与 [`Self::rewind_to`] 的分工：那是「退回去但留着撤销」，这是「真删」。
    /// 产品语义上「清空会话」必须真删——否则数据还躺在磁盘上，名不副实。
    ///
    /// # Errors
    /// * 库删除失败时透传。
    pub async fn clear_messages(&self) -> Result<()> {
        self.store.truncate_from(&self.session_id, 0).await?;
        let mut st = self.state.write().await;
        st.structured_messages.clear();
        st.last_activity = Instant::now();
        drop(st);
        self.start_seq.store(0, Ordering::SeqCst);
        self.last_seq.store(-1, Ordering::SeqCst);
        self.last_consumed_seq.store(-1, Ordering::SeqCst);
        Ok(())
    }

    /// 压缩后**收缩段**（ADR-035 §2）：段起点前移到最后一个压缩点，
    /// 丢弃其前的历史（压缩已把历史折叠为摘要消息，段内保留摘要及其后）。
    ///
    /// 调用点：`maybe_compress_and_persist` 追加摘要消息之后——压缩是段内
    /// 唯一的收缩时机（否则段随会话无限增长，段化收益归零）。
    pub async fn reshape_after_compression(&self) {
        let mut st = self.state.write().await;
        if let Some(pos) = st
            .structured_messages
            .iter()
            .rposition(|m| m.compression_marker)
        {
            if pos > 0 {
                st.structured_messages.drain(..pos);
                let start = self.start_seq() + pos as i64;
                self.start_seq.store(start, Ordering::SeqCst);
            }
        }
        drop(st);
        // 收缩后段即当前全量口径 → 消费水位推进到库尾（避免"段已含内容却判未消费"）
        self.mark_consumed(self.last_seq());
    }

    /// 写入收口 ③（头部更新，ADR-035 §3）：title / working_directory / 前缀快照。
    ///
    /// 语义：读改镜像 → 落库 → **仅当快照实际变化时**同步内存前缀（避免
    /// 无关字段更新导致前缀白失效、打掉 prompt 缓存）。
    pub async fn update_header(
        &self,
        f: impl FnOnce(&mut crate::session::SessionHeader),
    ) -> Result<()> {
        let mut h = self.header.write().await;
        let old_snapshot = h.injectable_snapshot.clone();
        f(&mut h);
        self.store.update_header(&self.session_id, &h).await?;
        if h.injectable_snapshot != old_snapshot {
            let snapshot = h.injectable_snapshot.clone().unwrap_or_default();
            self.state.write().await.injectable_context = snapshot;
        }
        Ok(())
    }

    /// 写入收口 ④（删除会话，ADR-035 §3）：落库删除（含级联子会话）。
    ///
    /// 调用方须同时从注册表移除本工作集（[`WorkingSetRegistry::remove`]）。
    pub async fn delete(&self) -> Result<()> {
        self.store.delete(&self.session_id).await?;
        Ok(())
    }
}

/// 工作集注册表：生命周期（ensure / remove / sweep_idle）+ per-session 锁。
///
/// 锁表由本注册表承载（ADR-035 §6：锁的唯一持有者，不引入第二把锁）。
/// 两种获取方式语义不同，**不可混用**：
/// - [`Self::lock`]：排队等待（用户消息——输入必须被处理，不能丢弃）；
/// - [`Self::try_lock`]：拿不到即返回 `None`（通知唤醒——幂等，已有 loop 则无需
///   再启一个；ADR-035 §4）。
pub struct WorkingSetRegistry {
    store: Option<Arc<SessionStore>>,
    sets: TokioMutex<HashMap<String, Arc<SessionWorkingSet>>>,
    locks: TokioMutex<HashMap<String, Arc<TokioMutex<()>>>>,
    /// 上次机会式清扫时间（节流用）。
    last_sweep: TokioMutex<Instant>,
    /// 边界消息推送回调槽（与所有工作集共享，支持后注入）。
    boundary_push: Arc<BoundaryPushSlot>,
}

impl WorkingSetRegistry {
    /// 创建注册表。`store = None`（测试桩/未装配会话存储）时 `ensure` 不可用，
    /// 锁与生命周期管理仍可用。
    pub fn new(store: Option<Arc<SessionStore>>) -> Arc<Self> {
        Arc::new(Self {
            store,
            sets: TokioMutex::new(HashMap::new()),
            locks: TokioMutex::new(HashMap::new()),
            last_sweep: TokioMutex::new(Instant::now()),
            boundary_push: Arc::new(BoundaryPushSlot::default()),
        })
    }

    /// 是否已装配会话存储（工作集可用）。
    pub fn has_store(&self) -> bool {
        self.store.is_some()
    }

    /// 注入边界消息推送回调（System 通知 / 压缩点在 `append` 落库后触发）。
    ///
    /// 支持**后注入**（装配顺序：注册表先于事件通道创建）：共享
    /// [`BoundaryPushSlot`] → 对已加载与后续新建的工作集一并生效。
    pub fn set_boundary_push(&self, cb: BoundaryPushCallback) {
        self.boundary_push.set(cb);
    }

    /// 取（或重建）会话工作集；同时做廉价新鲜度校验。
    ///
    /// # Errors
    /// 未装配会话存储，或库读取失败时返回错误（调用方可回退旧路径）。
    pub async fn ensure(&self, session_id: &str) -> Result<Arc<SessionWorkingSet>> {
        let store = self.store.clone().ok_or_else(|| {
            TianyanError::not_found("工作集：未装配会话存储（session_store 缺失）")
        })?;

        let existing = {
            let sets = self.sets.lock().await;
            sets.get(session_id).cloned()
        };
        let ws = match existing {
            Some(ws) => ws,
            None => {
                let ws = Arc::new(SessionWorkingSet::new(
                    session_id,
                    store,
                    self.boundary_push.clone(),
                ));
                ws.rebuild().await?;
                // 竞态收口：检查—重建—插入之间无锁（rebuild 是 await 点），并发
                // ensure 可能各建一个实例 → 同一会话两份工作集（缓存/写收口分叉）。
                // 以**先入者**为准：后到者丢弃自建实例，返回注册表中的那一个。
                let mut sets = self.sets.lock().await;
                let ws = sets.entry(session_id.to_string()).or_insert(ws).clone();
                drop(sets);
                return Ok(ws);
            }
        };
        ws.ensure_fresh().await?;
        ws.touch().await;
        self.maybe_sweep().await;
        Ok(ws)
    }

    /// 机会式空闲清扫（节流）——不引入常驻任务：访问点（`ensure`）本身就是
    /// 「有人在用」的信号，顺手清理长期不用的**其它**会话（ADR-035 §7）。
    async fn maybe_sweep(&self) {
        {
            let last = self.last_sweep.lock().await;
            if last.elapsed() < SWEEP_INTERVAL {
                return;
            }
        }
        *self.last_sweep.lock().await = Instant::now();
        let unloaded = self.sweep_idle(WORKING_SET_IDLE_TTL).await;
        if unloaded > 0 {
            tracing::debug!(unloaded, "工作集空闲卸载（ADR-035 §7）");
        }
    }

    /// 取已加载的工作集（不重建、不校验）。
    pub async fn get(&self, session_id: &str) -> Option<Arc<SessionWorkingSet>> {
        self.sets.lock().await.get(session_id).cloned()
    }

    /// 移除工作集（会话删除，写入收口 ④）。
    pub async fn remove(&self, session_id: &str) {
        self.sets.lock().await.remove(session_id);
    }

    /// 获取会话锁（排队）。用户消息轮与唤醒轮共用，实现单写者语义。
    pub async fn lock(&self, session_id: &str) -> OwnedMutexGuard<()> {
        let lock = self.session_lock(session_id).await;
        lock.lock_owned().await
    }

    /// **排他写事务**（ADR-040 §1）：会话单写者的 read-modify-write 唯一入口。
    ///
    /// 语义：取会话锁 → `ensure` → **锁内重读最新链**（`rebuild`；`ensure_fresh`
    /// 只比对库尾 seq，等长重写检测不到——事务的读基准必须是库的最新全链）→
    /// 执行闭包 → 出锁。回退 / 重做 / 压缩 / 删除消息这类「读链 → 改 → 写链」
    /// 必须整体在此闭包内完成。
    ///
    /// 与轮的关系：用户轮 / 唤醒轮持**同一把锁**（[`Self::lock`]），故事务与轮
    /// 不可能并发。此前回退在锁外分三段做（读链 / 改链 / 写链各自无锁），窗口内
    /// 新轮落库的消息被整表重写覆盖（库为权威，不可自愈）。
    ///
    /// # 纪律
    /// * 闭包内**不得**再取本会话锁（不可重入，会自锁死）；
    /// * 闭包内写入经工作集方法（`append` / `rewrite` / `update_header` / `delete`）；
    /// * 闭包内避免长时间 `await`（持锁阻塞同会话新轮）——可等待的前置步骤
    ///   （如取消任务）宜在闭包外先行。
    ///
    /// # Errors
    /// 未装配会话存储、库读失败、闭包自身返回错误时透传。闭包内失败**不自动
    /// 回滚**：多步写操作的「全或无」由闭包自行编排（见 `Agent::rollback_to`
    /// 的「文件先、链后」顺序）。
    pub async fn with_session_exclusive<T, F, Fut>(&self, session_id: &str, f: F) -> Result<T>
    where
        F: FnOnce(Arc<SessionWorkingSet>) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let _guard = self.lock(session_id).await;
        let ws = self.ensure(session_id).await?;
        ws.rebuild().await?;
        f(ws).await
    }

    /// 尝试获取会话锁（幂等，不排队）。用于通知唤醒（ADR-035 §4）：
    /// 拿不到 = 该会话已有 loop 在跑 → 无需再启一个（no-op）。
    pub async fn try_lock(&self, session_id: &str) -> Option<OwnedMutexGuard<()>> {
        let lock = self.session_lock(session_id).await;
        lock.try_lock_owned().ok()
    }

    /// 取（或建）会话锁句柄；顺带按阈值清理无持有者条目。
    async fn session_lock(&self, session_id: &str) -> Arc<TokioMutex<()>> {
        let mut map = self.locks.lock().await;
        if map.len() > LOCK_PRUNE_THRESHOLD {
            map.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        map.entry(session_id.to_string())
            .or_insert_with(|| Arc::new(TokioMutex::new(())))
            .clone()
    }

    /// 卸载空闲工作集，返回卸载数量（ADR-035 §7：纯缓存语义，卸载不写库）。
    ///
    /// **正在使用中的会话不卸载**：锁被持有（`strong_count > 1`）= 有 loop 在跑
    /// （长轮内可能久未 touch），卸载会导致该轮的状态与缓存分叉。
    pub async fn sweep_idle(&self, ttl: Duration) -> usize {
        let now = Instant::now();
        let victims: Vec<String> = {
            let sets = self.sets.lock().await;
            let locks = self.locks.lock().await;
            let mut out = Vec::new();
            for (sid, ws) in sets.iter() {
                // 使用中判定双保险：① 会话锁被持有（有 loop 在跑）；
                // ② 工作集实例被外部引用（有人 get 到 Arc 但未持锁）——
                // 卸载会使其后续写入绕过注册表（缓存与库分叉）
                let lock_held = locks
                    .get(sid)
                    .map(|l| Arc::strong_count(l) > 1)
                    .unwrap_or(false);
                let ws_shared = Arc::strong_count(ws) > 1;
                if !lock_held && !ws_shared && ws.idle_snapshot(ttl, now) {
                    out.push(sid.clone());
                }
            }
            out
        };
        // 二次确认（TOCTOU 收口，审计 M3）：算 victims 与删除之间可能有人 `ensure()`
        // 取走工作集 / 拿到会话锁开始写（强引用变 >1）——此时不得卸载，
        // 否则同一会话两份工作集（缓存/写收口分叉，正是 ADR-035 要消灭的形态）。
        let mut sets = self.sets.lock().await;
        let locks = self.locks.lock().await;
        let mut removed = 0;
        for sid in &victims {
            let still_alone = sets
                .get(sid)
                .map(|ws| Arc::strong_count(ws) == 1)
                .unwrap_or(false);
            let lock_free = !locks
                .get(sid)
                .map(|l| Arc::strong_count(l) > 1)
                .unwrap_or(false);
            if still_alone && lock_free && sets.remove(sid).is_some() {
                removed += 1;
            }
        }
        removed
    }

    /// 已加载的工作集数量（观测/测试用）。
    pub async fn loaded_count(&self) -> usize {
        self.sets.lock().await.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::MessageRole;
    use crate::session::SessionHeader;

    async fn test_store() -> Arc<SessionStore> {
        let db = crate::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        SessionStore::new(db).unwrap()
    }

    fn user_msg(sid: &str, text: &str) -> StructuredMessage {
        StructuredMessage::user(sid, text)
    }

    async fn create_session(store: &SessionStore, sid: &str) {
        store.create(sid, &SessionHeader::default()).await.unwrap();
    }

    #[tokio::test]
    async fn test_ensure_rebuilds_and_reuses() {
        let store = test_store().await;
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        create_session(&store, "s1").await;
        store
            .append_message("s1", &user_msg("s1", "第一条"))
            .await
            .unwrap();

        let ws = reg.ensure("s1").await.unwrap();
        assert_eq!(ws.last_seq(), 0, "重建后库尾 seq 应为 0");
        assert_eq!(ws.message_count().await, 1);
        // 复用同一实例（不重新读库）
        let ws2 = reg.ensure("s1").await.unwrap();
        assert!(Arc::ptr_eq(&ws, &ws2), "命中缓存应返回同一实例");
        assert_eq!(reg.loaded_count().await, 1);
    }

    /// ADR-028「落库即推送」（ADR-035 §3 补记）：工作集 `append` 对**边界消息**
    /// （System 通知 / 压缩点）触发推送回调，普通消息不触发；**后注入**对已加载
    /// 与后续新建的工作集同样生效（共享回调槽——装配顺序：注册表先于事件通道）。
    #[tokio::test]
    async fn test_append_pushes_boundary_messages_only() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        create_session(&store, "s2").await;
        let reg = WorkingSetRegistry::new(Some(store));
        let ws = reg.ensure("s1").await.unwrap();
        let hits = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        {
            let hits = hits.clone();
            reg.set_boundary_push(Arc::new(move |_sid: &str, msg: &StructuredMessage| {
                let kind = if msg.compression_marker {
                    "marker"
                } else {
                    "system"
                };
                hits.lock().unwrap().push(kind.to_string());
            }));
        }
        ws.append(&user_msg("s1", "hi"), true).await.unwrap();
        assert!(hits.lock().unwrap().is_empty(), "普通消息不触发边界推送");
        ws.append(&StructuredMessage::system("s1", "[通知] 完成"), true)
            .await
            .unwrap();
        let mut marker = user_msg("s1", "摘要");
        marker.compression_marker = true;
        ws.append(&marker, true).await.unwrap();
        let ws2 = reg.ensure("s2").await.unwrap();
        ws2.append(&StructuredMessage::system("s2", "[通知] s2"), true)
            .await
            .unwrap();
        let seen = hits.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec!["system", "marker", "system"],
            "边界消息各推送一次（含后注入生效）: {seen:?}"
        );
    }

    /// 通知水位：判据只认通知、成功收尾才前推、且**持久**。
    ///
    /// 三条一起锁住 2026-12-14 的两个缺陷：
    /// ① 旧判据 `has_unconsumed`（库尾 > 读水位）把本轮自己写的 assistant / tool
    ///    也算「有未读」→ 正常轮末也接力起一轮（41 : 20）；
    /// ② 消费水位是进程内计数、重建即归库尾 → 「哪些通知已汇总」重启就丢。
    #[tokio::test]
    async fn test_notice_cursor_persists_and_drives_pending() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();
        assert_eq!(ws.notice_cursor(), -1, "空会话：库尾与水位同为 -1");
        assert!(!ws.has_pending_notice().await, "没有通知就没有待办");

        // 通知落库 → 有待办
        let seq = ws
            .append(
                &StructuredMessage::system("s1", "[后台任务完成] 汇总（bt_1）"),
                true,
            )
            .await
            .unwrap();
        assert!(ws.has_pending_notice().await, "通知到达后应判为有待办");

        // 普通消息**不算**待办（旧判据的误判点）
        ws.append(&user_msg("s1", "普通用户消息"), true)
            .await
            .unwrap();
        assert!(ws.has_pending_notice().await, "通知仍未交付 → 仍为待办");

        // 成功收尾：前推水位
        ws.commit_notice_cursor(seq).await.unwrap();
        assert!(
            !ws.has_pending_notice().await,
            "普通消息不该触发唤醒：只有通知类消息才算待办"
        );

        // 持久化：换一个注册表重新加载（模拟重启），水位仍生效
        let reg2 = WorkingSetRegistry::new(Some(store));
        let ws2 = reg2.ensure("s1").await.unwrap();
        assert_eq!(
            ws2.notice_cursor(),
            seq,
            "通知水位必须持久（重建后读回），不能是进程内计数"
        );
        assert!(
            !ws2.has_pending_notice().await,
            "已交付的通知不得在重建后被当成待办"
        );
    }

    #[tokio::test]
    async fn test_rebuild_marks_all_consumed() {
        // ADR-035 §4：重建即视为「已读到库尾」——历史消息不会被当作未消费
        let store = test_store().await;
        create_session(&store, "s1").await;
        for i in 0..3 {
            store
                .append_message("s1", &user_msg("s1", &format!("m{i}")))
                .await
                .unwrap();
        }
        let reg = WorkingSetRegistry::new(Some(store));
        let ws = reg.ensure("s1").await.unwrap();
        assert_eq!(ws.last_seq(), 2);
        assert_eq!(ws.last_consumed_seq(), 2, "重建后应视为已消费到库尾");
        assert!(!ws.has_unconsumed(), "重建后不应有未消费消息（T1-24 语义）");
    }

    /// H3 回归：并发 `append` 与 `ensure` 不得产生重复条目 / `last_seq` 回退。
    ///
    /// 判别力：把 `append_lock` 去掉（回到「三步跳 await」+ `last_seq.store`），
    /// 并发下 `ensure` 的 `ensure_fresh` 会在 append 的落库与内存 push 之间看到
    /// `db_last != last_seq` → 重建（段里已含该消息）→ 原 append 再 push → 重复
    /// 一条；`store` 乱序完成还会把 `last_seq` 回拨。两者任一发生即红。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_append_and_ensure_never_duplicates() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = Arc::new(WorkingSetRegistry::new(Some(store)));
        let ws = reg.ensure("s1").await.unwrap();

        let mut tasks = Vec::new();
        for i in 0..24 {
            let ws = ws.clone();
            tasks.push(tokio::spawn(async move {
                ws.append(&user_msg("s1", &format!("m{i}")), true)
                    .await
                    .unwrap();
            }));
        }
        for _ in 0..12 {
            let reg = reg.clone();
            tasks.push(tokio::spawn(async move {
                let _ = reg.ensure("s1").await.unwrap();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }

        let n = ws.message_count().await;
        assert_eq!(n, 24, "并发 append 不得重复或丢失（实际 {n} 条）");
        let last = ws.last_seq();
        assert_eq!(last, 23, "库尾 seq 必须推到 23（`store` 乱序回拨会小于它）");
        let seqs: Vec<i64> = ws
            .delta_since(-1)
            .await
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(
            seqs,
            (0..24).collect::<Vec<_>>(),
            "段内 seq 必须连续无重复（重复条目会把索引映射整体错位）"
        );
    }

    #[tokio::test]
    async fn test_append_advances_last_seq_and_delta() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store));
        let ws = reg.ensure("s1").await.unwrap();
        let seq = ws.append(&user_msg("s1", "新消息"), true).await.unwrap();

        assert_eq!(seq, 0);
        assert_eq!(ws.last_seq(), 0);
        assert!(ws.has_unconsumed(), "追加后应有未消费消息");

        let delta = ws.delta_since(ws.last_consumed_seq()).await;
        assert_eq!(delta.len(), 1);
        assert_eq!(delta[0].0, 0);
        assert_eq!(delta[0].1.role, MessageRole::User);

        ws.mark_consumed(0);
        assert!(!ws.has_unconsumed());
        assert!(ws.delta_since(0).await.is_empty());
    }

    #[tokio::test]
    async fn test_mark_consumed_is_monotonic() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store));
        let ws = reg.ensure("s1").await.unwrap();
        ws.mark_consumed(5);
        ws.mark_consumed(3); // 回退不应生效（防重复投递）
        assert_eq!(ws.last_consumed_seq(), 5);
    }

    #[tokio::test]
    async fn test_ensure_fresh_rebuilds_on_external_write() {
        // 外部直接改库（尚未收口到工作集的写入路径）→ 下一次 ensure 自愈
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();
        assert_eq!(ws.last_seq(), -1);

        store
            .append_message("s1", &user_msg("s1", "外部写入"))
            .await
            .unwrap();

        let ws2 = reg.ensure("s1").await.unwrap();
        assert!(Arc::ptr_eq(&ws, &ws2), "同一实例");
        assert_eq!(ws.last_seq(), 0, "新鲜度校验后应重建到库尾");
    }

    #[tokio::test]
    async fn test_try_lock_is_idempotent() {
        // ADR-035 §4 判别力基座：已有 loop 持锁 → try_lock 拿不到（幂等不排队）
        let store = test_store().await;
        let reg = WorkingSetRegistry::new(Some(store));
        let guard = reg.lock("s1").await;
        // 带超时：若注入旧行为（`try_lock` 改排队 `lock`，见实证）则超时 → 断言红
        // （而不是无限挂起）
        let res = tokio::time::timeout(Duration::from_millis(500), reg.try_lock("s1")).await;
        assert!(
            res.is_ok(),
            "try_lock 必须立即返回，不得排队等待（旧行为 = 每条通知各排一轮）"
        );
        assert!(res.unwrap().is_none(), "已持锁时 try_lock 应返回 None");
        drop(guard);
        assert!(reg.try_lock("s1").await.is_some(), "释放后可获取");
    }

    #[tokio::test]
    async fn test_sweep_idle_unloads_and_rebuilds() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        store
            .append_message("s1", &user_msg("s1", "m"))
            .await
            .unwrap();
        let reg = WorkingSetRegistry::new(Some(store));
        reg.ensure("s1").await.unwrap();
        assert_eq!(reg.loaded_count().await, 1);

        // TTL = 0 → 立即视为空闲
        assert_eq!(reg.sweep_idle(Duration::from_secs(0)).await, 1);
        assert_eq!(reg.loaded_count().await, 0);

        // 再访问重建一致（纯缓存语义）
        let ws = reg.ensure("s1").await.unwrap();
        assert_eq!(ws.last_seq(), 0);
        assert_eq!(ws.message_count().await, 1);
    }

    #[tokio::test]
    async fn test_sweep_idle_skips_in_use_session() {
        // 正在跑 loop 的会话不得被卸载（否则该轮状态与缓存分叉）
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store));
        reg.ensure("s1").await.unwrap();
        let guard = reg.lock("s1").await; // 模拟 loop 持锁运行
        assert_eq!(
            reg.sweep_idle(Duration::from_secs(0)).await,
            0,
            "持锁中的会话不得卸载"
        );
        drop(guard);
        assert_eq!(reg.sweep_idle(Duration::from_secs(0)).await, 1);
    }

    #[tokio::test]
    async fn test_ensure_without_store_fails() {
        let reg = WorkingSetRegistry::new(None);
        assert!(!reg.has_store());
        assert!(reg.ensure("s1").await.is_err());
        // 锁仍可用（无 store 场景下串行化不退化）
        let guard = reg.lock("s1").await;
        drop(guard);
    }

    /// ADR-056 写入收口 ②（新形态）：`rewind_to` 移水位后缓存与库**同时**只暴露
    /// 可见区，且水位之后的行仍在库里（只是不可见）；`clear_messages` 才是真删。
    #[tokio::test]
    async fn test_rewind_moves_watermark_and_keeps_rows() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        for i in 0..5 {
            store
                .append_message("s1", &user_msg("s1", &format!("m{i}")))
                .await
                .unwrap();
        }
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();
        assert_eq!(ws.last_seq(), 4);

        // 回退到 2 条之前：段内截断（段内索引 = seq - start_seq）
        assert!(ws.rewind_to(2).await.unwrap(), "段内回退不该要求重建");
        assert_eq!(ws.last_seq(), 1, "可见尾前移");
        assert_eq!(ws.message_count().await, 2, "缓存只剩可见区");
        assert_eq!(store.load("s1").await.unwrap().unwrap().1.len(), 2);
        // 水位已前移：行仍在库里、只是对所有读不可见（重做子系统已移除，没有移回
        // 的入口——这里只断言水位这一层，别再期待 `last_seq` 能自己涨回去）。
        assert_eq!(
            store.visible_from_seq("s1").await.unwrap(),
            Some(2),
            "水位已前移"
        );

        // 清空 = 真删（不可撤销）
        ws.clear_messages().await.unwrap();
        assert_eq!(ws.last_seq(), -1);
        assert_eq!(ws.message_count().await, 0);
        assert_eq!(store.visible_from_seq("s1").await.unwrap(), None);
        assert!(store.load("s1").await.unwrap().unwrap().1.is_empty());
    }

    /// 写入收口 ③：仅当快照实际变化时才同步内存前缀（无关字段更新不白失效）。
    #[tokio::test]
    async fn test_update_header_syncs_snapshot_only_on_change() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();
        // 预置：库 header 固化前缀（None → Some = 变化 → 同步内存）
        ws.update_header(|h| {
            h.injectable_snapshot = Some(crate::common::types::InjectableContext {
                soul: "SOUL".to_string(),
                ..Default::default()
            })
        })
        .await
        .unwrap();
        assert_eq!(
            ws.state.read().await.injectable_context.soul,
            "SOUL",
            "快照写入须同步内存镜像"
        );

        // 仅改 title：内存前缀不动（不白失效）
        ws.update_header(|h| h.title = Some("新标题".to_string()))
            .await
            .unwrap();
        assert_eq!(
            ws.state.read().await.injectable_context.soul,
            "SOUL",
            "无关字段更新不得清空前缀"
        );

        // 置空快照（压缩点失效语义）：内存前缀同步清空
        ws.update_header(|h| h.injectable_snapshot = None)
            .await
            .unwrap();
        assert!(
            ws.state.read().await.injectable_context.soul.is_empty(),
            "快照清空须同步内存镜像"
        );

        // 库侧核对
        let header = store.header("s1").await.unwrap().unwrap();
        assert_eq!(header.title.as_deref(), Some("新标题"));
    }

    /// 写入收口 ④：delete 落库（注册表移除由调用方；此处核对库侧已删）。
    #[tokio::test]
    async fn test_delete_removes_from_store() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        store
            .append_message("s1", &user_msg("s1", "m"))
            .await
            .unwrap();
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();
        ws.delete().await.unwrap();
        assert!(!store.exists("s1").await.unwrap(), "库侧已删除");
        reg.remove("s1").await;
        assert!(reg.get("s1").await.is_none(), "注册表已移除");
    }

    /// ADR-035 §2 段化：重建只物化「最近压缩点 → 现在」（完整链的后缀）。
    #[tokio::test]
    async fn test_rebuild_materializes_segment_since_last_marker() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        store
            .append_message("s1", &user_msg("s1", "旧历史0"))
            .await
            .unwrap();
        store
            .append_message("s1", &user_msg("s1", "旧历史1"))
            .await
            .unwrap();
        // 压缩点（seq=2）
        let mut marker = StructuredMessage::system("s1", "[对话摘要]……");
        marker.compression_marker = true;
        store.append_message("s1", &marker).await.unwrap();
        store
            .append_message("s1", &user_msg("s1", "压缩后消息"))
            .await
            .unwrap();

        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();
        assert_eq!(ws.start_seq(), 2, "段起点 = 最后一个压缩点");
        assert_eq!(
            ws.message_count().await,
            2,
            "段内 = 压缩点 + 其后（不含更早历史）"
        );
        assert_eq!(ws.last_seq(), 3, "库尾不变（完整链坐标）");

        // 段内首条是压缩点（组装/压缩判定依赖）
        let st = ws.state();
        let guard = st.read().await;
        assert!(guard.structured_messages[0].compression_marker);
        drop(guard);
    }

    /// 段化后 append 的 seq 仍正确（不能数段内条数——那是后缀长度）。
    #[tokio::test]
    async fn test_append_seq_after_segmentation() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        store
            .append_message("s1", &user_msg("s1", "旧"))
            .await
            .unwrap();
        let mut marker = StructuredMessage::system("s1", "[对话摘要]……");
        marker.compression_marker = true;
        store.append_message("s1", &marker).await.unwrap();
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();
        assert_eq!(ws.last_seq(), 1);

        let seq = ws.append(&user_msg("s1", "新消息"), true).await.unwrap();
        assert_eq!(seq, 2, "append 的 seq = 库尾 + 1（不是段内条数-1）");
        // 库侧核对
        let (_, stored) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(stored.len(), 3);
    }

    /// delta_since 的段化边界：ctx 早于段起点 → 整段；段内 → 正确切片。
    #[tokio::test]
    async fn test_delta_since_segment_boundaries() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        for i in 0..3 {
            store
                .append_message("s1", &user_msg("s1", &format!("m{i}")))
                .await
                .unwrap();
        }
        let mut marker = StructuredMessage::system("s1", "[对话摘要]……");
        marker.compression_marker = true;
        store.append_message("s1", &marker).await.unwrap();
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();
        assert_eq!(ws.start_seq(), 3);

        // ctx 在段起点之前（落后一个压缩点）→ 整段（2 条：marker + 无后续）
        let all = ws.delta_since(0).await;
        assert_eq!(all.len(), 1, "段内只有压缩点一条");
        assert_eq!(all[0].0, 3, "返回值带真实链上 seq");

        // 追加两条后：delta(3) → 只取其后
        ws.append(&user_msg("s1", "a"), true).await.unwrap();
        ws.append(&user_msg("s1", "b"), true).await.unwrap();
        let delta = ws.delta_since(3).await;
        assert_eq!(delta.len(), 2);
        assert_eq!((delta[0].0, delta[1].0), (4, 5));
        // 无新消息
        assert!(ws.delta_since(5).await.is_empty());
    }

    /// 压缩后收缩段：段起点前移到新压缩点，段内丢弃其前历史。
    #[tokio::test]
    async fn test_reshape_after_compression_shrinks_segment() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        for i in 0..4 {
            store
                .append_message("s1", &user_msg("s1", &format!("m{i}")))
                .await
                .unwrap();
        }
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();
        assert_eq!(ws.start_seq(), 0);
        assert_eq!(ws.message_count().await, 4);

        // 模拟压缩：摘要消息落库（seq=4）→ 收缩
        let mut marker = StructuredMessage::system("s1", "[对话摘要]……");
        marker.compression_marker = true;
        ws.append(&marker, true).await.unwrap();
        ws.reshape_after_compression().await;

        assert_eq!(ws.start_seq(), 4, "段起点前移到新压缩点");
        assert_eq!(ws.message_count().await, 1, "段内只剩压缩点");
        assert_eq!(ws.last_seq(), 4, "库尾不变");
        assert!(!ws.has_unconsumed(), "收缩后消费水位推进到库尾");
    }

    /// P1-32 回归：并发 ensure 只注册一个实例（以先入者为准，防双实例分叉）。
    #[tokio::test]
    async fn test_concurrent_ensure_yields_single_instance() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store));

        let (a, b) = tokio::join!(reg.ensure("s1"), reg.ensure("s1"));
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(
            Arc::ptr_eq(&a, &b),
            "并发 ensure 必须返回同一实例（不得双实例）"
        );
        assert_eq!(reg.loaded_count().await, 1);
    }

    /// P1-32 回归：外部持有工作集引用（未持锁）时不得被空闲卸载。
    #[tokio::test]
    async fn test_sweep_keeps_externally_referenced_set() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store));
        let ws = reg.ensure("s1").await.unwrap();

        let unloaded = reg.sweep_idle(Duration::from_secs(0)).await;
        assert_eq!(unloaded, 0, "被外部引用的工作集不得卸载");
        assert!(reg.get("s1").await.is_some());
        drop(ws);

        // 释放引用且空闲（TTL=0）→ 卸载
        let unloaded = reg.sweep_idle(Duration::from_secs(0)).await;
        assert_eq!(unloaded, 1, "无引用且空闲应卸载");
    }

    /// P1-34 回归：绕过工作集的直写后，工作集 append 必须按库真实 seq 落位
    /// （自推 `last_seq()+1` 会与库分配值错位）。
    #[tokio::test]
    async fn test_append_uses_db_allocated_seq_when_bypassed() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();

        // 绕过工作集直写库（模拟 API 层写入 / 其它写路径）
        store
            .append_message("s1", &user_msg("s1", "绕过写入"))
            .await
            .unwrap();
        let db_last = store.last_seq("s1").await.unwrap();

        let seq = ws.append(&user_msg("s1", "经工作集"), true).await.unwrap();
        assert_eq!(seq, db_last + 1, "应按库真实 seq 落位");
        assert_eq!(ws.last_seq(), seq, "工作集水位与库一致");
    }

    /// ADR-040：事务的读基准是**库的最新全链**——锁外写入（绕过工作集的直写 /
    /// 外部写者）对事务可见（`ensure_fresh` 的 `MAX(seq)` 是弱信号，故事务内强制重读）。
    #[tokio::test]
    async fn test_exclusive_transaction_sees_latest_chain() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();
        ws.append(&user_msg("s1", "第一条"), true).await.unwrap();

        // 绕过工作集的直写（库尾推进，注册表缓存仍是旧视图）
        store
            .append_message("s1", &user_msg("s1", "外部写入"))
            .await
            .unwrap();

        let seen = reg
            .with_session_exclusive("s1", |ws| async move { ws.full_chain().await })
            .await
            .unwrap();
        assert_eq!(seen.len(), 2, "事务内读基准应为库的最新全链");
        assert!(
            serde_json::to_string(&seen[1])
                .unwrap()
                .contains("外部写入"),
            "事务内应看到锁外写入的消息"
        );
    }

    /// ADR-040：两个排他事务互不交错（单写者）——后者必须看到前者的写入。
    #[tokio::test]
    async fn test_exclusive_transactions_are_serialized() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        reg.ensure("s1").await.unwrap();

        // 事务 A：持锁写入后短暂挂起（模拟事务内的慢操作）
        let reg_a = reg.clone();
        let a = tokio::spawn(async move {
            reg_a
                .with_session_exclusive("s1", |ws| async move {
                    ws.append(&user_msg("s1", "事务 A 写入"), true).await?;
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    Ok(())
                })
                .await
                .unwrap();
        });
        // 事务 B：与 A 并发发起 → 排队在 A 之后，读基准含 A 的写入
        let reg_b = reg.clone();
        let b = tokio::spawn(async move {
            reg_b
                .with_session_exclusive("s1", |ws| async move { ws.full_chain().await })
                .await
                .unwrap()
        });
        a.await.unwrap();
        let seen = b.await.unwrap();
        assert_eq!(seen.len(), 1, "事务 B 应在 A 之后执行（A 的写入已落库）");
        assert!(
            serde_json::to_string(&seen[0])
                .unwrap()
                .contains("事务 A 写入"),
            "后到事务必须看到先到事务的写入（不基于陈旧视图改写）"
        );
    }

    /// ADR-040：事务持锁期间**轮拿不到锁**（回退/重做与用户轮、唤醒轮互斥）。
    #[tokio::test]
    async fn test_exclusive_transaction_blocks_turn_lock() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        reg.ensure("s1").await.unwrap();

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let reg_tx = reg.clone();
        let holder = tokio::spawn(async move {
            reg_tx
                .with_session_exclusive("s1", |_ws| async move {
                    let _ = tx.send(());
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    Ok(())
                })
                .await
                .unwrap();
        });
        rx.await.unwrap();
        assert!(
            reg.try_lock("s1").await.is_none(),
            "事务持锁期间轮不得进入（单写者）"
        );
        holder.await.unwrap();
        assert!(
            reg.try_lock("s1").await.is_some(),
            "事务结束后锁应释放（轮可进入）"
        );
    }

    /// 段化重建：`rebuild` 只读「最近压缩点 → 链尾」，但**段起点、链尾、全链读**
    /// 必须与全量重建完全一致（此前做法是全链读出再 `split_off`，现在按区间读段）。
    ///
    /// 判据三条一起验：段内容 = 压缩点之后；`start_seq` = 压缩点 seq（截断的增量
    /// 门槛就靠它）；`full_chain()` 仍是完整链（回退 / 导出 / 上滚要用）。
    #[tokio::test]
    async fn test_rebuild_reads_only_segment_but_keeps_full_chain_view() {
        let store = test_store().await;
        create_session(&store, "s1").await;
        // 6 条消息，seq 2 是压缩点 → 段 = seq 2..5（4 条），全链 6 条
        for i in 0..6 {
            let mut m = user_msg("s1", &format!("第 {i} 条"));
            m.compression_marker = i == 2;
            store.append_message("s1", &m).await.unwrap();
        }
        let reg = WorkingSetRegistry::new(Some(store.clone()));
        let ws = reg.ensure("s1").await.unwrap();

        assert_eq!(ws.start_seq(), 2, "段起点应为最后一个压缩点的 seq");
        assert_eq!(ws.last_seq(), 5, "链尾应与库一致");
        assert_eq!(ws.message_count().await, 4, "段只物化压缩点之后");
        assert_eq!(
            ws.full_chain().await.unwrap().len(),
            6,
            "全链读不受段化影响"
        );

        // 段内截断：keep=4 落在段内（start_seq=2 < 4）→ 增量删除可用
        assert!(ws.rewind_to(4).await.unwrap(), "段内截断应走增量");
        assert_eq!(ws.last_seq(), 3);
        assert_eq!(ws.message_count().await, 2, "段剩 seq 2、3");
        let (_h, left) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(left.len(), 4, "库只剩 seq 0..3");

        // keep 落在段起点之前（<= start_seq）→ 返回 false（调用方退回全量重写）
        assert!(
            !ws.rewind_to(2).await.unwrap(),
            "锚点落在压缩点之前时必须回报「无法增量」"
        );
    }
}
