//! 存储配置模块。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// VFS 结构化存储后端类型（ADR-005）。
///
/// SQLite 为默认后端（e2e 全量在 sqlite 上验证通过后翻转，2026-08-15）；
/// 配置 `backend = "local"` 可回退本地文件系统。
///
/// 本枚举是**配置契约**，留在 core；「这个值选哪个 adapter」的落点在装配层
/// （ADR-049 期 2 序 4：`SqliteBackend` / `LocalFileBackend` 的实现已迁至
/// `plugins/storage-sqlite`，由 `StorageBackendFactory` 注入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StorageBackendType {
    /// 本地文件系统后端。
    Local,
    /// SQLite 后端（替代 LocalFileBackend，需共享 SqliteDb 连接；默认）。
    #[default]
    Sqlite,
}

/// 存储配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    /// 数据存储的根目录。
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    /// 结构化存储后端（local | sqlite，默认 local）。
    #[serde(default)]
    pub backend: StorageBackendType,
    /// SQLite 数据库文件路径（backend = "sqlite" 时使用；缺省为 data_dir/tianyan.db）。
    #[serde(default)]
    pub sqlite_path: Option<PathBuf>,
    /// 最大存储大小（字节，0 = 无限制）。
    #[serde(default)]
    pub max_storage_size: u64,
    /// 启用旧数据自动清理。
    #[serde(default = "default_true")]
    pub auto_cleanup: bool,
    /// 清理前数据保留天数。
    #[serde(default = "default_cleanup_days")]
    pub cleanup_days: u32,
    /// 会话自动归档阈值（天；`0` = 不自动归档，ADR-061）。
    ///
    /// 「未活动」= 最后一条**可见**消息的时间早于阈值（无消息的会话看
    /// `created_at`）。归档后会话从主列表消失、数据完整保留，可在「已归档」
    /// 视图找回，或到期后由 `session_delete_after_days` 物理删除。
    #[serde(default = "default_session_archive_after_days")]
    pub session_archive_after_days: u32,
    /// 归档会话的物理删除阈值（天；`0` = 永不删除，ADR-061）。
    ///
    /// 删除**不可逆**：消息链与 FTS 索引一并清掉（成本账本 `usage_logs` 保留——
    /// 它按时间/provider 聚合，不随会话消失）。必须大于归档阈值，否则会话一
    /// 归档就被删，等于没有软删除窗口（见 [`Self::validate`]）。
    #[serde(default = "default_session_delete_after_days")]
    pub session_delete_after_days: u32,
    /// 向量存储配置（嵌入式向量存储）。
    #[serde(default)]
    pub vector: VectorStorageConfig,
}

/// 向量存储配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VectorStorageConfig {
    /// 向量集合/表名。
    #[serde(default = "default_collection_name")]
    pub collection_name: String,
    /// 向量维度。
    #[serde(default = "default_vector_dimension")]
    pub vector_dimension: usize,
}

fn default_data_dir() -> PathBuf {
    // README/.env.example 声明的 TIANYAN_DATA_DIR 覆盖（空值视为未设置）
    if let Ok(dir) = std::env::var("TIANYAN_DATA_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("tianyan")
}

fn default_true() -> bool {
    true
}

fn default_cleanup_days() -> u32 {
    365
}

fn default_session_archive_after_days() -> u32 {
    90
}

fn default_session_delete_after_days() -> u32 {
    180
}

fn default_collection_name() -> String {
    "tianyan_data".to_string()
}

fn default_vector_dimension() -> usize {
    1536
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: default_data_dir(),
            backend: StorageBackendType::default(),
            sqlite_path: None,
            max_storage_size: 0,
            auto_cleanup: true,
            cleanup_days: 365,
            session_archive_after_days: default_session_archive_after_days(),
            session_delete_after_days: default_session_delete_after_days(),
            vector: VectorStorageConfig::default(),
        }
    }
}

