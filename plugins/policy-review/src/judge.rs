//! LLM-as-Judge 语义验证模块（后台任务结果自审的**实现**）。
//!
//! 对命令输出/任务结果进行语义判断，而非仅依赖退出码和关键词匹配。
//! 用于后台任务结果自审（G4）。
//!
//! ADR-049 期 3-T3：本文件原在 `core/src/executor/judge.rs`，与
//! [`tianyan::executor::review`] 的契约（`TaskReviewer` / `Judgment` / `Verdict`）分家后
//! 迁入 `plugins/policy-review`。判定提示词全文、无判定行时按退出码回退、
//! `REASON:` 缺失时的默认文案、故障与空结果的兜底（默认通过）均与迁入前一致。
//!
//! `VERDICT:` 行扫描顺序为 `NEEDS_CHANGES` → `FAIL` → `PASS`：三者互不为子串，
//! 因此顺序不影响歧义判定，而 `FAIL` 必须被**显式**识别（生产调用点恒传
//! `exit_code = 0`，`FAIL` 若落到 else 分支就会被误判成 `Pass` —— 见 H1 修复）。

use tianyan::common::llm_judge::truncate_output;
use tianyan::executor::review::{Judgment, TaskReviewer, Verdict};
use tianyan::model::types::ChatCompletionRequest;
use tianyan::model::ChatService;

use async_trait::async_trait;
use std::sync::Arc;

/// LLM 实现：复用 `VERDICT: PASS|FAIL|NEEDS_CHANGES` 判定格式。
#[derive(Clone)]
pub struct LlmTaskReviewer {
    model_service: Arc<dyn ChatService>,
    model: String,
}

impl LlmTaskReviewer {
    /// 创建任务结果自审器。
    pub fn new(model_service: Arc<dyn ChatService>, model: impl Into<String>) -> Self {
        Self {
            model_service,
            model: model.into(),
        }
    }
}

#[async_trait]
impl TaskReviewer for LlmTaskReviewer {
    async fn review(&self, description: &str, result: &str) -> Judgment {
        // 无结果可审 → 直接通过（不产生无谓的 LLM 调用）
        if result.trim().is_empty() {
            return Judgment {
                verdict: Verdict::Pass,
                reason: "任务无结果输出".to_string(),
            };
        }

        let result_trunc = truncate_output(result, 2000);
        let prompt = build_task_review_prompt(description, &result_trunc);
        run_judge(
            &self.model_service,
            &self.model,
            prompt,
            0,
            fallback_task_review_pass,
        )
        .await
    }
}

/// 自审不可用时的兜底：通过（不因自审故障阻塞任务通知）。
fn fallback_task_review_pass() -> Judgment {
    Judgment {
        verdict: Verdict::Pass,
        reason: "自审不可用，默认通过".to_string(),
    }
}

/// 构建任务结果自审提示词（G4）。
fn build_task_review_prompt(description: &str, result: &str) -> String {
    format!(
        r#"你是一个后台任务结果审查员。审查以下自主子任务的执行结果是否**真正完成了任务目标**。

任务描述: {description}

执行结果摘要:
{result}

请判断结果是否完整、正确地完成了任务目标。特别关注：
- 结果是否直接回答了任务要求（而不是跑题/空泛/半途而废）
- 是否包含明确失败信号（报错、未完成声明、"无法完成"等）
- 是否只是复述了过程而没有交付结论

请用以下格式回复（只回复此格式，不要添加其他内容）:
VERDICT: PASS|FAIL|NEEDS_CHANGES
REASON: <一句话说明理由>
SUGGESTION: <如果 NEEDS_CHANGES，给出建议；否则留空>

判断指南:
- PASS: 结果完整达成任务目标
- FAIL: 结果明确失败或完全未完成任务
- NEEDS_CHANGES: 结果部分完成、质量存疑或需主任务复核/重试"#
    )
}

/// 共享 LLM 判断骨架：构造请求 → 调用 → 解析 → 失败/无内容回退。
///
/// 任务自审的判断流程使用（历史上有构建验证流程，已随 verify_build 工具移除）。
/// 仅 prompt 构造与兜底策略不同（调用方提供 fallback）。
async fn run_judge(
    model_service: &Arc<dyn ChatService>,
    model: &str,
    prompt: String,
    exit_code: i32,
    fallback: impl FnOnce() -> Judgment,
) -> Judgment {
    let request =
        ChatCompletionRequest::new(model, vec![tianyan::common::types::Message::user(&prompt)]);
    match model_service.chat_completion(request).await {
        Ok(response) => {
            let Some(content) = response.first_choice_content() else {
                return fallback();
            };
            parse_judgment(&content, exit_code)
        }
        Err(e) => {
            tracing::warn!(error = %e, "LLM 判断调用失败，回退");
            fallback()
        }
    }
}

