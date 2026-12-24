//! 配置的**加载 / 持久化**（ADR-049 期 3-T4 从 `core/src/config/mod.rs` 整段搬出）。
//!
//! 本文件承载三类职责，全部是「服务层怎么读写磁盘」，不是「配置长什么样」：
//!
//! 1. **加载**：[`load`] / [`load_from_file`] / [`find_config_file`] /
//!    [`config_exists`] / [`default_config_path`]——配置路径的**单点定义**
//!    （`~/.tianyan/tianyan.toml`，`TIANYAN_CONFIG` 覆盖优先，ADR-023：配置目录
//!    不随数据目录搬迁）；
//! 2. **持久化**：[`save_to_file`]（段保全：保留程序未建模的键，T0-6）+
//!    [`generate_default_toml`]；
//! 3. **槽位装配助手**：[`load_and_install`]——把
//!    「加载失败 → 记错误 + 回退默认配置」这条**旧 `get_config()` 首次调用语义**
//!    搬到装配期，好让内核只保留一个纯槽位（见 crate 文档「槽位化」一节）。
//!
//! 逐字保留的行为契约（搬移时一行未改）：配置路径与环境变量优先级、`~` 展开、
//! `security.normalize()`、`validate` 的调用顺序与错误前缀（`配置加载失败：…`）、
//! 段保全的合并规则（未建模键保留 / 建模键以内存值为准）、`config 加载失败（路径：…）：…`
//! 这条诊断文案。
//!
//! **1.3.6 加固（审查高危 H5）**——`save_to_file` 的三处可靠性缺口：
//!
//! 1. **原子写**：此前 `std::fs::write(path, …)` 是裸写（先截断再写），截断 / 断电 /
//!    磁盘满会留下半截 `tianyan.toml` → 下次启动反序列化失败 → 回退默认配置 →
//!    `storage.data_dir` 变回默认值，用户视角「数据全没了」。现在改为同目录临时文件
//!    → `rename` 覆盖（[`write_atomic`]），失败时清理临时文件；
//! 2. **保存互斥**：[`SAVE_LOCK`] 把「读旧文件 → `merge_unknown_keys` → 写新文件」
//!    整段进临界区——此前并发保存会互相覆盖对方刚合并进去的未建模键；
//! 3. **坏配置留证**：解析失败时把坏文件复制为同目录 `tianyan.toml.corrupt-<ts>`
//!    （[`preserve_corrupt_copy`]，best effort，失败仅 `warn`）并 `tracing::warn!`——
//!    此前坏文件被默认配置「静默顶掉」，现场无据可查。

use std::path::{Path, PathBuf};

use tianyan::common::error::TianyanError;
use tianyan::config::TianyanConfig;

/// 配置文件名。
///
/// 与迁移模块的排除清单同名（`migration::CONFIG_FILE_NAME` 是**另一个**常量：
/// 那个用于「搬迁时不要动配置文件」，两者取值相同但语义独立——历史上就是
/// 两份字面量，搬移时未合并，以免把两处判据耦合成一处）。
const CONFIG_FILE_NAME: &str = "tianyan.toml";

/// 从固定位置加载配置：`~/.tianyan/tianyan.toml`。
///
/// 配置目录与数据目录是两个概念（ADR-023）：配置文件位置写死、
/// 不随 `storage.data_dir` 搬迁；数据目录从配置内容读取。
/// 如果找不到配置文件，返回错误。
pub fn load() -> Result<TianyanConfig, TianyanError> {
    let config_path = find_config_file().ok_or_else(|| {
        TianyanError::Custom(
            "配置加载失败：未找到配置文件 ~/.tianyan/tianyan.toml（可用环境变量 TIANYAN_CONFIG 指定其他路径）".to_string(),
        )
    })?;

    load_from_file(&config_path)
}

