//! 工作区文件快照模块 —— 会话回退时恢复 AI 修改过的文件。
//!
//! 设计（参考 opencode 的 git-based snapshot，存储改为内容寻址文件复制）：
//!
//! - **内容寻址存储**：`objects/{sha256 前 2 位}/{sha256}.bin`，同内容只存一份
//! - **轮前快照**：每条用户消息处理前调用 [`SnapshotManager::capture`]，
//!   遍历工作目录生成 `{path → hash}` 树（`trees/{index}.json`），缺失对象时复制原文
//! - **回退恢复**：[`SnapshotManager::restore`] 读取目标树，增量对比当前工作区，
//!   恢复差异文件、删除快照中不存在的新增文件
//! - **排除规则**：`.git`、`node_modules`、`target` 等大目录与超大文件不纳入快照
//!
//! # 树链：一个时刻一棵树，连起来就是历史
//!
//! | 目录 | 键 | 语义 | 用途 | 保留策略 |
//! |------|-----|------|------|----------|
//! | `trees/` | `{消息 id}` | 该轮**开始前**的工作区 | 回退锚点（回退到该消息之前） | 最老 1 棵 + 最近 N 棵 |
//! | `after/` | `{消息 id}_after` | 该轮**结束后**的工作区 | 「这一轮改了哪些文件」 | 最近 N 棵 |
//!
//! 「第 i 轮改了什么」= [`SnapshotManager::diff_trees`]（轮前树, 轮末树）—— 纯读
//! 两份索引（28 k 条目实测 27 ms），与工作区大小无关。**不要**改用「树 vs 当前
//! 工作区」表达同一件事：后者必须先重新感知整个工作区（同规模实测 6.5 s），
//! 等于把回退预览的成本搬进打开会话的路径。
//!
//! 轮末树单独放 `after/` 是因为保留策略不同（它不是回退锚点，可以更早丢）；
//! 混在 `trees/` 里按棵数裁剪会删掉某轮的轮前树却留下它的轮末树 —— 回退断链，
//! 同时把可回退轮数凭空腰斩。
//!
//! 缺轮末树（进程在轮末崩溃 / 该轮早于本机制）时，展示侧回退到「树 vs 当前
//! 工作区」的扫描（`not_found` 是那条分支的信号），并顺带把扫描结果写回缓存。
//!
//! # mtime/size 缓存（Git `index` 同款）
//!
//! `{session}/latest.cache.json` 记 `{path → (mtime_ns, size, hash)}`，供下一次
//! 遍历短路（判据见 [`can_trust_cached`] 的 racy 窗口）。**捕获与扫描都写它**：
//! [`SnapshotManager::changed_paths`] 全量扫完即写回 —— 否则运维工具清掉缓存后
//! （`prune_snapshot_trees` 重写树会 `clear_caches`），每次遍历都退化为「逐文件
//! 读内容 + sha256」（该工作区 28 k 文件 / 7.6 GB 实测 6.5 s）。
//!
//! # 分层树（v3）：相同子树只存一份
//!
//! 扁平树每棵都是 `{路径 → hash}` 的全量清单：某会话 151 棵 140 MB，而相邻两棵
//! 只差 1 条路径 —— 重复度极高。v3 把树拆成目录节点：
//!
//! - 节点 `{f: {名 → blob hash}, d: {名 → 子节点 hash}}`，按**内容寻址**存
//!   `{root}/tree-objects/{前2位}/{hash}.json`（gzip）；
//! - 树文件退化成指针 `{workdir?, root, skipped}`；
//! - 用 `BTreeMap` 保证序列化确定性（键序固定 ⇒ 同内容同 hash ⇒ 去重才生效）。
//!
//! 实测（真实会话 10 棵相邻树 / 281,218 条目）：**11.69 MB → 1.09 MB（10.7×）**，
//! 展开后条目数与转换前逐条一致。读取时展开成扁平 map（[`SnapshotManager::read_tree_file`]），
//! diff / restore / GC 标记等消费方零改动。
//!
//! 存量 v1（裸 map）与 v2（带 `workdir`/`skipped`）仍照读，新捕获一律写 v3；
//! 存量由 `tools-ops` 的 `prune_snapshot_trees --to-v3` 迁移。**v3 的 `workdir`
//! 必须是 `Option`**：实测全库抽样 v1 : v2 ≈ 111 : 9，强制要求归属会让九成存量树
//! 迁不动（而空间收益恰恰在那些大树上）。
//!
//! # 对象压缩（磁盘格式决策）
//!
//! 对象库中的字节自 **2026-08-06** 起以 gzip 流存储（`flate2` 默认压缩级别，
//! 写路径 [`SnapshotManager::capture_file`] 压缩）。对象键**不变**，仍为 raw 内容
//! sha256（`hex_sha256`），全局去重语义保持不变。读取时以 gzip 魔数 `0x1f 0x8b`
//! 识别：命中则 `GzDecoder` 解压，否则按 legacy 未压缩对象处理 —— 旧版本快照库
//! 保持可读，混合存储亦可正确恢复。
//!
//! # 排除规则（两道）
//!
//! 1. **内置**：目录名命中 [`DEFAULT_EXCLUDED_DIRS`]（`.git` / `node_modules` /
//!    `target` / `snapshots`）与超过 `[snapshot] max_file_bytes` 的单文件；
//! 2. **git 忽略**：调 `git ls-files --others --ignored --exclude-standard
//!    --directory` 取工作区被忽略清单（见 [`SnapshotManager::git_ignored_paths`]），
//!    由 git 自己解释 `.gitignore` / `.git/info/exclude` / 全局 excludesfile。
//!    非 git 仓库、git 不可用、超时 → 空清单（只有第一道生效，绝不阻断快照）。
//!
//! 第二道是「快照体积」的主开关：实测某会话 9,462 个快照文件里 4,935 个是
//! Playwright 截图、另有 `.vitepress/cache`、`dist-old` 等构建产物——它们全在
//! `.gitignore` 里，而旧实现只认 4 个目录名。忽略清单在**遍历前一次性取回**，
//! 命中目录**整棵剪枝**（不进入子目录），因此同时是遍历成本的优化点。
//!
//! # 回退删除护栏（数据安全）
//!
//! 恢复的第三步是「删除目标树中不存在、但当前工作区存在的文件」——这一步的
//! 前提是「当前工作区扫描结果 − 目标树 = 回退点之后新增的文件」。前提在四种
//! 情况下不成立，旧实现无任何校验，最坏会清空工作区：
//!
//! | 破绽 | 后果 |
//! |------|------|
//! | 快照捕获在 A 目录、回退时绑到 B 目录（ADR-015 允许任意 `with_workdir`） | B 目录**全部**文件被删 |
//! | 目标树为空/损坏但仍能解析（`{}` 是合法 JSON） | 工作区**全部**文件被删 |
//! | 文件在捕获时未纳入（`.gitignore` / 超大 / 读取失败），回退时纳入了 | 该文件被删 |
//! | 排除规则在捕获与回退之间变化（用户改了 `.gitignore`） | 同上 |
//!
//! 因此树文件升到 **v2**（`{workdir, files, skipped}`）记录「捕获时的归属」与
//! 「存在但未纳入的路径」，恢复时由 [`SnapshotManager::deletion_plan`] 判定：
//! 归属不符 / 空树 / 候选命中 `skipped` / 候选数超上限 → **抑制删除**（恢复本身
//! 照做，绝不中止回退）。抑制不丢数据（只是多留文件），因此比「中止回退」更可取，
//! 但必须经 [`RestoreReport`] 一路回报到前端——用户要知道「文件没回退干净」。
//! 旧格式（v1 裸 `{path → hash}`）无归属证据，只保留一道数量上限兜底。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use tokio::fs;

use crate::common::binary::sniff_binary;
use crate::common::error::{Result, TianyanError};
use crate::common::hash::hex_sha256;
use crate::config::{SnapshotConfig, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_TREES_PER_SESSION};

/// racy 判据的安全边际（纳秒）：文件 `mtime` 必须比「上次快照写下 cache 的时刻」
/// **早至少这么多**，才敢信任缓存哈希。
///
/// 为什么需要边际：`mtime` 的语义是「最后一次写入的时刻」，但「写入完成 → metadata
/// 可见」之间可能有延迟（缓存刷盘、网络盘），且不同文件系统的时钟精度不同。取 1 秒，
/// 对齐 Git `index` 的 racy 判据粒度（Git 用秒级 mtime，窗口即「与 index 同秒」）。
/// 偏保守的代价只是「最近 1 秒内改过的文件重算哈希」——快照按轮触发，这个集合通常是空的。
///
/// **历史（为什么替换掉「按文件大小一刀切」）**：此前规则是 `size > 64 KiB` 才信
/// mtime/size，理由是「等长改写 + mtime 撞车会漏检」（WSL/CI 上
/// `test_rollback_restores_files_then_truncates_chain` 曾偶发失败）。但源码仓库里
/// 绝大多数文件都小于 64 KiB，等于**每轮捕获都重读全文重算哈希**：实测 951 文件的热
/// 捕获 445 ms，其中光「对象存在性 stat」就占 109 ms。racy 判据覆盖同一个撞车场景
/// （撞车的文件正好落在边际窗口内，照样重算），且不再把无关的小文件当可疑对象。
const RACY_MARGIN_NS: u128 = 1_000_000_000;

/// 默认排除的目录名（不区分大小写）。
const DEFAULT_EXCLUDED_DIRS: [&str; 4] = [".git", "node_modules", "target", "snapshots"];

/// 单次恢复允许删除的文件数上限（**v2 树**：带 workdir 与 skipped 归属信息）。
///
/// 归属证据齐备时删除按语义就该发生（回退点之后新增的文件），上限只兜住
/// 「未预料的破绽」——例如某路径既不在树里、也不在 `skipped` 里（捕获侧
/// 目录枚举与恢复侧不一致）。取 5000：正常回退（一轮几十个文件、整段回退几百
/// 个）完全不受影响，而「删掉上万文件」必然是异常。
const MAX_DELETIONS_VERIFIED: usize = 5_000;

/// 单次恢复允许删除的文件数上限（**v1 树**：裸 `{path → hash}`，无归属信息）。
///
/// 无证据时只能保守：旧树会把「捕获时未纳入的文件」误判成新增（`.gitignore`
/// 改造后尤其明显），因此上限压到正常回退量级（一轮几十个 + 余量）。超限即
/// 抑制删除——树会在后续每轮捕获中逐步升级为 v2，v1 树是过渡态。
const MAX_DELETIONS_LEGACY: usize = 200;

/// `git ls-files` 采集忽略清单的超时（超时按「无忽略规则」处理）。
///
/// 该调用在每条用户消息前的捕获路径上；大仓库冷启动（git 索引不在页缓存）
/// 可能到秒级，超时后降级为只用内置排除——快照宁可多存几个文件，也不能卡住
/// 消息处理。
const GIT_IGNORE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// git 忽略清单的进程内缓存有效期。
///
/// 一次回退里有三次遍历（`save_redo` 捕获 + `restore_tree` 扫描 + `diff` 可选）
/// 都要同一份清单，每条用户消息前还要再取一次——每次都 spawn git 是纯浪费
/// （实测 tianyan 仓库单次 100–200 ms）。
///
/// 失效**主要靠 [`SnapshotManager::gitignore_stamp`]**（`.gitignore` 未变即复用，
/// 与时间无关）；这里的 TTL 只是兜「git 环境本身变了」的兜底（仓库从无到有、
/// `.git` 被移走、git 升级改写索引）。即便缓存滞后也**不影响正确性**：清单只
/// 决定「哪些路径不进快照」，多存几个文件无害，漏存的由 `skipped` 属主兜底。
const GIT_IGNORE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// 重做数据（`redo/tree-*.json` + `messages-*.json` + 对应缓存）的保留时长。
///
/// 重做（撤销回退）只对**近期**回退有意义——实测（2026-11-12）119 份重做数据里最老
/// 的已 3 个月，全是「回退后没点撤销」的残留：既永久占用空间（53.8 MB），其
/// `redo/tree-*.json` 还让引用对象无法被 GC 回收。7 天足够覆盖「回退 → 想撤销」的
/// 真实间隔，超期后清理是安全的（超期再点撤销本来也不是用户预期）。
const REDO_TTL: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// git 忽略清单缓存条目：`(取回时刻, 清单, .gitignore 指纹)`。
type IgnoreCacheEntry = (std::time::Instant, HashSet<String>, u64);

/// git 忽略清单缓存（`workdir → 条目`），经 `Arc<Mutex<…>>` 在克隆间共享。
type IgnoreCache = Arc<Mutex<HashMap<PathBuf, IgnoreCacheEntry>>>;

/// 工作区快照管理器。
///
/// 同一会话内按消息索引组织快照树；不同会话存储隔离。
#[derive(Debug, Clone)]
pub struct SnapshotManager {
    /// 快照存储根目录（`data_dir/snapshots`）。
    pub(crate) root: PathBuf,
    /// 快照的工作目录根（`[agent] working_directory`）。
    pub(crate) workdir: PathBuf,
    /// 额外排除的相对路径或目录名。
    excludes: Vec<String>,
    /// git 忽略清单缓存（`workdir → (取回时刻, 清单)`），`Arc` 让同一管理器的
    /// 所有 `with_workdir` 克隆共享（会话级工作区不重复 spawn git）。
    ignore_cache: IgnoreCache,
    /// 纳入快照的单文件上限（`[snapshot] max_file_bytes`；默认 2 MiB）。
    ///
    /// 超过它的文件不参与回退（捕获跳过 + 记入 `skipped` 属主，因此回退也不会误删）。
    max_file_bytes: u64,
    /// 每个会话保留的快照树数量上限（`[snapshot] max_trees_per_session`；0 = 不限）。
    max_trees_per_session: usize,
    /// 是否对**每个文件**重算哈希（`[snapshot] strict_hash`；`false` = racy 判据）。
    strict_hash: bool,
}

/// 快照树：`{相对路径 → 内容 sha256}`。
pub type SnapshotTree = HashMap<String, String>;
/// 当前工作区的扫描结果：文件树 + 每个文件的字节数。
///
/// 为什么带 size：轮末的产出物展示（[`SnapshotManager::changed_paths`]）要报文件
/// 大小，而大小在 `walk_current` 的 `stat` 里已经在手上了（racy 判据用它），
/// 顺手记下来不增加任何 IO。`diff` / `restore` 只读 [`Self::tree`]，行为不变。
#[derive(Debug, Default)]
pub(crate) struct CurrentScan {
    /// 相对路径 → 内容哈希。
    pub(crate) tree: SnapshotTree,
    /// 相对路径 → 字节数（`tree` 的子集：只含本次扫到的文件）。
    pub(crate) sizes: HashMap<String, u64>,
    /// 相对路径 → mtime（纳秒；`tree` 的子集）。
    ///
    /// 扫描时已经为 racy 判据取过它，顺手记下来即可把整次扫描原样落盘为
    /// 下一轮的 mtime/size 缓存（见 [`SnapshotManager::persist_scan_cache`]）——
    /// 这是「一次全量感知换此后只 stat」的唯一途径。
    pub(crate) mtimes: HashMap<String, u128>,
}

impl CurrentScan {
    /// 记一个文件（哈希 / 大小 / mtime 同时落，避免三个表各自漏项）。
    fn insert(&mut self, path: String, hash: String, size: u64, mtime_ns: u128) {
        self.sizes.insert(path.clone(), size);
        self.mtimes.insert(path.clone(), mtime_ns);
        self.tree.insert(path, hash);
    }
}

/// 快照树落盘格式（**v2**）：文件树 + 捕获时归属信息。
///
/// 归属信息是回退删除的唯一证据来源（见模块文档「回退删除护栏」）：
/// `workdir` 证明这棵树属于哪个目录，`skipped` 证明哪些路径「当时存在但没
/// 纳入快照」——两者缺一，恢复侧就只能靠数量上限兜底。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct TreeFileV2 {
    /// 捕获时的工作目录（[`SnapshotManager::normalize_workdir`] 的结果）。
    pub(crate) workdir: String,
    /// 文件树：`{相对路径 → 内容 sha256}`。
    pub(crate) files: SnapshotTree,
    /// 捕获时存在但**未纳入快照**的相对路径（内置排除 / git 忽略 / 超大文件 /
    /// 读取失败；目录以其自身路径记录，不展开子项）。
    ///
    /// 排序后落盘（写幂等：同一工作区两次捕获产出逐字相同的 JSON）。
    #[serde(default)]
    pub(crate) skipped: Vec<String>,
}

/// 分层树（**v3**）的目录节点：本层文件 + 子目录。
///
/// 这是「相同子树只存一份」的落点：节点按内容寻址（`tree-objects/{前2}/{hash}.json`），
/// 相邻两棵树只差几处路径时，绝大多数节点字节相同 → 同一 hash → 只存一份。
/// 实测某会话 151 棵扁平树 140 MB，而相邻两棵只差 1 条 —— 分层后只有「根到变更
/// 路径」上那几个节点是新的，其余全部共享。
///
/// 用 `BTreeMap` 而**不是** `HashMap`：序列化必须确定性（键序固定），否则同一内容
/// 会算出不同 hash，去重直接失效。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct DirNode {
    /// 本层文件：`名字 → 内容 sha256`。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) f: BTreeMap<String, String>,
    /// 子目录：`名字 → 节点内容 sha256`。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) d: BTreeMap<String, String>,
}

/// 快照树落盘格式（**v3**）：只存根指针，节点在 `tree-objects/`。
///
/// 树文件从「28 k 条扁平 map」退化成一行指针，读取时按需展开（见
/// [`SnapshotManager::read_tree_file`]）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct TreeFileV3 {
    /// 捕获时的工作目录（同 v2）。
    ///
    /// **可选**：`None` = 该树没有归属信息（v1 迁移而来）。这镜像 v1 的语义
    /// （回退删除只受数量上限约束），因此迁移**不改变任何回退行为**；
    /// 若强制要求 workdir，92.5% 的存量树（实测全库抽样：v1 111 / v2+ 9）
    /// 会被挡在迁移之外——空间优化就只覆盖了个位数百分比。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workdir: Option<String>,
    /// 根目录节点 hash（节点文件：`tree-objects/{前2位}/{hash}.json`）。
    pub(crate) root: String,
    /// 捕获时未纳入快照的路径（同 v2）。
    #[serde(default)]
    pub(crate) skipped: Vec<String>,
}

/// 树文件解析（兼容 v1 裸 map）。
///
/// 变体顺序即匹配优先级：v1 格式是 `{相对路径 → hash}`，v2 是
/// `{workdir, files: {…}, skipped: […]}`——v2 的 `files` 值必须是对象，因此
/// 裸 map（值是字符串）不会误匹配 v2；反过来 `files` 恰好是工作区里的一个
/// 文件名时（值是 hash 字符串），v2 解析失败、正确落到 v1。
#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum TreeFile {
    /// 分层树（v3）：树文件只存根指针。
    V3(TreeFileV3),
    /// 当前格式。
    V2(TreeFileV2),
    /// 0.x 旧格式：裸 `{path → hash}`。
    V1(SnapshotTree),
}

/// 树内容解析结果：v1/v2 内容已在内存，v3 只有指针（展开需要读节点文件）。
enum ParsedTree {
    /// v1 / v2：已完整。
    Flat(LoadedTree),
    /// v3：节点在 `tree-objects/`，按需展开。
    Layered {
        workdir: Option<String>,
        root: String,
        skipped: HashSet<String>,
    },
}

/// 载入的快照树（统一 v1/v2 差异）。
///
/// `workdir` 为 `None` 即 v1 旧格式（无归属信息）——回退删除此时只受上限约束。
pub struct LoadedTree {
    /// 文件树。
    pub files: SnapshotTree,
    /// 捕获时的工作目录；`None` = v1 树（无归属信息）。
    pub workdir: Option<String>,
    /// 捕获时未纳入快照的路径（v1 树为空）。
    pub skipped: HashSet<String>,
}

/// 捕获遍历期的可写上下文：git 忽略清单 + 「存在但未纳入快照」的路径记录。
///
/// 收成一个结构而不是两个参数：`walk_and_capture` 的形参已到 clippy 上限
/// （`too_many_arguments`），且这两项语义上是一体的——它们共同构成「这一轮
/// 遍历的归属证据」，只在捕获侧需要（恢复侧的 `walk_current` 只读 `ignored`）。
struct CaptureScan<'a> {
    /// git 忽略清单（相对路径，目录不展开子项）。
    ignored: &'a HashSet<String>,
    /// 捕获时存在但未纳入快照的路径（内置排除 / git 忽略 / 超大 / 读取失败）。
    skipped: &'a mut HashSet<String>,
    /// 上次快照写下 cache 的时刻（epoch 纳秒）——racy 判据的 T。
    /// `None` = 取不到（或 `strict_hash` 生效）→ 所有文件都重算哈希。
    snapshot_at_ns: Option<u128>,
}
/// 上次快照写下 cache 的时刻（epoch 纳秒）——racy 判据的 T。
///
/// 用 **cache 文件自身的 mtime**，而不是在 cache JSON 里加字段：
/// - 零格式变更：老 cache 文件也有 mtime，升级后立刻可用（不必一次性迁移）；
/// - 语义正好对齐：cache 是原子写落盘的，它的 mtime 就是「这一轮快照写下缓存」的时刻。
///
/// 取不到（文件不存在 / 时钟异常）→ `None` → 调用方全量重算（保守）。
async fn cache_write_time_ns(cache_path: &Path) -> Option<u128> {
    let modified = fs::metadata(cache_path).await.ok()?.modified().ok()?;
    modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
}

/// 能否信任缓存里的哈希（racy timestamp 判据）。
///
/// 前提：「任何写入都会把 mtime 推到写入时刻」。于是：
/// - `mtime` **早于**上次快照写下 cache 的时刻 T（留 [`RACY_MARGIN_NS`] 边际）且
///   size 未变 → 内容自那以后不可能变 → 信任缓存哈希，不读内容；
/// - `mtime` 不早于 T（racy：可能与 cache 写入落在同一时钟刻度内，先后不可分辨）→ 重算；
/// - `mtime == 0`（`modified()` 失败退化）或取不到 T → 重算（保守）。
///
/// 这是 Git `index` 用了二十年的同一套判据，替换历史的「按文件大小一刀切」
/// （见 [`RACY_MARGIN_NS`] 的历史说明）。
fn can_trust_cached(
    prev: &CachedFile,
    size: u64,
    mtime_ns: u128,
    snapshot_at_ns: Option<u128>,
) -> bool {
    // stat 必须完全一致（size 或 mtime 变了就是明确的「脏」）
    if prev.size != size || prev.mtime_ns != mtime_ns {
        return false;
    }
    // 取不到 mtime（`modified()` 失败退化为 0）→ 无法判断，重算
    if mtime_ns == 0 {
        return false;
    }
    // 取不到「上次快照时刻」→ 保守重算
    let Some(snapshot_at_ns) = snapshot_at_ns else {
        return false;
    };
    // 必须**严格早于**快照时刻并留出安全边际；落在边际内 = racy（先后不可分辨）
    mtime_ns + RACY_MARGIN_NS < snapshot_at_ns
}

/// 一个目录条目的静态信息（**一次同步 stat 拿全**）。
///
/// 存在的理由：`tokio::fs` 的每个操作都是一次 `spawn_blocking`（派发到阻塞
/// 线程池 + 回传结果），单次约 50–150 µs。原实现对每个文件分别
/// `file_type().await` + `metadata().await`——949 个文件 ≈ 2,000 次跨线程往返
/// ≈ 200 ms，而遍历是**串行**的（一次只有一个操作在飞），拿不到异步的任何
/// 并发收益，只付了调度成本。
///
/// 顺带一个白拿的好处：同步 `file_type()` 是**纯内存读取**（`read_dir` 已把
/// 目录项的文件属性批量读回），tokio 的异步版本却要为它走一趟线程池。
struct DirEntryStat {
    /// 文件名（不含父路径）。
    name: String,
    /// 完整路径。
    path: PathBuf,
    is_dir: bool,
    is_file: bool,
    /// 文件长度（非普通文件为 0）。
    len: u64,
    /// 修改时间（epoch 纳秒；取不到或非文件为 0）。
    mtime_ns: u128,
}

/// 同步读一个目录的全部条目信息（**在 `spawn_blocking` 里整体跑一次**）。
///
/// 错误语义与原异步版本一致：读目录失败 / 迭代失败 / 取元数据失败 → `Err`。
fn read_dir_stat_sync(dir: &Path) -> std::io::Result<Vec<DirEntryStat>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        // `file_type()` 在同步版里不产生系统调用（`read_dir` 已带属性）
        let file_type = entry.file_type()?;
        let (len, mtime_ns) = if file_type.is_file() {
            // Windows：`DirEntry::metadata()` 直接用 readdir 缓存的 find data
            // （**不产生额外系统调用**）；只有 Unix / 符号链接才需要 symlink_metadata。
            // 这正是「遍历一次就把 len + mtime 全拿到」的依据——若换成
            // `fs::metadata(path)` 则每文件一次 stat（实测约 130 µs/次，被安全软件的
            // 文件过滤驱动放大），全树捕获会慢一个数量级。
            let meta = entry.metadata()?;
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (meta.len(), mtime_ns)
        } else {
            (0, 0)
        };
        out.push(DirEntryStat {
            name: entry.file_name().to_string_lossy().to_string(),
            path: entry.path(),
            is_dir: file_type.is_dir(),
            is_file: file_type.is_file(),
            len,
            mtime_ns,
        });
    }
    Ok(out)
}

