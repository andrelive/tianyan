use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 技能信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    /// 技能标识
    pub id: String,
    /// 技能名称
    pub name: String,
    /// 技能描述
    pub description: String,
    /// 技能类别
    pub category: String,
    /// 版本号
    pub version: String,
    /// 是否启用
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 参数定义列表
    pub parameters: Option<Vec<SkillParameter>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 图标
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 创建时间（RFC3339；来自 VFS 存储，内置技能为 None）
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 更新时间（RFC3339；来自 VFS 存储，内置技能为 None）
    pub updated_at: Option<String>,
    /// 附件数量（技能包里的 `references/`+`scripts/`+`assets/` 文件数；旧形态为 0）。
    ///
    /// 列表页据此显示「附件 N」胶囊——用户在点开之前就知道这个技能是光杆文档
    /// 还是带资料的包。
    #[serde(default)]
    pub files_count: usize,
}

/// 技能包里的一个附件（清单项，不含正文）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillFileInfo {
    /// 相对技能根的路径（如 `references/queries-and-scheduling.md`）。
    pub path: String,
    /// 一句话说明（该文件自己的 L0 摘要；空则前端按文件名兜底）。
    pub hint: String,
    /// 正文大小（字节），供列表显示 `12.5KB`。
    pub size_bytes: usize,
}

/// 附件正文（`GET /skills/{id}/file?path=…` 的响应）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillFileContent {
    /// 相对技能根的路径（回显，前端据此对齐当前打开的文件）。
    pub path: String,
    /// 正文（markdown / 纯文本）。
    pub content: String,
    /// 正文大小（字节）。
    pub size_bytes: usize,
}

/// 附件正文查询参数。
#[derive(Debug, Deserialize)]
pub struct SkillFileQuery {
    /// 相对技能根的路径（不得为绝对路径或含 `..`）。
    pub path: String,
}

/// 技能详情（含完整内容与时间元数据）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillDetail {
    /// 技能标识
    pub id: String,
    /// 技能名称
    pub name: String,
    /// 技能描述
    pub description: String,
    /// 技能类别
    pub category: String,
    /// 版本号
    pub version: String,
    /// 是否启用
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 完整内容（markdown；仅 VFS 存储的技能有）
    pub content: Option<String>,
    /// 文件清单：**入口 `SKILL.md` 在最前**，其后是附件（`references/`、`scripts/`、
    /// `assets/` 等，递归到叶子）。
    ///
    /// 为什么含入口：技能页的文件树就是「这个包里有哪几个文件」，少了入口那一行，
    /// 用户看到的就是「这个技能包没有本体」（实测反馈：「附件树下看不到 skills 本身」）。
    /// 注意与列表项的 `files_count` **不同口径**：那里只数附件（胶囊文案是「附件 N」）。
    ///
    /// 只给路径 + 一句说明 + 大小，**正文不随详情返回**（单个 references 就 12KB，
    /// 30 个文件全带上会把详情响应撑到几百 KB）；点开某个文件走
    /// [`SkillFileContent`] 那条端点按需取。旧形态技能没有包内文件 → 空数组。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<SkillFileInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 创建时间（RFC3339）
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 更新时间（RFC3339）
    pub updated_at: Option<String>,
}

/// 技能参数定义
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillParameter {
    /// 参数名称
    pub name: String,
    /// 参数描述
    pub description: String,
    /// 参数类型（序列化为 `type` 与前端类型定义对齐）
    #[serde(rename = "type")]
    pub param_type: String,
    /// 是否必填
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 默认值
    pub default_value: Option<Value>,
}

/// 执行技能请求
#[derive(Debug, Deserialize)]
pub struct ExecuteSkillRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 技能参数
    pub parameters: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 执行上下文
    pub context: Option<Value>,
}

impl ExecuteSkillRequest {
    /// 验证请求参数
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref params) = self.parameters {
            let size = serde_json::to_string(params)
                .map_err(|e| format!("参数序列化失败: {}", e))?
                .len();
            if size > 1_000_000 {
                return Err("参数大小不能超过 1MB".to_string());
            }
        }
        if let Some(ref ctx) = self.context {
            let size = serde_json::to_string(ctx)
                .map_err(|e| format!("上下文序列化失败: {}", e))?
                .len();
            if size > 1_000_000 {
                return Err("上下文大小不能超过 1MB".to_string());
            }
        }
        Ok(())
    }
}

/// 执行技能响应
#[derive(Debug, Serialize)]
pub struct ExecuteSkillResponse {
    /// 是否成功
    pub success: bool,
    /// 任务标识
    pub job_id: String,
    /// 技能标识
    pub skill_id: String,
    /// 响应消息
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 执行结果
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 错误信息
    pub error: Option<String>,
}

/// 列出技能响应
#[derive(Debug, Serialize)]
pub struct ListSkillsResponse {
    /// 技能列表
    pub skills: Vec<Skill>,
    /// 技能总数
    pub total: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_skill_serialization() {
        let skill = Skill {
            id: "test-skill".to_string(),
            name: "测试技能".to_string(),
            description: "一个测试技能".to_string(),
            category: "test".to_string(),
            version: "1.0.0".to_string(),
            enabled: true,
            parameters: None,
            icon: None,
            created_at: None,
            updated_at: None,
            files_count: 0,
        };
        let json = serde_json::to_string(&skill).unwrap();
        assert!(json.contains("test-skill"));
        assert!(json.contains("测试技能"));
    }

    #[test]
    fn test_execute_skill_request_deserialization() {
        let json = r#"{
            "parameters": {"query": "test"},
            "context": {"session_id": "123"}
        }"#;
        let req: ExecuteSkillRequest = serde_json::from_str(json).unwrap();
        assert!(req.parameters.is_some());
        assert!(req.context.is_some());
    }

    #[test]
    fn test_execute_skill_response_serialization() {
        let response = ExecuteSkillResponse {
            success: true,
            job_id: "job-123".to_string(),
            skill_id: "skill-456".to_string(),
            message: "成功".to_string(),
            result: Some(serde_json::json!({"data": "value"})),
            error: None,
        };
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("job-123"));
        assert!(json.contains("成功"));
    }

    #[test]
    fn test_skill_parameter_serializes_type_field() {
        // 前端类型定义使用 `type`，后端字段为 `param_type`，必须序列化为 `type`
        let param = SkillParameter {
            name: "verbose".to_string(),
            description: "详细输出".to_string(),
            param_type: "boolean".to_string(),
            required: false,
            default_value: None,
        };
        let json = serde_json::to_string(&param).unwrap();
        assert!(
            json.contains("\"type\":\"boolean\""),
            "序列化应输出 type 字段: {json}"
        );
        assert!(
            !json.contains("param_type"),
            "不应输出 param_type 字段: {json}"
        );
    }
}
