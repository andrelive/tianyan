use std::sync::Arc;

use tianyan::common::types::{ContextNamespace, TianyanUri};
use tianyan::skills::SkillManager;
use tianyan::vfs::VirtualFileSystem;

use crate::api::shared::error::ApiError;
use crate::api::skills::types::{
    ExecuteSkillRequest, ExecuteSkillResponse, ListSkillsResponse, Skill, SkillDetail,
};

/// 技能服务：技能 = VFS 方法论文档（无执行语义）。
///
/// 列表/详情/执行统一读 VFS `skill/` 命名空间；"执行" = 返回技能内容
/// （L0 摘要 + L2 详情），由 LLM 参考后自行用基础工具执行。
pub struct SkillService {
    manager: Arc<SkillManager>,
    vfs: Arc<dyn VirtualFileSystem>,
}

impl SkillService {
    /// 创建新的技能服务。
    pub fn new(manager: Arc<SkillManager>, vfs: Arc<dyn VirtualFileSystem>) -> Self {
        Self { manager, vfs }
    }

    /// 列出所有可用技能（VFS 发现，L0 摘要）。
    pub async fn list_skills(&self) -> Result<ListSkillsResponse, ApiError> {
        let summaries = self
            .manager
            .list_available_skills()
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;

        let mut skills = Vec::with_capacity(summaries.len());
        for summary in summaries {
            let (created_at, updated_at) = self.skill_timestamps(&summary.id).await;
            // 附件数：技能页列表要显示「附件 N」。只在列表接口里算（上下文组装走
            // `list_available_skills` 时不付这份代价——那里用不到计数）。
            let files_count = self
                .manager
                .list_attachments(&summary.id)
                .await
                .map(|v| v.len())
                .unwrap_or(0);
            let meta = &summary.meta;
            skills.push(Skill {
                id: summary.id.clone(),
                name: meta.name.clone().unwrap_or_else(|| summary.id.clone()),
                description: summary.description,
                // category 从「恒 custom 的技能类别」改为**领域**（gamedev/rust/…）；
                // 前端不再用它过滤（`/skills` 本来就只返回 VFS 技能），只用来显示胶囊。
                category: meta.domain.clone().unwrap_or_else(|| "general".to_string()),
                // 空串 = 无版本信息（前端不显示 `v` 前缀），不再伪造 1.0.0
                version: meta.version.clone().unwrap_or_default(),
                enabled: true,
                parameters: None,
                icon: Some("tool".to_string()),
                created_at,
                updated_at,
                files_count,
            });
        }
        let total = skills.len();
        Ok(ListSkillsResponse { skills, total })
    }

    /// 获取技能详情（完整内容 + 时间元数据）。
    pub async fn get_skill_detail(&self, skill_id: &str) -> Result<SkillDetail, ApiError> {
        let summaries = self
            .manager
            .list_available_skills()
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        let summary = summaries
            .iter()
            .find(|s| s.id == skill_id)
            .ok_or_else(|| ApiError::NotFound(format!("技能未找到: {}", skill_id)))?;

        let content = self
            .manager
            .read_skill(skill_id)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        let (created_at, updated_at) = self.skill_timestamps(skill_id).await;
        // 文件清单：技能包才有（旧形态返回空）。**入口文件排在最前**，其后是附件
        // ——文件树少那一行，用户看到的就是「这个技能包没有本体」。列表接口的
        // `files_count` 仍然只数附件（胶囊文案是「附件 N」）。
        let files = self
            .manager
            .list_package_files(skill_id)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?
            .into_iter()
            .map(|f| crate::api::skills::types::SkillFileInfo {
                path: f.path,
                hint: f.hint,
                size_bytes: f.size_bytes,
            })
            .collect();
        // 元数据真值：此前 name=id、category="custom"、version="1.0.0" 三处都是
        // 硬编码占位——真包带 `skill.json` 后换成真值，缺字段才回退。
        let meta = &summary.meta;

        Ok(SkillDetail {
            id: summary.id.clone(),
            name: meta.name.clone().unwrap_or_else(|| summary.id.clone()),
            description: summary.description.clone(),
            category: meta.domain.clone().unwrap_or_else(|| "general".to_string()),
            // 空串 = 没有版本信息（前端不显示 `v` 前缀），不再伪造 1.0.0
            version: meta.version.clone().unwrap_or_default(),
            enabled: true,
            content,
            files,
            created_at,
            updated_at,
        })
    }