/// [`read_dir_stat_sync`] 的异步包装：**一次调度换一整个目录**。
///
/// 遍历的调度粒度就该是「一个目录」，而不是「一个条目的一个属性」。
async fn read_dir_stat(dir: &Path) -> Result<Vec<DirEntryStat>> {
    let path = dir.to_path_buf();
    let label = dir.display().to_string();
    match tokio::task::spawn_blocking(move || read_dir_stat_sync(&path)).await {
        Ok(Ok(entries)) => Ok(entries),
        Ok(Err(e)) => Err(TianyanError::Custom(format!(
            "snapshot: 读取目录失败 {label}: {e}"
        ))),
        // 阻塞任务 panic / 被取消：按目录读取失败处理（不静默跳过整棵子树）
        Err(e) => Err(TianyanError::Custom(format!(
            "snapshot: 目录遍历任务失败 {label}: {e}"
        ))),
    }
}

/// 工作区恢复结果。
///
/// 三个计数分开报：`written` / `deleted` 是真正发生的动作，
/// `deletion_suppressed` 是**被护栏拦下**的删除数（原因见
/// `suppression_reason`）——前端必须能区分「回退了」与「只回退了一部分」。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    /// 写入（恢复）的文件数。
    pub written: usize,
    /// 删除的文件数。
    pub deleted: usize,
    /// 被护栏抑制的删除数。
    pub deletion_suppressed: usize,
    /// 抑制原因（人类可读；`None` = 护栏未触发）。
    pub suppression_reason: Option<String>,
}

impl RestoreReport {
    /// 实际改动的工作区文件数（写入 + 删除）。
    pub fn touched(&self) -> usize {
        self.written + self.deleted
    }
}

/// 删除护栏的判定结果。
struct DeletionPlan<'a> {
    /// 允许删除的相对路径。
    allowed: Vec<&'a String>,
    /// 被抑制的删除数。
    suppressed: usize,
    /// 抑制原因（`None` = 未触发护栏）。
    reason: Option<String>,
}

/// 缓存文件条目（mtime + size 未变时复用 hash,避免全量读取）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct CachedFile {
    /// 修改时间（纳秒时间戳）。
    ///
    /// 精度即正确性上限：毫秒截断下「同一毫秒内改写同长度内容」会被误判未
    /// 变更（CI 实测事故：Linux runner 上 restore 漏检，0.5.12/0.6.0 构建
    /// 均红）。纳秒级下碰撞窗口缩至系统时钟粒度（两次写间隔 ≥ 微秒级），
    /// 实际不可触发。旧缓存 JSON 无此字段 → 解析失败 → 视为无缓存全量重扫
    /// （缓存是纯优化，失效不阻断）。
    mtime_ns: u128,
    /// 文件大小。
    size: u64,
    /// 内容 sha256。
    hash: String,
}

/// 文件缓存表：{相对路径 → 缓存条目}。
pub(crate) type FileCache = HashMap<String, CachedFile>;

/// 垃圾回收统计结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GcStats {
    /// 删除的孤儿对象数。
    pub objects_removed: usize,
    /// 删除的孤儿**分层树节点**数（v3）。
    ///
    /// 与 blob 分开统计：混进 `objects_removed` 会污染它的历史语义（那份计数
    /// 一直是「内容对象」），且 v2 与 v3 树的对比统计会失真。
    pub tree_nodes_removed: usize,
    /// 保留的对象数（`total_objects - objects_removed`）。
    pub objects_retained: usize,
    /// 删除的孤儿重做缓存文件数。
    pub cache_files_removed: usize,
    /// 扫描时的对象总数。
    pub total_objects: usize,
    /// 删除的空会话目录数（既无树文件也无重做数据的残留目录，T1-12）。
    pub session_dirs_removed: usize,
    /// 删除的**过期重做数据**文件数（`tree-*.json` / `messages-*.json` / 对应缓存）。
    ///
    /// 重做数据只在回退后的短期内有意义；用户回退后没点「撤销」就一直留着——
    /// 实测 119 份里最老的已 3 个月（53.8 MB，且其树引用的对象无法回收）。
    pub redo_files_removed: usize,
    /// 删除的**超龄快照树**文件数（每会话只保留最近 `max_trees_per_session` 棵 + 最老一棵）。
    pub tree_files_removed: usize,
}

/// 工作区与快照的差异结果（前端展示 / 模型理解用）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct DiffResult {
    /// 会话 ID。
    pub session_id: String,
    /// 快照键（消息 ID）。
    pub key: String,
    /// 文件级差异（按路径排序）。
    pub files: Vec<FileDiff>,
}

/// 单个文件的差异。
#[derive(Debug, Clone, serde::Serialize)]
pub struct FileDiff {
    /// 相对路径。
    pub path: String,
    /// 差异状态：`added` | `removed` | `modified` | `binary`。
    pub status: String,
    /// 变更块（added/removed/binary 为空）。
    pub hunks: Vec<Hunk>,
    /// unified diff 文本（binary 为空）。
    pub unified: String,
    /// 旧内容行数（added 为 0）。
    pub old_lines: usize,
    /// 新内容行数（removed 为 0）。
    pub new_lines: usize,
}

/// 变更块坐标（1 起始）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Hunk {
    /// 旧内容起始行（1 起始）。
    pub old_start: usize,
    /// 旧内容行数。
    pub old_len: usize,
    /// 新内容起始行（1 起始）。
    pub new_start: usize,
    /// 新内容行数。
    pub new_len: usize,
}
/// 轮末产出物的单路径变更：只报状态与大小，不带 diff 内容。
///
/// 与 [`FileDiff`] 的区别是**不算 hunk、不读文件内容**。轮末每轮都会调一次这条
/// 路径，因此它只做 `stat` + 哈希比较（racy 缓存命中时不读内容），把「列出改了
/// 哪些文件」和「给出 diff 内容」拆成两个成本档位。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChangedPath {
    /// 相对工作区路径。
    pub path: String,
    /// 变更状态：`added` | `modified` | `removed`。
    pub status: String,
    /// 变更后的字节数（`removed` 为 0）。
    pub size: u64,
}

/// 遍历当前工作区的**只读**上下文（`walk_current` 的输入集合）。
///
/// 收成结构而不是继续加形参：这四项语义上是一体的（「拿什么依据判断未变更」），
/// 而且是 clippy `too_many_arguments` 的边界。
struct WalkContext<'a> {
    /// 上一次捕获写下的 mtime/size 缓存（`None` = 全量读内容重算哈希）。
    prev_cache: Option<&'a FileCache>,
    /// git 忽略清单（相对路径，目录不展开子项）。
    ignored: &'a HashSet<String>,
    /// racy 判据的时刻 T（cache 写入时刻）。
    snapshot_at_ns: Option<u128>,
    /// 是否逐文件校验「对象仍存在」。
    ///
    /// `true`：捕获 / 恢复 / diff 路径 —— 那里「对象已回收却复用 hash」会让恢复
    /// 误判「未变更」而不写回内容，或让 diff 读对象失败。
    /// `false`：`changed_paths` 的比对路径 —— 产物只有 path/status/size，hash
    /// 比较纯内存、不读对象；这一档省掉 28 k 次额外 stat（实测占该路耗时的一半）。
    verify_objects: bool,
}

impl SnapshotManager {
    /// 创建快照管理器。
    ///
    /// # Arguments
    /// - `root`: 快照存储根目录
    /// - `workdir`: 被快照的工作目录
    pub fn new(root: PathBuf, workdir: PathBuf) -> Self {
        Self {
            root,
            workdir,
            excludes: Vec::new(),
            ignore_cache: Arc::new(Mutex::new(HashMap::new())),
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_trees_per_session: DEFAULT_MAX_TREES_PER_SESSION,
            strict_hash: false,
        }
    }

    /// 快照存储根目录。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 工作目录。
    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// 返回绑定到指定工作目录的实例（root/excludes 共享，workdir 替换）。
    ///
    /// 会话级工作区支持：同一管理器按会话工作目录克隆出实例，快照树与对象
    /// 库仍按 session_id 组织（内容寻址对象全局去重，跨工作目录共享）。
    pub fn with_workdir(&self, workdir: PathBuf) -> Self {
        Self {
            root: self.root.clone(),
            workdir,
            excludes: self.excludes.clone(),
            ignore_cache: Arc::clone(&self.ignore_cache),
            max_file_bytes: self.max_file_bytes,
            max_trees_per_session: self.max_trees_per_session,
            strict_hash: self.strict_hash,
        }
    }

    /// 应用 `[snapshot]` 配置（单文件上限 + 额外排除）。
    ///
    /// 由装配处（`server::state::build_snapshot_manager`）调用；**不调用时**用
    /// [`DEFAULT_MAX_FILE_BYTES`] 与空排除集，与改造前的硬编码行为逐字一致
    /// （测试与独立构建因此不受影响）。
    pub fn with_snapshot_config(mut self, config: &SnapshotConfig) -> Self {
        self.max_file_bytes = config.effective_max_file_bytes();
        self.excludes = config.excludes.clone();
        self.max_trees_per_session = config.max_trees_per_session;
        self.strict_hash = config.strict_hash;
        self
    }

    /// racy 判据的 T：上次快照写下 `latest.cache.json` 的时刻。
    ///
    /// `strict_hash` 生效时返回 `None`（调用方据此全量重算）。
    ///
    /// **必须在本次写入 cache 之前调用**——之后读到的是本轮的时刻（判据会自我失效）。
    async fn snapshot_at_for(&self, session_id: &str) -> Option<u128> {
        if self.strict_hash {
            return None;
        }
        cache_write_time_ns(&self.latest_cache_path(session_id)).await
    }