impl Default for VectorStorageConfig {
    fn default() -> Self {
        Self {
            collection_name: default_collection_name(),
            vector_dimension: default_vector_dimension(),
        }
    }
}

impl StorageConfig {
    /// 验证存储配置。
    pub fn validate(&self) -> Result<(), String> {
        if self.cleanup_days == 0 {
            return Err("cleanup_days 必须大于 0".to_string());
        }

        // ADR-061：删除阈值必须**晚于**归档阈值——否则「归档」这个软删除窗口
        // 形同虚设（归档的下一轮任务就把它删了，用户没有找回的机会）。
        // `archive = 0`（不自动归档）不在此列：手动归档仍受删除阈值治理。
        if self.session_delete_after_days > 0
            && self.session_delete_after_days <= self.session_archive_after_days
        {
            return Err(format!(
                "session_delete_after_days（{}）必须大于 session_archive_after_days（{}）",
                self.session_delete_after_days, self.session_archive_after_days
            ));
        }

        if self.vector.vector_dimension == 0 {
            return Err("vector_dimension 必须大于 0".to_string());
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support;

    #[test]
    fn test_default_storage_config() {
        let config = StorageConfig::default();
        assert!(!config.data_dir.as_os_str().is_empty());
        assert_eq!(config.cleanup_days, 365);
        assert!(config.auto_cleanup);
        assert_eq!(
            config.session_archive_after_days, 90,
            "默认 90 天未活动自动归档"
        );
        assert_eq!(
            config.session_delete_after_days, 180,
            "默认归档满 180 天物理删除"
        );
        assert_eq!(config.vector.collection_name, "tianyan_data");
        assert_eq!(config.vector.vector_dimension, 1536);
    }

    #[test]
    fn test_default_data_dir_honors_tianyan_data_dir_env() {
        // README/.env.example 声明的 TIANYAN_DATA_DIR 覆盖：默认数据目录应取环境变量
        // 走跨模块共享的 env 锁（见 config::test_support 的模块文档）。
        test_support::with_env_var("TIANYAN_DATA_DIR", Some("C:\\tianyan-e2e-data"), || {
            let config = StorageConfig::default();
            assert_eq!(
                config.data_dir,
                PathBuf::from("C:\\tianyan-e2e-data"),
                "TIANYAN_DATA_DIR 应覆盖默认数据目录"
            );
        });
    }

    #[test]
    fn test_default_data_dir_ignores_empty_env() {
        let normal = test_support::with_env_var("TIANYAN_DATA_DIR", None, || {
            StorageConfig::default().data_dir.clone()
        });
        let with_empty = test_support::with_env_var("TIANYAN_DATA_DIR", Some(""), || {
            StorageConfig::default().data_dir.clone()
        });
        assert_eq!(with_empty, normal, "空 TIANYAN_DATA_DIR 应回落到默认目录");
    }

    #[test]
    fn test_storage_validation() {
        let mut config = StorageConfig::default();
        assert!(config.validate().is_ok());

        config.cleanup_days = 0;
        assert!(config.validate().is_err());

        config.cleanup_days = 365;
        config.vector.vector_dimension = 0;
        assert!(config.validate().is_err());

        config.vector.vector_dimension = 1536;
        // ADR-061：删除阈值必须晚于归档阈值（否则「归档」这个软删除窗口为 0）
        config.session_archive_after_days = 90;
        config.session_delete_after_days = 90;
        assert!(config.validate().is_err(), "等于归档阈值 → 一归档就删");
        config.session_delete_after_days = 30;
        assert!(config.validate().is_err(), "早于归档阈值 → 更荒谬");
        config.session_delete_after_days = 180;
        assert!(config.validate().is_ok());
        // 0 = 永不删除（手动归档仍合法，只是不会被自动清掉）
        config.session_delete_after_days = 0;
        assert!(config.validate().is_ok());
    }
}
