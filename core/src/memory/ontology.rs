//! 记忆本体的动态部分（记忆本体 v0 第六批）。
//!
//! 16 个受控关系（[`MemoryRelation`]）是代码内置的**词表主干**；本模块管词表
//! **可生长的那一半**，两份数据都放 VFS：
//!
//! - **动态别名** `tianyan://agent/ontology/aliases`（JSON `{"别名": "relation_id"}`）：
//!   演化把候选池里词表外的词归到某个既有关系（`predicate_merges`）；
//! - **动态关系** `tianyan://agent/ontology/relations`（JSON `[{"id","label","single"}]`）：
//!   演化判定确需新关系时提案（`relation_proposals`），过预算与引用门槛才固化。
//!
//! 进程内各一份缓存（`OnceLock`）供 [`resolve_relation`] 同步查询——写入路径
//! （`remember` / `MemoryWriter` / `FactsRepo::put` / `normalize` / 演化任务 facts）
//! 不需要变成异步即可识别别名与新关系。[`reload_ontology`] 从 VFS 加载（服务启动），
//! [`learn_relation_aliases`] / [`learn_relations`] 学新条目并刷新。
//!
//! 预算：[`MAX_DYNAMIC_ALIASES`] 与 [`MAX_DYNAMIC_RELATIONS`] 条上限（防词表无限
//! 膨胀）；超出整批拒绝。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock, RwLock};

use crate::common::error::{Result, TianyanError};
use crate::common::types::{
    ContentLevel, ContextNamespace, MemoryRelation, RelationDef, TianyanUri,
};
use crate::vfs::VirtualFileSystem;

/// 动态别名预算：条数上限。
pub const MAX_DYNAMIC_ALIASES: usize = 200;
/// 动态关系预算：条数上限。
pub const MAX_DYNAMIC_RELATIONS: usize = 32;

/// 动态别名的 VFS 条目（`tianyan://agent/ontology/aliases`）。
///
/// 内容是 JSON 对象：`{"别名": "relation_id", ...}`（值是某个关系（内置或动态）的 id）。
pub fn aliases_uri() -> TianyanUri {
    TianyanUri::new(
        ContextNamespace::Agent,
        vec!["ontology".to_string(), "aliases".to_string()],
    )
}

/// 动态关系的 VFS 条目（`tianyan://agent/ontology/relations`）。
///
/// 内容是 JSON 数组：`[{"id": "pain_point", "label": "痛点", "single": false}, ...]`。
pub fn relations_uri() -> TianyanUri {
    TianyanUri::new(
        ContextNamespace::Agent,
        vec!["ontology".to_string(), "relations".to_string()],
    )
}

fn aliases_cache() -> &'static RwLock<HashMap<String, String>> {
    static CACHE: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn relations_cache() -> &'static RwLock<Vec<RelationDef>> {
    static CACHE: OnceLock<RwLock<Vec<RelationDef>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(Vec::new()))
}

