//! 审批工作流管理器。
//!
//! 状态机（待审批/已确认）+ 自动规则匹配 + 人工审批通道 + 审计记录。
//! 数据类型定义见 `tianyan::executor::approval`（**留 core**，
//! 见 crate 文档「为什么 `types` 留 core」）。
//!
//! 本文件的**唯一**语义改写是末尾的 [`impl ApprovalGate for ApprovalWorkflow`]
//! （ADR-049 期 3-T1 新增的契约实现，逐方法委托给下方既有的固有方法）；
//! 其余内容与迁移前逐字一致，只有 `crate::…` → `tianyan::…` 的路径前缀差异。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{oneshot, RwLock};

use tianyan::executor::approval::{
    action_fingerprint, ActionPattern, ApprovalCondition, ApprovalDecision, ApprovalGate,
    ApprovalRecord, ApprovalRequest, ApprovalResponse, ApprovalStatusSnapshot,
    ApprovalWorkflowConfig, RiskLevel,
};
use tianyan::executor::Action;

use tianyan::agent::working_set::WorkingSetRegistry;
use tianyan::config::ApprovalMode;
use tianyan::notification::SharedNotificationSink;

/// 审批挂起通知器。
///
/// 人工审批请求挂起等待时调用（GUI 审批面板通道），把请求告知用户——
/// 否则后台任务等无人值守场景的审批请求会静默挂起（直到超时拒绝）。
#[async_trait::async_trait]
pub trait ApprovalPendingNotifier: Send + Sync {
    /// 审批请求挂起等待人工响应时调用。
    async fn on_approval_pending(&self, request: &ApprovalRequest);
}

/// 默认通知器：把审批请求作为 System 消息持久化到所属会话。
///
/// 前台任务：用户正在对话，流式停止即感知，System 消息给出审批面板指引；
/// 后台任务：审批请求不再静默——用户回到会话即看到待处理请求，
/// 到审批面板批准/拒绝后任务经 oneshot 通道恢复继续。
/// 可选注入系统通知通道：挂起时同时发出桌面通知（无人值守场景即时提醒）。
pub struct SessionApprovalNotifier {
    /// 会话工作集（ADR-039：审批挂起通知落库的唯一写入口）。
    working_sets: Arc<WorkingSetRegistry>,
    notification: Option<SharedNotificationSink>,
}

impl SessionApprovalNotifier {
    /// 创建通知器。
    pub fn new(working_sets: Arc<WorkingSetRegistry>) -> Self {
        Self {
            working_sets,
            notification: None,
        }
    }

    /// 设置系统通知通道（挂起时发出桌面通知；未注入时仅持久化会话消息）。
    pub fn with_notification_sink(mut self, sink: SharedNotificationSink) -> Self {
        self.notification = Some(sink);
        self
    }
}

/// 构建审批挂起通知文本。
pub fn build_approval_pending_text(request: &ApprovalRequest) -> String {
    format!(
        "[审批请求] 操作需要人工确认：{}（风险等级：{}，请求 ID：{}）。\n请到「审批」面板批准或拒绝；超时（{} 秒）将默认拒绝。",
        request.action_description, request.risk_level, request.request_id, request.timeout_secs
    )
}

#[async_trait::async_trait]
impl ApprovalPendingNotifier for SessionApprovalNotifier {
    async fn on_approval_pending(&self, request: &ApprovalRequest) {
        // ADR-039 收口 ①：单点落库（唯一写入口；未装配/加载失败由单点告警）
        tianyan::agent::background::persist_system_message(
            Some(&self.working_sets),
            &request.session_id,
            build_approval_pending_text(request),
        )
        .await;

        // 桌面系统通知：审批挂起时即时提醒用户（非阻塞；未注入时静默）
        if let Some(sink) = &self.notification {
            sink.notify("需要审批", &build_approval_pending_text(request));
        }
    }
}

/// 审批工作流管理器。
///
/// 管理工具执行的审批流程，支持自动审批规则和人工审批。
pub struct ApprovalWorkflow {
    config: ApprovalWorkflowConfig,
    pending_approvals: Arc<RwLock<HashMap<String, PendingApproval>>>,
    records: Arc<RwLock<Vec<ApprovalRecord>>>,
    /// 用户已确认的操作指纹集合（经"询问用户"降级链路获得批准后记录）。
    confirmed_actions: Arc<RwLock<HashSet<String>>>,
    /// 审批挂起通知器（GUI 审批通道挂起时告知用户）。
    pending_notifier: Option<Arc<dyn ApprovalPendingNotifier>>,
}

/// 待处理审批。
struct PendingApproval {
    request: ApprovalRequest,
    response_tx: oneshot::Sender<ApprovalResponse>,
}