    /// 捕获工作区状态为快照（消息处理前调用）。
    ///
    /// 遍历工作目录生成 `{path → sha256}` 树并持久化；内容寻址对象缺失时复制原文。
    /// 已存在对象（内容未变）不重复复制。
    ///
    /// `anchor_message_id` 是快照的**键**（`trees/{key}.json`）：取本次处理的用户
    /// 消息 ID——回退时按消息 ID 定位该消息处理**前**的工作区状态。用消息 ID
    /// 而非数字位置，是因为位置会因删除/回退重排（`store.rewrite` 重编号），
    /// 而消息 ID 稳定（与 `redo/` 同一取舍，见 `redo.rs` 的设计说明）。
    pub async fn capture(&self, session_id: &str, anchor_message_id: &str) -> Result<()> {
        self.validate_session_id(session_id)?;
        if !self.workdir.exists() {
            return Ok(());
        }

        // 目录按键后缀选（轮末树 → `after/`，回退锚点 → `trees/`），见 [`Self::tree_path`]
        let tree_path = self.tree_path(session_id, anchor_message_id);
        if let Some(parent) = tree_path.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|e| TianyanError::Custom(format!("snapshot: 创建快照树目录失败: {e}")))?;
        }
        // 缓存复用：单一 latest 指针（键不再是递增编号，无法靠"上一号"定位上一轮
        // 缓存）。放在 trees/ 之外，避免 GC 的树收集把它当作快照树解析。
        let cache_path = self.latest_cache_path(session_id);
        let prev_cache = self.load_cache(&cache_path).await?;
        // racy 判据的 T：**必须在写本轮 cache 之前**取（见 `snapshot_at_for`）
        let prev_cache_at_ns = self.snapshot_at_for(session_id).await;

        // 捕获只要落盘结果（树本体由路径侧按需读取），这里忽略返回值
        self.capture_tree_to(
            &self.workdir,
            &tree_path,
            &cache_path,
            prev_cache.as_ref(),
            prev_cache_at_ns,
        )
        .await
        .map(|_| ())
    }

    /// 恢复到指定消息 ID 的快照（回退调用）。
    ///
    /// 增量恢复：对比当前工作区与目标树，恢复内容差异的文件、删除目标树中不存在的文件。
    /// 删除受护栏约束（[`Self::deletion_plan`]），结果见 [`RestoreReport`]。
    pub async fn restore(
        &self,
        session_id: &str,
        anchor_message_id: &str,
    ) -> Result<RestoreReport> {
        self.restore_with_current(session_id, anchor_message_id, None)
            .await
    }

    /// 同上，但可**复用**调用方刚算出的「当前工作区树」（回退路径的性能优化）。
    ///
    /// `current` 来自 `save_redo` 的捕获结果——它和本函数内部 `walk_current` 得到的
    /// 映射完全等价（同工作区、同排除规则、同 mtime 缓存），省掉一次全树扫描
    /// （实测 949 文件的工作区省 417 ms，约占回退服务端耗时的一半）。
    pub(crate) async fn restore_with_current(
        &self,
        session_id: &str,
        anchor_message_id: &str,
        current: Option<SnapshotTree>,
    ) -> Result<RestoreReport> {
        self.validate_session_id(session_id)?;

        let tree = self.load_tree(session_id, anchor_message_id).await?;
        // 增量：复用 latest 缓存短路未变更文件（缓存缺失/损坏 → 全量，不阻断）
        let prev_cache = self
            .load_cache(&self.latest_cache_path(session_id))
            .await
            .unwrap_or(None);
        let snapshot_at_ns = self.snapshot_at_for(session_id).await;
        self.restore_tree_with_current(
            &tree,
            &self.workdir,
            prev_cache.as_ref(),
            current,
            snapshot_at_ns,
        )
        .await
    }

    /// 对比当前工作区与 `(session_id, key)` 快照，返回结构化差异（前端展示 / 模型理解用）。
    ///
    /// 快照树中的文件按内容哈希比较：哈希相同 → 跳过（unchanged）；工作区缺失 → `removed`；
    /// 内容不同 → 读取双方字节，二进制（NUL 字节或控制字符占比 >30%）→ `binary`，
    /// 否则生成 hunks + unified diff → `modified`。当前工作区新增文件 → `added`。
    /// 结果按路径排序，输出确定。
    pub async fn diff(&self, session_id: &str, key: &str) -> Result<DiffResult> {
        self.validate_session_id(session_id)?;
        let tree = self.load_tree(session_id, key).await?;

        let mut current = CurrentScan::default();
        if self.workdir.exists() {
            let ignored = self.git_ignored_paths(&self.workdir).await;
            // 复用 latest 缓存（mtime/size 短路）：大工作区的 diff 从「全量读 + 哈希」
            // 降到「只 stat」。两种失效情形都已兜住——对象被回收时 `walk_current`
            // 不复用（见其缓存分支）；缓存陈旧最多多算几次哈希。
            let prev_cache = self
                .load_cache(&self.latest_cache_path(session_id))
                .await
                .unwrap_or(None);
            let snapshot_at_ns = self.snapshot_at_for(session_id).await;
            self.walk_current(
                &self.workdir,
                "",
                &mut current,
                &WalkContext {
                    prev_cache: prev_cache.as_ref(),
                    ignored: &ignored,
                    snapshot_at_ns,
                    verify_objects: true,
                },
            )
            .await?;
        }

        let mut files: Vec<FileDiff> = Vec::new();

        // 1. 快照树侧：removed / binary / modified（unchanged 跳过）
        for (path, tree_hash) in &tree.files {
            let work_path = self.workdir.join(path);
            match current.tree.get(path) {
                Some(cur_hash) if cur_hash == tree_hash => continue,
                _ => {
                    let meta = match fs::metadata(&work_path).await {
                        Ok(m) => m,
                        Err(_) => {
                            // 工作区缺失 → removed（行数取自对象内容）
                            let old_lines = self.object_line_count(tree_hash).await;
                            files.push(FileDiff {
                                path: path.clone(),
                                status: "removed".to_string(),
                                hunks: Vec::new(),
                                unified: String::new(),
                                old_lines,
                                new_lines: 0,
                            });
                            continue;
                        }
                    };
                    if meta.len() > self.max_file_bytes {
                        files.push(binary_diff(path));
                        continue;
                    }
                    let current_bytes = match fs::read(&work_path).await {
                        Ok(b) => b,
                        Err(e) => {
                            tracing::warn!(path = %path, error = %e, "snapshot: diff 跳过无法读取的文件");
                            continue;
                        }
                    };
                    let object_bytes = match fs::read(self.object_path(tree_hash)).await {
                        Ok(b) => b,
                        Err(e) => {
                            tracing::warn!(path = %path, error = %e, "snapshot: diff 读取快照对象失败");
                            continue;
                        }
                    };
                    let old_bytes = match read_object_bytes(&object_bytes) {
                        Ok(b) => b,
                        Err(e) => {
                            tracing::warn!(path = %path, error = %e, "snapshot: diff 解压快照对象失败");
                            continue;
                        }
                    };
                    if sniff_binary(&current_bytes) || sniff_binary(&old_bytes) {
                        files.push(binary_diff(path));
                        continue;
                    }
                    let old_text = String::from_utf8_lossy(&old_bytes).into_owned();
                    let new_text = String::from_utf8_lossy(&current_bytes).into_owned();
                    let text_diff =
                        similar::TextDiff::from_lines(old_text.as_str(), new_text.as_str());
                    files.push(FileDiff {
                        path: path.clone(),
                        status: "modified".to_string(),
                        hunks: build_hunks(text_diff.ops()),
                        unified: text_diff
                            .unified_diff()
                            .header("snapshot", "current")
                            .to_string(),
                        old_lines: old_text.lines().count(),
                        new_lines: new_text.lines().count(),
                    });
                }
            }
        }

        // 2. 当前工作区侧：added（二进制 → binary）
        for path in current.tree.keys() {
            if tree.files.contains_key(path) {
                continue;
            }
            let work_path = self.workdir.join(path);
            let bytes = match fs::read(&work_path).await {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(path = %path, error = %e, "snapshot: diff 跳过无法读取的文件");
                    continue;
                }
            };
            if sniff_binary(&bytes) {
                files.push(binary_diff(path));
            } else {
                files.push(FileDiff {
                    path: path.clone(),
                    status: "added".to_string(),
                    hunks: Vec::new(),
                    unified: String::new(),
                    old_lines: 0,
                    new_lines: String::from_utf8_lossy(&bytes).lines().count(),
                });
            }
        }

        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(DiffResult {
            session_id: session_id.to_string(),
            key: key.to_string(),
            files,
        })
    }

    /// 列出「快照 `key` 之后」当前工作区的净变更（轮末产出物口径）。
    ///
    /// 口径是**净变化**：同一轮里先新建再改同一文件只报一条 `modified`（大小取
    /// 最终值）；用户手动改的文件与工具改的文件同等对待（快照只看工作区状态，
    /// 不区分写入者）。读取不进快照，因此读取过的文件自然不会出现。
    ///
    /// 捕获时被跳过的路径（超大文件 / `.gitignore` / 内置排除）两侧都不在树里，
    /// 不会误报成 `added` 或 `removed`。
    ///
    /// # Errors
    /// * 会话 ID 非法、树缺失（已被 GC）或工作区遍历失败时返回 `TianyanError`。
    pub async fn changed_paths(&self, session_id: &str, key: &str) -> Result<Vec<ChangedPath>> {
        self.validate_session_id(session_id)?;
        // 本次扫描的开始时刻：写回缓存前用它判断「缓存是否已被更新的扫描覆盖」。
        let scan_started_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tree = self.load_tree(session_id, key).await?;
        let mut scan = CurrentScan::default();
        if self.workdir.exists() {
            let ignored = self.git_ignored_paths(&self.workdir).await;
            // 复用 latest 缓存（mtime/size 短路）：只 stat，不读内容。
            let prev_cache = self
                .load_cache(&self.latest_cache_path(session_id))
                .await
                .unwrap_or(None);
            let snapshot_at_ns = self.snapshot_at_for(session_id).await;
            self.walk_current(
                &self.workdir,
                "",
                &mut scan,
                &WalkContext {
                    prev_cache: prev_cache.as_ref(),
                    ignored: &ignored,
                    snapshot_at_ns,
                    // 只做「树 vs 当前工作区」比对：不产生新树，也不读对象内容，
                    // 因此不必逐文件校验对象存在性。
                    verify_objects: false,
                },
            )
            .await?;
        }

        let mut out: Vec<ChangedPath> = Vec::new();
        for (path, old_hash) in &tree.files {
            match scan.tree.get(path) {
                Some(new_hash) if new_hash == old_hash => {}
                Some(_) => out.push(ChangedPath {
                    path: path.clone(),
                    status: "modified".to_string(),
                    size: scan.sizes.get(path).copied().unwrap_or(0),
                }),
                None => out.push(ChangedPath {
                    path: path.clone(),
                    status: "removed".to_string(),
                    size: 0,
                }),
            }
        }
        for (path, size) in &scan.sizes {
            if !tree.files.contains_key(path) {
                out.push(ChangedPath {
                    path: path.clone(),
                    status: "added".to_string(),
                    size: *size,
                });
            }
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        // 扫描结果写回 mtime/size 缓存（Git `status` 刷新 `.git/index` 同款）：
        // 本次是全量感知，(mtime, size, hash) 正是下一轮短路所需的全部依据。
        // 缓存缺失（被运维工具清掉 / 该会话首次扫描）时，这一步把「下次还要全读
        // 内容」补成「下次只 stat」——打开会话的 6.5 s 由此降为秒级。
        self.persist_scan_cache(session_id, &scan, scan_started_ns)
            .await;
        Ok(out)
    }

    /// 把一次「当前工作区扫描」的结果落盘为 mtime/size 缓存（覆盖写）。
    ///
    /// 与 [`Self::capture`] 写的是同一种事实（`{path → (mtime_ns, size, hash)}`）：
    /// 扫描侧本来就算出了这三项，不落盘就等于让下一次遍历从零再读一遍 7.6 GB。
    /// 语义对齐 Git 的 `index`（覆盖写、纯优化、可随时丢弃）。
    ///
    /// `started_ns` 是本次扫描的起点：若缓存文件的 mtime 比它还新，说明期间有
    /// 另一次捕获写过更新的快照，本次结果可能偏旧——直接跳过，让新缓存留着。
    async fn persist_scan_cache(&self, session_id: &str, scan: &CurrentScan, started_ns: u128) {
        if scan.mtimes.is_empty() {
            return;
        }
        let cache_path = self.latest_cache_path(session_id);
        if let Some(written_ns) = cache_write_time_ns(&cache_path).await {
            if written_ns > started_ns {
                return;
            }
        }
        let mut cache: FileCache = HashMap::with_capacity(scan.tree.len());
        for (path, hash) in &scan.tree {
            let (Some(size), Some(mtime_ns)) = (scan.sizes.get(path), scan.mtimes.get(path)) else {
                continue;
            };
            cache.insert(
                path.clone(),
                CachedFile {
                    mtime_ns: *mtime_ns,
                    size: *size,
                    hash: hash.clone(),
                },
            );
        }
        let Ok(json) = serde_json::to_string(&cache) else {
            return;
        };
        if let Err(e) = write_atomic(&cache_path, &json).await {
            // 缓存是纯优化：写失败只降级，不影响本次结果。
            tracing::debug!(error = %e, "snapshot: 写回 mtime/size 缓存失败（忽略）");
        }
    }

    /// 比较两棵快照树，列出 `b` 相对 `a` 的净变更（历史轮产出物口径）。
    ///
    /// 为什么不能复用 [`Self::changed_paths`]：那是「树 vs 当前工作区」，只对**最近
    /// 一轮**成立。历史轮次要比的是「本轮开始树 vs 下一轮开始树」，两边都在磁盘上，
    /// 读两棵 JSON 即可，也不会把后续轮次的改动算进来。
    ///
    /// 树里只有哈希（[`SnapshotTree`]），没有大小，故历史轮次的 `size` 恒为 0：
    /// 展示层据此省略大小，状态与路径不受影响。
    ///
    /// # Errors
    /// * 会话 ID 非法，或任一方的树缺失（已被 GC）时返回 `TianyanError`。
    pub async fn diff_trees(
        &self,
        session_id: &str,
        key_a: &str,
        key_b: &str,
    ) -> Result<Vec<ChangedPath>> {
        self.validate_session_id(session_id)?;
        let a = self.load_tree(session_id, key_a).await?;
        let b = self.load_tree(session_id, key_b).await?;

        let mut out: Vec<ChangedPath> = Vec::new();
        for (path, hash_a) in &a.files {
            match b.files.get(path) {
                Some(hash_b) if hash_b == hash_a => {}
                Some(_) => out.push(ChangedPath {
                    path: path.clone(),
                    status: "modified".to_string(),
                    size: 0,
                }),
                None => out.push(ChangedPath {
                    path: path.clone(),
                    status: "removed".to_string(),
                    size: 0,
                }),
            }
        }
        for path in b.files.keys() {
            if !a.files.contains_key(path) {
                out.push(ChangedPath {
                    path: path.clone(),
                    status: "added".to_string(),
                    size: 0,
                });
            }
        }
        out.sort_by(|x, y| x.path.cmp(&y.path));
        Ok(out)
    }

    /// 删除指定会话的全部快照数据（删会话时调用，T1-12）。
    ///
    /// 删除 `{root}/{session_id}/`（`trees/` + `redo/` + `latest.cache.json`）。
    /// **对象库不在此删**：`objects/` 为内容寻址、跨会话全局共享——移除引用
    /// 后，孤儿对象由 [`Self::gc`] 标记-清扫回收。
    ///
    /// 幂等：目录不存在（从未产生快照 / 已清理）返回成功。
    ///
    /// # Errors
    /// * 会话 ID 非法或目录删除失败时返回 TianyanError（调用方决定是否阻断）。
    pub async fn remove_session(&self, session_id: &str) -> Result<()> {
        self.validate_session_id(session_id)?;
        let dir = self.root.join(session_id);
        if !dir.exists() {
            return Ok(());
        }
        fs::remove_dir_all(&dir).await.map_err(|e| {
            TianyanError::Custom(format!("snapshot: 清理会话快照失败（{session_id}）: {e}"))
        })?;
        tracing::info!(session = %session_id, "已清理会话快照数据（trees/redo/缓存）");
        Ok(())
    }

    /// 垃圾回收：删除所有会话不再引用的对象、孤儿重做缓存与**过期重做数据**。
    ///
    /// 标记阶段收集所有会话 `trees/{index}.json` 与 `redo/tree-{index}.json`
    /// 引用的对象哈希（对象库为内容寻址、跨会话全局共享，任一引用即保留）；
    /// 清扫阶段删除 `objects/` 中未被引用的对象并清理空子目录；
    /// 另删除 `redo/` 下缺少对应 `tree-{index}.json` 的孤儿缓存文件
    /// （`load_redo` 遗留的历史泄漏）。`trees/` 下的缓存文件不受影响。
    ///
    /// 过期重做数据按 [`REDO_TTL`] 清理（在标记**之前**做，这样它们引用的对象
    /// 本轮就不可达、同轮即回收）。
    pub async fn gc(&self) -> Result<GcStats> {
        self.gc_with_redo_ttl(REDO_TTL).await
    }

    /// 同上，但显式指定重做数据的保留时长（单测用；生产入口固定 [`REDO_TTL`]）。
    pub(crate) async fn gc_with_redo_ttl(&self, redo_ttl: std::time::Duration) -> Result<GcStats> {
        // 全新数据目录（尚无任何快照）时 root 不存在：无垃圾可清，空操作成功。
        // 否则 scheduler 的 snapshot_gc 任务在首次快照前持续报错（os error 3）。
        if !self.root.is_dir() {
            return Ok(GcStats {
                objects_removed: 0,
                tree_nodes_removed: 0,
                objects_retained: 0,
                cache_files_removed: 0,
                total_objects: 0,
                session_dirs_removed: 0,
                redo_files_removed: 0,
                tree_files_removed: 0,
            });
        }

        // ── 标记阶段：收集可达对象哈希 ────────────────────────────
        let mut reachable: HashSet<String> = HashSet::new();
        // 分层树（v3）的目录节点引用：与 blob 分开记，因为清扫目录不同
        // （`objects/` vs `tree-objects/`），混成一个集合会让两类哈希互相「保活」。
        let mut node_reachable: HashSet<String> = HashSet::new();
        let mut session_dirs: Vec<PathBuf> = Vec::new();

        let mut root_entries = fs::read_dir(&self.root)
            .await
            .map_err(|e| TianyanError::Custom(format!("snapshot: 读取快照根目录失败: {e}")))?;
        while let Some(entry) = root_entries
            .next_entry()
            .await
            .map_err(|e| TianyanError::Custom(format!("snapshot: 遍历快照根目录失败: {e}")))?
        {
            let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
            let name = entry.file_name().to_string_lossy().to_string();
            // `objects/` 与 `tree-objects/` 是**全局共享**的内容库，不是会话目录：
            // 漏排除会让「空会话目录清理」把它们整个 `remove_dir_all` —— 表现是
            // 一轮 GC 之后所有 v3 树都读不动（节点没了，而 `tree_nodes_removed`
            // 还是 0，因为那是另一条路径删的）。
            if is_dir && name != "objects" && name != TREE_OBJECTS_DIR {
                session_dirs.push(entry.path());
            }
        }

        // ── 过期重做数据清理（TTL）────────────────────────────────
        // 必须在**标记之前**：删掉超期的 `redo/tree-*.json` 后，它们引用的对象
        // 本轮就不再可达 → 同轮清扫即回收（否则要等下一轮、且要先算成"活对象"）。
        let redo_files_removed = purge_expired_redo(&session_dirs, redo_ttl).await;

        // ── 超龄快照树清理（每会话保留上限）──────────────────────
        // 同样放在标记之前：删掉的树引用的对象本轮即可回收。
        let tree_files_removed = prune_old_trees(&session_dirs, self.max_trees_per_session).await;

        let mut scan_ok = true;
        for session_dir in &session_dirs {
            let trees_dir = session_dir.join("trees");
            if trees_dir.is_dir()
                && !collect_tree_hashes(&trees_dir, "", &mut reachable, &mut node_reachable).await
            {
                scan_ok = false;
            }
            // 轮末树（产出物口径）与回退锚点分目录存放，标记阶段必须一并扫描：
            // 漏掉会让它们引用的对象被判为孤儿回收，随后读树报「对象缺失」。
            let after_dir = session_dir.join("after");
            if after_dir.is_dir()
                && !collect_tree_hashes(&after_dir, "", &mut reachable, &mut node_reachable).await
            {
                scan_ok = false;
            }
            let redo_dir = session_dir.join("redo");
            if redo_dir.is_dir()
                && !collect_tree_hashes(&redo_dir, "tree-", &mut reachable, &mut node_reachable)
                    .await
            {
                scan_ok = false;
            }
        }
        if !scan_ok {
            // 损坏/不可读树文件的引用无法收集，照常清扫会把活对象判为孤儿删除
            // （数据丢失）——安全优先：本轮不做任何删除，待树文件修复后下轮再清。
            tracing::warn!("snapshot: 存在无法解析/读取的树文件，跳过本轮 GC 清扫（防误删活对象）");
            return Ok(GcStats {
                objects_removed: 0,
                tree_nodes_removed: 0,
                objects_retained: 0,
                cache_files_removed: 0,
                total_objects: 0,
                session_dirs_removed: 0,
                // 过期重做数据与超龄树的清理发生在标记之前，已真实删掉的文件照实报
                redo_files_removed,
                tree_files_removed,
            });
        }

        // ── 清扫阶段：删除不可达对象并清理空子目录 ──────────────────
        let mut objects_removed = 0usize;
        let mut total_objects = 0usize;
        // 分层树节点（v3）：与 blob 同为内容寻址对象，但目录/后缀不同，单独清扫与
        // 单独计数（`tree_nodes_removed`）——混进 `objects_removed` 会让既有口径
        // （「内容对象」）失真。
        let mut tree_nodes_removed = 0usize;
        let tree_objects_dir = self.root.join(TREE_OBJECTS_DIR);
        if tree_objects_dir.is_dir() {
            let (removed, _total) =
                sweep_hash_dir(&tree_objects_dir, ".json", &node_reachable).await;
            tree_nodes_removed += removed;
        }
        let objects_dir = self.root.join("objects");
        if objects_dir.is_dir() {
            let mut dir_entries = fs::read_dir(&objects_dir)
                .await
                .map_err(|e| TianyanError::Custom(format!("snapshot: 读取对象目录失败: {e}")))?;
            while let Some(dir_entry) = dir_entries
                .next_entry()
                .await
                .map_err(|e| TianyanError::Custom(format!("snapshot: 遍历对象目录失败: {e}")))?
            {
                if !dir_entry
                    .file_type()
                    .await
                    .map(|t| t.is_dir())
                    .unwrap_or(false)
                {
                    continue;
                }
                let dir_path = dir_entry.path();
                let mut file_entries = fs::read_dir(&dir_path).await.map_err(|e| {
                    TianyanError::Custom(format!("snapshot: 读取对象子目录失败: {e}"))
                })?;
                while let Some(file_entry) = file_entries.next_entry().await.map_err(|e| {
                    TianyanError::Custom(format!("snapshot: 遍历对象子目录失败: {e}"))
                })? {
                    let fname = file_entry.file_name().to_string_lossy().into_owned();
                    if !fname.ends_with(".bin") {
                        continue;
                    }
                    total_objects += 1;
                    let hash = fname.trim_end_matches(".bin").to_string();
                    if !reachable.contains(&hash) {
                        match fs::remove_file(file_entry.path()).await {
                            Ok(()) => objects_removed += 1,
                            Err(e) => tracing::warn!(
                                error = %e, hash = %hash,
                                "snapshot: GC 删除孤儿对象失败"
                            ),
                        }
                    }
                }
                // 子目录已空则移除（非空时 remove_dir 失败属预期,不视为错误）
                if let Err(e) = fs::remove_dir(&dir_path).await {
                    tracing::debug!(error = %e, ?dir_path, "snapshot: GC 清理对象子目录失败");
                }
            }
        }

        // ── 孤儿重做缓存清理 ─────────────────────────────────────
        let mut cache_files_removed = 0usize;
        for session_dir in &session_dirs {
            let redo_dir = session_dir.join("redo");
            if !redo_dir.is_dir() {
                continue;
            }
            let mut entries = fs::read_dir(&redo_dir)
                .await
                .map_err(|e| TianyanError::Custom(format!("snapshot: 读取重做目录失败: {e}")))?;
            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| TianyanError::Custom(format!("snapshot: 遍历重做目录失败: {e}")))?
            {
                let fname = entry.file_name().to_string_lossy().into_owned();
                // 匹配 tree-{index}.cache.json 且无对应 tree-{index}.json → 孤儿
                let Some(index_part) = fname.strip_suffix(".cache.json") else {
                    continue;
                };
                let Some(index) = index_part.strip_prefix("tree-") else {
                    continue;
                };
                if index.is_empty() {
                    continue;
                }
                if !redo_dir.join(format!("{index_part}.json")).exists() {
                    match fs::remove_file(entry.path()).await {
                        Ok(()) => cache_files_removed += 1,
                        Err(e) => tracing::warn!(
                            error = %e, path = %fname,
                            "snapshot: GC 删除孤儿重做缓存失败"
                        ),
                    }
                }
            }
        }

        // ── 空会话目录清理（T1-12 卫生）──────────────────────────
        // 既无树文件也无重做数据的会话目录不再引用任何对象 → 直接移除
        // （会话已删但目录残留、capture 失败留下的空壳）。
        let mut session_dirs_removed = 0usize;
        for session_dir in &session_dirs {
            let has_trees = has_json_file(&session_dir.join("trees")).await;
            let has_after = has_json_file(&session_dir.join("after")).await;
            let has_redo = has_json_file(&session_dir.join("redo")).await;
            if has_trees || has_after || has_redo {
                continue;
            }
            match fs::remove_dir_all(session_dir).await {
                Ok(()) => session_dirs_removed += 1,
                Err(e) => tracing::debug!(
                    error = %e, ?session_dir, "snapshot: GC 清理空会话目录失败"
                ),
            }
        }

        Ok(GcStats {
            objects_removed,
            tree_nodes_removed,
            objects_retained: total_objects.saturating_sub(objects_removed),
            cache_files_removed,
            total_objects,
            session_dirs_removed,
            redo_files_removed,
            tree_files_removed,
        })
    }

    // ─── 内部实现 ─────────────────────────────────────────────

    /// 捕获工作区到指定树文件（核心逻辑,供 capture / save_redo 复用）。
    ///
    /// 传入上一轮缓存时,仅对 mtime/size 变化的文件重新读取并哈希。
    ///
    /// 落盘为 v2 格式（`{workdir, files, skipped}`）：`workdir` 与 `skipped`
    /// 是恢复侧删除护栏的证据来源，因此**必须**在这里一并采集（见模块文档
    /// 「回退删除护栏」）。
    pub(crate) async fn capture_tree_to(
        &self,
        workdir: &Path,
        tree_path: &Path,
        cache_path: &Path,
        prev_cache: Option<&FileCache>,
        prev_cache_at_ns: Option<u128>,
    ) -> Result<SnapshotTree> {
        let mut tree: SnapshotTree = HashMap::new();
        let mut cache: FileCache = HashMap::new();
        let mut skipped: HashSet<String> = HashSet::new();
        let ignored = self.git_ignored_paths(workdir).await;
        let mut scan = CaptureScan {
            ignored: &ignored,
            skipped: &mut skipped,
            snapshot_at_ns: prev_cache_at_ns,
        };
        self.walk_and_capture(workdir, "", &mut tree, &mut cache, prev_cache, &mut scan)
            .await?;

        let files_len = tree.len();
        let skipped_len = skipped.len();
        let loaded = LoadedTree {
            files: tree,
            workdir: Some(Self::normalize_workdir(workdir).await),
            skipped,
        };
        // v3：树文件只存根指针，节点落 `tree-objects/`（同内容跨树、跨会话共享）
        write_tree_v3(tree_path, &self.root.join(TREE_OBJECTS_DIR), &loaded).await?;

        // 写入本轮缓存,供下一轮复用
        let cache_json = serde_json::to_string(&cache)
            .map_err(|e| TianyanError::Custom(format!("snapshot: 序列化缓存失败: {e}")))?;
        write_atomic(cache_path, &cache_json).await?;

        tracing::debug!(files = files_len, skipped = skipped_len, "已捕获工作区快照");
        // 返回捕获的树：回退路径（`save_redo`）刚刚扫过一遍工作区，`restore` 的
        // 「当前状态」与它**完全等价**（同工作区、同排除规则、同 cache），
        // 直接复用可省掉一次全树扫描（实测 949 文件省 417 ms）。
        Ok(loaded.files)
    }

    /// 读取任意树文件（`trees/*.json` / `after/*.json` / `redo/tree-*.json`），
    /// **v1 / v2 / v3 全兼容**。
    ///
    /// **运维工具的读取入口**（`tools-ops` 重写存量树）：解析只有
    /// [`parse_tree_content`] 一处实现，工具不另写一份。
    ///
    /// v3 是分层树（树文件只存根指针）：这里负责把节点展开成扁平
    /// `{path → hash}`，让 diff / restore / GC 标记等消费方不必各写一遍遍历。
    /// 快照根由树文件路径反推（`{root}/{session}/{trees|after|redo}/{key}.json`）。
    ///
    /// 内容可能是 **gzip 压缩**的（[`Self::write_tree_file`] 对 ≥ 4 KB 的树压缩），
    /// 也可能是明文（旧树 / 小树）——按 [`GZIP_MAGIC`] 魔数识别，与对象库同一套口径。
    pub async fn read_tree_file(path: &Path) -> Result<LoadedTree> {
        let raw = fs::read(path).await.map_err(|e| {
            TianyanError::Custom(format!("snapshot: 读取树文件失败 {}: {e}", path.display()))
        })?;
        let bytes = read_object_bytes(&raw)?;
        let content = String::from_utf8(bytes).map_err(|e| {
            TianyanError::Custom(format!(
                "snapshot: 树文件不是合法 UTF-8 {}: {e}",
                path.display()
            ))
        })?;
        let parsed = parse_tree_content(&content).map_err(|e| {
            TianyanError::Custom(format!("snapshot: 解析树文件失败 {}: {e}", path.display()))
        })?;
        match parsed {
            ParsedTree::Flat(tree) => Ok(tree),
            ParsedTree::Layered {
                workdir,
                root,
                skipped,
            } => {
                let snapshots_root = snapshots_root_of(path).ok_or_else(|| {
                    TianyanError::Custom(format!(
                        "snapshot: v3 树无法定位快照根（{}）",
                        path.display()
                    ))
                })?;
                let objects_root = snapshots_root.join(TREE_OBJECTS_DIR);
                let files = expand_dir_nodes(&objects_root, &root).await?;
                Ok(LoadedTree {
                    files,
                    workdir,
                    skipped,
                })
            }
        }
    }

    /// 写出树文件（原子写；捕获路径与运维工具共用）。
    ///
    /// `tree.workdir` 为 `Some` 写 v2（`{workdir, files, skipped}`，`skipped`
    /// 排序后落盘——同一内容两次写盘逐字相同），为 `None` 写 v1 兼容格式
    /// （裸 `{path → hash}`）。**不为旧树编造归属信息**：写一个错的 workdir
    /// 会让回退删除被全量抑制（比「无信息 + 数量上限」更糟）。
    ///
    /// 序列化结果 ≥ [`TREE_COMPRESS_MIN_BYTES`] 时 **gzip 压缩后落盘**：树是
    /// `{路径 → 64 位十六进制}` 的 JSON，路径高度重复，实测全库 1,599.7 MB →
    /// 505.0 MB（31.6%）。读取端按魔数识别，因此明文旧树照读、无须一次性迁移
    /// （存量由 `tools-ops` 的 `prune_snapshot_trees --recompress` 逐步收紧）。
    pub async fn write_tree_file(path: &Path, tree: &LoadedTree) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|e| TianyanError::Custom(format!("snapshot: 创建目录失败: {e}")))?;
        }
        let json = match &tree.workdir {
            Some(workdir) => {
                let mut skipped: Vec<String> = tree.skipped.iter().cloned().collect();
                skipped.sort_unstable();
                serde_json::to_string(&TreeFileV2 {
                    workdir: workdir.clone(),
                    files: tree.files.clone(),
                    skipped,
                })
            }
            None => serde_json::to_string(&tree.files),
        }
        .map_err(|e| TianyanError::Custom(format!("snapshot: 序列化快照树失败: {e}")))?;
        if json.len() >= TREE_COMPRESS_MIN_BYTES {
            let compressed = gzip_compress(json.as_bytes())?;
            write_atomic_bytes(path, &compressed).await
        } else {
            write_atomic(path, &json).await
        }
    }

    /// 将工作区恢复到目标树（核心逻辑,供 restore / load_redo 复用）。
    ///
    /// 增量恢复：对比当前工作区与目标树，恢复内容差异的文件、删除目标树中不存在的文件。
    /// 删除受护栏约束（[`Self::deletion_plan`]）：证据不足即抑制删除、恢复照做。
    /// `prev_cache` 提供时增量收集当前工作区（mtime/size 短路——大工作区
    /// 恢复路径的加速点；判据见 [`Self::walk_current`]）。
    pub(crate) async fn restore_tree(
        &self,
        tree: &LoadedTree,
        workdir: &Path,
        prev_cache: Option<&FileCache>,
        snapshot_at_ns: Option<u128>,
    ) -> Result<RestoreReport> {
        self.restore_tree_with_current(tree, workdir, prev_cache, None, snapshot_at_ns)
            .await
    }

    /// 同 [`Self::restore_tree`]，但可传入**已经算好的当前工作区树**（省一次全树扫描）。
    ///
    /// 调用方保证 `current` 与「此刻的 workdir 扫描结果」一致（回退路径由
    /// `save_redo` 的捕获结果提供，两者同一套排除规则与缓存）。
    pub(crate) async fn restore_tree_with_current(
        &self,
        tree: &LoadedTree,
        workdir: &Path,
        prev_cache: Option<&FileCache>,
        current: Option<SnapshotTree>,
        snapshot_at_ns: Option<u128>,
    ) -> Result<RestoreReport> {
        if !workdir.exists() {
            return Ok(RestoreReport::default());
        }

        // 1. 收集当前工作区状态
        let current: SnapshotTree = match current {
            Some(precomputed) => precomputed,
            None => {
                let mut scanned = CurrentScan::default();
                let ignored = self.git_ignored_paths(workdir).await;
                self.walk_current(
                    workdir,
                    "",
                    &mut scanned,
                    &WalkContext {
                        prev_cache,
                        ignored: &ignored,
                        snapshot_at_ns,
                        verify_objects: true,
                    },
                )
                .await?;
                scanned.tree
            }
        };

        // 1'. 预校验：需要写入的对象必须全部存在——先全量校验再动手，
        // 避免写到一半才发现对象缺失、留下半恢复的工作区（非原子恢复的
        // 主要失败来源）。缺失即中止（工作区未改动）。
        for (rel_path, hash) in &tree.files {
            let need_write = !matches!(current.get(rel_path), Some(cur) if cur == hash);
            if need_write && fs::metadata(self.object_path(hash)).await.is_err() {
                return Err(TianyanError::Custom(format!(
                    "snapshot: 快照对象缺失（{rel_path} → {hash}），已中止恢复（工作区未改动）"
                )));
            }
        }

        let mut written = 0usize;

        // 2. 恢复目标树中的文件（内容不同或缺失时从对象库复制）
        for (rel_path, hash) in &tree.files {
            match current.get(rel_path) {
                Some(cur_hash) if cur_hash == hash => continue,
                _ => {
                    let object_path = self.object_path(hash);
                    let bytes = fs::read(&object_path).await.map_err(|e| {
                        TianyanError::Custom(format!(
                            "snapshot: 读取快照对象失败（{} 可能未在快照中）: {e}",
                            rel_path
                        ))
                    })?;
                    let bytes = read_object_bytes(&bytes)?;
                    let target = workdir.join(rel_path);
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent).await.map_err(|e| {
                            TianyanError::Custom(format!("snapshot: 创建目录失败: {e}"))
                        })?;
                    }
                    fs::write(&target, bytes).await.map_err(|e| {
                        // 报出**已恢复进度**：恢复不是原子的（先校验对象、后逐个写），
                        // 中途失败时工作区已处于半恢复状态——只说「失败」会让调用方
                        // 以为工作区没动过（ADR-040 的"全或无"只覆盖消息链截断）。
                        TianyanError::Custom(format!(
                            "snapshot: 恢复文件失败 {rel_path}: {e}\
                             （此前已恢复 {written} 个文件，工作区处于半恢复状态）"
                        ))
                    })?;
                    written += 1;
                }
            }
        }

        // 3. 删除目标树中不存在（回退点之后新增）的文件——先过护栏，
        //    证据不足的候选一律保留（宁可多留文件，不可误删）。
        let candidates: Vec<&String> = current
            .keys()
            .filter(|p| !tree.files.contains_key(*p))
            .collect();
        let current_workdir = Self::normalize_workdir(workdir).await;
        let plan = Self::deletion_plan(tree, &current_workdir, &candidates);
        let mut deleted = 0usize;
        let mut touched_dirs: HashSet<PathBuf> = HashSet::new();
        for rel_path in &plan.allowed {
            let target = workdir.join(rel_path.as_str());
            if fs::remove_file(&target).await.is_ok() {
                deleted += 1;
                if let Some(parent) = target.parent() {
                    touched_dirs.insert(parent.to_path_buf());
                }
            }
        }
        if plan.suppressed > 0 {
            tracing::warn!(
                session_workdir = %workdir.display(),
                suppressed = plan.suppressed,
                deleted,
                reason = plan.reason.as_deref().unwrap_or("未标注"),
                "快照回退：删除被护栏抑制（保留文件，恢复本身已完成）"
            );
        }

        // 4. 清理**本次删除造成**的空目录（只沿受影响父目录链向上，
        //    不遍历整棵工作区；见 `prune_empty_ancestors`）
        Self::prune_empty_ancestors(workdir, &touched_dirs).await;

        Ok(RestoreReport {
            written,
            deleted,
            deletion_suppressed: plan.suppressed,
            suppression_reason: plan.reason,
        })
    }

    async fn load_tree(&self, session_id: &str, key: &str) -> Result<LoadedTree> {
        let tree_path = self.tree_path(session_id, key);
        // 存在性单独判：`not_found` 是「该锚点无快照 → 只回退消息」的分支信号，
        // 不能与「解析失败」混为一谈。读取与解析统一走 `read_tree_file`
        // （gzip / 明文兼容）。
        if fs::metadata(&tree_path).await.is_err() {
            return Err(TianyanError::not_found(format!(
                "快照不存在（会话 {session_id} 键 {key}）"
            )));
        }
        Self::read_tree_file(&tree_path).await
    }

    /// 递归遍历工作目录,将纳入快照的文件写入 tree 并复制缺失对象。
    ///
    /// 有上一轮缓存时,仅对 mtime/size 变化的文件重新读取并哈希。
    ///
    /// `ignored`（git 忽略清单）与内置排除命中时**同时**记入 `skipped`：那里
    /// 记录「当时存在但没进快照」的路径，是恢复侧不乱删的证据。目录级命中只
    /// 记目录自身一条（不展开子项——否则一个 `target/` 就是十万条）。
    async fn walk_and_capture(
        &self,
        dir: &Path,
        prefix: &str,
        tree: &mut SnapshotTree,
        cache: &mut FileCache,
        prev_cache: Option<&FileCache>,
        scan: &mut CaptureScan<'_>,
    ) -> Result<()> {
        // 一个目录**一次调度**，把该目录所有条目的类型/大小/mtime 一起拿回来
        // （见 `read_dir_stat`：原来每个文件两次 `spawn_blocking`，是回退耗时的大头）
        let entries = read_dir_stat(dir).await?;
        for entry in entries {
            let rel = if prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{}/{}", prefix, entry.name)
            };
            // 两道排除：内置目录名 / 超大文件（下文）+ git 忽略清单
            if self.is_excluded(&entry.name) || path_under(&rel, scan.ignored) {
                scan.skipped.insert(rel);
                continue;
            }

            if entry.is_dir {
                Box::pin(self.walk_and_capture(&entry.path, &rel, tree, cache, prev_cache, scan))
                    .await?;
            } else if entry.is_file {
                if entry.len > self.max_file_bytes {
                    scan.skipped.insert(rel);
                    continue;
                }
                let mtime_ns = entry.mtime_ns;

                // 命中缓存:同 mtime(纳秒) + 同 size → 复用 hash,不读内容
                if let Some(prev) = prev_cache.and_then(|c| c.get(&rel)) {
                    // **对象必须还在**才敢复用：树条目可能被外部清理（运维重写存量树
                    // 后 GC 回收其对象；实测 `D:\tianyan` 一次清理后 44,233 条缓存记录
                    // 指向已删对象）。复用失效 hash 会让新树引用不存在的对象——该锚点
                    // 的回退在预校验阶段中止（`快照对象缺失`）。缓存是纯优化，一次
                    // stat 换掉一类悬空引用。
                    // 是否信任缓存由 racy 判据决定（见 `can_trust_cached`）。
                    if can_trust_cached(prev, entry.len, mtime_ns, scan.snapshot_at_ns)
                        && self.object_path(&prev.hash).exists()
                    {
                        tree.insert(rel.clone(), prev.hash.clone());
                        cache.insert(
                            rel,
                            CachedFile {
                                mtime_ns,
                                size: entry.len,
                                hash: prev.hash.clone(),
                            },
                        );
                        continue;
                    }
                }

                match self.capture_file(&entry.path).await {
                    Ok(Some(hash)) => {
                        tree.insert(rel.clone(), hash.clone());
                        cache.insert(
                            rel,
                            CachedFile {
                                mtime_ns,
                                size: entry.len,
                                hash,
                            },
                        );
                    }
                    // 未产出对象（当前实现不产生该分支，保留兼容）→ 没进快照，记属主
                    Ok(None) => {
                        scan.skipped.insert(rel);
                    }
                    Err(e) => {
                        tracing::warn!(path = %rel, error = %e, "snapshot: 跳过无法读取的文件");
                        scan.skipped.insert(rel);
                    }
                }
            }
        }
        Ok(())
    }

    /// 读取缓存文件。
    async fn load_cache(&self, cache_path: &Path) -> Result<Option<FileCache>> {
        if !cache_path.exists() {
            return Ok(None);
        }
        let content = fs::read_to_string(cache_path)
            .await
            .map_err(|e| TianyanError::Custom(format!("snapshot: 读取缓存失败: {e}")))?;
        let cache: FileCache = serde_json::from_str(&content)
            .map_err(|e| TianyanError::Custom(format!("snapshot: 解析缓存失败: {e}")))?;
        Ok(Some(cache))
    }

    /// 复制单个文件到内容寻址对象库,返回其 sha256（文件不可读时返回错误由调用方跳过）。
    ///
    /// 对象以 gzip 流写入（见模块文档「对象压缩」）；去重键为 raw 字节 sha256,
    /// 已存在对象（内容未变）不重复压缩写入。
    async fn capture_file(&self, path: &Path) -> Result<Option<String>> {
        let bytes = fs::read(path).await.map_err(|e| {
            TianyanError::Custom(format!("snapshot: 读取文件失败 {}: {e}", path.display()))
        })?;
        let hash = hex_sha256(&bytes);
        let object_path = self.object_path(&hash);
        if !object_path.exists() {
            let compressed = gzip_compress(&bytes)?;
            fs::create_dir_all(object_path.parent().unwrap_or(&self.root))
                .await
                .map_err(|e| TianyanError::Custom(format!("snapshot: 创建对象目录失败: {e}")))?;
            fs::write(&object_path, compressed)
                .await
                .map_err(|e| TianyanError::Custom(format!("snapshot: 写入对象失败: {e}")))?;
        }
        Ok(Some(hash))
    }

    /// 遍历当前工作区，收集 `{path → sha256}`（与 capture 相同的排除规则）。
    ///
    /// `prev_cache` 提供时按 **mtime + size** 短路（未变更文件复用缓存哈希、
    /// 不读内容）——大工作区恢复路径（回退 / 重做）的主要加速点，判据与
    /// `walk_and_capture` 完全一致（文件系统级事实：mtime 纳秒级 + size 未变
    /// ⇒ 内容未变；毫秒截断曾致同毫秒改写漏检，见 [`CachedFile`] 文档）。
    ///
    /// 排除规则必须与 `walk_and_capture` **逐条一致**（内置 + git 忽略）：
    /// 两侧不一致会让「捕获时不在树里、恢复时在 current 里」的路径变成删除
    /// 候选——`skipped` 属主记录是第一道兜底，一致性才是根本。
    async fn walk_current(
        &self,
        dir: &Path,
        prefix: &str,
        scan: &mut CurrentScan,
        ctx: &WalkContext<'_>,
    ) -> Result<()> {
        // 一个目录**一次调度**（与 `walk_and_capture` 同一手法，见 `read_dir_stat`）
        let entries = read_dir_stat(dir).await?;
        for entry in entries {
            let rel = if prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{}/{}", prefix, entry.name)
            };
            if self.is_excluded(&entry.name) || path_under(&rel, ctx.ignored) {
                continue;
            }

            if entry.is_dir {
                Box::pin(self.walk_current(&entry.path, &rel, scan, ctx)).await?;
            } else if entry.is_file {
                if entry.len > self.max_file_bytes {
                    continue;
                }
                let mtime_ns = entry.mtime_ns;
                // 命中缓存：同 mtime(纳秒) + 同 size → 复用哈希，不读内容
                if let Some(prev) = ctx.prev_cache.and_then(|c| c.get(&rel)) {
                    // 对象缺失时**不能**复用（同 `walk_and_capture` 的判据）：否则
                    // 「当前工作区内容 == 目标树」的判定会用两个都失效的 hash 成立，
                    // 掩盖「对象其实已被回收」的事实（diff 随后读对象失败）。
                    // 是否信任缓存由 racy 判据决定（见 `can_trust_cached`）。
                    if can_trust_cached(prev, entry.len, mtime_ns, ctx.snapshot_at_ns)
                        && (!ctx.verify_objects || self.object_path(&prev.hash).exists())
                    {
                        scan.insert(rel, prev.hash.clone(), entry.len, mtime_ns);
                        continue;
                    }
                }
                if let Ok(bytes) = fs::read(&entry.path).await {
                    scan.insert(rel, hex_sha256(&bytes), entry.len, mtime_ns);
                }
            }
        }
        Ok(())
    }

    /// 读取对象内容并返回其行数（对象缺失/解压失败时返回 0，供 diff 的 removed 状态使用）。
    async fn object_line_count(&self, hash: &str) -> usize {
        let Ok(object_bytes) = fs::read(self.object_path(hash)).await else {
            return 0;
        };
        let Ok(bytes) = read_object_bytes(&object_bytes) else {
            return 0;
        };
        String::from_utf8_lossy(&bytes).lines().count()
    }

    /// 判断路径片段是否应被排除。
    fn is_excluded(&self, name: &str) -> bool {
        let lower = name.to_lowercase();
        if DEFAULT_EXCLUDED_DIRS
            .iter()
            .any(|d| d.eq_ignore_ascii_case(&lower))
        {
            return true;
        }
        self.excludes
            .iter()
            .any(|e| e.eq_ignore_ascii_case(name) || e.eq_ignore_ascii_case(&lower))
    }

    /// 删除文件后清理其**受影响父目录链**上的空目录（尽力而为）。
    ///
    /// 只从「本次真正删掉文件的父目录」出发逐级向上 `remove_dir`：目录非空
    /// 时调用失败（忽略），因此**绝不会删掉工作区里原本就存在的空目录**
    /// （旧实现遍历全树删空目录，会误删用户有意保留的空目录，例如占位目录）。
    ///
    /// 性能：复杂度是「被删文件的父目录链」而非整棵工作区——旧
    /// `prune_empty_dirs` 无排除地扫全部目录（实测 1.8 万个，含 `target/`、
    /// `node_modules/`），且**0 文件变更时也照跑**，是回退「几秒」的主要来源。
    async fn prune_empty_ancestors(root: &Path, touched_dirs: &HashSet<PathBuf>) {
        for start in touched_dirs {
            let mut dir = start.clone();
            loop {
                // 到根为止（含根本身不删——工作区根不能被快照删掉）
                if dir == root || !dir.starts_with(root) {
                    break;
                }
                if fs::remove_dir(&dir).await.is_err() {
                    break;
                }
                match dir.parent() {
                    Some(p) => dir = p.to_path_buf(),
                    None => break,
                }
            }
        }
    }

    /// 删除护栏：判定本次恢复允许删除哪些「目标树中不存在」的工作区文件。
    ///
    /// 前提「current − tree = 回退点之后新增」在四种情况下不成立（见模块文档
    /// 「回退删除护栏」）。这里按代价从低到高逐条否决：
    ///
    /// 1. **空树**：树里一个文件都没有、工作区却有 → 树多半损坏/未捕获，全抑制；
    /// 2. **归属不符**：树记录的捕获目录与当前恢复目录不同（ADR-015 会话工作区
    ///    可变，`with_workdir` 可绑到任意目录）→ 全抑制；
    /// 3. **属主不明**：候选命中 `skipped`（捕获时该路径存在但未纳入快照：git
    ///    忽略 / 超大 / 读取失败）→ 逐条抑制；
    /// 4. **数量超限**：剩余候选超过上限 → 全抑制（正常回退不会到此）。
    ///
    /// 抑制是**跳过删除**、不是中止恢复：文件写回照做，只是多留几个文件，
    /// 绝不丢数据。
    fn deletion_plan<'a>(
        tree: &LoadedTree,
        current_workdir: &str,
        candidates: &[&'a String],
    ) -> DeletionPlan<'a> {
        if candidates.is_empty() {
            return DeletionPlan {
                allowed: Vec::new(),
                suppressed: 0,
                reason: None,
            };
        }
        if tree.files.is_empty() {
            return DeletionPlan {
                allowed: Vec::new(),
                suppressed: candidates.len(),
                reason: Some(format!(
                    "目标快照树为空（{} 个待删文件全部保留，疑快照损坏或未捕获）",
                    candidates.len()
                )),
            };
        }
        if let Some(captured) = &tree.workdir {
            if captured != current_workdir {
                return DeletionPlan {
                    allowed: Vec::new(),
                    suppressed: candidates.len(),
                    reason: Some(format!(
                        "快照捕获于另一工作目录（{captured}），与当前目录（{current_workdir}）不同：\
                         {} 个文件全部保留",
                        candidates.len()
                    )),
                };
            }
        }

        let mut allowed: Vec<&String> = Vec::with_capacity(candidates.len());
        let mut unowned = 0usize;
        for rel in candidates {
            if path_under(rel, &tree.skipped) {
                unowned += 1;
            } else {
                allowed.push(rel);
            }
        }
        let limit = if tree.workdir.is_some() {
            MAX_DELETIONS_VERIFIED
        } else {
            MAX_DELETIONS_LEGACY
        };
        if allowed.len() > limit {
            return DeletionPlan {
                allowed: Vec::new(),
                suppressed: candidates.len(),
                reason: Some(format!(
                    "本次回退将删除 {} 个文件（上限 {limit}，{}）：全部保留",
                    allowed.len(),
                    if tree.workdir.is_some() {
                        "带归属信息"
                    } else {
                        "旧格式快照树无归属信息"
                    }
                )),
            };
        }

        let reason = (unowned > 0).then(|| {
            format!(
                "{unowned} 个文件在快照捕获时未纳入（.gitignore / 排除 / 超大 / 读取失败）：已保留"
            )
        });
        DeletionPlan {
            allowed,
            suppressed: unowned,
            reason,
        }
    }

    /// 规范化工作目录路径（树内归属记录与比对用）。
    ///
    /// `fs::canonicalize` 消除 `\\?\` 前缀、大小写与符号链接差异，避免
    /// `F:\work\x` 与 `f:\work\x\` 被当成两个目录。规范化失败（路径刚被删等）
    /// 时退化为原样 `display()`：宁可归属比对不通过（走保守分支）也不能因为
    /// 规范化失败丢掉整条记录。
    async fn normalize_workdir(path: &Path) -> String {
        match fs::canonicalize(path).await {
            Ok(p) => p.display().to_string(),
            Err(_) => path.display().to_string(),
        }
    }

    /// 采集工作区的 git 忽略清单（相对 `workdir` 的路径集合，条目不带尾 `/`）。
    ///
    /// 口径对齐 opencode：让 git 自己解释 `.gitignore`（含嵌套、`!` 取反、
    /// `**`、路径锚定）+ `.git/info/exclude` + 全局 excludesfile，**不自研
    /// 解析**（语义细节多，自研必然漂移）。
    ///
    /// 命令取 `--others --ignored --exclude-standard --directory`：`--others`
    /// 限定未跟踪文件（已跟踪文件不受 `.gitignore` 影响，这正是 git 语义），
    /// `--directory` 把整棵被忽略目录折叠成一条 —— 于是命中目录可在遍历时
    /// **整棵剪枝**（快照体积与遍历成本的双重收益）。
    ///
    /// 非 git 仓库（无 `.git`）/ git 不可用 / 超时 / 非零退出 → 空清单：
    /// 只有内置排除生效，绝不阻断快照。
    async fn git_ignored_paths(&self, workdir: &Path) -> HashSet<String> {
        let key = workdir.to_path_buf();
        let stamp = Self::gitignore_stamp(workdir).await;
        {
            let cache = match self.ignore_cache.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some((at, set, cached_stamp)) = cache.get(&key) {
                if *cached_stamp == stamp && at.elapsed() < GIT_IGNORE_TTL {
                    return set.clone();
                }
            }
        }
        let set = Self::collect_git_ignored(workdir).await;
        {
            let mut cache = match self.ignore_cache.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            cache.insert(key, (std::time::Instant::now(), set.clone(), stamp));
        }
        set
    }

    /// `.gitignore` 规则文件指纹（沿祖先链，最多 8 层）。
    ///
    /// 把每个 `.gitignore`（含仓库根的 `.git/info/exclude`）的「路径 + mtime 纳秒 +
    /// 长度」混成一个 u64。规则文件没动过 → 指纹不变 → 忽略清单直接复用，
    /// **不再受时间窗口约束**。
    ///
    /// 为什么需要它：此前只有 60 秒 TTL，用户回退距上一轮捕获超过一分钟就要
    /// 重新 spawn 一次 `git ls-files`（实测该仓库单次 100–200 ms，在几百毫秒的
    /// 回退总耗时里占相当一块），而 `.gitignore` 实际上几乎从不改。一次几十微秒的
    /// 文件探测换掉一个子进程。
    async fn gitignore_stamp(workdir: &Path) -> u64 {
        use std::hash::{Hash, Hasher};
        /// 向上查找层数上限（与 `likely_in_git_repo` 一致）。
        const MAX_ANCESTOR_DEPTH: usize = 8;

        let mut candidates: Vec<PathBuf> = Vec::new();
        let mut cur = workdir.to_path_buf();
        for depth in 0..=MAX_ANCESTOR_DEPTH {
            candidates.push(cur.join(".gitignore"));
            let git = cur.join(".git");
            if git.exists() {
                // 仓库根：局部排除规则还可能写在 `.git/info/exclude`
                // （gitfile 形态——worktree / submodule——没有该文件，探测不到即可）
                candidates.push(git.join("info").join("exclude"));
                break;
            }
            match cur.parent() {
                Some(parent) if depth < MAX_ANCESTOR_DEPTH => cur = parent.to_path_buf(),
                _ => break,
            }
        }

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for path in candidates {
            if let Ok(meta) = fs::metadata(&path).await {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                (path.to_string_lossy().to_string(), mtime, meta.len()).hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// 真正采集一次 git 忽略清单（不含缓存；见 [`Self::git_ignored_paths`]）。
    async fn collect_git_ignored(workdir: &Path) -> HashSet<String> {
        // 前置：不在任何 git 仓库内就不 spawn 子进程（廉价文件系统探测）。
        // 必须往上看祖先目录：会话可以绑到仓库的**子目录**（`repo/crates/foo`），
        // 那时 `workdir/.git` 不存在、但忽略规则照旧有效——此前只看 `workdir/.git`
        // 会把这类工作区的 `.gitignore` 整份丢掉（快照照样收 `target/`、`dist/`）。
        if !likely_in_git_repo(workdir) {
            return HashSet::new();
        }
        let started = std::time::Instant::now();
        let cmd =
            crate::executor::command::hide_console_window(tokio::process::Command::new("git"))
                .arg("-C")
                .arg(workdir)
                .args([
                    "ls-files",
                    "--others",
                    "--ignored",
                    "--exclude-standard",
                    "--directory",
                    "-z",
                ])
                // stdin 置 null：tokio 默认给管道，git 不会读它，但保持与其它子进程
                // 调用一致的最小环境（见 executor::fs::collect_rg_files 的同类注释）
                .stdin(std::process::Stdio::null())
                .output();
        let output = match tokio::time::timeout(GIT_IGNORE_TIMEOUT, cmd).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "snapshot: git 不可用，忽略清单为空");
                return HashSet::new();
            }
            Err(_) => {
                tracing::debug!(
                    timeout = ?GIT_IGNORE_TIMEOUT,
                    "snapshot: 采集 git 忽略清单超时，忽略清单为空"
                );
                return HashSet::new();
            }
        };
        if !output.status.success() {
            tracing::debug!(
                code = output.status.code().unwrap_or(-1),
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "snapshot: git 忽略清单采集失败（可能不是 git 仓库），忽略清单为空"
            );
            return HashSet::new();
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        let set: HashSet<String> = raw
            .split('\0')
            // 只裁行尾（`-z` 下不应有换行，Windows 上偶带 `\r`）：文件名首尾的
            // 空格是合法字符，`trim()` 会把它误裁成另一个路径
            .map(|s| s.trim_end_matches(['\r', '\n']).replace('\\', "/"))
            .map(|s| s.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !set.is_empty() {
            tracing::debug!(
                ignored = set.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "snapshot: 已采集 git 忽略清单"
            );
        }
        set
    }

    fn trees_dir(&self, session_id: &str) -> PathBuf {
        self.root.join(session_id).join("trees")
    }

    /// 轮末树目录（`{root}/{session_id}/after/`）：只服务「这一轮改了哪些文件」。
    ///
    /// 与 `trees/` 分开放的理由是**保留策略不同**：`trees/` 是回退锚点，按
    /// 「最老 1 棵 + 最近 N 棵」裁剪；而轮末树只服务最近一页消息的产出物展示，
    /// 可以更早丢弃。混在一个目录里会让按棵数裁剪把某一轮的轮前树删掉、却留下
    /// 它的轮末树（回退断链），且保留轮数被凭空腰斩。
    fn after_dir(&self, session_id: &str) -> PathBuf {
        self.root.join(session_id).join("after")
    }

    /// 树文件路径：轮末树进 `after/`，其余（回退锚点）进 `trees/`。
    ///
    /// 目录选择只由键后缀决定（[`AFTER_KEY_SUFFIX`]），读写共用这一处，
    /// 避免 `load_tree` 与 `capture` 各拼一次路径。
    fn tree_path(&self, session_id: &str, key: &str) -> PathBuf {
        let dir = if key.ends_with(AFTER_KEY_SUFFIX) {
            self.after_dir(session_id)
        } else {
            self.trees_dir(session_id)
        };
        dir.join(format!("{}.json", sanitize_key(key)))
    }

    /// 快照缓存指针路径（`{root}/{session_id}/latest.cache.json`）。
    ///
    /// 放在 `trees/` 之外：GC 的树收集会遍历 `trees/` 下所有 `*.json` 并尝试
    /// 解析为快照树，缓存文件（另一种结构）会被误当树解析。
    fn latest_cache_path(&self, session_id: &str) -> PathBuf {
        self.root.join(session_id).join(LATEST_CACHE_FILE)
    }

    /// 轮末树键（`{anchor}.after`）：该轮**处理完成**后的工作区状态。
    ///
    /// 与轮前树（键 `{anchor}`，同一 anchor）构成树链上相邻的两个时刻：
    /// 「第 i 轮改了哪些文件」= `diff_trees({anchor}, {anchor}.after)` —— 纯读两份
    /// 索引（实测 28 k 条目 ≈ 27 ms），与工作区大小无关；打开会话任意多次都不会
    /// 触发「重新感知工作区」的全量扫描。
    ///
    /// 为什么成对而不是只留轮末：轮前树是**回退锚点**（回退到该消息之前），
    /// 语义不能变；轮末树只服务「这一轮改了什么」。两者各自是独立时刻，
    /// 键上带 `.after` 后缀即可共存，无需迁移存量树。
    pub fn after_key(anchor_message_id: &str) -> String {
        format!("{anchor_message_id}{AFTER_KEY_SUFFIX}")
    }

    fn object_path(&self, hash: &str) -> PathBuf {
        self.root
            .join("objects")
            .join(&hash[..2])
            .join(format!("{}.bin", hash))
    }

    pub(crate) fn validate_session_id(&self, session_id: &str) -> Result<()> {
        if session_id.is_empty()
            || session_id.contains('/')
            || session_id.contains('\\')
            || session_id.contains("..")
        {
            return Err(TianyanError::Custom(format!(
                "snapshot: 无效的会话 ID: {session_id}"
            )));
        }
        Ok(())
    }
}

/// 工作目录是否**可能**在某个 git 仓库内（自身或某个祖先目录含 `.git`）。
///
/// 只做文件系统探测、不 spawn 子进程——它是「值不值得调 git」的廉价前置判断。
/// `.git` 是文件也算（worktree / submodule 用的是 gitfile）。
fn likely_in_git_repo(workdir: &Path) -> bool {
    /// 向上查找的层数上限：避免一路查到盘符根（那里若有 `.git` 会误判所有目录）。
    const MAX_ANCESTOR_DEPTH: usize = 8;
    let mut cur = Some(workdir);
    let mut depth = 0usize;
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return true;
        }
        if depth >= MAX_ANCESTOR_DEPTH {
            break;
        }
        cur = dir.parent();
        depth += 1;
    }
    false
}