/// 从指定文件加载配置。
pub fn load_from_file(path: &Path) -> Result<TianyanConfig, TianyanError> {
    use config::{File, FileFormat};

    // 解析失败时（TOML 语法错 / 类型不匹配）先把坏文件留副本再上抛：
    // 回退默认配置会把坏文件静默顶掉，没有副本就无据可查（1.3.6 加固）。
    let config_raw = config::Config::builder()
        .add_source(File::from(path).format(FileFormat::Toml))
        .build()
        .map_err(|e| parse_failure(path, "构建配置失败：", &e))?;

    let mut config: TianyanConfig = config_raw
        .try_deserialize()
        .map_err(|e| parse_failure(path, "反序列化配置失败：", &e))?;

    // 规范化路径类配置：展开 `~` 前缀（`~/.tianyan` 等常见写法；
    // 不展开时会被当作相对路径落在进程 cwd 下——历史上数据落到了
    // `{cwd}/~/.tianyan`）。
    config.storage.data_dir = expand_user_dir(&config.storage.data_dir);
    if let Some(ref sqlite_path) = config.storage.sqlite_path {
        config.storage.sqlite_path = Some(expand_user_dir(sqlite_path));
    }
    config.security.trash_directory = expand_user_dir(&config.security.trash_directory);
    config.security.allowed_directories = config
        .security
        .allowed_directories
        .iter()
        .map(|p| expand_user_dir(p))
        .collect();
    config.security.blocked_directories = config
        .security
        .blocked_directories
        .iter()
        .map(|p| expand_user_dir(p))
        .collect();
    // 归一安全配置旧字段（ADR-033）：wait_for_approval / allow_all_operations
    // → approval_mode（仅读取兼容；下次写回时旧字段自然消失）。
    config.security.normalize();

    validate(&config).map_err(|e| TianyanError::Custom(format!("配置加载失败：{e}")))?;

    Ok(config)
}

/// 在固定位置查找配置文件。
///
/// 位置：`~/.tianyan/tianyan.toml`（写死，不随数据目录搬迁）；
/// 环境变量 `TIANYAN_CONFIG` 显式指定时最高优先级（e2e/CI 用）。
pub fn find_config_file() -> Option<PathBuf> {
    // 0. 环境变量显式覆盖（空值视为未设置；路径不存在时原样返回，由 load 报错）
    if let Ok(path) = std::env::var("TIANYAN_CONFIG") {
        if !path.trim().is_empty() {
            return Some(PathBuf::from(path));
        }
    }

    // 1. 固定位置：~/.tianyan/tianyan.toml
    canonical_config_path().filter(|p| p.exists())
}

/// 固定配置路径（不检查存在性）：`~/.tianyan/tianyan.toml`。
fn canonical_config_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".tianyan").join(CONFIG_FILE_NAME))
}

/// 检查配置文件是否存在。
pub fn config_exists() -> bool {
    find_config_file().is_some()
}

/// 获取默认配置文件保存路径（配置不存在时首次写入用）：
/// `~/.tianyan/tianyan.toml`（与查找位置一致）。
pub fn default_config_path() -> Option<PathBuf> {
    canonical_config_path()
}

/// 验证配置（**逐字搬自 `TianyanConfig::validate`**，只把 `self` 改成参数）。
///
/// 返回 `Result<(), String>`（错误文案原样上抛）；各子配置的 `validate`
/// 方法仍留 core（它们随结构走，是字段自身的约束）。
pub fn validate(config: &TianyanConfig) -> Result<(), String> {
    config.agent.validate()?;
    config.storage.validate()?;
    config.models.validate()?;
    config.logging.validate()?;
    config.security.validate()?;
    config.evolution.validate()?;
    config.retrieval.validate()?;
    config.mcp.validate().map_err(|e| e.to_string())?;
    Ok(())
}

/// 生成默认配置文件内容。
pub fn generate_default_toml() -> Result<String, TianyanError> {
    Ok(toml::to_string_pretty(&TianyanConfig::default())?)
}