/// 路径段集合（按 `/` 与 `\\` 切分；小写归一——Windows 文件系统大小写不敏感）。
fn path_segments(path: &str) -> Vec<String> {
    path.to_lowercase()
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// 写文件是否命中关键路径（High 风险）：目录段精确匹配系统目录；
/// 文件名段命中环境/配置文件形态（`.env*`、`config.y*ml*`）。
///
/// 与此前的 `contains` 子串匹配的区别：按路径段匹配避免误判——
/// `myconfig.yaml.bak` 这类目录名/文件名前缀仍命中（保守方向），
/// 但 `/etc2/`、`C:\\WindowsBackup` 等子串巧合不再命中；
/// 大小写统一归一（`c:\\windows\\...` 同样命中）。
fn is_critical_write_path(path: &str) -> bool {
    let segments = path_segments(path);
    // 系统目录段：/etc/、/usr/、/bin/、/sbin/、C:\\Windows\\、C:\\Program Files\\
    if segments.iter().any(|s| {
        matches!(
            s.as_str(),
            "etc" | "usr" | "bin" | "sbin" | "windows" | "program files"
        )
    }) {
        return true;
    }
    // 文件名段：.env（含 .env.local 等变体）、config.y*ml*（yaml/yml 及 example 变体）
    if let Some(file) = segments.last() {
        if file.starts_with(".env") || file.starts_with("config.y") {
            return true;
        }
    }
    false
}

/// 写文件是否命中测试/临时目录语义（Low Risk）：路径段按非字母数字
/// 分词后含 test/tests/temp/tmp 词（如 `test.txt`、`tests/foo.rs`、
/// `tmp/x`、`unit_test.rs`）。
///
/// 与此前的 `contains("test")` 子串匹配的区别：`attestation.txt`、
/// `latest_report.md`（"latest" 含 "test"）、`attempt.log`（含 "tmp"）等
/// 非测试文件不再被误降级为 Low（绕过审批门控的安全漏洞方向）。
fn is_test_or_temp_path(path: &str) -> bool {
    path_segments(path).iter().any(|seg| {
        seg.split(|c: char| !c.is_alphanumeric())
            .any(|w| matches!(w, "test" | "tests" | "temp" | "tmp"))
    })
}

/// 写目标路径的风险定级（`ApplyEdit` / `ApplyPatch` 用，T1-16）。
///
/// 关键路径（系统目录 / `.env` / `config.y*`）→ High：与 `WriteFile` 同口径
/// （此前恒 Medium——同一次“改 `.env`”用 write_file 判 High、用 apply_edit/
/// apply_patch 只判 Medium，风险定级可被工具选择绕过）。
///
/// **不做**测试/临时路径的 Low 降级（有意）：`WriteFile` 创建测试文件确实
/// 低风险，而 `apply_edit`/`apply_patch` 修改的是**已存在文件**（可能含生产
/// 代码）——降级会让“改 tests/ 下的文件”绕过确认门。保守留 Medium。
fn write_target_risk(path: &str) -> RiskLevel {
    if is_critical_write_path(path) {
        RiskLevel::High
    } else {
        RiskLevel::Medium
    }
}

/// 从补丁文本提取文件路径（`*** Update File:` / `*** Add File:` / `*** Delete File:`
/// 信封头部）——多文件补丁逐个定级后取最严（T1-16）。
fn patch_file_paths(patch: &str) -> Vec<String> {
    patch
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            for prefix in ["*** Update File:", "*** Add File:", "*** Delete File:"] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    let path = rest.trim();
                    if !path.is_empty() {
                        return Some(path.to_string());
                    }
                }
            }
            None
        })
        .collect()
}

/// 技能名是否命中危险关键词（shell/exec/delete/remove）：按非字母数字
/// 分词后精确匹配——`executive_summary` 不再误命中 "exec"，
/// `delete_all_files` 仍命中 "delete"。
fn is_dangerous_skill(skill_id: &str) -> bool {
    let lower = skill_id.to_lowercase();
    ["shell", "exec", "delete", "remove"]
        .iter()
        .any(|k| lower.split(|c: char| !c.is_alphanumeric()).any(|w| w == *k))
}

/// 判定用命令名（剥壳后的内层命令名）。
///
/// 唯一事实源是 core 的 `tianyan::executor::command::judged_command_name`
/// （黑名单 / 风险分级 / 白名单 / 审批"总是询问"四处共用）：`sudo rm -rf /`
/// → `rm`。插件侧**不复制**包装器清单，避免两份口径同时漂移。
fn judged_name(command: &str) -> String {
    tianyan::executor::command::judged_command_name(command)
}

/// 命令名是否命中单词模式：精确相等，或"扩展名后缀"匹配。
///
/// 入参 `name` 必须是剥壳后的判定命令名（`judged_name` 的返回值）——原命令的
/// 首词在 `sudo rm …` 这类包装形态下是 `sudo`，直接比对会被绕过。
fn command_word_matches(name: &str, pat: &str) -> bool {
    name == pat || name.ends_with(&format!(".{}", pat))
}

