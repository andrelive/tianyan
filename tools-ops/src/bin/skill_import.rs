//! 技能导入工具：把"标准化开发方法论"源目录导入 VFS 技能库。
//!
//! 背景（2026-09-14）：外部 agent 技能库（`~/.agents/skills`）
//! 中的标准化 skills 经评估后，将其方法论要点移植为本工具源目录
//! （`tools-ops/assets/import-skills/*.md`），一次性导入天演技能库
//! （`tianyan://skill/{id}`），供所有会话/子代理经 `call_skill` / `search_vfs`
//! 检索复用。
//!
//! 存储形态（与 `server::bootstrap_app_vfs` 的预置技能一致）：
//! - 目录式条目：`skill/{id}/content.md`（L2 详情）+ `skill/{id}/abstract.md`（L0 摘要）；
//! - **显式向量索引**：`vfs.write` 不触发索引（索引单点在 `update_summary_vectors`，
//!   否则 `search_vfs` 语义检索不到——预置 planning 技能即因此检不到）。
//!
//! 用法（**建议先退出天演应用**——避免与运行中实例的 LanceDB 写入冲突）：
//! ```text
//! cargo run -p tianyan-tools-ops --bin skill_import -- --dry-run          # 预览（不连数据目录）
//! cargo run -p tianyan-tools-ops --bin skill_import                       # 导入（配置指向的数据目录）
//! cargo run -p tianyan-tools-ops --bin skill_import -- --data-dir <path>  # 覆盖数据目录（彩排/隔离）
//! cargo run -p tianyan-tools-ops --bin skill_import -- --pack-all --no-vectors  # 服务在跑时补内容
//! ```
//!
//! `--no-vectors`：只写内容与摘要、**不碰 LanceDB**。给「服务正在运行」的现网库补内容用
//! —— **默认不需要**：实测本机 lancedb 写入是逐次独立 commit，服务运行期间补向量
//! 不冲突（80 包 / 约 240 次写入全成功）。留着它只用于「确认此刻有定时任务在写」
//! 或运维只想动内容：那时前端三栏 / `call_skill` 的 files / `read_attachment` 照样
//! 立即可用，`search_vfs` 要等 GC 的 `reconcile_vector_index`（每 6h）补齐向量。
//!
//! 幂等：已存在的技能原地更新（content/abstract/向量），可重复运行；
//! 单条失败不中止整批（失败项修复后重跑即可）。
//!
//! # 真包模式（`--pack`）
//!
//! 旧模式只导「入口正文 + 一句话摘要」，上游技能的 `references/`、`scripts/`、
//! `assets/` 全被丢掉——而技能正文里明确写着「需要细节时读
//! `references/xxx.md`」，模型照着去找却找不到（现网 158 条 skill 条目最深只到
//! `skill/{id}/{file}`，子路径 0 条；1.1MB 附件全躺在仓里）。
//!
//! `--pack <id>`（可重复）/ `--pack-all` 把入口与附件合成**真包**写进 VFS：
//!
//! ```text
//! skill/{id}/SKILL.md                    ← 入口正文（Detail）
//! skill/{id}/references/*.md             ← 附件（Detail + 首行标题摘要 + 向量）
//! skill/{id}/skill.json                  ← 元数据（name/description/来源）
//! skill/{id}（根）                       ← L0 摘要（技能清单读它）
//! ```
//!
//! 入口文件**不单独进向量**：根条目已用同一份正文建 overview 向量，再建一次只会
//! 让检索重复命中同一个技能。附件各建一条（abstract = 首行标题，overview =
//! 正文前 800 字），于是「查查询冲突调度」能命中 `references/queries-and-scheduling.md`
//! 并回到它的技能。

use std::path::{Path, PathBuf};

use tianyan::common::types::{ContentLevel, ContextNamespace, TianyanUri};
// ADR-049 期 2 序 6：ModelServices 容器已搬到 server 装配层；运维脚本直接用 provider
// 插件的能力集合（tianyan-provider-embed / tianyan-provider-llm）——它们只依赖 core。
// 最小装配（配置 → SQLite 后端 → LanceDB → 嵌入 provider → VFS）已抽到本包 `lib.rs`。
use tianyan::vfs::{ContentStore, VfsCore, VfsSearch, VirtualFileSystemImpl};