/// 动态本体「读 → 改 → 写」的进程级串行化锁。
///
/// 为什么需要（审查）：`learn_*` 是 `read VFS → parse → 合并 → write VFS → 刷缓存`，
/// 全程跳 await 点且无互斥——两个学习者（启动归并 + 演化任务）交叠时后写者盖掉前者的
/// 新增。只包 `learn_*` 的短临界区；同步解析路径（`resolve_relation`）不取这把锁。
static ONTOLOGY_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 动态关系 id 是否合法：小写字母开头，其后只含小写字母 / 数字 / 下划线，长度 ≤ 40。
pub fn is_valid_relation_id(id: &str) -> bool {
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() || id.len() > 40 {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// 当前全部关系：内置 16 个 + 动态关系。
pub fn all_relations() -> Vec<RelationDef> {
    let mut v: Vec<RelationDef> = MemoryRelation::ALL.iter().map(|r| r.def()).collect();
    if let Ok(d) = relations_cache().read() {
        v.extend(d.iter().cloned());
    }
    v
}

/// 当前全部关系的 id（内置 16 + 动态）。
pub fn all_relation_ids() -> Vec<String> {
    all_relations().into_iter().map(|d| d.id).collect()
}

/// 按 id 查关系定义（内置 → 动态）。
pub fn relation_by_id(raw: &str) -> Option<RelationDef> {
    if let Some(r) = MemoryRelation::from_id(raw) {
        return Some(r.def());
    }
    let s = raw.trim();
    relations_cache()
        .read()
        .ok()?
        .iter()
        .find(|d| d.id == s)
        .cloned()
}

/// 解析谓词：内置 id / 内置别名 → 动态关系 id 或中文 label → 动态别名。
///
/// 写入侧统一走这里（`remember` / `MemoryWriter` / `FactsRepo::put` / `normalize` /
/// 演化任务 facts 归一）。
pub fn resolve_relation(raw: &str) -> Option<RelationDef> {
    if let Some(r) = MemoryRelation::resolve(raw) {
        return Some(r.def());
    }
    let key = raw.trim();
    if key.is_empty() {
        return None;
    }
    if let Ok(rels) = relations_cache().read() {
        if let Some(d) = rels.iter().find(|d| d.id == key || d.label == key) {
            return Some(d.clone());
        }
    }
    let id = aliases_cache().read().ok()?.get(key).cloned()?;
    relation_by_id(&id)
}

/// 清空动态别名缓存（测试隔离用）。
pub fn clear_dynamic_aliases() {
    if let Ok(mut c) = aliases_cache().write() {
        c.clear();
    }
}

/// 清空动态本体缓存（别名 + 动态关系；测试隔离用）。
pub fn clear_dynamic_ontology() {
    clear_dynamic_aliases();
    if let Ok(mut c) = relations_cache().write() {
        c.clear();
    }
}

/// 当前动态别名条数（预算观测）。
pub fn dynamic_alias_count() -> usize {
    aliases_cache().read().map(|c| c.len()).unwrap_or(0)
}

/// 当前动态关系条数（预算观测）。
pub fn dynamic_relation_count() -> usize {
    relations_cache().read().map(|c| c.len()).unwrap_or(0)
}

/// 把 VFS 别名条目内容解析为别名表：非法 JSON / 目标不是已知关系 id → 跳过并告警。
fn parse_aliases(content: &str) -> HashMap<String, String> {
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
        let target = id.trim();
        // 校验只卡「形状合法性」：不能用 `relation_by_id`——动态关系缓存可能尚未
        // 加载（重启后 `reload_ontology` 之前、或演化/测试路径直接调本函数时），
        // 那样所有指向动态关系的存量别名都会被判未知而在写回时**永久删除**。
        // 真正解析时 `resolve_relation` 仍会经 `relation_by_id` 校验目标存在。
        if MemoryRelation::from_id(target).is_some() || is_valid_relation_id(target) {
            out.insert(key.to_string(), target.to_string());
        } else {
            tracing::warn!(
                alias = %key,
                relation = %target,
                "memory: 动态别名的目标不是合法关系 id，跳过"
            );
        }
    }
    out
}

/// 把 VFS 动态关系条目内容解析为关系表：非法 id / 与内置冲突 / 重复 → 跳过并告警。
fn parse_relations(content: &str) -> Vec<RelationDef> {
    let raw: Vec<RelationDef> = match serde_json::from_str(content) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "memory: ontology/relations 不是合法 JSON，按空处理");
            return Vec::new();
        }
    };
    let mut out: Vec<RelationDef> = Vec::new();
    for d in raw {
        let id = d.id.trim().to_string();
        if !is_valid_relation_id(&id) || MemoryRelation::from_id(&id).is_some() {
            tracing::warn!(id = %id, "memory: 动态关系 id 非法或与内置冲突，跳过");
            continue;
        }
        if out.iter().any(|x| x.id == id) {
            continue;
        }
        if out.len() >= MAX_DYNAMIC_RELATIONS {
            tracing::warn!("memory: 动态关系超出预算，其余跳过");
            break;
        }
        out.push(RelationDef {
            id,
            label: d.label.trim().to_string(),
            single: d.single,
        });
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
    if let Ok(mut c) = aliases_cache().write() {
        *c = map;
    }
    Ok(n)
}

