//! 滚动保位诊断（**默认关闭**，需显式开启）。
//!
//! 为什么落文件：安装版没有控制台，用户复现「上滚被拽回底部」时唯一拿得到的
//! 证据就是一份文件；`println!` 只对开发者的终端可见。
//!
//! 为什么**默认关闭**（1.3.6 审查 Q4）：本模块挂在两处热路径上 —— `render`（**每帧**）
//! 与 `scroll_to_end_if_following`（每次流式增量），而早先安装版是**默认开着**的，
//! 意味着每个用户每一帧都在为一份几乎没人看的日志付磁盘 I/O（每行 = `metadata` +
//! `open` + `writeln` 三次**同步**系统调用，全在 UI 线程上）。三处修正：
//!
//! 1. **默认关**：开关是环境变量 `TIANYAN_GUI_SCROLL_DIAG=1`（未设置/`0` = 关闭，
//!    `on()` 假、`log()` 空操作、连目录都不建）。要复现问题时开启：
//!    `set TIANYAN_GUI_SCROLL_DIAG=1 && tianyan.exe`。
//! 2. **不每行 open**：即便开启，行也先攒进进程内缓冲，攒够 8 KB **或**最老一行
//!    满 2 秒才真正 `open` + `write_all` 一次 —— 把「每行 3 次系统调用」摊成
//!    「每 8 KB / 每 2 秒 1 次」。缓冲区不刷出时最后几行会随进程退出丢掉，可接受：
//!    诊断只在开着时看，而一次复现的现场远多于 8 KB。
//! 3. **路径跟配置走**：产物是 `{storage.data_dir}/logs/gui-scroll.log`，与运行时日志、
//!    panic 现场（`main.rs` 的 `install_logging_with_data_dir` / `panic_hook::install`）
//!    **同目录**。早先写死 `%LOCALAPPDATA%\tianyan\logs`，绕过了配置直接落盘 ——
//!    隔离实例 / 自定义 `storage.data_dir` 的实例会把日志写到用户真实数据目录之外，
//!    排查时在两个地方来回找。`get_config()` 在配置槽位未注入时回退
//!    `TianyanConfig::default()`（不 panic），实际进程里 `main()` 在起 UI 之前就已
//!    `load_and_install()` 注入，所以这里拿到的就是配置里的数据目录。
//!
//! 判读口径（对齐 `chat-scroll-position-recovery` 的四条验收）：
//!
//! - `[保位] frame ...` 只在**任一字段变化**时落一行：看「用户没操作、`item_ix`
//!   却跳到最后一条」的那一帧，前后两行即是现场。
//!   每行前缀是本地时间 `[HH:MM:SS.mmm]`（2026-12-10 起）：没有它，「相邻两行」
//!   既可能是同一帧的两次变化，也可能是隔了几十秒的用户操作 —— 判读会得出相反
//!   的结论（当时 `count=225↔303` 的连续交替就无法区分「连点切换」与「同帧反复」）。
//!   时间戳打在**入缓冲时**（事件发生的时刻），不是落盘时。
//! - `scrolled_up=true` 表示用户滚离底部（标志来自引擎的 `is_following_tail`）。
//!   它为 false 而用户明明滚上去了 ⇒ 标志判定失效。
//! - `count` 变化 = 流式新开了一条消息（`splice`）；紧跟着的位置跳变即是那条路径。
//! - `viewport_h` 变化 = 列表可用高度变了（横幅/待办条/输入卡片高度变化），
//!   贴底位置会跟着重算 —— 「空了半个屏幕」多半能在这一列看到突变。
//! - `[保位] autoscroll <file>:<line>` 记录**谁**在跟着滚底（`#[track_caller]`
//!   拿到的真实调用点），用来抓「第二处无条件贴底」这类重复写者。

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 开关环境变量：**未设置 = 关闭**。`1` / `true` / `yes` / `on` 开启。
const ENV_SWITCH: &str = "TIANYAN_GUI_SCROLL_DIAG";

/// 产物文件名（落在 `{data_dir}/logs/`，与服务端日志同目录）。
const FILE_NAME: &str = "gui-scroll.log";