/// 单个技能源（frontmatter 元数据 + 正文）。
struct SkillSource {
    id: String,
    abstract_text: String,
    content: String,
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("skill_import 失败：{e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), tianyan::TianyanError> {
    let args: Vec<String> = std::env::args().collect();
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let verify_only = args.iter().any(|a| a == "--verify");
    // `--no-vectors`：只写内容与摘要，**不碰 LanceDB**。
    //
    // **默认不用它**（默认带向量）。实测（2026-12-02，现网 1.1 GB 库、server 在跑）：
    // 本机 lancedb 的写入是逐次独立 commit，运行中的 server 与本工具各持一个连接、
    // 各写各的并不冲突 —— `--pack-all` 80 个包 / 约 240 次向量写入全成功，
    // 随后 `--verify` 4/4 命中（Bevy 附件 0.771）。
    //
    // 留着它是给「确认此刻有定时任务在写（摘要生成 / 演化 / GC reconcile）」或运维
    // 只想动内容时用：内容照样落库（技能页三栏 / `call_skill` 的 files /
    // `read_attachment` 都不依赖向量），向量由 GC 的 `reconcile_vector_index`
    // （每 6h，按「内容有、向量缺」重建）补齐。
    let no_vectors = args.iter().any(|a| a == "--no-vectors");
    // 真包：`--pack <id>` 可重复；`--pack-all` = 所有存在 references 目录的技能
    let mut pack_ids: Vec<String> = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if a == "--pack" {
            if let Some(id) = args.get(i + 1) {
                pack_ids.push(id.clone());
            }
        }
    }
    let pack_all = args.iter().any(|a| a == "--pack-all");
    let data_dir_override: Option<PathBuf> = args
        .iter()
        .position(|a| a == "--data-dir")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);

    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("import-skills");
    let sources = load_sources(&src_dir)?;
    println!("源目录：{}（{} 个技能）", src_dir.display(), sources.len());
    for s in &sources {
        println!("  - {}", s.id);
    }

    if dry_run {
        println!("\ndry-run（只读预览）：不连接数据目录、不写入。");
        if pack_all || !pack_ids.is_empty() {
            // 纯文件系统统计：不连数据目录、不发嵌入请求
            let refs_root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("assets")
                .join("import-skills-references");
            let ids: Vec<String> = if pack_all {
                let mut v: Vec<String> = std::fs::read_dir(&refs_root)
                    .map(|rd| {
                        rd.filter_map(|e| {
                            e.ok().map(|e| e.file_name().to_string_lossy().to_string())
                        })
                        .filter(|n| src_dir.join(format!("{n}.md")).exists())
                        .collect()
                    })
                    .unwrap_or_default();
                v.sort();
                v
            } else {
                pack_ids.clone()
            };
            println!("\n真包计划（{} 个技能）：", ids.len());
            for id in &ids {
                let dir = refs_root.join(id);
                let files = if dir.is_dir() {
                    collect_files(&dir).len()
                } else {
                    0
                };
                println!("  - {id}（入口 + 附件 {files} 个）");
            }
        }
        return Ok(());
    }

    // ── 装配 VFS（与 server initialize_vfs_for_app 同构；实现见本包 `lib.rs`）──
    let config = tianyan_tools_ops::load_config(data_dir_override)?;
    println!();
    tianyan_tools_ops::print_targets(&config);
    let vfs = tianyan_tools_ops::open_vfs(&config).await?;

    // ── --verify：技能检索自检（语义检索应命中导入的技能）───────────
    if verify_only {
        if no_vectors {
            println!(
                "\n--verify：跳过（--no-vectors 下向量尚未写入，检索必然命中不到；\
                 等 GC 的 reconcile 跑完再做自检）"
            );
            return Ok(());
        }
        println!("\n--verify：技能检索自检");
        let probes = [
            ("排查 bug 的反馈回路纪律", "diagnosing-bugs"),
            (
                "多 agent 并行 全局 git 操作禁止",
                "parallel-agent-orchestration",
            ),
            ("代码审查 双轴 气味基线", "code-review"),
            // 真包自检：检索要能命中**附件**（不只是技能本身）。
            // 判别力：附件若没进向量库（或没按 skill/{id}/references/... 落路径），
            // 这条必红——它正是「导了 references 但模型永远搜不到」的回归守卫。
            (
                "Bevy 查询冲突与系统调度顺序",
                "bevy-ecs/references/queries-and-scheduling.md",
            ),
        ];
        let mut hit = 0usize;
        for (query, expect) in probes {
            match vfs.search(query, 5, Some(ContextNamespace::Skill)).await {
                Ok(hits) => {
                    let ok = hits.iter().any(|h| h.uri.to_string().contains(expect));
                    if ok {
                        hit += 1;
                    }
                    println!(
                        "  「{query}」→ {}（期望命中 {expect}）",
                        if ok { "命中" } else { "未命中" }
                    );
                    for h in hits.iter().take(5) {
                        println!("      {} (score {:.3})", h.uri, h.score);
                    }
                }
                Err(e) => println!("  「{query}」检索失败：{e}"),
            }
        }
        println!("  自检结果：{hit}/{} 命中", probes.len());
        return Ok(());
    }

    // ── 真包模式（--pack / --pack-all）────────────────────────────────────
    if pack_all || !pack_ids.is_empty() {
        let refs_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets")
            .join("import-skills-references");
        let ids: Vec<String> = if pack_all {
            let mut v: Vec<String> = std::fs::read_dir(&refs_root)
                .map_err(|e| {
                    tianyan::TianyanError::Custom(format!(
                        "skill_import: references 目录不可读：{}（{e}）",
                        refs_root.display()
                    ))
                })?
                .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().to_string()))
                // 没有入口 md 的目录（`licenses` / `web` 之类）不是一个技能
                .filter(|name| src_dir.join(format!("{name}.md")).exists())
                .collect();
            v.sort();
            v
        } else {
            pack_ids.clone()
        };
        if ids.is_empty() {
            return Err(tianyan::TianyanError::Custom(
                "skill_import: 没有可导入的真包（--pack-all 时检查入口 md 是否存在）".to_string(),
            ));
        }
        println!("真包导入：{} 个技能", ids.len());
        let mut ok = 0usize;
        let mut failed = 0usize;
        for id in &ids {
            match import_pack(&vfs, &src_dir, &refs_root, id, no_vectors).await {
                Ok(r) => {
                    ok += 1;
                    println!(
                        "[真包] {}：入口 {} 字符，附件 {} 个{}",
                        r.id,
                        r.entry_chars,
                        r.files,
                        if r.skipped.is_empty() {
                            String::new()
                        } else {
                            format!("（跳过 {} 个非文本/空文件）", r.skipped.len())
                        }
                    );
                }
                Err(e) => {
                    failed += 1;
                    eprintln!("[失败] {id}：{e}（修复后重跑即可，幂等）");
                }
            }
        }
        println!("\n真包完成：{ok} 成功 / {failed} 失败");
        if no_vectors {
            println!(
                "已跳过向量写入（--no-vectors）：内容与摘要已落库；向量由 GC 任务\
                 `reconcile_vector_index`（每 6h）按「内容有、向量缺」补齐。\n\
                 期间 search_vfs 命中不到这批附件，技能页三栏 / call_skill 的 files 不受影响。"
            );
        }
        if failed > 0 {
            return Err(tianyan::TianyanError::Custom(format!(
                "skill_import: {failed} 个真包导入失败"
            )));
        }
        return Ok(());
    }

    // ── 逐技能导入（幂等：已存在原地更新）──────────────────────────────
    println!();
    let mut ok = 0usize;
    let mut failed = 0usize;
    for s in &sources {
        match import_one(&vfs, s, no_vectors).await {
            Ok(updated) => {
                ok += 1;
                println!(
                    "[{}] {}（content {} 字符 + abstract + 向量）",
                    if updated { "更新" } else { "新增" },
                    s.id,
                    s.content.chars().count()
                );
            }
            Err(e) => {
                failed += 1;
                eprintln!("[失败] {}：{e}（修复后重跑即可，幂等）", s.id);
            }
        }
    }
    println!("\n完成：{ok} 成功 / {failed} 失败（共 {}）", sources.len());
    if failed > 0 {
        return Err(tianyan::TianyanError::Custom(format!(
            "skill_import: {failed} 个技能导入失败"
        )));
    }
    Ok(())
}