/// 清理超过 `ttl` 未动过的重做数据，返回删除的文件数。
///
/// 一组重做数据由 `tree-{key}.json`（回退前的完整工作区树）+ `tree-{key}.cache.json`
/// （mtime/size 缓存）组成，按 key 成组存放。判定用 mtime：**任一同组文件还在 ttl
/// 内就整体保留**（不拆散一组）；mtime 取不到时保守保留。
///
/// `messages-{key}.json` 是**旧版**残留（被回退消息的副本随可见水位方案退役，
/// ADR-056），一并按同组口径清理。
///
/// 只处理 `redo/`，不碰 `trees/`——后者是正常的历史快照，生命周期跟着会话走。
async fn purge_expired_redo(session_dirs: &[PathBuf], ttl: std::time::Duration) -> usize {
    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for session_dir in session_dirs {
        let redo_dir = session_dir.join("redo");
        if !redo_dir.is_dir() {
            continue;
        }
        let Ok(mut entries) = fs::read_dir(&redo_dir).await else {
            continue;
        };
        // 先收集 key 集合（同组文件一起判、一起删）
        let mut keys: HashSet<String> = HashSet::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".cache.json") {
                continue;
            }
            if let Some(key) = name
                .strip_prefix("tree-")
                .and_then(|s| s.strip_suffix(".json"))
            {
                keys.insert(key.to_string());
            } else if let Some(key) = name
                .strip_prefix("messages-")
                .and_then(|s| s.strip_suffix(".json"))
            {
                keys.insert(key.to_string());
            }
        }
        for key in keys {
            let group = [
                redo_dir.join(format!("tree-{key}.json")),
                redo_dir.join(format!("messages-{key}.json")),
                redo_dir.join(format!("tree-{key}.cache.json")),
            ];
            let mut any = false;
            let mut fresh = false;
            for path in &group {
                let Ok(meta) = fs::metadata(path).await else {
                    continue;
                };
                any = true;
                match meta
                    .modified()
                    .ok()
                    .and_then(|m| now.duration_since(m).ok())
                {
                    Some(age) => {
                        if age < ttl {
                            fresh = true;
                        }
                    }
                    // 取不到 mtime（时钟异常等）→ 保守保留，不冒险删
                    None => fresh = true,
                }
            }
            if !any || fresh {
                continue;
            }
            for path in &group {
                if fs::remove_file(path).await.is_ok() {
                    removed += 1;
                }
            }
            tracing::debug!(key = %key, session = %session_dir.display(), "snapshot: 清理过期重做数据");
        }
    }
    removed
}

/// 每会话只保留最近 `keep` 棵快照树（外加**最老的一棵**），返回删除的文件数。
///
/// 为什么需要：树是「每轮用户消息一棵」，长期使用单调增长（压缩后单棵约 200 KB，
/// 但数量无上限）。保留最近 N 棵覆盖「回退到最近几十轮」的真实用法；**最老一棵
/// 永远保留**——那是会话起点的文件状态，回退到「刚开始那会儿」最有用。
///
/// 删掉的老锚点仍能回退**消息链**（链在 SQLite），只是没有文件快照——回退结果会
/// 报 `snapshot_missing`（前端明示「该锚点无工作区快照，文件未回退」）。
///
/// `keep == 0` 表示不限制（配置里显式关闭）。
async fn prune_old_trees(session_dirs: &[PathBuf], keep: usize) -> usize {
    let mut removed = 0usize;
    for session_dir in session_dirs {
        // 回退锚点：**最老 1 棵（会话起点）+ 最近 keep 棵**——最老那棵是回退到
        // 第一轮之前的唯一证据，必须无条件保留。
        removed += prune_tree_dir(&session_dir.join("trees"), keep, true).await;
        // 轮末树：只服务最近几页的产出物展示（不是回退锚点），只留最近 keep 棵。
        removed += prune_tree_dir(&session_dir.join("after"), keep, false).await;
    }
    removed
}

