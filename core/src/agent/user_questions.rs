//! 用户问题服务（对齐 DSH user-questions seam）：ask_user 工具执行挂起等待用户回答。
//!
//! 回答经独立 HTTP 端点（server 层）提交，按会话索引等待通道；
//! 同一会话同一时刻只有一个活动轮（turn 锁串行化），单通道即可。
//! 工具调用事件（ToolCall chunk）已携带问题（arguments JSON），前端据此拉起
//! 组件——本服务只负责「等待 + 提交」，不负责推送。

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{oneshot, Mutex};

use crate::common::error::{Result, TianyanError};

/// 一个挂起的追问：回答通道 + **问题原文**（`ask_user` 的 tool 参数 JSON）。
///
/// 为什么要存问题原文：追问此前只由流式 `tool_call` 事件带到前端——事件一旦错过
/// （该会话从没打开过 / 断线重连 / 应用重启），界面就再也看不到问题，而这一轮会
/// 一直挂着等回答（用户侧表现：任务凭空停住）。订阅快照要把「这个会话在等什么」
/// 一并告诉前端，所以服务端必须自己记得问题，而不是指望前端当时在场。
struct PendingAsk {
    /// 回答通道（回答提交端点 → 工具执行恢复）。
    answer_tx: oneshot::Sender<serde_json::Value>,
    /// 问题原文（`{ "questions": [{question, options}] }`，前端用同一个解析器消费）。
    questions: serde_json::Value,
}