/// 剥壳后的"判定用命令文本"（多词 `CommandPattern` 判参数前缀的输入）。
///
/// 剥壳结论取自 core 的 [`judged_name`]；插件侧只做"定位内层命令起点"：
/// 在按词切分的**尾部**里取"首词剥壳结果等于整条命令判定命令名"的最短尾部
/// （`sudo rm -rf /` → `rm -rf /`；`bash -c "rm -rf /"` → `"rm -rf /"`）。
/// 定位不到（剥不出内层，如 `bash script.sh`）时回退原命令——保持既有行为，
/// 且此时判定命令名仍是回退口径的首词，不会凭空多匹配。
fn judged_command_text(command: &str) -> String {
    let name = judged_name(command);
    let tokens: Vec<&str> = command.split_whitespace().collect();
    for i in 0..tokens.len() {
        let first = tokens[i].trim_matches(|c| c == '"' || c == '\'');
        if first.is_empty() {
            continue;
        }
        if judged_name(first) != name {
            continue;
        }
        return tokens[i..].join(" ");
    }
    command.trim().to_string()
}

/// 多词模式（如 `rm -rf /`）判剥壳后命令的**前缀**（大小写不敏感，兼容 Windows）。
///
/// 与 [`Self::matches_prompt_command`] 同形：先由判定命令名确认"真正执行的是什么
/// 命令"，再比参数前缀——否则 `echo rm -rf /` 这类把危险串当参数的命令会误命中。
fn command_prefix_matches(inner: &str, pat: &str) -> bool {
    let strip = |s: &str| -> String {
        s.chars()
            .filter(|c| *c != '"' && *c != '\'')
            .collect::<String>()
            .to_lowercase()
    };
    strip(inner)
        .trim_start()
        .starts_with(strip(pat).trim_start())
}