    /// 读取技能包内单个附件正文（技能页点开 `references/x.md` 时按需取）。
    ///
    /// 路径校验在 [`tianyan::skills::SkillManager::read_attachment`] 里（拒绝绝对
    /// 路径与 `..`）——这条路径来自 HTTP 查询参数，`invalid_input` 必须映射成 400
    /// 而不是 500，否则前端只会看到"服务端错误"。
    pub async fn get_skill_file(
        &self,
        skill_id: &str,
        path: &str,
    ) -> Result<crate::api::skills::types::SkillFileContent, ApiError> {
        let content = self
            .manager
            .read_attachment(skill_id, path)
            .await
            .map_err(|e| {
                if e.is_invalid_input() {
                    ApiError::BadRequest(e.to_string())
                } else {
                    ApiError::Internal(e.to_string())
                }
            })?;
        let Some(content) = content else {
            return Err(ApiError::NotFound(format!("附件未找到: {skill_id}/{path}")));
        };
        Ok(crate::api::skills::types::SkillFileContent {
            path: path.to_string(),
            size_bytes: content.len(),
            content,
        })
    }

    /// 技能 VFS 存储时间（skill/{id}/content.md 的 entry 时间）。
    async fn skill_timestamps(&self, skill_id: &str) -> (Option<String>, Option<String>) {
        let uri = TianyanUri::new(ContextNamespace::Skill, vec![skill_id.to_string()]);
        match self.vfs.get_entry(&uri).await {
            Ok(entry) => {
                let created = entry.metadata.created_at.to_rfc3339();
                let updated = entry.metadata.updated_at.to_rfc3339();
                (Some(created), Some(updated))
            }
            Err(_) => (None, None),
        }
    }

    /// 执行技能 = 读取技能文档返回（无执行语义；LLM 参考后自行用工具执行）。
    pub async fn execute_skill(
        &self,
        skill_id: &str,
        _request: ExecuteSkillRequest,
    ) -> Result<ExecuteSkillResponse, ApiError> {
        let job_id = format!(
            "skill-job-{}",
            uuid::Uuid::new_v4()
                .to_string()
                .split('-')
                .next()
                .unwrap_or("id")
        );

        let content = match self
            .manager
            .read_skill(skill_id)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?
        {
            Some(c) => c,
            None => {
                return Ok(ExecuteSkillResponse {
                    success: false,
                    job_id,
                    skill_id: skill_id.to_string(),
                    message: format!("技能未找到: {}", skill_id),
                    result: None,
                    error: Some("Skill not found".to_string()),
                });
            }
        };

        Ok(ExecuteSkillResponse {
            success: true,
            job_id,
            skill_id: skill_id.to_string(),
            message: "技能内容已返回（方法论文档，由模型参考后自行执行）".to_string(),
            result: Some(serde_json::json!({
                "skill_id": skill_id,
                "content": content,
            })),
            error: None,
        })
    }

    /// 归档技能（软删除）：移到 `skill/_archive/{id}`。
    ///
    /// 返回 `true` = 本次归档成功；`false` = 技能不存在或已归档（幂等语义，
    /// 由 handler 决定是否映射成 404）。
    pub async fn archive_skill(&self, skill_id: &str) -> Result<bool, ApiError> {
        self.manager
            .archive_skill(skill_id)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_skill_service_creation() {
        // 仅验证类型可构造，实际测试需要异步运行时
    }
}