/// 用户问题服务。
#[derive(Clone, Default)]
pub struct UserQuestionService {
    /// 按会话索引的挂起追问。
    pending: Arc<Mutex<HashMap<String, PendingAsk>>>,
    /// 按会话的**串行门**：同一会话并发来的 `ask` 在此排队。
    ///
    /// 为什么需要：工具是 `JoinSet` **并行**执行的（`ToolRegistry::execute_parallel`），
    /// 一轮响应里模型可以同时发出两个 `ask_user`；而 `pending` 每会话只有一条
    /// （回答端点只能按 `session_id` 找通道）。早先直接 `insert` 覆盖 —— 被覆盖那
    /// 个 `oneshot::Sender` 随即 drop，它的工具执行拿到「追问回答通道关闭」，
    /// 模型于是看到一条凭空失败的 ask_user，用户那边只出现过一张卡片。
    ///
    /// 串行门前置后：第一个问完（回答 / 取消）第二个才登记，「一次只问一件事」
    /// 与「每会话一条通道」同时成立。
    gates: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl UserQuestionService {
    /// 创建服务。
    pub fn new() -> Self {
        Self::default()
    }

    /// 挂起等待用户回答（ask_user 工具执行路径）。
    ///
    /// - `session_id` — 归属会话（回答提交端点按此索引）
    /// - `questions` — 问题原文（`ask_user` 的 tool 参数 JSON；快照帧据此还原卡片）
    /// - `cancelled` — 同步取消检查（主循环停止时不再等待，返回取消错误）
    ///
    /// **无超时**：多会话场景用户可能稍后才看到提问——等待直到回答提交或
    /// 主动取消（200ms 轮询取消标志，ADR-036 取消语义保留）；等待期间
    /// 轮锁被本 turn 持有，本会话不受理新轮，等待解除（提交/取消）即恢复。
    pub async fn ask(
        &self,
        session_id: &str,
        questions: serde_json::Value,
        cancelled: impl Fn() -> bool,
    ) -> Result<serde_json::Value> {
        // 同一会话的并发 `ask` 在此串行（见 `gates` 的文档）：拿到本会话的门之后
        // 才登记等待通道，避免后一个覆盖前一个。
        let gate = {
            let mut gates = self.gates.lock().await;
            gates
                .entry(session_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _serial = gate.lock().await;
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().await;
            // 走到这里时本会话不会再有并发等待（上面的串行门）；
            // `insert` 保留为防御（清理路径漏删时的自愈）。
            pending.insert(
                session_id.to_string(),
                PendingAsk {
                    answer_tx: tx,
                    questions,
                },
            );
        }
        let mut rx = rx;
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(200));
        let answer = loop {
            tokio::select! {
                answer = &mut rx => {
                    match answer {
                        Ok(value) => break Ok(value),
                        Err(_) => break Err(TianyanError::Custom(
                            "tool: 执行失败：追问回答通道关闭".to_string(),
                        )),
                    }
                }
                _ = interval.tick() => {
                    if cancelled() {
                        break Err(TianyanError::Custom(
                            "tool: 执行失败：追问等待被取消".to_string(),
                        ));
                    }
                }
            }
        };
        // 等待解除（提交/取消）后清理登记；remove 必须在等待完成之后
        // （放在循环前会让 submit 找不到通道，回答永远送不进）
        self.pending.lock().await.remove(session_id);
        answer
    }

    /// 提交用户回答（server 回答端点调用）：按会话找到等待通道并发送。
    ///
    /// 返回是否找到等待中的追问（无等待时返回 false，不报错——
    /// 前端在无追问时提交是幂等空操作）。
    pub async fn submit(&self, session_id: &str, answers: serde_json::Value) -> bool {
        let pending = self.pending.lock().await.remove(session_id);
        match pending {
            Some(p) => {
                let _ = p.answer_tx.send(answers);
                true
            }
            None => false,
        }
    }

    /// 该会话此刻挂起的追问原文（`None` = 没有在等回答）。
    ///
    /// 供**订阅快照帧**使用：快照是「打开 / 切回 / 断线重连」时唯一的一次对齐机会，
    /// 把挂起追问放进去，错过事件的客户端也能把卡片还原出来（否则那一轮会一直挂着）。
    pub async fn pending_questions(&self, session_id: &str) -> Option<serde_json::Value> {
        self.pending
            .lock()
            .await
            .get(session_id)
            .map(|p| p.questions.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 等某会话的挂起追问出现且问题文本符合预期（最长 1s，防时序抖动）。
    async fn wait_pending(svc: &UserQuestionService, sid: &str, want: &str) {
        for _ in 0..100 {
            if let Some(q) = svc.pending_questions(sid).await {
                if q["questions"][0]["question"] == want {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("等待挂起追问超时：期望 {want}");
    }

    /// 同一会话并发两个 `ask_user`（模型在一轮响应里并行发两个）时，
    /// 后一个**不能**覆盖前一个的等待通道。
    ///
    /// 注入旧行为（去掉 `gates` 串行门）→ 第二个 `insert` 覆盖 Q1 的通道，
    /// 本断言在「挂起的仍是 Q1」处必红。
    #[tokio::test]
    async fn concurrent_asks_do_not_steal_each_others_channel() {
        let svc = UserQuestionService::new();
        let first = {
            let s = svc.clone();
            tokio::spawn(async move {
                s.ask(
                    "s1",
                    serde_json::json!({ "questions": [{ "question": "Q1" }] }),
                    || false,
                )
                .await
            })
        };
        wait_pending(&svc, "s1", "Q1").await;
        let second = {
            let s = svc.clone();
            tokio::spawn(async move {
                s.ask(
                    "s1",
                    serde_json::json!({ "questions": [{ "question": "Q2" }] }),
                    || false,
                )
                .await
            })
        };
        // 给第二个足够时间抢登记（没有串行门时它会在这一步覆盖 Q1）
        tokio::time::sleep(Duration::from_millis(60)).await;
        let still = svc.pending_questions("s1").await.expect("Q1 应仍在等回答");
        assert_eq!(
            still["questions"][0]["question"], "Q1",
            "并发的第二个 ask 不能覆盖第一个的等待通道"
        );

        // 回答 Q1 → 第一个工具恢复
        assert!(
            svc.submit("s1", serde_json::json!({ "answers": [{ "answer": "A1" }] }))
                .await
        );
        let a = first.await.expect("join 失败").expect("Q1 应收到回答");
        assert_eq!(a["answers"][0]["answer"], "A1");

        // 第一个结束后第二个才登记，且同样能收到自己的回答
        wait_pending(&svc, "s1", "Q2").await;
        assert!(
            svc.submit("s1", serde_json::json!({ "answers": [{ "answer": "A2" }] }))
                .await
        );
        let b = second.await.expect("join 失败").expect("Q2 应收到回答");
        assert_eq!(b["answers"][0]["answer"], "A2");
    }
}