/// 按棵数裁剪一个树目录（`keep == 0` = 不限）。
///
/// `keep_oldest` 决定是否额外保留最老一棵：`trees/` 需要（会话起点锚点），
/// `after/` 不需要。分开成两个目录正是为了让这条差异表达得直白——混在一个
/// 目录里按棵数裁剪，会把某一轮的轮前树删掉却留下它的轮末树（回退断链），
/// 同时把可回退轮数凭空腰斩。
async fn prune_tree_dir(dir: &Path, keep: usize, keep_oldest: bool) -> usize {
    if keep == 0 || !dir.is_dir() {
        return 0;
    }
    let Ok(mut entries) = fs::read_dir(dir).await else {
        return 0;
    };
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        // 缓存指针（`{index}.cache.json`）不是树
        if !name.ends_with(".json") || name.ends_with(".cache.json") {
            continue;
        }
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        files.push((
            entry.path(),
            meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
        ));
    }
    let reserved = usize::from(keep_oldest);
    if files.len() <= keep + reserved {
        return 0;
    }
    files.sort_by_key(|f| f.1);
    let drop_count = files.len() - keep - reserved;
    let mut removed = 0usize;
    for (path, _) in files.iter().skip(reserved).take(drop_count) {
        if fs::remove_file(path).await.is_ok() {
            removed += 1;
        }
    }
    tracing::debug!(
        dir = %dir.display(),
        kept = keep + reserved,
        dropped = drop_count,
        "snapshot: 清理超龄快照树"
    );
    removed
}

/// 清扫一个「哈希分桶」目录（`{hash 前 2 位}/{hash}{ext}`）：删除不在 `reachable` 的项。
///
/// 返回 `(removed, total)`。`tree-objects/` 用它；`objects/` 有一段同构的历史实现
/// （带额外的空子目录清理），暂不合并——两处同时改的风险高于收益。
async fn sweep_hash_dir(dir: &Path, ext: &str, reachable: &HashSet<String>) -> (usize, usize) {
    let mut removed = 0usize;
    let mut total = 0usize;
    let Ok(mut buckets) = fs::read_dir(dir).await else {
        return (0, 0);
    };
    while let Ok(Some(bucket)) = buckets.next_entry().await {
        if !bucket
            .file_type()
            .await
            .map(|t| t.is_dir())
            .unwrap_or(false)
        {
            continue;
        }
        let bucket_path = bucket.path();
        let Ok(mut files) = fs::read_dir(&bucket_path).await else {
            continue;
        };
        while let Ok(Some(entry)) = files.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(hash) = name.strip_suffix(ext) else {
                continue;
            };
            total += 1;
            if !reachable.contains(hash) {
                match fs::remove_file(entry.path()).await {
                    Ok(()) => removed += 1,
                    Err(e) => tracing::warn!(
                        error = %e, hash = %hash,
                        "snapshot: GC 删除孤儿树节点失败"
                    ),
                }
            }
        }
        // 桶空了就移除（非空时 remove_dir 失败属预期）
        let _ = fs::remove_dir(&bucket_path).await;
    }
    (removed, total)
}

/// 目录下是否存在任何 `*.json` 文件（GC 判定会话目录是否仍持有数据）。
async fn has_json_file(dir: &Path) -> bool {
    let Ok(mut entries) = fs::read_dir(dir).await else {
        return false;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.file_name().to_string_lossy().ends_with(".json") {
            return true;
        }
    }
    false
}

/// 例如解析目录下形如 `{prefix}{key}.json` 的树文件,收集其引用的对象哈希（GC 标记阶段）。
///
/// `trees/` 传空前缀匹配 `0.json`（消息处理前快照，数字索引）；
/// `redo/` 传 `tree-` 匹配 `tree-{message_id}.json`（重做树，消息 ID 键）。
/// `.cache.json` 等缓存文件不匹配命名规则,直接忽略。
///
/// 返回 `false` = 存在无法读取/解析的树文件（引用不完整）——调用方必须
/// **放弃本轮清扫**：照常清扫会把该树引用的活对象判为孤儿并删除。
async fn collect_tree_hashes(
    dir: &Path,
    prefix: &str,
    blob_reachable: &mut HashSet<String>,
    node_reachable: &mut HashSet<String>,
) -> bool {
    let Ok(mut entries) = fs::read_dir(dir).await else {
        tracing::warn!(?dir, "snapshot: GC 无法读取树目录（本轮清扫跳过）");
        return false;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        // 缓存文件（`{index}.cache.json`）不是树文件——必须显式排除：其结构与
        // 树不同，被当作树解析必然失败（旧行为仅 warn 噪音；保守清扫下会
        // 让 GC 永久跳过）
        if name.ends_with(".cache.json") {
            continue;
        }
        let Some(index_part) = name.strip_suffix(".json") else {
            continue;
        };
        let Some(index) = index_part.strip_prefix(prefix) else {
            continue;
        };
        if index.is_empty() {
            continue;
        }
        // 解析走 `parse_tree_content`（v1/v2/v3 + gzip/明文统一入口）：标记阶段
        // 必须看到**压缩树**引用的对象，否则会把活对象判成孤儿（ADR-055 §6）。
        //
        // v3 还要额外把**目录节点**本身标记为可达——漏掉这一步，节点会被当孤儿
        // 回收，随后整棵树读不动（表现为「对象缺失」而不是「树缺失」）。
        let Ok(raw) = fs::read(entry.path()).await else {
            return false;
        };
        let Ok(bytes) = read_object_bytes(&raw) else {
            return false;
        };
        let Ok(content) = String::from_utf8(bytes) else {
            return false;
        };
        match parse_tree_content(&content) {
            Ok(ParsedTree::Flat(tree)) => {
                blob_reachable.extend(tree.files.into_values());
            }
            Ok(ParsedTree::Layered { root, .. }) => {
                let Some(snapshots_root) = dir.parent().and_then(Path::parent) else {
                    tracing::warn!(?dir, "snapshot: 无法从树目录反推快照根（本轮清扫跳过）");
                    return false;
                };
                let objects_root = snapshots_root.join(TREE_OBJECTS_DIR);
                if !collect_layered_refs(&objects_root, &root, blob_reachable, node_reachable).await
                {
                    tracing::warn!(
                        path = %name,
                        "snapshot: 分层树节点无法读取/解析（本轮清扫跳过，防误删活对象）"
                    );
                    return false;
                }
            }
            Err(e) => {
                tracing::warn!(path = %name, error = %e, "snapshot: 树文件无法读取/解析（本轮清扫跳过，防误删活对象）");
                return false;
            }
        }
    }
    true
}

/// 递归收集分层树引用的 **blob + 目录节点**（一次遍历两类都收，不读两遍）。
///
/// `node_reachable.insert` 返回 false 表示该节点已访问（多棵树共享节点是常态），
/// 直接跳过——顺带把「内容寻址理论上不可能成环」变成实际上的防环。
async fn collect_layered_refs(
    objects_root: &Path,
    root_hash: &str,
    blob_reachable: &mut HashSet<String>,
    node_reachable: &mut HashSet<String>,
) -> bool {
    let mut stack = vec![root_hash.to_string()];
    while let Some(hash) = stack.pop() {
        if !node_reachable.insert(hash.clone()) {
            continue;
        }
        let Ok(node) = read_tree_node(objects_root, &hash).await else {
            return false;
        };
        for blob in node.f.into_values() {
            blob_reachable.insert(blob);
        }
        for child in node.d.into_values() {
            stack.push(child);
        }
    }
    true
}

/// 解析树文件内容（v1 裸 map / v2 `{workdir, files, skipped}` 兼容）。
///
/// 解析入口只有这一个：树格式的版本差异必须在一处收敛，散落到调用方
/// （restore / diff / redo / GC 标记）就会各自漂移——GC 曾因直接按
/// `SnapshotTree` 解析而在 v2 树上永久跳过清扫。运维重写（`tools-ops`）同样
/// 经它，`read_tree_file` 是文件级封装。
fn parse_tree_content(content: &str) -> std::result::Result<ParsedTree, serde_json::Error> {
    match serde_json::from_str::<TreeFile>(content)? {
        TreeFile::V3(v3) => Ok(ParsedTree::Layered {
            workdir: v3.workdir,
            root: v3.root,
            skipped: v3.skipped.into_iter().collect(),
        }),
        TreeFile::V2(v2) => Ok(ParsedTree::Flat(LoadedTree {
            files: v2.files,
            workdir: Some(v2.workdir),
            skipped: v2.skipped.into_iter().collect(),
        })),
        TreeFile::V1(files) => Ok(ParsedTree::Flat(LoadedTree {
            files,
            workdir: None,
            skipped: HashSet::new(),
        })),
    }
}

/// 解析为**已展开**的树（v1 / v2 专用）。
///
/// v3 只存根指针，展开要读 `tree-objects/` 下的节点文件（IO），因此那条路只走
/// [`SnapshotManager::read_tree_file`]。这里明确报错而不是返回半成品：静默给出
/// 空 `files` 会让回退把整个工作区都当成「目标树里没有」的删除候选。
pub fn parse_tree_file(content: &str) -> std::result::Result<LoadedTree, serde_json::Error> {
    match parse_tree_content(content)? {
        ParsedTree::Flat(tree) => Ok(tree),
        ParsedTree::Layered { .. } => Err(<serde_json::Error as serde::de::Error>::custom(
            "snapshot: v3 分层树需读节点文件，请走 SnapshotManager::read_tree_file",
        )),
    }
}

/// 从树文件路径反推快照根目录。
///
/// 树文件固定位于 `{root}/{session}/{trees|after|redo}/{key}.json`（三级），
/// 因此 `parent × 3`。`None` = 路径层级不符（v3 读不动时明确报错，不猜）。
fn snapshots_root_of(tree_path: &Path) -> Option<PathBuf> {
    let session_dir = tree_path.parent()?.parent()?;
    session_dir.parent().map(Path::to_path_buf)
}

/// 分层树节点文件路径（`{objects_root}/{hash 前 2 位}/{hash}.json`）。
fn tree_node_path(objects_root: &Path, hash: &str) -> PathBuf {
    let prefix = hash.get(..2).unwrap_or("00");
    objects_root.join(prefix).join(format!("{hash}.json"))
}

/// 分层树构建结果：`(根节点 hash, [(节点 hash, 节点 JSON 字节)])`。
///
/// 抽成类型别名是为了过 clippy 的 `type_complexity`（不是为了让调用方多认一个概念）。
type DirNodeBuild = (String, Vec<(String, Vec<u8>)>);

/// 扁平树 → 分层节点：逐层构建、后序序列化，返回 `(根节点 hash, 节点字节表)`。
///
/// 同内容节点天然同 hash（`BTreeMap` 保证键序固定），因此写侧按 hash 去重即可
/// 让相邻两棵树共享全部未变子树。
fn build_dir_nodes(files: &SnapshotTree) -> Result<DirNodeBuild> {
    #[derive(Default)]
    struct BuildNode {
        files: BTreeMap<String, String>,
        dirs: BTreeMap<String, BuildNode>,
    }
    fn emit(node: &BuildNode, out: &mut Vec<(String, Vec<u8>)>) -> Result<String> {
        let mut dir = DirNode {
            f: node.files.clone(),
            d: BTreeMap::new(),
        };
        for (name, child) in &node.dirs {
            let hash = emit(child, out)?;
            dir.d.insert(name.clone(), hash);
        }
        let bytes = serde_json::to_vec(&dir)
            .map_err(|e| TianyanError::Custom(format!("snapshot: 序列化目录节点失败: {e}")))?;
        let hash = hex_sha256(&bytes);
        out.push((hash.clone(), bytes));
        Ok(hash)
    }

    let mut root = BuildNode::default();
    for (path, hash) in files {
        let mut cur = &mut root;
        let mut segs = path.split('/').peekable();
        while let Some(seg) = segs.next() {
            if segs.peek().is_some() {
                cur = cur.dirs.entry(seg.to_string()).or_default();
            } else {
                cur.files.insert(seg.to_string(), hash.clone());
            }
        }
    }
    let mut nodes = Vec::new();
    let root_hash = emit(&root, &mut nodes)?;
    Ok((root_hash, nodes))
}

/// 写一个目录节点（内容寻址：同 hash 已存在即跳过 —— 去重就是这一步）。
async fn write_tree_node(objects_root: &Path, hash: &str, bytes: &[u8]) -> Result<()> {
    let path = tree_node_path(objects_root, hash);
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .await
            .map_err(|e| TianyanError::Custom(format!("snapshot: 创建节点目录失败: {e}")))?;
    }
    let compressed = gzip_compress(bytes)?;
    write_atomic_bytes(&path, &compressed).await
}

/// 读一个目录节点（gzip / 明文同一套魔数口径）。
async fn read_tree_node(objects_root: &Path, hash: &str) -> Result<DirNode> {
    let path = tree_node_path(objects_root, hash);
    let raw = fs::read(&path).await.map_err(|e| {
        TianyanError::Custom(format!(
            "snapshot: 读取目录节点失败 {}: {e}",
            path.display()
        ))
    })?;
    let bytes = read_object_bytes(&raw)?;
    serde_json::from_slice(&bytes).map_err(|e| {
        TianyanError::Custom(format!(
            "snapshot: 解析目录节点失败 {}: {e}",
            path.display()
        ))
    })
}

/// 展开分层树：读根节点与全部子节点，拼回扁平 `{path → hash}`。
///
/// 用显式栈迭代而不是递归：目录深度由用户工作区决定，不为它冒栈溢出的风险。
async fn expand_dir_nodes(objects_root: &Path, root_hash: &str) -> Result<SnapshotTree> {
    let mut out = SnapshotTree::new();
    let mut stack: Vec<(String, String)> = vec![(String::new(), root_hash.to_string())];
    while let Some((prefix, hash)) = stack.pop() {
        let node = read_tree_node(objects_root, &hash).await?;
        for (name, blob) in node.f {
            out.insert(join_rel(&prefix, &name), blob);
        }
        for (name, child) in node.d {
            stack.push((join_rel(&prefix, &name), child));
        }
    }
    Ok(out)
}

/// 相对路径拼接（空前缀 → 名字本身）。
fn join_rel(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

/// 写 v3 分层树：节点落 `objects_root`，树文件只存根指针。
///
/// 归属（`workdir`）**原样透传**，可为 `None`：v1 树没有归属信息，迁移时保持
/// 「无归属」而不是编造一个——错归属会让回退删除被全量抑制，比「无信息 + 数量
/// 上限」更糟（同 [`SnapshotManager::write_tree_file`] 的取舍）。
pub async fn write_tree_v3(path: &Path, objects_root: &Path, tree: &LoadedTree) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .await
            .map_err(|e| TianyanError::Custom(format!("snapshot: 创建树目录失败: {e}")))?;
    }
    let (root, nodes) = build_dir_nodes(&tree.files)?;
    for (hash, bytes) in &nodes {
        write_tree_node(objects_root, hash, bytes).await?;
    }
    let mut skipped: Vec<String> = tree.skipped.iter().cloned().collect();
    skipped.sort_unstable();
    let json = serde_json::to_string(&TreeFileV3 {
        workdir: tree.workdir.clone(),
        root,
        skipped,
    })
    .map_err(|e| TianyanError::Custom(format!("snapshot: 序列化 v3 树失败: {e}")))?;
    if json.len() >= TREE_COMPRESS_MIN_BYTES {
        let compressed = gzip_compress(json.as_bytes())?;
        write_atomic_bytes(path, &compressed).await
    } else {
        write_atomic(path, &json).await
    }
}

/// `rel` 是否命中集合（集合元素为相对路径，目录不展开子项）。
///
/// 逐级检查祖先：`a/b/c.txt` 会命中集合中的 `a`、`a/b` 或完整路径本身。
/// 这是 `skipped`（捕获时未纳入）与 git 忽略清单共用的匹配口径 —— 两者都记
/// 目录条目而**不展开**子项（否则一个 `target/` 就是十万条），因此匹配必须
/// 支持前缀命中。
fn path_under(rel: &str, set: &HashSet<String>) -> bool {
    if set.contains(rel) {
        return true;
    }
    let mut start = 0usize;
    while let Some(pos) = rel[start..].find('/') {
        let end = start + pos;
        if set.contains(&rel[..end]) {
            return true;
        }
        start = end + 1;
    }
    false
}

/// 原子写（temp + rename 同目录替换）。
///
/// 半写的快照树/缓存会被后续读取判为损坏（GC 因此跳过本轮清扫）——
/// 直接 `fs::write` 在断电/崩溃下会留下截断文件。
async fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)
        .await
        .map_err(|e| TianyanError::Custom(format!("snapshot: 写入临时文件失败: {e}")))?;
    fs::rename(&tmp, path)
        .await
        .map_err(|e| TianyanError::Custom(format!("snapshot: 原子替换失败: {e}")))?;
    Ok(())
}
/// 文本原子写（缓存文件等明文内容；树文件走 [`write_atomic_bytes`]——它可能是 gzip）。
async fn write_atomic(path: &Path, content: &str) -> Result<()> {
    write_atomic_bytes(path, content.as_bytes()).await
}

/// gzip 魔数（前 2 字节）,用于区分压缩对象与 legacy 未压缩对象。
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// 树文件压缩阈值：**小于该字节数的树不压缩**。
///
/// 小文件 gzip 反而膨胀（实测 303 棵 < 4 KB 的树压缩后 121%），且逐文件多一次
/// 解压判断毫无收益。全库实测：≥ 4 KB 的树 1,599.7 MB → 505.0 MB（31.6%）。
const TREE_COMPRESS_MIN_BYTES: usize = 4096;

/// 快照缓存指针文件名（每会话一份，供下一次捕获复用 mtime/size 缓存）。
const LATEST_CACHE_FILE: &str = "latest.cache.json";

/// 分层树节点目录名（相对快照根）：`{root}/tree-objects/{hash 前 2 位}/{hash}.json`。
///
/// 全局共享、不按会话分：节点按内容寻址，跨会话的同内容目录天然复用。
const TREE_OBJECTS_DIR: &str = "tree-objects";

/// 轮末树键后缀（`{anchor}_after`，落在 `{session}/after/`）。
///
/// 用 `_after` 而不是 `.after`：`sanitize_key` 会把 `.` 替换成 `_`，键与文件名
/// 若不一致，按日志里的键去找文件会找不到。
const AFTER_KEY_SUFFIX: &str = "_after";

/// 快照键消毒（消息 ID → 安全文件名）。
///
/// 消息 ID 由服务端生成（`msg_{epoch_ms}_{seq}`），但文件名安全是底线——
/// 剔除路径分隔符与危险片段（与 `redo/` 的键处理同一策略）。
pub(crate) fn sanitize_key(key: &str) -> String {
    let cleaned: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "_".to_string()
    } else {
        cleaned
    }
}

/// 将内容压缩为 gzip 流（对象写路径,默认压缩级别）。
fn gzip_compress(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(bytes)
        .map_err(|e| TianyanError::Custom(format!("snapshot: gzip 压缩失败: {e}")))?;
    encoder
        .finish()
        .map_err(|e| TianyanError::Custom(format!("snapshot: gzip 压缩失败: {e}")))
}

/// 读取对象字节：以 `0x1f 0x8b` 魔数识别 gzip 流并解压,否则按 legacy 未压缩字节返回。
fn read_object_bytes(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.len() >= GZIP_MAGIC.len() && bytes[..GZIP_MAGIC.len()] == GZIP_MAGIC {
        let mut decoder = GzDecoder::new(bytes);
        let mut out = Vec::new();
        decoder
            .read_to_end(&mut out)
            .map_err(|e| TianyanError::Custom(format!("snapshot: gzip 解压对象失败: {e}")))?;
        Ok(out)
    } else {
        Ok(bytes.to_vec())
    }
}

/// 构造二进制文件差异条目（无 hunks / unified，行数均为 0）。
fn binary_diff(path: &str) -> FileDiff {
    FileDiff {
        path: path.to_string(),
        status: "binary".to_string(),
        hunks: Vec::new(),
        unified: String::new(),
        old_lines: 0,
        new_lines: 0,
    }
}

/// 从 diff ops 构建变更块：合并相邻的增删改操作（跳过 Equal），每个连续变更簇生成一个 hunk。
///
/// 坐标 1 起始；Delete + Insert 相邻时合并为一个 hunk（同一变更区域）。
fn build_hunks(ops: &[similar::DiffOp]) -> Vec<Hunk> {
    fn flush(hunks: &mut Vec<Hunk>, current: &mut Option<(usize, usize, usize, usize)>) {
        if let Some((old_start, old_end, new_start, new_end)) = current.take() {
            hunks.push(Hunk {
                old_start: old_start + 1,
                old_len: old_end - old_start,
                new_start: new_start + 1,
                new_len: new_end - new_start,
            });
        }
    }

    let mut hunks: Vec<Hunk> = Vec::new();
    let mut current: Option<(usize, usize, usize, usize)> = None;
    for op in ops {
        if matches!(op, similar::DiffOp::Equal { .. }) {
            flush(&mut hunks, &mut current);
            continue;
        }
        let old = op.old_range();
        let new = op.new_range();
        match &mut current {
            Some((old_start, old_end, new_start, new_end)) => {
                *old_start = (*old_start).min(old.start);
                *old_end = (*old_end).max(old.end);
                *new_start = (*new_start).min(new.start);
                *new_end = (*new_end).max(new.end);
            }
            None => current = Some((old.start, old.end, new.start, new.end)),
        }
    }
    flush(&mut hunks, &mut current);
    hunks
}