/// 导入单个技能：目录式条目 + 两级内容 + 向量索引 + 读回自检。
async fn import_one(
    vfs: &VirtualFileSystemImpl,
    s: &SkillSource,
    no_vectors: bool,
) -> Result<bool, tianyan::TianyanError> {
    let uri = TianyanUri::new(ContextNamespace::Skill, vec![s.id.clone()]);
    let existed = vfs.exists(&uri).await?;
    if !existed {
        vfs.create_directory(&uri).await?;
    }
    vfs.write(&uri, ContentLevel::Detail, &s.content).await?;
    vfs.write(&uri, ContentLevel::Abstract, &s.abstract_text)
        .await?;
    // 显式索引（write 不触发；缺失则 search_vfs 语义检索不到）。
    // `--no-vectors` 时跳过，交给 GC 的 reconcile 补（见 `run` 里的说明）。
    if !no_vectors {
        vfs.update_summary_vectors(&uri, &s.abstract_text, &s.content)
            .await?;
    }
    // 读回自检（内容精确往返）
    let back = vfs.read(&uri, ContentLevel::Detail).await?;
    if back.trim() != s.content.trim() {
        return Err(tianyan::TianyanError::Custom(format!(
            "skill_import: 读回校验失败：{}（写入 {} 字符，读回 {} 字符）",
            s.id,
            s.content.trim().chars().count(),
            back.trim().chars().count()
        )));
    }
    Ok(existed)
}