/// 保存互斥锁：保护「读旧文件 → `merge_unknown_keys` → 写新文件」整段临界区。
///
/// 没有这把锁时，两个并发 `save_to_file` 会各自读到同一份旧内容、各自合并、
/// 再各自覆盖——后写者会把先写者刚合并进去的未建模键整段吃掉（段保全在并发下
/// 失效，用户自定义段随机消失）。
///
/// 锁中毒用 `into_inner()` 恢复而不 panic：临界区内只有文件 IO，没有需要
/// 「中毒即拒绝服务」的内存不变量（最坏是磁盘上的文件仍是上一版完整内容）。
static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 临时文件序号：同进程内并发（或同一纳秒内）调用时保证临时文件名互不冲突。
static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 将配置保存到文件。
///
/// **段保全（T0-6）**：保存前读取现有文件，把程序**未建模**的键（用户
/// 自定义段、未来版本字段、版本回滚场景）合并回输出——此前全量序列化
/// 覆盖会把它们静默清掉（跨版本回滚时配置退化）。程序建模的键以内存值
/// 为准。
///
/// **原子写（1.3.6 加固）**：落盘走「同目录临时文件 → `rename` 覆盖」
/// （[`write_atomic`]），读方要么看到旧的完整文件、要么看到新的完整文件，
/// 不会看到被截断的半截 TOML。
///
/// **互斥**：[`SAVE_LOCK`] 覆盖整段「读旧 → 合并 → 写新」，并发保存不再
/// 互相吃掉对方的未建模键。
pub fn save_to_file(config: &TianyanConfig, path: &Path) -> Result<(), TianyanError> {
    // 整段临界区（含读旧文件）：锁中毒时取回内部值继续，不 panic。
    let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| TianyanError::Custom(format!("配置保存失败：创建目录失败：{}", e)))?;
        }
    }

    let mut new_value = toml::Value::try_from(config)
        .map_err(|e| TianyanError::Custom(format!("配置保存失败：序列化失败：{}", e)))?;
    // 现有文件可解析时合并未建模键（不存在/解析失败则跳过——不阻断保存）
    if let Ok(existing_raw) = std::fs::read_to_string(path) {
        if let Ok(existing_value) = existing_raw.parse::<toml::Value>() {
            new_value = merge_unknown_keys(existing_value, new_value);
        }
    }

    let content = toml::to_string_pretty(&new_value)
        .map_err(|e| TianyanError::Custom(format!("配置保存失败：序列化失败：{}", e)))?;

    write_atomic(path, &content)
}

/// 原子写入：同目录临时文件 → `rename` 覆盖目标。
///
/// 临时文件与目标同目录（保证 `rename` 不跨卷、保持同盘原子性）；写或 `rename`
/// 失败都会清理临时文件，错误统一映射成 `配置保存失败：…`。目标文件已存在时
/// `rename` 直接覆盖（POSIX `rename` / Windows `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`）。
fn write_atomic(path: &Path, content: &str) -> Result<(), TianyanError> {
    let tmp_path = tmp_sibling_path(path);

    if let Err(e) = std::fs::write(&tmp_path, content) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(TianyanError::Custom(format!(
            "配置保存失败：写入临时文件失败（{}）：{}",
            tmp_path.display(),
            e
        )));
    }

    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(TianyanError::Custom(format!(
            "配置保存失败：替换目标文件失败（{}）：{}",
            path.display(),
            e
        )));
    }

    Ok(())
}

/// 目标文件同目录下的临时文件名：`{filename}.tmp.{pid}.{nanos}.{seq}`。
///
/// 带 pid / 时间 / 序号后缀：多进程（`app` + `gui-native` 并存）与同进程并发
/// 都不会撞名，避免两个写者互删对方的临时文件。
fn tmp_sibling_path(path: &Path) -> PathBuf {
    let base = sibling_base_name(path);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_name = format!("{}.tmp.{}.{}.{}", base, std::process::id(), nanos, seq);

    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// 目标文件同目录下的坏文件副本名：`{filename}.corrupt-{unix_secs}`。
fn corrupt_backup_path(path: &Path) -> PathBuf {
    let base = sibling_base_name(path);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup_name = format!("{}.corrupt-{}", base, secs);

    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(backup_name),
        _ => PathBuf::from(backup_name),
    }
}

/// 取目标文件的文件名部分（用于派生同目录的临时/备份文件名）。
fn sibling_base_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| CONFIG_FILE_NAME.to_string())
}

/// 解析失败时保留坏文件副本（best effort）：同目录 `{filename}.corrupt-<ts>`。
///
/// 返回副本路径（成功）；原文件不存在或复制失败时返回 `None`——失败只 `warn`，
/// 不阻断错误上抛（回退默认配置的路径必须照旧可用）。
fn preserve_corrupt_copy(path: &Path) -> Option<PathBuf> {
    if !path.is_file() {
        return None;
    }

    let backup = corrupt_backup_path(path);
    match std::fs::copy(path, &backup) {
        Ok(_) => Some(backup),
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                backup = %backup.display(),
                error = %e,
                "配置解析失败，且未能保留坏文件副本（忽略，继续回退默认配置）"
            );
            None
        }
    }
}