/// 从 VFS 条目重新加载动态关系缓存（服务启动调用）。
pub async fn reload_dynamic_relations(vfs: &Arc<dyn VirtualFileSystem>) -> Result<usize> {
    let uri = relations_uri();
    let content = match vfs.read_content(&uri, ContentLevel::Detail).await {
        Ok(c) => c,
        Err(e) if e.is_not_found() => {
            if let Ok(mut c) = relations_cache().write() {
                c.clear();
            }
            return Ok(0);
        }
        Err(e) => return Err(e),
    };
    let defs = parse_relations(&content);
    let n = defs.len();
    if let Ok(mut c) = relations_cache().write() {
        *c = defs;
    }
    Ok(n)
}

/// 重新加载整个动态本体（动态关系 → 动态别名）。返回 `(关系数, 别名数)`。
///
/// 先加载关系再加载别名：别名表解析时要校验目标关系是否存在。
pub async fn reload_ontology(vfs: &Arc<dyn VirtualFileSystem>) -> Result<(usize, usize)> {
    let rels = reload_dynamic_relations(vfs).await?;
    let aliases = reload_relation_aliases(vfs).await?;
    Ok((rels, aliases))
}

/// 学一批别名：读 VFS 条目 → 合并 → 写回 → 刷缓存。
///
/// `merges` 是 `(别名, 关系 id)`；静态已能解析的词（id / 内置别名）不学；
/// 目标不是已知关系 → 跳过；已学过的同名同关系跳过。
/// 超出 [`MAX_DYNAMIC_ALIASES`] 时**整批拒绝**（`invalid_input`，什么都不写）。
/// 返回本次新增的条数。
pub async fn learn_relation_aliases(
    vfs: &Arc<dyn VirtualFileSystem>,
    merges: &[(String, String)],
) -> Result<usize> {
    // 串行化读改写（见 ONTOLOGY_WRITE_LOCK）：并发学习者不得互相覆盖。
    let _guard = ONTOLOGY_WRITE_LOCK.lock().await;
    let uri = aliases_uri();
    let mut map = match vfs.read_content(&uri, ContentLevel::Detail).await {
        Ok(c) => parse_aliases(&c),
        Err(e) if e.is_not_found() => HashMap::new(),
        Err(e) => return Err(e),
    };

    let mut added = 0usize;
    for (alias, id) in merges {
        let key = alias.trim();
        let target = id.trim();
        if key.is_empty() || MemoryRelation::resolve(key).is_some() {
            continue;
        }
        if relation_by_id(target).is_none() {
            continue;
        }
        if map.get(key).map(String::as_str) == Some(target) {
            continue;
        }
        map.insert(key.to_string(), target.to_string());
        added += 1;
    }
    if added == 0 {
        return Ok(0);
    }
    if map.len() > MAX_DYNAMIC_ALIASES {
        return Err(TianyanError::invalid_input(format!(
            "memory: 动态别名超预算（{}/{MAX_DYNAMIC_ALIASES}）",
            map.len()
        )));
    }

    let json_map: BTreeMap<&str, &str> =
        map.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let json = serde_json::to_string_pretty(&json_map)
        .map_err(|e| TianyanError::Custom(format!("memory: 别名序列化失败：{e}")))?;
    vfs.write_content(&uri, &json).await?;

    if let Ok(mut c) = aliases_cache().write() {
        *c = map;
    }
    Ok(added)
}