/// 单个真包的导入结果。
struct PackReport {
    /// 技能 id。
    id: String,
    /// 入口正文的字符数。
    entry_chars: usize,
    /// 成功写入的附件数。
    files: usize,
    /// 跳过项（非文本 / 空文件），相对路径。
    skipped: Vec<String>,
}

/// 把「入口 md + 上游附件目录」合成**真包**写进 VFS（幂等：重复运行原地更新）。
///
/// 三件事的分工（读侧对应 `SkillManager::entry_uri` 与 `list_attachments`）：
/// - 根 `skill/{id}`：只放 L0 摘要 + overview 向量（技能清单与检索读它）；
/// - 入口 `skill/{id}/SKILL.md`：只放正文（`read_skill` / `call_skill` 读它，
///   **不单独建向量**，否则检索会重复命中同一个技能）；
/// - 附件 `skill/{id}/{相对路径}`：正文 + 首行标题摘要 + overview 向量（检索能
///   命中「查询冲突调度」这类细节，并回到它所属的技能）。
async fn import_pack(
    vfs: &VirtualFileSystemImpl,
    src_dir: &Path,
    refs_root: &Path,
    id: &str,
    no_vectors: bool,
) -> Result<PackReport, tianyan::TianyanError> {
    let entry_path = src_dir.join(format!("{id}.md"));
    let entry_text = std::fs::read_to_string(&entry_path).map_err(|e| {
        tianyan::TianyanError::Custom(format!(
            "skill_import: 读不到入口 {}（{e}）",
            entry_path.display()
        ))
    })?;
    let source = parse_source(&entry_text, &format!("{id}.md"))?;

    let root = TianyanUri::new(ContextNamespace::Skill, vec![source.id.clone()]);
    if !vfs.exists(&root).await? {
        vfs.create_directory(&root).await?;
    }
    vfs.write(&root, ContentLevel::Abstract, &source.abstract_text)
        .await?;
    if !no_vectors {
        vfs.update_summary_vectors(&root, &source.abstract_text, &source.content)
            .await?;
    }

    let entry_uri = TianyanUri::new(
        ContextNamespace::Skill,
        vec![
            source.id.clone(),
            tianyan::skills::SKILL_ENTRY_FILE.to_string(),
        ],
    );
    vfs.write(&entry_uri, ContentLevel::Detail, &source.content)
        .await?;

    // 元数据：`domain`（前缀领域索引分组用）+ `source`（上游路径，展示用）。
    // 领域从正文的来源行解析，天演自有技能（没有来源行）归 `general`。
    // `name` / `version` 不写：技能页在缺省时回退 id、且不显示假版本号。
    let (domain, source_path) =
        parse_provenance(&entry_text).unwrap_or_else(|| ("general".to_string(), String::new()));
    let meta_uri = TianyanUri::new(
        ContextNamespace::Skill,
        vec![
            source.id.clone(),
            tianyan::skills::SKILL_META_FILE.to_string(),
        ],
    );
    let meta = serde_json::json!({ "domain": domain, "source": source_path });
    vfs.write(&meta_uri, ContentLevel::Detail, &meta.to_string())
        .await?;

    let mut files = 0usize;
    let mut skipped = Vec::new();
    let skill_refs = refs_root.join(&source.id);
    if skill_refs.is_dir() {
        let mut paths = collect_files(&skill_refs);
        paths.sort();
        for path in paths {
            let rel = path
                .strip_prefix(&skill_refs)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            // 非 UTF-8（图片/字体/压缩包）与空文件不作为技能附件进 VFS
            let text = match std::fs::read_to_string(&path) {
                Ok(t) if !t.trim().is_empty() => t,
                _ => {
                    skipped.push(rel);
                    continue;
                }
            };
            let mut segments = vec![source.id.clone()];
            segments.extend(rel.split('/').map(|s| s.to_string()));
            let uri = TianyanUri::new(ContextNamespace::Skill, segments);
            let title = first_heading(&text).unwrap_or_else(|| rel.clone());
            vfs.write(&uri, ContentLevel::Detail, &text).await?;
            vfs.write(&uri, ContentLevel::Abstract, &title).await?;
            let overview: String = text.chars().take(800).collect();
            if !no_vectors {
                vfs.update_summary_vectors(&uri, &title, &overview).await?;
            }
            files += 1;
        }
    }

    Ok(PackReport {
        id: source.id,
        entry_chars: source.content.chars().count(),
        files,
        skipped,
    })
}