/// 归一路径用于前缀匹配：小写 + `\` → `/` + 去尾部斜杠（Windows 大小写不敏感）。
fn normalize_match_path(path: &str) -> String {
    path.trim()
        .to_lowercase()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

/// 路径前缀匹配（**按段边界**：`/etc` 不匹配 `/etc2/x`）。
///
/// 与关键路径判定（[`is_critical_write_path`]）同口径：段边界比较，避免子串巧合。
/// 空前缀不匹配任何路径（fail-closed：空模式不应变成"放行一切"）。
fn path_matches_pattern(path: &str, pat: &str) -> bool {
    let p = normalize_match_path(path);
    let pat = normalize_match_path(pat);
    if pat.is_empty() || p.is_empty() {
        return false;
    }
    p == pat || p.starts_with(&format!("{}/", pat))
}

/// 取 Action 携带的路径（`ApprovalCondition::PathMatch` 的判定输入）。
///
/// 覆盖所有带路径字段的 Action：`ReadFile` / `WriteFile` / `ApplyEdit` 取 `path`；
/// `ApplyPatch` 取 `path` 与补丁内所有 `*** Update/Add/Delete File:` 目标；
/// `SearchCode` 取 `scope`；`ExecuteCommand` 取 `cwd`；`CallSkill` 无路径。
fn action_paths(action: &Action) -> Vec<String> {
    match action {
        Action::ReadFile { path } | Action::WriteFile { path, .. } => vec![path.clone()],
        Action::ApplyEdit { path, .. } => vec![path.clone()],
        Action::ApplyPatch { path, patch } => {
            let mut paths = vec![path.clone()];
            paths.extend(patch_file_paths(patch));
            paths
        }
        Action::SearchCode { scope, .. } => scope.iter().cloned().collect(),
        Action::ExecuteCommand { cwd, .. } => cwd.iter().cloned().collect(),
        Action::CallSkill { .. } => Vec::new(),
    }
}

/// 加载期告警：规则使用暂未实现的条件（`ArgsMatch`）时提示"规则不会生效"。
///
/// `ApprovalCondition::ArgsMatch` 在 core 的类型文档里即标注"匹配逻辑当前未启用，
/// 保留扩展位"——若配置了它，规则将永不匹配（此前静默 `false` 无日志）。构造期
/// 即告警，避免"配了黑名单规则却从未生效"的静默失效（`All`/`Any` 组合递归检查）。
fn warn_unsupported_conditions(config: &ApprovalWorkflowConfig) {
    fn walk(rule: &str, condition: &ApprovalCondition) {
        match condition {
            ApprovalCondition::ArgsMatch(pattern) => tracing::warn!(
                rule = %rule,
                pattern = %pattern,
                "自动审批规则使用暂未实现的条件 ApprovalCondition::ArgsMatch：\
                 该条件不会匹配（规则不会生效），请改用 PathMatch / RiskBelow 等条件"
            ),
            ApprovalCondition::All(conditions) | ApprovalCondition::Any(conditions) => {
                for c in conditions {
                    walk(rule, c);
                }
            }
            _ => {}
        }
    }
    for rule in &config.auto_approval_rules {
        walk(&rule.name, &rule.condition);
    }
}

impl ApprovalWorkflow {
    /// 创建新的审批工作流。
    pub fn new(config: ApprovalWorkflowConfig) -> Self {
        warn_unsupported_conditions(&config);
        Self {
            config,
            pending_approvals: Arc::new(RwLock::new(HashMap::new())),
            records: Arc::new(RwLock::new(Vec::new())),
            confirmed_actions: Arc::new(RwLock::new(HashSet::new())),
            pending_notifier: None,
        }
    }

    /// 设置审批挂起通知器（装配层注入）。
    pub fn with_pending_notifier(mut self, notifier: Arc<dyn ApprovalPendingNotifier>) -> Self {
        self.pending_notifier = Some(notifier);
        self
    }

    /// 获取工作流配置（快照拷贝）。
    pub fn config(&self) -> ApprovalWorkflowConfig {
        self.config.clone()
    }

    /// 获取用户已确认的操作指纹数量。
    pub async fn confirmed_action_count(&self) -> usize {
        self.confirmed_actions.read().await.len()
    }

    /// 记录用户对该操作的确认（来自"询问用户"降级链路）。
    pub async fn record_user_confirmation(&self, action: &Action) {
        let fp = action_fingerprint(action);
        self.confirmed_actions.write().await.insert(fp);
        tracing::info!(action = ?action, "用户已确认执行该操作");
    }

    /// 记录用户对指定指纹操作的确认（指纹由 [`action_fingerprint`] 生成）。
    pub async fn record_user_confirmation_by_fingerprint(&self, fingerprint: &str) {
        self.confirmed_actions
            .write()
            .await
            .insert(fingerprint.to_string());
    }

    /// 检查操作是否已被用户确认。
    pub async fn is_action_confirmed(&self, action: &Action) -> bool {
        let fp = action_fingerprint(action);
        self.confirmed_actions.read().await.contains(&fp)
    }

    /// 评估操作的风险等级。
    pub fn assess_risk(&self, action: &Action) -> RiskLevel {
        match action {
            Action::ReadFile { .. } => RiskLevel::Safe,
            Action::SearchCode { .. } => RiskLevel::Safe,
            Action::WriteFile { path, .. } => {
                if is_critical_write_path(path) {
                    RiskLevel::High
                } else if is_test_or_temp_path(path) {
                    RiskLevel::Low
                } else {
                    RiskLevel::Medium
                }
            }
            Action::ExecuteCommand { command, .. } => {
                // 命令风险定级单一事实源（security.rs classify_command_risk）：
                // Blocked/Dangerous → Critical（需用户确认），Moderate → Medium，Low → Low。
                // 逐段取最严（T0-2）：`;`/`&&`/`||`/`|`/换行 切分的每一段独立
                // 定级后取最高风险——修复前只按整条首词定级（`git status &&
                // rm -rf /` 被低估为 Medium，危险命令确认门被绕过）；命令名经
                // extract_command_base 归一（小写、无路径/后缀），与 check_command
                // 同一匹配语义（此前为 contains 子串匹配，会误伤 rmdir→rm 等边缘命令名）。
                use tianyan::executor::CommandRisk;
                let risk = tianyan::executor::split_command_segments(command)
                    .iter()
                    .map(|seg| {
                        // 取词口径与黑名单一致：剥壳后的内层命令（`sudo dd …` → `dd`）
                        let name = tianyan::executor::command::judged_command_name(seg);
                        tianyan::executor::classify_command_risk(&name)
                    })
                    .max_by_key(|r| match r {
                        CommandRisk::Low => 0,
                        CommandRisk::Moderate => 1,
                        CommandRisk::Dangerous => 2,
                        CommandRisk::Blocked => 3,
                    })
                    .unwrap_or(CommandRisk::Low);
                match risk {
                    CommandRisk::Blocked | CommandRisk::Dangerous => RiskLevel::Critical,
                    CommandRisk::Moderate => RiskLevel::Medium,
                    CommandRisk::Low => RiskLevel::Low,
                }
            }
            Action::CallSkill { skill_id, .. } => {
                if is_dangerous_skill(skill_id) {
                    RiskLevel::High
                } else {
                    RiskLevel::Low
                }
            }
            // T1-16：与 WriteFile **同口径**（此前恒 Medium——同一次“改 `.env`”
            // 用 write_file 判 High、用 apply_edit/apply_patch 只判 Medium，
            // 风险定级可被工具选择绕过）。多文件补丁按涉及路径取最严。
            Action::ApplyEdit { path, .. } => write_target_risk(path),
            Action::ApplyPatch { path, patch } => std::iter::once(write_target_risk(path))
                .chain(patch_file_paths(patch).iter().map(|p| write_target_risk(p)))
                .max()
                .unwrap_or(RiskLevel::Medium),
        }
    }

    /// 请求审批（主循环路径：可按配置等待人工审批）。
    ///
    /// - `session_id` - 会话 ID
    /// - `action` - 要执行的操作
    /// - returns: 审批响应（异步等待）
    pub async fn request_approval(
        &self,
        session_id: &str,
        action: &Action,
    ) -> tianyan::common::error::Result<ApprovalResponse> {
        self.request_approval_internal(session_id, action, true)
            .await
    }

    /// 请求审批（子任务路径：**永不等待人工响应**）。
    ///
    /// 子 agent 是主 agent 意图的执行器，任务下发即授权边界——遇到未授权
    /// 的新危险操作时不交互、不挂起，立即拒绝；拒绝原因携带"需要主任务
    /// 授权"标记，由子 agent 上报主 agent，在主对话中向用户确认。
    pub async fn request_approval_no_wait(
        &self,
        session_id: &str,
        action: &Action,
    ) -> tianyan::common::error::Result<ApprovalResponse> {
        self.request_approval_internal(session_id, action, false)
            .await
    }

    async fn request_approval_internal(
        &self,
        session_id: &str,
        action: &Action,
        allow_human_wait: bool,
    ) -> tianyan::common::error::Result<ApprovalResponse> {
        let risk_level = self.assess_risk(action);

        // "总是询问"命令：强制走人工审批/询问，不被任何自动放行路径放行
        let forced_prompt = self.matches_prompt_command(action);

        // 检查自动审批规则（Deny 规则优先；总是询问命令跳过）
        if !forced_prompt && self.config.enable_auto_approval {
            if let Some(decision) = self.check_auto_approval(action, risk_level) {
                tracing::info!(
                    action = ?action,
                    decision = ?decision,
                    "自动审批决策"
                );
                return Ok(ApprovalResponse {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    decision,
                    reason: Some("自动审批规则匹配".to_string()),
                    responded_at: chrono::Utc::now(),
                    approved_by: "auto".to_string(),
                    edited_command: None,
                });
            }
        }

        // 模式短路（ADR-033）：全自主——黑名单外全放行并记录审计
        // （总是询问命令除外；黑名单 Deny 已在上方规则评估中优先处理）。
        if !forced_prompt && self.config.mode == ApprovalMode::Autonomous {
            let request = ApprovalRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                session_id: session_id.to_string(),
                action_description: format!("{:?}", action),
                action: action.clone(),
                risk_level,
                requested_at: chrono::Utc::now(),
                timeout_secs: self.config.default_timeout_secs,
            };
            let response = ApprovalResponse {
                request_id: request.request_id.clone(),
                decision: ApprovalDecision::Approve,
                reason: Some("全自主模式：自动批准".to_string()),
                responded_at: chrono::Utc::now(),
                approved_by: "auto".to_string(),
                edited_command: None,
            };
            tracing::info!(
                session_id = %session_id,
                action = ?action,
                risk_level = %risk_level,
                decision = ?response.decision,
                "全自主模式自动审批（审计）"
            );
            self.record_approval_audit(request, Some(response.clone()))
                .await;
            return Ok(response);
        }

        // 如果风险等级为 Safe，直接通过（总是询问命令除外）
        if !forced_prompt && risk_level == RiskLevel::Safe {
            return Ok(ApprovalResponse {
                request_id: uuid::Uuid::new_v4().to_string(),
                decision: ApprovalDecision::Approve,
                reason: Some("安全操作，无需审批".to_string()),
                responded_at: chrono::Utc::now(),
                approved_by: "system".to_string(),
                edited_command: None,
            });
        }

        // 如果风险等级为 Critical，默认拒绝
        if risk_level.default_deny() {
            return Ok(ApprovalResponse {
                request_id: uuid::Uuid::new_v4().to_string(),
                decision: ApprovalDecision::Deny,
                reason: Some(format!("危险操作（{}），默认拒绝", risk_level)),
                responded_at: chrono::Utc::now(),
                approved_by: "system".to_string(),
                edited_command: None,
            });
        }

        // 确认/交互模式（ADR-033）：检查用户是否已通过"询问用户"链路确认过该操作
        //
        // 「总是询问」命令**不受**已确认集合放行：`confirmed_actions` 是进程级
        // HashSet（无 TTL），用户点过一次「允许」后同一命令在本进程内永不再问——
        // 若这里放行 `forced_prompt` 命令，`prompt_commands` 的"每次都问"语义就被
        // 一次确认永久绕过（与上方自动规则/Autonomous/Safe 三处 `!forced_prompt`
        // 守卫口径不一致）。故此处同样加守卫，让命中命令继续走人工挂起/拒绝分支。
        if !forced_prompt && self.is_action_confirmed(action).await {
            return Ok(ApprovalResponse {
                request_id: uuid::Uuid::new_v4().to_string(),
                decision: ApprovalDecision::Approve,
                reason: Some("用户已确认执行该操作".to_string()),
                responded_at: chrono::Utc::now(),
                approved_by: "user".to_string(),
                edited_command: None,
            });
        }

        // 交互模式（ADR-033）且允许等待时：挂起等待人工审批响应（带超时）。
        // 总是询问命令在这里强制挂起等待人工响应。
        if self.config.mode == ApprovalMode::Interactive && allow_human_wait {
            return self
                .wait_for_human_approval(session_id, action, risk_level)
                .await;
        }

        // 子任务路径（不允许等待）：立即拒绝，由子 agent 上报主 agent，
        // 在主对话中向用户确认后重新委托。
        let reason = if !allow_human_wait {
            format!("子任务操作需要主任务授权确认：{:?}", action)
        } else {
            format!("需要用户确认：{:?}", action)
        };
        Ok(ApprovalResponse {
            request_id: uuid::Uuid::new_v4().to_string(),
            decision: ApprovalDecision::Deny,
            reason: Some(reason),
            responded_at: chrono::Utc::now(),
            approved_by: "system".to_string(),
            edited_command: None,
        })
    }

    /// 等待人工审批响应（GUI 审批通道接入后使用），超时默认拒绝。
    async fn wait_for_human_approval(
        &self,
        session_id: &str,
        action: &Action,
        risk_level: RiskLevel,
    ) -> tianyan::common::error::Result<ApprovalResponse> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();

        let request = ApprovalRequest {
            request_id: request_id.clone(),
            session_id: session_id.to_string(),
            action_description: format!("{:?}", action),
            action: action.clone(),
            risk_level,
            requested_at: chrono::Utc::now(),
            timeout_secs: self.config.default_timeout_secs,
        };

        {
            let mut pending = self.pending_approvals.write().await;
            if pending.len() >= self.config.max_pending_approvals {
                return Err(tianyan::common::error::TianyanError::Custom(
                    "内部错误：待处理审批数量超过上限".to_string(),
                ));
            }
            pending.insert(
                request_id.clone(),
                PendingApproval {
                    request: request.clone(),
                    response_tx: tx,
                },
            );
        }

        // 挂起通知：告知用户有审批请求待处理（后台任务不再静默等待）
        if let Some(notifier) = &self.pending_notifier {
            notifier.on_approval_pending(&request).await;
        }

        // 等待审批响应（带超时）
        let timeout = Duration::from_secs(self.config.default_timeout_secs);
        let response = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) | Err(_) => {
                // 超时或通道关闭，默认拒绝
                ApprovalResponse {
                    request_id: request_id.clone(),
                    decision: ApprovalDecision::Deny,
                    reason: Some("审批超时，默认拒绝".to_string()),
                    responded_at: chrono::Utc::now(),
                    approved_by: "system".to_string(),
                    edited_command: None,
                }
            }
        };

        // 清理待处理列表
        {
            let mut pending = self.pending_approvals.write().await;
            pending.remove(&request_id);
        }

        // 记录审批历史
        self.record_approval_audit(request, Some(response.clone()))
            .await;

        Ok(response)
    }

    /// 记录审批审计（仅当 `persist_records` 开启时）。
    async fn record_approval_audit(
        &self,
        request: ApprovalRequest,
        response: Option<ApprovalResponse>,
    ) {
        if !self.config.persist_records {
            return;
        }
        let record = ApprovalRecord {
            request,
            response: response.clone(),
            execution_result: None,
            edited_command: response.as_ref().and_then(|r| r.edited_command.clone()),
        };
        let mut records = self.records.write().await;
        records.push(record);
    }

    /// 响应审批请求。
    ///
    /// - `request_id` - 请求 ID
    /// - `decision` - 审批决策
    /// - `reason` - 审批理由
    /// - `approved_by` - 审批者
    /// - `edited_command` - 用户编辑后的命令（纠正/改写场景；仅
    ///   decision=Approve 且提供时生效，记入审计，不影响实际执行）
    pub async fn respond_to_approval(
        &self,
        request_id: &str,
        decision: ApprovalDecision,
        reason: Option<String>,
        approved_by: &str,
        edited_command: Option<String>,
    ) -> tianyan::common::error::Result<()> {
        let mut pending = self.pending_approvals.write().await;

        if let Some(pending_approval) = pending.remove(request_id) {
            // 编辑命令仅对"批准"语义生效；空字符串视为未提供
            let edited = if decision == ApprovalDecision::Approve {
                edited_command.filter(|c| !c.trim().is_empty())
            } else {
                None
            };
            if let Some(cmd) = &edited {
                tracing::info!(
                    request_id = %request_id,
                    edited_command = %cmd,
                    "审批批准时收到用户编辑后的命令（仅审计/通知，实际执行仍按原命令）"
                );
            }
            let response = ApprovalResponse {
                request_id: request_id.to_string(),
                decision,
                reason,
                responded_at: chrono::Utc::now(),
                approved_by: approved_by.to_string(),
                edited_command: edited,
            };

            if let Err(e) = pending_approval.response_tx.send(response) {
                tracing::warn!(error = ?e, "发送审批响应失败");
            }
            Ok(())
        } else {
            Err(tianyan::common::error::TianyanError::not_found(
                "审批请求不存在或已超时",
            ))
        }
    }

    /// 检查自动审批规则。
    ///
    /// 评估顺序：**Deny 规则优先**——先匹配所有拒绝规则（强制拒绝，
    /// 无视 Approve 规则的配置顺序），再匹配放行规则（Approve /
    /// RequestMoreInfo），保证黑名单命令不被白名单规则覆盖。
    ///
    /// `pub(crate)`：审批模块内部（含模块测试）可访问，不对外暴露。
    pub(crate) fn check_auto_approval(
        &self,
        action: &Action,
        risk_level: RiskLevel,
    ) -> Option<ApprovalDecision> {
        // 第一遍：Deny 规则（拒绝优先）
        for rule in &self.config.auto_approval_rules {
            if !rule.enabled || rule.decision != ApprovalDecision::Deny {
                continue;
            }
            if self.matches_pattern(action, &rule.action_pattern)
                && self.matches_condition(action, risk_level, &rule.condition)
            {
                return Some(ApprovalDecision::Deny);
            }
        }
        // 第二遍：放行规则（Approve / RequestMoreInfo）
        for rule in &self.config.auto_approval_rules {
            if !rule.enabled || rule.decision == ApprovalDecision::Deny {
                continue;
            }
            if self.matches_pattern(action, &rule.action_pattern)
                && self.matches_condition(action, risk_level, &rule.condition)
            {
                return Some(rule.decision);
            }
        }
        None
    }

    /// 检查操作是否命中"总是询问"命令列表。
    ///
    /// 匹配语义与 [`Self::matches_pattern`] 的 `CommandPattern` 一致：
    /// 命令首词精确匹配或扩展名后缀匹配（如 `git.exe` 命中 `git`）。
    /// 命中的命令强制走人工审批/询问，不被自动放行。
    fn matches_prompt_command(&self, action: &Action) -> bool {
        if self.config.prompt_commands.is_empty() {
            return false;
        }
        let Action::ExecuteCommand { command, .. } = action else {
            return false;
        };
        // 取词口径与黑名单/风险分级一致（剥壳后的内层命令）：否则 `sudo git push`
        // 这类包装形态会绕过"总是询问"（`prompt_commands = ["git"]`）。
        // 与 `matches_pattern` 的 `CommandPattern` 共用 `judged_name` +
        // `command_word_matches`（同一口径、同一实现）。
        let cmd = judged_name(command);
        self.config
            .prompt_commands
            .iter()
            .any(|p| command_word_matches(&cmd, p))
    }

    /// 检查操作是否匹配模式。
    ///
    /// `CommandPattern` 的取词口径与风险分级 / 黑名单 / [`Self::matches_prompt_command`]
    /// **同一剥壳口径**（[`judged_name`]）：此前对**原命令**取首词/前缀，`sudo rm -rf /`
    /// 的首词是 `sudo`，于是 `Deny + CommandPattern("rm")`（或 `CommandPattern("rm -rf /")`）
    /// 整体失配——护栏可被一个 `sudo` 前缀绕过。
    fn matches_pattern(&self, action: &Action, pattern: &ActionPattern) -> bool {
        match (action, pattern) {
            (_, ActionPattern::Any) => true,
            (Action::ExecuteCommand { command, .. }, ActionPattern::CommandPattern(pat)) => {
                let pat = pat.trim();
                let Some(first_pat) = pat.split_whitespace().next() else {
                    return false;
                };
                // 第一步（两种模式共用）：判定命令名是否命中模式首词。
                // 剥壳后的内层命令名 → `sudo rm …` 命中 `CommandPattern("rm")`。
                if !command_word_matches(&judged_name(command), first_pat) {
                    return false;
                }
                // 单词模式到此即可（兼容既有行为）；多词模式（如 `rm -rf /`）
                // 再按**剥壳后的整条命令**判前缀（`sudo rm -rf /` → `rm -rf /` 命中，
                // 大小写不敏感，兼容 Windows 命令）。
                if pat.split_whitespace().count() == 1 {
                    return true;
                }
                command_prefix_matches(&judged_command_text(command), pat)
            }
            (Action::WriteFile { path, .. }, ActionPattern::WriteFilePattern(pat)) => {
                path.starts_with(pat)
            }
            (Action::CallSkill { skill_id, .. }, ActionPattern::SkillPattern(pat)) => {
                skill_id == pat
            }
            _ => false,
        }
    }

    /// 检查条件是否满足。
    ///
    /// 无 `_ => false` 兜底：`ApprovalCondition` 的每个变体都必须显式表态（core 新增
    /// 变体时此处编译失败，而不是静默"永不匹配"）。`ArgsMatch` 语义仍是 core 文档
    /// 标注的"保留扩展位"，故显式返回 `false` **并告警**。
    fn matches_condition(
        &self,
        action: &Action,
        risk_level: RiskLevel,
        condition: &ApprovalCondition,
    ) -> bool {
        match condition {
            ApprovalCondition::Always => true,
            ApprovalCondition::RiskBelow(threshold) => risk_level < *threshold,
            // 路径前缀匹配（按段边界、大小写归一）：`WriteFile`/`ReadFile`/`ApplyEdit`
            // 的 `path`、`ApplyPatch` 的 path + 补丁内目标、`SearchCode` 的 `scope`、
            // `ExecuteCommand` 的 `cwd`。
            ApprovalCondition::PathMatch(pat) => action_paths(action)
                .iter()
                .any(|p| path_matches_pattern(p, pat)),
            ApprovalCondition::ArgsMatch(pat) => {
                tracing::warn!(
                    action = ?action,
                    pattern = %pat,
                    "ApprovalCondition::ArgsMatch 暂未实现：该条件不会匹配（规则不会生效）"
                );
                false
            }
            ApprovalCondition::All(conditions) => conditions
                .iter()
                .all(|c| self.matches_condition(action, risk_level, c)),
            ApprovalCondition::Any(conditions) => conditions
                .iter()
                .any(|c| self.matches_condition(action, risk_level, c)),
        }
    }

    /// 获取待处理审批列表。
    pub async fn get_pending_approvals(&self) -> Vec<ApprovalRequest> {
        let pending = self.pending_approvals.read().await;
        pending.values().map(|p| p.request.clone()).collect()
    }

    /// 获取审批历史记录。
    pub async fn get_approval_records(&self) -> Vec<ApprovalRecord> {
        let records = self.records.read().await;
        records.clone()
    }
}