/// 构造解析失败错误，并顺手把坏文件留一份副本（[`preserve_corrupt_copy`]）。
///
/// `stage` 是既有错误前缀（`构建配置失败：` / `反序列化配置失败：`），文案口径
/// 与加固前逐字一致；`detail` 为底层错误。
fn parse_failure(path: &Path, stage: &str, detail: &dyn std::fmt::Display) -> TianyanError {
    match preserve_corrupt_copy(path) {
        Some(backup) => tracing::warn!(
            path = %path.display(),
            backup = %backup.display(),
            error = %detail,
            "配置解析失败，已保留坏文件副本（回退默认配置后可据此排查）"
        ),
        None => tracing::warn!(
            path = %path.display(),
            error = %detail,
            "配置解析失败，无可保留的坏文件副本"
        ),
    }

    TianyanError::Custom(format!("配置加载失败：{stage}{detail}"))
}

/// 合并“程序未建模的键”（段保全，T0-6）：以 `new`（当前配置序列化结果）为
/// 基准，保留 `existing`（磁盘现有文件）中 `new` 缺失的键；双方都有的表递归
/// 合并，标量/数组以 `new` 为准（程序建模值优先）。
fn merge_unknown_keys(existing: toml::Value, new: toml::Value) -> toml::Value {
    use toml::Value;

    match (existing, new) {
        (Value::Table(old), Value::Table(mut new_table)) => {
            for (key, old_val) in old {
                match new_table.remove(&key) {
                    Some(new_val) => {
                        new_table.insert(key, merge_unknown_keys(old_val, new_val));
                    }
                    // 未建模键：原样保留（自定义段 / 未来版本字段）
                    None => {
                        new_table.insert(key, old_val);
                    }
                }
            }
            Value::Table(new_table)
        }
        // 非表（标量 / 数组 / 类型不一致）：以程序当前值为准
        (_, new_val) => new_val,
    }
}

