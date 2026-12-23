//! 记忆本体的动态别名（记忆本体 v0 第五批）。
//!
//! 16 个受控关系（[`MemoryRelation`]）是代码内置的**词表主干**；本模块提供词表
//! **可生长的那一半**：写入侧拒收的词进候选池（`candidate.rs`），每日演化任务
//! 审阅后把它们归到现有 16 关系之一 → 学成**别名**，落 VFS 条目
//! `tianyan://agent/ontology/aliases`（JSON：`{"别名": "relation_id"}`）。
//!
//! 进程内一份缓存（`OnceLock`）供 [`resolve_relation`] 同步查询——写入路径
//! （`remember` / `MemoryWriter` / `FactsRepo::put` / `normalize` / 演化任务 facts）
//! 不需要变成异步即可识别别名。缓存由 [`reload_relation_aliases`]（服务启动）从
//! VFS 加载，[`learn_relation_aliases`] 学新别名并刷新。
//!
//! 预算：[`MAX_DYNAMIC_ALIASES`] 条上限（防词表无限膨胀）；超出整批拒绝。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock, RwLock};

use crate::common::error::{Result, TianyanError};
use crate::common::types::{ContentLevel, ContextNamespace, MemoryRelation, TianyanUri};
use crate::vfs::VirtualFileSystem;

/// 动态别名预算：条数上限。
pub const MAX_DYNAMIC_ALIASES: usize = 200;

/// 动态别名的 VFS 条目（`tianyan://agent/ontology/aliases`）。
///
/// 内容是 JSON 对象：`{"别名": "relation_id", ...}`（值是 [`MemoryRelation`] 的 16 个 id 之一）。
pub fn aliases_uri() -> TianyanUri {
    TianyanUri::new(
        ContextNamespace::Agent,
        vec!["ontology".to_string(), "aliases".to_string()],
    )
}

fn cache() -> &'static RwLock<HashMap<String, MemoryRelation>> {
    static CACHE: OnceLock<RwLock<HashMap<String, MemoryRelation>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 解析谓词：词表 id / 内置中文别名（静态）→ 动态别名（VFS 数据）。
///
/// 写入侧统一走这里（`remember` / `MemoryWriter` / `FactsRepo::put` / `normalize` /
/// 演化任务 facts 归一）。
pub fn resolve_relation(raw: &str) -> Option<MemoryRelation> {
    if let Some(r) = MemoryRelation::resolve(raw) {
        return Some(r);
    }
    let key = raw.trim();
    if key.is_empty() {
        return None;
    }
    cache().read().ok()?.get(key).copied()
}

/// 清空动态别名缓存（测试隔离用）。
pub fn clear_dynamic_aliases() {
    if let Ok(mut c) = cache().write() {
        c.clear();
    }
}

/// 当前动态别名条数（预算观测）。
pub fn dynamic_alias_count() -> usize {
    cache().read().map(|c| c.len()).unwrap_or(0)
}

/// 把 VFS 条目内容解析为别名表：非法 JSON / 目标不是 16 关系 id → 跳过并告警。
fn parse_aliases(content: &str) -> HashMap<String, MemoryRelation> {
    let raw: HashMap<String, String> = match serde_json::from_str(content) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(error = %e, "memory: ontology/aliases 不是合法 JSON，按空处理");
            return HashMap::new();
        }
    };
    let mut out = HashMap::new();
    for (alias, id) in raw {
        let key = alias.trim();
        if key.is_empty() {
            continue;
        }
        match MemoryRelation::from_id(&id) {
            Some(r) => {
                out.insert(key.to_string(), r);
            }
            None => tracing::warn!(
                alias = %key,
                relation = %id,
                "memory: 动态别名的目标不是 16 关系 id，跳过"
            ),
        }
    }
    out
}

/// 从 VFS 条目重新加载动态别名缓存（服务启动调用）。
///
/// 条目不存在 = 空别名表（不是错误）。返回加载到的条数。
pub async fn reload_relation_aliases(vfs: &Arc<dyn VirtualFileSystem>) -> Result<usize> {
    let uri = aliases_uri();
    let content = match vfs.read_content(&uri, ContentLevel::Detail).await {
        Ok(c) => c,
        Err(e) if e.is_not_found() => {
            clear_dynamic_aliases();
            return Ok(0);
        }
        Err(e) => return Err(e),
    };
    let map = parse_aliases(&content);
    let n = map.len();
    if let Ok(mut c) = cache().write() {
        *c = map;
    }
    Ok(n)
}

/// 学一批别名：读 VFS 条目 → 合并 → 写回 → 刷缓存。
///
/// 静态已能解析的词（id / 内置别名）不学；已学过的同名同关系跳过。
/// 超出 [`MAX_DYNAMIC_ALIASES`] 时**整批拒绝**（`invalid_input`，什么都不写）。
/// 返回本次新增的条数。
pub async fn learn_relation_aliases(
    vfs: &Arc<dyn VirtualFileSystem>,
    merges: &[(String, MemoryRelation)],
) -> Result<usize> {
    let uri = aliases_uri();
    let mut map = match vfs.read_content(&uri, ContentLevel::Detail).await {
        Ok(c) => parse_aliases(&c),
        Err(e) if e.is_not_found() => HashMap::new(),
        Err(e) => return Err(e),
    };

    let mut added = 0usize;
    for (alias, rel) in merges {
        let key = alias.trim();
        if key.is_empty() || MemoryRelation::resolve(key).is_some() {
            continue;
        }
        if map.get(key) == Some(rel) {
            continue;
        }
        map.insert(key.to_string(), *rel);
        added += 1;
    }
    if added == 0 {
        return Ok(0);
    }
    if map.len() > MAX_DYNAMIC_ALIASES {
        return Err(TianyanError::invalid_input(format!(
            "memory: 动态别名超预算（{}/{}）",
            map.len(),
            MAX_DYNAMIC_ALIASES
        )));
    }

    let json_map: BTreeMap<&str, &str> = map.iter().map(|(k, r)| (k.as_str(), r.id())).collect();
    let json = serde_json::to_string_pretty(&json_map)
        .map_err(|e| TianyanError::Custom(format!("memory: 别名序列化失败：{e}")))?;
    vfs.write_content(&uri, &json).await?;

    if let Ok(mut c) = cache().write() {
        *c = map;
    }
    Ok(added)
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)] // 串行化测试：故意跨 await 持锁（tokio::test 默认单线程 runtime）。
mod tests {
    use super::*;
    use crate::test_utils::MockVfs;

