mod actions;
/// 命令执行（ExecuteCommand 动作，无安全策略依赖）。
pub mod command;
/// Executor 安全策略（`pub(crate)`：`check_path_rules` 供 skills 路径沙箱复用）。
pub(crate) mod security;
/// 命令执行底层（shell provider）：解析/探测/提示词（ADR-037）。
pub mod shell;

/// 审批工作流模块。
pub mod approval;
/// 任务结果自审**契约**（`TaskReviewer` / `Judgment` / `Verdict`）。
///
/// 实现已出 core（ADR-049 期 3-T3 → `plugins/policy-review` 的 `LlmTaskReviewer`），
/// 本模块只剩内核对外的自审 seam。
pub mod review;
/// 执行器类型定义。
pub mod types;

/// 内容匹配编辑（apply_edit：old_string/new_string 唯一匹配，原子批量）。
pub mod edit;
/// 文件系统浏览工具核心逻辑（glob 查找 / list_dir 目录列出）。
pub mod fs;
/// 工具结果图片的冻结副本（ADR-050：`view_image` 落 `session_images/`）。
pub mod image;
/// 统一 diff 补丁解析与应用（apply_patch：codex 风格 `*** Update File` 信封）。
pub mod patch;
/// 代码搜索的**参数契约**（`OutputMode` / `SearchOptions`）——实现迁插件后
/// 仍由 core 定义参数与输出字段（参数类型是契约，不是实现；ADR-049 期 1）。
pub mod search_types;
/// 统一截断层（read/grep 与命令输出模式的 UTF-8 安全截断）。
pub mod truncate;

pub use actions::{
    execute_read_file, execute_write_file, kill_all_running_children, CommandEventSink,
    CommandManager, CommandNotifier, CommandTask, CommandTaskStatus, CommandWaker, SecurityPolicy,
};
/// 命令行同步执行入口（**非生产路径**，ADR-057 起）。
///
/// `execute_command` 工具已改走 [`CommandManager::spawn_with_wait`]（默认后台启动
/// 并带前台等待窗口）；`execute_command_action` / `execute_command_action_cancellable`
/// 只被 `executor::command` 内的取消/超时测试使用，已收窄为 `pub(crate)` 且不再
/// 从这里再导出（原先 `pub` 导出但 core 外零调用者，全仓 grep 已验证）。
pub use command::CancelSource;
pub use security::DEFAULT_BLOCKED_COMMANDS;
/// 命令风险定级与分段（**审批层与执行层共用的单一事实源**；B 级契约，ADR-049 期 3-T1）。
///
/// 审批实现已迁入 `plugins/policy-approval`，但这两件东西不能跟着搬：
/// 内置风险清单（`DANGEROUS_COMMANDS` / `MODERATE_COMMANDS` /
/// `DEFAULT_BLOCKED_COMMANDS`）与分段口径同时被执行层的 [`SecurityPolicy`]
/// 与审批层的风险定级使用，复制一份进插件就是两份清单同时漂移
/// （T0-2 修的正是"只按首词定级"导致的绕过）。`security` 模块本身仍是
/// `pub(crate)`，只有下面三个符号跨 crate，公开面收窄到实际需要。
pub use security::{classify_command_risk, split_command_segments, CommandRisk};
pub use shell::{ShellKind, ShellSpec};
pub use types::Action;
/// 测试共享设施（`#[cfg(test)]` 单点）。
///
/// **子进程类测试互斥**：`kill_all_running_children` 按注册表杀**全部**子进程
/// （生产语义 = 关停清理）——并行测试下会误杀兄弟测试的命令（实测：取消类/
/// 落盘类测试偶发走 Exited 分支）。凡启动真实子进程或操作注册表的测试一律
/// 持本锁串行（command.rs 诸测试 + test_discovery 的取消测试）。
#[cfg(test)]
pub(crate) mod test_support {
    use tokio::sync::Mutex;

    /// 全局子进程注册表测试互斥（见模块文档）。
    pub(crate) static CHILD_REGISTRY_LOCK: Mutex<()> = Mutex::const_new(());
}