/// 展开用户目录前缀 `~`（`~` / `~/x` / `~\x`）；无 `~` 前缀时原样返回。
///
/// 配置中的 data_dir 常见写法 `~/.tianyan`：不展开会被当作相对路径落在
/// 进程 cwd 下（历史上数据落在了 `{cwd}/~/.tianyan`）。
fn expand_user_dir(path: &Path) -> PathBuf {
    let Some(home) = dirs::home_dir() else {
        return path.to_path_buf();
    };
    if path == Path::new("~") {
        return home;
    }
    match path.strip_prefix("~") {
        Ok(rest) if rest.as_os_str().is_empty() => home,
        Ok(rest) => home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

/// 构造配置加载错误（带路径上下文）。
///
/// `path` 为实际失败路径（文件存在但损坏）或预期配置路径（文件缺失）。
///
/// **逐字搬自 `core/src/config/mod.rs::config_load_error`**：失败时既写进 stderr
/// （见 [`load_and_install`]），也写进内核的诊断槽位（`tianyan::config::last_config_error`），
/// 两处共用这一份文案。
fn config_load_error(path: Option<&Path>, detail: TianyanError) -> TianyanError {
    let location = match path {
        Some(p) => p.display().to_string(),
        None => "默认搜索路径".to_string(),
    };
    TianyanError::Custom(format!("config 加载失败（路径：{location}）：{detail}"))
}

/// **装配期单点**：加载配置 → 注入内核槽位（失败时把错误记进诊断槽位并回退默认配置）
/// → 返回生效配置。
///
/// 这是「旧 `config::get_config()` 首次调用语义」（加载 → 失败时记错误并回退默认配置
/// → 写入进程级单例）在分层之后的**唯一落点**。装配层（`app` / `gui-native`）在日志初始化
/// **之前**调用它，内核侧只剩 `tianyan::config::get_config()`（纯读槽位）。
///
/// 三处装配因此各写**一行**，而不是各抄一遍「加载 + 记错误 + 注入 + 回退默认」——后者
/// 是「多份口径同时漂移」的经典来源（与 `tianyan_policy_approval::gate` /
/// `tianyan_policy_context::pipeline` 同一手法）。
///
/// 失败路径的输出是**两条**，都是迁移前就有的行为，逐字保留：
///
/// - `eprintln!`：迁移前 `app/src/main.rs` 与 `tauri/src/lib.rs` 的兜底。配置破损时
///   `[logging]` 节读不出来、日志订阅者尚未装配（本函数就在 `init_logging` 之前被调
///   用），`tracing` 事件会被丢弃——只有 stderr 一定可见。
/// - `tracing::error!` + 诊断槽位：迁移前 `core::config::get_config()` 首次调用失败
///   的路径（含路径上下文的错误文案，由 [`config_load_error`] 构造）。
///
/// 槽位只在首次注入时生效（`OnceLock`）：同一进程内重复装配（重启前重读配置、
/// 热重载）**不会**改写内核槽位——返回值仍是**本次新加载**的配置，调用方照常用它
/// 重启服务（与迁移前 `TianyanConfig::load()` 的调用点语义一致）。见 crate
/// 文档「槽位化」一节的第二份真相说明。
pub fn load_and_install() -> TianyanConfig {
    let config = match load() {
        Ok(config) => config,
        Err(detail) => {
            let path = find_config_file().or_else(default_config_path);
            let error = config_load_error(path.as_deref(), detail);
            eprintln!("配置加载失败（使用默认配置）: {}", error);
            tracing::error!(error = %error, "加载配置文件失败，使用默认配置");
            tianyan::config::set_config_error(error);
            TianyanConfig::default()
        }
    };
    if tianyan::config::set_config(config.clone()).is_err() {
        tracing::debug!("配置槽位已初始化，保留首次注入的配置");
    }
    config
}

/// 测试共享的环境变量互斥锁（`std::env::set_var` 是进程级的，多线程下不安全）。
///
/// 与 `tianyan::config::test_support` 的锁**不共享**：那是 core 的 `--lib`
/// 测试二进制内部的锁，而本 crate 的测试跑在**另一个进程**里（cargo 每个
/// crate 一个测试二进制），`environ` 不跨进程。因此这里需要自己的锁——
/// 不是重复实现，是同一纪律在另一个地址空间里的实例。
#[cfg(test)]
fn with_env_var<T>(key: &str, value: Option<&str>, f: impl FnOnce() -> T) -> T {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let original = std::env::var(key).ok();
    match value {
        Some(v) => std::env::set_var(key, v),
        None => std::env::remove_var(key),
    }
    let result = f();
    match original {
        Some(v) => std::env::set_var(key, v),
        None => std::env::remove_var(key),
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_expand_user_dir() {
        let home = dirs::home_dir().unwrap();
        // 纯 `~` → home
        assert_eq!(expand_user_dir(Path::new("~")), home);
        // `~/x` → home/x
        assert_eq!(
            expand_user_dir(Path::new("~/tianyan")),
            home.join("tianyan")
        );
        // 无 `~` 前缀原样
        let abs = PathBuf::from("C:\\data\\tianyan");
        assert_eq!(expand_user_dir(&abs), abs);
        // 非前缀 `~` 不展开
        let rel = PathBuf::from("a~b");
        assert_eq!(expand_user_dir(&rel), rel);
    }

    #[test]
    fn test_load_from_file_expands_tilde_in_path_configs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tianyan.toml");
        let home = dirs::home_dir().unwrap();
        let toml = r#"
            [storage]
            data_dir = "~/data"
            backend = "sqlite"
            sqlite_path = "~/db.sqlite"

            [storage.vector]
            collection_name = "t"
            vector_dimension = 768

            [security]
            trash_directory = "~/trash"
            allowed_directories = ['~/docs', 'C:\abs']
            blocked_directories = ["~/etc", "~/blocked"]

            [[models.providers]]
            name = "mock"
            endpoint = "http://127.0.0.1:9/v1"
            api_key = "k"
            timeout = 10
            enabled = true

            [[models.providers.models]]
            name = "m"
            capabilities = ["chat"]
        "#;
        std::fs::write(&path, toml).unwrap();

        let config = load_from_file(&path).unwrap();
        assert_eq!(config.storage.data_dir, home.join("data"));
        assert_eq!(config.storage.sqlite_path, Some(home.join("db.sqlite")));
        assert_eq!(config.security.trash_directory, home.join("trash"));
        assert_eq!(config.security.allowed_directories[0], home.join("docs"));
        assert_eq!(
            config.security.allowed_directories[1],
            PathBuf::from("C:\\abs")
        );
        assert_eq!(config.security.blocked_directories[0], home.join("etc"));
        assert_eq!(config.security.blocked_directories[1], home.join("blocked"));
    }

    /// T0-6 主回归：保存时保留程序未建模的段/字段——
    /// 此前 `save_to_file` 全量序列化覆盖，用户自定义段（或未来版本字段 /
    /// 版本回滚场景）会被静默清掉。
    #[test]
    fn test_save_to_file_preserves_unmodeled_sections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tianyan.toml");
        std::fs::write(
            &path,
            "[storage]\ndata_dir = 'D:/tianyan'\n\n[my_custom_section]\nkeep_me = 'yes'\n",
        )
        .unwrap();

        save_to_file(&TianyanConfig::default(), &path).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("my_custom_section") && content.contains("keep_me"),
            "未建模段必须保全（此前全量覆盖会静默清掉）: {content}"
        );
    }

    /// 回归：程序建模的字段以内存值为准（段保全不得反向覆盖当前配置）。
    #[test]
    fn test_save_to_file_modeled_values_take_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tianyan.toml");
        std::fs::write(&path, "[agent]\nmax_turns = 7\n").unwrap();

        let mut config = TianyanConfig::default();
        config.agent.max_turns = 99;
        save_to_file(&config, &path).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("max_turns = 99"),
            "建模字段以内存值为准: {content}"
        );
    }

    #[test]
    fn test_generate_default_toml() {
        let toml = generate_default_toml().unwrap();
        assert!(toml.contains("[storage]"));
        assert!(toml.contains("[models]"));
    }

    #[test]
    fn test_load_without_config_file() {
        // 测试在没有配置文件的情况下，从指定路径加载会返回错误
        let non_existent_path = PathBuf::from("/non/existent/path/tianyan.toml");
        assert!(load_from_file(&non_existent_path).is_err());
    }

    #[test]
    fn test_config_load_error_contains_path_and_detail() {
        // 纯函数验证加载失败路径记录的错误格式：
        // 模块前缀 + 配置路径 + 错误详情
        let bad_path = Path::new("/tmp/bad-config/tianyan.toml");
        let err = config_load_error(
            Some(bad_path),
            TianyanError::Custom("反序列化配置失败：syntax".to_string()),
        );
        let msg = err.to_string();
        assert!(msg.contains("config 加载失败"), "应含模块前缀：{msg}");
        assert!(
            msg.contains("/tmp/bad-config/tianyan.toml"),
            "应含配置路径：{msg}"
        );
        assert!(msg.contains("反序列化配置失败"), "应含错误详情：{msg}");

        // 路径未知时给出"默认搜索路径"占位
        let err = config_load_error(None, TianyanError::Custom("未找到配置文件".to_string()));
        assert!(err.to_string().contains("默认搜索路径"));
    }

    #[test]
    fn test_load_invalid_toml_fails() {
        // 损坏配置（非法 TOML）→ load_from_file 返回错误，
        // 这是 get_config 记录错误并回退默认配置的触发源
        let dir = std::env::temp_dir().join(format!(
            "tianyan-config-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tianyan.toml");
        std::fs::write(&path, "this is not [valid toml = [").unwrap();

        let result = load_from_file(&path);

        let _ = std::fs::remove_dir_all(&dir);
        assert!(result.is_err(), "非法 TOML 应加载失败");
    }

    /// 保存 / 恢复 TIANYAN_CONFIG 环境变量。
    ///
    /// 走本 crate 的 env 锁（[`with_env_var`] 内的 `ENV_LOCK`）——core 的锁
    /// 只在 core 的测试进程内互斥，管不到这里。
    fn with_tianyan_config_env<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
        with_env_var("TIANYAN_CONFIG", value, f)
    }

    #[test]
    fn test_find_config_file_prefers_tianyan_config_env() {
        // README/.env.example 声明的 TIANYAN_CONFIG 覆盖：显式指定路径应优先于默认搜索
        let dir = std::env::temp_dir().join(format!(
            "tianyan-config-env-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("custom.toml");
        std::fs::write(&path, "[storage]\n").unwrap();

        let found = with_tianyan_config_env(Some(path.to_str().unwrap()), find_config_file);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found, Some(path), "TIANYAN_CONFIG 指定的路径应优先返回");
    }

    #[test]
    fn test_find_config_file_ignores_empty_tianyan_config_env() {
        // 空字符串环境变量不生效，回落到默认搜索（与未设置时结果一致）
        let normal = with_tianyan_config_env(None, find_config_file);
        let with_empty = with_tianyan_config_env(Some(""), find_config_file);
        assert_eq!(with_empty, normal, "空 TIANYAN_CONFIG 应回落默认搜索");
    }

    #[test]
    fn test_find_config_file_surfaces_missing_env_path() {
        // 显式指定但文件不存在：返回该路径（由 load 报错），不静默回落
        let missing = std::env::temp_dir().join(format!(
            "tianyan-config-missing-{}.toml",
            std::process::id()
        ));
        let found = with_tianyan_config_env(Some(missing.to_str().unwrap()), find_config_file);
        assert_eq!(
            found,
            Some(missing),
            "显式 TIANYAN_CONFIG 路径应原样返回（含不存在场景）"
        );
    }

    /// 装配期单点回归（**新增**，ADR-049 期 3-T4）：配置破损 → 回退默认配置、注入内核
    /// 槽位、错误进诊断槽位。这是迁移前 `get_config()` 首次调用失败路径的等价语义，
    /// 此前只由 core 的 `test_get_config_once_semantics_and_error_query` 间接覆盖
    /// （且覆盖是条件式的——「若 Some 才检查」），现在直接断言。
    #[test]
    fn test_load_and_install_falls_back_to_default_on_broken_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.toml");
        std::fs::write(&path, "this is not [valid toml = [").unwrap();

        let config = with_tianyan_config_env(Some(path.to_str().unwrap()), load_and_install);

        assert!(
            !config.storage.data_dir.as_os_str().is_empty(),
            "加载失败应回退默认配置（不是空配置）"
        );
        assert!(
            tianyan::config::try_get_config().is_some(),
            "回退的默认配置也应注入槽位（调用方永远拿得到一份可用配置）"
        );
        assert!(
            tianyan::config::last_config_error().is_some(),
            "失败原因应可从诊断槽位查询（含路径上下文）"
        );
    }

    /// 一份能过 `validate` 的配置（`ModelsConfig::validate` 要求至少一个 provider）。
    fn make_valid_config() -> TianyanConfig {
        use tianyan::config::{ModelCapability, ModelEntry, ProviderConfig};

        let mut config = TianyanConfig::default();
        config.models.providers = vec![ProviderConfig {
            name: "test".to_string(),
            endpoint: "http://localhost:11434/v1".to_string(),
            api_key: Some("test-key".to_string()),
            models: vec![ModelEntry {
                name: "test-model".to_string(),
                capabilities: vec![ModelCapability::Chat],
                ..Default::default()
            }],
            timeout: 30,
            first_token_timeout: 300,
            enabled: true,
            headers: std::collections::HashMap::new(),
            thinking_field: None,
            dialect: None,
            ..Default::default()
        }];
        config
    }

    /// 列出目录下文件名包含 `needle` 的条目。
    fn entries_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .map(|n| n.to_string_lossy().contains(needle))
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 1.3.6 加固：保存→读回内容一致（含原子写后的文件完整性）。
    #[test]
    fn test_save_to_file_roundtrip_content_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tianyan.toml");

        let mut config = make_valid_config();
        config.agent.max_turns = 42;
        config.storage.data_dir = dir.path().join("data");

        save_to_file(&config, &path).unwrap();

        let on_disk = std::fs::read_to_string(&path).unwrap();
        let expected = toml::to_string_pretty(&toml::Value::try_from(&config).unwrap()).unwrap();
        assert_eq!(
            on_disk, expected,
            "首次保存（无旧文件时无未建模键可合并）落盘内容应与序列化结果逐字一致"
        );

        // 重新走加载路径：建模值原样回来
        let reloaded = load_from_file(&path).unwrap();
        assert_eq!(reloaded.agent.max_turns, 42);
        assert_eq!(reloaded.storage.data_dir, config.storage.data_dir);

        // 临时文件不得残留
        assert!(
            entries_containing(dir.path(), ".tmp.").is_empty(),
            "原子写完成后不应残留临时文件"
        );
    }

    /// 1.3.6 加固（rename 路径）：目标文件已存在时也能成功覆盖，
    /// 且段保全依旧生效、不遗留临时文件。
    #[test]
    fn test_save_to_file_overwrites_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tianyan.toml");
        std::fs::write(
            &path,
            "[agent]\nmax_turns = 7\n\n[custom_section]\nkeep = 'yes'\n",
        )
        .unwrap();

        let mut config = make_valid_config();
        config.agent.max_turns = 55;
        save_to_file(&config, &path).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("max_turns = 55"),
            "建模值应被覆盖：{content}"
        );
        assert!(
            !content.contains("max_turns = 7\n"),
            "旧值不得残留：{content}"
        );
        assert!(
            content.contains("custom_section"),
            "未建模段必须保全：{content}"
        );
        assert!(
            entries_containing(dir.path(), ".tmp.").is_empty(),
            "rename 覆盖后必须清理临时文件"
        );

        // 目标文件仍是完整可解析的 TOML
        let parsed: toml::Value = content.parse().expect("覆盖后应为合法 TOML");
        assert_eq!(parsed["agent"]["max_turns"].as_integer(), Some(55));
    }

    /// 1.3.6 加固：解析失败时保留了坏文件副本（`<filename>.corrupt-<ts>`），
    /// 且副本内容与坏文件一致、原文件不被破坏。
    #[test]
    fn test_load_from_file_preserves_corrupt_backup_on_syntax_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tianyan.toml");
        let broken = "this is not [valid toml = [";
        std::fs::write(&path, broken).unwrap();

        assert!(load_from_file(&path).is_err(), "非法 TOML 应加载失败");

        let backups = entries_containing(dir.path(), "tianyan.toml.corrupt-");
        assert_eq!(backups.len(), 1, "应留下恰好一份坏文件副本：{backups:?}");
        assert_eq!(
            std::fs::read_to_string(&backups[0]).unwrap(),
            broken,
            "副本内容应与坏文件一致"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            broken,
            "原文件不得被改动"
        );
    }

    /// 1.3.6 加固：类型不匹配（语法合法但反序列化失败）也算解析失败，同样留副本。
    #[test]
    fn test_load_from_file_preserves_corrupt_backup_on_type_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tianyan.toml");
        let broken = "[agent]\nmax_turns = 'not-a-number'\n";
        std::fs::write(&path, broken).unwrap();

        assert!(load_from_file(&path).is_err(), "类型不匹配应加载失败");

        let backups = entries_containing(dir.path(), "tianyan.toml.corrupt-");
        assert_eq!(backups.len(), 1, "应留下一份坏文件副本：{backups:?}");
        assert_eq!(std::fs::read_to_string(&backups[0]).unwrap(), broken);
    }

    /// 1.3.6 加固：并发 `save_to_file` 后文件仍是合法 TOML，
    /// 未建模段不被吃掉（「读旧→合并→写新」在互斥锁内），且无临时文件残留。
    #[test]
    fn test_save_to_file_concurrent_writes_stay_valid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tianyan.toml");
        std::fs::write(&path, "[custom_section]\nkeep = 'yes'\n").unwrap();

        let handles: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut config = TianyanConfig::default();
                    config.agent.max_turns = 100 + i;
                    for _ in 0..10 {
                        save_to_file(&config, &path).expect("并发保存不应失败");
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("保存线程不应 panic");
        }

        let content = std::fs::read_to_string(&path).unwrap();
        let parsed: toml::Value = content.parse().expect("并发保存后文件必须仍是合法 TOML");
        assert!(
            parsed.get("custom_section").is_some(),
            "并发保存不得吃掉未建模段：{content}"
        );
        let max_turns = parsed["agent"]["max_turns"]
            .as_integer()
            .expect("max_turns 应为整数");
        assert!(
            (100..108).contains(&max_turns),
            "落盘值应是某个线程写的完整值（非半截内容）：{max_turns}"
        );
        assert!(
            entries_containing(dir.path(), ".tmp.").is_empty(),
            "并发保存后不得残留临时文件"
        );
    }
}