/// 审批门控契约实现（ADR-049 期 3-T1）。
///
/// 逐方法**只做委托**，无语义改写：审批决策顺序、审计记录、`ApprovalMode`
/// 三态语义全部由上方固有方法决定（迁移前后逐字一致）。
///
/// 注意两处同名方法：`respond_to_approval` 与
/// `record_user_confirmation_by_fingerprint` 在固有 `impl` 里有同名同签名方法，
/// 因此这里用**完全限定**的固有调用（`<ApprovalWorkflow>::…`）明确指向固有
/// 实现——不依赖「固有方法优先于 trait 方法」的解析规则，读代码不必推理是否递归。
#[async_trait::async_trait]
impl ApprovalGate for ApprovalWorkflow {
    async fn authorize(
        &self,
        session_id: &str,
        action: &Action,
        allow_human_wait: bool,
    ) -> tianyan::common::error::Result<ApprovalResponse> {
        self.request_approval_internal(session_id, action, allow_human_wait)
            .await
    }

    async fn status(&self) -> ApprovalStatusSnapshot {
        // 与迁移前 `Agent::approval_status` 的组装逻辑逐字一致（倒序 + 截断 50）。
        // `pending_confirmations` 属**核心侧**状态（`Agent::pending_approval_fingerprints`），
        // 插件不拥有它，恒填空数组，由协调器覆写。
        let mut records = self.get_approval_records().await;
        records.reverse();
        records.truncate(50);
        ApprovalStatusSnapshot {
            config: self.config(),
            pending_approvals: self.get_pending_approvals().await,
            pending_confirmations: Vec::new(),
            recent_records: records,
            confirmed_action_count: self.confirmed_action_count().await,
        }
    }

    async fn respond_to_approval(
        &self,
        request_id: &str,
        decision: ApprovalDecision,
        reason: Option<String>,
        approved_by: &str,
        edited_command: Option<String>,
    ) -> tianyan::common::error::Result<()> {
        <ApprovalWorkflow>::respond_to_approval(
            self,
            request_id,
            decision,
            reason,
            approved_by,
            edited_command,
        )
        .await
    }

    async fn record_user_confirmation_by_fingerprint(&self, fingerprint: &str) {
        <ApprovalWorkflow>::record_user_confirmation_by_fingerprint(self, fingerprint).await
    }
}