/// 原子写文件（同目录临时文件 + rename 替换）——避免“写一半”留下损坏文件。
///
/// 用途：工具对**用户源码**的写入（`write_file` / `apply_edit` / `apply_patch`）。
/// `fs::write` 是“截断原文件后写入”：中途崩溃 / 断电 / 磁盘满 → 文件残缺，
/// 而内容是用户代码，代价高。临时文件与目标**同目录**（保证 rename 在同一
/// 文件系统上原子）；rename 在 Windows 上覆盖已存在文件（Rust 用 MoveFileEx）。
///
/// 失败语义：任何一步失败都清理临时文件并返回错误，**原文件保持不变**。
///
/// `create_dirs`：父目录缺失时是否自动创建。**创建语义的调用方应传 `true`**
/// （`write_file` 工具、`apply_patch` 的纯新建分支）——把「顺手建了目录」交给
/// 结果回显承担可见性，而不是先报错一轮；`apply_edit` 传 `false`（编辑语义下
/// 文件必须已存在，父目录必然存在，此处只是不引入创建副作用）。
pub(crate) async fn write_file_atomic(
    path: impl AsRef<std::path::Path>,
    content: &str,
    create_dirs: bool,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let path = path.as_ref();
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    if create_dirs {
        tokio::fs::create_dir_all(dir).await?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp = dir.join(format!(
        ".{name}.tianyan-tmp-{}",
        uuid::Uuid::new_v4().simple()
    ));

    let mut file = tokio::fs::File::create(&tmp).await?;
    if let Err(e) = file.write_all(content.as_bytes()).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    let _ = file.flush().await;
    drop(file);

    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod atomic_tests {
    use super::*;

    async fn leftovers(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("tianyan-tmp"))
            .collect()
    }

    #[tokio::test]
    async fn test_write_file_atomic_creates_and_replaces_without_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a.txt");

        write_file_atomic(&target, "第一版", false).await.unwrap();
        assert_eq!(tokio::fs::read_to_string(&target).await.unwrap(), "第一版");

        write_file_atomic(&target, "第二版内容", false)
            .await
            .unwrap();
        assert_eq!(
            tokio::fs::read_to_string(&target).await.unwrap(),
            "第二版内容"
        );
        assert!(
            leftovers(dir.path()).await.is_empty(),
            "不应残留临时文件：{:?}",
            leftovers(dir.path()).await
        );
    }

    #[tokio::test]
    async fn test_write_file_atomic_failure_keeps_target_and_cleans_tmp() {
        // 目标是**目录**：rename 必然失败 → 原目录不受影响 + 无临时文件残留
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("sub");
        std::fs::create_dir(&target_dir).unwrap();

        assert!(write_file_atomic(&target_dir, "x", false).await.is_err());
        assert!(target_dir.is_dir(), "失败时目标目录应保持不变");
        assert!(
            leftovers(dir.path()).await.is_empty(),
            "失败后不应残留临时文件：{:?}",
            leftovers(dir.path()).await
        );
    }

    #[tokio::test]
    async fn test_write_file_atomic_create_dirs_flag() {
        // 默认（false）：父目录缺失 → 报错，不静默建目录
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested").join("deep").join("a.txt");
        assert!(
            write_file_atomic(&target, "x", false).await.is_err(),
            "默认不应创建缺失的父目录"
        );
        assert!(!target.parent().unwrap().exists(), "失败后不应留下目录");

        // 显式 true：创建父目录并写入
        write_file_atomic(&target, "内容", true).await.unwrap();
        assert_eq!(tokio::fs::read_to_string(&target).await.unwrap(), "内容");
        assert!(target.parent().unwrap().is_dir());
    }
}
/// 文件「读-改-写」的全局串行锁。
///
/// ## 为什么必须有
///
/// 工具调用是**并行执行**的（`ToolRegistry` 用 `JoinSet` 跑同一轮里的多个
/// tool_call）。而 `apply_edit` / `apply_patch` / `write_file` 都是
/// 「**读**全文 → 在内存里改 → **写**回全文」：
///
/// ```text
/// 任务 A: read(main.rs) → 加 mod mm;      → write(旧内容 + A)
/// 任务 B: read(main.rs) → 加 static ...   → write(旧内容 + B)   ← 覆盖掉 A
/// ```
///
/// 两个调用**都返回成功**，但 A 的编辑凭空消失。用户实测（2026-11-24，玄女 OS）：
/// 同一秒对 `kernel/src/main.rs` 发了两次 `apply_edit`（日志时间戳差 87 微秒），
/// 结果只有第二条落盘，模型看到 `mod mm;` 不在文件里，于是判「报告成功但没落盘」，
/// 改用 PowerShell 重写一遍 —— 排查成本全落在用户那边。
///
/// ## 为什么是全局一把，而不是按路径分锁
///
/// `apply_patch` 一次跨多文件（若按路径逐个加锁，两个 patch 交叉加锁会死锁）。
/// 而文件写入本来就是串行资源 —— 一把全局锁换来「不可能丢更新」，代价只是写操作
/// 不并行（读/搜索/命令执行完全不受影响）。
static FILE_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 在文件写锁内执行一段「读-改-写」。
///
/// 调用方必须是**整段**（含读取）在锁内，只锁最后那次 `write` 没有意义 ——
/// 竞态发生在读取那一刻。
pub(crate) async fn with_file_write_lock<F, T>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let _guard = FILE_WRITE_LOCK.lock().await;
    f.await
}