    /// 动态别名是进程级缓存：测试并发会互相污染，串行化。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn mock_vfs() -> Arc<dyn VirtualFileSystem> {
        Arc::new(MockVfs::new())
    }

    #[tokio::test]
    async fn test_static_relation_resolves_without_data() {
        let _g = lock();
        clear_dynamic_aliases();
        assert_eq!(
            resolve_relation("constraint"),
            Some(MemoryRelation::Constraint)
        );
        assert_eq!(resolve_relation("要求"), Some(MemoryRelation::Constraint));
        assert_eq!(resolve_relation("本体测试词甲"), None);
    }

    /// 学一条别名：写进 VFS 条目（JSON）+ 缓存立即生效；reload 后可复原。
    #[tokio::test]
    async fn test_learn_persists_alias_and_reload_restores_it() {
        let _g = lock();
        clear_dynamic_aliases();
        let vfs = mock_vfs();
        let added = learn_relation_aliases(
            &vfs,
            &[("本体测试词甲".to_string(), MemoryRelation::Constraint)],
        )
        .await
        .unwrap();
        assert_eq!(added, 1);
        assert_eq!(
            resolve_relation("本体测试词甲"),
            Some(MemoryRelation::Constraint),
            "学完立刻能解析"
        );

        let body = vfs
            .read_content(&aliases_uri(), ContentLevel::Detail)
            .await
            .unwrap();
        assert!(body.contains("本体测试词甲"), "{body}");
        assert!(body.contains("\"constraint\""), "{body}");

        // 模拟重启：清缓存 → 从 VFS 条目重载 → 别名仍在
        clear_dynamic_aliases();
        assert_eq!(resolve_relation("本体测试词甲"), None);
        let n = reload_relation_aliases(&vfs).await.unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            resolve_relation("本体测试词甲"),
            Some(MemoryRelation::Constraint)
        );
    }

    /// 静态词（id / 内置别名）不学；重复学同一条不计数。
    #[tokio::test]
    async fn test_learn_skips_static_and_duplicate() {
        let _g = lock();
        clear_dynamic_aliases();
        let vfs = mock_vfs();
        let added = learn_relation_aliases(
            &vfs,
            &[
                ("constraint".to_string(), MemoryRelation::Constraint),
                ("要求".to_string(), MemoryRelation::Constraint),
                ("重复词".to_string(), MemoryRelation::Method),
            ],
        )
        .await
        .unwrap();
        assert_eq!(added, 1, "静态词不学、只学新的那条");

        let again = learn_relation_aliases(&vfs, &[("重复词".to_string(), MemoryRelation::Method)])
            .await
            .unwrap();
        assert_eq!(again, 0, "同名同关系不重复计数");
    }

    /// 超预算：整批拒绝（invalid_input），VFS 与缓存都不变。
    #[tokio::test]
    async fn test_learn_over_budget_rejects_whole_batch() {
        let _g = lock();
        clear_dynamic_aliases();
        let vfs = mock_vfs();
        let batch: Vec<(String, MemoryRelation)> = (0..MAX_DYNAMIC_ALIASES)
            .map(|i| (format!("别名{i}"), MemoryRelation::Method))
            .collect();
        let added = learn_relation_aliases(&vfs, &batch).await.unwrap();
        assert_eq!(added, MAX_DYNAMIC_ALIASES);

        let err = learn_relation_aliases(&vfs, &[("超预算词".to_string(), MemoryRelation::Method)])
            .await
            .unwrap_err();
        assert!(err.is_invalid_input(), "{err}");
        assert_eq!(resolve_relation("超预算词"), None, "拒绝的整批不生效");
        assert_eq!(dynamic_alias_count(), MAX_DYNAMIC_ALIASES);
    }

    /// VFS 条目里目标不是 16 关系 id → 跳过该条（其余照常）。
    #[tokio::test]
    async fn test_reload_skips_invalid_relation_target() {
        let _g = lock();
        clear_dynamic_aliases();
        let vfs = mock_vfs();
        vfs.write_content(
            &aliases_uri(),
            r#"{"本体测试好词":"constraint","本体测试坏词":"不存在的id"}"#,
        )
        .await
        .unwrap();
        let n = reload_relation_aliases(&vfs).await.unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            resolve_relation("本体测试好词"),
            Some(MemoryRelation::Constraint)
        );
        assert_eq!(resolve_relation("本体测试坏词"), None);
    }

    /// 条目不存在 = 空别名表（不是错误）。
    #[tokio::test]
    async fn test_reload_missing_entry_is_empty() {
        let _g = lock();
        clear_dynamic_aliases();
        let vfs = mock_vfs();
        let n = reload_relation_aliases(&vfs).await.unwrap();
        assert_eq!(n, 0);
        assert_eq!(dynamic_alias_count(), 0);
    }
}