/// 递归收集目录下的文件（不跟随符号链接）。
fn collect_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(collect_files(&path));
        } else if path.is_file() {
            out.push(path);
        }
    }
    out
}

/// 取正文首个标题行作为附件摘要（`## 查询与调度` → `查询与调度`）。
fn first_heading(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| line.starts_with('#'))
        .map(|line| line.trim_start_matches('#').trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 从入口正文的来源行解析**上游分类**与原始路径。
///
/// 形如：`原始文件 \`skills/unity/unity-csharp-scripting/SKILL.md\``
/// → `("unity", "skills/unity/unity-csharp-scripting/SKILL.md")`。
///
/// 领域取自上游目录的第二段，而不是人工标注：那是技能作者自己的分类，比事后
/// 按名字猜准得多（现网 92 个源文件里 79 个带这行，实测分布 godot 16 /
/// disciplines 15 / other-engines 12 / genres 9 / unity 9 / unreal 6 /
/// web-engines 6 / workflows 5 / ebitengine 1）。天演自有技能（没有来源行）
/// 归 `general`。
fn parse_provenance(text: &str) -> Option<(String, String)> {
    // 只认**反引号里的** `skills/...` 路径：来源行里先出现的 `gamedev-skills/...`
    // 也含 "skills/"，按裸字符串找会把仓库名当分类（实测 domain 解析成
    // `awesome-gamedev-agent-skills（Apache-2.0…`，含空格被判非法后回落 general）。
    let marker = "`skills/";
    let idx = text.find(marker)?;
    let rest = &text[idx + 1..]; // 跳过起始反引号
    let end = rest.find('`')?;
    let path = rest[..end].trim();
    let domain = path.strip_prefix("skills/")?.split('/').next()?;
    if domain.is_empty() || domain.contains(' ') {
        return None;
    }
    Some((domain.to_string(), path.to_string()))
}

/// 加载源目录下全部 `*.md`（按文件名排序，稳定顺序）。
fn load_sources(dir: &Path) -> Result<Vec<SkillSource>, tianyan::TianyanError> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| {
            tianyan::TianyanError::Custom(format!(
                "skill_import: 源目录不可读：{}（{}）",
                dir.display(),
                e
            ))
        })?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "md"))
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(tianyan::TianyanError::Custom(format!(
            "skill_import: 源目录为空：{}",
            dir.display()
        )));
    }
    files
        .iter()
        .map(|p| {
            let text = std::fs::read_to_string(p).map_err(|e| {
                tianyan::TianyanError::Custom(format!(
                    "skill_import: 读取失败：{}（{}）",
                    p.display(),
                    e
                ))
            })?;
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("?");
            parse_source(&text, name)
        })
        .collect()
}

/// 解析源文件：frontmatter（`id` / `abstract` 两字段）+ 正文。
fn parse_source(text: &str, file: &str) -> Result<SkillSource, tianyan::TianyanError> {
    let mut lines = text.lines();
    let err =
        |msg: &str| tianyan::TianyanError::Custom(format!("skill_import: {file} 解析失败：{msg}"));
    if lines.next().map(str::trim) != Some("---") {
        return Err(err("缺少 frontmatter 起始 `---`"));
    }
    let mut id: Option<String> = None;
    let mut abstract_text: Option<String> = None;
    let mut body_lines: Vec<&str> = Vec::new();
    let mut in_body = false;
    for line in lines {
        if in_body {
            body_lines.push(line);
            continue;
        }
        if line.trim() == "---" {
            in_body = true;
            continue;
        }
        if let Some(v) = line.strip_prefix("id:") {
            id = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("abstract:") {
            abstract_text = Some(v.trim().to_string());
        }
    }
    let id = id
        .filter(|v| !v.is_empty())
        .ok_or_else(|| err("frontmatter 缺 `id`"))?;
    let abstract_text = abstract_text
        .filter(|v| !v.is_empty())
        .ok_or_else(|| err("frontmatter 缺 `abstract`"))?;
    let content = body_lines.join("\n").trim().to_string();
    if content.is_empty() {
        return Err(err("正文为空"));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(err("id 仅允许小写字母/数字/连字符"));
    }
    Ok(SkillSource {
        id,
        abstract_text,
        content,
    })
}