/// 学一批动态关系：读 VFS 条目 → 合并 → 写回 → 刷缓存。
///
/// 非法 id / 与内置 16 冲突 / 已存在 → 跳过；超出 [`MAX_DYNAMIC_RELATIONS`] 时
/// **整批拒绝**（`invalid_input`，什么都不写）。返回本次新增的条数。
pub async fn learn_relations(
    vfs: &Arc<dyn VirtualFileSystem>,
    defs: &[RelationDef],
) -> Result<usize> {
    let _guard = ONTOLOGY_WRITE_LOCK.lock().await;
    let uri = relations_uri();
    let mut cur = match vfs.read_content(&uri, ContentLevel::Detail).await {
        Ok(c) => parse_relations(&c),
        Err(e) if e.is_not_found() => Vec::new(),
        Err(e) => return Err(e),
    };

    let mut added = 0usize;
    for d in defs {
        let id = d.id.trim();
        if !is_valid_relation_id(id) || MemoryRelation::from_id(id).is_some() {
            continue;
        }
        if cur.iter().any(|x| x.id == id) {
            continue;
        }
        cur.push(RelationDef {
            id: id.to_string(),
            label: d.label.trim().to_string(),
            single: d.single,
        });
        added += 1;
    }
    if added == 0 {
        return Ok(0);
    }
    if cur.len() > MAX_DYNAMIC_RELATIONS {
        return Err(TianyanError::invalid_input(format!(
            "memory: 动态关系超预算（{}/{MAX_DYNAMIC_RELATIONS}）",
            cur.len()
        )));
    }
    let json = serde_json::to_string_pretty(&cur)
        .map_err(|e| TianyanError::Custom(format!("memory: 动态关系序列化失败：{e}")))?;
    vfs.write_content(&uri, &json).await?;

    if let Ok(mut c) = relations_cache().write() {
        *c = cur;
    }
    Ok(added)
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)] // 串行化测试：故意跨 await 持锁（tokio::test 默认单线程 runtime）。
mod tests {
    use super::*;
    use crate::test_utils::MockVfs;