/// 单文件上限：超过就先把它挪成 `.1`（覆盖上一次的），再继续写。
///
/// 开启时必然要限体积：一个长会话里滚动事件是几万行量级，不轮转会把这个文件写成
/// 几百 MB —— 那和「不记日志」一样没用，还白占用户磁盘。
const MAX_BYTES: u64 = 2 * 1024 * 1024;

/// 缓冲阈值：攒够这么多字节就落盘一次（见模块文档第 2 点）。
const FLUSH_BYTES: usize = 8 * 1024;

/// 时间阈值：最老一行攒了这么久还没落盘就先落一次，保证现场不会长期只在内存里。
const FLUSH_DELAY: Duration = Duration::from_secs(2);

/// 开关是否打开（纯环境变量判定，不碰文件系统）。
fn switch_on() -> bool {
    matches!(
        std::env::var(ENV_SWITCH)
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// 产物的绝对路径（`{storage.data_dir}/logs/gui-scroll.log`）；未开启时为 `None`。
///
/// `OnceLock` 记忆：开关判定与建目录只在**首次**访问时各做一次，此后每帧的 `on()`
/// 只是一次原子读 —— 热路径上不再有系统调用。
fn path() -> Option<&'static PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        if !switch_on() {
            return None;
        }
        // 数据目录从**配置**取（与服务端日志、panic 现场同一个根）。早先写死
        // `%LOCALAPPDATA%\tianyan\logs`，绕过了配置——隔离/自定义数据目录的实例
        // 会把日志写到用户真实数据目录之外的地方。
        let dir = tianyan::config::get_config()
            .storage
            .data_dir
            .join(tianyan::common::logging::LOG_DIR_NAME);
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir.join(FILE_NAME))
    })
    .as_ref()
}

/// 诊断是否开启（默认关；`TIANYAN_GUI_SCROLL_DIAG=1` 开启）。
pub(crate) fn on() -> bool {
    path().is_some()
}

/// 进程内待落盘缓冲。
struct Buffer {
    text: String,
    /// 缓冲区里**最老**一行的入池时刻（`None` = 缓冲区空）。
    since: Option<Instant>,
}

/// 全局缓冲。`Mutex` 只为可重入安全（GPUI 渲染单线程，实际无争用）；中毒用
/// `into_inner()` 恢复而不 panic：临界区内只有字符串拼接与一次文件写，没有
/// 「中毒即拒绝服务」的内存不变量（最坏是丢掉一批诊断行）。`String::new()` 是
/// const 的，所以可以放进 `static`。
static BUF: Mutex<Buffer> = Mutex::new(Buffer {
    text: String::new(),
    since: None,
});

/// 落一行诊断（未开启时是空操作）。
pub(crate) fn log(line: impl AsRef<str>) {
    let Some(p) = path() else { return };
    let mut buf = BUF.lock().unwrap_or_else(|e| e.into_inner());
    if buf.since.is_none() {
        buf.since = Some(Instant::now());
    }
    // 时间戳：没有它，「两行相邻」既可能是同一帧的两次状态变化，也可能是
    // 中间隔了几十秒的用户操作 —— 现场判读会在这一点上分成完全不同的结论
    // （2026-12-10 定位「切回定位错」时就卡在这儿：`count=225↔303` 的连续
    // 交替无法区分「连点切换」与「同一帧内反复」）。打在入缓冲时而非落盘时，
    // 因为落盘可能晚 FLUSH_DELAY。
    let now = chrono::Local::now().format("%H:%M:%S%.3f");
    let _ = writeln!(buf.text, "[{now}] {}", line.as_ref());

    let due = buf.since.is_some_and(|t| t.elapsed() >= FLUSH_DELAY);
    if buf.text.len() >= FLUSH_BYTES || due {
        flush(&mut buf, p);
    }
}

/// 把缓冲落到文件：一次 `metadata`（轮转判定）+ 一次 `open` + 一次 `write_all`。
///
/// 只在 `log()` 攒够阈值时调用（每 8 KB 或每 2 秒一次），不再是每行一次。
fn flush(buf: &mut Buffer, p: &Path) {
    if buf.text.is_empty() {
        buf.since = None;
        return;
    }
    if std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) > MAX_BYTES {
        let mut rotated = p.to_path_buf();
        rotated.set_extension("log.1");
        let _ = std::fs::rename(p, rotated);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
    {
        let _ = f.write_all(buf.text.as_bytes());
    }
    buf.text.clear();
    buf.since = None;
}