/// 重做子系统（回退后恢复；与 capture/restore/diff/gc 正交，见 redo.rs）。
mod redo;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    async fn setup() -> (tempfile::TempDir, SnapshotManager) {
        let dir = tempdir().unwrap();
        let workdir = dir.path().join("work");
        let snap_root = dir.path().join("snapshots");
        std::fs::create_dir_all(&workdir).unwrap();
        let mgr = SnapshotManager::new(snap_root, workdir);
        (dir, mgr)
    }

    fn write(workdir: &Path, rel: &str, content: &str) {
        let path = workdir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(workdir: &Path, rel: &str) -> String {
        std::fs::read_to_string(workdir.join(rel)).unwrap()
    }

    /// 把文件 mtime 拨回 `ago_secs` 秒前。
    ///
    /// 用来构造「非 racy」场景：racy 判据（[`can_trust_cached`]）要求文件 mtime
    /// **早于**上次快照的 cache 写入时刻才信任缓存哈希。测试里刚写出的文件 mtime
    /// 就是「现在」，必然落在 [`RACY_MARGIN_NS`] 窗口内 → 会走重算，测不到短路分支。
    fn backdate_mtime(path: &Path, ago_secs: u64) {
        use std::time::{Duration, SystemTime};
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("以写权限打开文件（设置 mtime 用）");
        let when = SystemTime::now() - Duration::from_secs(ago_secs);
        file.set_times(std::fs::FileTimes::new().set_modified(when))
            .expect("设置 mtime 失败");
    }

    /// `changed_paths`：净变更口径（新增 / 修改 / 删除各一条），大小取最终值。
    ///
    /// 同时钉住两条口径：未变文件不因 racy 重算而误报；同一轮里新建后又修改的文件
    /// 只报一条 `added`（树里本来没有它），大小取最终值。
    #[tokio::test]
    async fn test_changed_paths_reports_net_changes() {
        let (_dir, mgr) = setup().await;
        let wd = mgr.workdir().to_path_buf();
        write(&wd, "keep.md", "same");
        write(&wd, "mod.md", "old");
        write(&wd, "gone.md", "bye");
        mgr.capture("s1", "m1").await.expect("首捕");

        write(&wd, "keep.md", "same");
        write(&wd, "mod.md", "new-content");
        std::fs::remove_file(wd.join("gone.md")).expect("删 gone.md");
        write(&wd, "added.md", "hello");
        write(&wd, "draft.md", "v1");
        write(&wd, "draft.md", "v2-longer");

        let got = mgr.changed_paths("s1", "m1").await.expect("changed_paths");
        let rows: Vec<(String, String, u64)> = got
            .into_iter()
            .map(|c| (c.path, c.status, c.size))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("added.md".to_string(), "added".to_string(), 5),
                ("draft.md".to_string(), "added".to_string(), 9),
                ("gone.md".to_string(), "removed".to_string(), 0),
                ("mod.md".to_string(), "modified".to_string(), 11),
            ],
            "净变更：keep.md 未变不报，draft.md 合并成一条 added 且大小取最终值"
        );
    }

    /// 没有变更时返回空表（racy 重算命中相同哈希不得误报 modified）。
    #[tokio::test]
    async fn test_changed_paths_empty_when_untouched() {
        let (_dir, mgr) = setup().await;
        let wd = mgr.workdir().to_path_buf();
        write(&wd, "a.txt", "x");
        write(&wd, "nested/b.txt", "y");
        mgr.capture("s1", "m1").await.expect("首捕");

        let got = mgr.changed_paths("s1", "m1").await.expect("changed_paths");
        assert!(got.is_empty(), "未改动的文件不应出现在产出物里");
    }

    /// 树已被 GC（或键不存在）时报错，调用方据此跳过产出物展示。
    #[tokio::test]
    async fn test_changed_paths_missing_tree_errors() {
        let (_dir, mgr) = setup().await;
        let wd = mgr.workdir().to_path_buf();
        write(&wd, "a.txt", "x");
        let err = mgr
            .changed_paths("s1", "no-such-anchor")
            .await
            .expect_err("树缺失必须报错，而不是报「全都新增」");
        assert!(
            err.to_string().contains("no-such-anchor") || err.to_string().contains("快照"),
            "错误信息应指明缺失的树：{err}"
        );
    }

    /// racy 判据的**边界真值表**（纯函数，覆盖每条分支）。
    ///
    /// 这是「敢不敢信任缓存」的唯一判定点，四个输入维度都必须钉住：
    /// stat 是否一致 / mtime 是否为 0（取不到）/ T 是否存在 / 是否落在边际窗口内。
    #[test]
    fn test_can_trust_cached_boundaries() {
        let prev = CachedFile {
            mtime_ns: 1_000_000_000,
            size: 10,
            hash: "h".to_string(),
        };
        // T = 10 秒：mtime(1s) 远早于它 → 信任
        let late_t = 10_000_000_000u128;
        assert!(
            can_trust_cached(&prev, 10, 1_000_000_000, Some(late_t)),
            "非 racy（mtime 远早于快照时刻）应信任缓存"
        );
        // size 变了 → 明确脏
        assert!(!can_trust_cached(&prev, 11, 1_000_000_000, Some(late_t)));
        // mtime 变了 → 明确脏
        assert!(!can_trust_cached(&prev, 10, 1_000_000_001, Some(late_t)));
        // racy：T 只比 mtime 晚半个边际 → 先后不可分辨，必须重算
        let racy_t = 1_000_000_000 + RACY_MARGIN_NS / 2;
        assert!(
            !can_trust_cached(&prev, 10, 1_000_000_000, Some(racy_t)),
            "落在边际窗口内 = racy，不得信任"
        );
        // 取不到 T（cache 文件缺失 / 时钟异常）→ 保守重算
        assert!(!can_trust_cached(&prev, 10, 1_000_000_000, None));
        // mtime 取不到（`modified()` 失败退化为 0）→ 无法判断，重算
        let zero_mtime = CachedFile {
            mtime_ns: 0,
            size: 10,
            hash: "h".to_string(),
        };
        assert!(!can_trust_cached(&zero_mtime, 10, 0, Some(late_t)));
    }

    /// **stat 完全一致、内容却变了**时必须被检测到——这正是 racy 判据存在的理由，
    /// 也是它敢替代「小文件一律重算」的前提。
    ///
    /// 构造：等长改写（size 不变）+ 把 mtime 回填成原值 ⇒ `(mtime, size)` 与缓存
    /// 记录逐字段相同。此时唯一能拦住漏检的就是「mtime 是否早于上次快照时刻 T」：
    /// 文件刚被写过、mtime 距 T 不到边际窗口 ⇒ racy ⇒ 必须重算。
    ///
    /// 反向注入「无条件信任 stat」（去掉与 T 的比较）→ 这里会复用旧哈希，断言变红。
    /// **已知边界**：若工具把 mtime 回填到快照时刻**之前**，此判据无法察觉
    /// （Git 同样不防）；`[snapshot] strict_hash` 就是给这类工作区准备的退路。
    #[tokio::test]
    async fn test_racy_judgement_detects_rewrite_whose_mtime_was_restored() {
        let (_dir, mgr) = setup().await;
        let path = mgr.workdir.join("a.txt");
        write(&mgr.workdir, "a.txt", "AAAAAAAAAA");
        let m0 = std::fs::metadata(&path).unwrap().modified().unwrap();
        mgr.capture("s1", "0").await.unwrap();

        // 等长改写 + mtime 拨回原值 → stat 与缓存记录完全一致
        write(&mgr.workdir, "a.txt", "BBBBBBBBBB");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(m0))
            .unwrap();

        mgr.capture("s1", "1").await.unwrap();
        let h0 = mgr.load_tree("s1", "0").await.unwrap().files;
        let h1 = mgr.load_tree("s1", "1").await.unwrap().files;
        assert_ne!(
            h0.get("a.txt"),
            h1.get("a.txt"),
            "stat 一致但内容变了 → racy 判据必须靠「mtime 是否早于快照时刻」兜住"
        );
    }

    /// 轮末树落在独立目录，且「轮前树 vs 轮末树」与扫描口径给出**同一份改动**。
    ///
    /// 这是「打开会话变快」的正确性前提：`diff_trees` 只有与 `changed_paths`
    /// 等价，快才不是拿错换的。反向注入「after 树写错目录」→ 第一条断言先红。
    #[tokio::test]
    async fn test_after_tree_diff_matches_scan() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "keep.txt", "same");
        write(&mgr.workdir, "edit.txt", "v1");
        mgr.capture("s1", "before").await.unwrap();

        write(&mgr.workdir, "edit.txt", "v2");
        write(&mgr.workdir, "new.txt", "n");
        std::fs::remove_file(mgr.workdir.join("keep.txt")).unwrap();

        let after = SnapshotManager::after_key("before");
        mgr.capture("s1", &after).await.unwrap();

        let mut from_trees: Vec<(String, String)> = mgr
            .diff_trees("s1", "before", &after)
            .await
            .unwrap()
            .into_iter()
            .map(|f| (f.path, f.status))
            .collect();
        from_trees.sort();
        let mut from_scan: Vec<(String, String)> = mgr
            .changed_paths("s1", "before")
            .await
            .unwrap()
            .into_iter()
            .map(|f| (f.path, f.status))
            .collect();
        from_scan.sort();

        assert_eq!(from_trees, from_scan, "两条口径必须给出同一份改动");
        assert_eq!(
            from_trees,
            vec![
                ("edit.txt".to_string(), "modified".to_string()),
                ("keep.txt".to_string(), "removed".to_string()),
                ("new.txt".to_string(), "added".to_string()),
            ]
        );
        // 目录分流：轮前树进 trees/（回退锚点），轮末树进 after/（产出物口径）
        assert!(mgr.trees_dir("s1").join("before.json").exists());
        assert!(mgr.after_dir("s1").join("before_after.json").exists());
    }

    /// `changed_paths` 扫描完必须把 mtime/size 缓存写回（Git `status` 刷新 index 同款）：
    /// 缓存缺失时（运维重写树后 `clear_caches`）这一次全读必须换来「下次只 stat」。
    ///
    /// 反向注入「不写回」→ `cache_path.exists()` 断言变红。
    #[tokio::test]
    async fn test_changed_paths_persists_scan_cache() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "A");
        mgr.capture("s1", "k0").await.unwrap();
        // 模拟 `prune_snapshot_trees` 重写树后的状态：缓存被清掉
        std::fs::remove_file(mgr.latest_cache_path("s1")).unwrap();
        write(&mgr.workdir, "b.txt", "B");

        let files = mgr.changed_paths("s1", "k0").await.unwrap();
        assert!(files.iter().any(|f| f.path == "b.txt"), "应报新增");

        let cache_path = mgr.latest_cache_path("s1");
        assert!(cache_path.exists(), "扫描结果必须落盘为 mtime/size 缓存");
        let cache = mgr
            .load_cache(&cache_path)
            .await
            .unwrap()
            .expect("缓存可解析");
        assert!(
            cache.contains_key("a.txt"),
            "未变更文件也进缓存（下次只 stat）"
        );
        assert!(cache.contains_key("b.txt"));
    }

    /// 缺轮末树必须是 `not_found`（而不是别的错误）：展示侧正是靠这个谓词
    /// 决定「回退到全量扫描」——若分类变了，打开会话会直接 500 而不是慢。
    #[tokio::test]
    async fn test_missing_after_tree_is_not_found() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "A");
        mgr.capture("s1", "before").await.unwrap();
        let after = SnapshotManager::after_key("before");
        let err = match mgr.load_tree("s1", &after).await {
            Ok(_) => panic!("缺轮末树时不应读成功"),
            Err(e) => e,
        };
        assert!(
            err.is_not_found(),
            "缺轮末树须为 not_found（展示侧回退扫描的判据），实际：{err}"
        );
    }

    /// 裁剪分流：`trees/` 保留最老 1 棵 + 最近 keep 棵；`after/` 不保留最老。
    ///
    /// 混在一个目录按棵数裁剪会删掉某轮的轮前树却留下它的轮末树（回退断链），
    /// 这条测试锁住「两个目录各自的保留语义」。
    #[tokio::test]
    async fn test_prune_split_keeps_oldest_only_for_trees() {
        let (_dir, mgr) = setup().await;
        std::fs::create_dir_all(mgr.trees_dir("s1")).unwrap();
        std::fs::create_dir_all(mgr.after_dir("s1")).unwrap();
        fn touch(path: &Path, secs: u64) {
            let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
            f.set_times(std::fs::FileTimes::new().set_modified(t))
                .unwrap();
        }
        for (i, name) in ["t0", "t1", "t2", "t3"].iter().enumerate() {
            for dir in [mgr.trees_dir("s1"), mgr.after_dir("s1")] {
                let p = dir.join(format!("{name}.json"));
                std::fs::write(&p, "{}").unwrap();
                touch(&p, 1_000 + i as u64);
            }
        }

        let removed = prune_tree_dir(&mgr.trees_dir("s1"), 2, true).await;
        assert_eq!(removed, 1, "4 棵 → 保留最老 + 最近 2 棵，删 1");
        assert!(
            mgr.trees_dir("s1").join("t0.json").exists(),
            "最老一棵必须保留"
        );
        assert!(!mgr.trees_dir("s1").join("t1.json").exists());
        assert!(mgr.trees_dir("s1").join("t3.json").exists());

        let removed_after = prune_tree_dir(&mgr.after_dir("s1"), 2, false).await;
        assert_eq!(removed_after, 2, "after 不保留最老：4 棵留 2 删 2");
        assert!(!mgr.after_dir("s1").join("t0.json").exists());
        assert!(mgr.after_dir("s1").join("t3.json").exists());
    }

    /// A/B 实测：真实工作区上「旧方式（每文件两次 `tokio::fs` 调用）」vs
    /// 「新方式（每目录一次同步遍历）」的耗时对比。
    ///
    /// 手工跑（不进 CI：依赖本机工作区，耗时随目录规模变化）：
    /// ```text
    /// $env:TIANYAN_BENCH_DIR="F:\work\git\tianyan"
    /// cargo test -p tianyan-core --lib bench_walk_async_vs_sync -- --ignored --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "手工跑：需要 TIANYAN_BENCH_DIR 指向真实工作区"]
    async fn bench_walk_async_vs_sync() {
        /// 旧方式：每个文件两次异步调用（`file_type` + `metadata`）。
        async fn walk_old(dir: &Path, files: &mut usize, dirs: &mut usize) {
            let mut entries = fs::read_dir(dir).await.expect("读目录");
            while let Some(entry) = entries.next_entry().await.expect("迭代目录") {
                let name = entry.file_name().to_string_lossy().to_string();
                if is_bench_excluded(&name) {
                    continue;
                }
                let file_type = entry.file_type().await.expect("file_type");
                if file_type.is_dir() {
                    *dirs += 1;
                    Box::pin(walk_old(&entry.path(), files, dirs)).await;
                } else if file_type.is_file() {
                    let _ = entry.metadata().await.expect("metadata");
                    *files += 1;
                }
            }
        }

        /// 新方式：每个目录一次同步遍历（生产实现 `read_dir_stat`）。
        async fn walk_new(dir: &Path, files: &mut usize, dirs: &mut usize) {
            let entries = read_dir_stat(dir).await.expect("读目录");
            for entry in entries {
                if is_bench_excluded(&entry.name) {
                    continue;
                }
                if entry.is_dir {
                    *dirs += 1;
                    Box::pin(walk_new(&entry.path, files, dirs)).await;
                } else if entry.is_file {
                    *files += 1;
                }
            }
        }

        fn is_bench_excluded(name: &str) -> bool {
            DEFAULT_EXCLUDED_DIRS
                .iter()
                .any(|d| d.eq_ignore_ascii_case(name))
        }

        let Ok(dir) = std::env::var("TIANYAN_BENCH_DIR") else {
            println!("未设置 TIANYAN_BENCH_DIR，跳过");
            return;
        };
        let root = PathBuf::from(dir);

        let (mut files_old, mut dirs_old) = (0usize, 0usize);
        let t_old = std::time::Instant::now();
        walk_old(&root, &mut files_old, &mut dirs_old).await;
        let old_ms = t_old.elapsed().as_millis();

        let (mut files_new, mut dirs_new) = (0usize, 0usize);
        let t_new = std::time::Instant::now();
        walk_new(&root, &mut files_new, &mut dirs_new).await;
        let new_ms = t_new.elapsed().as_millis();

        println!("旧（每文件 2 次异步调用）: {files_old} 文件 / {dirs_old} 目录 = {old_ms} ms");
        println!("新（每目录 1 次同步遍历）: {files_new} 文件 / {dirs_new} 目录 = {new_ms} ms");
        assert_eq!(
            (files_old, dirs_old),
            (files_new, dirs_new),
            "两版必须看到同一批文件与目录（排除规则与递归口径等价）"
        );
        assert!(
            new_ms < old_ms,
            "新的必须更快（旧 {old_ms} ms / 新 {new_ms} ms）"
        );
    }

    /// 全流程分段实测：`capture()` 在真实工作区上的耗时构成
    /// （git 忽略清单 / 遍历 / 读内容写对象 / 写树 / 写缓存）。
    ///
    /// 为什么需要它：`redo_ms` 只给总耗时，猜构成猜错过一次（把 ~50 ms 的调度
    /// 税估成了 200 ms）。这个探针把每一段单独计时，别再靠推算。
    ///
    /// ```text
    /// $env:TIANYAN_BENCH_DIR="F:\work\git\tianyan"
    /// cargo test -p tianyan-core --lib bench_capture_full_pipeline -- --ignored --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "手工跑：需要 TIANYAN_BENCH_DIR 指向真实工作区"]
    async fn bench_capture_full_pipeline() {
        let Ok(dir) = std::env::var("TIANYAN_BENCH_DIR") else {
            println!("未设置 TIANYAN_BENCH_DIR，跳过");
            return;
        };
        let tmp = tempdir().unwrap();
        let mgr = SnapshotManager::new(tmp.path().join("snap"), PathBuf::from(dir));
        let workdir = mgr.workdir.clone();

        // 预热一次（建立 latest 缓存与对象库），随后测「热路径」的分段构成
        let t = std::time::Instant::now();
        mgr.capture("bench", "m1").await.expect("首捕");
        let cold_ms = t.elapsed().as_millis();

        let t = std::time::Instant::now();
        let ignored = mgr.git_ignored_paths(&workdir).await;
        let gitignore_ms = t.elapsed().as_millis();

        let t = std::time::Instant::now();
        let prev_cache = mgr
            .load_cache(&mgr.latest_cache_path("bench"))
            .await
            .unwrap_or(None);
        let load_cache_ms = t.elapsed().as_millis();

        let t = std::time::Instant::now();
        // 与生产路径同口径：T = latest cache 的写入时刻（racy 判据的基准）
        let snapshot_at_ns = cache_write_time_ns(&mgr.latest_cache_path("bench")).await;
        let mut tree = HashMap::new();
        let mut cache = HashMap::new();
        let mut skipped = HashSet::new();
        let mut scan = CaptureScan {
            ignored: &ignored,
            skipped: &mut skipped,
            snapshot_at_ns,
        };
        mgr.walk_and_capture(
            &workdir,
            "",
            &mut tree,
            &mut cache,
            prev_cache.as_ref(),
            &mut scan,
        )
        .await
        .expect("遍历捕获");
        let walk_ms = t.elapsed().as_millis();

        let t = std::time::Instant::now();
        let loaded = LoadedTree {
            files: tree.clone(),
            workdir: Some(SnapshotManager::normalize_workdir(&workdir).await),
            skipped: skipped.clone(),
        };
        SnapshotManager::write_tree_file(&tmp.path().join("snap/bench-tree.json"), &loaded)
            .await
            .expect("写树");
        let write_tree_ms = t.elapsed().as_millis();

        let t = std::time::Instant::now();
        let cache_json = serde_json::to_string(&cache).expect("序列化缓存");
        std::fs::write(tmp.path().join("snap/bench-cache.json"), &cache_json).expect("写缓存");
        let write_cache_ms = t.elapsed().as_millis();

        // 遍历内部的三个「每文件一次」的操作单独立测：对象存在性 stat /
        // git 忽略清单匹配 / 内置排除匹配。它们藏在 `walk_and_capture` 循环里，
        // 不单独计时就只能看到「遍历慢」这一个笼统结论。
        let t = std::time::Instant::now();
        let mut object_hits = 0usize;
        for hash in tree.values() {
            if mgr.object_path(hash).exists() {
                object_hits += 1;
            }
        }
        let exists_ms = t.elapsed().as_millis();

        let t = std::time::Instant::now();
        let mut ignored_hits = 0usize;
        for rel in tree.keys() {
            if path_under(rel, &ignored) {
                ignored_hits += 1;
            }
        }
        let path_under_ms = t.elapsed().as_millis();

        let t = std::time::Instant::now();
        for rel in tree.keys() {
            let name = rel.rsplit('/').next().unwrap_or(rel);
            let _ = mgr.is_excluded(name);
        }
        let is_excluded_ms = t.elapsed().as_millis();

        println!(
            "文件 {} / 首捕(冷) {cold_ms} ms / 热路径: gitignore {gitignore_ms} + load_cache {load_cache_ms} \
             + walk {walk_ms} + 写树 {write_tree_ms} + 写缓存 {write_cache_ms} ms\n\
             walk 内的每文件操作: 对象存在性 {exists_ms} ms({object_hits} 命中) / \
             path_under {path_under_ms} ms({ignored_hits} 命中) / is_excluded {is_excluded_ms} ms",
            tree.len(),
        );
        // 探针不做吞吐门禁（机器差异大），只断言「跑通了、确实纳入了文件」。
        // 分段数字靠打印看：哪一段冒尖，那一段就是下一个优化点。
        assert!(
            !tree.is_empty() && walk_ms > 0,
            "遍历没有产出（文件 {} / walk {walk_ms} ms）",
            tree.len()
        );
    }

    /// `read_dir_stat_sync`：一次同步遍历必须把「类型 / 长度 / mtime / 完整路径」
    /// 全部采到位——这四个字段是上游所有判断的依据（目录要递归、超大文件要跳过、
    /// mtime+size 决定能否复用缓存哈希）。
    ///
    /// 回归背景：遍历从「每文件两次 `tokio::fs` 调用」改成「每目录一次同步遍历」
    /// （见 `read_dir_stat`），信息面必须一个不少，否则缓存短路与超大文件判断
    /// 会静默失效。
    #[test]
    fn test_read_dir_stat_reports_type_size_and_mtime() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/inner.txt"), "xy").unwrap();

        let entries = read_dir_stat_sync(dir.path()).unwrap();
        assert_eq!(entries.len(), 2, "应读到文件 + 目录各一条");

        let file = entries
            .iter()
            .find(|e| e.name == "a.txt")
            .expect("应包含 a.txt");
        assert!(file.is_file && !file.is_dir, "普通文件类型判定");
        assert_eq!(file.len, 5, "长度必须采到（缓存按 size 短路）");
        assert!(file.mtime_ns > 0, "mtime 必须采到（缓存按 mtime 短路）");
        assert_eq!(file.path, dir.path().join("a.txt"), "路径应是完整路径");

        let sub = entries
            .iter()
            .find(|e| e.name == "sub")
            .expect("应包含 sub");
        assert!(sub.is_dir && !sub.is_file, "目录类型判定");
        assert_eq!((sub.len, sub.mtime_ns), (0, 0), "目录不求长度与 mtime");
    }

    #[test]
    fn test_with_workdir_swaps_workdir_keeps_root() {
        // 会话级工作区：with_workdir 克隆出绑定不同目录的实例（root/excludes 共享）
        let mgr = SnapshotManager::new(PathBuf::from("root-a"), PathBuf::from("ws-a"));
        let other = mgr.with_workdir(PathBuf::from("ws-b"));
        assert_eq!(other.root(), Path::new("root-a"), "root 应共享");
        assert_eq!(other.workdir(), Path::new("ws-b"), "workdir 应替换");
        assert_eq!(mgr.workdir(), Path::new("ws-a"), "原实例不受影响");
    }

    /// `.gitignore` 指纹：规则文件变了才变、没变就稳定（忽略清单缓存的失效依据）。
    ///
    /// 回归背景：此前只有 60 秒 TTL——用户回退距上一轮捕获超过一分钟就要重新
    /// spawn 一次 `git ls-files`（实测该仓库单次 100–200 ms，在几百毫秒的回退
    /// 总耗时里占相当一块），而 `.gitignore` 实际上几乎从不改。
    #[tokio::test]
    async fn test_gitignore_stamp_tracks_rule_files() {
        let (_dir, mgr) = setup().await;

        let none = SnapshotManager::gitignore_stamp(&mgr.workdir).await;
        assert_eq!(
            none,
            SnapshotManager::gitignore_stamp(&mgr.workdir).await,
            "同一状态指纹必须稳定（否则缓存永远不命中）"
        );

        write(&mgr.workdir, ".gitignore", "target/\n");
        let created = SnapshotManager::gitignore_stamp(&mgr.workdir).await;
        assert_ne!(created, none, "新增 .gitignore 应改变指纹");

        // 改动内容（长度与 mtime 都变）→ 指纹必须变，否则忽略清单不会失效
        std::thread::sleep(std::time::Duration::from_millis(10));
        write(
            &mgr.workdir,
            ".gitignore",
            "target/\ndist/\nnode_modules/\n",
        );
        let changed = SnapshotManager::gitignore_stamp(&mgr.workdir).await;
        assert_ne!(changed, created, "规则文件改动应改变指纹");
        assert_eq!(
            changed,
            SnapshotManager::gitignore_stamp(&mgr.workdir).await,
            "未改动时指纹应稳定"
        );
    }

    #[tokio::test]
    async fn test_capture_and_restore_modified_file() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "原始内容");

        mgr.capture("s1", "0").await.unwrap();
        write(&mgr.workdir, "a.txt", "被修改的内容");
        mgr.capture("s1", "1").await.unwrap();

        let restored = mgr.restore("s1", "0").await.unwrap().touched();
        assert_eq!(restored, 1);
        assert_eq!(read(&mgr.workdir, "a.txt"), "原始内容");
    }

    #[tokio::test]
    async fn test_restore_deletes_added_files() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "原始内容");
        mgr.capture("s1", "0").await.unwrap();

        write(&mgr.workdir, "new.txt", "新增文件");
        mgr.capture("s1", "1").await.unwrap();

        let restored = mgr.restore("s1", "0").await.unwrap().touched();
        assert_eq!(restored, 1);
        assert!(!mgr.workdir.join("new.txt").exists());
    }

    #[tokio::test]
    async fn test_restore_recovers_deleted_file() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "keep.txt", "保留");
        write(&mgr.workdir, "gone.txt", "将被删除");
        mgr.capture("s1", "0").await.unwrap();

        std::fs::remove_file(mgr.workdir.join("gone.txt")).unwrap();
        mgr.capture("s1", "1").await.unwrap();

        let restored = mgr.restore("s1", "0").await.unwrap().touched();
        assert_eq!(restored, 1);
        assert_eq!(read(&mgr.workdir, "gone.txt"), "将被删除");
    }

    #[tokio::test]
    async fn test_excluded_dirs_not_snapshotted() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "src/main.rs", "fn main() {}");
        write(&mgr.workdir, "node_modules/pkg/index.js", "ignored");
        write(&mgr.workdir, "target/debug/app", "ignored");

        mgr.capture("s1", "0").await.unwrap();
        let tree = mgr.load_tree("s1", "0").await.unwrap().files;
        assert!(tree.contains_key("src/main.rs"));
        assert!(!tree.contains_key("node_modules/pkg/index.js"));
        assert!(!tree.contains_key("target/debug/app"));
    }

    #[tokio::test]
    async fn test_large_files_skipped() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "small.txt", "small");
        let big = vec![b'x'; (DEFAULT_MAX_FILE_BYTES + 1) as usize];
        std::fs::write(mgr.workdir.join("big.bin"), big).unwrap();

        mgr.capture("s1", "0").await.unwrap();
        let tree = mgr.load_tree("s1", "0").await.unwrap().files;
        assert!(tree.contains_key("small.txt"));
        assert!(!tree.contains_key("big.bin"));
    }

    #[tokio::test]
    async fn test_capture_after_no_changes_is_cheap() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "内容");
        mgr.capture("s1", "0").await.unwrap();

        // 无变化时再次捕获,对象库不应新增对象
        let objects_before = count_files(&mgr.root.join("objects"));
        mgr.capture("s1", "1").await.unwrap();
        let objects_after = count_files(&mgr.root.join("objects"));
        assert_eq!(objects_before, objects_after);
    }

    #[tokio::test]
    async fn test_redo_roundtrip() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "原始");
        mgr.capture("s1", "0").await.unwrap();

        // 模拟消息0修改文件
        write(&mgr.workdir, "a.txt", "v1");
        mgr.capture("s1", "1").await.unwrap();

        // 回退:保存 redo(当前=v1) + 恢复快照0(原始)
        mgr.save_redo("s1", "msg_1").await.unwrap();
        assert!(mgr.has_redo("s1", "msg_1").await);
        mgr.restore("s1", "0").await.unwrap().touched();
        assert_eq!(read(&mgr.workdir, "a.txt"), "原始");

        // 重做:恢复 v1。**只验证文件那一半**——被回退的消息不再另存副本，
        // 消息层由会话可见水位承担（ADR-056，见 session::store 的水位测试）
        let report = mgr.restore_redo_tree("s1", "msg_1").await.unwrap();
        assert_eq!(report.touched(), 1);
        assert_eq!(read(&mgr.workdir, "a.txt"), "v1");

        // 重做树一次性:消费即删；再次恢复是**空报告**而非错误
        // （消息层可能仍可重做，缺树不该把整个重做判失败）
        assert!(!mgr.has_redo("s1", "msg_1").await);
        assert_eq!(
            mgr.restore_redo_tree("s1", "msg_1")
                .await
                .unwrap()
                .touched(),
            0
        );
    }

    /// 读取对象库中指定哈希的原始字节（不做解压）。
    fn object_bytes(mgr: &SnapshotManager, hash: &str) -> Vec<u8> {
        std::fs::read(
            mgr.root
                .join("objects")
                .join(&hash[..2])
                .join(format!("{}.bin", hash)),
        )
        .unwrap()
    }

    /// 手动写入 legacy 未压缩对象（模拟旧版本快照库）。
    fn write_object_raw(mgr: &SnapshotManager, hash: &str, bytes: &[u8]) {
        let path = mgr
            .root
            .join("objects")
            .join(&hash[..2])
            .join(format!("{}.bin", hash));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[tokio::test]
    async fn test_compressed_object_roundtrip() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "原始内容");

        mgr.capture("s1", "0").await.unwrap();
        let tree = mgr.load_tree("s1", "0").await.unwrap().files;
        let hash = tree.get("a.txt").unwrap();

        // 对象文件必须是 gzip 流（魔数 0x1f 0x8b）
        let bytes = object_bytes(&mgr, hash);
        assert_eq!(&bytes[..2], &[0x1f, 0x8b], "对象应以 gzip 魔数开头");

        // 删除工作区文件后恢复 → 逐字节一致
        std::fs::remove_file(mgr.workdir.join("a.txt")).unwrap();
        let restored = mgr.restore("s1", "0").await.unwrap().touched();
        assert_eq!(restored, 1);
        assert_eq!(read(&mgr.workdir, "a.txt"), "原始内容");
    }

    #[tokio::test]
    async fn test_legacy_raw_object_still_readable() {
        let (_dir, mgr) = setup().await;
        let content = "遗留未压缩对象内容";
        // 手动构造 legacy 对象库:raw 字节 + sha256 文件名,不经 gzip
        let hash = hex_sha256(content.as_bytes());
        write_object_raw(&mgr, &hash, content.as_bytes());
        let mut tree: SnapshotTree = HashMap::new();
        tree.insert("legacy.txt".to_string(), hash);
        let tree_dir = mgr.trees_dir("s1");
        std::fs::create_dir_all(&tree_dir).unwrap();
        std::fs::write(
            tree_dir.join("0.json"),
            serde_json::to_string(&tree).unwrap(),
        )
        .unwrap();
        // 工作区写入不同内容,触发真实恢复路径
        write(&mgr.workdir, "legacy.txt", "不同内容");

        let restored = mgr.restore("s1", "0").await.unwrap().touched();
        assert_eq!(restored, 1);
        assert_eq!(read(&mgr.workdir, "legacy.txt"), "遗留未压缩对象内容");
    }

    #[tokio::test]
    async fn test_compression_ratio() {
        let (_dir, mgr) = setup().await;
        let content = "hello world\n".repeat(5000);
        std::fs::write(mgr.workdir.join("rep.txt"), &content).unwrap();

        mgr.capture("s1", "0").await.unwrap();
        let tree = mgr.load_tree("s1", "0").await.unwrap().files;
        let hash = tree.get("rep.txt").unwrap();
        let stored = object_bytes(&mgr, hash);

        assert!(
            stored.len() < content.len(),
            "压缩后 {} 字节应小于原始 {} 字节",
            stored.len(),
            content.len()
        );
    }

    #[tokio::test]
    async fn test_dedup_semantics_preserved() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "跨会话相同内容");
        mgr.capture("s1", "0").await.unwrap();
        mgr.capture("s2", "0").await.unwrap();

        // 跨会话全局去重:同内容只存一个对象（基于 raw 字节 sha256）
        assert_eq!(count_files(&mgr.root.join("objects")), 1);
    }

    #[tokio::test]
    async fn test_mixed_store_restores() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "comp.txt", "压缩对象内容");
        write(&mgr.workdir, "raw.txt", "原始对象内容");
        mgr.capture("s1", "0").await.unwrap();

        let tree = mgr.load_tree("s1", "0").await.unwrap().files;
        // 把 raw.txt 的对象替换为 legacy 未压缩字节 → 混合存储
        let raw_hash = tree.get("raw.txt").unwrap();
        write_object_raw(&mgr, raw_hash, "原始对象内容".as_bytes());

        write(&mgr.workdir, "comp.txt", "修改1");
        write(&mgr.workdir, "raw.txt", "修改2");

        let restored = mgr.restore("s1", "0").await.unwrap().touched();
        assert_eq!(restored, 2);
        assert_eq!(read(&mgr.workdir, "comp.txt"), "压缩对象内容");
        assert_eq!(read(&mgr.workdir, "raw.txt"), "原始对象内容");
    }

    #[tokio::test]
    async fn test_gc_missing_root_is_noop() {
        // 新数据目录（尚无任何快照）时 root 不存在：GC 应为空操作成功，
        // 而非报错——否则 scheduler 的 snapshot_gc 任务在全新安装上持续失败。
        let dir = tempdir().unwrap();
        let workdir = dir.path().join("work");
        let missing_root = dir.path().join("snapshots"); // 故意不创建
        std::fs::create_dir_all(&workdir).unwrap();
        let mgr = SnapshotManager::new(missing_root, workdir);

        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.objects_removed, 0);
        assert_eq!(stats.objects_retained, 0);
        assert_eq!(stats.cache_files_removed, 0);
        assert_eq!(stats.total_objects, 0);
    }

    /// P1-14 回归：树文件损坏时跳过本轮 GC 清扫（防误删活对象）。
    #[tokio::test]
    async fn test_gc_skips_sweep_when_tree_corrupt() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "活内容");
        mgr.capture("s1", "0").await.unwrap();
        let objects_before = count_files(&mgr.root.join("objects"));
        assert!(objects_before > 0, "前置：应有对象");

        // 破坏树文件（模拟断电半写 / 磁盘损坏）
        let tree_path = mgr.trees_dir("s1").join("0.json");
        std::fs::write(&tree_path, "{ 损坏的 JSON").unwrap();

        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.objects_removed, 0, "损坏树时应跳过清扫");
        assert_eq!(
            count_files(&mgr.root.join("objects")),
            objects_before,
            "活对象不得被误删"
        );
    }

    /// P1-14 回归：对象缺失时先校验后动手（不得半恢复工作区）。
    #[tokio::test]
    async fn test_restore_aborts_before_writing_when_object_missing() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "旧内容");
        mgr.capture("s1", "0").await.unwrap();

        // 目标树：a.txt（对象存在）+ ghost.txt（对象不存在）
        let a_hash = {
            let tree = mgr.load_tree("s1", "0").await.unwrap().files;
            tree.get("a.txt").cloned().unwrap()
        };
        let mut target: SnapshotTree = HashMap::new();
        target.insert("a.txt".to_string(), a_hash);
        target.insert("ghost.txt".to_string(), "0".repeat(64));

        // 改动工作区 a.txt（使恢复必须写 a.txt）
        write(&mgr.workdir, "a.txt", "新内容");

        let err = mgr
            .restore_tree(
                &LoadedTree {
                    files: target,
                    workdir: None,
                    skipped: HashSet::new(),
                },
                &mgr.workdir,
                None,
                None,
            )
            .await
            .expect_err("对象缺失应中止恢复");
        assert!(err.to_string().contains("对象缺失"), "错误信息: {err}");
        assert_eq!(
            read(&mgr.workdir, "a.txt"),
            "新内容",
            "中止发生在任何写入之前（工作区未被改动）"
        );
    }

    /// 增量缓存（回退 / 重做加速）：恢复路径按 mtime/size 复用缓存哈希，但
    /// **内容变更必须被检测**（缓存陈旧不得导致漏恢复）。
    #[tokio::test]
    async fn test_restore_with_incremental_cache_still_detects_change() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "v1");
        mgr.capture("s1", "0").await.unwrap(); // 建立 latest 缓存

        // 修改（mtime/size 变化）→ 恢复必须检测到差异并写回 v1，不得因缓存漏掉
        write(&mgr.workdir, "a.txt", "v2-longer");
        let restored = mgr.restore("s1", "0").await.unwrap().touched();
        assert!(restored >= 1, "内容变更应被检测并恢复");
        assert_eq!(read(&mgr.workdir, "a.txt"), "v1");

        // 再次恢复（当前内容 == 目标树）：无差异 → 不应写文件、内容不变
        let restored_again = mgr.restore("s1", "0").await.unwrap().touched();
        assert_eq!(read(&mgr.workdir, "a.txt"), "v1");
        assert_eq!(restored_again, 0, "无差异时不应写文件");
    }

    /// P1-14：快照树/缓存原子写（不留 .tmp 残留，落盘可解析）。
    #[tokio::test]
    async fn test_capture_tree_uses_atomic_write() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "内容");
        mgr.capture("s1", "0").await.unwrap();

        let trees = mgr.trees_dir("s1");
        let mut names: Vec<String> = std::fs::read_dir(&trees)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert!(
            !names.iter().any(|n| n.ends_with(".tmp")),
            "不应残留临时文件: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "0.json"),
            "树文件应落盘: {names:?}"
        );
        let raw = std::fs::read_to_string(trees.join("0.json")).unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(&raw).is_ok());
    }

    #[tokio::test]
    async fn test_gc_removes_unreferenced_objects() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "keep.txt", "保留内容");
        mgr.capture("s1", "0").await.unwrap();
        write(&mgr.workdir, "drop.txt", "将被丢弃的内容");
        mgr.capture("s2", "0").await.unwrap();

        // 模拟删除会话 s2:整个 trees 目录被移除
        std::fs::remove_dir_all(mgr.trees_dir("s2")).unwrap();

        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.objects_removed, 1);
        assert_eq!(stats.objects_retained, 1);
        assert_eq!(stats.total_objects, 2);
        assert_eq!(count_files(&mgr.root.join("objects")), 1);
    }

    /// T1-12：删会话必须清理 `snapshots/{id}`（此前目录残留、GC 视为可达
    /// → 磁盘单调增长）；清理后该会话独占的对象可被 GC 回收。
    #[tokio::test]
    async fn test_remove_session_deletes_snapshot_dir_and_unblocks_gc() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "会话独占内容");
        mgr.capture("s1", "0").await.unwrap();
        assert!(mgr.root.join("s1").is_dir());

        // 会话仍在：对象可达，不得回收
        let before = mgr.gc().await.unwrap();
        assert!(before.total_objects >= 1);
        assert_eq!(before.objects_removed, 0, "有会话引用时不得回收");

        mgr.remove_session("s1").await.unwrap();
        assert!(!mgr.root.join("s1").exists(), "会话快照目录应被删除");

        // 引用已移除 → GC 回收
        let after = mgr.gc().await.unwrap();
        assert!(after.objects_removed >= 1, "删会话后其对象应可回收");
        assert_eq!(after.objects_removed, after.total_objects);
    }

    /// T1-12：清理幂等（重复删除 / 从未产生快照均成功）；非法 ID 仍拒绝。
    #[tokio::test]
    async fn test_remove_session_is_idempotent_and_validates_id() {
        let (_dir, mgr) = setup().await;
        mgr.remove_session("never").await.unwrap();
        mgr.remove_session("never").await.unwrap();
        assert!(mgr.remove_session("../escape").await.is_err());
    }

    /// T1-12 卫生：GC 清理既无树也无重做数据的空会话目录。
    #[tokio::test]
    async fn test_gc_removes_empty_session_dirs() {
        let (_dir, mgr) = setup().await;
        let empty_dir = mgr.root.join("ghost");
        std::fs::create_dir_all(empty_dir.join("trees")).unwrap();

        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.session_dirs_removed, 1);
        assert!(!empty_dir.exists(), "空会话目录应被清理");
    }

    #[tokio::test]
    async fn test_gc_keeps_shared_objects() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "same.txt", "跨会话共享内容");
        mgr.capture("s1", "0").await.unwrap();
        mgr.capture("s2", "0").await.unwrap();

        // 删除会话 s2 的树,但对象仍被 s1 引用（内容寻址全局共享）
        std::fs::remove_dir_all(mgr.trees_dir("s2")).unwrap();

        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.objects_removed, 0);
        assert!(stats.objects_retained >= 1);
        assert_eq!(count_files(&mgr.root.join("objects")), 1);
    }

    #[tokio::test]
    async fn test_gc_removes_orphaned_redo_cache() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "原始");
        mgr.capture("s1", "0").await.unwrap();

        // 成对存在（对照组）：tree + cache 都有 → GC 不该删
        mgr.save_redo("s1", "msg_1").await.unwrap();
        let redo_dir = mgr.redo_dir("s1");
        assert!(redo_dir.join("tree-msg_1.json").exists());
        assert!(redo_dir.join("tree-msg_1.cache.json").exists());
        // 孤儿 cache：tree 已不在（重做消费后 / 旧版本残留 / 崩在清理中途）。
        // 重做只删 tree、不删 cache（cache 是下次捕获的加速副产物），所以孤儿
        // cache 是**常态**，必须由 GC 兜底。
        std::fs::write(redo_dir.join("tree-orphan.cache.json"), "{}").unwrap();

        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.cache_files_removed, 1);
        assert!(!redo_dir.join("tree-orphan.cache.json").exists());
        assert!(
            redo_dir.join("tree-msg_1.cache.json").exists(),
            "匹配的重做缓存不应被删除"
        );
        assert!(redo_dir.join("tree-msg_1.json").exists());
    }

    #[tokio::test]
    async fn test_gc_idempotent() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "内容");
        mgr.capture("s1", "0").await.unwrap();

        mgr.gc().await.unwrap();
        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.objects_removed, 0);
        assert_eq!(stats.cache_files_removed, 0);
    }

    #[tokio::test]
    async fn test_gc_keeps_all_live_trees() {
        let (_dir, mgr) = setup().await;
        // 三次写入用**不同长度**的内容：快照缓存按 mtime+size 复用 hash
        // （`walk_and_capture`），同毫秒内写入同长度内容会命中缓存 → 对象数偏少
        // → 本测试在 Linux（mtime 毫秒截断）不稳定（CI 实测 left=2/right=3）。
        // 本测试验证的是 GC 保留全部 live 对象，与缓存复用无关，用不同长度规避。
        write(&mgr.workdir, "a.txt", "v0");
        mgr.capture("s1", "0").await.unwrap();
        write(&mgr.workdir, "a.txt", "v1-长一点");
        mgr.capture("s1", "1").await.unwrap();
        write(&mgr.workdir, "a.txt", "v2-再长一点的内容");
        mgr.capture("s1", "2").await.unwrap();
        mgr.save_redo("s1", "msg_0").await.unwrap();

        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.objects_removed, 0);
        assert_eq!(stats.objects_retained, 3);
        assert_eq!(count_files(&mgr.root.join("objects")), 3);
    }

    fn count_files(dir: &Path) -> usize {
        if !dir.exists() {
            return 0;
        }
        let mut count = 0;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = std::fs::read_dir(&d) {
                for entry in rd.flatten() {
                    if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        stack.push(entry.path());
                    } else {
                        count += 1;
                    }
                }
            }
        }
        count
    }

    // ─── diff 测试 ────────────────────────────────────────────

    #[tokio::test]
    async fn test_diff_unchanged_is_empty() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "内容");
        mgr.capture("s1", "0").await.unwrap();

        let result = mgr.diff("s1", "0").await.unwrap();
        assert_eq!(result.files.len(), 0);
        assert_eq!(result.session_id, "s1");
        assert_eq!(result.key, "0");
    }

    #[tokio::test]
    async fn test_diff_modified_file_hunks() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "a\nb\nc\nd\n");
        mgr.capture("s1", "0").await.unwrap();
        write(&mgr.workdir, "a.txt", "a\nX\nc\nd\n");

        let result = mgr.diff("s1", "0").await.unwrap();
        assert_eq!(result.files.len(), 1);
        let file = &result.files[0];
        assert_eq!(file.path, "a.txt");
        assert_eq!(file.status, "modified");
        assert_eq!(file.hunks.len(), 1, "单处修改应生成一个 hunk");
        assert!(file.hunks[0].old_len >= 1);
        assert!(file.hunks[0].new_len >= 1);
        assert_eq!(file.old_lines, 4);
        assert_eq!(file.new_lines, 4);
        assert!(
            file.unified.contains("-b"),
            "unified diff 应包含删除行 -b: {}",
            file.unified
        );
        assert!(
            file.unified.contains("+X"),
            "unified diff 应包含新增行 +X: {}",
            file.unified
        );
    }

    #[tokio::test]
    async fn test_diff_added_file() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "keep.txt", "保留");
        mgr.capture("s1", "0").await.unwrap();
        write(&mgr.workdir, "new.txt", "新增内容");

        let result = mgr.diff("s1", "0").await.unwrap();
        assert_eq!(result.files.len(), 1);
        let file = &result.files[0];
        assert_eq!(file.path, "new.txt");
        assert_eq!(file.status, "added");
        assert_eq!(file.old_lines, 0);
        assert!(file.new_lines >= 1);
        assert!(file.hunks.is_empty());
    }

    #[tokio::test]
    async fn test_diff_removed_file() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "gone.txt", "将被删除");
        mgr.capture("s1", "0").await.unwrap();
        std::fs::remove_file(mgr.workdir.join("gone.txt")).unwrap();

        let result = mgr.diff("s1", "0").await.unwrap();
        assert_eq!(result.files.len(), 1);
        let file = &result.files[0];
        assert_eq!(file.path, "gone.txt");
        assert_eq!(file.status, "removed");
        assert!(file.old_lines >= 1);
        assert_eq!(file.new_lines, 0);
        assert!(file.hunks.is_empty());
    }

    #[tokio::test]
    async fn test_diff_binary_file() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "bin.dat", "text content");
        mgr.capture("s1", "0").await.unwrap();
        std::fs::write(mgr.workdir.join("bin.dat"), [0u8, 1, 2, 3, 0]).unwrap();

        let result = mgr.diff("s1", "0").await.unwrap();
        assert_eq!(result.files.len(), 1);
        let file = &result.files[0];
        assert_eq!(file.path, "bin.dat");
        assert_eq!(file.status, "binary");
        assert!(file.hunks.is_empty());
        assert!(file.unified.is_empty());
        assert_eq!(file.old_lines, 0);
        assert_eq!(file.new_lines, 0);
    }

    #[tokio::test]
    async fn test_diff_missing_snapshot_errors() {
        let (_dir, mgr) = setup().await;
        let err = mgr.diff("s1", "0").await.unwrap_err();
        assert!(
            err.to_string().contains("快照"),
            "错误信息应包含「快照」: {err}"
        );
    }

    /// 快照键 = 消息 ID（稳定），不是位置编号。
    ///
    /// 判别力：若实现退回"按位置编号命名"（`{index}.json`），`trees/` 下会出现
    /// 数字文件名而非 `msg_*.json` → 本测试红。
    #[tokio::test]
    async fn test_snapshot_key_is_message_id_not_position() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "v1");
        mgr.capture("s1", "msg_1758000000000_1").await.unwrap();

        let trees = mgr.trees_dir("s1");
        assert!(
            trees.join("msg_1758000000000_1.json").exists(),
            "快照文件应以消息 ID 命名"
        );
        assert!(
            !trees.join("0.json").exists(),
            "不得以位置编号命名（位置会因删除/回退重排）"
        );

        // 键原样可定位（回退按消息 ID 恢复该消息处理前的工作区）
        // 注意：改写用**不同长度**内容——快照缓存按 mtime+size 复用 hash，
        // 同长度改写会依赖"mtime 变化"（CI/Linux 毫秒截断下同毫秒即误判，
        // 与"键 = 消息 ID"的本测试意图无关；同 `test_gc_keeps_all_live_trees`
        // 的规避手法）。
        write(&mgr.workdir, "a.txt", "v2-changed");
        let restored = mgr
            .restore("s1", "msg_1758000000000_1")
            .await
            .unwrap()
            .touched();
        assert_eq!(restored, 1);
        assert_eq!(read(&mgr.workdir, "a.txt"), "v1");
    }

    /// 缓存复用改由单一 latest 指针承担（键不再是递增编号）。
    #[tokio::test]
    async fn test_latest_cache_pointer_supports_reuse() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "v1");
        mgr.capture("s1", "msg_A").await.unwrap();
        assert!(
            mgr.latest_cache_path("s1").exists(),
            "捕获后应写入 latest 缓存指针（下一次捕获复用 mtime/size）"
        );

        write(&mgr.workdir, "b.txt", "v2");
        mgr.capture("s1", "msg_B").await.unwrap();
        let tree = mgr.load_tree("s1", "msg_B").await.unwrap().files;
        assert!(tree.contains_key("b.txt"), "第二次捕获的树应完整");
        assert!(tree.contains_key("a.txt"));

        // 缓存指针不在 trees/ 下（GC 的树收集会把它误当快照树解析）
        assert!(
            !mgr.trees_dir("s1").join("latest.cache.json").exists(),
            "缓存指针不得落在 trees/ 目录内"
        );
    }

    // ─── 回退删除护栏（数据安全）────────────────────────────────

    /// 环境是否有 git（`.gitignore` 相关测试的唯一外部依赖，缺失即跳过）。
    async fn git_available(workdir: &Path) -> bool {
        let _ = workdir;
        crate::executor::command::hide_console_window(tokio::process::Command::new("git"))
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// 护栏 1（工作目录）：快照捕获在 A、恢复到 B → 一律不删。
    ///
    /// ADR-015 允许会话改绑工作区，`with_workdir` 可绑到任意目录；无此护栏时
    /// 「B 里的文件都不在 A 的树里」会被当成新增，最坏清空 B。
    #[tokio::test]
    async fn test_restore_keeps_files_when_workdir_changed() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "A 的文件");
        mgr.capture("s1", "0").await.unwrap();

        // 另一个工作目录：内容完全不同（模拟会话改绑工作区）
        let other = mgr.workdir.parent().unwrap().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("b.txt"), "B 的文件").unwrap();

        let tree = mgr.load_tree("s1", "0").await.unwrap();
        let report = mgr.restore_tree(&tree, &other, None, None).await.unwrap();
        assert_eq!(report.deletion_suppressed, 1, "归属不符 → 一个都不删");
        assert!(other.join("b.txt").exists(), "B 的文件必须保留");
        assert!(
            report
                .suppression_reason
                .as_deref()
                .unwrap_or_default()
                .contains("另一工作目录"),
            "原因须可读：{:?}",
            report.suppression_reason
        );
    }

    /// 护栏 2（空树）：`{}` 也是合法 JSON——树为空时绝不删除。
    #[tokio::test]
    async fn test_restore_keeps_files_when_tree_empty() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "内容");
        write(&mgr.workdir, "b.txt", "另一个文件");

        let tree = LoadedTree {
            files: SnapshotTree::new(),
            workdir: None,
            skipped: HashSet::new(),
        };
        let report = mgr
            .restore_tree(&tree, &mgr.workdir, None, None)
            .await
            .unwrap();
        assert_eq!(report.deletion_suppressed, 2, "空树 → 两个文件都保留");
        assert_eq!(report.deleted, 0);
        assert!(mgr.workdir.join("a.txt").exists());
        assert!(mgr.workdir.join("b.txt").exists());
    }

    /// 护栏 3（属主）：捕获时未纳入的路径（`.gitignore` / 超大 / 读取失败）
    /// 在回退时**不得**被当成新增删除；同目录下未记录的候选照常删。
    #[tokio::test]
    async fn test_restore_keeps_paths_skipped_at_capture() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "src/main.rs", "fn main() {}");
        mgr.capture("s1", "0").await.unwrap();
        // 捕获时被忽略的目录，在回退点之后产生文件
        write(&mgr.workdir, "dist/bundle.js", "built");
        write(&mgr.workdir, "dist/sub/chunk.js", "built2");
        // 同一轮里没被忽略的新增文件 → 仍应被删除（护栏不能把回退变成不动）
        write(&mgr.workdir, "src/added.rs", "new");

        let mut tree = mgr.load_tree("s1", "0").await.unwrap();
        tree.skipped.insert("dist".to_string());
        let report = mgr
            .restore_tree(&tree, &mgr.workdir, None, None)
            .await
            .unwrap();
        assert_eq!(
            report.deletion_suppressed, 2,
            "dist/ 下两个文件属主不明 → 保留"
        );
        assert_eq!(report.deleted, 1, "src/added.rs 归属明确 → 删除");
        assert!(mgr.workdir.join("dist/bundle.js").exists());
        assert!(mgr.workdir.join("dist/sub/chunk.js").exists());
        assert!(!mgr.workdir.join("src/added.rs").exists());
    }

    /// 护栏 4（上限）：纯函数判定——等于上限放行、超一个即全抑制。
    #[test]
    fn test_deletion_plan_upper_bound() {
        let tree = LoadedTree {
            files: HashMap::from([("a.txt".to_string(), "h".to_string())]),
            workdir: None,
            skipped: HashSet::new(),
        };
        let names: Vec<String> = (0..=MAX_DELETIONS_LEGACY)
            .map(|i| format!("f{i}.txt"))
            .collect();

        let at_limit: Vec<&String> = names[..MAX_DELETIONS_LEGACY].iter().collect();
        let plan = SnapshotManager::deletion_plan(&tree, "/w", &at_limit);
        assert_eq!(plan.allowed.len(), MAX_DELETIONS_LEGACY, "等于上限应放行");
        assert!(plan.reason.is_none());

        let over: Vec<&String> = names.iter().collect();
        let plan = SnapshotManager::deletion_plan(&tree, "/w", &over);
        assert!(plan.allowed.is_empty(), "超上限应全抑制");
        assert_eq!(plan.suppressed, MAX_DELETIONS_LEGACY + 1);
        assert!(plan.reason.as_deref().unwrap_or_default().contains("上限"));
    }

    /// 改造 3：只清理**本次删除造成**的空目录——工作区原有的空目录必须留下
    /// （旧实现遍历全树删空目录，用户有意保留的占位目录会被一并删掉）。
    #[tokio::test]
    async fn test_prune_keeps_unrelated_empty_dirs() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "src/main.rs", "fn main() {}");
        // 工作区原有的空目录（无文件 → 不在快照里，也不该被删）
        std::fs::create_dir_all(mgr.workdir.join("keep/empty")).unwrap();
        mgr.capture("s1", "0").await.unwrap();
        // 回退点之后新增的文件：其父目录链应被清理
        write(&mgr.workdir, "gen/deep/out.txt", "x");

        mgr.restore("s1", "0").await.unwrap();
        assert!(
            !mgr.workdir.join("gen").exists(),
            "新增文件的空目录链应被清理"
        );
        assert!(
            mgr.workdir.join("keep/empty").is_dir(),
            "工作区原有的空目录必须保留"
        );
    }

    /// 改造 1：`.gitignore` 命中的目录不进快照（目录级剪枝）且记入 skipped 属主。
    ///
    /// 依赖真实 git；不可用时打印原因并跳过（不伪造实现）。
    #[tokio::test]
    async fn test_gitignored_dir_not_snapshotted() {
        let (_dir, mgr) = setup().await;
        if !git_available(&mgr.workdir).await {
            eprintln!("跳过 test_gitignored_dir_not_snapshotted：环境无 git");
            return;
        }
        std::fs::write(mgr.workdir.join(".gitignore"), "dist/\n*.log\n").unwrap();
        write(&mgr.workdir, "src/main.rs", "fn main() {}");
        write(&mgr.workdir, "dist/bundle.js", "built");
        write(&mgr.workdir, "debug.log", "log");
        let ok = crate::executor::command::hide_console_window(tokio::process::Command::new("git"))
            .arg("init")
            .arg("-q")
            .arg(&mgr.workdir)
            .stdin(std::process::Stdio::null())
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "git init 应成功");

        mgr.capture("s1", "0").await.unwrap();
        let tree = mgr.load_tree("s1", "0").await.unwrap();
        assert!(tree.files.contains_key("src/main.rs"));
        assert!(
            !tree.files.contains_key("dist/bundle.js"),
            ".gitignore 目录不应进入快照: {:?}",
            tree.files.keys().collect::<Vec<_>>()
        );
        assert!(!tree.files.contains_key("debug.log"));
        assert!(
            tree.skipped.contains("dist"),
            "被忽略目录应记入 skipped 属主: {:?}",
            tree.skipped
        );
        assert!(tree.skipped.contains("debug.log"));
    }

    /// 旧格式（v1 裸 map）兼容：仍可恢复、仍按语义删除（上限走 legacy 值）。
    #[tokio::test]
    async fn test_legacy_v1_tree_still_restores_and_deletes() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "旧内容");
        mgr.capture("s1", "0").await.unwrap();

        // 用 v1 格式重写树文件（模拟升级前落盘的树）
        let files = mgr.load_tree("s1", "0").await.unwrap().files;
        std::fs::write(
            mgr.trees_dir("s1").join("0.json"),
            serde_json::to_string(&files).unwrap(),
        )
        .unwrap();

        write(&mgr.workdir, "a.txt", "新内容");
        write(&mgr.workdir, "new.txt", "回退点后新增");
        let report = mgr.restore("s1", "0").await.unwrap();
        assert_eq!(read(&mgr.workdir, "a.txt"), "旧内容");
        assert!(!mgr.workdir.join("new.txt").exists(), "v1 树仍按语义删除");
        assert_eq!(report.written, 1);
        assert_eq!(report.deleted, 1);
        assert_eq!(report.deletion_suppressed, 0);
    }

    /// 树解析必须在一处收敛 v1/v2——`files` 恰好是工作区文件名时不得误判。
    #[test]
    fn test_parse_tree_file_versions() {
        let v2 =
            parse_tree_file(r#"{"workdir":"W","files":{"a.txt":"h"},"skipped":["dist"]}"#).unwrap();
        assert_eq!(v2.workdir.as_deref(), Some("W"));
        assert_eq!(v2.files.get("a.txt").map(String::as_str), Some("h"));
        assert!(v2.skipped.contains("dist"));

        let v1 = parse_tree_file(r#"{"a.txt":"h"}"#).unwrap();
        assert!(v1.workdir.is_none(), "v1 无归属信息");
        assert_eq!(v1.files.get("a.txt").map(String::as_str), Some("h"));
        assert!(v1.skipped.is_empty());

        // 「files」恰好是工作区里的文件名（值是 hash 字符串）→ 不得误判为 v2
        let tricky = parse_tree_file(r#"{"files":"abc"}"#).unwrap();
        assert!(tricky.workdir.is_none());
        assert_eq!(tricky.files.get("files").map(String::as_str), Some("abc"));
    }

    /// `path_under` 的前缀口径（skipped / git 忽略清单共用）。
    #[test]
    fn test_path_under_matches_ancestor_entries() {
        let set: HashSet<String> = ["dist".to_string(), "a/b.txt".to_string()]
            .into_iter()
            .collect();
        assert!(path_under("dist", &set), "自身命中");
        assert!(path_under("dist/bundle.js", &set), "父目录命中");
        assert!(path_under("dist/sub/chunk.js", &set), "祖先目录命中");
        assert!(path_under("a/b.txt", &set));
        assert!(!path_under("dist2/bundle.js", &set), "同前缀不同目录不命中");
        assert!(!path_under("src/main.rs", &set));
    }

    /// 仓库探测要往上看祖先：会话可绑到仓库子目录，那时 `workdir/.git` 不存在但
    /// 忽略规则照旧有效（修复前会把这类工作区的 `.gitignore` 整份丢掉）。
    #[test]
    fn test_likely_in_git_repo_walks_ancestors() {
        let root = std::env::temp_dir().join(format!("tianyan-gitprobe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sub = root.join("repo").join("crates").join("foo");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(!likely_in_git_repo(&sub), "无 .git 时不应判定为仓库");

        // 祖先目录放一个 .git **目录** → 子目录也算在仓库内
        std::fs::create_dir_all(root.join("repo").join(".git")).unwrap();
        assert!(likely_in_git_repo(&sub), "祖先有 .git 目录应判定为仓库");
        assert!(likely_in_git_repo(&root.join("repo")), "仓库根本身也应判定");

        // `.git` 是**文件**（worktree / submodule 的 gitfile）同样算
        std::fs::remove_dir_all(root.join("repo").join(".git")).unwrap();
        std::fs::write(
            root.join("repo").join(".git"),
            "gitdir: ../.git/worktrees/x",
        )
        .unwrap();
        assert!(likely_in_git_repo(&sub), "gitfile 形式也应判定");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 端到端（需真实 git，缺失即跳过）：会话绑到**仓库子目录**时 `.gitignore`
    /// 仍然生效——`dist/` 下的文件不进快照。
    #[tokio::test]
    async fn test_gitignore_applies_when_workdir_is_repo_subdir() {
        let (_dir, mgr) = setup().await;
        if !git_available(&mgr.workdir).await {
            eprintln!("跳过 test_gitignore_applies_when_workdir_is_repo_subdir：环境无 git");
            return;
        }
        // 仓库根 = 工作目录的父级；工作目录只绑定 repo/crates/foo
        let repo = mgr.workdir.parent().unwrap().join("repo");
        let sub = repo.join("crates").join("foo");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(repo.join(".gitignore"), "dist/\n").unwrap();
        std::fs::write(sub.join("main.rs"), "fn main() {}").unwrap();
        std::fs::create_dir_all(sub.join("dist")).unwrap();
        std::fs::write(sub.join("dist").join("bundle.js"), "built").unwrap();
        let ok = crate::executor::command::hide_console_window(tokio::process::Command::new("git"))
            .arg("init")
            .arg("-q")
            .arg(&repo)
            .stdin(std::process::Stdio::null())
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "git init 应成功");

        // 把同一个管理器指向仓库**子目录**
        let sub_mgr = mgr.with_workdir(sub.clone());
        sub_mgr.capture("s1", "0").await.unwrap();
        let tree = sub_mgr.load_tree("s1", "0").await.unwrap();
        assert!(tree.files.contains_key("main.rs"), "源码应入树");
        assert!(
            !tree.files.contains_key("dist/bundle.js"),
            "仓库根的 .gitignore 必须对子目录生效：{:?}",
            tree.files.keys().collect::<Vec<_>>()
        );
    }

    /// 缓存短路必须确认对象还在：树条目被外部清理（运维重写存量树 + GC 回收对象）
    /// 后，缓存 hash 可能指向已删对象——复用会让新树引用悬空对象，该锚点回退在
    /// 预校验阶段中止（`快照对象缺失`）。
    #[tokio::test]
    async fn test_capture_does_not_reuse_cache_hash_whose_object_vanished() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "big.txt", &"x".repeat(4096));
        // racy 判据要求「mtime 早于上次快照时刻」才会走短路，所以先把 mtime 拨回 10 秒
        backdate_mtime(&mgr.workdir.join("big.txt"), 10);
        mgr.capture("s1", "0").await.unwrap();
        let h0 = mgr
            .load_tree("s1", "0")
            .await
            .unwrap()
            .files
            .get("big.txt")
            .cloned()
            .unwrap();
        assert!(mgr.object_path(&h0).exists(), "首次捕获应写入对象");

        // 模拟「树条目被重写掉 + GC 回收其对象」
        std::fs::remove_file(mgr.object_path(&h0)).unwrap();

        // 文件内容与 mtime/size 都没变 → 旧实现直接复用缓存 hash，不写回对象
        mgr.capture("s1", "1").await.unwrap();
        let h1 = mgr
            .load_tree("s1", "1")
            .await
            .unwrap()
            .files
            .get("big.txt")
            .cloned()
            .unwrap();
        assert_eq!(h1, h0, "内容未变 → hash 不变");
        assert!(
            mgr.object_path(&h1).exists(),
            "对象必须被重新写回（否则新树引用悬空对象）"
        );
    }

    /// 树文件压缩：≥ 4 KB 的树以 **gzip** 落盘（实测全库 1,599.7 MB → 505.0 MB），
    /// 且读取 / 恢复 / GC 标记全链路透明——GC 看不到压缩树的引用就会把活对象判孤儿。
    #[tokio::test]
    async fn test_tree_file_gzip_roundtrip_and_gc() {
        let (_dir, mgr) = setup().await;
        for i in 0..120 {
            write(
                &mgr.workdir,
                &format!("src/file_{i}.rs"),
                &format!("// content {i}"),
            );
        }
        mgr.capture("s1", "0").await.unwrap();

        let tree_path = mgr.trees_dir("s1").join("0.json");
        // 捕获路径自 v3 起写「指针树」（几十字节），这里显式走 v2 写入路径验证
        // 「≥ 4 KB 压缩 + 读取/恢复/GC 全链路透明」这层兼容语义（运维工具重写
        // 存量树时走的正是这条）。
        let loaded = mgr.load_tree("s1", "0").await.unwrap();
        SnapshotManager::write_tree_file(&tree_path, &loaded)
            .await
            .unwrap();
        let raw = std::fs::read(&tree_path).unwrap();
        assert_eq!(
            &raw[..2],
            &GZIP_MAGIC,
            "≥ 4 KB 的树应以 gzip 落盘（{} 字节）",
            raw.len()
        );

        // 读取链路
        let tree = mgr.load_tree("s1", "0").await.unwrap();
        assert_eq!(tree.files.len(), 120, "压缩后条目数不变");

        // 恢复链路
        write(&mgr.workdir, "src/file_0.rs", "// changed");
        let report = mgr.restore("s1", "0").await.unwrap();
        assert_eq!(report.written, 1);
        assert_eq!(read(&mgr.workdir, "src/file_0.rs"), "// content 0");

        // GC 标记链路：压缩树引用的对象必须全部存活
        let before = count_files(&mgr.root.join("objects"));
        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.objects_removed, 0, "压缩树引用的对象不得被判孤儿");
        assert_eq!(count_files(&mgr.root.join("objects")), before);
    }

    /// v3 分层树：树文件退化为指针，节点内容寻址跨树共享。
    ///
    /// 锁住空间优化的两个关键事实：① 树文件不再随工作区大小膨胀；② 相邻两棵树
    /// **共享**未变子树（只改一个文件 → 只新增「根到该文件」路径上的节点）。
    /// 反向注入「节点按随机/时间命名」→ 第二步的 `<= 4` 断言立刻红。
    #[tokio::test]
    async fn test_tree_v3_shares_nodes_between_captures() {
        let (_dir, mgr) = setup().await;
        for i in 0..60 {
            write(&mgr.workdir, &format!("src/a/file_{i}.rs"), "same");
            write(&mgr.workdir, &format!("src/b/file_{i}.rs"), "same");
        }
        mgr.capture("s1", "k0").await.unwrap();
        let nodes_first = count_files(&mgr.root.join(TREE_OBJECTS_DIR));
        assert!(nodes_first > 0, "应写出目录节点");

        write(&mgr.workdir, "src/a/file_0.rs", "changed");
        mgr.capture("s1", "k1").await.unwrap();
        let nodes_second = count_files(&mgr.root.join(TREE_OBJECTS_DIR));
        assert!(
            nodes_second - nodes_first <= 4,
            "只改一个文件应只新增少量节点（根 / src / src/a），实际 +{}",
            nodes_second - nodes_first
        );

        let tree_bytes = std::fs::metadata(mgr.trees_dir("s1").join("k1.json"))
            .unwrap()
            .len();
        assert!(
            tree_bytes < 1024,
            "v3 树文件应只是指针（实际 {tree_bytes} 字节）"
        );

        // 展开后仍是完整扁平树，且内容正确
        let files = mgr.load_tree("s1", "k1").await.unwrap().files;
        assert_eq!(files.len(), 120, "展开后条目数不变");
        assert_ne!(
            files.get("src/a/file_0.rs"),
            files.get("src/a/file_1.rs"),
            "改过的文件哈希必须不同"
        );
    }

    /// v3 节点在 GC 里必须被正确标记与回收：
    /// ① 树仍引用时**不得删**（漏标记的症状是「树读不动 + 对象缺失」，不是「树缺失」）；
    /// ② 树被删后**应回收**（否则节点永久累积）。
    #[tokio::test]
    async fn test_gc_keeps_live_tree_nodes_and_collects_orphans() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a/b/c.txt", "x");
        mgr.capture("s1", "k0").await.unwrap();
        let nodes_dir = mgr.root.join(TREE_OBJECTS_DIR);
        let nodes_before = count_files(&nodes_dir);
        assert!(nodes_before > 0, "分层树应写出节点");

        // ① 活树引用 → 节点全部存活
        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.tree_nodes_removed, 0, "活树引用的节点不得被回收");
        assert_eq!(count_files(&nodes_dir), nodes_before);
        // 树仍可读（节点没被删）
        assert_eq!(mgr.load_tree("s1", "k0").await.unwrap().files.len(), 1);

        // ② 删掉树 → 节点变孤儿，下一轮回收
        std::fs::remove_file(mgr.trees_dir("s1").join("k0.json")).unwrap();
        let stats = mgr.gc().await.unwrap();
        assert_eq!(
            stats.tree_nodes_removed, nodes_before,
            "孤儿节点应被回收（实际 {}）",
            stats.tree_nodes_removed
        );
        assert_eq!(count_files(&nodes_dir), 0);
    }

    /// 明文（未压缩）树仍可读：迁移期是混合存储，旧树不迁移也必须能工作。
    #[tokio::test]
    async fn test_plaintext_tree_still_readable() {
        let (_dir, mgr) = setup().await;
        for i in 0..120 {
            write(&mgr.workdir, &format!("f{i}.txt"), &format!("v{i}"));
        }
        mgr.capture("s1", "0").await.unwrap();

        // 解压后明文写回（模拟旧版本落盘的树）
        let tree_path = mgr.trees_dir("s1").join("0.json");
        let raw = std::fs::read(&tree_path).unwrap();
        let plain = read_object_bytes(&raw).unwrap();
        std::fs::write(&tree_path, &plain).unwrap();
        assert_ne!(
            &std::fs::read(&tree_path).unwrap()[..2],
            &GZIP_MAGIC,
            "应已替换为明文"
        );

        let tree = mgr.load_tree("s1", "0").await.unwrap();
        assert_eq!(tree.files.len(), 120, "明文树照读");
        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.objects_removed, 0, "明文树引用的对象同样不得被判孤儿");
    }

    /// 过期重做数据由 GC 清理：回退后一直没点「撤销」的数据会永久占空间，且其
    /// `redo/tree-*.json` 让引用对象无法回收（实测最老的残留已 3 个月）。
    #[tokio::test]
    async fn test_gc_purges_expired_redo_data() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "v1");
        mgr.capture("s1", "0").await.unwrap();
        mgr.save_redo("s1", "msg_1").await.unwrap();
        assert!(mgr.has_redo("s1", "msg_1").await);
        let redo_dir = mgr.redo_dir("s1");
        assert!(redo_dir.join("tree-msg_1.json").exists());

        // TTL = 0 → 刚写的也算过期
        let stats = mgr
            .gc_with_redo_ttl(std::time::Duration::ZERO)
            .await
            .unwrap();
        assert!(
            stats.redo_files_removed >= 2,
            "应删除 tree + messages（实际 {}）",
            stats.redo_files_removed
        );
        assert!(!mgr.has_redo("s1", "msg_1").await, "重做数据应已清理");
        assert!(!redo_dir.join("tree-msg_1.json").exists(), "重做树应已清理");
    }

    /// TTL 内的重做数据不得被清：回退后还能点「撤销」。
    #[tokio::test]
    async fn test_gc_keeps_fresh_redo_data() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "v1");
        mgr.capture("s1", "0").await.unwrap();
        mgr.save_redo("s1", "msg_1").await.unwrap();

        let stats = mgr
            .gc_with_redo_ttl(std::time::Duration::from_secs(3600))
            .await
            .unwrap();
        assert_eq!(stats.redo_files_removed, 0, "1 小时内的数据不该动");
        assert!(mgr.has_redo("s1", "msg_1").await, "撤销回退仍可用");
    }

    /// 恢复中途失败必须报出**已恢复进度**：恢复不是原子的，只说「失败」会让调用方
    /// 以为工作区没动过（实际已写了一半）。
    #[tokio::test]
    async fn test_restore_reports_partial_progress_on_write_failure() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "v1");
        write(&mgr.workdir, "b.txt", "v1");
        mgr.capture("s1", "0").await.unwrap();

        // 把 b.txt 换成目录：向它写文件必然失败
        std::fs::remove_file(mgr.workdir.join("b.txt")).unwrap();
        std::fs::create_dir_all(mgr.workdir.join("b.txt").join("inner")).unwrap();
        // a.txt 也变了 → 恢复必须真的写文件（可能先于 b.txt 成功）
        write(&mgr.workdir, "a.txt", "v2-changed");

        let err = mgr
            .restore("s1", "0")
            .await
            .expect_err("向目录写文件应失败");
        let msg = err.to_string();
        assert!(
            msg.contains("已恢复") && msg.contains("半恢复"),
            "错误应报告已恢复进度与半恢复状态：{msg}"
        );
    }

    /// `diff` 复用 latest 缓存（mtime/size 短路）后仍必须检测内容变化：
    /// 缓存只是加速，不是权威——等长改写 + mtime 撞车的漏检由 `SMALL_FILE_BYTES`
    /// 兜住，大文件靠 mtime 纳秒判据。
    #[tokio::test]
    async fn test_diff_with_cache_detects_change() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "v1");
        mgr.capture("s1", "0").await.unwrap(); // 建立 latest 缓存（diff 会复用）

        write(&mgr.workdir, "a.txt", "v2-longer");
        let result = mgr.diff("s1", "0").await.unwrap();
        assert_eq!(result.files.len(), 1, "应报一个文件差异");
        assert_eq!(result.files[0].status, "modified");
        assert_eq!(result.files[0].path, "a.txt");
    }

    /// `[snapshot] max_file_bytes` 生效：超上限的文件不进快照，且记入 `skipped`
    /// 属主（回退时因此也不会被误删）。
    #[tokio::test]
    async fn test_custom_max_file_bytes_skips_and_records_owner() {
        let (_dir, mgr) = setup().await;
        let mgr = mgr.with_snapshot_config(&SnapshotConfig {
            max_file_bytes: 64,
            ..Default::default()
        });
        write(&mgr.workdir, "small.txt", "tiny");
        write(&mgr.workdir, "big.txt", &"x".repeat(200));

        mgr.capture("s1", "0").await.unwrap();
        let tree = mgr.load_tree("s1", "0").await.unwrap();
        assert!(tree.files.contains_key("small.txt"), "小文件应入树");
        assert!(
            !tree.files.contains_key("big.txt"),
            "超自定义上限的文件不应入树"
        );
        assert!(
            tree.skipped.contains("big.txt"),
            "未纳入的文件应记入 skipped 属主：{:?}",
            tree.skipped
        );
    }

    /// `[snapshot] excludes` 生效：按名字排除的目录既不进树、也记属主。
    #[tokio::test]
    async fn test_custom_excludes_skip_named_dir() {
        let (_dir, mgr) = setup().await;
        let mgr = mgr.with_snapshot_config(&SnapshotConfig {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_trees_per_session: DEFAULT_MAX_TREES_PER_SESSION,
            excludes: vec!["fixtures".to_string()],
            strict_hash: false,
        });
        write(&mgr.workdir, "src/main.rs", "fn main() {}");
        write(&mgr.workdir, "fixtures/case1.json", "{}");

        mgr.capture("s1", "0").await.unwrap();
        let tree = mgr.load_tree("s1", "0").await.unwrap();
        assert!(tree.files.contains_key("src/main.rs"));
        assert!(
            !tree.files.contains_key("fixtures/case1.json"),
            "配置排除的目录不应入树：{:?}",
            tree.files.keys().collect::<Vec<_>>()
        );
        assert!(tree.skipped.contains("fixtures"), "应记入 skipped 属主");
    }

    /// 每会话树留存上限：超过上限的**中间老树**被清理，最老一棵（会话起点）与最近
    /// keep 棵保留；更早的锚点仍能回退消息链（回退结果报 `snapshot_missing`）。
    #[tokio::test]
    async fn test_gc_prunes_old_trees_but_keeps_oldest_and_newest() {
        let (_dir, mgr) = setup().await;
        for i in 0..8 {
            write(&mgr.workdir, "a.txt", &format!("v{i}"));
            // mtime 决定裁剪顺序：间隔几毫秒，避免同一时间戳导致顺序不稳
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            mgr.capture("s1", &format!("m{i}")).await.unwrap();
        }
        let dir = mgr.trees_dir("s1");
        let count_trees = || {
            std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.ends_with(".json") && !n.ends_with(".cache.json")
                })
                .count()
        };
        assert_eq!(count_trees(), 8, "前置：应捕获 8 棵树");

        // keep = 3 → 保留 m0（最老）+ m5/m6/m7（最新 3 棵），删 m1..m4
        let mgr = mgr.with_snapshot_config(&SnapshotConfig {
            max_trees_per_session: 3,
            ..Default::default()
        });
        let stats = mgr.gc().await.unwrap();
        assert_eq!(stats.tree_files_removed, 4, "应清理 4 棵中间老树");
        assert_eq!(count_trees(), 4, "剩余 4 棵");
        assert!(dir.join("m0.json").exists(), "最老一棵（会话起点）必须保留");
        assert!(dir.join("m7.json").exists(), "最新一棵必须保留");
        assert!(!dir.join("m2.json").exists(), "中间老树应被清理");
    }

    /// 回退复用 `save_redo` 的捕获树作为「当前状态」后，恢复结果仍与语义一致：
    /// 省掉的那次全树扫描**不改变行为**（a 写回、b 恢复、c 删除）。
    #[tokio::test]
    async fn test_restore_with_precomputed_current_restores_correctly() {
        let (_dir, mgr) = setup().await;
        write(&mgr.workdir, "a.txt", "v0");
        write(&mgr.workdir, "b.txt", "v0");
        mgr.capture("s1", "m0").await.unwrap();

        // 回退点之后：a 改内容、b 删掉、c 新增
        write(&mgr.workdir, "a.txt", "v1-changed");
        std::fs::remove_file(mgr.workdir.join("b.txt")).unwrap();
        write(&mgr.workdir, "c.txt", "new");

        let captured = mgr.save_redo("s1", "m0").await.unwrap();
        assert!(!captured.is_empty(), "save_redo 应返回当前工作区树");

        let report = mgr
            .restore_with_current("s1", "m0", Some(captured))
            .await
            .unwrap();
        assert_eq!(read(&mgr.workdir, "a.txt"), "v0", "改过的文件应写回");
        assert_eq!(read(&mgr.workdir, "b.txt"), "v0", "删掉的文件应恢复");
        assert!(
            !mgr.workdir.join("c.txt").exists(),
            "回退点之后新增的文件应删除"
        );
        assert_eq!(report.written, 2);
        assert_eq!(report.deleted, 1);
    }
}