    /// 动态本体是进程级缓存：测试并发会互相污染，串行化。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn mock_vfs() -> Arc<dyn VirtualFileSystem> {
        Arc::new(MockVfs::new())
    }

    fn id_of(raw: &str) -> Option<String> {
        resolve_relation(raw).map(|r| r.id)
    }

    /// 审查回归：动态关系缓存未加载时解析别名，不得把指向动态关系的存量别名丢掉。
    ///
    /// 判别力：旧 `parse_aliases` 用 `relation_by_id` 校验目标——缓存为空时（重启后
    /// `reload_ontology` 之前）会把 `pain_point` 这类动态目标的别名滤掉，写回即永久删。
    #[test]
    fn test_parse_aliases_keeps_dynamic_target_when_relations_cache_empty() {
        let _g = lock();
        clear_dynamic_ontology();
        let map = parse_aliases(r#"{"痛点描述":"pain_point","要求":"constraint"}"#);
        assert_eq!(
            map.get("痛点描述").map(String::as_str),
            Some("pain_point"),
            "动态关系缓存未加载时也不得丢掉形状合法的目标"
        );
        assert_eq!(map.get("要求").map(String::as_str), Some("constraint"));
        // 形状非法（大写/空格）才丢
        let bad = parse_aliases(r#"{"x":"Not Valid!"}"#);
        assert!(bad.is_empty(), "{bad:?}");
    }

    #[tokio::test]
    async fn test_static_relation_resolves_without_data() {
        let _g = lock();
        clear_dynamic_ontology();
        assert_eq!(id_of("constraint").as_deref(), Some("constraint"));
        assert_eq!(id_of("要求").as_deref(), Some("constraint"));
        assert_eq!(resolve_relation("本体测试词甲"), None);
    }

    /// 学一条别名：写进 VFS 条目（JSON）+ 缓存立即生效；reload 后可复原。
    #[tokio::test]
    async fn test_learn_persists_alias_and_reload_restores_it() {
        let _g = lock();
        clear_dynamic_ontology();
        let vfs = mock_vfs();
        let added = learn_relation_aliases(
            &vfs,
            &[("本体测试词甲".to_string(), "constraint".to_string())],
        )
        .await
        .unwrap();
        assert_eq!(added, 1);
        assert_eq!(
            id_of("本体测试词甲").as_deref(),
            Some("constraint"),
            "学完立刻能解析"
        );

        let body = vfs
            .read_content(&aliases_uri(), ContentLevel::Detail)
            .await
            .unwrap();
        assert!(body.contains("本体测试词甲"), "{body}");
        assert!(body.contains("\"constraint\""), "{body}");

        // 模拟重启：清缓存 → 从 VFS 条目重载 → 别名仍在
        clear_dynamic_ontology();
        assert_eq!(id_of("本体测试词甲"), None);
        let n = reload_relation_aliases(&vfs).await.unwrap();
        assert_eq!(n, 1);
        assert_eq!(id_of("本体测试词甲").as_deref(), Some("constraint"));
    }

    /// 静态词（id / 内置别名）不学；重复学同一条不计数。
    #[tokio::test]
    async fn test_learn_skips_static_and_duplicate() {
        let _g = lock();
        clear_dynamic_ontology();
        let vfs = mock_vfs();
        let added = learn_relation_aliases(
            &vfs,
            &[
                ("constraint".to_string(), "constraint".to_string()),
                ("要求".to_string(), "constraint".to_string()),
                ("重复词".to_string(), "method".to_string()),
            ],
        )
        .await
        .unwrap();
        assert_eq!(added, 1, "静态词不学、只学新的那条");

        let again = learn_relation_aliases(&vfs, &[("重复词".to_string(), "method".to_string())])
            .await
            .unwrap();
        assert_eq!(again, 0, "同名同关系不重复计数");
    }

    /// 超预算：整批拒绝（invalid_input），VFS 与缓存都不变。
    #[tokio::test]
    async fn test_learn_over_budget_rejects_whole_batch() {
        let _g = lock();
        clear_dynamic_ontology();
        let vfs = mock_vfs();
        let batch: Vec<(String, String)> = (0..MAX_DYNAMIC_ALIASES)
            .map(|i| (format!("别名{i}"), "method".to_string()))
            .collect();
        let added = learn_relation_aliases(&vfs, &batch).await.unwrap();
        assert_eq!(added, MAX_DYNAMIC_ALIASES);

        let err = learn_relation_aliases(&vfs, &[("超预算词".to_string(), "method".to_string())])
            .await
            .unwrap_err();
        assert!(err.is_invalid_input(), "{err}");
        assert_eq!(resolve_relation("超预算词"), None, "拒绝的整批不生效");
        assert_eq!(dynamic_alias_count(), MAX_DYNAMIC_ALIASES);
    }

    /// VFS 条目里目标不是已知关系 id → 跳过该条（其余照常）。
    #[tokio::test]
    async fn test_reload_skips_invalid_relation_target() {
        let _g = lock();
        clear_dynamic_ontology();
        let vfs = mock_vfs();
        vfs.write_content(
            &aliases_uri(),
            r#"{"本体测试好词":"constraint","本体测试坏词":"不存在的id"}"#,
        )
        .await
        .unwrap();
        let n = reload_relation_aliases(&vfs).await.unwrap();
        assert_eq!(n, 1);
        assert_eq!(id_of("本体测试好词").as_deref(), Some("constraint"));
        assert_eq!(resolve_relation("本体测试坏词"), None);
    }

    /// 条目不存在 = 空别名表（不是错误）。
    #[tokio::test]
    async fn test_reload_missing_entry_is_empty() {
        let _g = lock();
        clear_dynamic_ontology();
        let vfs = mock_vfs();
        let n = reload_relation_aliases(&vfs).await.unwrap();
        assert_eq!(n, 0);
        assert_eq!(dynamic_alias_count(), 0);
    }

    fn def(id: &str, label: &str, single: bool) -> RelationDef {
        RelationDef {
            id: id.to_string(),
            label: label.to_string(),
            single,
        }
    }

    /// 学一条动态关系：写进 VFS 条目 + 缓存立即生效（按 id 与中文 label 都能解析）；reload 后可复原。
    #[tokio::test]
    async fn test_learn_dynamic_relation_and_reload() {
        let _g = lock();
        clear_dynamic_ontology();
        let vfs = mock_vfs();
        let added = learn_relations(&vfs, &[def("pain_point", "痛点", false)])
            .await
            .unwrap();
        assert_eq!(added, 1);
        assert_eq!(id_of("pain_point").as_deref(), Some("pain_point"));
        assert_eq!(id_of("痛点").as_deref(), Some("pain_point"));
        assert_eq!(relation_by_id("pain_point").map(|d| d.single), Some(false));
        assert!(all_relation_ids().iter().any(|x| x == "pain_point"));

        let body = vfs
            .read_content(&relations_uri(), ContentLevel::Detail)
            .await
            .unwrap();
        assert!(body.contains("pain_point"), "{body}");

        clear_dynamic_ontology();
        assert_eq!(resolve_relation("pain_point"), None);
        let n = reload_dynamic_relations(&vfs).await.unwrap();
        assert_eq!(n, 1);
        assert_eq!(id_of("pain_point").as_deref(), Some("pain_point"));
    }

    /// 非法 id（非 snake_case）与内置 id 冲突 → 跳过；重复 → 不计。
    #[tokio::test]
    async fn test_learn_dynamic_relation_rejects_invalid_and_conflict() {
        let _g = lock();
        clear_dynamic_ontology();
        let vfs = mock_vfs();
        let added = learn_relations(
            &vfs,
            &[
                def("Bad-Id", "坏 id", false),
                def("constraint", "冲突", false),
                def("1bad", "数字前缀", false),
                def("good_one", "好", true),
            ],
        )
        .await
        .unwrap();
        assert_eq!(added, 1, "只学合法的那条");
        assert_eq!(id_of("good_one").as_deref(), Some("good_one"));
        assert_eq!(relation_by_id("good_one").map(|d| d.single), Some(true));
    }

    /// 动态关系超预算：整批拒绝（invalid_input），缓存不变。
    #[tokio::test]
    async fn test_learn_dynamic_relation_over_budget_rejects() {
        let _g = lock();
        clear_dynamic_ontology();
        let vfs = mock_vfs();
        let batch: Vec<RelationDef> = (0..MAX_DYNAMIC_RELATIONS)
            .map(|i| def(&format!("rel_{i}"), "测试", false))
            .collect();
        assert_eq!(
            learn_relations(&vfs, &batch).await.unwrap(),
            MAX_DYNAMIC_RELATIONS
        );

        let err = learn_relations(&vfs, &[def("rel_extra", "超预算", false)])
            .await
            .unwrap_err();
        assert!(err.is_invalid_input(), "{err}");
        assert_eq!(dynamic_relation_count(), MAX_DYNAMIC_RELATIONS);
        assert!(relation_by_id("rel_extra").is_none());
    }

    /// 别名可以指向动态关系（先学关系，再学别名）。
    #[tokio::test]
    async fn test_alias_can_point_to_dynamic_relation() {
        let _g = lock();
        clear_dynamic_ontology();
        let vfs = mock_vfs();
        learn_relations(&vfs, &[def("pain_point", "痛点", false)])
            .await
            .unwrap();
        let added =
            learn_relation_aliases(&vfs, &[("痛点词".to_string(), "pain_point".to_string())])
                .await
                .unwrap();
        assert_eq!(added, 1);
        assert_eq!(id_of("痛点词").as_deref(), Some("pain_point"));
    }
}