/// 解析 LLM 回复中的判断。
fn parse_judgment(content: &str, exit_code: i32) -> Judgment {
    let verdict_line = content
        .lines()
        .find(|l| l.starts_with("VERDICT:"))
        .unwrap_or("");

    let reason_line = content
        .lines()
        .find(|l| l.starts_with("REASON:"))
        .unwrap_or("");

    let suggestion_line = content
        .lines()
        .find(|l| l.starts_with("SUGGESTION:"))
        .unwrap_or("");

    // 判定顺序：NEEDS_CHANGES → FAIL → PASS → 兜底。
    //
    // 三个标记互不为子串，顺序本身不改变歧义结果；但 `FAIL` 必须在 `PASS` 之前
    // 显式命中——生产调用点在自审路径恒传 `exit_code = 0`，若把 `FAIL` 留给 else
    // 分支（配合 exit_code），模型答 `VERDICT: FAIL` 会被静默判成 `Pass`（H1）。
    // `exit_code` 只在**完全没有 `VERDICT:` 行**（或行内无任何可识别标记）时兜底。
    let verdict = if verdict_line.contains("NEEDS_CHANGES") {
        let suggestion = suggestion_line
            .strip_prefix("SUGGESTION:")
            .unwrap_or("")
            .trim()
            .to_string();
        Verdict::NeedsChanges { suggestion }
    } else if verdict_line.contains("FAIL") {
        Verdict::Fail
    } else if verdict_line.contains("PASS") {
        Verdict::Pass
    } else {
        // 兜底：LLM 没有给出可识别的 VERDICT 行，按退出码判断
        if exit_code == 0 {
            Verdict::Pass // 无判据且退出码为 0 → 通过
        } else {
            Verdict::Fail
        }
    };

    let reason = reason_line
        .strip_prefix("REASON:")
        .unwrap_or("无法解析 LLM 判断结果")
        .trim()
        .to_string();

    Judgment { verdict, reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── 共享截断原语（`tianyan::common::llm_judge::truncate_output`）─────
    //
    // 这两条随 `executor/judge.rs` 一同迁来：它们锁的正是自审调用点的截断预算
    // （`truncate_output(result, 2000)` —— 上限 2000 字符 + 省略标记开销）。

    #[test]
    fn test_truncate_short_output_is_unchanged() {
        let short = "hello world";
        assert_eq!(truncate_output(short, 2000), short);
    }

    #[test]
    fn test_truncate_long_output() {
        let long = "a".repeat(3000);
        let truncated = truncate_output(&long, 2000);
        assert!(truncated.len() <= 2500); // Allow some overhead for truncation message
        assert!(truncated.contains("[内容被截断"));
    }

    // ── 判定解析（降级语义的核心）─────────────────────────────────────

    #[test]
    fn test_parse_judgment_pass() {
        let j = parse_judgment("VERDICT: PASS\nREASON: All good", 0);
        assert_eq!(j.verdict, Verdict::Pass);
    }

    #[test]
    fn test_parse_judgment_fail() {
        let j = parse_judgment("VERDICT: FAIL\nREASON: Compilation error", 1);
        assert_eq!(j.verdict, Verdict::Fail);
    }

    #[test]
    fn test_parse_judgment_needs_changes() {
        let j = parse_judgment(
            "VERDICT: NEEDS_CHANGES\nREASON: One test fails\nSUGGESTION: Fix the assertion on line 42",
            1,
        );
        assert!(matches!(j.verdict, Verdict::NeedsChanges { .. }));
    }

    /// H1 回归：`exit_code == 0`（生产自审路径的恒定入参）时 `VERDICT: FAIL`
    /// 必须判 `Fail`，不能因为「else + exit_code==0 → Pass」被吞掉。
    #[test]
    fn test_parse_judgment_fail_with_zero_exit_code() {
        let j = parse_judgment("VERDICT: FAIL\nREASON: 编译失败", 0);
        assert_eq!(j.verdict, Verdict::Fail);
        assert!(!j.verdict.is_pass());
        assert_eq!(j.reason, "编译失败");
    }

    /// 完全没有 `VERDICT:` 行 → 才允许按退出码兜底。
    #[test]
    fn test_parse_judgment_no_verdict_line_falls_back_to_exit_code() {
        let ok = parse_judgment("REASON: 没写结论行", 0);
        assert_eq!(ok.verdict, Verdict::Pass);

        let bad = parse_judgment("REASON: 没写结论行", 1);
        assert_eq!(bad.verdict, Verdict::Fail);
        assert_eq!(bad.reason, "没写结论行");
    }

    /// 空回复：既无 VERDICT 也无 REASON → 兜底走退出码 + 默认文案。
    #[test]
    fn test_parse_judgment_empty_content_uses_default_reason() {
        let j = parse_judgment("", 0);
        assert_eq!(j.verdict, Verdict::Pass);
        assert_eq!(j.reason, "无法解析 LLM 判断结果");

        let j = parse_judgment("", 2);
        assert_eq!(j.verdict, Verdict::Fail);
    }

    // ── G4 任务结果自审 ───────────────────────────────────────

    use tianyan::common::error::TianyanError;
    use tianyan::common::types::{Message, TokenUsage};
    use tianyan::model::types::{ChatChoice, ChatCompletionResponse};
    use tianyan::model::MockChatService;

    fn reviewer_with(mock: MockChatService) -> LlmTaskReviewer {
        LlmTaskReviewer::new(Arc::new(mock), "test-model")
    }

    fn mock_response(text: &str) -> ChatCompletionResponse {
        ChatCompletionResponse {
            id: "r1".to_string(),
            object: "chat.completion".to_string(),
            created: 0,
            model: "test".to_string(),
            choices: vec![ChatChoice {
                index: 0,
                message: Message::assistant(text.to_string()),
                finish_reason: Some("stop".to_string()),
            }],
            usage: TokenUsage::default(),
        }
    }

    #[tokio::test]
    async fn test_task_reviewer_pass() {
        let mut mock = MockChatService::new();
        mock.expect_chat_completion()
            .returning(|_| Ok(mock_response("VERDICT: PASS\nREASON: 结果完整达成目标")));
        let judgment = reviewer_with(mock)
            .review("整理日志文件", "已归档 12 个文件到 2026-08 目录")
            .await;
        assert!(judgment.verdict.is_pass());
    }

    #[tokio::test]
    async fn test_task_reviewer_needs_changes() {
        let mut mock = MockChatService::new();
        mock.expect_chat_completion().returning(|_| {
            Ok(mock_response(
                "VERDICT: NEEDS_CHANGES\nREASON: 只完成了一半\nSUGGESTION: 继续处理剩余文件",
            ))
        });
        let judgment = reviewer_with(mock)
            .review("整理日志文件", "已处理 6/12 个文件")
            .await;
        assert!(!judgment.verdict.is_pass());
        assert!(judgment.reason.contains("一半"));
    }

    /// H1 回归（生产路径）：`LlmTaskReviewer::review` 恒以 `exit_code = 0` 调解析，
    /// 模型回 `VERDICT: FAIL` 时自审结论必须是 `Fail` —— 否则自审形同虚设。
    #[tokio::test]
    async fn test_task_reviewer_fail_is_not_swallowed_as_pass() {
        let mut mock = MockChatService::new();
        mock.expect_chat_completion()
            .returning(|_| Ok(mock_response("VERDICT: FAIL\nREASON: 编译失败")));
        let judgment = reviewer_with(mock)
            .review("修复编译错误", "命令以 0 退出但实际未修复任何问题")
            .await;
        assert_eq!(judgment.verdict, Verdict::Fail);
        assert!(!judgment.verdict.is_pass());
        assert_eq!(judgment.reason, "编译失败");
    }

    #[tokio::test]
    async fn test_task_reviewer_empty_result_passes_without_llm() {
        // 空结果直接通过，不调用 LLM
        let mut mock = MockChatService::new();
        mock.expect_chat_completion().times(0);
        let judgment = reviewer_with(mock).review("任务", "  ").await;
        assert!(judgment.verdict.is_pass());
    }

    #[tokio::test]
    async fn test_task_reviewer_llm_error_defaults_pass() {
        // LLM 故障兜底通过（不阻塞任务通知）
        let mut mock = MockChatService::new();
        mock.expect_chat_completion()
            .returning(|_| Err(TianyanError::Custom("模型不可用".to_string())));
        let judgment = reviewer_with(mock)
            .review("任务", "有结果内容但 LLM 不可用")
            .await;
        assert!(judgment.verdict.is_pass());
    }
}
