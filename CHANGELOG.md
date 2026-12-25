# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.3.6] - 2026-12-25

### Added
- **`valid_from`：断言何时起成立（记忆本体 v0 第八批）**：迁移 10 加列
  `vfs_facts.valid_from TEXT` + 迁移 11 存量回填（`= updated_at`）；`Fact` 加
  `valid_from: Option<String>`（`facts_of` / `conflicts` 读取）；`FactsRepo::put` 的两条
  INSERT 均置 `datetime('now')`（默认 = 写入时刻；同值刷新不动它）。
- **实体 id 约束（记忆本体 v0 第七批）**：`core/src/memory/entity.rs`——
  `normalize_entity_id`（压空白 + 小写；storage-sqlite 的 `replace_entities` 改为引用
  core 这一份）+ `ensure_entity_on`（upsert 不覆盖已有实体的 kind / name / aliases）。
  `FactsRepo::put` 同一事务里先归一 subject + 确保实体存在（空 subject → `invalid_input`）；
  `topic_owner` 查词同步归一（remember / MemoryWriter）。
  存量：`normalize_fact_subjects(db)` 幂等单事务（归一 + 撞唯一索引的按
  `(confidence 高, id 小)` 收敛 + 建缺失实体），启动期与每日演化各一个触发点。
- **新关系提案：动态关系（记忆本体 v0 第六批）**：`RelationDef { id, label, single }`
  （`core/src/common/types/memory.rs`，`MemoryRelation::def()`）；`core/src/memory/ontology.rs`
  新增动态关系数据 `tianyan://agent/ontology/relations`（JSON）+ 缓存，
  `MAX_DYNAMIC_RELATIONS = 32`；`resolve_relation` 返回 `RelationDef`（内置 → 动态关系
  id / label → 动态别名）；`relation_by_id` / `all_relations`（normalize 的 `IN` 列表与
  `violating_topics` 用动态全集）；演化输出 `relation_proposals`（`from` 在候选池且
  attempts 合计 ≥ 3）→ `apply_relation_proposals` 学新关系 + 学别名 + 清候选；
  启动 `reload_ontology`（关系 → 别名）。
- **词表自长：动态别名（记忆本体 v0 第五批）**：`core/src/memory/ontology.rs`——
  动态别名的 VFS 数据 `tianyan://agent/ontology/aliases`（JSON `{"别名":"relation_id"}`）+
  进程内缓存；`resolve_relation`（静态 16 关系 → 动态别名）替换写入侧 6 个
  `MemoryRelation::resolve` 调用点（remember / FactsRepo::put / MemoryWriter / normalize /
  演化 facts）。演化输出新增 `predicate_merges`（`from` 必须在候选池，`to` = 16 关系 id
  或 `drop`）→ `apply_predicate_merges` 学别名并清候选；预算 `MAX_DYNAMIC_ALIASES = 200`
  （超出整批拒绝）。服务启动先 `reload_relation_aliases`。
- **词表外谓词候选池（记忆本体 v0 第四批）**：新表 `fact_predicate_candidates`
  （predicate / attempts / first_seen / last_seen / sample）+ `core/src/memory/candidate.rs`
  （`record_predicate_candidate` / `list_predicate_candidates` / `clear_predicate_candidate`）。
  `remember` 词表外拒收与演化任务 facts 词表外跳过都先记候选池（不再只 `warn!` 掉）；
  演化材料在【知识状态】后附「【本体候选·词表外谓词】」top-20。消费/归并落地尚未做。
- **存量事实谓词自动归并（记忆本体 v0 第三批）**：`core/src/memory/normalize.rs` 的
  `normalize_fact_predicates(db)`（幂等、单事务）把 `vfs_facts.predicate` 从自由文本归到
  16 个受控关系（`MemoryRelation` id/别名 → `MANUAL` top-200 模型判定 → 长尾正则）；
  未归类行删除；归并后唯一索引冲突 / 单值关系多活值按 `(confidence, id)` 收敛。两个
  自动触发点：服务启动 `AppState::spawn_fact_predicate_normalize`（历史用户升级零操作）
  与每日演化任务 `collect_reorg_plan`（兜底）。真库 dry-run：3,898 行 → 可归 2,863（73.4%）
  / 未归 1,035（26.6%）。
- **对话内即时写入记忆的工具 `remember`（ADR-062 §9 遗留的「即时工具」）**：模型在会话
  中调用 `remember(category, topic, content, facts[], basis?, importance?, id?)`，写入走
  `MemoryWriter` 唯一契约（正文 + L0 摘要 + 结构化事实 + 立即重建向量），写完即可被
  检索，不再等每日演化。三道闸：① 类别白名单（只收 `preference` / `fact` /
  `decision`）；② 同主题不新建——先查 `FactsRepo::topic_owner`（首条事实的
  `(subject, predicate)`），再查 `vfs_entries.topic`，命中即改写既有条目
  （`action=revise`）；③ 会话配额 `SESSION_REMEMBER_QUOTA = 8`（超出拒绝，留给每日
  演化）。置信度由 `basis` 映射（服务端定，不进模型数值）：`user` → 1.0、缺省
  `inferred` → 0.4；`source = "session"`。装配：`ToolContext.database` +
  `ToolRegistry::with_database`（`AgentBuilder` 与 `with_background_task_db` 同点注入
  同一 `Database`）。测试：`core/src/agent/tool_registry/memory_ops_tests.rs`。

### Changed
- **摘要任务停止抽 facts（记忆本体 v0 第二批）**：`SummaryEngine::generate_structured`
  不再产 `facts`（`StructuredSummary.facts` / `ExtractedFact` 删除，旧输出的 facts
  被 serde 忽略）；`StorageBackend::replace_structure(uri, entities, facts)` →
  `replace_entities(uri, entities)`——只替换 `vfs_entry_entities`，不再
  `DELETE FROM vfs_facts` / 插入 facts（此前每轮摘要都会把 writer 写的词表断言冲掉）。
  事实（断言）只来自写入者：`remember` / 演化任务。
- **记忆本体 v0：写入侧改用 16 个受控关系（词表内选）**：新增 `MemoryRelation`
  （`core/src/common/types/memory.rs`：16 个关系 id + 中文标签 + 单值/多值 + 别名归一
  `resolve`）。`remember` 的 `facts[].predicate` 必须是关系 id 或中文别名，否则
  `invalid_input` 拒收（错误信息列出 16 个 id）；`MemoryWriter::write` 把谓词归一为
  规范 id、正文事实块显示 `id（中文）`；演化任务的 `facts` 谓词词表外跳过（`warn!`），
  提示词要求写词表 id。`FactsRepo::put` 按基数分叉：多值关系（constraint / preference /
  …）不再走「同主题单活值」取代状态机（同 object 刷新、否则 active 并存），单值关系
  （definition / purpose / location / source）照旧按置信度取代；`violating_topics()`
  只统计单值关系。词表与能力问题见 `docs/architecture/memory-ontology.md`。

- **GPUI 栈升级：`gpui-kit 0.12` → `1.1`（默认后端切到官方独立仓库的 `gpui 0.3.0`）**：
  Zed 于 2026-12-09 把 GPUI 拆到 `zed-industries/gpui` 并发布 `gpui 0.3.0`，
  `gpui-pre` 引擎快照包不再存在（gpui-kit 1.1 的默认 feature 仍叫 `gpui-pre`，
  但它指向官方 `gpui 0.3.0`；另有一个可选后端 feature `gpui-fast`，本仓库未启用，
  宏 crate `gpui-pre-macros 0.3.16` 仍被 gpui-component 依赖）。改动：
  `gpui-kit = "1.1"`；`profile.dev.package` 的 `gpui-pre` → `gpui` / `gpui_platform`，
  并补 `gpui-base` / `gpui-macros`；`[patch.crates-io] gpui = { path = "vendor/gpui" }`（`vendor/gpui-pre`
  已删，8 个 `[天演 patch]` 逐条平移到 gpui 0.3.0 的 `list.rs`）；`tree-sitter`
  0.26 → 0.27（gpui-component 1.1 要求 `^0.27.2`，同一二进制 `links = "tree-sitter"`
  只能一份）；`cx.open_window(...)` 返回 `Task<Result<…>>` → `.await.expect(…)`。
  验证：`cargo check --all-targets`、gui-native 测试、`scroll-probe` 13 条、
  `.\scripts\test.ps1 lint` 全绿。

### Fixed
- **1.101 clippy `items_after_test_module`（3 文件）**：`core/src/agent/tool_params.rs`、
  `core/src/session/types.rs`（`mod tests` 与 `mod model_selection_tests`）、
  `server/src/api/config/handlers.rs` 的测试模块之后还有 items → 测试模块整块移到文件末尾。
  由 CI 的 `rust-toolchain@stable` 拉 1.101（ 12-22 发布）暴露，本地 1.100 看不到。
- **会话消息 `message_id` 重复（迁移 v12 去重）**：存量 3 组 6 行重复（role='tool' 空
  占位、seq 相邻）让 `idx_session_messages_msgid` 的 UNIQUE 升级失败（每次启动 2 条 WARN
  + `find_seq` 不确定）。v12 按 `(session_id, message_id)` 分组保留 `seq` 最小一行、
  删其余；同次启动 `ensure_msgid_unique_index` 即可升成 UNIQUE。
- **GC 把 `agent/learned/archive` 目录当「过时规则」**：`scan_learned_rules` 不过滤
  `is_directory` → `move_entry` 不支持含子条目目录，每 6h 一条 WARN 空转。跳过目录。
- **`default_cron` 换算不了 → 每次启动 WARN**：旧默认 `0 0 */24 * * *` 不在
  `interval_from_cron` 的可换算模式里（`*/N` 只认秒/分位），提示「可从配置中删除该字段」
  而删掉字段又回落同一默认值 → 告警永不消失。默认改 `0 0 0 * * *`（每天 0 点 → 24h）。
- **`text-embedding-v4` 未入内置规格表**：`bailian / text-embedding-v4` 入表
  （8,192 输入 / 无输出 / advertise=false，阿里云百炼官方口径）——不再对 embedding
  模型打「未匹配内置规格表，使用默认 32K/8K」WARN。
- **GUI ```sql 代码块未注册语言**：启动时把 `sql` 注册为 plain 语言（无语法，走
  build_inert）→ 不再打 `SyntaxHighlighter init failed … language "sql" is not
  registered` WARN（组件库内置 tree-sitter 语言 13 种里无 sql）。
- **自审 `VERDICT: FAIL` 被判成 Pass**：`plugins/policy-review/src/judge.rs` 的
  `parse_judgment` 先判 `PASS`、再判 `NEEDS_CHANGES`，`FAIL` 落进 else 分支
  （`exit_code == 0` → `Pass`），而生产调用点 `LlmTaskReviewer::review` 恒传
  `exit_code = 0` ⇒ 模型答 `VERDICT: FAIL` 永远判通过（自审形同虚设）。改为显式
  识别 `FAIL`（顺序 `NEEDS_CHANGES` → `FAIL` → `PASS`），`exit_code` 只在
  **完全没有 `VERDICT:` 行**时兜底；补零退出码 `FAIL` 与 `review()` 入口用例。
- **`move_entry` 丢断言与实体关联**：`VfsCore::move_entry` 只搬家
  relations/aliases，随后的 `delete_entry(source)` 按前缀级联删 `vfs_facts` 与
  `vfs_entry_entities`（ADR-058/059）。新增 `StorageBackend::move_entry_structure`
  （默认空实现 + sqlite 实现：`UPDATE OR IGNORE` 迁移 facts / 关联并清掉冲突残留），
  在删源前调用，失败即中止移动（事实不可重建）。
- **工作集 `append` 非原子**：`core/src/agent/working_set.rs` 加 `append_lock`
  串行化 `append` 与 `ensure_fresh` 的比对/重建，`last_seq` 改 `fetch_max`；并发
  `ensure` 不再因「误报收口违规 → 重建 → 原 append 再 push」产生重复条目或
  seq 索引错位。补并发回归用例。
- **失败轮也提交通知水位**：`Agent::finish_turn` 的 `cancelled: bool` 换成
  `TurnOutcome { Success, Cancelled, Failed }`（`agent/types.rs`）——`AgentLoop` 的
  `Err` 分支与唤醒轮重试耗尽不再被当成正常收尾；只有 `Success` 提交 `notice_cursor`，
  `Failed`/`Cancelled` 不续跑也不补唤醒。补失败收尾用例。
- **配置保存非原子写**：`service/config/src/loader.rs::save_to_file` 改「同目录
  temp + rename」并加进程级互斥（段保全的读改写变成原子）；加载解析失败时
  保留坏文件副本（`.corrupt-<ts>`）并 `warn!`。
- **REST 创建定时任务零校验**：`POST /api/v1/scheduled-tasks` 创建先过
  `validate_create`（名称/指令非空、间隔 ≥ 60 秒、日历时刻可解析、weekdays 合法）
  → `invalid_input` 映射 400；工具创建走同一份校验；`update` 的 schedule 改动同口径。
- **GUI `loading_older` 跨会话写错槽**：`gui-native/src/app.rs` 的
  `load_older_messages` 落地时先按**发起会话**清 `loading_older` 再判 stale
  （此前写的是当前会话槽 → A 的槽永远 true，切回后「加载更早」永久失效）；
  `load_messages_with` 失败分支补 `is_stale_for` 守卫。
- **审批三条绕过**（`plugins/policy-approval/src/workflow.rs`）：① `confirmed_actions`
  放行加 `!forced_prompt` 守卫（「总是询问」命令不再被一次确认永久放行）；
  ② `CommandPattern` 改走 `judged_command_name` 剥壳口径（`sudo rm …` 不再绕过
  `Deny + CommandPattern("rm")`；多词模式按剥壳后的命令判前缀）；
  ③ `PathMatch` 真正实现（段边界路径前缀：Read/Write/ApplyEdit/ApplyPatch 含补丁目标
  /SearchCode scope/ExecuteCommand cwd），`ArgsMatch` 显式 `warn!` + 构造期告警，
  `matches_condition` 去掉 `_ => false` 兑底（新增变体编译即报错）。
- **网络三处**（`plugins/tools-web/src/web.rs`、`mcp/src/client.rs`）：`validate_public_url`
  改 `IpAddr` 谓词判定（补 `169.254.*` / `100.64/10` / IPv4-mapped IPv6 / 域名解析后校验，
  不再误杀 `172.15` 等公网地址）；`web_fetch` 包总超时（`tokio::time::timeout`，读空闲
  不等于总预算）；MCP `call_tool_detailed` 加超时。
- **演化 merge 走 `MemoryWriter`**（`plugins/task-evolution/src/evolution_task.rs`）：
  合并改经 `memory_writer(ctx).write(..)`（事实 / topic / importance / 向量一次做全）；
  被合并成员的事实 `repoint_source` 在归档**之前**；`revive_from_archive` 拆为
  `archived_copy` + `reclaim_archive`（新内容写成功后才删归档副本；memory/skill/rule
  三处同步）。
- **调度 / 事件**：`task_scheduler.rs` 新增 `exec_busy`（compare_exchange + Drop 守卫）——
  `run_now` 与扫描循环共用执行互斥（忙时 run_now 返回 `skipped` 而非并发跑同一任务；
  扫描循环忙则本轮跳过且不结算游标）；`settle_fire` 后、`execute_task` 前立即
  `persist_state`（重启不重跑同一时刻点）；`server/src/api/events/processor.rs` 的
  `task:` 动作改 `tokio::spawn`，消费循环不再被长任务阻塞。
- **插件三条**：`provider-llm` SSE 流末无换行尾行补换行再解析（不再丢最后一块）；
  `provider-embed` 发送路径补动态会话头（与 chat 同序：静态 → 动态 → bearer）；
  `FailureKind::of(&TianyanError)` 派生（超时/取消 → Transient、invalid_input → Input，
  其余 Logic）+ tool-pipeline 监听器改用派生（瞬态/输入错误不再落经验规则）。
- **存储两条**：`delete_entry` 六段级联收进单事务；「无主实体」判据补上
  `vfs_facts.subject`（`ensure_entity_on` 只建实体不建 entry 关联，旧判据会删掉
  只被事实引用的实体）；新增 `StorageBackend::touch_access_atomic`（sqlite 一条
  UPDATE 只碰计数/时间两列），`VirtualFileSystem::touch_access` 优先走原子路径
  （不再用 UPSERT 全列回写覆盖并发写入的 L0/L1）。
- **Agent 两条**：`execute_parallel` 按 calls 下标回填并用 `JoinError::id()` 将
  panic/abort 的任务映射回原调用（合成失败结果，tool_call 不再缺结果；同批复用
  同一 call id 也不再互相覆盖）；`sweep_idle` 删前二次确认（强引用计数仍为 1），
  `is_idle` 改 `try_lock` 快照（不在注册表锁内 await）。
- **GUI 两条**：`send_draft` / `send_text` 在 busy 时返回 `Err`（不再静默成功
  并清空草稿）；客户端 HTTP client 加超时（普通 30s / 建连 5s / 上传 600s，
  SSE 只对建连+首包 15s、长连接不设总超时）。
- **尾部动态段也走项目作用域降权**：`ContextPort::load_turn_memories` 新增
  `working_directory: &WorkingDirectory` 入参（与 `load_injectable` 同一份判定结果）；
  `policy-context` 尾部段复用前缀段同一 `classify_scope` / `scope_factor`（此前前缀
  滤掉的异项目条目会从尾部注入回来）。
- **`reminder_task` 采样**：改递归采集（此前只看 `memory/` 顶层目录 → 常空转）+
  过滤归档/系统路径（`is_system_path`，不采已退役条目）+ 按 `updated_at` 取最新 N 条；
  `summary_task` 的 `processed` 假门控（`if is_processed { return Ok(false) }` 后紧跟
  `Ok(false)`）删除。
- **GUI 性能 / 交互**：消息图片解码结果跨帧缓存（`thread_local` 有界 24 张，
  `Arc<Image>` 复用）；消息表派生值（高度表 / 时间锚 / 产出物）按表版本缓存；3s 轮询
  值未变不再 `notify()`；尺寸表键改 `(seq, role)`（占位行 `seq==0` 不再相撞）；
  模态框支持 Esc 关闭。
- **文档漂移**：`AGENTS.md` 插槽数（10 工厂 / 10 插槽 / 8 前缀）；`module-map.md` 补
  `memory` 模块行、清 `executor`/`snapshot` 过期文件清单、去 `tauri/` 残留、补
  `tools-ops` 命令清单；`data-health-check.md` 表清单（17 张）；`api-endpoints.md`
  与 routes 对账；`contracts.md` 失效引用修正。
- **低风险清理**：删未使用 workspace 依赖（`clap` / `cargo_metadata`）；
  `check-plugin-deps.py` 把 `provider-client` 收窄到 `provider-llm`/`provider-embed`；
  收起死入口 `execute_command_action(_cancellable)` 的公开导出（`pub(crate)`，不再 re-export）；
  删 `fetch_text` 的 `content_type` 死分支；`TOOL_HEALTH_BAD_RATE` 改名
  `TOOL_HEALTH_SUCCESS_FLOOR`；演化报告「上次周期」取摘要行而非标题行。
- **Agent 两条**：`normalize_tool_pairs` 认领上界 = 下一个 `assistant(tool_calls)`
  （不再跨轮错配 / 视图随链漂移）；`execute_tool_calls_with_role` 按**原始 tool_calls
  顺序**回填（被拒与放行交错时不再乱序）。
- **记忆本体**：`reorg` 每日变更上限覆盖合并（合并 + 归档合计 ≤ 10，截断数可见）；
  `ontology` 读改写加进程级互斥；别名解析不再因动态关系缓存未加载而丢动态目标
  （改形状校验）；`normalize_fact_subjects` 幂等快路径（全库已合规时不开写事务）。
- **存储**：`move_entry_structure` 一并迁移 `vfs_entries.topic`（此前 `write_entry`
  列清单不含 topic → 搬家后主题键丢失）；迁移 v5 在建 `uq_facts_value` 前先按
  (confidence 高, id 小) 去重（存量重复不再导致启动失败）。
- **演化删除通道可能删掉唯一归档副本**：`task-evolution` 的 `find_entry` 跳过
  `is_archive_path` 归档子树——删除通道拿它找「活条目」，命中
  `memory/archive/{id}` 会让 `archive == original`（同一个 URI），写回后
  `delete(&original)` 把唯一的归档副本自己删掉（内容不可恢复）。补回归用例。
- **`get_task_log` `limit=0` 翻页打转**：`limit` 钳到 `[1, 1MB]`（旧实现只有上限
  → `limit=0` 读出 0 字节、`next_offset == offset`，按游标循环的客户端会原地打转）；
  `offset` 越界钳到文件尾（不再原样回显）。
- **`scheduled_agent_tasks.json` 落盘不原子**：改同目录 temp + rename
  （`write_file_atomic`），失败 `error!` 不再 `let _ =` 吞掉；读取解析失败时把坏
  文件隔离为 `.corrupt-<ts>` + `warn!`（旧实现直接 `return`，一次半写就让全部
  用户定时任务无声消失且无据可查）。补隔离回归用例。
- **死配置清理**：删 `EvolutionConfig.mechanism` / `idle_episode_hours`、
  `CompressionConfig.preserve_recent_messages` / `min_messages_to_compress`
  （核实无任何生产读取点；默认 `Hybrid` 策略走全量摘要）。
- **GUI 诊断与偏好落点**：`scroll_diag` 改默认关闭（`TIANYAN_GUI_SCROLL_DIAG=1`
  才开）、开启时缓冲批量落盘（8 KB / 2 s，不再每行 3 次同步系统调用）、产物路径
  跟 `storage.data_dir` 走（`{data_dir}/logs/gui-scroll.log`，原写死
  `%LOCALAPPDATA%\tianyan\logs`）；客户端 `gui-prefs.json` 从数据目录（服务端
  独占写域）移到配置目录侧（与 `tianyan.toml` 同级）+ 原子写 + 旧位置兼容读。
- **已知限制**：`docs/known-limits.md` 补第 16 条（`executions.injected_uris` 写侧
  零生产者，恒 NULL）。
- **定时任务触发消息缺任务名与触发时间**：`ScheduledAgentTaskHandler` 此前把任务指令原文
  直接作为用户消息（`Message::user(&self.prompt)`）——模型看不到「今天几号」，只能顺着
  上文猜日期（实测「认知拓展」第 011 篇标成 2026-12-20，实际触发 2026-12-23 09:00；
  顺着时间戳核对另有 4 篇日期同错）。现在新增 `fire_message(name, prompt, now)`：消息头
  一行 `【定时任务「<任务名>」触发 · 2026-12-23 09:00（周三，+08:00）】` + 空行 + 指令原文；
  `ensure_session` 与 `run_agent` 都走它（handler 新增 `name` 字段，`register` 传入）。

## [1.3.5] - 2026-12-15

### Changed
- **工具描述瘦身（tools 数组 token −19%）**：36 个非 MCP 工具的 description 压成一句话
  （7,731 → 2,827 字符，−63%）；参数 schema 的开发者注释（历史/设计取舍/ADR 引用）
  移出 `///`（schemars 会把 doc 注释原样搬进 JSON Schema 的 description）→ 参数描述
  15,038 → 11,486 字符；跨工具的行为纪律（todo 何时用/颗粒度/完成即重发、
  compress_context 调用即结束本轮、delegate 异步、临时产物路径、grep/read_file 优先）
  统一搬到 soul 的「## 工具纪律」段（只写一处，不再每工具重复）；新增描述字数门禁
  （`tool_catalog::first_over_budget`，预算 140 字，`cargo catalog-check` 超限即红）。
  实测 `/api/v1/tools`（同一 61 工具）：51,984 → 43,294 字符；按 core
  `token_estimator` 口径 30,893 → 24,954 token（−19%）；其中 description
  6,207 → 2,888 token（−53%）、params 24,940 → 22,405 token。
  工具目录重生成（`docs/architecture/tool-catalog.md`）。

### Fixed
- **再次点击程序会开第二个窗口；托盘左键点了没恢复；右键菜单多一个「隐藏到托盘」**
  （用户实测）。单实例（`gui-native/src/single_instance.rs`）：命名互斥量
  `Local\TianyanGuiSingleInstance` 判「是不是已有实例」——`CreateMutexW` 的
  `ERROR_ALREADY_EXISTS` 是原子的，**同时启动的竞态**（ADR-051 后果 3）一并治了；
  已有实例 → 新实例 `SetEvent` 命名事件 `Local\TianyanGuiActivate` 后退出，首实例
  的等待线程调 `tray::show_main_window()`（`SW_SHOW` + `SetForegroundWindow`，藏到
  托盘也照样亮出来；等窗口最多 3 秒以覆盖首实例还在建窗口的窗口期）。旁路（起
  新实例）：`--new-instance` / `TIANYAN_GUI_NEW_INSTANCE=1`，或自动化端口
  `TIANYAN_GUI_AUTOMATION_PORT` 已设（回归脚本的隐藏实例不抢日常实例）。
  托盘：左键单击 = 「显示主窗口」（之前只接了 `MenuEvent`，`TrayIconEvent` 没人读）；
  右键菜单删掉「隐藏到托盘」（关闭按钮已是藏到托盘），`TrayCommand::Hide` 随之删除。
- **产出物「打开文件夹」图标打开的是桌面而非文件所在目录**：快照树里的相对路径
  是正斜杠（`.scratch/world-model/index.html`），`Path::join` 不转换 → 传给
  `explorer /select,` 的是 `F:\wd/.scratch/…` 这种混合斜杠路径；explorer 把 `/`
  当开关符，解析不出路径就静默回落到默认文件夹（实测打开的正是
  `C:\Users\andre\Desktop`）。修法：`native_display()` 在 Windows 上把分隔符统一
  反斜杠（`reveal_in_folder` 与 `open_with_default` 共用）；explorer 参数改
  `raw_arg("/select,\"<路径>\"")`（引号只围路径——`.arg()` 在含空格路径时会把整个
  参数包引号，explorer 同样不认）。判别测试：
  `artifact_reveal_path_has_no_forward_slashes_on_windows`（归一后不含 `/`）、
  `artifact_abs_path_rejects_empty_workdir_and_traversal`。
- **会话级模型选择：会话头是唯一事实 + 前端所见即所得**（用户实测：「新建会话，
  在会话开始的时候选了 max，重装回来还是 default」）。定下的口径：前端显示什么就
  发什么（`model` / `provider` / 思考强度**每轮都带**）；后端收到先校验（provider
  启用且含该模型、thinking 在该模型声明的档位内，`off`/空归一成 None）——合法就写
  进会话头，不合法报错（chat 流式入口先给 400，core 落库前再校验一次）；然后**一律
  用会话头**发起请求（头里的模型/provider 被用户删改 → 同样报错）。新会话打开时
  显示「设置里的默认模型 + default」，不再继承上一个会话的选择。
  改动：`session::types::validate_model_selection` / `normalize_thinking`（唯一校验
  口径，`PUT /sessions/{id}/model` 与 chat 共用）；`Agent::resolve_turn_selection`
  取代「请求 > 会话头 > 默认」的 `resolve_model_selection` + `persist_turn_model_selection`
  （唤醒轮同样走它，头失效即报错）；前端 `send_text` 每轮带 `current_model_pair()`
  （界面显示的那份）+ `thinking`（default 显式发 `off`）；`start_new_session` 不再
  继承上一会话的选择；`chat_stream_handler` 预校验；演化综述调用方补 provider。
  判别测试：`validate_model_selection` 三条（合法归一 / 未知或禁用 provider 与未知
  模型 / 未声明档位）。
- **待办/目标窄条默认展开，条目一多遮住整页**（用户实测：38 条已完成待办把
  页面遮住）。对齐 DSH `TodoPanel`：① 缺省折叠（字段 `todo_bar_expanded`，
  `derive(Default)` → false；header 的 `待办 N 项（进行中 N）· 完成 N` 仍直接
  可读，要看明细再点开）；② 展开且条目 > 6 时列表限高 180px + 内部滚动（外层
  定高、内层 `overflow_y_scrollbar`，与 DSH `.list{max-height:180px;overflow-y:auto}`
  同形）；自动化口 `/state` 的 `todo_bar_collapsed` 与 `/act` 的 `collapsed`
  参数口径不变（内部换算）。

- **后台命令日志互相覆盖：文件名用了进程内计数器**（`command_logs/` 是全体会话
  共享、跨进程持久的目录，而日志名是 `{id}.log`，`id` = `cmd_{seq}` 里的 `seq` 是
  `CommandManager` 的进程内 `AtomicU64`，每次 `CommandManager::new`——进程启动、
  每次非 MCP 配置热重载重建 agent——归零）。现场取证（`D:\tianyan\command_logs`，
  722 个 `cmd_*.log`）：按 mtime 分组恰好是 6 轮进程的「最高水位残片」——12-08
  跑到 721、12-10 跑到 315、12-14 跑到 297 / 264、12-15 两轮跑到 58 / 48；后一轮
  从 `cmd_0` 重写把前一轮的 0..N truncate 掉，累计约 1,700 条命令只剩 722 个文件
  （约 6 成已丢）。修法：① 任务 id 改 `cmd_{uuid12}`（48 bit 随机）——顺带修同一
  根因的第二面：id 会随结果/通知留在会话消息里，重启后复用旧序号会让历史里的
  `task_id` 指到另一个任务；② 日志落 `{logs_dir}/{session_key}/{id}.log`
  （按会话分桶，`session_dir_key` 净化 session id 防 `..` / `/` 穿越）；③ 同族命名
  一并收：`bt_{uuid8}` → `bt_{uuid12}` 且 `task_results/{session_key}/{id}.md`、
  `tool_output/{session_key}/{tag}-{ms}-{rand8}.txt`、旧同步路径
  `exec-{uuid8}.log` → `exec-{uuid12}.log`。判别测试
  `test_command_log_survives_manager_rebuild`（重建 manager 再跑一条——旧实现两次
  都是 `cmd_0.log` 必红）+ `test_command_log_is_session_scoped_and_sanitized`；
  `session_dir_key` 单测（穿越串 / 空串 / Windows 保留名 / 超长）。
- **「后台命令完成后不自动汇总」——自动轮保险丝把正常的长任务接力误杀了**
  （用户实测 2026-12-15：`cmd_18` 的「后台命令完成」条已出现，之后再无汇总轮）。
  取证（session-18f0fa63c424bbbc）：08:46:20–08:55:16 连续 10 次自动轮，每轮都由
  上一条后台命令完成 / 失败通知拉起、且**每轮都在干活**（apply_edit 改 SFC、
  `npx vue-tsc` / `npm run check`、git add），08:57:52 日志
  `自动轮保险丝熔断 … rounds=10 elapsed_secs=691 limit=10`；同一时刻 `cmd_18` 的
  完成通知（seq 1533）落库，`notice_cursor = 1528`、`has_pending_notice = true`，
  但 `AgentWakeForwarder::wake` 的 `allow_auto_turn` 返回 false → 不再起轮；
  熔断保持到用户新消息 ⇒ **该会话之后所有通知都不再自动汇总**。
  根因：保险丝的判据是「连续自动轮次数」，区分不了「每轮都交付并干活的正常接力」
  与「什么都没交付的空转」（2026-12-14 的无限唤醒是后者：`notice_cursor` 不动）。
  阈值 10 的假设「正常长任务自动接力极少超过 10 次」也被证伪——一条后台命令完成
  通知拉起一轮，一个批量改造任务的 10 条命令就是 10 轮。
  修法：计数改为「连续**无进展**自动轮」——轮末 `finish_turn` 之后若
  `notice_cursor` 比轮开始前大（交付了新通知）→ `note_auto_turn_progress` 清零；
  只有水位没动才累加，10 次仍熔断、仍保持到用户新消息（防空转的兜底不变）。
  判别测试 `test_auto_turn_progress_resets_fuse_counter`（删掉清零立刻变红）+
  结构断言 `auto_turn_progress_is_wired`（成功出口必须接记账）。

- **「停止」后仍可能补唤醒一轮**（同族：放锁后的补偿入口没有取消闸门）。
  2026-12-14 的「取消后不补唤醒」只接在 `run_turns_with_notice_check`（轮内延迟重试）
  与 `flush_continuation_unless_cancelled` 上，而放锁后的补偿入口
  `Agent::wake_for_pending_notice` 不看取消：取消的轮不确认通知（at-least-once，
  水位不动）→ 此刻 `has_pending_notice()` 仍为真 → 放锁后请求唤醒 → 立刻起一条
  看不出区别的新轮（用户刚点掉「思考过程 + 工具步骤」，下一秒又是一模一样的轮）。
  修法：`wake_for_pending_notice(session_id, cancelled)` 加参数，被取消直接返回
  false（通知留在库里，用户下次发言随历史带入），5 个放锁出口都传本轮的
  `cancelled`（非流式无取消源传 `false`）；判别断言并进
  `test_wake_after_turn_end_for_pending_notice`，结构断言
  `wake_after_turn_end_is_wired` 锁「流式出口必须传 cancelled」。

- **自动轮保险丝只接了一半，且熔断会自我重置**（结构性加固，承接这次无限唤醒）：
  ① **覆盖**：`Agent::allow_auto_turn` 现在由**两条自动链各自的起轮入口**调用
  （`AgentWakeForwarder::wake` 与 `wake_for_continuation`）。此前全仓只有一处调用
  —— `handle_compression_request`（压缩续跑链），通知唤醒链**没有闸门**，本次
  30+ 轮空转正是从这条没闸门的链漏出去的。
  ② **持续性**：熔断后**保持熔断**直到用户发来新消息（`reset_self_wake_chain`）。
  旧实现在熔断时把计数 `remove` 掉，下一次调用又从头计数 —— 等于「每 N 轮停一次」，
  自动链依旧无限。
  ③ **阈值 60 → 10**：按 6–8 秒一轮，60 次允许空转 6 分钟；10 次约一分钟就能收手，
  正常长任务的自动接力极少超过 10 次（超过说明该由用户看一眼）。
  ④ **结构断言** `auto_turn_entries_are_fused`：两条入口各必须有一次
  `allow_auto_turn`，且轮内「登记续跑意图」处不得再计数（否则一次续跑扣两次额度）。
  ⑤ **触发源记账**：自动轮开始/结束各一条 `info`，带 `kind` 与
  `notice_cursor_before → after` —— 下次出现连环，一行日志就能看出谁在驱动。

- **工具卡高度过高、正文串进相邻项**（用户实测：装 1.3.4 后消息列表不如以前稳）。
  `VirtualList` 先按 size hint 布局，实际更高时 gpui **不裁剪子元素**，内容就画进
  相邻项的区域；而 hint 的兜底原本取全表高度均值，长工具卡被估矮。两处一起改：
  ① 兜底改为**按 role 分桶取同类最大值**（工具卡 40–200px、正文 40–300px 量级不同，
  一个全局均值让两类互相污染；高估只多留白，低估会错位，两者代价不对称）；
  ② 每个列表项外层加 `overflow_hidden()` —— 即使估计偏小，溢出也只能被裁掉，
  不再串到别的卡片上。

- **「后台任务没完成，主会话却一直被自动唤醒」**（用户实测：一个会话 3 分钟里起了
  30+ 轮，每轮 6–8 秒，每轮都只说「本轮无后台任务完成」）。根因是**交付确认只挂在
  注入路径上**：历史组装本身已把「库尾之前的通知」放进本轮上下文（`assemble_with`
  不过滤 system 通知），但 `assemble_context` 结尾只 `mark_consumed(last_seq)`，
  没有记账「这批通知已交付」——而注入路径（`inject_pending_if_any`）只看「组装
  **之后**新落库」的增量。于是装配前落库的通知永远走不到 `note_notice_injected`，
  `notice_cursor` 停在最后一次注入的位置；而它正是唤醒判据
  （`has_pending_notice`）⇒ 每轮收尾都判「还有待交付通知」⇒ 补唤醒 ⇒ 唤醒轮组装、
  退出、再判 ⇒ 无限空转。取证（`diag_notice` 直查库）：本会话
  `notice_cursor = 923` / 库尾 1083，seq 944 的 `[后台命令完成]` 早已在上下文里；
  另一会话 `notice_cursor = 569` / 库尾 732，seq 602 的完成通知同样早已汇总过。
  修法：`assemble_context` 把「历史已包含到库尾」记为**交付候选**
  （`note_notice_injected(last_seq)`），仍由 `finish_turn` 在轮成功收尾时确认、
  取消时丢弃 —— at-least-once 不变。判别测试
  `test_assembled_notice_is_confirmed_at_turn_end`（删掉那句话立刻变红）+ 对照
  `test_cancelled_turn_does_not_confirm_assembled_notice`。另加**空转告警**：唤醒轮
  既无组装记账也无注入记账、却仍判有待交付通知时 `warn`，下次判据分叉在日志里直接
  可见（不再表现为静默的无限唤醒）。

- **新建会话首条消息丢掉模型与思考档位**（用户实测：新建会话选 `max`，会话建立后
  仍是 default，选择器还显示「…」）。根因是**换槽时序**：`send_text` 必须先把
  `current_session` 换成新生成的会话 id（事件按 `session_id` 路由，id 要先定），
  而 `ClientApp::data()` / `data_mut()` 都按 `current_session` 取槽 —— 换槽之后读到
  的是新槽的默认值（`session_model = None`、`thinking = None`、`thinking_loaded =
  false`）。于是首条消息的 `ChatRequest` 里根本没有 `model` / `provider` /
  `thinking`，服务端建会话时按全局默认固化（回来就是 default），选择器又因
  `thinking_loaded = false` 卡在「…」；用户刚选的档位留在草稿槽里被丢弃。
  修法：`prepare_send_slot` 把「取选择 → 换槽 → 写选择」锁成一次动作，并**丢弃**
  草稿槽（避免下一次「+ 新建」带出上一条新会话的旧选择）；`start_new_session`
  清槽时保留模型与思考档位（清的是消息 / 用量这类会话事实，不是用户这次对话的
  选择）。单测 `new_session_slot_carries_selection` 等三条锁住槽位迁移。
- **「停止」点了停不下来：取消之后自动接力又起一轮**（用户实测：连点两次都中止不了，
  界面上一直是「思考过程 + grep / read_file」）。真凶不是「后台任务在跑」——用户当时
  没有任何后台任务，触发源是**未消费通知**：
  ① **主因 · 取消后仍补唤醒**：`run_turns_with_notice_check` 在轮收尾时无条件调用
  `wake_if_pending_notices`。而被取消的轮往往停在「还没走到轮边界注入」的位置，
  收尾时 `ws.has_unconsumed()` 必然为真 → 延后 150ms 请求唤醒 → **新的唤醒轮接手
  继续干活**（同会话、同渲染，用户完全分辨不出这是另一条轮，只能再点一次）→
  再取消、再补唤醒。日志实锤：`AgentLoop 被取消` 在 6 秒内出现三次（turns=3 / 2 / 2），
  每次取消后 1~5 秒内都有新的 `chat_completion_stream`，且该会话消息在「流式处理
  完成」之后仍在增长。修法：取消（含服务关停）时**不补唤醒**，未消费通知留在库里，
  用户下次发言时由轮边界注入自然消费；同理，`pending_continuation`（压缩后续跑）
  在取消时**丢弃**而不是 flush —— 两者是同一条自动接力链。
  ② **残留取消槽让「有没有轮在跑」永久为真**：轮收尾时「用户停止」分支刻意保留会话
  取消槽（本意是让转后台的委托子代理仍能看到取消），但同一个槽是 `has_active_turn` /
  `cancel_active_turn` 的判据 —— 轮早已退出，服务端却一直报告「有活跃轮」：快照帧
  `turn.state` 恒为 running（`apply_snapshot` 每次校正都把前端按回「停止」），停止端点
  也一直返回 `cancelling`（命中一个已无 loop 的旧标志）。已派生的委托子代理在 spawn
  时就克隆了这份 `Arc`（`shared_cancel` → `cancel_mirror`），清槽不影响它们收到取消，
  因此改为**无条件清理**。
  ③ **前端只认 HTTP 200、且没有兜底收敛**：`stop_current_turn` 不看响应体 `status`，
  服务端答 `no_active_stream` 时本地 `busy()` 仍是脏的；而 `turn_state(idle)` 走有界
  事件总线（尽力而为，日志实测大量「消费落后于到达」），丢一条就让按钮永久卡住。
  现在按 `status` 分派、`no_active_stream` 时就地校正，并在取消后按 1s / 2s / 3s
  强制重订阅快照帧（`turn.state` 是权威值）直到不再「忙」。
  另外 `turn_state` 事件本就带 `auto` 字段：自动轮（后台任务汇总 / 压缩续跑）接在
  用户轮后面时，状态行如实写「后台自动续跑中（可再次停止）」，不再让用户误以为
  「停止没生效」。

- **轮收尾收敛为单一出口**（P1）：新增 `Agent::finish_turn`（清会话取消槽 + 发
  `turn_state(idle)` + 确认/丢弃本轮注入的通知），用户轮、唤醒轮、非流式与早期失败
  出口全部只许调它；结构断言 `turn_finish_has_single_exit` 锁住「清槽与
  `turn_state(idle)` 各只出现一次，且不得被条件包住」。改这一处时暴露出**第三个漏判**：
  `process_message_stream` 的早期失败出口（`load_and_build_state` 失败）只发 idle
  不清槽，等于给会话挂上一个永久「有活跃轮」——此后停止端点一直返回 `cancelling`、
  快照帧恒 `running`。
- **唤醒判据从「有未读消息」改为「有未交付通知」**（P2）：`has_unconsumed()`
  （库尾 > 读水位）把本轮自己写的 assistant / tool 也算「有未读」，于是每次正常收尾
  都判「有事要办」→ 补唤醒 → 唤醒轮结束再判再唤醒（2026-12-14 实测 41 次唤醒轮
  vs 20 次用户轮，多余的大半来自这条误判）。新增 `WorkingSet::has_pending_notice()`：
  只认 `is_event_notice`（system + `[后台任务`/`[后台命令`/`[后台服务` 前缀）且 seq
  在 `notice_cursor` 之后的消息。轮末补唤醒与 `AgentWakeForwarder` 的第二道门都改用它。
- **通知不再「注入即消费」**（P2，at-least-once）：注入只记账
  （`WorkingSet::note_notice_injected`），**轮成功收尾**才前推并落库
  （`commit_notice_cursor`）；取消 / 失败只清记账、水位不动 → 下次重新投递。水位
  持久化在新增列 `session_meta.notice_cursor`（迁移 v9；旧会话按库尾起算，不重放历史
  通知）。修的是「注入之后、请求返回之前被取消 → 通知被永久当成已交付」的丢消息通道；
  判别测试 `test_inject_records_pending_but_keeps_cursor`（换回「注入即前推」立刻变红）。

## [1.3.4] - 2026-12-10

### Fixed
- **空会话里思考强度永远显示「…」**：`thinking_loaded` 是「当前显示的值是否已确认」，
  只为两种情况置真——`load_session_model` 的回调（**要求有会话 id**）、以及
  `start_new_session` 里的 `current_session.is_none()` 分支。而应用启动直接进入的空会话
  **两条路都不走**：`SessionData::default()` 的 `thinking_loaded` 是 `false`，选择器于是
  一直停在「…」；`select_thinking` 只写了 `thinking`、没动 `thinking_loaded`，所以
  「不管选哪个档位都显示三个点」（用户实测）。
  两处修：① `thinking_label` 对**空会话**直接用本地值——没有会话记录就没有服务端值可等，
  `thinking == None` 就是确定的 default，不存在「未加载」（1.2.17 那条「不能把未知压成
  default」针对的是「已选中会话、请求在飞」，与空会话无关）；② `select_thinking` 里
  用户**显式选择**即置 `thinking_loaded = true`——「未知」只该存在于「还没选、也还没从
  服务端读到」的那段时间，选择动作本身就把这段时间结束了。

## [1.3.3] - 2026-12-10

### Added
- **演化综述能读到合并候选的原文**（CLS 的重放）：综述员此前只看得到清单里的 L0 摘要
  首行，而两条讲同一件事的记忆摘要往往长得很像却**不该**合并（一条讲结论、一条讲它的
  反例）——只看摘要判别不了，于是「合并」退化成「把几条正文拼起来」：条数降了、信息
  没少、冗余还在。材料新增【候选合并组·原文】段：把重整识别出的同主题组的成员正文
  预读进来（每期 6 组 × 600 字符，压成单行），提示词把「合并前核对原文」从软建议改成
  **逐组必须处置**（写 merge 归纳，或在某条上 update 说明为何不合并）。
- **工具健康度进入演化材料**（证据门控）：材料新增【工具健康度】段，按**工具名**聚合
  近 30 天的调用次数 / 失败数 / 失败率（新增 `ExecutionRepo::tool_health`；原
  `stats` 按 category 聚合，粒度差一层）。此前工具层完全在演化循环之外——描述写在
  Rust 代码里、改不改由人决定，模型误用只沉进日志。提示词要求：调用 ≥10 次且失败率
  >20% 的工具必须处置（补规则或写明该改哪条描述），未达阈值一律不动——偶发失败不
  值得为它写规则。

- **会话内容块体系统**（皮肤参数化 + 与配色正交）：同一会话里此前是**三种可折叠块
  三种长相** —— 思考块（1px 边框 + 三级面填充）、工具卡（1px 边框 + 二级面填充 +
  内部还有第二个折叠头）、后台事件行（无底无框，自成一套），互相衬得难看。
  现在四个块（含压缩标记）共用唯一外壳 `msg::render_block_shell(skin, status,
  header, body)`，各块只提供「头部」与「展开内容」两段，边框 / 填充 / 圆角 / 竖线 /
  头部内边距 / 段间分隔线一律由外壳按 **`theme::BlockSkin`** 画。
  皮肤是**纯几何**参数（描边宽、填充、圆角、缩进、头 padding、分隔线、块间距），
  **不含任何色值**，取色一律走 `colors::*()` 的角色（`BORDER` / `TEXT_TERTIARY` /
  `ERROR` / `SUCCESS`）—— 因此与配色天然正交：3 主题 × 3 皮肤 = 9 组合，不需要为
  任何一格单独调色。三档：**细边框**（U2，默认）/ **扁平**（U1，无容器）/
  **竖线轨道**（U3）。默认取细边框：用户实测三档里只有它观感成立，扁平太散、
  竖线在长会话里抢视线。
  U3 的轨道画在**块自己**身上（2px）；「连续步骤一条线」靠**间距内化进块内 padding**
  实现 —— 相邻块紧贴时两根 `border-left` 直接相接，遇到正文自然断开。
  （试过把轨道画在消息宿主容器上：容器是整条消息，会把 assistant 的正文和代码块
  一起圈进去 —— 用户截图指出后改回块级。）
  四个块的头部统一栅格 `chevron(12) + gap(8) + 语义图标(14) + gap(8) + 名称`：事件行
  是 chevron + 状态图标、思考块没有语义图标（同宽空槽占位）、工具卡此前**用工具图标
  代替了 chevron** —— 三块文字起点各不相同，整列看着是歪的。`BlockSkin::body_pad_x`
  一律等于 `head_pad.x`：展开内容从**箭头列**起步，工具结果的箭头与工具卡头部的箭头
  落在同一条竖线上（用户要的"上下对齐"是**层级指示列贯穿**）。试过对齐名称列
  （`head_pad.x + 42`），子箭头会右移 42px、箭头列反而断开。
  设置 → 外观新增「块体风格」，选中即写 `gui_prefs.json` 的 `block_skin` 键；
  `/state` 暴露 `skin` / `skins` 供自动化断言正交性。偏好文件因此改成「读-改-写」
  合并（早先整份覆盖会互相抹掉两个维度）。
- **会话归档与保留策略**（ADR-061）：`session_meta.archived_at`（迁移 v2）给会话加了
  「从列表拿掉但可找回」的中间态。新增 `POST` / `DELETE /sessions/{id}/archive` 与
  `GET /sessions?archived=true`（主列表与归档视图互斥返回，归档视图按归档时间排序）；
  新增定时任务 `session_retention`（每 24 小时）：最后活动早于
  `storage.session_archive_after_days`（默认 90 天）自动归档，归档早于
  `storage.session_delete_after_days`（默认 180 天）物理删除（级联消息 / FTS / 子会话，
  并清快照目录）。`storage.auto_cleanup = false` 是总否决，两级都不做。
  左栏会话行新增归档按钮、「已归档」视图入口（归档视图里同一按钮变「取消归档」），
  删除确认框提示「只是不想让它留在列表里」可改用归档。
  实测背景：库 1.08 GB 中 `session_messages` 197,608 行 / 约 575 MB，此前只增不减。
- **结构层补齐机制**（ADR-059 §6）：摘要齐全但**没有任何实体关联**且正文 ≥400 字节的条目，
  下一轮扫描会走「只补结构」分支（不重生成摘要）；抽取/写入失败不记 processed，下轮重试。
  此前短内容跳过与结构写入失败都会让条目**永久无结构**。
- **Schema 版本化迁移**（ADR-060）：新增 `schema_migrations` 台账与有序 `MIGRATIONS`
  列表（`SCHEMA_SQL` 为 v1 基线），未来的加列/加索引不再往 init 函数里堆
  「PRAGMA 探测 + ALTER」补丁；插件 `ensure_schema` 只兜底 `vfs_entries`，
  DDL 收敛到 core 单一事实源。
- **插件依赖铁律 CI 校验**（`scripts/check-plugin-deps.py`，接入 `test.ps1 lint`）：
  插件 `[dependencies]` 只允许 core 与 `provider-client`；core / server 不得直接依赖
  能力插件。此前只靠人肉，一次「顺手加个依赖」就能让拆包收益静默回吐。

- **结构层：实体 / 事实 / 共享实体弱边**（ADR-059）：摘要任务对长内容改为**一次调用**
  同时产出 L0 摘要与 `entities` / `facts`（新增 `generate_structured`，失败降级为纯摘要）；
  新增 `vfs_entities` / `vfs_entry_entities` / `vfs_facts` 三张派生表（可重建，随条目
  删除级联清理）。`related` 在 1 跳时对共享实体的条目合成 `relates` 弱边（权重 0.3、
  无出处、不做多跳扩展）——这让「没有写显式引用的条目」也能连出邻域。
  短内容（<100 token）仍全文直用并跳过结构抽取（保住零 LLM 调用的既有契约）。
- **演化任务消费结构层**：阶段 0 读取结构概览（实体统计 / 重复候选 / 事实分布），
  以【知识状态】段注入综述 prompt；重复候选要求「先核对再合并」，同一主体多条事实
  冲突时以证据更强者为准。删改依据从「凭印象回忆清单」变为「对着结构候选核对」。
- **`related` 工具：知识关系图**（ADR-058）：从起点按**结构关系**扩散邻域——显式引用
  （正文里的 `tianyan://` URI）与代码路径提及（`core/src/...` 等），返回压缩文本
  （每行带出处 `uri:L行号`）+ 结构化 `nodes`/`edges`。与 `search_vfs` 分工：后者按语义
  相似度找入口，`related` 按引用关系从入口往外走。`depth` 默认 1、`kinds` 可过滤、
  `max_nodes` 默认 20（上限 60），文本预算 1.5KB。
- **`vfs_relations` 派生索引**：关系从条目正文懒抽取（查询时重建 + 覆盖写），
  **不是内容权威**——删表重抽不丢任何用户数据；`StorageBackend` 增加能力标记
  `supports_relations()`，文件后端明确降级而不是返回空图。
- 实测背景：1,723 条 VFS 条目里正文出现 `tianyan://` 引用的只有 18 条（1%），
  知识之间几乎没有显式关系——这是「多跳查询」缺口的真实规模。

### Changed

- **记忆重整新增「主题内相对零命中」归档判据**（ADR-063 §8）：同 `topic` 组内有人近期
  被命中、而某条成员从未命中 → 该成员进归档候选。判据来源是用户一手判断：「某主题最近
  有被调用，但主题内的其他记忆始终零命中，意味着这些记忆应该进行移除或者和其他记忆进行
  归并。」它补的是真缺口——现有归档判据在**未超限**时完全不产生候选
  （`entries.len() <= limit → continue`），于是 `entity 7/30`、`event 43/60`、
  `fact 79/80` 这些有富余的分类里零命中条目永远不被处置。
  与「全局零命中」的区别：后者可能是 abstract 写坏了（删了会丢唯一记录），而「同主题
  有人被命中」证明检索路径是通的，冷成员只是竞争不过热的那条——冗余证据。
  全冷主题（没人用）不动。报告新增「主题内冷条目」段、合并候选组标注「〔冷〕」，让综述
  员知道该优先吸收哪几条。

- **`execute_command` 的前台等待窗口固定 5 秒，`timeout_secs` 参数删除**（ADR-057 修订）：
  上一版把窗口改成「取模型给的 `timeout_secs`」（缺省 20s、硬上限 3600s），本意是「不要
  让长命令按住主流程」——但只改了进程归属：等待循环仍在 `await` 里，主流程被按住的时长
  一秒没少。实测 78% 的前台超时案例里模型都显式给了 300–2400 秒在硬等，它把这个旋钮
  理解成「命令超时」，而它实际是「卡住多久」，语义错配。
  现在窗口是**系统策略**（5 秒，覆盖实测 61.6% 的短命令），参数删除——**任何命令最多卡
  5 秒**，之后转后台 + 完成时通知（含输出尾部 4KB），模型不必也不应猜「该等多久」。
  等待循环同步改成 `tokio::select!`（等「完成」与「窗口到期」两条线），撤掉原来 20ms
  粒度的 `try_recv` 轮询——旧实现在 600 秒窗口下是 3 万次唤醒。

### Fixed

- **切回会话的定位判据收敛到引擎跟随状态**（「切回来位置在长输出中间附近，不能
  100% 复现」）：旧判据 `!followed_tail && (msg_scrolled_up || anchor_offset > 0)`
  的后两项都是旁路状态——`msg_scrolled_up` 只由 `scroll()` 的滚动回调更新，**滚动条
  拖动**与 `scroll_by()` 都不经过它；`anchor_offset > 0` 在「视口顶恰好对齐某条消息
  顶部」时为假。两者同时为假时判据把「上滚看历史」读成「贴底」，走 `scroll_to_end()`
  → 切回跳到会话最底部（往往正是最后一条长输出的中下部），而且该状态自我延续
  （恢复值本身是 0 ⇒ 下次 park 又存 0 ⇒ 越切越靠下）。现在只依赖引擎的
  `is_following_tail`，两个旁路输入已从 `restore_is_exact` 签名里删除。
  `scroll-probe` 新增两条用例（上滚 2400px 跨未测量区仍逐次精确 60px；切回时锚点
  所在长条缩到 1/6 也不离开那条消息）—— 两条都绿，把「引擎重算导致跳位」这个
  嫌疑排除在外。
  顺带修掉同一族的隐患：`scroll_to`（程序滚动 / 自动化 `scroll_messages`）**不触发**
  滚动监听，旧判据下「程序滚到某处」等于「没上滚过」，下一个流式增量就贴回底部
  （`automation.rs` 里那条「实测复现」的注释就是它）。新判据读引擎的 `follow_state`
  ——`scroll_to` 会正确 `stop_following`——于是不再依赖「谁记得更新旁路标志」。

- **重复点击当前会话导致消息区空白**：`open_session` 只在「切到不同会话」时 park
  视图态，却**总会**调 `restore_view_state()`；同一会话的快照在切过来时已被
  `parked.remove` 取走，于是必然落到 Miss 分支 → `reset_view_state()` 把
  `msg_list_state` 换成 **0 项**列表。紧随其后的服务端快照帧又被 `apply_snapshot`
  的 `protect_inflight`（流式中且消息非空）跳过 `splice`，列表就一直停在 0 项。
  用户侧表现：「重复点会话就空白了，再点输入框又恢复」（恢复是下一次快照帧恰好
  落到非保护分支）。修法两处：① 同一会话点击**幂等早退**，不再重建任何视图态
  （滚动位置 / 折叠 / 分页游标 / 草稿都不该被重置）；② `protect_inflight` 追加
  `item_count > 0` —— 列表空着时「保护正在展示的流式内容」是空命题，它兜住的不只是
  这条路径，还有「快照被 LRU 挤掉后重进一个正在跑的会话」这类同形状态。

- **滚动诊断日志加时间戳**：`%LOCALAPPDATA%\tianyan\logs\gui-scroll.log` 每行前缀
  `[HH:MM:SS.mmm]`。此前没有时间字段，「相邻两行」既可能是同一帧的两次变化、也可能
  隔了几十秒，现场判读会得出相反结论。

- **归档/系统路径退出检索空间（过滤下推到向量库，不再占 top-k 名额）**：归档是
  `move_entry` 搬迁——内容与向量一起搬到 `archive/` 路径，**向量仍在库里**；而
  「不参与检索」此前只在取回 top_k **之后**用 `system_paths::is_system_path` 逐条
  剔除。每列只取 top_k 行，归档条目挤掉的正是活跃条目的名额（`agent/learned`
  实测 806 条里约 677 条在归档区），表现为「库里明明有内容，检索却返回空」。
  修法：把同一判定物化成前缀清单（`system_paths::excluded_uri_prefixes()`，与
  `is_system_path` 同源，一致性由单测锁定），经
  `VectorStorage::search_abstract_and_overview_excluding`（S 级契约的**新增**方法，
  带默认实现）**下推**到 LanceDB `only_if`，在 ANN 之前筛行；出口侧保留一层兜底。
  与 namespace 过滤当年踩的是同一个坑（取回后 `retain` → 全局 top_k 被占满）。
  判别测试：5 条归档（cos=1）+ 5 条活跃（cos=0.9）、top_k=5，下推后必须返回 5 条
  活跃条目（旧实现返回 0 条）。

- **同主题合并产物的 L0 摘要是一串 uri（合并即失联）**：`merge_group` 把成员正文按
  `## 合并自 <uri>` 拼起来，而 `MemoryWriter::render_abstract` 在 `abstract_text` 为空
  时取**正文首行**当 L0 摘要——合并产物的摘要因此变成 `## 合并自 tianyan://memory/…`。
  L0 是双层检索打分的唯一依据（ADR-001），这类条目会以一串 uri 作为语义向量，从此
  匹配不到任何查询。修法：正文首行改成 `# {topic}`（可读标题 + 一行合并说明），摘要
  显式给「主题 + 各成员首行」而不回退到正文首行。

- **技能/经验的子目录条目从未进过综述清单**：`collect_inventory_ns` 遇到目录直接
  `continue`，只列顶层文件。实测生产库 skill 402 条活跃叶子只有 73 条在顶层、
  agent/learned 801 条只有 125 条——**82% 的技能与 84% 的经验对综述员不存在**，而
  看不见就不会被合并、改写或淘汰。修法：递归采集（归档子树跳过），同时把清单改成
  **每期只展开一个区域**（其余区域报活跃条目数），游标存 `TaskStateStore`、在材料
  采集成功后才推进——1417 条活跃叶子已远超「平铺进材料」的合理规模。

- **上滚经过「用户消息 + 长输出」时位置跳一下**：列表是 measure-as-you-scroll 的 ——
  未测量项按 `px(0.)` 计入累计高度，而滚轮滚动是「绝对像素 ⇄ item」换算，于是上滚
  经过高度差极大的区域时落点会错项；等该项真正测量完成、累计高度跳变，同一锚点对应
  的像素随之改变，画面就跳一下。0.3.15 的 `ScrollAnchor` 解决的是「测量后不漂回」，
  并不覆盖「滚动定位」这一步（官方在 `VirtualList` 文档里把 measure-as-you-scroll 的
  代价写死为 "scrollbar jumps; scroll position drifts"，要精确只能**预先提供每项尺寸**）。
  本轮实装**尺寸表**：`SessionData::msg_heights`（`seq → 高度`）+ vendor 三个钩子
  （`splice` 注入 `size_hint`、`set_size_hint_provider`、`known_heights`）——渲染时回写
  真实高度、下次 `splice` 时注入、从未渲染过的项按样本均值兜底、视口宽度变化整表失效
  重测。详见 `gui-native/vendor/gpui-pre/PATCHES.md`。

- **旧工具卡「显重」+ 块粘连 + 失败错误重复 + 事件行错位**：四处独立问题。
  ① 工具卡内部原本是**双层折叠**（头部展开参数 + 第二条 `border-top` 的「工具结果」
  折叠头），外加参数段、错误段各自再画分隔线，视觉堆成三层；现在结果入口降级为
  展开面内的一行小链接，段间改用 gap 而不是分隔线，展开面统一为**一个浅面**。
  ② `msg_pad_y` 的同轮后续步骤一直是 **1px** —— 那是为「有边框的卡片」定的，边框
  本身提供分界。换成无容器皮肤（U1 扁平 / U3 竖线）后 1px 等于没有分界，连续两次
  工具调用会粘成一行，读者看不出那是两步。现在间距跟着皮肤走（`pad_y_for`）：
  有面状容器仍 1px，无面状容器取 `skin.block_gap`（8px）。判别力：
  `flat_skin_never_collapses_to_one_pixel` 注入旧的 1px 必红。
  ③ 失败时 `tool.error` 单独渲染一块红字，而 `tool.result` 在多数工具里**就是同一段**
  错误文本（apply_patch 失败即如此），加上头部 ✗ 与红色边框/竖线，同一句话被念三遍。
  现在只有「有 error 且**没有** result」才单独画错误块（`shows_error_block` 纯函数），
  且失败卡的结果**缺省展开**（错误原因就在里面，收起等于让人看不到为什么失败）；
  三态展开抽成 `tool_result_is_open` 一处实现，渲染与点击同源。
  判别力：`error_block_only_when_no_result`、`tool_result_three_states`。
  ④ 事件行在 `render_msg_body` 里是**提前 return** 的，漏了 assistant / tool 那层
  宿主容器 —— 整行比旁边的块**靠左 16px**（溢出到消息列左边界之外），上下间距也不跟
  皮肤走。现在补上同一层 `.px_4()` + `msg_pad_y`：块的外壳统一了，宿主容器也必须统一。

- **长工具调用收起态丢关键参数**：旧口径是「取常见字段 → 从头截 80 字」，长命令被
  切在中间，尾部的 `-OutputDir …` / 重定向 / `-Configuration Release` 全丢，而它
  往往正是「这条命令在干什么」的答案。改为 L4：命令类按 shell 分词（尊重引号）→
  形态取脚本 basename、参数数 = 开关数、关键参数优先**带取值**的开关（并跳过取值
  就是形态本身的 `-File xxx.ps1`，避免与形态重复）；文件类取 basename +
  `offset=1300` 这类分页字段；完整命令与全部参数留在展开体。
  判别力：`l4_long_command_yields_shape_and_key_parameter` 断言形态不含空格且关键
  参数带取值 —— 旧的截断实现必红。

- **思考强度重启后回落 `default`**：输入区选的思考强度（`max` 等）只在新建会话时
  写进前端内存，之后既没随每轮请求发出、也从未落进会话头 —— 内核里
  `thinking_effort` 一直只是**本轮请求参数**（`loop.rs` 直接
  `request.with_thinking_effort`），而 `GET /sessions/{id}/model` 读的正是会话头，
  于是重启 / 重开会话必然回落到 `default`（用户实测：最近两个会话选的是 `max`，
  重启后变 `default`）。修法：① 前端**每一轮**的 chat body 都带 `thinking`
  （用户可能中途改档位，只在首轮带等于把中途修改丢掉）；② 内核在
  `process_message` / `process_message_stream` 的 `load_and_build_state` 之后固化
  「本轮实际生效」的选择（`Agent::persist_turn_model_selection`）—— 判据是**请求
  是否显式带了偏好**，三个字段都没带就不写（否则默认值会被界面显示成「用户选择」）；
  ③ 首轮要能写：此时 `session_meta` 行还不存在（它本来要等第一条消息落库才出现），
  纯 `UPDATE` 会以 `not_found` 静默失败（内核只 `warn!`，界面看不出异常），新增
  `SessionStore::upsert_header`（不存在则 INSERT）与 `WorkingSet::upsert_model_selection`
  （值未变化不写，避免每轮一次写放大）。固化失败只记 `warn!`，本轮仍按该选择运行。
  回归测试 `test_upsert_header_creates_missing_session_row` 同时钉住两端：`update_header`
  对不存在的会话仍报错（既有契约不变）、`upsert_header` 建行且幂等不产生重复行。

- **后台事件通知改为「事件行 + 尾部直出」**：`[后台命令完成]` / `[后台命令失败]` /
  `[后台命令已取消]` / `[后台服务就绪]` / `[后台任务…]` 这些注入到会话里的 system 消息，
  此前按普通 Markdown 正文渲染 —— **单个换行被 Markdown 吞掉**，于是 4KB 终端尾部挤成
  一整段连续文字，与上方工具卡抢视觉权重。现在走专用渲染（`gui-native/src/notice.rs`）：
  收起是**一行**事件行（状态图标 + 事件名 + 等宽对象 + 任务号 + 「还有 N 个进行中」）；
  展开给命令原文 + **尾部 6 行直出**（后台命令的结论几乎都在尾部，不点开也能判断成败），
  其余收进「全部 N 行」（再点一次，320px 限高滚动）。取消态用中性色并保留「勿重试」
  说明的附注位；失败态用红色 + 退出码。识别口径复用 core 的 `EVENT_NOTICE_PREFIXES`
  （通知生成与识别同源），不新增字符串判据；解析为纯函数，8 条单测钉住五类通知与两条
  反例（普通 system 文案、用户正文里出现同样字样）。

- **切会话「定位偏了」回归**（1.3.x 引入）：在会话**底部**切走再切回，落在原处附近但偏
  几十~几百 px（偏量 = 切走期间最后几条消息长高的量）。根因是 1.3.0 的 gpui-pre 整代
  升级把「贴底」的锚点表示从 `(count, 0)` 改成归一化后的具体项 —— 贴底时
  `logical_scroll_top()` 是 `(11, 1860px)`，**偏移恒 > 0**；而应用层
  `restore_view_state` 一直用 `scrolled_up_at_park || anchor_offset > 0` 判断「用户离开时
  在上滚看历史」，于是把「在底部」读成了「在上滚」，走像素精确恢复 —— 内容一变，落点就
  与贴底错开（scroll-probe 实测 200px）。修法：`SessionSnapshot` 记录 park 那一刻引擎的
  跟随状态（`followed_tail`），判据收敛为纯函数 `restore_is_exact`
  （`!followed_tail && (scrolled_up || anchor_offset > 0)`）—— 贴底一律走 `scroll_to_end()`，
  非贴底才按 `(seq, offset)` 精确恢复（保留 1.2.10 「长消息内部切走切回」的语义）。
  判别力：`pinned_bottom_park_never_restores_exactly` 注入旧判据必红；scroll-probe 新增
  `pinned_bottom_park_anchor_has_positive_offset`（把「贴底锚点带偏移」这一引擎事实钉住，
  下次升级表示再变会立刻报警）与 `pinned_bottom_park_restore_stays_pinned`。

- **关系索引随条目生命周期同步**：删除条目级联清理 `vfs_relations`（含子条目前缀）
  与 `vfs_aliases`；移动条目改写关系端点并记别名，抽取时把正文里的旧 URI 解析到
  新条目。此前移动后「引用它的文档」会失联，懒抽取还会把改写覆盖回旧 URI。

## [1.3.2] - 2026-12-05

### Changed

- **`execute_command` 默认改为「后台启动 + 前台等待窗口」**（ADR-057）：命令一律按后台
  机制启动，工具在前台等一个窗口（`timeout_secs`，缺省 20s、硬上限 3600s）——窗口内结束
  直接返回 `stdout/stderr/exit_code`；超窗转后台任务返回 `task_id`，**不杀进程、不丢输出**。
  `background: true` 仍表示「窗口 0，立即返回」；`ready` 不再要求显式 `background`。
  动因：实测两个月 14,688 次命令里 1,917 次（14%）在前台撞 30s 上限被杀且输出全丢，其中
  78% 是模型自己给了 300–2400s 的 `timeout_secs` 在硬等。
- **后台命令完成通知带输出尾部**（4KB 截断）：此前只给「日志路径 + 提示用 task_status 查」，
  模型每笔都要多调一次工具；现在测试失败摘要 / 构建错误直接出现在通知里。
- **窗口内完成的任务不进任务列表、不发完成通知**：任务面板不再为每条 `echo` 闪一下；
  后台并发上限 8 → 16（默认路径的命令也占额度）。
- **系统提示「命令执行与异步任务」**：明确「预计跑得久的命令直接跑，不要自己设 900/1800 秒
  硬等」「超窗拿到 task_id 不是失败」「禁止用 Start-Sleep / 轮询日志等后台任务」。

## [1.3.1] - 2026-12-03

### Added

- **设置页恢复模型规格编辑**（上下文窗口 / 单次输出上限 / 嵌入输入上限）：每个模型行加
  「规格」按钮，打开单实例编辑器（与「编辑提供商」同款）。编辑器按**生效值**
  （`GET /config` 的 `model_specs`）预填三项，下方显示「当前生效：ctx · out · in」；
  留空 = 该字段不覆盖（回落内置规格表 / 默认值），「恢复自动（清空三项）」一键清空。
  模型行 meta 也从原始配置值改为显示生效值（`ctx 1M · out 32K`）。
- **新增模型时可直接填规格**：`POST /api/v1/config/providers/add-model` 现在接收平铺的
  `context_length` / `max_output_tokens` / `max_input_tokens`（新契约
  `tianyan::model::spec::SpecOverrides`，三项独立可选，全空 = 不覆盖任何字段）。
- **自动化端口**：`models_page.models[].spec`、`models_page.spec_editor`；动作
  `model_spec_edit` / `model_spec_set` / `model_spec_reset` / `model_spec_save`，
  `model_form_set` 的 `field` 新增 `context` / `output` / `input`。

- **技能包形态**：一个技能可以是**子树**而不再只能是单文档 ——
  `skill/{id}/SKILL.md`（入口正文）+ `skill/{id}/references/*`（附属文件）+
  根条目 `skill/{id}`（L0 摘要）。导入用 `tools-ops` 的
  `skill_import --pack <id>` / `--pack-all`（整包搬运，不再要求源文件预先改写成
  中间形态；附件摘要取首行标题、正文前 800 字进 overview 向量）。
- **`call_skill` 返回附件清单**：结果新增 `files: [{path, hint, uri}]` 与一句
  `hint` 指路（`vfs_read` 那条 uri）。附件正文**不塞进结果**——`bevy-ecs` 的单个
  references 就 12.5KB，一次 call_skill 全带上会吃掉几十 K token。这是渐进披露的
  第三层：入口正文 → （模型判断需要细节）→ 按需读附件。
- **`--verify` 增加真包检索自检**：查询「Bevy 查询冲突与系统调度顺序」必须命中
  `bevy-ecs/references/queries-and-scheduling.md`（守卫「导了 references 但模型
  永远搜不到」）。
- **技能页三栏：列表 ｜ 文件树 ｜ 正文·文件**：选中的技能是技能包时，中间出现文件树
  （**入口 `SKILL.md` 在最前**，其后按 `references/` / `scripts/` / `assets/` 分组、
  递归到叶子，每行显示大小；点入口行 = 回到正文态），点一行在右栏读它的
  正文，顶部横条给出「面包屑 + 返回入口正文」。旧形态技能（无附件）中间栏不渲染，
  **退化为两栏**——是同一个组件按附件数分支，不是两套页面。非 markdown 附件
  （源码 / 配置 / 纯文本）按扩展名分流包围栏代码块——直接交给 markdown 渲染器的话，
  源码的单换行会被当**软换行**合并，4,919 字符的 `world.go` 挤成一整段。
- **技能元数据 `skill.json`**（`skill/{id}/skill.json`，可选）：`{ name, domain,
  version, source }`。技能页此前三处是硬编码占位（`name` = id、`category` 恒
  `custom`、`version` 恒 `1.0.0`），现在读真值、缺字段才回退；`version` 缺省显示为空
  （不再挂假的 `v1.0.0`）。`domain` 同时是**前缀领域索引**的分组键。
- **前缀技能段改为「领域索引 + 未分类摘要」**：有 `domain` 的技能按领域折叠成一行
  （`- godot（17）：godot-2d-movement / … … 共 17`，每领域最多列 8 个名字），无
  `domain` 的技能仍逐条列 L0 摘要。存量技能的能力一点不退化，而技能包不再按条数
  线性吃前缀（`ebitengine-game` 这类大包的 30 个附件一个都不进前缀，只有领域行）。
- **API**：`GET /skills/{id}` 新增 `files: [{path, hint, size_bytes}]`（正文不随详情
  返回）、列表项新增 `files_count`、新端点 `GET /skills/{id}/file?path=…` 读附件正文
  （绝对路径 / 反斜杠 / `..` 段 → 400，不存在 → 404，目录 → 404）。
- **自动化端口**：`skills_page.files` / `open_file` / `open_file_chars`，列表项新增
  `category`（= 领域）与 `files_count`；动作 `skill_file_open` / `skill_file_close`。

### Changed

- **删掉右栏顶部的会话 Tab 条**：左栏 1.2.17 起已是一条全局时间线（切换 / 选中高亮 /
  运行中绿点 / 任务角标都在行内），顶部再排一遍「打开的会话」等于把同一份信息说两次，
  还白占一行高度。删除后右栏从消息列开始；会话标题与状态一律在左栏那一行读。
  原 Tab 条独有的两件事各有落点：**待创建的新会话**（已选工作区、还没发首条消息 →
  服务端此刻没有这条记录，左栏时间线里根本不存在的「虚拟会话」）改为左栏顶部一行
  「＋ 新会话 · 目录」（点它切回空态、× 丢弃所选目录）；**关闭 tab**（只是从 tab 条
  移除、不删会话，价值本就低）随栏一起消失。`open_tabs` 集合保留——它现在只服务
  parked 快照的 LRU 上限与 `close_tab`，不再有渲染消费者。
- **左栏会话行补上「等待回答」问号**（用户报「原来 `ask_user` 在左侧有问号标识，现在
  左侧没有了，只有顶部有」）：判据一直是同一份 `session_awaiting_answer`（当前会话看
  `clarification`，切走过的会话看它自己那份 parked 快照），只是行结构里从来没这个字段。
  优先级与顶部栏同序：**等待回答 > 运行中**（等待回答要人动手，比"它在跑"更该被看见）。

- `SkillManager` 新增两个读侧入口：`entry_uri`（真包优先 `SKILL.md`，旧形态读
  节点自身——两种形态并存的**唯一**判据处）与 `list_attachments`（排除入口文件、
  排除 `skill.json` 元数据、**递归**列出叶子文件（目录本身不进清单）、`hint` 取子条目的
  L0 摘要）。
- `call_skill` 的访问计数记为**技能根**（`skill/{id}`）而不是入口文件：技能面板与
  演化任务读的都是根条目的 `access_count`，记在入口会让真包技能永远显示「零调用」。
- `skill_import` 为每个真包写 `skill.json`：`domain` 从正文「来源行」的反引号路径
  （`skills/<domain>/…`）提取，`source` 记上游路径，`name` / `version` 不写（缺省
  回退 id、不显示假版本号）。`--pack-all` 一次搬运 80 个包（80 成功 / 0 失败）。
- `SkillManager` 新增 `read_attachment`（读单个附件正文；路径来自 HTTP 查询参数，
  绝对路径 / 反斜杠 / `..` 一律拒绝，目录按「没有这个附件」处理）。
- **会话数据层按会话分区（gui-native，五批）**：新增 `SessionData` 承载**服务端事实**
  （消息 / 分页游标 / 标题 / 加载世代 / 上下文占用 / 用量 / 请求性能 / 产出物 / 待办目标 /
  任务面板 / 会话模型 / 思考强度 / 待审批 / 追问 / 文件页），存
  `session_state: HashMap<会话 id, SessionData>`；`parked` 快照从此**只剩视图态**
  （滚动位置 / 测量缓存 / 折叠 / 输入框实体）。写路径一律带 `sid`
  （`data_mut_of(sid)`），「写当前会话」不再是唯一写法——串台从「每处都要记得判断」
  变成结构上不容易写错。五批共迁 39 个字段。
  伴随的结构性简化：`apply_artifacts` 的双写路径合成一条；左栏「等待回答」问号从两套
  判据（当前 / 快照）合成一条（`data_of(id)`）；`invalidate_parked_workspace` →
  `invalidate_session_workspace`（直接作废数据槽）；`apply_event_offline` 的
  「把该会话状态换到 `self` 上、跑完再换回」**整段删除**（那是数据只有一份时的权宜，
  历史上为此踩过「两个会话各拿到对方的游标」），现在它只是
  `apply_stream_event(ev, sid)` + 关掉视图副作用；写消息的 10 个辅助函数也显式带 `sid`。
  `messages_epoch` 从全局改为按会话：切 A→B→A 之后 A 的世代没变，在飞的旧页不会白丢。
  收尾三项：`expand`（思考 / 工具 / 子代理活动流的折叠态）也归位 `SessionData`，
  `SessionSnapshot` 只剩「滚动位置 + 测量缓存 + 上滚意图 + 待发图片」；`offline` 改名
  `applying_background`（它只表示「跳过视图副作用」，与断网无关）；数据槽与视图快照
  **成对淘汰**（上界 = `MAX_PARKED_SESSIONS` + 当前 + 空串，避免「有滚动锚点没消息」）。
- **模型管理新增「思考强度」入口**（每个模型配「可用档位 + 下发形态」）：模型行在
  「规格」旁边多一个摘要按钮 —— `思考 low·high·max` / `思考 关`。空档位直接显示
  「关」而不是把按钮藏起来：档位是**显式配置**才生效的（会话右上「思考」选择器就是
  按 `reasoning_efforts` 渲染），藏起来的结果是用户以为天演没有这个设置。
  面板内容：可用档位（逗号 / 空格分隔，接受全角逗号与顿号；`off` 恒可用、不进配置）、
  三档快填（`low·high` / `low·high·max` / `minimal·low·medium·high`）、内置目录建议
  一键填入（advisory，不生效，仅作参考）、下发形态三选（自动按模型名嗅探 /
  `reasoning_effort` / `thinking_budget`）。保存走与「规格」同一条 read-modify-write
  整份 PUT，**只改这两个字段**；清空 = 删字段（回到「未配置」）。
  说明：`reasoning_efforts` / `thinking_param` 后端一直存在（配置结构、嗅探、请求层
  `apply_thinking_params` 都在），缺的是编辑入口；本次仅把 `thinking_param` 暴露到
  `GET /config/models`（`catalog` 一并带上内置建议档位）并补前端，**不新增配置字段**。
- **自动化端口**：`models_page.models[].reasoning_efforts / thinking_param /
  catalog_efforts`、`models_page.thinking_editor`；动作 `model_thinking_edit` /
  `model_thinking_set`（`field = efforts | param`，param 取 `auto` /
  `reasoning_effort` / `thinking_budget`）/ `model_thinking_clear` /
  `model_thinking_save` / `model_thinking_cancel`。
- **模型管理重构：语言模型 / 嵌入模型两族分开，新增与编辑共用一个编辑器模态**。
  - 列表拆成两张卡（`语言模型` = 文本 / 视觉；`嵌入模型` = 文本嵌入 / 多模态嵌入），
    各带自己的「＋ 新增」。族由能力标签推导（含对话能力即归语言族，存量混合能力模型
    不硬拆），列表只是按它分组，不额外存配置。
  - 模型行的「规格」+「思考 …」两个按钮合成一个**「配置」**，打开同一个编辑器模态：
    归属（提供商可切换、模型名只读）、能力（族内多选；勾视觉自动带文本、不允许全空）、
    用量规格（语言族 = 上下文窗口 + 单次输出上限；嵌入族 = 上下文窗口 + 嵌入输入上限）、
    思考强度（仅语言族：可用档位 + 快填 + 下发形态）。
  - 编辑时**允许换提供商**（= 把条目移到另一家）：同名冲突即时红字提示并禁用保存；
    **跨族改禁止**（语言 ⇄ 嵌入等于换一个模型，提示删除重建）。
  - 嵌入族保存时**清掉** `max_output_tokens` / `reasoning_efforts` / `thinking_param` ——
    这些字段对嵌入模型无意义，留着会让配置看起来「配了但不生效」。
  - 三套旧入口（新增模型内联表单、规格编辑器、思考强度面板）一并移除；
    自动化动作替换为 `model_editor_open` / `model_editor_set`（`field = provider /
    name / context / output / input / efforts / param / cap`）/ `model_editor_fill` /
    `model_editor_reset` / `model_editor_save` / `model_editor_close`，state 为
    `models_page.model_editor`（含 `target` / `family` / `caps` / 各输入框 / `conflict`）。
- **默认模型独立成区（页头三个下拉）**：`默认对话` / `默认视觉` / `默认嵌入`，
  候选按能力自动筛选（只列有该能力的模型）。候选是**浮层下拉**：贴触发按钮正下方、
  与按钮同宽，每行「勾选 + 模型名 … 供应商」—— 跨供应商的同名模型
  （`opencode/glm-5.3-flash` 与 `ollama/glm-5.3-flash`）只显示名字分不出来。
  点页面别处、切设置栏目、再点按钮都收起（与输入卡片三个浮层同一套
  `on_mouse_down_out` + 触发按钮上的 `popover_trigger_pressed` 标记，避免
  「按下被浮层判成点外面关掉、抬起又被按钮 toggle 打开」）。
  模型行随之去掉「设为对话 / 设为嵌入 / 设为视觉」三个按钮 —— 默认是**全局设置**，
  挂在每一行上既挤扁行，也让人看不出「当前默认到底是谁」。
- **模型列表改成七列表格（模型 / 供应商 / 能力 / 上下文 / 输出 / 思考档位 / 操作）**：
  原先「左信息 + 弹性占位 + 右按钮」的两行式在宽窗口下，名称与按钮之间会空出五六百
  像素 —— 删掉行内按钮也不消失，是那行 `flex_1` 占位在推挤。表格按语义切列，
  模型列吃剩余宽度、其余固定列宽，没有可伸缩的空白；**供应商独立成列**。
  嵌入族没有输出上限与思考档位：输出列改显示输入上限（`in 8192`）、思考列显示 `—`。
- **视觉模型「未设置时跟随默认对话」**：`ModelsConfig::resolve(Vision)` 在未显式指定
  `preferences.vision` 时，若默认对话模型具备视觉能力就用它（会话贴图与知识库导入
  用同一个模型），否则退回自动匹配。显式配置的旧值仍然优先。
  说明：`preferences.vision` 的唯一用途是**知识库导入图片时生成描述**
  （`KnowledgeIngestor → ImageAnalyzer → VlmService`）；会话里贴图走会话自己的模型。
  自动化端口：`models_page.defaults`（三项当前值 + `display` + 展开态 + `options`
  = 每条 `provider/model` 的候选清单）、动作 `defaults_open` / `preference_set`。

### Fixed

- **模型配置里「上下文长度 / 输入输出限制」在设置页没有任何入口**：Web 端（`gui-vite`）
  的模型行原本有三个输入框，2026-11 Web 端退役时随目录一起消失，native 重写只保留了
  「显示 ctx 数字」。后端配置结构、`> 0` 校验、`显式 > 内置规格表 > 默认` 的解析链路、
  动态 `max_tokens` 与压缩窗口联动全部在位，缺的只是编辑入口。
- **「只填一项会静默砍掉其余两项」的坑**：`from_entry_fields` 的语义是「任一字段有值 ⇒
  其余缺失字段取全局默认（32768 / 8192 / 8192）」，所以只改窗口会把输出上限从内置表的
  32K 砍到 8K。编辑器改为**按生效值预填、保存时三项一起写**，用户改哪项就只改哪项。
  回归：`pages::settings::models::spec_tests` 8 条（`write_spec_fields` 增删 / 部分规格
  解析 / 生效值解析跳过不完整条目）、`model::spec` 2 条（`SpecOverrides` 序列化与部分
  反序列化）、`config::services` 3 条（`build_model_entry` 写入规格 / 空规格保持 None /
  能力标签映射）。
- **技能包的深层附件在界面上根本看不到**：`list_attachments` 原先只下探一层分组目录，
  而上游包的 `assets/` 下面还有两层（`assets/starter/world/world.go`、
  `assets/starter/licenses/Go-Fonts.txt`）。实测 `ebitengine-game`：清单 21 行里 2 行是
  空目录（`assets/ci` / `assets/starter` 被当成 0 字节文件）、真实文件少了 11 个。
  改为递归到底（深度上限 8 层仅作防御）后同一技能列出 30 个文件、0 个 0 字节项。
- **点开目录行返回 500**：「读目录」在 VFS 层是错误，冒到 HTTP 就是 500。现在
  `read_attachment` 按 `is_directory` 短路成「没有这个附件」（404），目录本身也不再
  出现在清单里。
- **文件树里看不到技能本体**（用户装上首版后实测：「附件树下看不到 skills 本身」）：
  `list_attachments` 只列附件、把入口排除在外，于是树里只有 `references/` 那几行。
  现在详情接口改用 `list_package_files`（**入口 `SKILL.md` 在最前**，其后是附件），
  点入口行直接回到正文态；列表项的 `files_count` 与 `call_skill` 的 `files` 仍只数
  **附件**（入口正文已经在结果里，再列一遍会让模型重复读）。
- **回退（删消息）在切走会话后串台**：在会话 A 点「回退到此处」并确认，请求飞行期间切到
  会话 B，会出现三件事——① 被回退的那条用户输入出现在 **B 的输入框**里（输入框是**每会话
  一个实体**，回填却写的是「当前」那个）；② 切回 A 仍然看得见已删除的那条消息（A 的
  parked 快照停在回退前，而切回判据只看「代际 + 在线 + 条数 > 0」，于是不重拉）；③ 再点
  一次回退直接 `404 消息不存在`（服务端第一次就删掉了，是前端没跟上）。
  现在回退结果按**发起会话**落地：切走了就改它自己的快照（`truncate_snapshot_at`）与它自己
  的输入框，没切走仍是原来的「本地截断、零往返」路径；快照里找不到锚点时什么都不做，
  切回按条数判据重拉一页。
- **同批审计出另外 4 处同类串台**（异步回调写当前视图、没有会话守卫）：
  改会话绑定目录成功后的文件页重建（会把当前会话的文件页清空并填上别人的目录树）、
  提交追问回答（会清掉当前会话的追问卡）、任务列表刷新（把别人的任务挂到这边）、
  工作区文件树 / 文件正文（`ws_*` 落到当前视图）。现在统一按「发起请求时的会话」判据：
  对当前会话才动视图，否则丢弃或只作废**那个会话快照**里的文件页
  （新增 `invalidate_parked_workspace`）。
- **技能页在现网数据上从 2.2 秒降到毫秒级**：`SqliteBackend::list_directory` 原用
  `substr(uri, 1, length(?1)) = ?1` 做前缀匹配 —— 函数包裹列，SQLite 用不上 `uri`
  主键索引，**每次列目录都是全表扫描**（现网库 1.1 GB / 1278 条目）。把「技能包附件数」
  加进列表后代价被放大：150 个技能各列一次附件 → 列表接口 **2,211 ms**、单个 30 附件
  技能详情 **883 ms**。改为主键范围 `uri >= '{prefix}/' AND uri < '{prefix}0'`
  （下界之后第一个字符是 `/`=0x2F、上界是 `0`=0x30，区间恰好覆盖该前缀的全部后代；
  兄弟前缀 `x-y` / `x2` 落在区间外），二级以下后代仍由 Rust 侧按 `/` 过滤。
- **现网 80 个真包入库**（`skill_import --pack-all`）：80 成功 / 0 失败，73 个技能带
  附件、162 条附件条目（源 164 个文件，2 个非文本按规则跳过）；领域分布 godot 17 /
  disciplines 15 / other-engines 12 / genres 9 / unity 9 / unreal 6 / web-engines 6 /
  workflows 5 / ebitengine 1，自有技能 70 个仍归 `general` 逐条列摘要。
  **服务运行期间写向量实测可行**：本机 lancedb 的写入是逐次独立 commit，运行中的
  server 与本工具各持一个连接互不冲突（约 240 次向量写入全成功）。`--no-vectors`
  因此只保留给「确认此刻有定时任务在写」或「只动内容」的场合。
- **别的会话的追问卡片冒到当前会话上，回答也回不到那一轮**（用户实测：一个会话的
  追问展示在另一个会话上；对着它回答后提示提交成功，而真正挂着的那一轮永远等不到
  回答）。两个根因：① 客户端流式 `tool_call`（`ask_user`）写追问态时用的是**当前
  会话**的槽（写当前视图的老写法），而事件自带的 `session_id` 才指向挂起的那个会话
  —— 卡片于是串台，答案也提交给了错误的会话；② 服务端在「该会话没有等待通道」时
  回 `200 + no_pending`（幂等空操作），客户端把 200 一律当成功、顺手撤掉卡片，用户
  看到的是「提交成功但模型毫无反应」。现在追问态只有**一个写入口**
  `set_clarification(sid, …)`（按会话落槽，问题清单 / 已选答案 / 当前屏三字段成组
  变化），提交结果按 `no_pending` 区分：没有等待通道就保留卡片、明确提示「该会话
  此刻没有在等待的回答」、并拉一帧权威快照对齐。同批修掉 `user_message_id` 的同类
  串台（后台会话的落库 id 会打在当前会话那条空 id 的用户行上）。
- **一轮响应里并行发两个 `ask_user` 时，先发起的那个必然失败**：工具是 `JoinSet`
  并行执行的，而等待通道每会话只有一条，后一个 `insert` 覆盖前一个 —— 被覆盖的
  `oneshot::Sender` 随即 drop，那个工具执行拿到「追问回答通道关闭」，模型看到一条
  凭空失败的 ask_user、用户只见过一张卡片。改为按会话的串行门：第一个问完
  （回答 / 取消）第二个才登记，「一次只问一件事」与「每会话一条通道」同时成立。

### Known issues

- 真包技能暂**不支持归档**：`move_entry` 只迁移顶层条目、遇到含子条目的目录直接
  拒绝（`tianyan://skill/_archive/{id}` 迁移会 conflict）。归档真包需要把它扩展为
  递归迁移。

### 验证

- 单测：`skills::manager` 6 条（入口优先 / 旧形态回退 / 附件清单 / **三层嵌套递归** /
  **目录不是附件** / 空表）+ `call_skill` 3 条（附件清单 / 旧形态无 files 字段 /
  记账口径）+ `context::assembler` 2 条（领域折叠 / 每领域上限与检索指路）。
  **注入旧行为后恰好对应测试变红**：把附件深度上限调回 2 层、去掉 `is_directory`
  短路 → 2 条红、其余 14 条绿；恢复后 16 条全绿。
- 真机（隔离数据目录）：`bevy-ecs` 真包导入 —— 入口 10,281 字符 + 附件 12,545 字符，
  落库 4 条（根 / SKILL.md / references 目录 / 附件），语义检索命中附件（score 0.771，
  技能根 0.660）。`--pack-all` 批量导入 80 个游戏技能包：**80 成功 / 0 失败**。
- API 端到端（19 项断言 0 失败）：领域真值 `other-engines`、`files_count` 与 `files`
  数量一致、附件正文按需取、非法路径 400 ×2、不存在 404、目录 404；
  `ebitengine-game` 列出 30 个文件（含 4 层深的 `assets/starter/licenses/`）。
- 前缀体积（81 个带领域的技能）：`## 可用技能` 段 **5,033 字符 / 2,900 tokens →
  1,391 字符 / 757 tokens（省 74%）**。未带 `domain` 的技能不进折叠、仍逐条列摘要。
- GUI（自动化端口）：技能页 81 项；`ebitengine-game` 入口 14,867 字符 + 文件树 30 项，
  点 `assets/starter/world/world.go` 读到 4,919 字符，`skill_close_file` 回到入口；
  `planning`（无附件）`files` 为空 → 退化为两栏。
- 回退回归：`sessions::projection_tests` 新增 3 条（锚点在中间 → 截到它之前 / 锚点是首条 →
  截成空 / 锚点不在 → 不动）。**注入「不截断」后恰好这 2 条变红**，其余 97 条绿；
  恢复后 99 条全绿。
- 目录列举回归：storage-sqlite 新增 1 条（主键范围不误含带 `-` 的兄弟前缀、二级不算
  一级；把下界退化成不带斜杠的 `prefix` 时该用例红）。storage-sqlite 15 条、core 1306
  条、gui-native 99 条全绿。
- 现网导入后检索自检（`skill_import --verify`）：4/4 命中，其中「Bevy 查询冲突与系统
  调度顺序」命中的是**附件** `skill/bevy-ecs/references/queries-and-scheduling.md`
  （score 0.771，技能根 0.660）。
- 追问串台回归：`app::clarify_owner_tests` 新增 9 条（首次写入成组 / 同问题保留已答 /
  问题变了清空 / 残留长度补齐 / 清空三字段 / `no_pending` 三态 / **写路径守卫**）。
  **注入旧写法（`data_mut().clarification = …`）后守卫断言必红**；注入「忽略
  `no_pending`、一律当成功」后恰好那 1 条红。core 新增
  `agent::user_questions::tests`（并发两个 `ask` 不互抢通道）：**去掉串行门后必红**。
  gui-native 108 条、core 1309 条全绿，`clippy --all-targets` 干净。
- 思考强度入口回归：`pages::settings::models::thinking_tests` 9 条（档位解析接受半角 /
  全角逗号、顿号、空格；剔除 `off` 与空项；大小写不敏感去重；非法字符与超长拒绝；
  按钮摘要与 4 个以上省略；效果预览文案；写回只动两项且保留其它字段；清空 = 删字段；
  缺模型报错）。**注入旧行为各自必红**：空档位改回「写空数组」→ 1 条红；不剔除
  `off` → 1 条红。gui-native 117 条全绿。
- 端到端（**隔离实例**：`TIANYAN_CONFIG` 指临时配置、`storage.data_dir` 指临时目录、
  端口 3098，全程不碰现网数据）8 项断言 0 失败：`/config/models` 暴露
  `reasoning_efforts` / `thinking_param`；写入 `low·high·max` + `reasoning_effort` 后
  回读一致；`model_specs`（9 条生效规格）**逐 key** 比对前后一致（整份 PUT 不破坏
  其它字段）；清空两项后字段消失、规格仍一致。（首版拿 JSON 字符串比 `model_specs`，
  因 `HashMap` 序列化 key 顺序不定而误报「被破坏」，已改为逐 key 比对。）
- 模型编辑器回归：`pages::settings::model_editor::tests` 12 条（同名冲突只在目标提供商
  命中 / 编辑自己不算冲突 / 空名字无冲突 / 能力必须族内且非空 / 族内能力顺序 /
  新增追加 / 编辑原地更新且保留其它字段 / 换提供商 = 移动 / 重复名拒绝 / 嵌入族清掉
  语言族字段）。
- 模型编辑器端到端（隔离实例 + 自动化端口 3097）**26 项断言 0 失败**：新增语言模型
  （能力 `chat+vision`、ctx 131072 / out 8192、档位 `low·high`、形态
  `reasoning_effort`）→ 保存后列表回读全对；编辑态预填正确 → 换提供商 → 原提供商下
  移除、新提供商下出现；同名冲突 → 红字提示出现且保存被拦（`ok=false` + 明确错误）；
  嵌入族保存后无思考档位与 `thinking_param`。gui-native 120 条全绿。
- 默认模型工具条回归：`model_defaults::tests` 3 条（候选按能力筛选 + 排序 / 当前值由
  后端 `is_*` 标记反查 / 未设置时如实显示「未设置（跟随默认对话）」）；core 新增 1 条
  `test_vision_follows_chat_when_unset`（有视觉能力的对话模型 → 跟随它；无视觉能力 →
  自动匹配；显式 `preferences.vision` 优先）。
- 默认模型端到端（隔离实例 + 自动化端口 3096，**自起自停**）12 项断言 0 失败：
  初始默认值可读；展开下拉；切换默认对话（等 UI 落定后再断言，固定 800ms 不够，
  实测有落库 + 热重载 + 重拉的时序差）；把默认视觉设为具体模型并回读；临时配置文件
  里 `preferences.chat` / `preferences.vision` 都已写入。
  踩坑记录：`preferences.vision` **不能靠删除字段来实现「跟随默认对话」** ——
  配置持久化的「段保全」（`save_to_file` 的 `merge_unknown_keys`）会把磁盘上存在、
  而新序列化结果里缺失的键**原样保留**，删除永远不生效。因此改为「视觉必选具体模型 +
  未设置时后端跟随对话」，不提供清空动作。
- 默认模型下拉形态回归：`model_defaults::tests` 新增 2 条（每条候选都带供应商 /
  同一时刻恰好一个勾）；表格形态 5 条（`model_editor::tests`：七列与列宽锁形态 /
  语言族单元格 / 无档位显示「关」/ 嵌入族 `in …` 与 `—` / 缺规格回落 `—`）。
- 默认模型下拉端到端（隔离实例 + 自动化端口 3095，自起自停）**21 项断言 0 失败**：
  候选每条都是 `provider/model`、对话候选数 = 带 `chat` 能力的模型数；点开 → `open`；
  再点 → 收起；开另一个 → 互斥只剩它；切栏目 → 收起；选中后按钮文案 = `provider/model`
  且浮层收起。
- 「点浮层外面就收起」用**真实鼠标**验（`on_mouse_down_out` 是 gpui 捕获阶段的命中
  判断，语义动作绕不到它）：窗口置前 → 取窗口矩形与客户区原点 → 按进程 DPI 感知状态
  补偿坐标 → `SetCursorPos` + `mouse_event` 点默认模型卡片空白 → `/state` 的 `open`
  变 null、模型列表未变。同一轮回归了「点另一个下拉按钮不会被误关成 null」
  （`popover_trigger_pressed` 标记生效）。
- 内建截图（`render_to_image`，非抓屏）三张核对布局：表格七列 + 供应商列 + 无中间空白；
  对话下拉浮层；嵌入下拉浮层（单候选）。
  踩坑记录：浮层最初挂了 `.overflow_y_scrollbar()`，它把元素包成 `Scrollable`，在
  absolute 浮层里拿不到确定高度 → 整块塌陷成 0 高，症状是「`/state` 里 `open=chat`、
  按钮边框也高亮了，画面上什么都没有」。限高要用 `.max_h()`，不要用滚动包装。
- gui-native 130 条全绿（含本轮 +7），`clippy --all-targets` 与 `cargo fmt --check`
  干净；`scripts/test.ps1 lint` 绿（版本一致性 1.3.1）。

## [1.3.0] - 2026-12-01

### Changed

- **GPUI 栈整代升级**：`gpui-kit` 0.6.6 → **0.12.0**、`gpui-component` 0.6.6 → **0.12.0**、
  内嵌的 `gpui-pre` 0.3.6 → **0.3.15**（Zed 上游快照）。
- **vendor patch 从 21 处降到 3 处**：上游在 0.3.6 → 0.3.15 之间重写了测量与滚动锚点
  （`ScrollAnchor` / `PendingScroll` / `FollowMode` / `pause_following_tail`），把我们当年
  打的多数补丁**用另一套机制吸收**了，且自带回归测试（`test_unready_measurements_preserve_pending_fraction`、
  `test_child_autoscroll_overrides_pending_and_release_fills_viewport`、
  `test_follow_tail_stays_at_bottom_as_items_grow` 等 10+ 条）。随之删掉七个自造 API
  （`seed_viewport_height` / `suppress_autoscroll_once` / `measure_all_requested` /
  `remeasure_all` / `set_uniform_item_height` / `average_item_height` / `suppress_autoscroll`）。
  清单与升级流程见 `gui-native/vendor/gpui-pre/PATCHES.md`。
- API 适配（0.6 → 0.12 实际只撞了 4 处）：删掉 `ComposerBody` / `RichTextBody` 自实现的
  `impl IntoElement`（上游改成 blanket 实现）；`on_scroll_wheel` → `on_scroll`、
  `ScrollWheelEvent` → `ScrollEvent`；`[profile.dev.package]` 去掉已不在依赖树里的 `rustybuzz`。
- **crates.io 解析源改清华 TUNA**（`gui-native/.cargo/config.toml`）：升级当天阿里云 index
  仍停在 gpui-kit 0.11.0（crates.io 已发 0.12.0），解析期直接 `failed to select a version`。
  切回阿里云前需确认它已同步。

### Fixed

- **上滚 1px 不再被拽回底部**（上游 0.3.15 仍未修，保留 3 处 patch）：
  ① `scroll()` 先钳到 `scroll_max` 再减 delta（原式先减后钳 ⇒ 跟随态下 `scroll_top()` 是
  「末尾之后」的绝对像素、比 `scroll_max` 大 ⇒ 任何上滚都被钳回贴底）；② 跟随只由用户滚动
  驱动，**向下滚到内容末尾才重新跟随**；③ 删掉 `layout_items` 里「位置回到末尾 ⇒ 重新跟随」
  的判据（它用会随测量变化的总高推算，上滚 1px 后恰好落在 `total − 1` 内 ⇒ 整表贴底）。
  判别回路：`gui-native/scroll-probe` 的 `one_pixel_scroll_up_does_not_re_engage_follow`
  （7 条用例全绿；删掉第 ③ 处必红）。
- **「加载更早」按钮在到底之后反复闪**：快照帧在**窗口没被替换**（流式中保护）时仍覆盖
  `oldest_seq` / `has_more_history`，而快照窗口恒为「最近 `SNAPSHOT_PAGE` 条」、`has_more`
  必为 true——已经翻到会话第一条的会话，一帧快照就把「还有更早」打回来。改为**窗口真被替换
  才取服务端的分页元信息**（`app::paging_after_snapshot`，两个字段成对更新）；到顶判据从裸
  `item_ix == 0` 改成带 4px 容差（顶部亚像素漂移会让它在 0/1 之间抖）；游标缺失/为 0 时
  同时落定 `has_more = false`，消掉「按钮常亮、点了没反应」。回归：`app::older_entry_tests`
  7 条（注入旧行为必有 2 条红）。
- **后台会话的流式增量把两个会话的分页元信息串台**（用户实测：当前会话已经到第一条，
  「加载更早」仍出现在顶部，点一下才消失）：`apply_event_offline`（把非当前会话的增量写回
  它自己那份 parked 快照）里，`oldest_seq` / `has_more_history` 只被**读**进 `saved`、
  没有换出——于是「后台会话有没有更早」被写成**当前会话**的值，反过来当前会话又被写成
  后台会话的值（实测串进来的是另一个会话的游标 `1466`）。改成**成对换出再换回**
  （两次 `replace` = swap），与消息、追问态同一口径。对照验证：同一操作序列（打开大会话 →
  切到短会话 → 让大会话在后台推增量），旧 exe 得 `has_more=true / oldest=1466 / 按钮出现`，
  新 exe 得 `has_more=false / 无游标 / 按钮不出现`。

## [1.2.17] - 2026-12-01

### Changed

- **左侧会话列表改成一条全局时间线**（不再按工作区分组）：分组把全局时间线打散了
  ——实测 62 条会话里，时间线第 2 名的会话在分组列表里排到第 21 名（组内只出 3 条 +
  「查看更多」，组间按「最近活跃 3 组 / 其余路径字母序 / 默认组垫底」）。现在按最后
  一条消息时间倒序平铺，首屏 12 条 +「查看更多」每次 10 条，当前会话始终可见。
  排序键与副行时间文案都保持原口径（换成「最后一条用户消息」实测只影响 2/62 条换位）。
- **会话行副行加工作区标签**：显示会话**绑定**目录的末段名（如 `tianyan`、`xuannv-os`）；
  从未绑定的会话显示「未绑定工作区」（虚线框）。标签只表示「你给这个会话选过哪个目录」，
  不用执行期兜底目录（`[agent] working_directory`）冒充归属——现网 16 条未绑定会话里
  12 条当年在别的目录干过活（工具痕迹落在用户目录、各项目目录等处，没有一条落在
  今天默认的工作目录）。
- **左栏加会话搜索框**：本地过滤标题与工作目录（会话列表全在内存，零往返）；
  搜索态不折叠，直接列出全部命中。
- **左栏观感收尾**：搜索框用组件的小号尺寸（整框约 26px，原 36px 在 280px 栏里比
  会话行还高压住列表）；工作区标签改胶囊形（`rounded_full`）。

### Fixed

- **思考强度在打开会话的瞬间显示成 default**：`thinking = None` 有两种含义——真的选了
  default，和 `GET /sessions/{id}/model` 还在路上。此前两者都渲染成「default」，冷启动
  打开一个设了 `max` 的会话会先显示 default 再跳成 max（用户反馈「偶尔会变化，不知道是
  丢了还是没变」）。现在加 `thinking_loaded`：未确认时显示「…」，拿到值（或请求失败）
  才收敛；新会话直接视为已确认（它的 default 是事实）。服务端存储本身没问题
  （实测该会话 `thinking = max` 一直在）。
- **读取会话级模型选择不再加载整条消息链**（这才是上面那个「…」白等的时长）：`get_model_selection`
  误用 `get_session`——为取一个 `header.model_selection` 把整条消息链读出来逐条反序列化
  再丢掉。实测 14,750 条消息的会话 HTTP **177 ms**，而单列 `SELECT header_json` 是
  **0.01 ms**（相差 34,000×），且这条路径**每次打开会话都要走**。改走既有的
  `session_header`（`SELECT header_json`）；`delete_session` 的存在性检查同样从
  `get_session().is_some()` 改为 `session_exists`（`SELECT EXISTS`）。新增回归测试
  钉住「读单个头部字段不加载全链」（改回 `get_session` 必红）。
- **会话列表查询 993 ms → 0.2 ms**（`GET /sessions` 实测 1007–1101 ms，每次切会话、
  每轮对话、事件触发唤醒都刷）：排序键用 `MAX(m.ts)`，SQLite 必须**扫完每个会话的
  全部可见消息**才能定值，且 `ORDER BY` 里把这个相关子查询**又算了一遍**。改为
  `(SELECT m.ts ... ORDER BY m.seq DESC LIMIT 1)`——同一个 `(session_id, seq)` 唯一
  索引，**拿到第一条即停**；`ORDER BY` 引用别名 `last_ts` 不再重算。**零 schema 迁移、
  零缓存列**：不需要把「最后活动时间」冗余成字段，也就不存在「每条消息都要同步更新、
  回退/rewrite/批量导入都要维护」的问题（能靠索引早期终止的，绝不加冗余列）。
  语义同时更准：全库 182,000 组相邻消息里有 5 组 `ts` 略倒序（时钟回拨 / 并发写），
  此时「最后一条消息的 ts」才是用户在列表上看到的那个时间（`MAX(ts)` 只是它的近似）。
  新增回归测试构造 ts 倒序，钉住「取最后一条而不是最大 ts」（改回 `MAX(ts)` 必红）。

### Removed

- 工作区分组折叠（`collapsed_groups` / `expanded_groups`）与自动化动作 `toggle_group`；
  `expand_group` 改名 `expand_sessions`（全局一个展开计数，不再按组各记一份）。

## [1.2.16] - 2026-11-23

### Changed

- **默认人设（`core/src/agent/default_soul.md`）换成当前使用版**：新增「分析与执行方法」
  一段（先懂意图再动手 / 第一性原理拆解：现象→直接原因→根本原因→底层机制 / 结论要有
  依据）；上下文段写明「窗口达到 60% / 80% 会主动提醒，不用担心超限」；错误恢复补
  「同一问题连续 2-3 次改动无效或原地打转时停止盲试，检索官方文档与业界最佳实践，仍无解
  再用 `ask_user` 报告现状、已排除的假设与下一步建议」；原则第 4 条扩为「从错误**与检索**
  中学习」。同时**移除**旧默认人设里的「临时文件纪律」整段与技能条目的「system 前缀已列
  技能清单」口径（新版没有这两块，技能发现方式按新版的 `search_vfs` 语义检索描述）。
- **轮内上下文提示改成两档措辞**：60% 档只报余量，并明确「这是余量信息，不是收尾信号：
  手上这一步照常做完」；80% 档要求「本步工具结果出来后先压一次再继续」，并说清撞上
  窗口上限会导致请求直接发不出去。两档都**不再**写「调 compress_context（handoff 写清
  接下来做什么）」——那是 `context_status` / `compress_context` 两个工具描述里已有的
  内容，写进提示既占 token，又把「一段信息」变成「一道指令」。
- **`context_status` 只返回能据以行动的量**：删掉 `threshold_tokens` / `critical_tokens` /
  `remaining_to_threshold` / `should_compress` / `is_critical` 五个系统策略量。阈值只在
  轮收尾生效，模型既不能触发、也不知道收尾何时到，读到只能推出「还有系统兜底」（而这
  正是它真正会撞墙的时段）；`remaining_to_threshold` 还会被转述成「总余量」——实测模型
  说的是「距压缩阈值仅剩 2.4k token」，而窗口余量其实是 402416。

### Fixed

- **`apply_edit` 报告成功但文件没变（并发写丢更新）**：同一轮里对**同一个文件**发多个
  `apply_edit` 时，工具调用是并行执行的，两个任务各自「读全文 → 改 → 整文件写回」——
  后写的那个基于**旧内容**，把前一个的编辑覆盖掉，而两个调用**都返回成功**。实测
  （玄女 OS，2026-11-24）：同一秒两次 `apply_edit`（日志时间戳差 87 微秒），`mod mm;`
  与 `static` 两条编辑只落了一条，模型据此判定「报告成功但没落盘」，改用 PowerShell 重写。
  `apply_edit` / `apply_patch` / `write_file` 三处「读-改-写」现在共用一把文件写锁
  （全局一把：`apply_patch` 一次跨多文件，按路径分锁会死锁；写本来就是串行资源）。
  回归用例跑 20 轮并发双编辑，去掉锁必红（文件里只剩一条编辑）。
- **切走再切回会「跳到底」**：切走前停在一条长回复的中段，切回来直接到底了。恢复锚点
  此前只看「用户是否上滚过」（`scrolled_up`）—— 贴底状态下最后一条很长时，视口顶部落在
  它**内部**（`anchor_offset > 0`）而 `scrolled_up` 仍是 false，于是被当成「离开时在
  底部」走 `scroll_to_end()`。而贴底位置是 `内容末尾 − 视口高` **现算**的：切走期间内容
  只要长了一点（流式收尾 / 工具结果 / 产出物块到达），回来看到的就是另一个位置。现在
  视口顶部落在某条消息内部时按 `(seq, offset)` 精确恢复；同时补了锚点兜底 —— `seq` 为 0
  （流式占位消息在权威消息到达前就是 0）时改用窗口索引，不再因 `seq > 0` 的过滤把锚点
  整个丢掉而直落底部。
- **追问卡片（`ask_user`）的「补充信息 / 自定义回答」多行输入，打字时文字上下抖、出残影**：
  编辑框外层写死 `h(px(64.))`，而里面的 `TextareaState` 没开 `auto_grow` —— 编辑器自身
  高度按行数定，内容一超过 64px 就**溢出被裁**，`Input` 于是每帧都在「把光标滚进可见区」
  与「容器顶部裁切」之间重新决策；打字每来一个字符就重排一次，文本在两条基线之间来回落。
  改成 `auto_grow(1, 8)` + 外层 `min_h(px(64.))`：高度由行数决定。`max` 取 8 而不是 4 ——
  `Input` 一旦进入**内部滚动**，滚动位置与换行宽度会互相影响（滚动条是否出现 → 可用宽度
  → 行数 → 是否滚动），在边界上逐帧摇摆（实测 5 行内容 + `max=4`：两次同样内容的截图里
  输入框高度差一整行）。验收：8 行 / 10 行内容连续渲染逐像素一致（差异采样点 0），追加
  字符时首行文字位置不动。
- **`hint` 在「显示 60% 但判定未越线」时说「上下文充裕」**：`used_pct` 是四舍五入的
  （597584 / 1000000 = 59.76% → 显示 60），而 `should_compress` 用严格大于，于是同一份
  返回值同时给出「60%」与「充裕」，模型只能自己编一句话。新增一档「即将触及自动压缩线：
  不必现在压，但别开新的长任务」（距阈值不足窗口 5%），并让 `hint` **不再复述百分比**——
  同一份占用不许有两个分母。

## [1.2.15] - 2026-11-22

### Fixed

- **点别处，输入卡片上的浮层不收起**：模型选择 / 思考强度 / 上下文占用三个浮层
  此前只有「点三个按钮互相把对方关掉」这一条关闭路径，点输入框、点侧栏、点消息
  列表都得再点一次同一个按钮才收起来。现在三个浮层都挂 `on_mouse_down_out`
  （捕获阶段、鼠标落在自己 bounds 之外即关闭，与 gpui-component 的
  `Select` / `Popover` / `PopupMenu` 同一手法），并补 `.occlude()`（面板盖住的
  地方不再把鼠标/滚轮交给下层）。「按下点在触发按钮上」用一条标记让浮层让路，
  关闭交给按钮自己的 `on_click`——**不能**改成在捕获阶段 `stop_propagation()`：
  那会把同一次按下的冒泡阶段整段跳过，而 `on_click` 依赖的 `pending_mouse_down`
  正是在冒泡阶段写入的（实测症状是按钮彻底点不动）。
- **图片放大遮罩下滚轮会带着背后的会话一起滚**（回归）：`occlude` 当初收敛在
  `dialogs::modal_overlay()` 里，而图片遮罩是根层自绘的**第二个**全屏覆盖层，没走
  那个构造函数，于是弹窗修好、它一直漏着。已补 `.occlude()`（首次启动引导覆盖层
  同步），并在注释里写明「新增全屏覆盖层要照此挂」。
- **问答卡片的回答输入框经常是空白（「补充信息」填不了）**：题面、选项、每题下的
  自定义回答框、最后一屏的「补充信息」框都是固定渲染的，但**框本身是 GPUI 实体**，
  由 `ensure_clarify_inputs` 创建；它只走 `window_handle.update`，而同一窗口正在
  更新（点击 listener 正是这种上下文）时这条路径会失败，失败后又**静默清空**，
  于是卡片上只剩「补充其他信息（可选）」这行标题、下面什么都没有。现在两条路径
  都支持：调用方手上有窗口就直接 `cx.new`；失败时不再清空，改为渲染一个可点的
  「…· 点此启用」占位——**渲染层不许静默空白**。同一处还修掉两条旁路：
  `apply_event_offline` 会把别的会话的 `ask_user` 拿来重建当前会话的编辑框
  （已让离线路径直接返回），以及切会话时 `clarify_tab` 没跟着保存/恢复。
- **流式输出时消息列表仍会跳**：`splice` 之后没有重测「身份翻转的那一行」。
  行高并不均匀（末行没有下间距、时间戳落点不同），追加一条消息后原来那条末行
  变成中间行，真实高度随之变化而测量缓存里还是旧值，布局拿缓存算累计高度就会
  偏。口径对齐官方 `gpui_component::message_scroller::MessageScrollerState::splice`
  （它显式 remeasure 新末行 + 邻居）。流式一轮多步时每步都新开一条 assistant
  消息，这一步于是每隔几秒发生一次。

## [1.2.14] - 2026-11-19

### Changed

- **设置页改为「卡片级编辑」**：默认整页只读，点卡片右上角「编辑」才把这一块的
  字段变成输入框，保存 / 取消只作用于这一张卡片；顶部状态行给脏计数，切栏目即
  放弃未保存的改动。旧链（进设置页把 26 个编辑器一次填满 → `settings_backfilled`
  标志位 → 保存时全字段校验）整条删除——「编辑器一片 placeholder、点保存报一串
  『不能为空』」这个故障面随之消失，只读态直接读配置值渲染，没有「回填」这道工序。
- **设置页观感修正**（用户实测反馈）：
  - **输入框占位符变浅**：placeholder 的颜色来源是主题的 `muted_foreground`，原先与
    正文同浓度（`text_secondary`），空框和填好的框看上去一样、分不出哪格还没填。
    改为三级文字的 75%；字段下方的 hint 说明保持三级文字原色，两处层级分开；
  - 输入框去掉外壳那层 8px 内边距（总左距 18 → 10px），单行也不再写死 32px 高度——
    内容自然高 36px，此前上下各被裁掉 2px，看着「文字贴顶、下面空一截」；
  - 输入卡片下方统计行拆成两组：左边「未命中输入 / 缓存命中输入 / 输出 / 命中率」
    左对齐，右边「TTFT / tok/s」右对齐；同时贴顶显示、卡片下边距 12 → 8px，
    整行不再看起来偏向窗口底边；再补上与输入卡片同一层 `px_4`，左右边线与输入框齐平。

### Fixed

- **设置页回填不可靠**：判据 `applied.is_ok()` 只表示调用成功、不代表值已落地。
  窗口未完成首帧时 `set_value` 会被随后的初始化盖掉，于是 `backfilled=true` +
  编辑器空 被固化，之后进设置页直接跳过回填（连 `/config` 都不再拉）。1.2.14 起由
  「卡片级编辑」根治：只在进入编辑那一刻灌种子。
- **窗口默认尺寸在逻辑分辨率不足的屏幕上溢出成负坐标**：`Bounds::centered` 用屏幕
  尺寸算居中，写死 1280×820 一旦大于屏幕就会产出负偏移（实测窗口矩形 L=-7 T=-7、
  1721×927，而屏幕 1707×960），标题栏与右侧内容被屏幕边缘裁掉。改为按
  `primary_display().visible_bounds()` 收缩，四周留 48。
- **点「编辑」后输入框只剩 placeholder**：写种子走的是 `window_handle.update(...)`，
  真实点击时窗口正在事件处理中，二次借用失败被 `let _ =` 静默吞掉——界面进了编辑态、
  编辑器却是空的，只显示 placeholder（如「数字：200」只剩「数字」）。现在点击路径直接
  用回调里的 `&mut Window` 写种子（自动化路径无窗口时才退回 `window_handle`），写不进去
  就在状态行报「进入编辑失败：写不进输入框（原因）」。

### Added

- **`scripts/gui-shot.ps1`**：内建截图入口（`/act {action:"screenshot"}` →
  `render_to_image`），支持 `-Tab` / `-EditPath` / `-WidthPx`，取渲染输出而非屏幕
  像素，不受 DPI 缩放与窗口遮挡影响。
- **用量统计的「每日趋势」折线图**：调用次数 × 单次平均 token 两张并排小图，
  悬停看当天明细。数据是 `usage_logs` 的按天聚合（`GET /usage/stats` 新增
  `series[]`）——**不新建表、不加列**：`ts` 与三个 token 列本来就在，索引也在。
  仓储里按天与按组的查询共用同一份 `WHERE` 构造，两条链路的口径不会分叉。
  缺调用的日子由客户端补 0 再画：不补的话，折线会把「那天没干活」画成
  「从两天前直接连到今天」。

### Fixed（验证脚本）

- **`scripts/verify-gui-native.ps1` 两处假绿**：`Act` 把响应 `Out-Null` 掉，而动作
  失败是 HTTP 200 + `{ok:false}`——93 项断言全绿，界面却从未切到设置页；同一脚本的
  `switch_tab` 参数名写成 `tab`（服务端读 `view`），切页一直是失败的空操作。现在
  检查 `ok` 并补「已切到设置视图」断言，另加卡片级交互断言 8 条（只读基线 / 进编辑 /
  脏计数 / 取消回只读且值不被污染 / 取消不污染后端 / 保存回只读）。
- **编辑器内容断言**：新增 `fields[].editor`（编辑器原始内容，不回落配置值）必须等于
  配置值——上述静默失败在自动化路径下不会复现（`/act` 在窗口更新之外执行，借用不冲突），
  只能靠「读编辑器里实际是什么」这一条抓住。

## [1.2.13] - 2026-11-18

### Fixed

- **流式输出时想上滚看历史，一滚就被弹回底部**：跟随恢复的判据是「新位置落在内容
  末尾 1px 之内」，而它写成「上滚即停跟随」之后的**另一条独立 `if`** —— 上滚的第一
  小步（滚轮/触控板经平滑后的首帧增量约 1px）先停跟随、随即被它重新打开跟随，位置
  被设成「末尾之后」，下一帧整表贴底（此后每个 delta 继续贴底，用户根本滚不上去）。
  现在两条判断合并为「上滚 ⇒ 停跟随；**只有向下滚到末尾**才恢复跟随」，上滚不再
  表达跟随意图。回归用例 `gui-native/scroll-probe` 的
  `one_pixel_scroll_up_does_not_re_engage_follow`（反向注入旧行为必红、修后绿）。
- **上滚时偶尔跳掉一段、甚至跨过整条消息**：`scroll()` 的 `scroll_max` 拿
  `summary().height` 算，而流式新 `splice` 进来的项按 0px 计入（`size_hint: None`）
  ⇒ 总高偏小 ⇒ 用户位置被钳到偏小的「末尾附近」。现在不再给未测量项补估值
  （见 Changed 第一条），跨未测量项的误差由引擎 `scroll()` 的**逐项行走**兜住 ——
  误差局限在一条之内，不再随累计高度线性放大。

### Changed

- **消息列表的滚动状态收敛到引擎**（口径对齐 `gpui-component` 的官方
  `MessageScroller`：`Top` + `FollowMode::Tail` + 400px overdraw，零 workaround）。
  删掉三处自造补丁：`measure_all()` 全量预测量、给未测量项的 1200px 高度估值、
  以及**每个流式 delta 的 `remeasure_items`**；`overdraw` 2400 → 400。三者的共同
  后果是 `summary().height` 在「估值 / 真值」之间来回跳，而 `scroll()` 的
  `scroll_max` 与布局的 `rendered_height` 是两次独立计算 —— 两次不一致就是用户看到
  的「跳跃」。跟随判定 `follows_tail()` 改为直接读引擎的 `is_following_tail()`，
  应用层不再维护第二份「是否跟随」（`msg_scrolled_up` 退化为 park / restore 与
  自动化 `/state` 的旁路）。

### Added

- **滚动保位诊断日志（默认开启）**：`%LOCALAPPDATA%\tianyan\logs\gui-scroll.log`。
  只在位置 / 条数 / 视口高 / 上滚标志**变化**时落一行（`item_ix` / `off` / `count` /
  `viewport_h` / `scrolled_up` / `following` / `streaming`），超过 2 MB 轮转；
  `TIANYAN_GUI_SCROLL_DIAG=0` 可关。落文件是因为安装版没有控制台 —— 用户复现时唯一
  拿得到的证据就是它。
- **`gui-native/scroll-probe`**：滚动引擎（`gui-native/vendor/gpui-pre` 的 21 处
  `[天演 patch]`）的回归回路，四条判据（1px 上滚不重开跟随 / 上滚后流式增长位置
  不动 / 贴底不留白 / 内容不变时布局不得挪位置），
  `cargo test --manifest-path gui-native\scroll-probe\Cargo.toml`。

## [1.2.12] - 2026-11-17

### Changed

- **产出物 chip 的状态更好认**：状态点从 5px 放大到 9px，并改用一组 chip 专用的鲜色
  （主题的绿 / 黄 / 红是为大面积色块调的，落在这么小的圆点上偏灰，认不出新增和修改的
  差别）；删除项的文件名加删除线并淡化，不再只靠颜色区分。
- **Markdown 行内代码与代码块的底色跟随主题**：这两处原先取自组件库内置主题的 neutral
  色（羊皮纸走 Light 模式，行内代码底是近白 `#f5f5f5`，落在暖米黄页面上像贴了张白纸）。
  现在改为**主题墨色的低透明度叠加**（行内代码 10%、代码块 6%）：浅色主题下加深、深色
  主题下提亮，换主题自动跟随；正文、链接、边框也一并换成主题色。

## [1.2.11] - 2026-11-17

### Added

- **轮末产出物块**：每轮结束在对话末尾列出本轮工作区的净变更（新增 / 修改 / 删除），
  点卡片用系统默认程序打开，📂 打开所在文件夹。数据源是每轮已有的工作区快照
  （本轮开始那棵树对当前工作区），`execute_command` 生成的文件同样计入，读取不算。
  打开会话时服务端按快照重算最近一页各轮，重启后仍能看到。
- 事件协议新增第 5 类 `turn_artifacts`（见 `docs/architecture/event-protocol.md` §3.5）。

### Changed

- `GET /sessions/{id}/messages` 响应新增 `artifacts` 字段，仅在本页含链尾时计算。
- **产出物块的呈现**：头部右侧改为展开/收起入口（原「还有 N 个 · 展开全部」独占一行挂在
  chips 下方）；chip 的文件名固定单行、超长省略；文件夹按钮改用与其它图标同一套的 Lucide 图标。
- **横向对齐**：正文、思考块、工具卡、产出物块、待办条统一到同一条左边界（列宽 896 减左右各 16），
  输入卡片单独保持 896。

### Fixed

- **打开历史会话看不到产出物**：`SessionService` 的 `.with_agent(...)` 加到了会话
  列表端点，分页端点没挂，服务端算出来恒为空数组。修复后打开会话即可看到最近
  一页各轮的产出物。
- **产出物块的观感问题**：块宽度随内容收缩（外层容器与行都未撑满消息列）；正文与
  块之间偶发大段空白、元信息与按钮要等下一次重绘才出现（轮末事件到达后没重测该条
  消息的高度）；点卡片或文件夹图标会闪一个命令行窗口（spawn 未加
  `CREATE_NO_WINDOW`）。
- **打开历史会话看不到产出物（首屏双拉）**：打开会话时 HTTP 分页与 SSE 快照帧同时
  拉同一份消息，分页结果几乎总被判「期间快照已对齐」整页作废，搭在它上面的产出物
  一并丢失。现在首屏只走订阅快照帧（消息 + 轮状态 + 挂起追问 + 产出物一次给全），
  分页只服务上滚；订阅 1.5 秒没到帧再回退 HTTP 兜底。
- **产出物 chip 误报「已删除」**：历史轮的文件大小恒为 0（快照树只存哈希），原判据把它
  当成删除，于是头部写「修改 1」而 chip 写「已删除」。现在状态只认 `status`，大小未知
  时不显示大小。
- **点文件夹按钮会同时打开文件夹和文件**：事件冒泡到 chip 自身的「默认程序打开」。
  现在只打开文件夹。
- **已删除的文件仍显示文件夹按钮**：文件已不在，定位没有目标，不再渲染该按钮。
- **待办条比消息宽 32px**：待办容器漏了消息列那层的限宽，宽窗口下取到 896，而消息内容
  是 864。

### 说明

- 唤醒轮不捕获快照树，因此没有产出物；历史轮不显示文件大小（快照树只存哈希）；
  快照每会话保留 150 棵，更早的轮次不显示。

## [1.2.10] - 2026-11-16

### Fixed

- **会话变长后整轮请求失败（HTTP 413 Payload Too Large）**：历史里的工具图片原先
  每轮都按 base64 全量重发（无状态 API 的历史全量重传），请求体随看图次数线性增长
  ——实测一个会话 134 张截图 = 原始 36.2 MB → base64 48 MB，而撞墙那一轮的
  `cached_input` 只占 1M 窗口的 46.7%（token 预算看起来还剩一半）。现在按两条规则
  发送：**历史工具图跨轮不再发送**（消息里只留 `session_images/<sha>` 引用，需要
  细节时用 `view_image` 重看）；**轮内只保留最近一批工具图**——同一批并行看的多张
  图都可见，本批之后的前一批立即失效（包括"本批没产图"的情况）。用户粘贴的图片
  不受影响，仍随每次请求完整发送。
- **413 现在给出可执行提示**：明确报"请求体过大、不是网络故障、重试同样失败"，
  并指出减少同一轮图片数的动作（此前只有裸的状态码原文，容易被当成网络抖动）。
- **新建会话的三处交互问题**：① 点「+」弹出的目录选择器，在**无工作区会话**或
  **空白新会话**里会停在「浏览根」，而确认按钮对浏览根直接早退（"请先进入一个目录"）
  ——表现为「点 + 没反应、对话框也不关」；现在兜底用**基础工作目录**
  （`[agent] working_directory`），与执行侧 fallback 同源。② 首条消息**发送失败**
  时会把待绑定的工作目录一并丢掉，重发后新会话静默落成「无工作区」；现在失败回滚。
  ③ 「↑ 加载更早的消息」在空会话 / 对话框开合时反复出现消失；判据收敛为单点
  （渲染、滚轮、自动化状态三处同源）并补「空列表」「有模态对话框」两个条件。
- **新建会话的 tab 标题一直是「新对话」**：服务端把"建会话"与"写标题"拆成两步，
  中间存在标题为空的窗口；客户端在请求返回时立刻刷新列表，恰好落在窗口里就读到
  默认标题、且之后不再刷新。现在标题与工作目录在**一次写入**中一起落库。
- **新会话 tab 从最左跳到最右**：待绑定目录的临时 tab 原先渲染在真实 tab 之前，
  而发首条消息后真实 tab 追加到末尾。现在临时 tab 也排在末尾，位置不跳变。

### Added

- **新建会话的虚拟 tab**：点「+」选完目录后，顶部立即出现 `＋ 新会话 · <目录名>`。
  会话在首条消息时才真正创建，所以这张 tab 没有会话 id——它的身份就是待绑定的
  工作目录：切走保留、连点「+」复用、发消息后由真实会话 tab 接替、点 × 丢弃。

### Changed

- **彻底移除 Web 端（`gui-vite/`）**：GPUI 原生客户端成为唯一产品前端后，Web 端
  目录已无任何代码依赖（全仓 56 处提及无一是可执行引用）。删除 219 个跟踪文件、
  契约 fixture 脚本、只服务 Web 端的 e2e 夹具，并同步清理活代码注释与活文档；
  ADR 正文、`CHANGELOG.md`、`docs/archive/` 等历史材料保留原文。
- **发布流水线的 protoc 安装改用 `choco install protoc -y`**：原
  `arduino/setup-protoc` 从 GitHub Releases 下载，1.2.9 的 Release 因它瞬时失败
  而没出包（该步骤的注释本就写着「若再遇到瞬时失败改用 choco」）。

## [1.2.9] - 2026-11-15

### Fixed

- **输入框上下键改为「粘性目标列」**：连续 ↑/↓ 现在记住目标列（不再每步从当前
  光标重新推算），比例字体下不会再「往前挪半个格子」，连按 ↓↑ 能回到原位。落点
  改用最近的字符边界（双向取整）；到文档首/尾后按回方向仍能回到原列。任何水平
  移动 / 点击 / 编辑 / 输入都会重置目标列。

## [1.2.8] - 2026-11-15

### Fixed

- **升级到 1.2.7 后左侧会话列表消失**（装 1.2.7 必现）：老库缺
  `session_meta.visible_from_seq` 列的 `ALTER` 迁移没有落地，会话列表查询报
  `no such column` → 接口 500 → 列表空白。本版补齐该迁移（幂等判断），并新增
  「构造 1.2.6 形态的旧表 → 跑迁移 → 断言列已补、存量数据不变」的回归测试
  （此前所有单测都跑在内存库上、走 `SCHEMA_SQL` 建表，测不出老库缺列）。
- **输入框上下键在多行文本里跳到首尾**：改为按**视觉行**（软换行后的行）移动，
  同列优先用 x 坐标（此前只按 `\n` 硬行计算，软换行文本里 Up/Down 会落到文档
  开头/结尾）。

## [1.2.7] - 2026-11-14

### Changed

- **回退改为「移可见水位」**（ADR-056）：回退不再删除任何消息——把
  `session_meta.visible_from_seq` 前移到锚点，之后的行成为「待重做数据」（仍在表里、
  对一切读不可见）；重做只是把水位移回，FTS 索引与派生列原样恢复。此前重做是「读全链
  + 整表删光重插 + FTS 全重建」，还要另存一份 `messages-{key}.json`。实测跨压缩点回退
  （5,500 条链、压缩点 5,000、回退到 10）：**30 ms → < 1 ms**（内存库 debug，看相对
  量级）。新消息落库时在同一事务内物理清理待重做段；清空会话仍走物理删除（「清空」必须
  真删）。`SessionStore::rewrite` 生产路径退役（降级为测试构造原语）。
  **语义变化**：① 回退只叠一层——第二次回退丢弃第一次的待重做段；② 回退后产生新消息
  即不可重做（此前允许「新消息在前、被回退消息接在后」）；③ `redo_available` 现在恒为
  「消息层可撤销」（与是否绑定工作区无关，缺快照只意味着文件不回来）。

### Performance

- **`glob` 提速约 27 倍**：取修改时间不再逐条 `stat`——目录遍历时顺带取（Windows 上
  `DirEntry::metadata` 直接用 readdir 缓存的 find data，不产生额外系统调用）。3,000 个
  命中的实测：**302–365 ms → 11–27 ms**，端到端 **343–573 ms → 12–14 ms**。排序同时
  改为「mtime 倒序 + 路径升序」，同一 mtime 的顺序不再取决于文件系统返回顺序。
- **tool 结果图片解析不再逐条解 JSON**：没有 `session_images` 引用的结果直接跳过
  （此前每条 tool 结果都要把整段内容解析成语法树，几十 KB~几 MB 的分配；实际绝大多数
  结果里没有图片引用）。

### Fixed

- **消息 ID 唯一性**：`(session_id, message_id)` 索引升级为 UNIQUE（存量库自动迁移；
  若历史数据已有重复则降级保留普通索引并告警，不让服务起不来）。重复 ID 会让回退锚点
  `find_seq` 定位到不确定的一条。
- **数据库写冲突改为等待而非立刻失败**：`PRAGMA busy_timeout=5s` + 写事务
  `BEGIN IMMEDIATE`（此前 DEFERRED，`read-then-write` 遇到另一个进程持写锁会立刻
  `database is locked`；IMMEDIATE 一开始就拿写锁，避开快照失效这一类不可重试的冲突）。

## [1.2.6] - 2026-11-13

### Added

- **树文件 gzip 压缩**：快照树是 `{相对路径 → 64 位十六进制}` 的 JSON，路径高度重复。
  序列化结果 ≥ 4 KB 时 gzip 落盘（小树压缩反而膨胀），读端按 gzip 魔数识别——明文旧树
  照读、混合存储透明。全库实测（2,817 棵逐棵量）：**1,599.7 MB → 505.0 MB（31.6%）**，
  存量由 `prune_snapshot_trees --recompress` 迁移，实测省 **1,069.5 MB**。
- **`[snapshot]` 配置节**：`max_file_bytes`（替代硬编码 2 MiB 上限）+ `excludes`
  （自定义排除，与内置排除和 `.gitignore` 叠加）+ `max_trees_per_session`（每会话树
  留存上限）+ `strict_hash`。`strict_hash = true` 表示每个文件都重算哈希（最保守），
  适用于工作区在网络盘 / 虚拟化共享目录（mtime 语义不可靠）、或 `rsync -t` 之类会
  回填旧 mtime 的工具参与编辑的场景；默认 `false` 使用 racy timestamp 判据（见
  Changed「回退与捕获性能」）。
- **内置定时任务可立即执行**：`POST /api/v1/scheduler/tasks/{id}/run` +
  `TaskScheduler::run_now`——语义与定时触发一致（同一个 `execute_task` 路径、同样更新
  `last_run` 并持久化），但没有「跨进程跑运维工具」的标记-清扫竞态。
- **`vacuum_db`（运维工具）**：SQLite 删行不缩文件，批量清理后需显式 `VACUUM`。工具先报
  `freelist_count`（决定值不值得跑），探测到 `127.0.0.1:3000` 有监听即拒绝（持排他锁
  重建整库，与运行中的写入并发会损坏库）。

- **`prune_snapshot_trees`（运维工具）**：按「通用排除集」重写存量快照树，把
  `.gitignore` 覆盖的构建产物与缓存（`target` / `node_modules` / `dist` / `.venv` /
  `test-results` / `playwright-report` / `*.log` / `*.msi` …）从历史树里剔除——
  这是 ADR-055 的**存量**落地：新捕获早已排除它们，但旧树仍引用那些对象，GC 不敢
  回收、磁盘不降。在真实库执行：2,427 个树文件、1,440 万条目 → 剔除 3,491,589 条
  （24.3%），树体积 **2,007.7 → 1,550.6 MB**（-457 MB，耗时 151 s）；孤儿对象由
  快照 GC（12 小时定时任务）回收。幂等，支持 `--dry-run` / `--data-dir` / `--limit` /
  `--aggressive`（额外清 `build` / `out` / `.vscode` / `*.map`）/ `--gc`。
  **重写不需停服务**（树文件原子写）；`--gc` 需停服务，脚本探测到
  `127.0.0.1:3000` 有监听即拒绝（标记-清扫与运行中的捕获有竞态）。
  **语义变化**：被剔除的路径不再参与回退（既不恢复也不删除）。

- **`rewrite_rule_abstracts`（运维工具）**：把存量规则的事件记录式摘要
  （`[规则] tool class（累计 N 次，最近 …）`）回填为「场景 → 动作」形态并重算 L0 向量，
  `[演化]` 前缀一并去掉。幂等（已是新形态即跳过），支持 `--dry-run`、`--data-dir`。
  在真实库快照上试跑：扫描 67 条活跃规则，改写 21 条（19 条事件记录式 + 2 条带前缀），
  46 条演化语义规则不动，无法解析 0 条。**须停服务后执行**（脚本直接打开生产库）。

### Changed

- **回退耗时 1186 ms → 85 ms**（同一台机器、同一次操作：5,571 条消息 / 15.3 MB 的会话）。
  五处叠加，每项都有实测依据：
  - **链截断改增量删除**：此前走 `SessionStore::rewrite`（整表重写＝把前面所有消息
    删掉、逐条重新序列化插入、FTS 全量重建），而回退通常只截断末尾几条。`seq` 本就是
    连续顺序号、删尾部不重编号，改为 `DELETE … WHERE seq >= ?`；锚点落在压缩点之前
    时才退回全量重写（保底正确）。
  - **全链读归零**：锚点定位改走新增覆盖索引
    `idx_session_messages_msgid(session_id, message_id)`（`find_seq` 一条查询、不回表）；
    被截断消息用 `load_from(index)` 只读尾部；工作集 `rebuild` 改**段读**——先取链尾与
    最后一个压缩点，只读 `[压缩点, 链尾]`，长度校验不符才退回全量加载。此前一次回退
    要把同一条链读三遍（定位锚点 / 事务内重建 / 事务读基准）。
  - **新增 `SessionManager::session_header`**：取会话头部（`working_directory` 等）
    只需 `SELECT header_json` 一列。此前 `resolve_working_directory` 走 `get_session`，
    为一个字段把整条链读出来逐条反序列化（该会话约 190 ms），而它在**每轮捕获工作区
    快照**与回退两条路径上都要走——会话越长，每轮对话都跟着变慢。同批：判会话是否
    存在改 `session_exists`（`EXISTS` 查询）；`recover_last_input_usage` 改读最近 300 条
    窗口（此前每轮对话读全链）。
  - **快照缓存短路改 racy timestamp 判据**：原规则是「`size ≤ 64 KiB` 的文件一律重算
    哈希」，而源码仓库里绝大多数文件都小于该阈值——等于每轮捕获都重读全文重算。现按
    Git `index` 的同一判据：文件 `mtime` 早于上次快照写下 cache 的时刻（留 1 秒边际）
    且 `size` 未变即信任缓存哈希；`mtime` 落在边际内 / 取不到 / `cache` 时刻取不到则
    重算。实测热捕获 `walk` **445 → 198 ms**。
  - **目录遍历改「每目录一次同步读取」**：`tokio::fs` 的每个操作都是一次
    `spawn_blocking`（派发 + 回传），原实现对每个文件分别 `file_type` + `metadata`
    两次跨线程往返，而遍历是串行的（拿不到异步的并发收益）。改为每目录一次同步遍历
    取回全部条目的类型/长度/mtime。
- **回退 / 重做响应改分页口径**：`delete_message` / `redo_message` 此前返回**整条链**的
  剩余消息（实测 1,650 条消息即 25 MB），而前端只用其中的 `rollback` 字段、消息列表
  另发一次 `GET /messages` 去拿。现在与 `GET /messages` 完全同口径（默认 50 条 +
  上滚游标），响应体降到几十 KB。
- **桌面端回退改本地截断列表**：回退的语义就是「该消息及其后全部删除」，而锚点就在
  当前列表里——按消息 ID 本地截断即可，不必再拉一次。此前是「响应后重发
  `GET /messages` 整页替换」：多一次往返（状态与列表分两批落地，用户感知为
  「信息先回填、对话晚一步消失」），且会把已上滚加载的更早历史整页丢掉。

- **`executions` 加 30 天保留窗口**：这张 GEPA 数据表此前**没有任何清理**——实测
  73,427 行 / 79 MB（`result` 62.2 MB + `task_description` 17.7 MB），横跨 85 天。
  窗口取 30 天有实测依据：90 天删 0 行（等于不清理）、60 天删 10.9 MB、30 天删
  **39.3 MB**（34,786 行）；消费侧（演化任务）只看近 7 天。照 `trace_spans` 的
  T1-19 模式：落盘成功后按 1 小时节流清理。
- **redo 数据加 7 天 TTL**：`save_redo` 每组数据（`tree-*.json` + `messages-*.json` +
  缓存）只有两条出路——被「撤销回退」消费，或永久留着。实测 119 组 / 53.8 MB、最老
  一组已 3 个月，GC 此前只清 `redo/*.cache.json`。现在 GC 按 mtime 整组清理，且放在
  **标记阶段之前**（删掉后其引用对象同轮即回收）；任一同组文件在窗口内则整组保留。
- **每会话快照树留存上限（默认 150 棵 + 会话起点）**：树是「每轮用户消息一棵」，
  长期使用单调增长。GC 按 mtime 裁剪中间段，**最老一棵永远保留**；更早的锚点仍能回退
  消息链（链在 SQLite），回退结果报 `snapshot_missing` 由前端明示。
- **`diff` 复用 mtime 缓存**：此前 `walk_current` 传 `None`，每次 diff 全量读文件算
  哈希；现在复用 `latest.cache.json`（大工作区从「全量哈希」降到「只 stat」）。
- **日志轮转的活动文件恒为 `{stem}.log`**：此前实现把日志写到 `{stem}.{seq}.log`、
  把 `.log` 留成**最老**那一个（与模块文档相反）——排障时按名字打开 `.log` 看到三周前
  的内容，误判「日志停在三周前」。现在轮转走「rename → 新建空当前」，重启从历史最大
  编号续，不覆盖旧历史。
- **`.gitignore` 采集支持「工作目录是仓库子目录」**：此前只认 `workdir/.git`，会话绑到
  `repo/crates/foo` 时忽略规则整份丢掉（快照照样收 `target/`、`dist/`）。现在向祖先
  探测 `.git`（上限 8 层，gitfile 也算）。

- **自演化删除改为跨期确认**：综述提议的删除不再当期满执行——首次提议只登记到
  `memory/events/task_states/evolution_pending_deletions`，下一期仍提议才真正归档；
  上期提议、本期未再提视为**撤回**并移出清单。单期最多确认 5 条（超出排到下一期，
  不丢弃），连续主张满 3 期强制确认（避免永久排不上队）。动因（2026-11-09 只读诊断）：
  29 天写入 243 条、删除 236 条（比 0.97），演化在原地摆动——软删除成本为零，
  「今天删、明天写回」不付任何代价。
- **复活检测**：`apply_memory` / `apply_skill` / `apply_rule` 写入前查归档，命中同 id
  即说明「删过又写回」——取回归档副本，并在报告中计 `revived`。这是摆动唯一可
  逐条计数的信号。
- **演化报告新增删除计数**：`删除闸门: 确认 X / 登记待确认 Y / 撤回 Z / 复活取回 R`；
  删除段由「删除（N）」改为「删除（确认 X / 提议 Y）」——**确认数才是真删除**，
  旧报告的 N 是提议数。

- **规则摘要改为「场景 → 动作」形态**：`RuleRecorder`、演化写入、`consolidate_rules`
  三处统一走 `rule_abstract`——abstract 从「[规则] xxx 执行失败（累计 N 次）」这种
  事件记录，改成「{工具} {失败类别} → {应对动作}（累计 N 次）」。动因（2026-11-10
  只读验证）：活跃 65 条规则中 54 条（83%）**从未被检索命中**，事件记录式写法与用户
  提问的语义相似度天然低，过不了注入管线的相关性门槛——「规则效果无法验证」卡在
  这一步。演化规则同时去掉 `[演化]` 前缀（不携带任何检索信号），综述提示词新增
  「abstract 必须是触发场景 → 动作」的硬要求并附上零命中事实。

### Fixed

- **回退结果区分「未绑定工作区」与「该锚点无快照」**：两者此前都表现为「恢复了 0 个
  文件」。新增 `snapshot_missing`，桌面端分开明示「该锚点无工作区快照，文件未回退」。
- **恢复中途失败报出已恢复进度**：恢复不是原子的（先校验对象、后逐个写），此前中途
  失败只报「失败」——调用方会以为工作区没动过。现在错误消息带「此前已恢复 N 个文件，
  工作区处于半恢复状态」。
- **缓存命中前确认对象仍在**：`latest.cache.json` 的 mtime/size 短路会直接复用旧 hash，
  却不检查对象是否还在——实测一次树清理后有 **44,233 条**缓存记录指向已删对象，复用会
  让新树引用悬空对象（该锚点回退在预校验阶段中止）。现在短路前先确认
  `object_path(hash)` 存在；`prune_snapshot_trees` 重写后也自动清陈旧缓存。

- **回退不再删除「归属不明」的工作区文件**（数据安全，ADR-055）。旧实现判断「目标树
  里没有 = 回退点之后新增」并直接删除，无任何校验；该前提在四种情况下不成立，最坏
  会清空工作区：快照捕获在 A 目录而回退绑到 B 目录（会话改绑工作区）、树文件损坏但
  仍是合法 JSON（`{}`）、文件在捕获时未纳入（`.gitignore` / 超 2 MB / 读取失败）、
  排除规则在捕获与回退之间变化。现改为：
  - 快照树升到 **v2**（`{workdir, files, skipped}`）——记录捕获目录与「存在但未纳入
    快照」的路径；解析入口只有一处，v1 裸 map 仍可读（删除走上限 200 保守兜底）。
  - 删除前过四道护栏：**空树 / 工作目录不符 / 属主不明（命中 `skipped`）/ 数量超限**
    （v2 树 5,000）→ 命中即**保留该文件**，恢复本身照做（不中止回退）；
  - 抑制结果经 `RollbackOutcome` / `RedoOutcome`（`deletion_suppressed` +
    `suppression_reason`）回报，桌面端在发生保留时提示「回退了，但 N 个文件按护栏
    保留：原因」。
  参考实现对账：opencode 有同类事故（一次 revert 5 秒删 421 个文件），其后补了路径
  归属 + owner 校验 + `maxDeletions`。
- **快照排除规则读取 `.gitignore`**：遍历前调 `git ls-files --others --ignored
  --exclude-standard --directory -z` 一次取回被忽略清单（嵌套 `.gitignore`、
  `!` 取反、`.git/info/exclude`、全局 excludesfile 全部由 git 解释），命中目录**整棵
  剪枝**。非 git 仓库 / git 不可用 / 超时（3 s）→ 只用内置排除，不阻断快照。动因：
  排除规则此前只有 4 个目录名（`.git` / `node_modules` / `target` / `snapshots`），
  实测某会话 9,462 个快照文件里 4,935 个是 Playwright 截图，另有 `.vitepress/cache`、
  `dist-old` 等——它们都写在 `.gitignore` 里；快照目录当时占数据目录 84%（6,729 MB）。
- **回退的空目录清理收窄到「本次删除的父目录链」**：只从真正删掉文件的父目录逐级向上
  尝试 `remove_dir`（非空即失败）。此前 `prune_empty_dirs` 无排除地遍历整棵工作区
  （实测 1.8 万个目录，含 `target/`、`node_modules/`，零文件变更时也照跑，是回退
  「几秒」的主要来源），且会删掉工作区里**原本就存在**的空目录（用户有意保留的占位
  目录）。

## [1.2.5] - 2026-11-08

### Added

- **定时任务可编辑**：此前只能新建 / 删除——改行为方式只能删了重建（旧任务忘了
  退役还会与新任务并行跑）。三个入口语义一致：
  - `PUT` / `PATCH /api/v1/scheduled-tasks/{id}`：**部分字段**（只传要改的项，其余
    保持原值）；响应新增结构化 `schedule` / `missed`；404 = 任务不存在、400 = 参数
    非法（空名称 / 空指令 / 间隔 < 60 秒）；
  - 桌面端定时任务页：列表每行的「编辑」「停用 / 启用」按钮；编辑复用同一条表单并
    按该任务**现值**回填（重复方式 / 星期 / 时刻 / 错过策略 / 补跑窗口 / 启停），
    保存即写回；
  - `update_scheduled_task` 工具：智能体按「id 或名称」定位后改指令 / 调度 / 启停，
    定位失败时错误信息列出全部现有任务供纠正。

  行为约定：只改指令 / 名称 / 工作区**不会**让任务多跑一次（重新注册时把「当前
  时刻点已结算」带回调度层）；改了调度规格才按新时刻表从零判定；`last_run_at` /
  `last_result` 保留不动（记录真实历史，不参与「是否该跑」判定）。
- **`rewrite_skill_abstracts`（运维工具）**：把存量技能摘要回填为一句「场景 + 用途」
  并重算 L0 向量。在真实库执行：60 个技能 12,526 → 2,145 字符（省 83%，均值
  208 → 35 字），零条超限、零条残留拼接尾巴。幂等（已等于目标值即跳过），
  支持 `--dry-run`、`--data-dir`。

### Fixed

- **消息列表的阅读位置**：三类症状同源——切回会话被改成贴底、上滚遇到高元素跳过
  一整屏、首次打开闪一下。
  - 根因在列表引擎：`gpui-pre` 在**宽度未知**时会先按「不换行」预排一遍，长消息量出
    的高度只有真实值的零头（实测同一条 66px，真实 2156px），而这个脏高度会被写进
    测量缓存；后续「下方不足一屏就把位置归一化成底部对齐」「回到尾部就恢复跟随」两条
    判据因此全部算错；
  - `scroll()` 的钳制顺序是「先减后钳」，跟随态下任何上滚都被钳回贴底；
  - 加载更早消息用尾插语义，新项落在末尾而不是列表头部。

  处置：vendor 并 patch `gpui-pre`（`gui-native/vendor/gpui-pre`，21 处；逐处理由与
  升级流程见该目录 `PATCHES.md`）；应用层改为「跟随意图只由用户滚动驱动」、位置恢复
  复用快照 `ListState` 并一次性压掉焦点触发的 autoscroll、`scroll()` 改逐项行走（误差
  不再被全表累计高度放大）、新项补高度 hint、估值改用已测量项的真实平均（默认
  1200，宁可偏大）、`overdraw` 提到 2400（消除「边滚边测」的单帧闪烁）。
- **新建会话先闪「默认」目录组**：工作目录与首条消息原先分两次写入，界面上先看到
  会话落在默认组、再跳到所选目录；改为建会话时一次写入。
- **打开会话即跳到底**：消息列表交给 `FollowMode::Tail` 贴底，不再由应用层推位置。
- **13 个技能的概览（L1）恒为空、摘要任务却一直「无错误」**：`needs_summary` 把
  「缺层」检查放在了 `processed` 缓存短路**之后**——条目一旦进过缓存，缺哪层都补不
  上。现网表现是任务跑了 189 次、`last_error` 为 `null`、日志里一次没碰过这些技能。
  判据改成按性质分层：**内容完整性（缺不缺）与新鲜度（新不新）不看缓存**，缓存只负责
  「内容没变就别重复花钱调 LLM」。
- **跑测试时的 `pwsh.exe - Application Error` 弹窗**：真根因是「无控制台」状态被
  叠加了两层——天演本体是 GUI（无控制台），它 spawn 的命令已在无控制台环境；下游
  （`cargo test` 里的测试 spawn 慢命令）再叠一层 `CREATE_NO_WINDOW`，pwsh 的
  ConsoleHost 就自相矛盾。两种形态走两条观测通道：`0xc0000142`（进程起不来）由 CSRSS
  弹 HardError 对话框且**不写 WER**，`0x80131623`（`ConsoleHost.dll` 未处理异常）写 WER
  ——只数事件日志会把它误判成「换掉 5.1 就好了」，实际换 pwsh 只是换了个异常码。
  历史四代触发源（`waitfor` / `ping` / `powershell` / `pwsh`）撞的是同一件事。
  修复：测试编译下不再叠加该旗标（测试进程跑在终端里、子进程继承即可）；生产路径
  （GUI）实测安全、保持不变。

### Changed

- **列表引擎改为本地维护的 `gpui-pre` 分叉**：经 `[patch.crates-io]` 接入
  `gui-native/vendor/gpui-pre`。它不再是可以随手 `cargo update` 的依赖——升级时必须把
  21 处本地修改逐条平移，否则切回会话的跳变会静默复活（编译与单测都不报）。
- **「被使用」记账收敛到 VFS 单点**：`touch_access` 的判据改为「内容**真的进了模型
  上下文**」，注入与模型主动读取（`vfs_read` / `call_skill`）**都算**，规则也不再被
  排除。此前三条记账路径各记各的（`skill_calls` 按工具名散记、`doc_access` 只记检索、
  `access_count` 只由记忆注入维护），结果是「这个条目被读过几次」在数据层没有任何
  一处可答——技能被 `vfs_read` 读了 42 次，三个表里零记录。测试替身同时补上记账断言：
  此前它走默认空操作，「只有真正进上下文的条目才计数」这条契约在测试里不可观测。
- **技能两条入口等价**：`vfs_read` 读 `tianyan://skill/{id}` 与 `call_skill` 是同一件事，
  展示也统一为技能卡片（`presentation_for_call` 按 URI 命名空间判定）。系统提示里那句
  「`search_vfs` 发现 → `vfs_read` 加载 → `call_skill` 调用」的三段式一并删掉——
  `call_skill` 本身就是读取，不需要前两步。
- **技能摘要契约：一句话，且不做读取侧截断**：技能清单**全量常驻** system 前缀，每条
  abstract 是每轮都在付的固定成本，所以演化写入不再拼「{描述} | 适用场景: {全部场景} |
  来源: evolution」，改为一句话「什么场景用 + 它给什么」（≤ 60 字符），超长只告警。
  展开说明、步骤、反模式、全部适用场景留在 L2 正文——那里按需加载才付成本。读取侧
  按首句切 + 上限截断的方案**已试过并否掉**（34/60 条被切在引号或括号中间，比不列更难
  判断该用哪个），理由写进 `skills` 模块文档防止再走一遍。

### Removed

- 滚动/保位排查期的临时代码：诊断日志、逐帧探针、引擎内留痕（净删 262 行）。

## [1.2.4] - 2026-11-06

### Added

- **记忆与规则的 id 语义化**：演化任务写入的记忆/规则，URI 名改为英文 kebab-case
  语义短名（如 `gnss-ppp-clock-reset-bug`），不再用 `evo-{时间戳}` 一类机器名。
  规整规则集中在 `core::common::types::slug`（写入侧与运维工具共用一份实现）：
  只接受 `[a-z0-9-]` 且长度 3–48，不合格回退时间戳并 `warn!`。记忆 `add` 撞已有
  id 时加序号后缀（不覆盖）；规则的 `id` 由计划显式给出，同名即同主题原地覆盖。
- **检索合并 + 相关性门槛**：learned rules 与记忆从「两池各检一次、各取 top_k」
  改为**一次合并检索**——候选汇入一池、统一施加偏置与组合分、统一排序，低于
  `MIN_SEMANTIC_SCORE`（0.35，折组合分 0.48）的候选丢弃，不再为凑满条数注入低分
  条目；使用统计里同一句话不再同秒记两条。
- **项目作用域重排**：条目内容里写着**其它项目**绝对路径时（做 A 项目却检索到写着
  B 项目根路径的记忆），分数 ×0.55 后重新排序，降权后低于门槛的直接丢弃。判定取
  内容里的 Windows 绝对路径、按路径段比较当前会话工作目录；不含路径的条目保持中性
  （多为跨项目通用经验）。
- **运维工具（`tools-ops`）**：`consolidate_rules`（按工具 + 失败类别归并早期失败
  碎片、统一归档路径到 `learned/archive/`）与 `rename_entries`（LLM 分批起语义名后
  改名）。两者均支持 `--dry-run`，可重复运行。
- **`common::ansi`**：命令输出剥离 ANSI 控制序列（CSI / OSC / 孤立 ESC），输入不含
  转义时零拷贝返回。

### Changed

- **学习规则按「工具 + 失败类别」聚合**：同一工具的同类失败只保留**一条**规则，
  累加 `累计次数` 并追加「最近失败」记录（保留最近 20 条），不再每失败一次写一条
  新条目。主题键编码在 URI 文件名 `rule-{tool}-{class}-{ts}` 里——`abstract` 会被
  摘要任务用 LLM 重写，以它做判重只在下次摘要任务跑之前有效。

### Fixed

- **命令结果里的 ANSI 控制码污染**：PowerShell `Select-String` 等工具给匹配文本加的
  高亮转义序列会随 stdout 回传，结果里出现成片 `\u001b[7m`（看起来像乱码或报错，
  实际 `exit_code: 0`）。前台命令、后台命令输出泵、后台收尾三处出口统一剥离，
  落盘 / 截断 / 返回口径一致。
- **跨池去重失效**：合并检索的跨池去重原用 `dedup_by`（只删相邻），并列分数下排序
  会把同一 URI 的两份隔开——改用集合去重。

### Removed

- `DualLayerRetriever::retrieve_by_namespace`：注入管线切到合并检索后已无生产调用者。

## [1.2.3] - 2026-11-05

### Removed

- **Web 端（`gui-vite`）退役——阶段 1：解除 Rust / CI 耦合**。native（GPUI）已是唯一
  产品前端：MSI 只装 exe、release 链从不构建 `gui-vite`（`release.yml` 头注释原本就这么写）。
  但 `gui-vite` 仍通过五处耦合牵制 Rust 测试与 CI，其中最硬的一处是
  `server/tests/e2e_tests.rs` 用例硬断言 `gui-vite/dist/index.html` 存在（缺产物 panic，
  不是 skip）——CI 因此必须在集成测试前 `npm ci && npm run build`，这正是 v1.0.0 / v1.0.1
  「tag 推了不出包」事故的机制。本次一并解除：
  - `server`：删除静态资源服务与 SPA 回退（`get_static_dir`、`/assets` 的 `ServeDir`、
    `TIANYAN_STATIC_DIR`、`tower-http` 的 `fs` feature）。服务只提供 `/api/v1/**` 与
    `/health`，未知路径由 axum 默认 404 处理。
  - 删除 `test_e2e_spa_subroute_serves_index_html`；保留 `test_e2e_unknown_api_returns_404_json_not_html`
    （API 未知路径仍须 404 JSON，不能被兜成 HTML）。
  - CI（`quality.yml`）：移除 `setup-node` + npm 缓存 + 前端 build / lint / typecheck / vitest 五步。
  - 本地门禁（`scripts/test.ps1`）：移除 `gui-build` / `gui-e2e` 两个层级，以及 lint / unit
    里的前端步骤；层级只剩 `lint | unit | integration | e2e | bench | all`。
  - `gui-vite/` 目录暂留作参考实现（`npm run dev` 手工仍可用，静态服务已删故后端不再托管
    其 `dist`）；目录物理删除与文档全量清理留待阶段 2。

### Added

- **技能可归档（软删除）+ 技能清单接入上下文前缀**：
  - `DELETE /api/v1/skills/{id}`：把 `skill/{id}` 移到 `skill/_archive/{id}`
    （内容与向量点随 `move_entry` 一起迁移，可恢复）。归档路径由
    `system_paths` 排除，故归档后不再出现在列表 / 检索 / 前缀。GUI 技能页详情
    头部新增「归档」按钮，走通用确认框（与删除会话/角色同一套骨架）。
  - **技能 L0 清单进 system 前缀**（`## 可用技能`：id + 一句摘要）。此前技能只有
    `call_skill` 一个入口，而模型在看不到任何清单的情况下无从知道存在哪些技能——
    实测 `call_skill` 零调用。清单是准静态内容（增删以周计、正文更新不改 id），
    会话级固化（`ensure_injectable`）保证同会话内逐字不变，压缩点才刷新，因此
    不会造成 prompt 缓存抖动；L2 正文（平均 2.5 KB/个）仍按需加载。
  - `call_skill` 工具描述同步：把「清单在 system 前缀的可用技能段、直接按 id 调用」
    写进描述，并移除已过时的「planning 为预置技能」表述。

- **定时任务支持「定点 + 错过策略」（ADR-024 之后的第二维）**：此前只有间隔制
  （`now - last_run >= interval`）+ 宕机后立即补跑，导致「收盘后 15:30 复盘」这类任务在
  服务重启时于**盘中**补执行——业务上无效、甚至有害。拆成两个正交维度：
  - **`Schedule`（何时该跑）**：`every{secs}` / `daily{at:"15:30"}` /
    `weekly{weekdays,at}` / `once{at}`。一律按**本地墙钟**计算（ADR-024 反对 cron 的
    理由之一就是 UTC 漂移）；夏令时空档（本地时刻不存在）该次不触发。
  - **`MissedPolicy`（错过了怎么办）**：`skip`（只在准点跑，超出一个扫描 tick 即跳过）/
    `within{grace_secs}`（时刻点后窗口内可补）/ `run_once`（缺省，= 旧行为：立即补跑一次）。
  - **调度游标与执行时间分离**：新增 `last_fire_at`（最近**处理过**的时刻点，跑过或
    判定跳过都推进），与 `last_run_at`（上次执行完成时间）分开——这消除了「服务每晚
    关机、白天开机反复重判同一时刻点」的补跑风暴。
  - `TaskResult::skipped`：业务级跳过（如「今天不是交易日」）单独成态，不再计入失败率。
  - **一次性任务**执行后自动停用；落盘**双写**等价 `interval_secs`，旧版本读新文件
    仍能跑（可回退）。
  - GUI 定时任务页新增「重复方式」（间隔/每天/每周/一次性）与「错过时」
    （错过跳过/立即补跑/窗口内补）两组选择，卡片显示调度描述；
    `schedule_task` 工具新增 `schedule` / `missed` 参数。

### Fixed

- **技能清单只显示 1/4 的技能**：`SkillManager::list_available_skills` 只认
  `is_directory()` 的条目，而现网 57 个技能里 **44 个是文件形态**（`skill/{id}` 直接
  是文档，演化任务后期写的主流形态）——技能面板、演化任务的注册表清单、上下文注入
  全都看不到它们。改为文件/目录两种形态都列，归档与评审记录统一交给
  `system_paths::is_system_path` 排除（顺带修掉 `_archive` 被当成一个技能列出的问题）。
  实测：可见技能 **13 → 57**。

- **图标四角黑边**（任务栏 / 开始菜单 / 托盘 / 安装向导可见）：`assets/icon.ico`、
  `assets/app.ico`、`assets/tray-32.png` 三份资产的**圆角之外**是不透明的纯黑
  `(0,0,0)`、`alpha` 全 255——源头是那张白底 PNG 本身就带着黑角，打包 ICO 时没有抠掉
  alpha。修法不是阈值切割（会留一圈黑晕）：角落区是「白色边缘 ↔ 黑色」的线性混合，
  亮度恰好等于白色覆盖率，故取 `alpha = luminance / 255`、`RGB = 底板白`；用 flood fill
  从四角出发、以亮像素（白色底板）为墙，保证不侵入图标内部的深色内容。ICO 六帧全部
  处理（256px 帧 1995 个角部像素，16px 帧 12 个）。

- **向上滚动时消息列表跳动/发涩（四个叠加原因）**：
  1. `ListState` 的 **overdraw 只有 120px**（gpui 文档明说它用来防「滚动时闪烁/弹跳」），
     而消息项高度方差极大（一行 user 气泡 ↔ 上百行回复）→ 向上滚动不断触发「未测量项
     被测量 → 估算高度被修正 → 按估算反查的滚动锚点失效 → 内容整体位移」。改为 600px。
  2. 「↑ 加载更早」按钮**参与纵向布局**，按 `item_ix == 0` 出现/消失 → 滚到顶那一刻列表
     可用高度少掉约 40px、内容整体位移。改为绝对定位浮层。
  3. `load_older` **重建 `ListState`**（丢掉所有已测量高度）且手写 `scroll_to(offset=0)`
     丢了用户原本的 `offset_in_item`。改 `splice(0..0, added)` 前插（保留测量值 + gpui
     自动保持锚点）。
  4. `on_scroll_wheel` **每个滚轮事件都 `cx.notify()`** 重渲染整列（含 overdraw 内已渲染
     的 markdown 项）→ 滚动发涩。改为只在「浮层该出现/该消失」翻转时重渲染。

## [1.2.2] - 2026-11-04

### Added

- **设置页可以自己选命令执行 Shell，并看到「当前生效」到底是什么**：`[executor].shell` 一直
  只能改 `tianyan.toml`，而 `auto` 探测到的结果只写在启动日志里。实测踩过一次：本机装了
  PowerShell 7，报错里却出现 5.1 的行为，翻日志才排除「auto 选错」（真因是别处裸写了
  `powershell`，与 auto 无关）——但用户没有任何界面证据可用。
  - **Agent 栏目新增「命令执行」分组**（排在栏目最前）：`[executor].shell`
    （自动 / PowerShell 7+ / PS 5.1 / cmd / bash / sh / 自定义）+ `[executor].shell_program`
    （pwsh 没进 PATH 时填绝对路径）。
  - **栏目顶部新增「命令执行环境（当前生效）」卡片**：Shell 身份、可执行绝对路径、参数模板，
    每行可复制、可刷新。数据源是新接口 `GET /api/v1/config/executor`，它返回的是**服务进程里
    已安装的 spec**（`shell::current()`），不是前端按配置值二次推算——配置写 `auto` 时两者本就
    不同，而用户要的正是「实际在跑什么」。
  - 保存后卡片立刻刷新（服务端 resolve + install 是热生效，不需要重启应用）。
  - 自动化：`/state` 增加 `executor_shell`（configured / kind / executable / args），
    「切换真的生效了」不再只能靠截图判断；设置页「切栏目 + 懒加载」抽成
    `enter_settings_tab`，界面点击与 `/act settings_tab` 走同一条路径（此前两处各写一份 match）。

### Fixed

- **流式输出把用户上滚的位置又拉回底部（「想翻历史却被拽回」）**：跟随判据三代都不可靠，
  根因逐代记录（别再退回去）：
  1. `is_scrolled_to_end()`：依赖 `last_layout_bounds` + `has_unknown_height`，虚拟列表在
     中部/顶部或窗口隐藏（无布局）时返回 `None` —— 当成「在底部」，于是**永远跟随**；
  2. `is_scrolled_to_end()` + `logical_scroll_top().item_ix` 兜底：`item_ix` 只表示「视口
     顶部是哪一项」，而**流式输出会把最后一条撑得很长** —— 用户在同一条**内部**向上滚，
     `item_ix` 仍是最后一条，`top + 1 >= len` 照旧成立 ⇒ 每个 delta 又把他拉回底部
     （用户 2026-11-02 复报）；
  3. `FollowMode::Tail` + `is_following_tail()`：状态机本身没问题（`scroll_by` 向上即
     `stop_following`），但它的**恢复**判据 `scroll_offset + available_height >= total_height`
     里的 `total_height` 来自 `summary().height`（含未测量项时偏小）⇒ 用户刚上滚就被判
     「已回到尾部」并 `start_following()`（实测：`scroll_to(0)` 后 `item_ix` 立刻回到末尾）。
  现在：消息列表构造时注册**滚动监听**（`ListState::set_scroll_handler`），用布局算出的
  `visible_range.end < count` 维护一个显式标志 `msg_scrolled_up` —— 可见范围覆盖到最后一项
  才算「在尾部」；追加内容与流式增量只在标志为「未上滚」时滚到底。切回会话恢复视线时
  按锚点位置显式置位（程序滚动不触发监听）。
  隔离实测：流式中上滚后 `item=0 / following=false` 保持不变，而末条从 0 行长到 299 行；
  滚回底部后 `following=true`，再发消息自动贴底。

- **模型在回复正文里罗列待办，面板却不更新（两份清单打架）**：长回合里模型开始在**回答
  正文**用 markdown 列表复述待办，`todo` 工具一次都没调。根因是**注入格式被当成回答模板**：
  每轮注入上下文的「当前待办」本身就是一份 `- [ ]` 列表（`render_todos_summary`），却没有
  任何地方说「这是数据、更新要走工具」。三处补上：
  - 注入段标题改为「## 当前待办（**系统注入** · N 项，进行中 M）」，尾行加「更新这份清单
    只能调 todo 工具（**不要在回复正文里罗列待办**）」；
  - `todo` 工具描述新增【禁止】条（同时压缩原有措辞，控制在 300 字内）；
  - `default_soul.md`：计划只写进 `todo` 工具，正文罗列会让用户看到两份不一致的清单。

- **切 shell 后「模型看到的平台事实」滞后一次重建**：`persist_and_reload` 里
  `shell::install(spec)` 原本排在 `update_config`（重建 Agent）**之后**。Agent 重建时
  `register_builtin_tools` 会读 `shell::current_hint()` 生成 `execute_command` 描述 ——
  于是新 Agent 拿到的是**上一个** shell 的平台事实。实测：`auto → powershell` 保存后
  `/api/v1/config/executor` 已是 5.1，而 `/api/v1/tools` 里那句描述仍是「PowerShell 7+」，
  要等下一次重建才纠正（表现为「我明明切了 5.1，模型还在用 7 的语法规则」）。
  修法：install 提到 `update_config` 之前，但仍排在 `persist_config` **之后**（写盘失败时
  不该已经换掉全局执行底层）。验证：`powershell` → `tools=powershell(5.1)` 立即生效；
  改回 `auto` → `tools=pwsh(7+)` 立即生效。

- **e2e 分页断言落后于 `base` 语义**：`test_e2e_messages_default_is_latest_page` 仍在断言
  「无参返回 ≤50 条」并用旧参数名 `limit`，与 1.2.1 定稿的「`base` 只是基准量、页首无条件
  向前对齐真 user、一页必 ≥ base」矛盾（实测同一场景 52 条，被当成「全量口子回归」）。
  改为断言条数下界 = base + 一次对齐量，参数名同步 `base`。

- **装配顺序断言漂移成假红（`goal` 凭空消失）**：`assembly` 的
  `test_tool_order_is_fs_code_todo_web` 里那份 `expected_head` 数组**既是期望值、
  又是「取前 N 项」的比较窗口**。`view_image` 加进 `plugins/tools-fs`（ADR-050）时数组
  没跟着加，窗口整体错位一格——把第 12 位的 `goal` 挤出了比较范围，报错文案指向
  「工具注册顺序必须是 fs → code → todo/goal」，而实际清单 14 个、`goal` 就在第 12 位
  （真因是断言，不是注册顺序）。修法：数组补 `view_image`，并在注释里写明这份数组同时
  是切片窗口——少一项就整体错位。

- **`powershell.exe - Application Error 0xc0000142` 弹窗（跑测试/构建时偶发）**：这个框不是
  天演弹的，是某个 `powershell.exe` 子进程在**初始化阶段**就崩掉、由 CSRSS 弹的 HardError。
  WER 的 bucket 把签名钉死了：`System.ComponentModel.Win32Exception` @
  `Microsoft.PowerShell.ConsoleControl+<>c.<.cctor>b__106_1` —— **Windows PowerShell 5.1
  的 CLR / 控制台初始化失败**（本机 2026-11-02 有三条 `Critical_powershell.exe_…` 报告，
  时刻与「跑 `core` 的 `executor::command` 测试就弹窗」完全重合）。
  - 触发源：那条测试过去**显式调裸 `powershell`**（解析到 5.1）来造慢命令；更早是
    `waitfor`、再早是 `ping` —— 三种子进程撞的是同一个框。
  - 改法：`executor::command` 的慢命令统一走 `slow_command()`，**用 `pwsh`（7.x）**，
    Unix 仍用 `sleep`。实测改后再跑该模块 21 项测试：**`powershell.exe` 进程数为 0**，
    WER 无新增报告。
  - 配套：子进程退出码属于「自己没起来」类时，工具结果新增 `startup_failure` 字段给人话
    诊断（`executor::command::startup_failure_hint`，覆盖 `0xC0000142` / `0xC000013A` /
    `0xC0000005`）——以前只有一个天文数字退出码，既不可诊断也没有行动建议。
  - 排查手册：`docs/operations/troubleshooting.md` §6（含取 WER 报告 / 事件 bucket 的命令）。

- **错过事件就再也看不到追问卡片（任务凭空停住）**：`ask_user` 的追问此前**只由流式
  `tool_call` 事件**带到前端。事件一旦错过就永远没有卡片，而服务端那一轮一直挂着等
  回答——三条命中路径：① 该会话从没打开过（后台/定时任务里模型追问）；② 断线重连；
  ③ 应用重启。实测复现：先用 API 发消息（界面还没选中该会话），模型调 `ask_user`，
  再选中会话 → 卡片不出现、`/state` 的 `clarification` 为 null，那一轮永久挂起。
  修法：**订阅快照帧带挂起追问**（`clarification` 字段）。快照是「打开 / 切回 / 重连」
  唯一的一次对齐机会，问答复原走这条主通道：
  - core：`UserQuestionService` 的挂起项从「只有回答通道」改成「通道 + **问题原文**」
    （`PendingAsk`），新增 `pending_questions(session_id)`；
  - server：`build_snapshot_payload` 增加 `clarification` 字段，`subscribe_events` 从
    上面那个方法取值；
  - gui-native：`apply_snapshot` 应用它——**不受「流式中不 replace」影响**（流式中打开
    会话正是最需要卡片的场景）；当前会话直接显示、非当前会话写回它自己的 parked 快照；
    `null` 表示服务端已不在等（提交过 / 已取消）→ 卡片清除。
  已验证：同一路径（先发消息、后选中一个从未打开过的会话）现在会在快照到达时打出
  `[事件] 快照带回挂起追问 <sid>：N 个问题` 并渲染出分步 tab 卡片。

- **追问卡片（`ask_user`）改成 vite 版的分步 tab**：native 原先是「所有问题平铺在一张卡里」，
  问题一多就成一片，也没有自定义回答的入口。现在与 `ClarificationBubble` 同构：
  - `[问题 1][问题 2]…[补充信息]` 分步 tab（已答的打 ✓），**点选项自动跳到下一屏**，也能点回任意一屏改；
  - 每屏一个问题 + 选项行（圆形序号）+ **自定义回答编辑框**（每问一个独立编辑框：切屏只换显示哪一个，
    共享一个会把上一题的草稿冲掉——vite 用受控 textarea 数组天然没这问题）；
  - 最后一屏「补充信息」（可选，随 `extra` 一并回给模型）；
  - 全部问题答完才可提交（`还有 N 个问题未回答` → `全部问题已回答`），载荷形态与 vite 完全一致
    （`{answers:[{question,answer}], extra}`）。
  - 自动化端口新增两个动作（都复用真实点击路径，ADR-052）：`pick_clarify_option{index}`
    （点某题某选项 → 写入答案并跳下一屏）、`clarify_tab{tab}`（切屏）；`/state` 增加
    `clarify_tab` / `clarify_extra` / 每题 `custom`。
  - 回归实测（隔离实例 + 内置截图）：点「Rust」→ tab 0→1；再点「不要」→ tab 1→2（补充信息）；
    切回问题 1 显示「✓ 问题 1 ✓ 问题 2」+ Rust 高亮 + `全部问题已回答`，提交按钮转亮。

- **模型主动压缩后一定会续跑（不再看 goal）**：原来「压缩后是否继续」的判据是
  「本会话有 active goal」——实测失败模式很直接：模型写好 `handoff` 压缩完正要接着干，
  系统因为会话里没有 goal **直接不续**（日志 `压缩完成，但没有 active goal → 不自动续跑`），
  用户看到的就是「它自己压了一次，然后就不动了」。现在的判据是**谁发起的压缩**：

  | 谁发起 | 压缩后 |
  |---|---|
  | 模型主动调 `compress_context` | **总是续跑**（它压缩本身就表示「我还要继续」） |
  | 系统自动（轮末兜底、非 force） | **不续跑**（没有模型意图，继续跑只会白烧 token） |

  `Agent` 侧的 `goal_store` / `has_active_goal` 与 builder / server 装配链一并删除
  （没有消费者的字段会让人误以为存在判据）；保险丝（60 次 / 1 小时）不变。系统提示同步：
  「调 `compress_context` 压缩后系统会自动继续你这一轮，不用等用户再发一句」。

### Fixed

- **上下文占用的提示方式重做：轮内按阈值提醒 + `context_status` 实时值，删掉尾部提示**。
  旧做法是在**轮起点**把「已用到自动压缩阈值的 89%」写进尾部提示——两个问题：① 分母是
  阈值（窗口的 60% = 600K），模型转述时丢掉限定词、说成「上下文已用到 89%」，而界面环
  显示 54%（分母 = 窗口 1M），同一份占用两个数（实测 used 536,891），用户直接质疑
  「才 54% 怎么就到 89%」；② 那个数字在轮起点算一次，而占用**几乎全部增长在轮内**
  （多步工具），到下一步就过期；自动压缩又**只在本轮收尾**检查，轮内根本不触发 ——
  模型据此会以为「还有系统兜底」。
  现在：
  - **轮内按阈值提醒**：每步 LLM 返回后用本步实测占用判断，跨过窗口 60% / 80% 时在
    上下文尾部追加**一条 system 提示**（每档每轮最多一次），文案只讲窗口口径与距上限余量
    （「窗口已用 62%（620000 / 1000000），还剩 380000，建议现在压缩——系统只在本轮收尾
    兜底，轮内不会触发」）。两条线取自 `ContextPort::compression_budget`，不硬编码。
  - **`context_status` 给实时占用**：每步把实测值写进共享槽位（纯内存、零 token），
    工具读时覆盖轮起点快照（`ContextReport::effective_used`）——模型自己查到的就是现在。
  - **删除轮起点的尾部提示**与它的配置项 `[agent] low_remaining_remind_ratio`
    （无消费者就会变成误导：它只在轮起点生效，模型却会拿它当实时余量）。
  - 追加提示仍是末尾追加（不动 system 前缀，保前缀缓存），且不落库。

- **压缩日志的「原始大小」标明估算并补上实测**：`上下文压缩完成` 原只打
  `original_tokens`（`TokenEstimator` 按字符 / 结构比推算，插件侧拿不到 tokenizer），
  长会话里与实测能差一倍以上（实测 838,986 估 / 536,891 实），排查时容易被这个数字
  带偏。现在两个都打（`original_tokens_est` / `original_tokens_actual`）。

## [1.2.1] - 2026-11-02

> **本版定位**：把「切走再切回会话」这条最高频路径从「每次重拉一页」改成**本地投影 +
> 事件流代际校验** —— 切回零请求，上滚加载过的更早历史与滚动位置都不再丢；同时修掉
> 这一路上被实测抓出的界面与分页缺陷。产品版本 **1.2.1**（对外 3 段；MSI 内部
> `ProductVersion` 为 `1.2.1.0`）。

### Changed

- **切回会话改用本地投影（不再每次向服务端要一页）**：`open_session` 原先无条件
  重拉一页，于是每次切回都要等一次往返（消息区先闪一下），并把上滚加载过的更早历史与
  滚动位置一起丢掉。现在以**事件流代际**（`stream_epoch`，每连上一次 +1）判断投影可用
  性：同代 + 在线 + 消息非空 → 直接用本地投影（零请求）；跨代（断线重连过，断线期间的
  增量不可恢复）/ 首开 / 被 LRU 挤掉才重新拉取。隔离实例实测（52 条的会话）：切回打印
  `[消息] 切回会话使用本地投影（88 条，零请求）`，上滚加载的 36 条与滚动位置全部保留。
- **订阅快照的窗口边界与分页接口统一**：快照原先按固定行数取最近 100 行，页首落在压缩点
  之后的 assistant/tool 上 —— 打开会话看到的首屏既没有压缩点卡片，又把那一轮从中间切开；
  而同一时刻分页接口从压缩点**之前**的真 user 起，两份窗口相差数条，前端用快照的
  `next_before_seq` 上滚时拼接结果取决于两条不同的边界策略。现在两处共用
  `load_aligned_page`（页首对齐到真 user）。实测同一会话：修订前快照 48 条 / 首条
  `seq=17233`、分页 52 条 / 首条 `seq=17224`；修订后两者均为 52 条，首条与
  `next_before_seq` 完全一致。
- **(API) 分页参数 `limit` → `base`**：`base` 是**基准量**而非上限 —— 页首还要继续向前
  对齐，一页实际条数一定 ≥ base（除链头收束）。页首改为**无条件**向前对齐到真 user
  （窗口头就是 user 也要越过），并对齐查询排除压缩点（ADR-053：压缩点 user 锚定）。

### Fixed

- **点「停止」后多出一轮重复内容**：取消收尾会推一条 `answer("任务已取消")`，前端据此
  新开一步；紧接着到达的 assistant 权威消息盲替换「最后一条」（= 刚开那一行），填成与
  上一步相同的工具卡，且结果栏永久显示 `...`。现在取消推**空 delta**、空 delta 不新开行；
  权威消息按 `id → tool_call id 集合 → 空占位` 三级匹配落点，回填时合并本地已有结果。
- **压缩点卡片与委托卡片不能滚动**：`overflow_y_scrollbar()` 是 `Scrollable` 包装 ——
  尺寸样式复制到外层、原元素仍带 `max_h`，视口与内容同高 → 无溢出，滚轮无效、超出部分
  被裁掉。改为外层定高 + 内层滚动（压缩点 > 800 字才套 320 高，委托行 > 12 条或有展开行
  才套 360 高），短内容保持自然高度。
- **切回会话只剩一张压缩点卡片**：页首对齐取「窗口内最早 user」，而压缩点也是 user 锚定
  （全 system 请求会被上游拒绝）—— 压缩点后没有新消息时窗口里唯一的 user 就是它，
  `skip` 之后整页塌成一条。对齐查询现在排除压缩点。
- **压缩点被插到它之后的消息中间**：压缩点事件可能晚于其后消息到达（切回时的事件重放、
  落库即推与流式交错），原先 append 到末尾 → 看起来像把这一轮劈成两半。新增
  `boundary_insert_pos` 按 `seq` 升序插入（本地未落库占位仍留末尾）。
- **测试会在用户机器上弹窗**：两个命令执行回归测试用 `waitfor /t N` 造慢命令，`waitfor`
  在某些环境触发 `0xc0000142`、被 CSRSS 弹 HardError。改用
  `powershell -NoProfile -Command "Start-Sleep -Seconds N"`。
- **新建会话不能先选工作目录**：左栏有两个按钮（`+` 直接落默认目录、`📁+` 才弹选择器）。
  合并为一个 `+`：直接进目录选择器，默认停在当前会话的目录。

## [1.2.0] - 2026-11-02

> **本版定位**：上下文不再由系统单方面"到点就压"。模型能读到真实占用、能主动压缩并
> 留下交接，压缩完成后按「目标是否完成」自动续跑 —— 长任务跨压缩点连续推进，不再在
> 压缩点处停住。产品版本 **1.2.0**（对外 3 段；MSI 内部 `ProductVersion` 为 `1.2.0.0`）。

### Added

- **上下文自治（ADR-053：模型主动压缩 + 按目标自动续跑）**：模型过去对"还剩多少
  上下文"只能靠猜，压缩触发权也完全在系统手里——于是它常把"上下文紧张"当成"该收工"
  的信号，缩小工作范围；而系统压完又不会继续，长任务在压缩点处停住。
  - 新工具 **`context_status`**（只读）：窗口 / 已用 token（占比）/ 自动压缩阈值 /
    临界阈值 / 距阈值余量 / 距压缩点消息数 / 是否具备压缩条件 + 一句结论，顺带给
    **当前时间**（模型没有内建时钟；放工具返回而非系统提示——后者会让每轮前缀都变，
    直接打掉 DeepSeek 的前缀缓存）。
  - 新工具 **`compress_context(handoff?)`**（写）：登记压缩请求，**调用即收尾本轮**；
    `handoff` 写「接下来做什么 / 已完成什么 / 注意什么」。
  - 轮末由 Agent 真压（`force = true`），压成功且本会话有 **active goal** 才自动唤醒
    继续（用户口径「把任务完成为止」，不设次数预算）；保险丝 60 次 / 1 小时。
  - 续跑走新增的 `TaskWaker::wake_for_continuation`：绕过「无未消费新消息就跳过」的
    过滤——压缩点由系统写入并立刻标记已消费，用"有新消息"当判据会把续跑永远挡在门外。
  - `ContextPort::compression_budget` 暴露窗口 / 阈值（只传形状，内核不认识插件类型）。
  - 系统提示新增「上下文与长任务」：以完成目标为最终判据、别为省 token 缩小工作范围、
    需要多轮先建 `goal`、真紧张就压缩；占用超过阈值 80% 时在**历史消息之后**追加一句
    提示（与待办摘要同位置，不动 system 前缀）。
  - `AgentBuilder::with_goal_store` + server 装配注入（与 `goal` 工具 / REST API 同一实例）。
  - **子代理的轮边界压缩**：子代理走 `run_stream` 直连、不经 `Agent::run_agent_turn`，长委托把工具结果一路堆到撞窗口时上游是**直接 400**。现在轮边界检查占用，越阈值就把前缀换成摘要、尾部保留 6 条（主 agent 不装，行为零变化）。
  - **`handoff` 进摘要 prompt**：交接说明作为对话尾部一条「必须原样保留在摘要里」的 user 消息进压缩请求，压缩后模型据此接着干。
  - **`[agent] low_remaining_remind_ratio`**（默认 0.8）：低余量提醒线做成配置项，`0` = 关闭、`1` = 只在越过阈值后提醒。

### Fixed

- **压缩后的续跑唤醒改到会话锁之外生效**：模型 `compress_context` 之后，续跑唤醒原先
  在轮内发起，而那一轮正持有会话锁 —— `wake_for_continuation` 的 `turn_try_lock` 必然
  失败、被当成「已有 loop 在跑」静默丢弃（debug 级日志，info 级不可见）。症状是
  「压缩点已落库、工具返回 `scheduled`，续跑轮永不出现」（隔离实例实测：等 240 秒零新轮）。
  现在轮内只**登记意图**，由持锁方在释放锁之后 `flush_pending_continuation`（用户轮 /
  唤醒轮 / 续跑轮三处出口全覆盖），事件顺序仍是 idle → running。回归测试按真实过滤语义
  构造（锁感知 waker：拿不到会话锁就不计数），锁内唤醒会直接变红。

## [1.1.1] - 2026-11-01

> **本版定位**：收口三处日常摩擦——日志与 panic 现场默认落盘（不再「一条都没留」）；输入框
> 换成自研编辑器，文件引用与正文**同行**渲染成 chip（vite 形态），IME / 光标 / 拖拽选择 /
> 折行一并修好；输入卡片下方的统计行改成「每步实时 + 会话累计与请求性能同帧下发」，累计数字
> 加滚动动画。产品版本 **1.1.1**（对外 3 段；MSI 内部 `ProductVersion` 仍是 `1.1.1.0`）。

### Added

- **运行时日志默认落盘**：`[logging].file` 未配置时用 `<data_dir>/logs/tianyan.log`
  （`init_logging_with_data_dir` + `default_log_file`）。桌面客户端 release 是 GUI subsystem、
  没有控制台，此前「不配 `file` 就等于一条日志都不留」——出问题只能靠猜。默认值只在**运行时**
  生效、不写回 `tianyan.toml`，数据目录搬迁后日志跟着新目录走。三个启动点（桌面客户端 /
  `tianyan-server` 二进制 / 库 `init()`）统一走这个入口。实测：空数据目录 debug 实例
  11,594 字节、release 实例 1.18 MB 完整启动链。
- **panic 现场与运行时日志同目录**：`panic_hook::install` 改接 `<data_dir>/logs/`（此前恒在
  `%APPDATA%\com.tianyan.app\logs\`——那是系统应用数据根，与配置里的 `storage.data_dir` 无关）。
  排查时只看一个目录。
- **自研行内 chip 输入框**（替换组件 `Textarea`，`composer.rs` + `composer_ui.rs`）：GPUI 的
  `Textarea` 是纯文本控件、没有行内钩子（`set_highlighter` / `TextDecoration` 只在
  `LayoutMode::CodeEditor` 生效），而 vite 那边文件引用是 Lexical 自定义节点。改为自绘：
  - **编辑核心**：`@file:"…"` 标记扫成互不重叠的原子区间；退格/删除整块删、左右跨块、
    光标不进内部；序列化与 Web 逐字一致（`` `@file:"<绝对路径>"` ``）。
  - **绘制与输入**：硬分行 → 行内分段 → 字节二分软换行；`shape_line` 直绘 + chip 取真实
    shaping 宽；光标 / 选区 / IME 下划线自绘；`EntityInputHandler` 接 `window.handle_input`
    与 `ElementInputHandler`（字符与 IME 两条路）。
  - **粘贴分流**：图片 → 附件区缩略图；文件 → 正文行内 chip；其余 → 文本。Ctrl+V 自接管
    （平台 `paste` 通道与 `on_key_down` 共用同一处理，200 ms 去重让两条都命中时不会贴两份）。
- **消息气泡的行内排版（`RichTextBody`）**：flex 换行以 item 为单位，chip 与文字做不了行内
  绕排（表现是 chip 之后强制换行）。改为自绘 Element 复用输入框那份 `layout_rows`：宽度两段式
  ——`request_layout` 先按 608 估行数（多留一行），`prepaint` 按真实 `bounds.width` 重排绘制。
- **统计行每步实时 + 会话累计与请求性能同帧**：后端每一步 LLM 调用结束都发
  `chunk_type=request_perf`（`ttft_ms` / `duration_ms` / `perf_completion_tokens`），本版把
  **会话累计**（`SessionTotals`：未命中 / 命中 / 输出）也放进同一帧，前端不再自己拉
  `/usage/stats`。发送点在 `record_usage_log` **之后**（早于落库查累计会永远少掉当前这一步）。
- **累计数字滚动动画**：`(未命中, 命中, 输出)` 变化时按 260 ms ease-out cubic 插值（16 ms
  一帧），世代号让后到的新值顶掉正在跑的动画；命中率随中间帧一起动。动画只是显示层，权威值
  不变。
- **验收面**：`/state` 新增 `usage.composer_file_refs`（编辑器扫出的行内引用）、
  `usage.session_shown`（滚动中间帧）、`usage.composer_rows`（输入框真实行数）、
  `messages.recent[].ts`；自动化动作新增 `paste_files`（走真实粘贴入口）/ `send_composer` /
  `ime_probe`。`scripts/verify-gui-native.ps1` 全套 **84 项断言全绿**（隔离配置 + 数据副本跑）。

### Fixed

- **压缩点紧贴上一轮与待办卡**：根因不是「间距配小了」，而是压缩点被算成**上一轮的后续步骤**
  —— 它是 `role=user` 锚定的消息，判据只看「上一条非 tool 是不是 assistant」，而压缩点前一条
  通常正是上一轮的 assistant（真实数据核实：seq 15183 assistant → 15184 marker），于是留白
  落到 1 px 那档。判据收进 `msg::same_turn_continuation`（压缩点两头挡），留白另立一档
  `msg_pad_y`：压缩点 16 px / 同轮后续 1 px / 跨轮 14 px。
- **用户气泡长文本不折行被裁**：文件引用行内化时把每行包进 `flex_row`，而 taffy 里 flex 子项
  `min-width` 默认 `auto` → 文本撑到 max-content → `flex_wrap` 永不触发。修：列/行加
  `w_full()`、文本段 `min_w_0()`、纯文本行不走 flex。
- **粘贴文件后光标停在 chip 左侧 + chip 观感差**：绘制层 `caret_position` 对 chip 段恒返回
  左边缘；按 `byte >= piece.byte.end` 区分。chip 改强调色 13% 淡底 + 42% 描边 + 0.82 行高
  垂直居中 + 12 px 文件图标。
- **输入框 IME 组合串被追加而非替换**：`replace_and_mark_text_in_range` 的 range 常为
  `None`，旧实现走 insert。拆 `apply_compose`（替换上次组合串）/ `apply_commit`。实测
  「w→wo→wǒ→我」得 `'我'`、两次得 `'我我'`。
- **粘贴文字无反应**：平台 `paste` 通道没被触发；`on_key_down` 自接管 Ctrl+V，两条路共用
  `handle_paste_item` + 200 ms 去重。
- **光标略长 / 不能拖选 /「思考中」跳位置**：光标改 0.85 行高垂直居中；`on_mouse_down` /
  `on_mouse_move` / `on_mouse_up` 做拖拽选择（锚点钉按下点）；「思考中」的根因是**两处渲染
  切换**（`Below` 在控件行、思考一出现切 `Bubble` 挂气泡内 = 视觉左下角）→ 气泡内一律不画。
- **软换行被静默裁行**：元素高度靠估算 + `ContentMask` = 多出行被裁。修：`prepaint` 回写
  真实行数 / 宽度到 `rows_cache` / `avail_cache`，下帧 `request_layout` 用真实值定高。
- **底部统计行半天不动（跑好几轮才变一次）**：native 端没接 `request_perf` 事件（落进
  `_ => {}`），TTFT / 速度只能等 `turn_state(idle)` 那一次从 `/usage/recent` 回填。接上事件后
  每步刷新；启动恢复走快照帧路径，也补了一次回填（此前 `open_session` 不在链上 → 刚启动底部
  是空的）。
- **「几千 tok/s」是上游成团下发，不是算错**：直连 `ollama.com` 实测 153 条 `data:` 帧聚在
  两个时刻（1217 ms / 1505 ms），天演 provider 层是 `bytes_stream()` 逐块转发的。速度偏大的
  成因在分母（纯生成窗口只有几十毫秒），本版按用户口径**照实显示**（见 Changed）。
- **历史消息时间戳（核实结论：一直有）**：实测 `GET /sessions/{id}/messages` 对最早与最新消息
  都下发 `timestamp`（`101573f` 起由 `StructuredMessage.time.created` 转 RFC3339），前端
  `parse_msg_row` 也解析它；此前注释里「后端恒空 / 历史不显示」的说法是错的，已按代码事实
  更正，并由验收脚本断言（`messages.recent[].ts`）。

### Changed

- **「思考中…」移到输入卡片底部控件行最左**：原先在消息列表下方、紧贴最后一个强视觉块
  （如待办卡）8 px，看起来像卡片的附属行。四个原型截图对比后选定控件行左侧：不占额外高度、
  输入卡片高度恒定不随「忙 / 闲」抖动、消息流末尾保持干净。
- **时间戳只留两端**：用户消息（气泡内，恒显示）+ 该轮最后一条有正文的 assistant；整轮没有
  正文时兜底到该轮最后一条 assistant。判据从「下一条不是 assistant」的**几何位置**改成
  **语义**（`tool` 的 role 也不是 assistant，旧判据会把中间步误判成轮末）。
- **文件引用从「附件区 chip」改为「正文行内 chip」**：`Ctrl+V` 改走编辑器后，附件区那份
  `composer_files` 只剩自动化在写，界面却只显示编辑器里的 chip —— 两条路径各存一份引用。
  本版收干：删除 `ClientApp.composer_files` / `SessionSnapshot.composer_files` 及
  park/restore/clear，`attach_files` 直接写 `ComposerState::insert_file_ref`，`send_text`
  不再展开（正文里本来就是那份标记）；`/state` 的 `usage.composer_files` →
  `usage.composer_file_refs`。
- **生成速度不设窗口下限**：一度按 200 ms 下限把成团下发的样本挡成空档，用户口径是
  「不管多少，都正常显示」—— 一个偏大的数字，好过这一栏突然消失。现在只排除「无输出 /
  窗口非正」。native 与 vite 同口径。
- **`usage_logs` 补 `idx_usage_logs_session(session_id, ts)`**：会话统计一直按 session 过滤，
  却只有 `ts` 与 `(provider, model)` 两条索引；每步刷新之后，缺索引就是每步一次全表扫。

### Removed

- **输入框只保留 Ctrl+V 一条粘贴通道**：移除「插入图片」「插入文件（`@` 引用）」「从剪贴板
  粘贴」三个按钮及其界面。同一能力开三个入口只会让人猜「该点哪个」；粘贴通道已覆盖两种载荷。
  `/state` 的 `stream_pending` 值随之由 `below` 改为 `composer`。
- **附件区文件 chip（`composer_files`）**：见 Changed「文件引用从附件区改为行内」。

## [1.1.0] - 2026-10-31

> **本版定位**：主发布渠道从 tauri 壳换成 GPUI 原生客户端（`gui-native`）——发布物是
> **单个 exe**（进程内一半 GPUI 界面、一半内嵌 Axum server）+ 一个 MSI。11 个一级入口、
> 设置页 14 个二级栏目、系统通知 / 托盘 / 全局快捷键在本版补齐；同场景进程内存 **116.8 MB**。

### Added
- **GPUI 原生客户端（`gui-native`）成为主发布渠道**：从独立 workspace 的可行性验证（`36ed91c`）到接上内核、起内嵌 server、渲染真实会话列表（`a771a05`，实测自动选到 3002 端口——3000/3001 被占则递增——拉到并渲染 49 条真实会话）。内嵌 server 走 `tianyan_assembly::full()`，与 `app` 同一份装配清单、不另写副本；端口只做**避让**（占用即递增），不做固定绑定。
- **11 个一级入口全部落地（页面覆盖 11 / 11）**：会话 / 文件 / 技能 / 子智能体 / 工具 / 知识 / 记忆 / 审批 / 定时任务 / 洞察 / 设置。七个原本是「暂未实现」的占位页（工具 / 技能 / 定时任务 / 记忆 / 洞察 / 审批 / 知识）按 Web 版的信息密度逐页补齐、`render_placeholder` 随之删除；文件页从只读目录树 + 文件内容做起，再补 diff 审计（逐文件 `+N −M`、文件列表自带滚动容器）与目录选择器（替代手输路径）。工具页右侧只读 JSON Schema（工具是给模型调的，人只读 schema、不做表单）；知识页三 tab——浏览 / 导入（**内嵌文件浏览器**，不依赖 OS 模态框，因此可自动化）/ 搜索；另补会话 Tab 条（浏览器式，上限 8 个）、输入卡片底部统计行（未命中 / 缓存命中 / 输出 / 命中率 / TTFT / tok/s）、压缩点改成可展开的摘要卡片（默认收起）、外观三套色板（羊皮纸 / 石墨灰 / 午夜蓝）。
- **设置页 14 个二级栏目全部可用（无「暂未实现」）**：先建栏目骨架（id / 顺序 / 文案 / 图标与 Web 版 `TABS` 逐项一致），再补内容——字段引擎把 **52 个字段**声明成数据（`FIELDS` 表：开关 / 分段枚举 / 数字 / 单行 / 多行 / 只读六种控件，逐字段带说明与「需重启」徽标），其余走自带接口（模型服务：provider 编辑 + 测连、模型切换；人设编辑：全文编辑 + 填入默认；MCP：列表 + 启停 + 测试连接 + 增删）与只读展示（用量统计 / 连接 / 关于 / 外观）。保存语义比 Web 版更保守：`PUT /config` 是整份替换，所以先 `GET` 最新配置、只覆盖**真正改动过**的字段、再整份提交，把「读-改-写」窗口压到一次往返，不冲掉期间别处刚改的值；顶部状态行给「已修改 N 项」与保存后「其中 M 项需重启客户端生效」。
- **事件订阅补齐「断线自愈」整套机制**：症状是「会话输出完了，界面停在中间某个阶段不动（按钮已回到发送、正文缺最后一段），重启应用才正常」。根因链是事件走 `broadcast`（有界）→ SSE handler 再转 `mpsc`（有界），UI 一慢链条末端满 → `Lagged` → 旧事件被挤出；被挤掉的若正好是收尾的权威 `message`（全文），而 `turn_state(idle)` 侥幸留下，就固化成上面那个状态。补齐六条：服务端心跳 **15s**、客户端 **50s 无任何字节判半死主动重连**（`reqwest` 的 `bytes_stream()` 默认没有读超时，必须自己包 `timeout`）、指数退避 1s→2s→…→**30s**（连上即重置）、重连后**整集重放订阅**（`force=true` 绕过 resident 幂等）、订阅端点推**快照**并按「replace + 分页游标 + 轮状态权威值」应用（流式中跳过）、连接状态可见（`/state` 的 `session.events.connected` + 消息列上方横幅）。
- **消息改成 per-session 存储**：此前 `ClientApp.messages` 只有「当前会话」一份，事件处理里有 `if sid != current { return }` —— 切走期间的流式增量**直接丢**，切回只能整页重拉，于是带来三件用户报过的事：上滚加载过的更早历史被 50 条截断、滚动位置被钉在旧处、未落库的 assistant 占位被删掉而权威 `message` 再也无处落地。改为每个订阅过的会话各存一份（`parked` 快照），切回只是把对应会话重新渲染、不重拉；per-session 视图状态整组 park / restore，不再「漏一个补一个」。
- **虚拟列表元素数与消息条数脱钩（「输出完又丢数据」的根因）**：用户报「明明输出完了，页面又丢数据；新输入一条消息之后就恢复正常」。`gpui_list` 的元素数只在构造 / `reset` / `splice` 时确定，**不是每帧读 `messages.len()`**：切回时恢复的 `ListState` 带的是 park 那一刻的条数，而切走期间一直在往那份 `messages` 追加 → 条数涨了、`item_count` 没涨 → 后续 `remeasure_items` 作用在越界索引上，新内容在数据里、界面上渲染不出来。两条漏同步的路径都补上。实测 5 万条稳态只渲染 **40 项**，滚动 3000+ 行内存 131–139 MB 不涨。
- **`@` 文件引用**：弹窗选文件 → 光标处插入行内 code，序列化口径与 Web 版**逐字一致**（`` `@file:"<绝对路径>"` ``）：模型拿到的是连贯句子里的行内 code、路径直白可用，消息区渲染无需特殊处理。复用知识导入那份文件弹窗（上级目录 / 名称过滤 / 隐藏项开关 / 大小格式化），只在用途上分叉，不另写一个。
- **图片：渲染、放大与粘贴**：`/messages` 的 `images`（data URL）此前被前端整个丢弃 —— 补上 `decode_data_url` → `Image::from_bytes` → `img(...)`（不落盘：GPUI 的 `Image` 直接吃编码字节），非法 / 不支持的 data URL 退化为不渲染、不影响文字气泡；点击图片 → 全屏半透明遮罩 + 居中大图（小图按原始尺寸不拉伸）、点遮罩任意处关闭。粘贴侧走剪贴板原始字节（单张 8 MB 上限），而 Windows 截图给的是 **BMP**（`CF_DIB`）而后端 data URL 白名单只有 PNG/JPEG/WebP/GIF（会 400 报「不支持的图片格式」）→ 本地解码后重编码 PNG。
- **内建截图（`--features screenshot`）**：`render_to_image` 拿的是**渲染输出**而不是屏幕像素，因此不受 DPI 缩放影响（进程外 `CopyFromScreen` 在 150% 缩放下只抓到窗口左上角那块，症状极像「右下角元素没渲染」，曾据此误判布局失效、白查数轮）。评估结论也修正了：`cargo check --features screenshot` 在 Windows 上**直接通过**（42s），新增依赖只有 gpui 的测试支撑（`proptest` 等），**没有** wayland/x11（那些是 Linux 平台的 cfg）。边界写清：它取的是「最近一次绘制的帧」——窗口被完全遮挡时 GPUI 跳过重绘会截到旧帧（截图前先提前台），`show=false` 从未显示的窗口截出 1×1，所以「隐藏窗口跑断言」与「可见窗口核视觉」必须分开跑。
- **内建 GUI 自动化端口（ADR-052）**：界面自己提供 `GET /state`（状态快照）与 `POST /act`（20+ 语义动作：导航 / 对话 / 选择器 / 文件页 / 任务 / 审批 / 角色），agent 直接读断言、直接触发动作，**锁屏也能跑**（不依赖窗口可见）。以前只能看图才能确认的东西现在是字段：消息正文头、左栏分组折叠剩几条、目录选择器在第几层、diff 每文件增删行数、子代理活动流拉到几条。`/act` 返回动作**之后**的状态，`settle_ms` 表达「等异步数据落地」；主线程独占 + mpsc 指令队列，不用 `AsyncApp::update` 的 park 机制做跨线程借用。默认不开（设了 `TIANYAN_GUI_AUTOMATION_PORT` 才监听）、只绑 `127.0.0.1`、`state` 不含 `api_key`、不碰 VFS。它的价值当场被验证：`switch_tab` 只赋 view，而「首次进入才补拉」内联在侧栏 `on_click` 闭包里 → 自动化走得通、人点不出来（文件页树一直是空的），这是 ADR-052 D8 那条「自动化路径与真实点击路径分叉」的第一次实证。
- **系统集成：系统通知 / 系统托盘 / 全局快捷键**：三个能力都不在 GPUI 的 API 里，共同做法是**独立线程 + 自己的 Win32 消息循环**（GPUI 独占主线程循环且不暴露 hook），主线程只执行动作。通知走 core 已有的 `NotificationSink` 抽象（后台任务完成 / 失败、主动提醒、审批挂起，注册即刻生效、不需要逐个事件挂接），并注册 `AppUserModelID` —— 不注册也能弹，但归属名退回「Windows PowerShell」，比不弹更糟。托盘用 `EnumWindows` 找主窗口且**必须缓存 `HWND`**：窗口一被 `SW_HIDE`，`IsWindowVisible` 恒 false，「隐藏之后再显示」会永久失效且毫无报错。于是「关闭」= 藏到托盘、真退出走托盘右键菜单。全局快捷键 `Ctrl+Alt+T` 切换主窗口显隐，热键线程 `GetMessageW` 阻塞等待（空闲零 CPU），可用 `TIANYAN_GUI_HOTKEY` 覆盖。
- **桌面端单 server 发现与复用（ADR-051，新增 `desktop/` crate）**：修的是实测撞出来的问题——端口探测只能避免端口冲突，**不能避免数据目录双写**：桌面版占 3000、native 顺延 3001，两个内嵌 server 同时写同一个数据目录（定时任务各跑一遍 + SQLite 并发写），而原有的「单实例」判定只探 3000，于是判定「无实例」再起第二个。修法：`/health` 增 `service` / `data_dir` / `pid` 暴露身份；`discover_existing` 快路径先探首选端口，未命中再**并发**扫 `preferred+1..=preferred+100`，每端口先 TCP 预探（150ms）再校验身份（「端口上是别的服务」「是天演但数据目录不同」都只跳过 + 告警）；`ensure_server` 命中即 `reused=true`（本进程不启 server，退出时也不该关它），未命中才绑定 → 装配 → 启动 → 等就绪（就绪失败把刚 spawn 的 server abort 掉，否则留下一个「在跑但没人用」的 server 卡住优雅关停）。性能是被测试顺带抓出来的：串行扫 101 个端口首次 **51.37 s**（Windows 上这些端口是 DROP 不是 RST，每个吃满 500ms 超时，等于「用户每次白等 50 秒」），三处修复后 **0.50 s（102×）**，并加测试钉住「扫 101 个端口 < 5 秒」。实测两个实例：P2 日志「复用本机已有 server（端口 3002），本进程未启动 server」，且**没有**任何「注册任务 / 任务调度器 / MCP 预热」行 —— 定时任务确实只跑一遍；两者都能拿到 49 条会话、订阅同一事件流。
- **产品级 MSI 打包 + 发布链 + 版本一致性门禁**：exe 嵌入图标（GPUI 的窗口/任务栏图标取自 exe 资源，代码里没设，不嵌就是白板）、perUser 装到 `%LOCALAPPDATA%\Programs\Tianyan`、开始菜单快捷方式、`MajorUpgrade`。实测 MSI **61 MB**、`msiexec /i /qn` 静默安装 **2.8 秒、无 UAC**、装好的客户端自起 server 并读到同一数据目录、`release` 版跑 77 项断言全绿。版本单源化：以根 `Cargo.toml` 的 `[workspace.package] version` 一处为准 —— 此前主 workspace 停在 1.0.1 而 native 已到 1.1.0，同一个产品两个号（`/health` 报 1.0.1、「关于」页显示 1.1.0），根因是旧模型「`tauri.conf.json` 是唯一权威」；`build-msi.ps1` 从 `Cargo.toml` 读版本补成 4 段注入 wxs、产物名同源，`check-version.ps1` 接进 `lint`（反向实测：临时改成 1.2.3 → FAIL + exit 1）。ARP 的版本列取 `DisplayVersion` 并显式设为 **1.1.0**（`ProductVersion` 仍是 `1.1.0.0`，那是 MSI 内部字段、规范要求 4 段）。快捷方式从 advertised 改常规（advertised 是白板图标的真凶）。`gui-native` 的 `fmt` / `clippy` 也纳入统一门禁，`release.yml` 的 `rust-cache` 显式声明两个 workspace 的 target 并写 `save-if: true`（tag 推送既非默认分支也非 PR，该 action 默认不保存缓存）；另加 `workflow_dispatch`（手动触发只跑构建链、不发布）与 tag ↔ 产品版本校验（本地模拟正反两向：v1.1.0 通过、v1.2.0 exit 1）。

### Changed
- **数据目录改为只读，搬迁是唯一写入通道（ADR-023 §4）**：字段行右侧「搬迁…」→ 目录选择器 → 确认框（**选中 ≠ 生效**），后端 `POST /config/migrate-data-dir` 只写请求文件并触发服务关停，真正「复制 → 校验 → 改配置 → 删源」在服务停掉之后做（SQLite / LanceDB 的文件锁那时才释放）；原生端在**下一次启动**、起 server 之前执行，所以 UI 明说「需关闭并重新打开客户端」。原先那是一张常驻卡片（当前目录 + 手输路径 + 按钮），删掉整块与三个状态字段，结果反馈改用统一 notice。
- **向量索引两个字段保留可编辑，但保存前二次确认**：换 `collection_name` = 换一套空索引（检索立刻全空）；改 `vector_dimension` = 表重建 + **全量重新嵌入**（几分钟 + 嵌入费用）。不锁死（换嵌入模型时维度必须跟着改，是合法动作），改为保存前弹确认并点名要改哪几项，确认后才落盘。
- **记忆详情改 markdown 渲染**：记忆是以 markdown 存进 VFS 的（`# 记忆: xxx` + `- **类别**: fact` + `## 内容`），而 L0 / L1 / L2 三段按纯文本渲染 → 满屏 `#`、`**`、`- `。改用与消息正文同一个 `TextView::markdown`，L2 折叠展开一起改。限制：该组件**不继承父级 `text_color`**（用组件主题 foreground），只适用于普通/次级背景 —— 消息里的用户气泡是深棕底，那里不能用。
- **输入框改用组件 `auto_grow`，不再估算行数**：手写的估算按「一行 58 个半角字符」推算行数，而 896px 卡片按 14px 字号真实能放约 50 个汉字（≈100 半角单位）—— 估算比真实宽度保守一半，于是光标走到半行就被判成两行、框提前变高。改用 `TextareaState::auto_grow(1, 8)` 让组件按**真实字形宽度**测量行数，去掉显式 `h(px(...))`（显式高度会盖掉 auto_grow），只留 `min_h(44px)` 当下限兜底；`composer_height` 整个删除，`/state` 里那个字段随之移除（数值来源已不存在，留着会误导）。
- **时间戳挂到轮末，轮内只报工具耗时**：轮首往往是正文消息，滚到中段（思考 / 工具循环）就完全看不到时间，观感等同「没有时间」；而每步都打又让一轮多步看起来像几条独立回复（用户实测报过）。按「轮边界 = 上一轮结束时刻 + 下一轮用户消息时刻」来放：轮内各步**不打**消息时刻、只保留工具耗时（卡片右侧 `169ms` / `13.18s`），**轮末**那一步打 11px 灰字时间戳（判据 `is_round_end` = 下一条不是 assistant），下一轮的用户消息本身带时间。于是无论从哪一头看都能定位轮次，轮内不会出现「同一轮几个不同时刻」的错觉。
- **知识列表显示 L0 摘录，不再是一屏哈希**：条目名是摄入时算出的内容 sha256，而给人看的 L0 摘要就在旁边没人用。`GET /knowledge/entries` 增加 `abstract_excerpt`（合并空白 + 按**字符**限长 200，不会切出半个 UTF-8；无摘录时字段省略），数据取自同一次 `vfs.list` 已读出的 `ContextEntry`，**零额外 IO**；UI 有摘录即以它为标题，哈希退成右侧 `c45badca…  L0 L1 L2` 短标记。原始文件名暂不可得：`original_name` 只进了向量 payload，`vfs_entries` 表没有该列（存量条目也补不回）。

### Removed
- **tauri 壳退役：冻结 → 移出 workspace**：根 `Cargo.toml` 的 members 注释掉 `"tauri"`，`cargo --workspace` 不再编它（`Cargo.lock` 随之删掉整棵依赖树，−3628 行）；`quality.yml` 撤掉两处 `--exclude tianyan-tauri`，**一并修掉「包集合不一致」隐患**——此前 clippy / test 带 exclude、本地 `lint` 不带，三种集合会让编译指纹互相作废；`scripts/build.ps1` 改为进入即 `exit 1` + 指路（它构建 tauri，而 tauri 移出 workspace 后 `version.workspace = true` 无法解析，跑到 `cargo tauri build` 必然失败，不该让人白等十几分钟）；`AGENTS.md` 4 处会误导的表述与 `release-msi.md` §2 同步改正（ADR 正文按纪律不改，只加后续状态注记）。
- **发布链从 `cargo tauri build` 切到 native MSI**：新链是 checkout → rust-cache → protoc → 装 WiX v6 → tag ↔ 版本校验 → `build-msi.ps1`（构建 + 打包）→ `SHA256SUMS.txt` → 上传。两处有意不再产：**不再产 `latest.json`**（那是 tauri updater 的清单、带 `.sig` 签名；native 无自动更新，塞一个无签名的清单只会让残留的 tauri 客户端拿到「格式对但签名缺失」的更新而报错），改产 `SHA256SUMS.txt` 供安装前校验；**不再构建 gui-vite**（native 是纯 Rust 前端，MSI 只装 exe）。同时去掉对 `TAURI_SIGNING_*` secrets 的依赖。
- **`tauri/` 目录整体删除**：含两个 3035 行的 `gen/schemas` ACL 清单、全套 `icons`（含 android mipmap）、`capabilities`、`build.rs`、`tauri.conf.json`——它已冻结、已移出 members、图标与打包早已解耦，留着只会让人以为还有两条发布路线；同时删掉 IDE 工作空间数据 `.trae/`（被 `.gitignore` 忽略，非权威文档来源）。
- **图标改由 `gui-native/assets/icon.ico` 自持**：`build.rs` 与 `installer/tianyan.wxs`（ARPPRODUCTICON）原先都指向 `tauri/icons/icon.ico`——tauri 目录删掉那天 exe 会**静默变白板图标**（`build.rs` 找不到图标只 `cargo:warning` 后 return），MSI 会**直接打包失败**（`<Icon SourceFile>` 缺失是硬错误）。改为复制到 gui-native 并同步两处引用（79,304 字节，哈希与原件一致）。
- **`gui-vite` 降为对照前端，不随包发布**：React + TypeScript 的那套保留在仓库里当**行为对齐依据**（同一套 HTTP / SSE 协议，逐项对齐的依据写在原生端文档里），但 MSI 只装 exe，安装包里没有它的产物。

### Fixed
- **知识检索按命名空间恒空（`search(_, _, Some(ns))` 永远返回 0 条）**：`namespace` 过滤此前在「取回 top_k **之后**」用内存 `retain` 做，而每列 ANN 只取 top_k 行 —— 全局 top_k 被技能 / 记忆 / agent 这些数量大的命名空间占满时，过滤后一条不剩。实测：知识库 20 条**全部**有 L0/L1 向量，`GET /knowledge/search?q=tianyan|GPUI|记忆` 三个 query 全是 `total=0`，而同一 query（「D93 三腿组合 A股策略 超额 CAGR」）**不加过滤**能命中 7 条 knowledge。修法：过滤下推到 DB 层 `only_if("namespace = '…'")`（`QueryRequest.prefilter` 默认 true，即先过滤再 ANN），单列 `search` 与 RRF 融合 `search_fused` 两条路径都改；内存 `retain` 保留作兜底。**影响面不止知识页**：`policy-context` 的注入检索（`retriever.rs:150` 同样传 namespace）此前等于「按命名空间检索必空」，知识/记忆进不了对话上下文。回归测试两个新用例（12 条 memory 占满 top-5 + 1 条 knowledge 相似度更低 → 仍须命中；临时移除 `only_if` 时这两个用例 FAIL，恢复后 18 passed）。
- **相似度算出负数（`-0.047` / `-0.133`）**：LanceDB 默认距离是 `L2`（平方欧氏），而 `batch_to_results` 一律 `score = 1 - _distance` —— 未归一化的嵌入向量下毫无意义；即使归一化，`L2² = 2 - 2cos` ⇒ `score = 2cos - 1`（正交向量算出 -1，余弦 0.48 被压成 -0.05）。修法：两处检索显式 `.distance_type(DistanceType::Cosine)` ⇒ `_distance = 1 - cos`、`score = cos ∈ [-1, 1]`，与向量是否归一化无关。实测同一条目同一 query **-0.047 → 0.476**。**顺带修好一处被误诊的退化**：`ContentLoadStrategy` 的 `score > 0.6` 决定是否加载 L1 概览，那条阈值是按**余弦**标定的（它自己的测试注释就写着「阈值按余弦相似度标定（0.6），导致所有结果永远停留在 Abstract」），底层给 `2cos-1` ⇒ 0.6 实际对应余弦 0.2 ⇒ **注入永远只取 L0**。契约已写进 ADR-001「对子系统的约束」。
- **知识搜索结果是空壳（只有 id 与分数）**：`KnowledgeService::search` 把 `content` / `source` 留空、`metadata.title` 填 `None`，注释写「内容由前端按需调用 `/entries/read` 加载」—— 但两个前端都没实现那一步，于是搜索结果是一排正文全空的卡片。修法：服务端一次带回（`title` = 条目 L0 摘要、`content` = L2 开头 300 字、`source` = 父目录路径 `knowledge/projects`），DTO 层把 `score` 钳到 `0..1`（向量层原始分数不动，注入链路另有阈值语义）。三个新单测锁 `parent_path_of` 的目录/根级两种形态与预览预算。
- **配置接口能直接改数据目录（会「丢数据」）**：`PUT /api/v1/config` 接受任意 `storage.data_dir`，改完下一次启动就在一个空目录里跑 —— 旧库还在原处，服务却看不到它。修法：`ConfigService::update_config` 以运行时值为准**丢弃请求里的该字段**并记 `warn!`（不返回 400：客户端是整份 PUT，报错会让「保存任意字段」连带失败）。实测直接 `PUT` 改成 `C:\should-be-ignored` → 重读仍是原值。契约见 ADR-023 §4。
- **GPUI 客户端（`gui-native`）第二批：四页空白 / 设置页字段全空 / 数据目录可编辑**——
  ① 工具 / 技能 / 知识 / 记忆四页点进去全空：后端不空（14 / 57 / 115 / 20 条），是左栏
  `on_click` 自己写了一份精简判断、只给 `Roles`/`Workspace` 补拉，其余七个页面从未触发加载；
  而自动化 `/act` 走 `switch_view`（会加载）⇒「自动化验得出来、人点不出来」（ADR-052 D8 的
  分叉）。修法：切页一律走 `switch_view`，加载口径收进 `load_view_data`。
  ② 设置页文本字段显示 placeholder（`%LOCALAPPDATA%\tianyan`，而配置是 `D:\tianyan`）：
  ReadOnly 字段直接读配置、文本字段读**编辑器**，而编辑器从未回填 —— 且回填失败也置
  `settings_backfilled = true`（窗口句柄未就绪时静默失败），一次性失败被固化成永久状态。
  ③ 数据目录改为只读 + 搬迁成为唯一入口（字段行「搬迁…」→ 目录选择器 → 确认框）；向量索引
  两个字段（集合名 / 维度）保留可编辑但**保存前二次确认**；记忆详情 L0/L1/L2 改 markdown 渲染。
  回填失败的三个叠加原因：① 只有点二级栏目才懒加载 + 回填；② 判据用 `raw_config.is_none()`，
  而 `load_models` 也会顺手设它 ⇒ 以为「不是首次」跳过；③ 回填失败也置
  `settings_backfilled = true`。修法：进设置页就保证加载 + 回填，判据改
  `!settings_backfilled && settings_dirty.is_empty()`，`handle.update` 成功才置位。
  **断言口径本身也要修**：`/state` 的字段 `value` 走 `field_edit_value`（未回填时回落配置值，
  看上去永远正确），得先补 `settings_fields.backfilled` 与每字段 `editor` 才复现得出「界面是空的」。
- **MCP 连接常驻吃满一个 CPU 核**（`rust-mcp-sdk 0.9.0` 内部忙循环）：现象是桌面端一开着就有一个线程接近满载——功能却完全正常（25 个 MCP 工具全部注册可用），因此长期被误当作「UI 渲染开销」。定位靠 GPUI 原生客户端里的 CPU 时间二分（5 秒窗口的进程 CPU 时间）：只跑 GPUI **0.14s** / 建 tokio runtime 不启 server **0.08s** / 完整 server **5.36s** → 落在 server 内部；按装配插槽再二分，`policies()`（去掉 MCP 动态工具 + LanceDB 两个插槽）**6.22s** 反而高于 `full()` 的 **5.45s** → 排除这两块；直接禁用 MCP **0.14s** vs 启用 **5.73s**（40 倍）；单独跑 playwright MCP 子进程也不忙 → 排除子进程自身与「连接失败重试」，锁定 SDK 内部。
  - 修法：**`rust-mcp-sdk` 0.9.0 → 1.1.0**（连带 `rust-mcp-schema` 0.10.3 → 1.0.0、`rust-mcp-transport` 0.9.1 → 1.0.1）。天演自身代码**零改动**——`McpClient` 用到的 stdio / streamable-http 传输、client handler、工具列表在 1.x 保持兼容。验证：`cargo check` 零错误、`cargo test -p tianyan-mcp` **18/18 通过**、同一 5 秒窗口 CPU 从 5.28s → **0.19s（−96.4%）**，且 MCP 仍连接成功（25 个工具）。
  - 用户可感知的变化：应用常开时风扇不再一直转。

## [1.0.1] - 2026-10-24

### Added
- **模型能看本机图片了：新增 `view_image` 工具**（ADR-050）。此前模型只知道「这里有张图」——`read_file` 只读文本（二进制被拦），MCP 截图只落盘，模型看不见内容。现在 `view_image(path)`：读文件 → 按 magic bytes **严格**校验（png/jpeg/gif/bmp/webp，单张 ≤ 5MB，不看扩展名）→ 按内容 sha256 落一份**冻结副本**到 `{data_dir}/session_images/`（同图只存一份、重复调用幂等）→ 返回引用 `{image, sha256, mime, bytes, path}`。**图片随该条工具结果一起发给模型**——模型直接看到像素，不需要任何转述。
  - 关键技术前提：`role: "tool"` 的 `content` 可以是**内容块数组**。对三家真实上游（ollama cloud / opencode go / deepseek 官方）实测 12 个组合（同一张 `HELLO 42` 探针图，图放 user 与图放 tool 各一遍）**全部成功**，tool 路径的回答带具体视觉细节。因此**不做**图片改道到用户消息、**不做**视觉模型转述——直通即可，历史自洽（依据在同一位置，不会出现「结论在历史、依据不在」）。
  - 冻结副本而非直接引用原文件：原图被移动/改名/覆盖后历史回放照常（同一内容永远对应同一份字节），也避免「同一段对话两次请求看到不同的图」。
  - 明确不支持的形态：URL 图片；provider/模型视觉能力探测（模型无视觉能力时的表现是上游 400，错误可见——不引入静默降级）。
  - 代价（诚实记账）：带图的工具结果在历史里**每轮重传**（图片 token 本来就贵）。**不做**「事后剥离旧图」——改历史会让前缀缓存从该处起全部分叉（ADR-048 的教训），要优化只能落在压缩点旁边。
- **粘贴文件给模型：Ctrl+C 一个文件 → 输入框 Ctrl+V → chip 内联在文字中间 + 绝对路径引用**。此前非图片文件只能手工把路径敲进输入框（非位图被图片通道拒绝后，提示语就是「把文件路径发给我」）。现在：chip 是**文字流里的一个节点**（`帮我看下 [📄 架构.docx] 的架构`），可光标定位、Backspace 删除；序列化成行内 `` `@file:"<绝对路径>"` `` 后**由模型自行 `read_file` 读取**——后端 core/server **零改动**（路径就是普通文本）。
  - 输入框为此从 `<textarea>` 换成 **Lexical**（`DecoratorNode` 才能把 React 组件放进文本流）。这是本次最大的工程改动，也是唯一能同时满足「chip 内联」与「中文输入法可靠」的路径：`PlainTextPlugin` → `RichTextPlugin` 时 **Enter / Shift+Enter / IME 三条契约零回归**——`SubmitOnEnterPlugin` 拦在 `COMMAND_PRIORITY_HIGH`，RichText 的默认处理器在 `COMMAND_PRIORITY_EDITOR`（更低），`return true` 即等于已处理，所以**一行没改**。
  - 序列化口径是**行内代码**而不是「末尾追加独立行」：行内 code 是 Markdown 的行内元素，嵌在段落/列表/表格里都不会破坏块结构；路径里的 `*` `_` `[` `\` 在 code span 内全是字面量。**旧格式（独立 `@file:"…"` 行）保留只读兼容**——历史消息的位置信息在数据里就不存在，强行原位反而错位；回退编辑时整行路径会被还原成真 chip，并在下次序列化时升级成行内格式。
  - 通道分工由 **MIME 白名单**决定，**不是**「先问原生有没有路径」：截图（`Win+Shift+S`）和「复制一个 `.png` 文件」在 Web 层同形（都是 `kind:'file'`、MIME 都是 `image/png`），且**两者本来就都该走图片通道**（用户期望是「看到这张图」）。原生路径通道只在**存在非位图文件**时出场（顺带省一次 IPC）。反过来做会把复制的 `.png` 送进路径通道——模型 `read_file` 读二进制，图进不了上下文（这是实现期被用户指出并修正的真实缺陷）。
  - 混合场景（一次复制 png+pdf）统一走路径通道：否则同一条消息里同一张图既有一份 base64 预览、又有一个指向它的 chip，模型侧重复入上下文。
  - 兜底：`CF_HDROP` 来的 `File` 可能是「有 name/size 但读不出字节」的空壳（含 0 字节、`data:...,` 空载荷），此时回退路径通道，而不是弹「图片过大」这种误导提示。**超 4MB 不回退**——太大有明确出路（压缩后再传），转 chip 只会让模型去读一份读不出的二进制。
  - 入口**只有粘贴**（用户裁决）：拖拽与文件选择对话框刻意不做——原生 drop / dialog 只给路径、拿不到字节，做出来必然与粘贴的通道语义分叉（拖 `.png` 出 chip、粘 `.png` 出图）。
  - 片段形如 `@file:"C:\dir\报告.pdf"`（引号界定空格），消息区渲染为只读 chip（`title` 显示完整路径）；`parseAttachmentLines` 整行锚定解析 + 前置 `includes` 快速判定（消息每个文本段、流式每帧都会调用，不能做全量正则扫描）。
  - 代价（诚实记账）：绝对路径**永久落库**，换机器 / 搬目录后历史里的路径失效（模型读时 `not found`，可接受）；会话历史外传会暴露目录结构。
- **`read_file` 明确使用边界**（模型会拿它读 docx 然后对着乱码猜内容）：描述重写为「只支持 UTF-8 文本」+ 列举不支持的二进制类型 + 如实标注编码边界（UTF-16 会被判为二进制、GBK 中文出替换字符）；命中二进制时返回值新增 `format`（magic bytes 识别 `zip`/`pdf`/`ole2`/`image`/`gzip`/`rar`/`7z`/`sqlite`/`pe`/`elf`）与 `hint`（按格式分岔的**可执行**下一步：`image` 直接指向 `view_image`、`zip` 提示解包后读 `word/document.xml`），并明确「不要依据 preview 猜测文件内容」。`preview` 字段与前端 `FileViewer` 的消费方式不变。
- **模型终于知道自己的当前工作目录**：`InjectableContext` 新增 `working_directory`，渲染成系统前缀里的「## 当前环境」段，位置 **soul → 环境 → AGENTS.md → 规则/记忆**（AGENTS.md 里的相对路径需要它先立锚点）。此前模型能读 AGENTS.md 里的 `docs/architecture/decisions/` 却不知道相对谁，只能硬编码绝对路径——而绝对路径随会话永久落库、换机器即失效。措辞引导模型**优先写相对路径**。
- **待办机制重做**（三个实测症状各有根因）：① **调用常报错**——`TodoArgs.operation` 必填且无 default，外加 5 个可选数组字段，改为**单一 `todos` 整表替换**（`[]` 清空、缺省只读），结构上不可能漏必填；② **做着做着就忘了**——待办完全不进上下文，模型只能主动 `todo list`，改为**每轮注入紧凑清单**（`- [•] 进行中` / `- [ ] 待办` / `- [x] 完成`，无 id、描述截断 60 字、尾行硬提醒）；③ **规划质量差**——描述重写（271 字），补上何时用 / 何时不用 / 颗粒度 / 完成即更新，并警告不要为走流程而建清单。
  - 注入位置是缓存红线：待办每轮变，**绝不能进系统前缀段**（ADR-004）。插在「当前轮用户输入之前」，唤醒轮追加末尾——判据必须是「**最后一条**是否 user」而不是「历史里最后一条 user 在哪」（后者会把历史整体后移一位，让该位置之后的 prompt 缓存当场失效）。
  - 代价（诚实记账）：整表替换让条目 id 每轮重生（前端面板 key 全量重挂载、`completed_at` 被覆盖）；`parent_id` 子任务挂靠**放弃**（`replace_many` 本就不支持，现状是「先 create 再 update 挂靠」两步，正是报错来源）；清单每轮占 20~50 token/项。

### Fixed
- **工作目录失效时静默降级到进程 cwd（安全）**：会话绑定的工作目录被删除 / 移走 / 未挂载后（`Session::working_directory` 因 `is_dir()` 为假返回 `None`），Agent 侧回退全局默认、工具侧却回退**服务安装目录**——`apply_patch` / `write_file` / `execute_command` 会落到那里。四层收口：① `ToolContext` 新增 `default_working_directory` 与 Agent 同源（经 `Deref` 对 `ToolRegistry` 可见）；② 连全局默认都没有时，相对路径解析与基准目录**显式返回 `invalid_input`**（不再用进程 cwd）；③ `WorkingDirectory{Bound, BoundInvalid, Default, Unavailable}` 让环境段如实告知（「绑定的目录已不存在，已回退」/「没有可用工作目录」）；④ `execute_command` 无可用工作目录时**拒绝执行**（显式指定 `cwd` 参数不在此限）。`load_injectable` 参数改为 `&WorkingDirectory`，探测根与环境段路径取同一个 `path()`——编译期保证同源，不靠约定。
- **粘贴 SVG 会把整轮对话打挂**：输入框的粘贴/拖拽判定用 `file.type.startsWith('image/')`，`image/svg+xml` 也满足 → SVG 被读成 data URL 当图片发出去，而三家上游**全部 400**（ollama `invalid image input` / deepseek `You have uploaded an unsupported image` / opencode `Upstream request failed`）。修复：图片通道改为**类型白名单**（PNG/JPEG/JPG/WebP/GIF），前端在入口拦下并给可操作提示（截图或导出 PNG；或把文件路径发进来由 `read_file` 读源码），后端 `ChatRequest::validate` 同口径兜底（API 直连也拦得住），`view_image` 侧把 BMP 落盘前转 PNG（模型不认 BMP）。**刻意不做 SVG→PNG 栅格化**：SVG 的语义在结构（节点/分层/连线）里，栅格化后模型只能"识图"猜，更贵更不准——正路是读源码（依据见 ADR-050 §4）。
- **会话待办面板切换会话时旧数据滞留 2-3 秒**（用户实测）：切到别的会话，上一个会话的待办要 2-3 秒才消失；切回来同样要等。**与后端无关**（`/todos?session_id=` + `/goals` 串行实测 2-12ms，首次 158ms 是建连），延迟是三处前端逻辑叠加：
  - `usePolling` 的 effect 依赖里**没有「拉取目标」**——`fn` 走 ref 更新（调用方无需稳定身份，组件重渲染不重启轮询），effect 因此看不见 `sessionId` 变化：切会话既不重启轮询也不立即拉，只能等下一个 `setInterval` tick（`POLL_INTERVAL_MS = 3000`）；
  - 面板的 `todos`/`goals` 是**组件本地 state**，切会话不清空 → 旧数据滞留到下一次 tick 被覆盖；
  - 没有按会话缓存 → 切回来必须重走「等 tick + 等请求」。
  修复：`usePolling` 增加 `resetKeys`（键变化即清旧计时器 + **立即执行一次**；数组按内容比较，调用方每次渲染传新数组不会误重启）；新增 `lib/session-todo-cache.ts` 会话快照缓存（stale-while-revalidate，上限 50 会话 LRU 淘汰）；面板视图改为「会话键 + 数据」，切会话**在渲染期同步换**（不走 effect——否则会先 paint 一帧上个会话的待办，正是要修的症状），请求返回用 `sessionId` 做**竞态守卫**（迟到响应只写缓存、不覆盖当前会话视图）。效果：切换 **0ms**（缓存命中）/ **~20ms**（首次，等于一次往返），切回 **0ms**。
- **智能体推进待办时面板最多滞后 3 秒**：`todo`/`goal` 工具改完待办，面板要等下一个轮询 tick 才更新。`chat-slice` 新增 `todosRevision`（`todo`/`goal` 工具结果落库时递增），面板以它为 resetKey → 工具一改待办面板**立即重取**（~20ms），不必等 tick。**未动后端一行**（ADR-028 的事件推送是尽力而为、有界通道会丢，所以不新增推送事件——那样轮询兜底仍删不掉，收益与成本不匹配）。
- **顺带修正一处误判**：`AgentTasksPanel` 形似同病（同样是 `usePolling(poll, 3000, { enabled: !!sessionId })`），核实后**无需改动**——它 `fetchTasks()` 拉的是全量任务、按 `parent_session_id` 在渲染期过滤，切会话同一帧就换掉了。
- **tag 推送后从不出包（v1.0.0 / v1.0.1 均无 GitHub Release）**：根因链是 `server/tests/e2e_tests.rs::test_e2e_spa_subroute_serves_index_html` 硬断言 `gui-vite/dist/index.html` 存在（缺则 panic），而 `quality.yml` 的 `npm ci` 排在集成测试**之后**且**从不 build** → 全新 runner 必缺 `dist` → quality 红 → `release.build: needs: quality` 被整段跳过。本地永远绿（`dist` 一直在），开发机上**无法复现**。修复：`quality.yml` 把 `npm ci` + `npm run build` 前置到集成测试之前。教训：凡是「断言构建产物存在」的测试，都必须检查该产物在 CI 里的生成顺序。

### 工程
- **`view_image` 的实现分四层**（ADR-050）：工具与门控在 `plugins/tools-fs`（`ViewImageTool`）；magic bytes 严格识别与冻结副本在 core（`common::binary::sniff_image_mime` / `executor::image::prepare_session_image`，后者顺手把 `hex_sha256` 提到 `common::hash` 供快照与图片共用一份 SHA-256 实现）；组装期加载在 core（`context::SessionImages`，路径逃逸**结构上**不可能：只认 `session_images/` 前缀 + 文件名禁分隔符）；传输层在 `plugins/provider-llm`（`content_value` 让 user/tool 共用一份 content 编码）。模块边界沿用 ADR-049 的「定义在插件、算法在 core」。
- **实施期撞出的两个隐含前提都是错的**（都已修，并写进 ADR-050「实施期发现」）：
  - **只做组装期加载不够**：agent loop 在一轮内直接复用消息 Vec（工具结果 `push` 后立刻作为下一次请求），不经 `assemble`。只做组装层时，模型拿到的是引用 JSON、看不到图——实测它会转而用 `execute_command` + Python/PIL 逐像素猜内容。修法：`SessionImages::hydrate` 在入 Vec 前补图，形状由 `Message::attach_images` 单点保证（本轮与下一轮逐字节一致，不产生前缀分叉；单测直接断言两者序列化相等）。
  - **ollama 的 HTTP/2 会挂死**：对「32 个工具定义 + tool 图（49KB）+ SSE」的请求，reqwest **等 400s 无响应头、无错误、无重试日志**；同一份请求体逐字节重放（h1.1）只要 1.5–2s 且模型正常读到图，同进程切 h1.1 后立即恢复。修法：`HttpClientSpec.http1_only`（默认 false），**仅模型 provider 置 true**——对话是一问一答、不需要 h2 多路复用，web_fetch 等其他用途保持 h2。
- **与 DSH `read_image` 对账后补齐 4 项**（`view_image` 成熟度）：① 尺寸/像素上限 + `Lanczos3` 等比降采样（长边 >2048 缩；解码前按 6400 万像素硬拒，避免 100MP 图解码吃数百 MB）；② 16-bit PNG 规范化（读 IHDR 位深 → 转 8-bit 重编码，少数 provider 对 16-bit 直接 400）；③ 结果回带 `original_dimensions` + `scale_hint` 坐标乘数（模型在原图坐标定位特征时换算）；④ **模型能力门控**（`ToolContext::chat_model_capabilities`：会话选择 > `preferences.chat`，明确声明了能力但不含 `vision` 时早失败，省一次往返与一条误导性 400）。**一处刻意与 DSH 不同**：能力标签**为空数组时放行**——DSH 的 `inputModalities === undefined` 来自 provider 目录、缺失即解析失败；天演的 `capabilities` 是可选用户标签（`serde(default)` → 空数组，旧配置与新加模型都可能未标注），空数组只说明"没标"而不是"不能"。门控解析抽成纯函数 `lookup_model_capabilities` + 6 个单测（含"未标能力 ≠ 查不到"与 provider 作用域；配置形态用 TOML 字面量逐字节模拟落盘字母序）。**不做**图片卸载通道（`compaction-image-offload` 式事件溯源降级）——形态对，但需 provider 错误码识别 + 请求错误瀑布 seam，且目前没有"上游要求卸载"的实测证据。
- `usePolling` 的 `resetKeys` 是通用能力：「按 id 轮询」的其它面板可直接复用（目标一变立即拉，不必各自手写 effect 重启逻辑）。
- 回归测试 +6（resetKeys 1 / 面板 4 / store 1），并对其中 5 个做过**判别力自证**：把旧实现注回去（effect 依赖去掉 `resetKey`、读缓存直接返回空、去掉竞态守卫）→ 5 个用例全部变红，还原后全绿。
- **`async-openai` 从全仓移除**（三阶段，净 −233 行）：它此前只承担 JSON 构造 + 类型检查（传输层早已自研 reqwest）。阶段 1 请求体改为直接构造 JSON（+176/−214）；阶段 2A 非流式响应改宽容提取（+252/−78）；阶段 2B/2C vision/discovery 改 JSON（+100/−333）。残留 0。收益：provider 域不再被上游 breaking change 绑架，两个能力插件的依赖面同时收窄。
- **子智能体面板改「活动流」**（无损投影）：此前它复用主对话渲染器，在窄列里塞一份迷你对话——宽度不够、层级混乱。改为把子代理的思考 / 正文 / 工具调用投影成单列活动流（`DelegateActivity.tsx` + 与主流程共用的 `tool-presentation.ts` 口径），三条设计约束用测试钉死。**刻意不做**「3/7 进度」这类计数器：工具轮次不可预知，假进度比没有更糟。
- **文件引用通道的通道判定写在 `ChatInput.handlePaste` 一处**：`File[]` 必须在**同步阶段**构造完（`ClipboardEvent.clipboardData` 一进 `await` 就被回收），`preventDefault()` 也必须同步调用；分流顺序（图片优先 / 原生兜底）与理由写在该函数 JSDoc，避免未来被「优化」回错的顺序。
- **粘贴文件的 Tauri 通道**：新增 `#[tauri::command] read_clipboard_files`（`clipboard-rs` 读 `CF_HDROP`，关掉 `image` feature 不拉解码器）。任何失败（剪贴板被占用 / 无文件格式 / IPC 异常）一律返回空数组、不 panic 不抛 `Err`——它只是兜底通道，弹错误只会让粘贴「没反应」。**ACL 前提**已写进 `invoke_handler` 上方注释：自定义命令免 ACL 依赖「命令名不带 `plugin:` 前缀 + 无 `tauri/permissions/` 目录 + 页面源为本地」三条同时成立；一旦有人新增 `permissions/*.toml`，`has_app_acl_manifest` 立刻变 true，**所有**自定义命令都会在 invoke 时报 `not allowed by ACL`（编译期无任何提示）。

## [1.0.0] - 2026-10-23

> **1.0 定位**：架构稳定的基线版本。本版**没有面向用户的新功能**——它的全部内容是「把 5.6 万行的单体内核拆成编译期插件 + 把依赖栈推到现代版本 + 收敛装配形状」。用户可感知的变化集中在两处：技能面板去掉一块**从未显示过内容**的「使用复审」占位；**启动从约 13.6 秒降到约 1.7 秒**（MCP 改为后台连接）。另修掉首发自测发现的 3 个问题（见 Fixed）。**不需要任何数据迁移**：数据目录、配置格式、向量库文件与 0.7.0 完全一致（`lancedb` 刻意未升，见下）。
>
> 关于版本号：`0.8.0` **从未对外发布**（无 tag、无产物），它的全部内容已并入本版；因此 CHANGELOG 里没有单独的 0.8.0 段。

### Changed
- **依赖现代化（期 5）**——1.0 前的最后窗口。Rust 侧：semver 内 360 包 + `thiserror 2` /
  `rusqlite 0.33` / `image 0.25` / `calamine 0.28` / `config 0.15` / `dirs 6` /
  `pulldown-cmark 0.13` / `schemars 1.0`。前端：semver 内 118 包 + **`vite 8`（Rolldown 内核，
  构建 21s → 1.5s）** / `vitest 5` / `@vitejs/plugin-react 6` / `jsdom 30` /
  **`React 19`** / `zustand 5`。
  **三处刻意不升**（依据见 [`docs/operations/dependency-upgrade.md`](docs/operations/dependency-upgrade.md)）：
  `lancedb`（0.39/0.40 上游 `job.rs` 的 cfg gate 缺失，未启用 `remote` 时编译失败；启用则拉进
  gRPC 远程客户端整套依赖，我们用不到）、`msw 3`（异步管道与 `vi.useFakeTimers()` 组合不完成，
  测试工具升级收益为零）、`tailwindcss 4`（配置体系重写影响全部视觉，而当前无视觉回归测试）。
  升级期间唯一的行为变化：xlsx 内错误单元格文本从 `#DIV/0!` 变 `Div0`（calamine 0.28 移除
  `CellErrorType` 的 `Display`，罕见路径）
- **微内核化：编译期插件化（ADR-049 期 1–4）**——把「改一行实现要重编 5.6 万行」拆成「改插件只重编插件 + 装配包」。新增 **18 个 crate**：`tools-fs` / `tools-code` / `tools-todo` / `tools-web`（工具）、`storage-vector` / `storage-sqlite`（存储适配器）、`task-builtin` / `task-evolution`（定时任务）、`policy-approval` / `policy-context` / `policy-review`（策略）、`provider-client` / `provider-llm` / `provider-embed`（模型 provider）、`tool-pipeline`（工具管线出口）；另有 `service-config`（配置加载/迁移/校验）、`assembly`（装配清单，期 4a）、`tools-ops`（运维工具，期 4d）。`core/src` 生产源码 42,382 → **36,584 行**，`lancedb`/`arrow`/`tree-sitter ×6`/`async-openai` 依赖全部离开 core
- **装配器三分与终端消费者**：`tianyan-assembly`（装配清单，期 4a）+ `app`（bin）/ `tauri`（桌面端）（启动编排）是全仓认识具体插件的三处；另有一个**终端消费者** `tianyan-tools-ops`（运维脚本，期 4d：依赖插件但**不被任何 crate 依赖**）。`tianyan-server` 库经 **10 个类型擦除插槽**接收能力（工具清单 / 向量存储 / 结构化存储 / 任务清单 / 审批 / 上下文 / 任务评审 / LLM / Embedding / 工具管线），零插件依赖
- **装配清单收敛（ADR-049 期 4a）**：新增 `tianyan-assembly` —— **10 个插件工厂**与两份装配清单（`full()` 生产 **10 插槽** / `policies()` 集成测试用的 **8 插槽前缀**）的唯一实现，另含 4 条**跨插件顺序断言**（工具 `fs → code → todo/goal → web` 逐位、任务 `evolution` 紧跟 `summary_generation`、工厂可重复调用）。改造前同一份清单在 `app` / `tauri` / `server/tests` / `app/tests` / `app/examples` 共 **5 处副本**，顺序纪律只靠注释互相提醒（顺序漂移不会编译失败，只会让提示词前缀缓存悄悄失效）。结果：`app/src/main.rs` 277 → 101 行、`tauri/src/server.rs` 268 → 114 行、`server/tests/common/factory.rs` 240 → 158 行；`app` 对插件的**直接**依赖 15 → 1（仅工具目录渲染口径）、`tauri` 15 → 0
- **插槽平铺表治理（ADR-049 期 4b）**：`server/src/assembly.rs`（1773 行、11 个平铺字段 + 11 个 `with_*` + 12 个访问器）按**变化原因**收敛为 4 组并拆成目录模块——`manifests`（三份有序清单：工具注册 / 任务扫描 / 监听器顺序）、`storage`（结构化 + 向量）、`policies`（审批 / 上下文 / 任务自审）、`providers`（聊天视觉 + 嵌入）；单文件最大 377 行，「查一眼要滚三屏」消失。`AppState` 的工厂字段 7 → 3 组、`AppState::new` 形参 10 → 6（插槽 7 → 3，`#[allow(clippy::too_many_arguments)]` 随之删除）。**不保留** `AssemblyServices` 上的 11 个平铺 `with_*` 转发（单一构造路径：组 builder + 结构体更新语法），避免形成第二套口径。`build_agent` 的 24 形参**刻意不动**（那是「已构造对象转发」而非「未构造能力注入」，只有 2 个构造点且同一组合根内，不构成分叉风险）
- **技能反馈回路收敛（ADR-049 期 4c）**：技能质量的判断改由**演化综述智能体**承担，依据三条事实来源——**技能使用统计**（近 30 天：调用次数 / 处理异常 / 均耗时 / 最后调用）+ 用户原话材料 + 技能清单；材料提示词新增一条纪律（调用多但处理异常多 → 描述或实现有问题；清单里有、统计零调用 → 先改 abstract 再看是否归档；**不凭感觉删技能**）。零调用技能**不在统计表里**，靠与「注册表清单」交叉发现（刻意不做集合差，避免第二份「技能清单」口径）。同时**退役旧范式的机械评分链**：`review_conversation`（160 行实现 + 164 行测试）、`SkillReview` / `SkillReviewPort` 契约、`SkillReviewFactory` 插槽（**插槽 11 → 10**）、`GET /api/v1/skills/stats` 的 `reviews` 字段与前端类型。理由：ADR-017 已把全部机械评分/阈值交给智能体（Jaccard / G2b / verify_preference 全删），而这条链的写侧在「记忆提取任务」并入演化任务时**漏搬**（不是「语义不同域」）；读侧 `SkillsPanel` 原有两处渲染（列表行内「使用复审 x/10」+ 详情头整块），但因写侧零生产者而**从未显示过任何内容**，故一并删除。`REVIEWS_PREFIX` 常量保留（`SkillManager` 仍需把历史 `_reviews` 目录排除在技能列表外）
- **运维工具独立成包（ADR-049 期 4d）**：新增 `tianyan-tools-ops` —— **服务停止后直接修数据**的终端脚本包（`skill_import` 把方法论 md 导入技能库 / `rebuild_overviews` 存量 L1 目录化迁移），**不被任何 crate 依赖**。迁出后 `plugins/storage-vector` 的 dev-dependencies 从 **5 条插件间 dev 边**（`storage-sqlite` / `provider-embed` / `provider-llm` / `service-config` / `chrono`）收敛到**只剩 `tempfile`**——「插件之间零互赖」不再需要注释豁免。同时删除 2 个已完成使命的一次性脚本（`memory_cleanup` 625 行 / `memory_path_repair` 408 行——它们针对的历史问题均已修复，且无任何现行引用）；`import-skills/` 12 个方法论 md 资产随迁到 `tools-ops/assets/`。两个迁入脚本的**业务逻辑零改动**，共用的「最小 VFS 装配」（配置加载 → SQLite 后端 → LanceDB 向量 → 嵌入 provider → `VirtualFileSystemBuilder`）抽到 `tools-ops/src/lib.rs`
- **闸门 B 收口**：内核四件套 `api 4,587 ≤ 6K && impl 14,957 ≤ 15K`；期 3 净增 pub trait 仅 3 个（`ApprovalGate` / `ContextPort` / `SkillReviewPort`，每个方法都有生产调用点证据）——其中 `SkillReviewPort` 已于期 4c 退役（机械评分链下线），**1.0 实际净增 2 个**
- **装配安全加固**：删除全部不带装配的启动入口（`start_server` / `start_server_default` / `create_app_with_plugins` 等，删除前确认全仓零调用者）+ `start_server_inner` 启动期硬守卫——结构化存储是启动必需项，缺失即启动失败并点明缺哪个工厂，而不是静默用进程内存后端（数据不落盘、重启即空）
- **删除死代码**：`role_learning`（573 行，零生产消费者）；保留被角色面板复用的纯函数 `categorize_task_by_keyword`

### Fixed
- **点委托子任务 → 整页「页面渲染出错」（React #185，`zustand 5` 升级引入）**：
  `AgentTasksPanel` 的选择器 `useAppStore((s) => s.sessionMessages[taskId] ?? [])` 在
  子会话消息**尚未进 store** 时（点开一个还没收到快照的委托）会**每次调用都新建数组**
  —— zustand 5 直接走 React 的 `useSyncExternalStore`（v4 经 `use-sync-external-store`
  shim 对 selector 结果有 memo，v5 移除了这层）→ React 每次渲染都判定「store 变了」
  → 无限重渲染 → `Maximum update depth exceeded` → 整页被 ErrorBoundary 兜住。
  修复：模块级 `EMPTY_MESSAGES` 常量（**引用稳定**）；全仓 57 处 `?? []`/`?? {}` 排查确认
  **仅此一处**在选择器中。新增判别力测试（注入旧写法必红）。
- **查配置状态失败 → 误进配置向导**：`App.tsx` 把「暂时查不到」当成未配置
  （`.catch(() => setConfigured(false))`）—— 后端启动中或网络抖动时用户会被踢进配置
  向导（配置与数据其实都在，向导还可能覆盖设置）。改为**有限重试**（5 次 × 600ms），
  全部失败才按未配置处理并 `console.error` 留痕。
- **启动被 MCP 连接阻塞（窗口出现 13.6 秒 → 约 1.7 秒）**：`AppState::new` 里
  `mcp_tools.sync(&config.mcp.servers).await` 同步等待**所有** MCP 服务器
  （`npx -y @playwright/mcp` 冷启动实测 **12 秒**、缓存热 3 秒），它阻塞 `create_app`
  → Axum 不开始服务 → tauri 侧 `/health` 探测一直失败 → **窗口延迟显示**。
  启动日志实测：前置 1.5s + MCP 12.04s = **13.6s**（0.7.0 同场景 13.8s，即本问题与微内核化无关，
  是 MCP 同步连接的历史设计）。MCP 是**可选增强**（连不上不影响对话），不该卡启动：
  - 启动期动态工具只装剪贴板；MCP 改由 `AppState::spawn_mcp_warmup` 在服务就绪后
    **后台连接**，连上即把工具**注入运行中的 agent**（`register_dynamic_tools`，
    与插件工具同一注入路径）——**不重建 agent**，因此不与用户此刻的对话争 agent 写锁；
  - `tauri::wait_for_server_ready` 的探测超时 `2s` → **`300ms`**：此前「端口已监听但
    Router 未就绪」时每轮探测都走满 2s 超时（+500ms 间隔 = 2.5s/轮），把「刚就绪」的时刻
    最多推迟 2.5s；改后 0.8s/轮，就绪即被发现（失败只是重试，总超时 30s 不变）。
  - 效果：窗口出现 13.6s（npx 冷）/ 5.9s（npx 热）→ **约 1.7s**；MCP 工具在后台就绪后
    自动可用（日志出现「MCP 后台预热完成：工具已注入运行中的 agent」）。
  - **配置热重载不受影响**：`reload_agent` 内部仍 `mcp_tools.sync` 对齐连接、`bridges()`
    取工具，重建后的 agent 依旧带 MCP 工具；预热失败后若用户改配置触发重载，那条路径会顺带重试。
- **Rust e2e 的 SPA 反向对照断言硬编码产物哈希**（期 5 升级后遗症）：`test_e2e_spa_subroute_serves_index_html` 断言 `/assets/index-CYF_pX8c.css` 返回 200，而 `vite 8`（Rolldown）重建产物后文件名变为 `index-1yA2WGf3.css` → 该断言在**任何**代码版本下都 404 失败（与业务代码无关，是断言自身脆弱）。改为从 `dist/assets` 现取一个 `.css` 文件名，不再硬编码哈希
- **headless 独立启动在非 3000 端口整页白屏**：前端 `getApiBase()` 生产分支直接采信 store 出厂值 `http://localhost:3000`，后端端口一变即跨源 CORS 失败、`config/status` 拿不到 → React 挂载中断。改为三级优先：用户显式配置 > 同源 `location.origin` > 非 http 回退（Tauri 注入仍然最优先）
- **SPA 子路由刷新 404 白屏**：前端是 history 路由，`/chat` 在磁盘上无对应文件，F5 直接 404。改为 `/assets/*` 交给 `ServeDir`、无扩展名路径回 `index.html`、带扩展名如实 404（不伪装成 HTML）；`/api/v1/**` 未知路径由兜底返回 **404 JSON**（否则会被 SPA fallback 吞成 HTML，前端 `json()` 报 `Unexpected token <`）
- **会话持续 400：`tool` 消息找不到前置 `tool_calls`（ADR-043 修订）**：`normalize_tool_pairs` 处理「调用有、结果无」（中断 / 取消 / 并行丢结果）时，会**删掉** assistant 上的悬空调用、再补一条引用该调用的合成结果 —— 补出来的 `tool` 消息因此必然无人认领。opencode（zen/go → DeepSeek 官方上游）严格校验，报 `Messages with role 'tool' must be a response to a preceding message with 'tool_calls'`，且该会话此后每次请求（含压缩摘要请求，同一套规范化）都失败、彻底卡死；ollama.com 因兼容层不校验工具对而侥幸能跑（不是 provider 差异，是请求本身不合规）。修复：悬空调用**保留**在 assistant 上，只补 id 对齐的合成结果（上游两方向硬约束同时满足）；测试断言补**反向**校验（每条 `tool` 的 `tool_call_id` 必须属于紧邻其前 assistant 的 `tool_calls`）+ 判别力自检（孤立 tool 必 panic）。全库实测：库内孤立结果 0、悬空调用 12 处（6 会话），原实现下 4 个会话的请求视图违规、修复后归零；存量会话无需清洗（视图每次重算）

## [0.7.0] - 2026-10-19

### Removed
- **移除 4 个"命令行封装"工具：`run_tests` / `run_project_tests` / `verify_build` / `discover_tests`**（工具 34 → 30，描述税每轮约 −615 tokens，净删约 3,800 行含测试）。理由：四者底层都是 `execute_command` 的执行器 + 一层输出解析/项目探测（`test_discovery` 1027 行、`verification` 491、`project` 183、`judge.LlmJudge` 90、`output_parse` 95 行），而 `execute_command` 已能跑任意命令；专用工具的真实增量（结构化 passed/failed、cargo JSON 诊断）不足以承担"每轮进上下文的独立 schema + 模型的选择负担"。删除连带清理：`Action::RunTests`/`VerifyBuild` 审批变体、`ToolRegistry::verification_gate`、`LlmJudge`/`VerificationGate`、`output_parse`；**内置角色白名单同步迁移**（`editor` 删 3 条；`reviewer` 原本没有 `execute_command` → 删 3 条并补上，能力不丢）。历史会话里的旧工具调用不受影响（前端按 `tool_call_id` 关联结果；展示层未知工具名自动落 `Generic`）。间接验证改走 `execute_command`（`cargo check` / `cargo test` / `pytest` / `vitest`）

### Added
- **底部统计条：最近一次请求的 TTFT 与生成速度**（DSH 风格性能指标）：`usage_logs` 新增 `ttft_ms` / `duration_ms` 两列（幂等 `ALTER TABLE`，单行 +5~6 B、不重建表；-1 = 未知），AgentLoop 每轮 LLM 调用在 provider 层计时——**TTFT = 请求发出 → 首个内容 token**（thinking 也算，即用户感知的"开始有反应"），**生成速度 = completion_tokens / (总耗时 − TTFT)**（纯生成阶段，不含首包等待，两个指标保持正交）。新增 `RequestPerf` 流式事件（独立 `chunk_type`，每轮一次、后到覆盖先到）+ `GET /api/v1/usage/recent?session_id=&limit=`（打开会话回填，刷新/重开仍可见）。**只展示最近一次**（不做平均/最近 N 次分布，避免单次抖动被平均值掩盖长尾）；纯工具调用轮无内容 token → 只显示 TTFT、不显示 tok/s

### Fixed
- **定时任务 / 后台会话历史看不到、也不能上滚（0.6.7 回归治理）**：唤醒轮/后台轮按 `session_id` 向**未打开的会话**写入流式消息（设计使然），但不写分页元数据；`loadSessionHistory` 见「缓存非空」即判定历史已加载而跳过拉取，且无 meta 使上滚开关恒关——同时同路由会话切换（`/chat/{A}` → `/chat/{B}` 不重挂载）因一次性 ref 守卫不再订阅，快照兜底也失效；再叠加「消息不足一屏时 `scrollTop` 恒 0、原生 scroll 事件永不触发」的死锁，历史永久补不回来（实测现场：库中 176 条完好，界面只剩 1 条 system 通知）。修复：① 判据改为「缓存 **且** 分页元数据」才算已加载，缺失时拉一页并**合并**（`mergeSessionMessages`：按 seq 去重升序、服务端页权威、无 seq 的流式占位保留尾部，不丢正在输出内容）；② 按会话切换订阅，历史未加载时 `subscribeSession(force)` 绕过 resident 幂等强制重发快照；③ 上滚自愈：内容未撑满视口且 `has_more` 时主动补页（连续上限 3 次、按会话重置）；④ 快照帧的轮状态权威值落地（`applySnapshot` 应用 `turn`——ADR-045 此前只声明未消费，`turn_state` 事件丢失后输入框会永久禁用）
- **定时任务会话 ID 双前缀**：`sched-task-{task_id}` 在 task_id 本身已带前缀时再套一次（`sched-task-sched-task-…`），会话列表/tab 标题与任务 id 无法对应。生成改为幂等；存量旧 ID 会话沿用（不迁移数据、不割裂历史），新任务用规范 ID
- **TTFT / tok/s 显示缺项（0.7.0 自测发现）**：两个互相独立的缺陷——① `RequestPerf` 事件在 `collect_streamed_turn` 内发送，**早于** `finalize_streamed_turn` 的 usage 兜底，该轮流式 usage 缺失时输出 token 只能传 0，前端据「输出为 0」判定无生成速度（落库走兜底估算，表现为「库里对、界面缺」）；② TTFT 只把 `reasoning` / `content` 增量当首 token，**漏了 `tool_calls` 增量** —— 纯工具调用轮没有正文/思考增量 → TTFT 恒空（provider 控制台把首个 tool_call 记为 time to first token，口径应对齐）。修复：perf 事件后移到 usage 兜底之后、由 `run_stream` 的单轮闭包发送（取兜底后的 token 数）；`tool_calls` delta 计入首 token；前端回填守卫放宽（已有实时样本但 `completionTokens = 0` 时允许用库里兜底值覆盖，否则该会话永远只显示 TTFT）
- **定时任务每次启动都被补跑**：`start_with_scheduler` 的 `load_state()` 在定时智能体任务注册**之前**执行（任务由 server 在调度器启动后才 `load_and_register`），注册时 `last_run = None` → 判定「从未执行 = 立即到期」（`due_task_ids` 的 `unwrap_or(true)`），每次重启都触发一次；且 `scheduler_state.json` 里没有该任务条目（persist 只在 tick 末尾/关停写，分钟级任务运行期间重启即丢），进一步固化「从未执行」。修复：新增 `register_task_with_last_run` / `register_dynamic_task_with_last_run`（注册时用任务自身持久化的 `last_run_at` 初始化）+ 注册后立即 `persist_state_merge`（读现有条目 → 更新 → 写回；全量覆盖会清掉其它任务状态 —— 新测试当场抓到该回归）+ `run_scanner` 每个任务执行后立即 persist。语义保持：从未执行过的任务仍立即首跑、超期（间隔已过）仍补跑（ADR-024）
- **会话尾部重复显示「思考 + 工具卡片」**（上条历史修复引入的回归）：一轮带工具调用的回答结束后，尾部又重复一遍开头的思考过程与工具卡片（正文不重复；库里该会话仅 5 条、**无重复落库** → 纯前端展示问题）。根因：流式产生的消息 `seq = null`（边界事件 `from_structured_light` 不带 seq），与历史页里同内容（有 seq）无法按 seq 对齐，而「有缓存但无分页元数据」走 merge 时把无 seq 的本地残留当作「流式占位」保留在尾部 → 与历史并存。修复：历史页是权威窗口 —— 非运行态直接 `replace`（本地内容都已落库，历史页已含）；唯一例外是 auto 轮（唤醒轮/后台轮，不设 `streamStatus`）运行中 → 保留 merge 以免丢尚未落库的输出；`mergeSessionMessages` 增内容指纹去重（role + 正文 + tool_call ids），无 seq 本地副本与历史等价时丢弃

## [0.6.7] - 2026-10-17

### Added
- **web_search 接入 DeepSeek 官方搜索接口**：新增 `search_backend = "deepseek"`——官方 `POST /v1/tools/search`（Bearer 鉴权；`count` 1~50；摘要优先取成段 `summary`、回退 `snippet`；错误体解析 OpenAI 兼容 `error.message`，含 HTTP 状态）；新配置 `[web] deepseek_api_key`（选择该后端时必填）与 `deepseek_endpoint`（可选，可指向兼容网关）；设置页 WebTab 与向导 WebStep 同步、config-transform 双向映射补齐防保存丢字段；**移除 Bing 后端**（旧配置给明确迁移提示，不静默失效）
- **记忆面板三源聚合**：`GET /api/v1/memory` 从只遍历 `memory/` 改为聚合三源——`memory/`（事实/决策/案例）+ `user/`（偏好/实体）+ `agent/patterns`（模式）。用户画像（偏好/实体）与学习模式此前写入正常但**在界面上不可见**（ADR-034 遗留议题）；分类树自动适配，系统子路径统一过滤（判定源 `system_paths::is_system_path`）

### Fixed
- **演化记忆 id 归一化与消歧（畸形路径防复发 + 存量修复）**：LLM 把路径式引用当 id 回传时（如 `memory/facts/evo-x`、`tianyan://user/preferences/evo-x`），此前原样拼接产生 `memory/facts/memory/facts/evo-x` 一类畸形条目——「更新」静默退化为「另写一份副本」。add/merge/delete/skill 全部写路径以 `normalize_entry_id` 归一化收口；新记忆 id 以运行内序号消歧（`evo-{ts}-{seq}`，同一次运行多条不再共享时间戳）。存量 24 条修复：精确可达性审计（BFS 模拟 `list_directory` 语义）发现它们**全部是遍历不可达的孤儿**（中间目录缺失 → 遍历链断裂——记忆面板与演化删除通道都够不着，只能按 uri 精确寻址）；一次性工具 `core/examples/memory_path_repair.rs` 完成修复（覆盖 17 / 去重 6 / 迁移 1，修复后不可达归零、活跃条目 855 → 832）
- **user 空间归档条目退出检索/索引/摘要**：`system_paths` 判定补 `user/archive/`——此前 user 归档仍参与语义检索与摘要扫描（「已退役内容不得复活」缺口，归档会被搜索命中）
- **CI 冷编译加固**：quality 的 `server + mcp` 预编译 timeout 20 → 45 分钟（与 core 对齐）——Rust 1.99.1 更新致 rust-cache 全量失效（key 含 rustc 哈希段、restore 无法降级匹配），全量冷编译实测 1080–1212s 打穿原上限（同批 runner 快慢差 ±25%）；排障手册 `ci-pipeline.md` §6 增补 rust-cache key 结构 / 冷编译画像 / 两条纪律

## [0.6.6] - 2026-10-17

### Added
- **主区会话 tab 条（浏览器式）**：会话标题行内轻量 tab 条——按打开先后排序（append-only，切换不重排、消除跳跃感）、当前高亮、复用运行中 / 等待回答 / 任务数状态标；每个 tab 带 × 关闭（关当前 tab 激活邻位——优先右侧、其次左侧；仅剩一个时隐藏）；已删除会话自动过滤；随 UI 偏好持久化（旧「最近会话」MRU 记录自动迁移为初始打开顺序）。打开会话收敛单入口（`useOpenSession`）、后台任务轮询提升至 store（侧栏与 tab 条共用单一轮询源）
- **侧栏工作区会话折叠（查看更多）**：工作区组内会话初始只展示最近 3 条，组下方「查看更多 (N)」显示被折叠数、每次点击加载 10 条、加载完自动隐藏——会话很多的工作区不再撑满屏幕；当前会话始终可见（从 tab 条切到组内深处的会话时自动展开到它）

### Changed
- **工作区两段式排序**：会话列表组序改为「24h 活跃段（组内按最近消息时间倒序，最多前 3）+ 其余字母序 + 默认组垫底」——活跃工作区自动浮前；活跃段动态、余段稳定（防列表乱飘）
- **`ask_user` 选项简化为字符串数组**：`options` 由 `[{label, description?}]` 富对象改为 `Vec<String>`（删 `AskUserOption`）——模型按通行惯例写字符串数组不再被拒（实案：旧 schema 致模型失败后自查源码、白耗三轮）；工具描述加说明与内嵌示例（重生成工具目录）；前端解析归一 + 非字符串防御过滤。代价：选项附注文字从 UI 消失（拍板简化）

### Fixed
- **会话底部统计恢复全量口径**：0.6.4 分页加载后前端累加输入从全量消息变为最近 50 条（数字随加载量缩水、观感「只统计当前上下文」）。统计与分页解耦——`usage_logs` 按 session_id 全量聚合（`UsageRepo` / `UsageLog.stats` 加过滤；server `GET /usage/stats?session_id=`）；压缩消耗补账（`maybe_compress_and_persist` → `record_usage_log`，压缩不再漏计）；前端删本地累加改拉取汇总。语义变化：压缩计入、回退 / 重做后统计不再回退（真实消耗口径）
- **上滚浏览页面跳动**（0.6.5 安装后仍可见）：虚拟列表默认以首条渲染项做全列表高度探针，消息高度差异达 36 倍（65~2337px）时未测区域估算失真、滚动位置修正回弹（实测 +1227px 顶回 4 条）。修复：`minOverscanItemCount={{ top: 5, bottom: 2 }}`（条目级预渲染缓冲，挂载 → 测量提前）+ `defaultItemHeight={375}`（跳过首条探针、统一初始估算）。对照实测 0 修正、视口内容稳定
- **任务取消通知按来源归因**：智能体自取消（`task_cancel`）/ 回退取消的任务，通知不再误写「用户主动停止」——新增 `CancelSource { User / Agent / Rollback }`、5 处调用点归因、通知文案按来源区分（附测试）
- **「最大对话轮次」改为「最大循环轮次」**：旧文案易误解为对话往返数；实为单次请求内 Agent 循环轮次（每轮 = 一次模型调用 + 其触发的工具执行，触顶报错停止）。设置页加说明小字，向导与确认页同步（AgentTab / AgentStep / ConfirmStep）
- **压缩后占用估算修正（圆环，长会话高估）**：压缩点的估算此前取「窗口内第一条 assistant 的输入 ≈ 系统前缀」——仅当窗口含会话开头近似成立；长会话分页窗口会取到会话中段消息（实测取到 35.7 万 → 显示 36%），明显高估压缩后占用。现改用**会话基线**（会话列表新增 `first_request_tokens` = 会话首条请求输入；静态值、与加载窗口无关），压缩完成即显示 ≈2%（与新请求到达后的真实测量一致）；基线缺失时回退原行为
- **会话 tab 关闭按钮贴边留白**：× 距右缘 4px → 10px（与左侧文字留白对称，消除挤压观感）

## [0.6.5] - 2026-10-13

### Added
- **web_search 默认后端切换为 360（so.com）**：新增 `SearchBackend::So360`（结果页解析：真实 URL 直出 + 摘要提取 + 同 URL 去重）；默认后端 duckduckgo → 360（DuckDuckGo 国内不可达、Bing 风控对裸客户端不可绕过，降为备选）；设置页与向导提供选项；`config.example.toml` / `module-descriptions.md` 同步
- **会话列表「等待回答」问号标识**：`ask_user` 挂起时该会话标题前显示琥珀色问号（脉冲）替代「运行中」绿点——`turnState.pendingAsk` 按会话独立（多会话并行互不干扰；轮边界事件重置 + 回答提交清除）

### Changed
- **`ask_user` 等待语义：无超时**（移除 600 秒上限）：等待直到回答提交或主动取消（200ms 取消轮询保留，ADR-036 语义不变）——多会话场景用户可稍后作答，不再因未见提问而超时失败
- **追问接管 per-session 化**：`pendingClarification` 全局单槽 → `pendingClarifications: Record<sessionId, …>`——多会话并行提问互不覆盖；切走保留、切回即恢复接管；回答提交只清对应会话
- **上滚加载触发收紧：「滚到顶部才加载」**：弃用 `startReached`（overscan 语义在离顶数千像素即触发，表现为"稍微滚动就加载"），改原生 `scroll` 事件判定（`scrollTop ≤ 8`）；配合 `firstItemIndex` 前插锚定，单页加载后自然离开顶部（不连发）

### Fixed
- **多会话追问覆盖丢失**：旧全局单槽下后到的提问覆盖先到——先提问会话的问题表单永久不可见（后端仍挂起等待）。per-session 归档后各会话独立可见
- **上滚加载页面往返跳动**：触发过频 + 连续前插的视觉放大；现滚顶触发 + 单页锚定自然停（阅读位置不跳）

## [0.6.4] - 2026-10-13

### Added
- **大会话打开/切换卡顿治理**：消息列表改为**分页加载 + 虚拟滚动**（视口级渲染）——积累数千条消息的会话（实测 3534 / 7990 条）打开与互切从 3~4 秒降到近即时；上滚自动加载更早一页（阅读位置不跳），流式输出自动跟底、上滚不被拉回
- **technical-writing 技能**：从社区技能库导入「技术写作」方法论（结构化写作 + 真实性核查，含风格/真实性附录），技能库共 48 项

### Fixed
- **消息列表恒定横向滚动条（虚拟滚动迁移回归）**：scroller 上的水平留白使其内部 item 层（width:100% 相对 padding box）向右恒定溢出 16px——横滚条与消息内容无关地常驻（“无超界元素却出现滚动条”的来源）。留白移至 item 内容层；e2e 回归锁（旧布局必红）
- **回退报「缺少 ID，无法回退」+ 气泡内「思考中」消失**：Virtuoso itemContent 索引是「全局索引」（数组下标 + firstItemIndex 基数）被直用作数组下标——回退取到 undefined、流式判定恒 false。现换算回真实下标；状态提示带同时水平对齐消息列（此前「思考中」贴列表左缘）
- **GLM 系列「思考/工具切回后消失」**：唤醒轮边界事件覆盖用户轮流式占位致 thinking / tool_calls / segments 清空——加轮次守卫（auto 轮边界不做占位替换、按 id 幂等更新）
- **用户取消的任务不再唤醒智能体**：命令版缺「取消不唤醒」豁免 + 取消通知诱导重试——取消后台任务不再被循环拉起（点一次停止即止）

### Changed
- **状态提示带固定于输入区上方**：思考中 / 压缩中 / 断线 / 停止 / 控制面状态不再随消息滚动（滚上去也可见），并与消息列水平对齐

### 工程
- **CI 稳定性全链收口**：单测门禁 nextest → libtest + 按模块分片（修 runner 进程累积失联）、protoc 安装重试、跨模块 env 依赖测试收敛共享锁、新增 CI 流水线排障手册（docs/operations/ci-pipeline.md）

## [0.6.3] - 2026-09-30

### Added
- **超大工具输出自动落盘（ADR-047）**：单次工具结果超过 2000 行 / 50 KiB 时，完整内容写入 `{data_dir}/tool_output/`，会话里只保留「预览 + 路径 + 总字节/行数」——避免全库 grep / 读大文件这类超大输出长期占满每轮上下文预算；细节可用 `read_file` 分页回读或委托子代理处理。`read_file` / `vfs_read` / `list_dir` / `glob`（可重取）与 `execute_command`（已有自身日志落盘）不受影响；落盘失败保持原结果（best effort）。配置见 `[tool_output]` 节（默认启用，阈值可调）
- **图片点击放大**：输入框待发图片预览与会话内图片缩略图可点击 → 全屏查看（自适应视口；点击遮罩 / Escape / × 关闭；缩略图为按钮，键盘可达）
- **会话列表：后台任务角标 + 运行中标识**：后台任务数按 `parent_session_id` 归到**所属会话**（原先只在一级导航给全局总数，无法定位是哪个会话）；正在运行的会话标题左侧显示脉冲圆点 + 强调色（`turn_state` 驱动）

### Changed
- **一级导会话图标不再显示后台任务总数**（角标下沉到会话项）；审批图标角标（待审批数）不变

## [0.6.2] - 2026-09-30

### Fixed
- **消息内链接外部跳转白屏（autolink 吞定界符）**：GFM autolink literal 会把紧跟 URL 的 `**`/全角标点一并吞入 URL（`**http://localhost:5180**（91 视图` 渲染出的 href 含 `**（91`）——星号字面泄露且 href 被污染；更严重的是点击这类链接时 Tauri 对「URL 解析失败的导航」静默放行（`tauri-runtime-wry` 的 `unwrap_or(true)`），WebView 自行导航失败即白屏、无回退入口只能重启。新增 remark 插件 `remark-autolink-fix`：AST 后处理截断 URL、还原 `**` 配对、尾巴还原为文本（保守规则只处理 authority 粘连，带 path 的中文 URL 不动）
- **消息内链接点击兜底**：桌面壳内点击消息内 http(s) 链接一律交给系统默认浏览器（`openExternal`，动态加载 `tauri-plugin-opener`）并 `preventDefault` 阻止 WebView 自行导航——即使 href 异常也不会白屏；非 Tauri 环境（浏览器 / E2E）不接管，行为不变。capabilities 增 `opener:allow-open-url` + `opener:allow-default-urls`（scope 限 http/https/mailto/tel）

### Changed
- **思考强度 off 档位展示统一为 default**：`off` 的真实语义是“默认/不指定”（不附加思考参数），UI 如实展示为「default」而非「关闭」（新增 `effortLabel()`，下拉与按钮文案统一，悬停提示如实说明）；档位值仍为 `'off'`，请求下发不变
- **会话列表工作区分组层次强化**：分组标签降为 11px semibold + 字距拉开（区段标签），组间留白加大；会话时间 11px + 70% 透明；会话标题（14px/主色）保持内容主角地位——滚动查找时工作区与会话一眼可辨

## [0.6.1] - 2026-09-29

### Fixed
- **快照缓存毫秒截断漏检（CI 门禁红）**：快照「未变更短路」按 mtime+size 复用哈希，Linux（毫秒截断）下同一毫秒内改写同长度文件被误判未变更——回退时漏恢复、CI 单测红（0.5.12/0.6.0 tag 构建均失败的根因）。mtime 升级为纳秒级（碰撞窗口缩至系统时钟粒度），相关测试改用不同长度内容消除对时钟的依赖
- **opencode 压缩静默失败（MissingSessionID）**：opencode 网关要求 `x-opencode-session` 请求头，压缩摘要等非对话请求未携带 → 400 被拒 → 压缩被静默降级（表现为「上下文超阈值但一直不压缩」；切到 ollama 正常，因其不要求该头）。动态头求值增加稳定兜底（覆盖全部非对话请求），压缩请求透传真实会话标识

### Added
- **会话级模型选择（DSH 对齐）**：模型与思考强度随会话变化——新会话走全局默认，会话内切换持久化到会话元数据、切回自动恢复（`GET/PUT /api/v1/sessions/{id}/model`）；压缩/唤醒轮同源读取；usage 记账改进为本轮实际路由 provider（顺带根治 opencode 调用错记 ollama）

## [0.6.0] - 2026-09-29

### Fixed
- **opencode glm 上游 400（会话轮中断）**：思考档位开启时无条件发送的 `enable_thinking` 被 opencode zen 的 glm-5.3-flash 严格上游拒绝（`unknown field "enable_thinking"`，必现）——收窄为仅 DashScope/Qwen 方言携带（其余族只发标准 `reasoning_effort`；实测各渠道去该字段后推理照常输出）

### Changed
- **grep 输出治理**：content 恒为单行预览（行号 + 匹配行，超长截断），移除 `context` 参数（需要上下文改用 `read_file`）；结果条数默认 100 / 上限 200（超出钳制）；截断附收窄与 offset 续查指引；描述补齐使用纪律（勿用 shell 搜索、探索走 repo_map/子代理）
- **session_recall 输出治理**：命中数默认 3（上限 10）、窗口半径默认 2（上限 5）；单次输出总预算 12K 字符（超出整条停加并附续查指引）

## [0.5.12] - 2026-09-29

### Fixed
- **设置页「预置服务商」整块不可用（路由路径不一致）**：0.5.11 前端请求 `/config/provider-presets`，后端注册为 `/config/providers/presets`——被通配路由 `/config/{section}` 吞成 `200 + null`（不报错、静默失效：设置页预置入口与首次配置向导入口整块不可用）。修法：路径对齐 + 新增真实 router 断言 e2e（`test_e2e_config_misc_endpoints`）防回归

### Added
- **预置命中可见性**：提供商卡片显示「⚡ 内置预置：<显示名>」——一眼区分内置预置与自定义提供商（`GET /config` 下发命中预置的显示名 / 生效动态头 / 端点来源）

### Changed
- **「添加提供商」入口上移**：从页面最底部移到描述段之后——下拉自页面上部展开，不再拉长页面、底部不再难以点击
- **界面不暴露底层实现细节**：菜单移除「自动注入会话头」说明、卡片徽章不再展开会话头与端点来源、预置说明改为用户视角一句话

## [0.5.11] - 2026-09-29

### Added
- **Provider 预置表与请求修饰单点（ADR-046）**：常用服务商内置预置（`ollama` / `ollama-cloud` / `opencode` / `opencode-go` / `deepseek`）——配置 `name` 命中预置（或显式 `preset = "<id>"`）即自动携带默认值（端点 / 方言 / UA / 动态头），语义为「内置预置 = 出厂默认配置，用户配置 = 覆盖」（显式 > 预置 > 默认；`dynamic_headers = []` = 显式清空）。新增 `HeaderBinding` / `HeaderSource`（受控变量源枚举——**非模板字符串**，新变量源 = 加一个变体 + 求值一行）与 `user_agent` / `dynamic_headers` / `preset` 配置字段；GUI 设置页与首次配置向导均提供「预置服务商」一键填草稿（懒加载、失败静默降级手工填写）
- **OpenCode 网关合规（专属 UA + 会话头）**：所有 provider 请求 UA 由 reqwest 默认（通用 HTTP 库名）改为 `tianyan/{VERSION}`（opencode 明确要求专属标识；风控网关亦拦截通用库名）；opencode 系预置自动注入 `x-opencode-session` = 当前会话 ID（网关用于路由与提示词缓存优化；官方将「缺会话支持」客户端列为问题客户端）。覆盖对话流量（主 agent + 子代理、流式 + 非流式）；非会话请求（压缩 / judge / reminder）自动跳过该头
- **endpoint 隐式补全**：命中预置的 provider 端点可留空（运行时由预置补齐；显式配置永远优先；未命中预置且留空 = 校验失败——不引入隐式默认端点）；`GET /config` 下发 `resolved_endpoints`（旧客户端兼容），UI 只读展示「留空 = 使用预置端点：xxx」，扫描 / 测试连接自动改用生效端点

### Fixed
- **非流式请求不携带自定义请求头（`ProviderConfig.headers` 静默失效）**：非流式路径走 async-openai `create_byot`（不支持 per-request 头）——用户配置的自定义头（含 UA）只对流式 + vision 生效。修法：非流式改手写 JSON 层（对齐流式、复用发送单点 `send_chat_request`）——自定义头 / 动态会话头 / 状态码语义分类三路径统一；`classify_upstream_error`（文本关键词判定）删除，分类单点收敛为 `classify_http_status`
- **前端保存设置丢 `dialect` / `first_token_timeout`**：`config-transform` 白名单未透传这两个字段——toml 手配后经 UI 保存被静默重置（PUT 全量替换）。现全部透传（含新字段 `user_agent` / `dynamic_headers`；动态头空数组 = 显式清空语义不省略）

## [0.5.10] - 2026-09-26

### Fixed
- **`error sending request` 击穿重试（一次网络抖动即用户可见失败）**：`should_retry_transport` 只认超时/连接失败——reqwest 把「连接复用失效 / 传输中断」归类为 request 级错误（两者皆 false）被判「不可重试」，内置 5 次退避形同虚设（ollama cloud 实测 15 次、12 次升级为用户可见轮失败）。修法：重试判定补齐「请求发送阶段失败」（可重试 = 超时/连接失败/发送阶段失败；不可重试 = 构建错误 / 响应体解码中断）+ 连接池空闲超时 90s → 45s（云端前置约 60s 关连接）；穷举判别力单测 + 端到端连接失败用例
- **回退「吞消息」根因——截断在锁外（ADR-040）**：`delete_message` 的「读链 → save_redo → truncate → 整表重写」在会话锁外分三段——窗口内新轮落库的消息被重写覆盖（库为权威 → 不可自愈）。修法：`WorkingSetRegistry::with_session_exclusive`（取锁 → 锁内 rebuild 最新链 → 闭包）+ 回退/重做/压缩内聚 core（`Agent::rollback_to` / `redo_to`）；**顺序反转「先恢复文件、后截断链」**（失败即整体中止，半成品结构上不可能）；server handler 退化为薄壳
- **孤立 `tool_calls` 链 → 会话持续 400（ADR-043）**：全库实测 89 处「通知/用户消息插队」+ 11 处「调用悬空」——上游硬要求 `tool_calls` 后紧跟 tool 消息，断裂即 400 且错误链常驻（该会话此后每次请求都失败）。修法：`ContextAssembler::normalize_tool_pairs`（组装视图单点、幂等）：已存在结果提前 / 悬空调用移除并补合成结果 / 孤立结果丢弃；库不动、无迁移
- **弱网 / 大上下文「首字符一直回不来」（ADR-044 流式双预算）**：`timeout` 一个值同时承担四处职责（reqwest read_timeout + 首字节 + 块间），大上下文预填充 >60s 被当「空闲」误杀 → 重试再被杀。修法：新增 `first_token_timeout`（默认 300s）与块间空闲分离；流式循环分两段判定（首字节前用首包预算、之后切空闲）；传输层 read_timeout 取 `max` 兜底；错误消息区分「首 token 超时」与「流式空闲超时」
- **回退/重做耗时久（全树哈希 ×2）**：`save_redo` / `restore` 对整棵工作区树逐文件读内容算 SHA256（实测单树 209KB~1.66MB ≈ 数千~数万文件条目）。修法：两处接 `latest.cache.json` 增量缓存（mtime+size 短路——未变更文件不读内容），缓存缺失/损坏自动退化为全量；新增「缓存陈旧不得漏恢复」判别测试
- **长命令被「显式中断」（看门狗误判）**：流看门狗以「180s 无 chat_stream 事件」判异常，而工具执行期间事件流静默（工具开始/结果之间数分钟无事件）→ 正常运行被复位 + 消息被标记中断 + toast「长时间无响应」。修法：**移除看门狗（ADR-045 纯通知模型）**——轮状态只由事件驱动 + 快照帧携带权威值 `turn:{state,auto}`（用户轮 = Stream 租约 / 自动轮 = Agent 活动轮槽，只读查询）校正
- **模型切换同名歧义（跨 provider 无法精确切换）**：`switch_model` 按模型名在**第一个**已启用提供商中查找——同名模型（如 opencode 与 ollama 都挂载 `glm-5.3-flash`）时列表两项点击结果完全相同，永远切不到第二家的同名模型。修法：`SwitchModelRequest` 新增可选 `provider` 字段（缺省保持历史语义），指定 provider 时精确匹配；前端切换请求携带 provider、`selectedModel` 升级为 provider+model 复合引用（选中高亮 / 思考档位匹配同源），顺带修掉同名项高亮双亮与列表 key 冲突
- **输入草稿切页面 / 切会话丢失**：输入框文字与待发图片是组件本地 state——路由切换（组件卸载）或切换会话即丢。修法：草稿按会话键上提前端 store（`inputDrafts`；未创建会话归 PENDING 槽），切换页面/会话恢复、发送后清空、图片（data URL）一并缓存；异步读图用函数式更新合成（不覆盖等待期间输入的文字）

### Added
- **会话租约（ADR-041）：控制面互斥 + opId 幂等 + 忙语义**：`session_leases` 原地升级 `stream_cancels`——有流在跑时控制面命令**接管**（置位旧流取消标志 + 挡住新流 + 等会话静默）；owner 令牌校验（修掉「任何后到者都能清槽」）；`opId` 台账（双击/重试不二次执行）；409 + 结构化 reason（前端分流文案）
- **前端控制面状态（ADR-041 波次 4）**：「回退处理中…」进行中反馈 + 输入/按钮禁用 + opId 幂等键 + 忙文案分流 + 回退横幅不再依赖 `streamStatus`（消除被流状态压住的延迟）
- **快照携带轮状态权威值**（`turn` 字段，ADR-045）：重连/切回会话即校正前端状态
- **回退时回填输入草稿（编辑重发）**：回退到某条用户消息后，该消息（文本 + 图片）自动回填当前会话的输入框——直接编辑重发，不用重新打字；草稿显式写回发起会话（请求期间切走不污染其他会话）

### Changed
- **写侧收口升级为编译期机制（ADR-039）**：`SessionManager` 移除 5 个破坏性写（写路径唯一入口 = 工作集）；`SessionStore` 破坏性写降 `pub(crate)`；`BroadcastingSessionManager` 删除；`SessionState::add_structured_message` → `push_message`
- **压缩/重做同入口**：`compress_session` 改走排他事务；server `SessionService::{delete_message, redo_message, persist_messages, resolve_workdir}` 删除
## [0.5.9] - 2026-09-23

### Fixed
- **工具目录门禁命令漂移（CI 必红 → tag 推送后不出包）**：0.5.8 把工具目录生成器从 core 迁到 server 侧（组件工具也要进目录），同步了 `scripts/gen-tool-catalog.ps1`，但 **CI（`quality.yml`）里内联的旧命令未改**（`cargo run -q -p tianyan-core --example tool_catalog -- --check`）→ tag `v0.5.9` 的 Quality 门禁报 `no example target named tool_catalog in tianyan-core` 必红 → `release.yml` 的 build 因 `needs: quality` 被跳过（**发布不出包**）。修法不是"再记住同步一处"，而是**命令单一来源**：新增仓库级 `.cargo/config.toml` 的 alias（`catalog-check` / `catalog-gen`）承载命令本体（生成器在 server 侧），CI 步骤、`gen-tool-catalog.ps1`、`wsl-ci-parity.sh`、文档一律调别名——换生成器位置只改一处。顺带修 `gen-tool-catalog.ps1` 的 `$catalogPath` 拼接（单段 `"docs\architecture\..."` 在 Linux pwsh 下会得到坏路径 → 分段 `Join-Path`）。判别力实证：注入目录漂移后 `cargo catalog-check` 退 1、`gen-tool-catalog.ps1 -Check` 退 1（正常态均 0）。文档同步：`release-msi.md`（门禁表 + quality 触发描述已过时）+ ADR-037 生成器路径引用
- **`move_entry` 不校验 URI、吞读错误（目标静默缺层）（P1-36）**：与 `list`/`delete` 不同，`move_entry` 入口无 `validate_uri`（非法 URI 直达后端）；且三层内容用 `if let Ok(content)` 读——**非 not_found 的读错误（存储故障）被静默吞**，目标条目缺层且无任何线索。修法：入口补 `validate_uri`（源与目标）；分层读区分 `is_not_found()`（合法缺层，跳过）与其他错误（**上抛**）。判别力：`test_move_entry_validates_uri`（注入"不校验"→ 必红：错误变成后端的"目录不存在"而非入口校验信息）
- **VFS sqlite 后端静默吞错（`exists` 折叠 SQL 故障、`list_directory` 藏坏行）（P1-37）**：`exists` 用 `unwrap_or(0)`——SQL 故障返回"不存在"（上层据此误判条目缺失并跳过/重建）；`list_directory` 用 `filter_map(|r| r.ok().flatten())`——行级损坏彻底隐身（条目"凭空消失"无线索）。修法：`exists` 错误上抛（COUNT 正常路径不返回空行）；`list_directory` 记录跳过行数并 `warn!`（**行为等价、可观测性增强**——该侧无判别测试，如实记录）
- **并行工具结果按完成顺序返回（落库/上下文顺序不稳定，打掉前缀缓存）（P1-31）**：`execute_parallel` 用 `JoinSet::join_next()` 收集 → 结果顺序 = 完成顺序（不确定）——下游按该顺序落库、进上下文、流式推送：历史消息顺序随机，且下一轮请求前缀与上一轮不一致（前缀缓存失效）。修法：按 `calls` 原序回填（HashMap by id）。判别力：`test_execute_parallel_preserves_call_order`（注入"按完成顺序收集"→ 必红：慢调用不再排首）
- **工作集 `append` 自推 seq（绕过写入后与库错位）（P1-34）**：`SessionWorkingSet::append` 用 `last_seq()+1` 自推——库已原子取号（`MAX(seq)+1`）但 `append_message` 不返回；绕过工作集的直写/并发写使自推值与库分配值**错位**（内存水位落后库尾，依赖 `ensure_fresh` 兜底重建）。修法：`append_message`/`append_message_no_fts` 返回真实 `seq`，工作集按返回的 seq 落位。判别力：`test_append_uses_db_allocated_seq_when_bypassed`（注入"自推"→ 必红）
- **快照 GC 在树文件损坏时误删活对象 + 恢复非原子 + 快照写非原子（P1-14）**：① `collect_tree_hashes` 对无法解析/读取的树文件只 warn 跳过——该树引用的对象因"不可达"被判孤儿**删除**（活快照数据丢失）；② `restore_tree` 边写边读对象——写到一半才发现对象缺失，留下半恢复工作区；③ `capture_tree_to` 用裸 `fs::write` 写快照树/缓存（半写即损坏，触发 ①）。修法：① 任一树文件不可解析/读取 → **跳过本轮清扫**（安全优先，待修复后下轮再清）；② 恢复前**全量预校验**对象存在（缺失即中止，工作区未改动）；③ `temp + rename` 原子写（新增 `write_atomic` 单点）。**顺带修复**：`collect_tree_hashes` 把 `{index}.cache.json`（缓存，结构与树不同）当树文件解析——旧行为仅 warn 噪音，保守化后会令 GC 永久跳过；现显式排除。判别力：`test_gc_skips_sweep_when_tree_corrupt` + `test_restore_aborts_before_writing_when_object_missing`（注入修复前口径 → 两条必红）；`test_capture_tree_uses_atomic_write` 为防护断言（原子性不可从外部观测，判别力有限，如实记录）
- **调度器无任务级超时（单任务 hang 拖死全部定时任务）**：扫描循环串行执行任务、`execute_task` 直接 `handler.execute(ctx).await`——某任务 hang（LLM 请求无响应等）会让**整个**定时任务体系停摆（后续 tick 与其它任务全不跑）。修法：任务执行包 `tokio::time::timeout`（默认 `TASK_TIMEOUT_SECS = 1800`，`with_task_timeout_secs` 可覆盖），超时中断该任务、记 `timeout` 语义失败（`last_error` 可追溯）并继续后续任务。判别力：`test_execute_task_times_out_and_records_failure`（注入"超时永不触发"→ 必红：任务 30s 后仍报成功）
- **运行期状态文件非原子写（断电 → 全部任务同时补跑）**：`scheduler_state.json` 用裸 `fs::write`——半写文件被 `load_state` 判为损坏 → 所有任务视为从未执行 → 同时补跑；且损坏文件被静默忽略（诊断样本丢失）。修法：temp + rename 原子替换（Windows 亦为替换语义），损坏时另存 `.corrupt` 保留证据。判别力：`test_state_file_corrupt_quarantined_and_atomic_write`（注入"不另存"→ 必红）
- **工作集并发 `ensure` 双实例（缓存/写收口分叉）**：检查—重建—插入之间无锁（`rebuild` 是 await 点）——并发 `ensure` 各建一个 `SessionWorkingSet`，后者覆盖注册表 → 先返回的实例"脱管"（其后续写入绕过注册表，缓存与库分叉）。修法：以**先入者**为准（`entry().or_insert()`：后到者丢弃自建实例、返回注册表中的那一个）。另修 `sweep_idle` 使用中判定：除"会话锁被持有"外，**工作集实例被外部引用（`strong_count > 1`）也不卸载**（有人 `get` 到 Arc 但未持锁时卸载会造成同类分叉）。判别力：`test_sweep_keeps_externally_referenced_set`（注入"只看锁"→ 必红）；`test_concurrent_ensure_yields_single_instance` 为防护断言——**注入旧口径仍绿**（`join!` 轮询下 `rebuild` 无让出点，旧代码恰好也返回同一实例；真实竞态需多线程 runtime，测试不可稳定复现），如实记录
- **向已删除会话写入静默重建幽灵会话（丢 parent、进主列表、消息可被回忆）**：`append_message` 用 `INSERT OR IGNORE` 隐式重建 `session_meta`——级联删除后仍在跑的子代理 / 流式收尾 / 唤醒轮写入，会凭空造出**根会话**（parent 丢失）并进主列表；消息还进 FTS（`session_recall` 可搜到已删会话内容）。修法：会话必须已显式 `create`（生产路径均已如此：新会话 `resolve_or_create_session`、子会话、定时任务），不存在则返回 `not_found` 拒绝写入。**行为变更**：append 不再隐式创建（测试同步收紧）。判别力：`test_append_to_deleted_session_is_not_found` + 改写的 `test_append_seq_monotonic_per_session`（注入旧口径 → 两条必红）
- **系统/运维路径判定面过窄（归档/评审被重新摘要 + 向量化 → 已退役内容可复活注入）**：`is_operational_path` 只对 Memory 命名空间生效（非 Memory 直接 `false`）——`agent/_archive/learned/*`、`agent/roles/_archive/*`、`agent/learned/archive/*`（软删除与 GC 归档）、`skill/_archive/*`、`skill/_reviews/*.jsonl`（评审记录）全部落网：摘要任务为其生成 L0/L1 + 写向量，向量回填/对账（`collect_indexable_uris`）也收进索引 → 已退役规则/技能可被 `load_relevant_rules` / 记忆检索命中注入。修法：新增全命名空间判定单点 `system_paths::is_system_path`（记忆运维子域 ∪ 各命名空间归档/评审；前缀匹配抽为共用 `path_starts_with`），三处消费面统一接入——SummaryTask 扫描、`collect_indexable_uris`（backfill + reconcile 共用）、`DualLayerRetriever::fused_search_in_namespace` 结果出口（存量向量兜底）。判别力：判定单测（含防前缀误伤）+ 扫描排除 + 对账跳过 + 检索过滤共 4 项（注入"非 Memory 不判"→ 全部必红）
- **意图推断可把检索范围限到无向量的 Session（"上次/对话/摘要"类 query 静默检索为空）**：`infer_target_scope` 的候选序列与关键词表都含 Session，而会话内容不入向量库（ADR-018）——中文高频 query 命中即得空结果且无日志线索（表现为"记忆/经验突然不生效"）。修法：Session 移出候选与关键词表（会话回忆统一走 FTS5 `session_recall`，ADR-017 决策 6）。判别力：`test_scope_inference_never_targets_session`（注入旧映射 → 必红）
- **事件订阅读取失败被折叠为空快照（前端 replace 清屏且无提示）**：`POST /events/subscribe` 以 `unwrap_or(-1)` / `unwrap_or_default()` 吞掉 `last_seq` / `load_before` 错误——会话存在性检查通过后若读取失败，推 `messages: []` 快照，前端 `applySnapshot` 为 replace 语义 → 界面消息被清空且无提示。修法：读错误照常上抛（500，不推快照）。正常路径由既有 e2e 回归覆盖；**该条无判别测试**——http 级无法构造"会话存在但存储读取失败"（如实记录于审查档案）
- **planning 技能提示词残留已删除工具 `lsp`（并漏补新增 `repo_map`）**：v0.5.8 移除 LSP 后提示词未同步——规划阶段会引导模型调用不存在的工具（白跑一轮 + 用户可见失败）。同批清理同类残留：`core/src/lib.rs` 悬空 `[lsp]` doc link、`model/types/tool.rs` 注释、`scripts/wsl-ci-parity.sh` 的 `lsp::` 测试过滤。
- **工具面一致性门禁（防清单漂移，单一事实源 `builtin_tool_names()`）**：新增两条跨 crate 校验测试——① server：`planning` 技能提示词的工具清单必须全部落在内置工具表内（自动解析清单段逐个断言；`lsp` 残留即被本测试捕获——修复前必红）；② core：内置角色工具白名单必须全部已注册（白名单是过滤清单，含未注册名会被**静默忽略**、表现为"角色某项能力凭空消失"）。
- **`run_tests`/`run_project_tests`/`verify_build`/`discover_tests` 接入取消（ADR-036 补盲区）**：此前只有 `execute_command` 走可取消路径，这四条最耗时的工具路径走不可取消的 `execute_command_action`——`cargo test` / `cargo check` 跑 1–10 分钟期间点「停止」无效（"取消无盲区"的声明在工具执行这一处不成立）。修法：执行层 `run_tests_action` / `discover_tests`（3 处探测命令）/ `VerificationGate::verify_build` / `execute_verify_build` 增加 `cancel: Option<Arc<AtomicBool>>` 参数并改调 `execute_command_action_cancellable`；工具层四处从 `session_cancel_flag(session_id)` 取会话取消标志透传（`discover_tests` 顺带补 `session_id` 参数，分发处同步）。测试锁单点化：`CHILD_REGISTRY_LOCK` 从 command.rs 测试私有提升为 `executor::test_support`（共享给新取消测试，防 kill_all 类测试误杀兄弟子进程）。判别力测试：`test_run_tests_interruptible_on_cancel` / `test_verify_build_interruptible_on_cancel`（注入"忽略 cancel"→ 必红：等满命令时长/超时，实测两条均红）
- **段化收缩被误写在持久化失败分支（ADR-035 §2 段化在生产失效）**：`maybe_compress_and_persist` 把 `ws.reshape_after_compression()` 放在 `persist_structured` 的 `Err` 分支内——成功路径（绝大多数）永不收缩，`start_seq` 恒为 0（段退化为完整链、段化收益归零）；失败路径反而推进消费水位，把尚未注入的异步通知误标为已消费。现移入 `Ok` 分支（失败仅告警）。判别力测试：`test_compression_shrinks_working_set_segment_on_success`（注入"不收缩"→ 必红）+ 反向 `test_no_compression_does_not_shrink_segment`
- **审批黑名单/风险分级可被命令包装前缀绕过（ADR-033"黑名单是唯一硬护栏"失效）**：取词只看段首词——`sudo rm -rf /`、`env FOO=1 rm -rf /`、`xargs rm`、`nice dd …`、`bash -c "rm -rf /"`、`"rm" -rf /`、`& rm -rf /` 在 confirm/interactive 下被判 Low 自动放行（默认 relaxed 跳过解释器/元字符检查）。新增取词单点 `executor::command::judged_command_name`（剥 `sudo/env/nohup/nice/time/xargs/xx -c` 等包装与内联解释器，含引号与 PS 调用运算符归一；**剥不出内层时回退原始首词**——`bash script.sh` 这类脚本调用不误拦），黑名单/白名单/风险分级/`prompt_commands` 四处统一走该单点。判别力测试：`test_wrapper_prefix_commands_hit_blocklist`（注入"不剥壳"→ 必红）+ `test_judged_command_name_unwraps_wrappers` + `test_wrapper_unwrap_does_not_overblock`

### Changed
- **VFS 三层语义重定义：简介 · 目录 · 正文（ADR-001 修订）**：L1 从"同质概览"改为**章节目录**——兑现 ADR-001 原始定位（"内容导航"）；多文件技能 = VFS 目录节点（成员目录消费时现遍历，**零生成**，不引入新实体）。四项落地：① `vfs_list` 条目补 L0 简介（"现遍历成目录"，零新增查询）；② 叶节点 L1 = 结构化目录（`SummaryEngine::generate_overview`：一次 LLM 调用分节 + 每节摘要 + 锚点 → **程序按标题/锚点定位回填行号**，LLM 不报行号；短内容"直用"保持；**目录为默认输出**——仅代码/脚本/数据表等无法分节的形态降级为精炼概览；长度守卫沿用；解析/定位失败降级）；③ **L2 不再自动加载**（`ContentLoadStrategy`：>0.6 → 简介 + 目录、≤0.6 → 简介；目录渲染 markdown 附行号）；④ `vfs_read` 支持 `offset/limit` 行范围取段（正文默认头部截断 2000 行/50KB + "使用 offset 继续"——顺带收口正文无上限倾泻）。**前端同步**：记忆/知识面板层级标签 L0/L1/L2 → **简介/目录/正文**，L1 目录 JSON 渲染为可读列表（`lib/vfs-index.ts`，与后端 `render_doc_index` 格式对齐——目录不再原样裸露 JSON）。**不破 chunk 禁令**：章节是读取视图（目录条目 + 行号 range），L2 仍为单一完整文本、不独立索引（REJECTED #4 补边界澄清）；schema 与检索机制零改动。判别力：+11 测试；`pipeline` rules/memories 夹具补 L1 即"L2 不自动加载"的行为变更证据
- **`task_status` 列表瘦身（370KB 级全量 dump 治理）**：列表模式（无 `task_id`）对每个可见任务 `serde_json::to_value(t)` **全量序列化**——`result`（子代理完整报告）/ `output_tail` / `log_file` / `result_path` 等重字段全带，真实使用中产生 **369–375KB** 结果（三次调用实测；另有 `execute_command` 443.9KB 历史条目同证"结果侧规模失控"）；而"超大文件"类路径（工作区读取 / VFS 内容，最大 43KB）反而全在安全线内。修法：列表返回**定位用精简条目**（id / kind / status / 描述截断 360 字节 / 时间；失败任务附截断 error；命令任务附 command 截断 + ready）——完整字段只在 `task_id` 详情查询返回；**默认最近 20 条**（`limit` 可调、上限 100；超出附截断 note）。预期 370KB → 2–5KB，**信息不丢**（列表定位 + 详情取全，与 read_file 50KB 截断先例同模式）。判别力：3 条新测试对旧实现 **3/3 必红**（`test_task_status_list_is_compact` / `test_task_status_list_limit_recent_first_and_hint` / `test_task_status_list_command_entry_is_compact`）；`test_task_status_detail_keeps_full_snapshot` 锁定"详情仍全量"契约
- **发布门禁联动：release 依赖 quality（门禁红不再出包）**：`release.yml` 新增 `quality` job（复用 `quality.yml`，后者加 `on: workflow_call`）且 `build: needs: quality`——此前两工作流各自由 tag 触发、互不阻塞，"tag 推送时门禁必红但 MSI 已构建上传"即 0.5.7 实发事故形态。quality 门禁同步补入**集成测试层**（`cargo test --workspace --exclude tianyan-tauri --test "*"`，含 HTTP 级 e2e）——此前只在本地 `test.ps1 integration` 覆盖，0.5.8 记录的"三处 e2e 断言失效长期未被察觉"即该缺口所致。

- **记忆提取与技能复审残骸清理（ADR-017 收敛补完）**：ADR-017 早已决策"不再有记忆提取任务"，但提取器组件与接线残留：`core/src/memory/`（`MemoryExtractor`/`ExtractionConfig`/`DEFAULT_EXTRACTION_PROMPT`，零生产调用）、`TaskContext.memory_extractor`、`SessionState.pending_memories` 空转字段、`AppState::create_memory_extractor`。同类：`TaskContext.skill_reviewer` 亦为字段级零消费（无任何任务读取；`SkillReviewer` 组件本身在 `/api/v1/skills` 复审端点在用——只删字段与传参，保留组件）。两者现全部删除；`format_memory_as_markdown`（记忆写入格式化，唯一消费方 EvolutionTask）迁入 `evolution_task.rs`。**记忆写入唯一通道 = 演化任务**（AGENTS.md / module-descriptions / module-map / module-relationships / system-architecture 同步）；`TaskContext` 新增 `session_recall` 字段（增量采集装配）
- **`[memory]` 六个零实现配置键清理**：`max_session_memory` / `max_long_term_memory` / `importance_threshold` / `consolidation_interval` / `decay_rate` / `verify_preferences` 删除（零实现；`auto_consolidation` 有实现并保留——`MemoryConfig` 收敛为单字段）；示例配置与 GUI（MemoryTab / config-transform / types / 契约 fixture / mock）同步。旧配置文件残留键由保存路径"段保全"原样保留，不破坏兼容

## [0.5.8] - 2026-09-21

### Added
- **新增 `repo_map` 工具——仓库结构地图（引用度排序；工具数 33 → 34）**：跨文件 tree-sitter 符号骨架，按「被引用次数」排序，**一次调用替代多轮 grep 试探**（模型按需自取，与 `symbol_outline` 同型）。每行 `路径:行 种类 名称(外部引用数)`；`focus` 聚焦关键字子图、`path` 限定子树、`max_tokens` 控预算（缺省 1000，硬上限 4000）、`include_tests` 缺省排除测试文件。**零外部依赖、零常驻进程**（与已移除的 LSP 路线相反）。**引用度是文本级近似**（不做名称解析：宏展开/重导出/动态分发不可见；注释与字符串不计入——靠 tree-sitter 语法节点过滤），工具描述已显式声明「精确影响面请改完跑 `verify_build`」。实现：`executor/repo_map.rs`（扫描 + 聚合 + 渲染 + 内存 LRU 指纹缓存）+ `symbols::symbol_index`（一次解析同时产出定义与标识符计数，避免重复解析）；缓存按仓库根 + `(路径, mtime 毫秒, size)` 集合哈希失效，只缓内存（运行时结构缓存，不落盘、不进 VFS）。测试 20 个（判别力覆盖：注释/字符串不计引用、测试文件默认排除、focus 压过引用度、预算截断、缓存命中与三类失效、沙箱拒绝、缺省归属会话工作目录）
- **独立 server 端口可配（`TIANYAN_PORT`）**：`server/src/main.rs` 由 `ServerConfig::default()` 改为 `ServerConfig::from_env()`——不设该变量时行为完全不变（默认 `127.0.0.1:3000`），设了则覆盖端口（非法值警告并回退默认）。动机：本地 3000 常被运行中的桌面应用占用，GUI e2e 需要一个不与之冲突的端口；顺带让独立 `tianyan-server` 的用户可换端口。解析抽为纯函数 `from_port_str` 并附判别力测试（合法 / 带空白 / 非法 / 空串 / 越界 / 缺失）

### Changed
- **GUI e2e 后端不再使用 3000**（`gui-vite/playwright.config.ts` 的 `E2E_PORT`，默认 3099，`TIANYAN_E2E_PORT` 可覆盖）：此前 e2e 与桌面应用抢同一端口，而后端条目 `reuseExistingServer: false` 会因端口冲突失败——等于「想跑 e2e 就得关掉自己的应用」（并掐断正在进行的会话）。vite 经 `TIANYAN_API_TARGET` 代理到 e2e 端口；`scripts/test.ps1` 的端口预检同源读取，避免两处默认值漂移
- **`ask_user` 参数收敛为单一形态（破坏性变更，对齐 DSH `ask_user_question`）**：`AskUserParams` 此前并行提供顶层 `question` + `options`（单问题快捷）与 `questions[]`（多问题分步）**两种写法**——同一意图两套 schema，且 `question` 是「必填却在 `questions` 形态下被忽略」的字段。**形态分叉是模型生成工具参数的主要抖动源**（同一份意图要在两套结构间选写法；实测该工具的参数生成失败全部集中于此——`options` 被退化成「字符串化的 JSON」）。现收敛为：**只有 `questions` 数组，单个问题 = 长度 1 的数组**。同步面：core schema（`AskUserParams`）/ 前端解析（`parseAskUserQuestions` 删除单问题回落分支）/ e2e 夹具（`mock-llm.mjs`）/ 测试夹具（`agent_ops_tests`、`loop_tests`、`agent_core` 测试辅助）；新增「旧扁平形态必被拒」判别力测试。`/chat/answer` 回答通道结构不变
- **`todo` 参数收敛为单一形态（破坏性变更）**：删除 update/delete 的「单条快捷形态」（顶层 `id`/`title`/`description`/`priority`/`parent_id`）——要改/删**单条也放进数组**（长度 1），与 `ask_user` 同型收敛；create 早已收敛（只接受 `todos`）。顺带修掉一处「实现的功能被 schema 藏起来」：`list` 实际支持 `status`/`goal_id` 过滤，但这两个字段的 schema 描述写的是「update 单条形态」→ 现**语义单一化**为 list 过滤专用并写进描述（此前无文档、无测试覆盖）。新增判别力测试：旧单条形态（`{"operation":"update","id":…}`）必被拒 + 数组写法（长度 1）可用 + list 过滤回归
- **组件工具 schema 单一事实源 + 纳入工具目录**：`todo`/`goal`/`schedule_task` 的 schema 从**手写 `json!{}`** 改为 `from_schema::<T>`（schemars 派生）——字段/枚举/必填随 struct 自动同步（手写版无编译期保证：`todo` 的单条形态与 `goal` 的 `status` 一词两用正是从这种土壤里长出来的）。为不丢枚举约束，`TodoStatus`/`TodoPriority`/`GoalStatus` 补 `JsonSchema` 派生；`todo`/`goal` 的参数改**类型化枚举**（非法值在参数解析阶段即被拒，不再靠运行时字符串解析）。顺带消除 `goal` 的 `status` 一词两用（update 设置 / list 筛选 → 现只表示 update 的设置值，list 返回全部）。**工具目录权威生成器迁至 server 侧**（`server/examples/tool_catalog.rs`；渲染逻辑抽为 `core::agent::tool_catalog`，`core/examples/tool_catalog.rs` 删除）——此前生成器在 core，故这三个组件工具**不在目录内**（既无文档覆盖、也无 freshness 门禁）；现目录覆盖全部 **33 个工具**，门禁同步覆盖
- **`run_tests` 拆分（破坏性变更）——「显式命令」与「项目探测」不再是一个参数的两种写法**：此前 `RunTestsParams` 六个字段**全可选**，`command`（显式命令）与 `framework`/`suite`/`filter`（探测构造）表达**同一意图**，靠「command 优先、缺省才探测」的隐式优先级共存。现按单一职责拆为两个工具：`run_tests`（**`command` 必填**，跑给定命令）与 **`run_project_tests`**（探测项目类型 → 构造命令；零必填，最常用场景零参数）。顺带清理同类残骸：`run_tests_action` 内嵌的「显式/探测」二选一（拆分后其探测分支已无人使用）→ 只接受命令字符串；`resolve_run_tests_command` → `resolve_project_test_command`（去掉 `command` 分支）。目录 33 → **34 个工具**；测试同步（缺 command 现为参数无效 / 未知项目类型明确报错 / `filter` 注入拦截归 `run_project_tests`）

- **移除 LSP 集成（破坏性变更）**：`lsp` 工具与其整个 `core/src/lsp/` 模块（服务器注册表 + 自研 JSON-RPC 客户端 + 诊断存储，7 文件）、`lsp-types` 依赖、编辑后诊断附加链路一并删除；工具数 **34 → 33**。依据为真实调用数据：17,599 次工具调用中 `lsp` 仅 **2 次且两次全部失败**（`rust-analyzer 不可用`）；2,312 次编辑结果附带的 `diagnostics` 字段 **100% 是空数组**（服务器只在 `lsp` 工具路径启动，编辑/验证路径永不触发）；服务器池无空闲回收（仅 `LspClient::drop` 杀子进程，而池持 `Arc` 永不 drop）⇒ 一旦调用成功即常驻占 CPU，与「通用助手」定位不符。决策依据与替代路线（按需 `repo_map`）见 `docs/architecture/code-intelligence-routes.md`；两个内置角色白名单中的 `lsp` 条目同步移除（白名单过滤对不存在的工具名本就静默忽略）
- **`grep` 参数收敛（12 可选 → 9）+ `output_mode` 类型化**：删 `line_number`（默认 true，且实测每次调用都被显式传 true——零信息量）、`before_context`/`after_context`（与 `context`（`-C`）语义重叠，实测从未使用）；`output_mode` 由字符串改类型化枚举（非法值解析期即拒，取代执行器运行期的「输出模式无效」）。顺带清除搜索实现残骸 `before_buf`（贯穿三处从未使用）

- **`repo_map` 排序质量修正（真实仓库实测驱动）**：首次在本仓库实测（416 文件 / 5753 符号 / 冷扫描 ~2.7s / 缓存命中 114ms）发现地图顶层被「通用名」淹没——前 20 行全是 `path(1100)` / `name(1099)` 这类 getter 与 trait 方法。三层修正：① **方法不进地图**（`symbols` 把 Rust `impl` 块内 `function_item` 正确标记为 `SymbolKind::Method`，与既有的 Python `class_definition` 判定同型）——地图回答「仓库由哪些构件组成」，构件是模块 / 类型 / trait，而不是 getter；② **通用名过滤**（定义次数 ≥ 6 剔除：`name` / `impl` 回退名等，它们是多个互不相关的同名方法）；③ **通用方法名过滤**（短 + 全小写 + 无下划线的函数名——其引用多来自标准库/依赖的同名 API：`.path()` / `.len()` / `.entry()`）。另：引用数改为 `全局出现次数 − 定义次数`（真实使用次数），并加 **kind 权重**（类型与模块 ×2）。修正后顶层为 `Module content(787)` / `Module vfs(711)` / `Enum TianyanError(254)` / `Struct TianyanUri(233)` 等真实构件。测试 24 个（+4：通用名过滤、通用方法名过滤、方法排除、类型优先）
- **构建配置：关闭增量编译（`[profile.dev] incremental = false`）**：`target/debug/incremental` 随每次编译会话新增目录且旧目录永不回收——2026-09-21 实测累积 **1203 个会话目录 / 179 GB**（74% 为 3 天前死数据），曾致 F: 盘写满、编译报 `os error 112`；清理后释放 155.9 GB。本项目工作流以「频繁全量编译 + 测试」为主（agent/CI），增量收益小、膨胀大；需要增量调试时用 `CARGO_INCREMENTAL=1` 临时覆盖。（`[profile.dev] debug = 1` 已为现状，未改动——再降会牺牲 panic 回溯行号。）

- **`repo_map` 重名度阈值校准（6 → 8）+「精确语义」路线复评否决**：首次用评估探针在真实仓库量化排序阈值（`core/examples/repo_map_probe.rs`，8 段诊断：定义次数分布 / 阈值敏感度 / 误伤候选 / 预算覆盖度 / 地图全文，可在任意仓库复跑）。发现 `config`（定义 7 次 / 被引用 **1028** 次）、`uri`（7 / **925**）、`error`（7 / **472**）三个核心模块被阈值 6 误判为「通用名」剔除——它们的 7 次定义是「`mod` 声明 + 模块文件」结构的必然结果，而非该阈值要挡的「互不相关的同名方法」（对照 `name` 1099 次 / `path` 1102 次定义）。阈值 8 / 10 / 12 / 20 的 top-10 实测完全一致（已收敛）⇒ **8 是拐点**。同步加边界判别力测试（定义 `MAX−1` 次的核心模块保留、`MAX` 次被剔除）。**另复评「精确语义」路线（`ra_ap_*`）：实测否决**——依赖 **+181 个包**、三轮构建全部失败（`unicode-ident` 版本冲突 → `salsa 0.28.4` 移除 `plumbing::HashEqLike::hash` → `salsa-macros` 生成代码不匹配）、MSRV 1.98 超本机 1.97.1、且仅覆盖 Rust（天演 5 语言）；对症的「限定名」中间路线记为备选（未实施，待真实使用数据）。详见 `docs/architecture/code-intelligence-routes.md` §10

### Docs
- `config.example.toml` 删除已下线的 `[agent] shortlist_tools` 残留（工具短路选择 G1 回滚后遗留）——顺带对示例配置做**全键漂移扫描**（`tomllib` 解析 56 个键逐一比对源码：0 漂移）；清理 `target/debug/incremental` 30 个历史目录（释放 3.3 GB）
- `docs/architecture/code-intelligence-routes.md` §10 二次评估（阈值校准数据 + `ra_ap_*` 实测否决 + 限定名备选 + 探针用法）

### Fixed
- **三处 e2e 断言失效（既有漂移；CI 不跑 e2e，故长期未被察觉）**：① `chat.spec.ts` 把 `POST /chat/stream` mock 成 SSE body，而该端点自 ADR-028 已收敛为「开关」（返回 JSON）、前端用 `response.json()` 解析 → 助手回复断言**恒红**（改走历史消息路径；流式端到端归 `real-chat.spec.ts`）；② `real-workspace-session.spec.ts` 同样按 SSE 文本解析响应取 `session_id`（改为按 JSON 解析）；③ `session-page.spec.ts` 仍断言「暂无会话」空态，而该空态已随工作区分组引入被移除（改为断言「默认」分组可见 + 该文案计数为 0）。判别力：旧写法临时探针 1 failed；修复后完整套件 36 passed
- **vite dev 的 `/health` 代理此前从未生效**：该条目被误嵌在 `/api` 的配置对象**内部**，而 http-proxy 只识别 proxy 的**顶层**键——关于页版本展示 / 连接测试在 dev 模式下因此不达后端
- **文档漂移**：`/chat/stream` 仍被描述为「流式聊天 (SSE，含 chunk_type)」（`module-descriptions`、`system-architecture` 数据流图），与其「开关」语义矛盾；「独立 server 固定 3000 / 不支持改端口」的强断言同步为「默认 3000，`TIANYAN_PORT` 可覆盖」（AGENTS.md、README、troubleshooting、refactoring-practices、module-descriptions）

- **`execute_command` 就绪探测配置不再静默降级**：`ready` 配了但未给 `background:true` 时**旧行为静默忽略**（同步路径不读 `ready`，长驻服务一路阻塞到命令超时）；`ready:{}`（`port`/`pattern` 皆缺，含 `pattern` 空串）**旧行为探测永不满足**，静默等满超时（默认 300s）才报「就绪探测超时」。现由 `build_ready_spec` 单点校验（置于审批与执行之前）：缺 `background`、或缺 `port` 与 `pattern` → `参数无效`；探测总超时默认 **300s → 60s**（`DEFAULT_READY_TIMEOUT_MS` 单点）

## [0.5.7] - 2026-09-20

### Fixed
- **嵌入服务非标准 usage 形状导致语义检索全线失败（用户实测 `search_vfs` 报错）**：DashScope `text-embedding-v4` 兼容端点只回 `usage.total_tokens`，而 async-openai 0.34 的 `EmbeddingUsage.prompt_tokens` 是**必填**字段（无 `#[serde(default)]`）→ 类型化反序列化在**库内部**失败（`missing field 'prompt_tokens'`；报错列号落在 JSON 解析终点，故「向量看着完全正常」的假象）→ 向量被整次丢弃。影响面：`search_vfs` 语义检索、知识库导入向量化、L0/L1 摘要向量、`DualLayerRetriever` 检索、记忆写入向量化。修法：embedding 绕开库类型化（手写 `POST /embeddings`；复用同一 http client / headers / `RetryPolicy` / `classify_http_status` 单点，**不新增请求封装层**）+ usage 宽容解析（缺 `prompt_tokens` 以 `total_tokens` 兜底）。附**成因锁定测试**（断言库类型化路径在该形状上必失败——上游修复后该测试转红，提示可回归类型化）
- **Markdown 列表渲染凭空多空行（用户报告：二级无序列表 / 有序列表）**：hast 会给含块级子元素的 `li` 在首尾插入 `\n` 文本节点（嵌套列表的「文本 → `<ul>`」之间、loose 列表的 `<p>` **前后**），而 U4 的 `[&_li]:whitespace-pre-wrap` 把这些 `\n` 渲染成**整行空行**——嵌套列表块高翻倍；loose 有序列表的前导 `\n` 更让 marker（`1.`/`2.`）与正文分成两行。修法：pre-wrap 只落在**不含块级子元素**的 li（`li:not(:has(p,ul,ol,pre,blockquote,table,hr))`）；含块级子元素时其段落软换行仍由 `[&_p]` 保证。浏览器实测：嵌套列表 248→121px、loose 有序列表 345→124px（每项 marker 行 47px→0）

### Added
- **provider wire 方言单点（ADR-038）**：各「OpenAI 兼容」实现的字段级差异收敛为**单一描述符** `ProviderDialect`（思考字段名 / 缓存命中字段 / 思考参数形态 / 嵌入 usage 形状），构造时 `resolve_dialect()` 解析一次并缓存、请求路径零判定；`DialectPreset` 预设表（`openai_compatible` / `deepseek` / `dashscope` / `ollama` / `custom`）——**新增服务商 = 加配置不改代码**（OCP 判别测试：假想 provider 零 Rust 改动接入）。粒度两级：provider preset + `ModelEntry.thinking_param` 模型级覆盖（Qwen 思考族差异是模型级，provider 级表达不了）。分层纪律：**静默失败项**（`thinking_field` / `thinking_param`）必须显式可配；**可见失败项**（`cache_field` / `embedding_usage`）声明首选 + 容错兜底（避免把「可见失败」改造成「配错就静默丢数据」）

### Changed
- **apply_patch 路径口径统一（ADR-009 补记）**：绝对路径按字面归一后使用（**不再拒绝**，与 `apply_edit` / `read_file` / `write_file` 一致）；安全检查与落盘**同源**——registry 与 executor 共用唯一定点 `patch_targets`（同一 `parse_patch` + 同一 `resolve_patch_path`），删除第二套路径提取 `collect_patch_paths`（其一致性此前只能靠人工维持，**那才是「拒绝绝对路径」想收窄却收窄不了的分歧面**）。`..` 仍在解析处直接拒绝（比白名单判定更早的深度防御，覆盖未经 `check_path` 的调用方）。顺带修正：LSP 诊断改传归一后的绝对路径（store 按绝对路径索引，此前传补丁原文的相对路径永远命中不到）

### Docs
- ADR-038 provider wire 方言（新建）+ ADR-009 补「路径口径统一」+ module-map / AGENTS.md 导航 / `config.example.toml` 方言与 `thinking_param` 示例
- **CI 产物同步**：`apply_patch` 工具描述补路径口径后重新生成 `docs/architecture/tool-catalog.md`——freshness 门禁在 tag 阶段抓到（本地手工跑 `cargo fmt` / `clippy` 不覆盖该检查）。已在 AGENTS.md「常见陷阱」标注该纪律，并把 `.\scripts\test.ps1 lint` 定为验收入口
- `scripts/test.ps1` 的 clippy 补 `--all-targets`（与 CI 同范围，消除「本地绿 / CI 红」——此前 `f67b642` 即该差异所致）

### 回归保护
- core **1374**（+27）· 前端 **424** · `cargo check --workspace --all-targets` / fmt / clippy（`--all-targets`）干净 · 判别力：方言基线等价（阶段 0 锁定后原样通过）· 嵌入成因锁定 · OCP 零代码接入 · 检查产物 == 写入位置

## [0.5.6] - 2026-09-20

### Fixed
- **任务取消「假成功」（用户实测 0.5.5 安装后）**：`task_cancel` 只路由到委托任务表，对**命令任务**（后台命令/长驻服务）静默 no-op 却返回成功——面板任务卡片卡在「运行中」不消失（取消了个寂寞）。修法：**双表路由**（先委托表，否则命令表并 kill 进程树；两表都无 → 明确 `not_found`，不再假成功）。新增 2 测试（命令任务真进 Cancelled / 未知 id 报未找到）
- **工具目录跨平台 freshness 假红（CI 必红项）**：`tool_catalog --check` 的平台归一化用**未转义**提示词模板替换，而产物表格把描述里的 `|` 转义为 `\|`（PS 系提示含 `&& / ||`）→ Linux（CI）比较时误报漂移（Windows 同平台两侧同文本而侥幸通过）。修法：归一化同时替换 `\|` 转义形态 + 判别力测试覆盖两种形态
- **Linux/CI 测试互斥（Quality 恒红根因）**：`kill_all_running_children` 按全局注册表杀全部子进程（生产语义正确），并行测试下误杀兄弟测试的命令 → Linux 上 2 条测试失败（Windows 侥幸绿）。修法：15 个「启动真实子进程/操作注册表」测试加互斥锁（串行，其余保持并行）→ Linux 复刻全绿

### Added
- **命令执行底层可配（ADR-037 `[executor].shell`）**：shell provider 单一事实源（`ShellSpec`：执行信息与提示词同源，杜绝「配置了 A 提示还说 B」的漂移）——`auto` 探测（Windows pwsh→powershell / Unix bash→sh，命中记绝对路径）+ 显式枚举（`pwsh`/`powershell`/`cmd`/`bash`/`sh`）+ `custom` 逃生舱（`shell_program`/`shell_args`/`shell_hint`）。找不到可执行**明确报错不静默回退**（静默回退会让用户以为在用 A 实际在用 B）；提示词随配置动态化（PS 5.1 明确标注不支持 `&&`/`||`）；**PS 系输出编码注入**（`[Console]::OutputEncoding=UTF8`——修 git/rg/cargo 中文输出乱码）；切换代价（一次前缀缓存 miss + 一次主动压缩）在配置注释中明示
- **`write_file` 目录语义**：新增 `create_dirs` 参数（默认 `false`）——父目录不存在时**默认报错**并回喂修法指引（"如确需新建目录，请重新调用并传 `create_dirs=true`"），**不自动创建**（防路径写错时静默「凭空多出一棵树」）；显式 `true` 时创建父目录后写入。`apply_edit`/`apply_patch` 不暴露该开关（语义上文件/工程结构已存在）

### Docs
- ADR-037 shell provider（决策固化）+ ADR-009 补「写入目录语义」+ AGENTS.md 导航更新
- `scripts/wsl-core-test.sh`：Linux 复刻脚本改**按模块分批**（本机 WSL 一次性跑全量会让实例崩溃 `Wsl/Service/E_UNEXPECTED`；分批稳定且覆盖全量 1347）

### 回归保护
- core **1347**（+3）· Linux 复刻分批 **1347** 全绿 · `tool_catalog --check` 两侧一致 · fmt / clippy 干净

## [0.5.5] - 2026-09-19

### Fixed
- **取消粒度（用户实测「停止按钮有时按了没反应」，ADR-036）**：取消置位链路此前已统一，但响应侧只有同步检查点（3 处），三处 await 阻塞盲区不可取消——A. LLM 请求在飞（等响应头；长思考模型 10–30s+）；B. 上下文组装/压缩（检索/压缩 LLM 调用无取消传导，15s 延迟实证）；C. 流式 recv 间隙（检查点在 `rx.recv()` **返回之后**——无新 chunk 时取消永不生效）。修法（统一语义「drop 即取消」）：新增 `agent::cancel` 等待原语（`wait_cancelled` 50ms 粒度 + `cancellable` 竞争，**预置位快速路径不启动新工作**），五处等待点统一套用（流式请求发送 / 流式 recv / 组装 / 压缩轮前+轮末 / 非流式请求）；model producer 补 `tx.closed()` select（接收端 drop → 立即退出并断连，旧实现挂到下一块数据或 read_idle）；**收尾语义零新增**（interrupted 前缀落库 / `Cancelled` / 跳过压缩，不回改已完成轮结果）。判别力实证：recv 等待间隙取消（旧实现挂死）· producer 断连（旧实现等 read_idle=30s）· 轮末取消跳过压缩（旧实现必红）——修复前全红、修复后全绿
- **长驻服务卡唤醒（用户报告「启动后端服务+两个测试，因服务存续导致永远不唤醒收尾」）**：就绪即完成（B 方案）——`CommandTask.counted` 新字段 + `release_wait_count`（就绪/探测超时释放待完成计数、幂等、触发唤醒）；终态递减只对 counted 任务。长驻服务不再算「待完成」，唤醒正常收尾
- **轮级失败持久横幅（LLM 请求失败不再「莫名中断」）**：error 事件置位会话级 `turnErrorBySession`（纯前端内存态），输入区上方持久横幅「上一轮中断：{原因}」+ 手动关闭 + 发送新消息自动清除

### Added
- **前端「正在停止…」过渡反馈**：点击停止 → 后端收尾完成（`turn_state idle`）或端点返回 `no_active_stream` 之间，横幅 + 停止按钮禁用态（`stoppingBySession` 纯内存态 + 20s 兜底）

### Docs
- ADR-036 结构性取消（决策固化）+ REJECTED #21（否决「取消 = abort 整个轮 future」——丢失收尾语义）+ AGENTS.md 导航更新

### 回归保护
- core **1332**（+10：cancel 原语 7 + recv 等待取消 + producer 断连 + 轮末跳过压缩）· 前端 **423**（+2）· fmt / clippy / tsc / prettier 干净

## [0.5.4] - 2026-09-18

### Fixed
- **多会话流式串扰（用户实测）**：store 的 `setMessages` / `deleteMessagesFrom` 把"写到哪里"隐式绑定到 `currentSessionId`——切会话加载历史 / 回退操作的 `await` 期间跨越用户切换时**写入错误会话**（实测症状：切进当前会话时刷出另一会话的流内容；数据库无污染，纯前端 store 层）。修复（写入寻址显式化）：删除 `setMessages`（唯一写入路径 = `setSessionMessages(sessionId, …)`）；`deleteMessagesFrom` 加会话 id 参数；懒加载收口 `loadSessionHistory(sessionId)`（唯一入口：双重检查 + 流式中不覆盖，与快照同规则）；回退/重做在发起时捕获会话 id 写回。`updateLastMessage` 加 role 守卫（只写最后一条 assistant——注释与实现漂移纠正）。判别力实证：3 条红测试（慢加载切换污染 / 回退中途切换写错 / 末条 system 增量污染）修复前全红、修复后全绿

### Docs
- **任务持久化边界澄清（防漂移）**：命令类任务（`CommandManager`）**有意不落 SQL**（进程内保留、重启即清空，属预期——长会话任务全部落库会争夺注意力）；任务面板**有意仅显示当前会话**、不做跨会话聚合。落点：ADR-026 §4/§5「D 边界澄清」、ADR-013 交叉引用、module-map、三处代码注释（command.rs / coordinator.rs / AgentTasksPanel.tsx）

## [0.5.3] - 2026-09-18

### Fixed
- **跨会话压缩摘要串号（用户实测取证）**：会话 B 的压缩点摘要混入会话 A 的整段历史并落库，此后每轮被注入模型上下文。根因：`ContextCompressor.cached_summary` 是**进程级**可变状态、不按会话隔离——A 压缩后缓存其摘要，B 压缩把它当 `existing_summary` 增量合并。修法（数据源单一化）：删除 `cached_summary` / `cacheable_summary`（压缩器变为无会话状态），已有摘要改由调用方从**当前会话链最后一个 `compression_marker`** 提取（`ContextPipeline::extract_marker_summary`，剥展示包装）后显式传入；`compress()` 恒走全量摘要；空摘要语义保留（空结果不落库 → 天然不会成为「已有摘要」）。判别力实证：`test_cross_session_compress_does_not_reuse_previous_summary` 修复前红、修复后绿。同型「进程级共享可变状态」复核：`cached_soul` 全局单例（语义正确，无须按会话）、`injectable_context` / `injectable_snapshot` 已按会话（会话头持久化，ADR-012）、`pending_approval_fingerprints` 仅审批面板展示不进模型上下文。历史污染摘要按用户指示**保持原样**（未清理）
- **T1 审计批次（系统性审查 13 项）**：
  - **T1-6** `apply_patch` 模糊定位下静默删改 → 删除行内容校验（位置敏感守卫）
  - **T1-9** MCP 连接健康检查「在册≠可用」→ 真探活 + 死连接自动重连
  - **T1-10** `POST /chat/stream` 同会话并发未保护 → 重复发流返回 409（检查与插入同锁原子），不再覆盖取消槽（「停止」失效 + 两轮并发写同一会话）
  - **T1-12** 删会话残留快照目录 → 清理 + GC 清理空会话目录
  - **T1-13** `doc_load` 统计不落库 → 落库 + 刷盘扣减
  - **T1-14** LanceDB 查询默认 top-k=10 静默截断 → 显式 `limit`
  - **T1-15** 工具写入非原子（崩溃留半截文件）→ 临时文件 + rename 原子替换（`write_file` / `apply_edit` / `apply_patch` 三条路径）
  - **T1-16** 写类工具风险定级可被工具选择绕过 → 统一关键路径 High
  - **T1-17** 会话加载单行损坏废整个会话 → 逐行容错
  - **T1-18** 向量与内容可能失配 → 对账通道（缺索引重建 + 孤儿点清理），接入 GcTask
  - **T1-19** `trace_spans` 无界增长 → 按保留窗口清理
  - **T1-21** 端口变化后前端事件流不重连 → 重建 EventSource
  - **T1-22** web 响应 UTF-8 截断导致整个 fetch 失败 → 按字符边界容错
- **T2**：web 结果缓存加上限（256 条，淘汰最旧）· 单行超长输出的头/尾截断不再退化为零内容
- **CI（Linux / WSL 复刻门禁）**：修复 3 个只在 Linux 暴露的测试失败（`~` 展开落在测试黑名单、快照 hash 缓存撞同 mtime+size、`kill -9 -<pgid>` 返回成功但进程仍存活）→ `kill_process_tree` 三重保险（组 → 进程 → 子进程 pkill）+ 取消/超时 `child.wait()` 2s 兜底 + 等待改 `try_wait` 轮询；`hide_console_window` 的 `mut` 按平台裁剪（修 Linux clippy `unused_mut`）

### Changed
- **质量门禁改为 tag / PR 触发（用户要求「只有打 tag 才编译构建」）**：`quality.yml` 此前 `on.push.branches=[master]` 每推一次都跑 fmt/clippy/test/前端检查；现与 `release.yml` 一致改为 `push tags v*` + `pull_request`——**master 推送不再触发构建**
- 删除 `skills/learning` 死代码（~1100 行）——无生产消费方，且弃用分支会覆盖写销毁技能
- agent 契约漂移三处修正：`rollback_session` 文档分工 / 删死 API `has_pending_approval` / 删无效 `background` 参数
- 回归保护：core **1321** · server **166**（1 ignored）· mcp **18**；clippy 0（workspace 全目标）/ fmt 干净；判别力实证 T1-10 / T1-15 注入后转红（见各提交说明）

## [0.5.2] - 2026-09-17

### Fixed
- **退出卡死（用户报告）**：点托盘退出后图标与进程残留（任务管理器剩 webview + cargo 子进程），只能强杀；此前"后台任务跑着时退出"同款。根因三条链：① 关停只置位 `shutdown_flag`，而它的唯一消费者是 `/tasks/stream`——正在跑 agent 轮的 `/chat/stream` 不读它 → axum 优雅关停死等活跃连接；② `server_handle.await` 与 tauri `rt.block_on(supervisor)` 均无上限 → 监督循环不结束 → `app_handle.exit(0)` 根本不执行；③ Windows 无 Job Object 绑定时父进程退出不带走子进程。修法：关停先 `cancel_all_active_turns`（遍历会话取消槽全部置位，跑到一半的命令被杀）→ `kill_all_running_children`（前后台子进程按进程树统一清理，全局注册表 + `ChildGuard` 自动注销）→ server 侧 5s / tauri 侧 10s **超时兜底**，保证一定能退
- **「停止」无法中断正在跑的命令（用户报告）**：取消检查点只在轮顶/chunk 循环，工具执行（`child.wait`）完全不读取消标志。修法：`execute_command_action_cancellable(..., cancel)` 三路竞争（正常退出 / 超时 / 取消），取消即杀进程树并返回「命令已取消」（与 timeout 分开）；工具层从会话取消槽取标志（`session_cancel_flag`）
- **刷盘先清零后落盘（T1-11）**：`usage_stats::flush` 先 `swap(0)` 清空计数器再落库，失败即丢整批统计；`trace::flush` 同形态。改为「读快照 → 落盘成功 → 才扣减（`fetch_sub`）」；trace 失败把 span 放回缓冲
- **CI（quality.yml）Linux 构建失败**：lance-encoding 的 build script 找不到 protoc（release.yml 有、quality.yml 漏配）→ 补 `arduino/setup-protoc@v3`

### Changed
- 回归保护：core **1308**（+5 回归）· server 164 · tauri 13 · mcp 16 · 前端 414；clippy 0（workspace 全目标）/ fmt 干净；判别力实证 4 处（取消注入 / 注册注入 / T1-11 两注入）

## [0.5.1] - 2026-09-17

### Fixed
- **分段加载跨页「调用|结果」分裂（用户实测发现）**：50 条硬切的分页边界约 **50%** 概率切在工具调用与其结果之间（全链 4633 条：92 个页界 46 命中）→ 含结果的页缺调用、含调用的页缺结果 → 结果渲染为孤立"工具结果"卡 + 调用卡 `result=null` 渲染"运行中"转圈（对已完成的历史工具）。现改为**页边界对齐用户消息**：50 条基准窗口 → 页从窗口内由远及近第一条 `user` 起；窗口内没有 → **一次反向查询**找最近一条更早的 `user`（不按批扩展、不设人为上限）；到链头整段兜底。全链模拟：跨页对 **46 → 0**、页首=user **56/56**、覆盖 **100%**
- **apply_patch 静默错位（用户报告 + 工具实现排查）**：块内含空上下文行时，解析层 `line.trim().is_empty()` 把「一个空格」的显式空上下文行也丢弃（与注释语义矛盾）→ 期望窗口少一行 → 精确匹配失败 → 模糊匹配命中"整体平移一行"窗口 → **静默改错位置**（新内容插到函数闭合 `}` 之前，语法破坏且无报错）。现：① 只忽略**完全空行**（`line.is_empty()`），空格前缀（含「一个空格」）保留为 `Context("")`；② 新增**位置敏感守卫** `positional_match_ratio`（逐位置非空行匹配率须达标）——拒"整体平移一行"、保留"个别行抄写误差"容错；守卫不通过则报"无法定位补丁块"（可见失败）
- **后台任务通知前端不实时显示（用户报告，0.5.0 写侧收口回归）**：ADR-028「落库即推送」挂在 `SessionManager` wrapper（只包装 `add_structured_message`），而 0.5.0 把所有写入改经 `ws.append`（工作集内直调 `SessionStore`）→ wrapper 不再是入口 → System 通知与压缩点落库后不广播（用户消息乐观渲染、assistant/工具结果流式推送，故只有通知暴露；0.3.12 的压缩点实时推送同源回归）。现把边界推送挂到 `ws.append`：`BoundaryPushSlot` 共享回调槽（支持后注入，对已加载与新建工作集均生效）+ 同一门控（`System || compression_marker`）；core 仍不感知通道（回调由 server 装配层注入，复用抽出的 `event_push::push_boundary_event`，两处共用避免映射漂移）
- 依赖清理：移除僵尸 `diffy` 声明（core 早已移除、workspace 残留 + core 错位注释）
- **后台命令并发上限失效（T1-5）**：`_permit` 是 `spawn_background` 局部变量，函数返回即 drop（提前释放）——命令仍在运行但许可已归还，ADR-026「16 并发」形同虚设；现 `OwnedSemaphorePermit` 移交 watcher 持有，随命令真正结束（进程退出 → 收输出泵 → 落终态 → 通知）释放
- **LSP 池中死客户端永不复用（T1-7）**：服务器崩溃后读循环置 `dead`，但客户端仍留池中 → 该项目根所有后续查询永久失败（「连接已关闭」）且永不自愈；现复用前检查存活（`LspClient::is_dead` + `LspManager::take_live_server`），死客户端就地逐出并重建
- **apply_patch 工具描述补「块内空行」约定**：完全空行按格式噪声忽略；原文空行作上下文须写成「一个空格」的单独一行（补齐输入侧约定，工具目录同步重生成）
- **日志轮转接线**：`[logging].max_file_size` / `max_files` 此前为死配置（日志文件无限累积）；新增 `RotatingWriter`（按大小轮转、单条日志不跨文件）+ `prune_family`（按 mtime 保留最新 N 个含当前文件）；`core::init_logging` 接线 `[logging].file`；tauri 侧接入
- 回归保护：core **1303**（+6 回归）· server **164** · tauri 13 · mcp 16 · 前端 **414**；判别力实证（apply_patch 两处注入 → 恰好 2 测试红；页边界注入 → 2 测试红；边界推送注入 → core+server 各 1 红；并发上限注入 → 1 红；LSP 注入 → 1 红；日志轮转注入 → 3 红）；clippy 0（workspace） / fmt 干净

## [0.5.0] - 2026-09-17

### Added
- **会话工作集（ADR-035，架构级）**：新增 `core/src/agent/working_set.rs`——`SessionWorkingSet`（会话的**物化上下文缓存**，键 = 会话 id）+ `WorkingSetRegistry`（`ensure` / `get` / `remove` / `lock` / `try_lock` / `sweep_idle`）。定位：**非第二权威**（权威仍是 SQLite，ADR-018/027 不变）、**非新存储**、不引入第二把锁；每轮不再全量重建（连续轮 / 唤醒轮复用同一份段）
- **段（segment）**：工作集只物化「最近压缩点 → 现在」（`start_seq` = 段起点，不变式：段内第 i 条 `seq == start_seq + i`）；段外（压缩点之前）经库按需读；`append` 的 seq 改为**库尾推进**，`delta_since` 按段坐标切片。新增 `reshape_after_compression`（压缩后段起点前移 + 消费水位同一临界区推进）；重建点 = 最近压缩点
- **续跑判定取代通知投递水位**：`ctx.last_seq`（本轮组装所见库尾）vs `ws.last_seq`（工作集所见库尾）——有新消息则**增量注入 + `continue` 自消化**（不入队、不唤醒）。`mark_consumed`（单调 CAS）/ `has_unconsumed` / `delta_since` 为唯一读进度来源，**水位三件套全删**（`notice_delivered` / `NOTICE_WATERMARK_INIT` / `has_pending_notices` / `store_last_seq` / `mark_notices_delivered`）
- **唤醒幂等 `ensure_loop_running`**：同一会话 N 条并发通知**只产生 1 轮唤醒**（`try_lock` + `has_unconsumed`，与 loop 退出判定**同一临界区**，消除"收尾判定无新消息→退出"与"新通知到达"之间的丢通知窗口）；已有 loop 在跑时，通知落库即被该轮消化
- **分段加载（展示层直查库，与工作集解耦）**：`ChatMessage.seq` + `SessionManager::load_before` + `GET /api/v1/sessions/{id}/messages?before_seq=&limit=`（默认 50 / 上限 200；无参保持全量）；前端上滚 `loadOlder`（顶到链首短路，依赖浏览器原生滚动锚定保持视口）
- **`turn_state` 轮状态事件**：用户轮 / 唤醒轮开始-结束**配对**推送 + `auto` 标志（唤醒轮），SSE 透传；前端 `turnState` store 据此联动输入区
- **唤醒轮可停止**：唤醒轮注册会话取消槽（此前 `cancel: None`——"停止"对唤醒轮完全无效）+ `/chat/streams/{id}/cancel` 无用户流时经 `Agent::cancel_active_turn` 置位

### Changed
- **写侧收口（单一写入口）**：四类写入（追加 / 整表重写 / 头部更新 / 删除）全部经工作集（内部先落库 → 再更缓存 → 再派发）；`SessionsService` 五个活跃写路径 + `agent` 层落库（`Agent::persist_structured` / `AgentLoop::persist_turn_message` / 通知器）全部收口；`AppState.working_sets` 与 `Agent` 共享同一 `Arc`（热重载不分裂）
- **快照键统一到消息 ID（弃数字位置）**：`capture` / `restore` / `diff` / `load_tree` 的 `index: usize` → `key: &str`；缓存指针改 `latest.cache.json`；捕获时机挪到**用户消息落库后**；`diff` API 增 `message_id`（`index` 保留为位置映射兼容入口）。段化因此不再依赖"内存条数 == 位置"隐式等式
- **消息按 seq 落位**：前端 `applyServerMessage` 改 `insertBySeq`（修复订阅快照 + 实时事件乱序到达导致的**顺序倒置**）；订阅快照裁剪为最近 100 条 + `has_more` + 游标
- **输入区联动（U10-B 方案）**：唤醒轮（`auto`）运行中**输入禁用 + 发送按钮转停止**；用户轮现状保持不变

### Fixed
- **U10 唤醒轮三症状（用户报告）**：① 唤醒轮停不掉（取消槽缺失）；② 唤醒轮"发了没响应"（无轮状态事件，前端不知道在跑）；③ 消息顺序与库不一致（按到达顺序 append）。三条现由 `turn_state` + `insertBySeq` + 取消槽根治
- **T1-24 重启重放历史通知（机制性消失）**：旧方案靠"投递水位"（水位是内存态，重启归零 → 历史通知全当未投递重投）；工作集落地后**无投递动作即无重放路径**——历史通知只在段里出现一次，无需水位
- **会话 header 被旧值整体覆盖（竞态）**：旧 `update_session` 用 server 侧旧 header 覆盖 → 丢刚固化的 `injectable_snapshot`；现经工作集 `update_header`（仅快照实际变化才同步内存前缀）
- **旁路写补漏**：演化会话清理、定时任务会话重建、`Agent::update_session_header` 三处绕过工作集的直写已收口；`ensure_fresh`（`MAX(seq)` 比较）降级为**架构违规探测器**（warn + 重建兜底，注释显式记录三条检测不到的情形：`rewrite` 等长 / 写操作相互抵消 / 仅 header 变化）
- 回归保护：core **1293** 全绿（0.4.7 基线 1275 → +18）· server **160** · tauri 13 · mcp 16 · 前端 **409**；一致性回归清单 10 条逐条落测 + 段化专项 4 条；**判别力实证 6 处**（注入旧行为 → 必红后还原：续跑判定缺失 / 重建水位归零=T1-24 形态 / 唤醒改排队=9 轮形态 / 快照按位置命名 / `insertBySeq` 改回尾部 append / 段化保留全链）；clippy 0 / fmt 干净

## [0.4.7] - 2026-09-16

### Fixed
- **后台任务唤醒风暴（T1-23，用户报告）**：主轮正常收尾后 3.5 分钟内连跑 **9 轮唤醒**、每轮重复汇报同一批失败（数据实证；模型自述"已在前两轮逐条汇报"）。根因：① 上下文只在轮启动时组装一次，turn 间**不重读历史** → 活动轮期间落库的通知只能等下一个 loop 才被读到（"右侧完成了、主会话没反应"）；② 事件各自 wake 被 turn_guard 排队，主轮结束后逐个重读同一批历史通知。现：**轮边界增量投递**（每 turn 前将新通知尾部追加进上下文，前缀不变）+ **投递水位**（恰好一次，投递与水位推进同一临界区）+ **条件唤醒**（轮收尾仅有未投递通知时补一轮；唤醒入口同判定 → 已消化的排队唤醒直接跳过）。逐条/就绪/通知带指令语义不变
- **run_tests/verify_build 缺省 cwd（T1-1）**：缺省落进程目录（桌面=安装目录）→ 现缺省即会话工作目录，沙箱/审批/执行同一口径
- **唤醒轮失败判定（T1-2）**：跨会话 + 吃 3 天历史终态 → 现限定本会话 + 1 小时时间窗
- **task_cancel 不终止执行（T1-3）**：旧只改面板状态（继续烧 token/占许可）→ 现协作标志 + `AbortHandle` 兜底
- **显式 namespace 检索被意图推断短路（T1-4）**：rules/memories 静默为空 → 现 namespace 直接下推 VFS 搜索
- 回归保护：core **1275** 全绿（0.4.6 基线 1271 → +4）· server 157 · tauri 13 · 前端 406；每条均判别力实证；clippy 0 / fmt 干净

## [0.4.6] - 2026-09-15

### Fixed
- **ask_user 追问跨会话串台（U7，用户报告）**：`pendingClarification` 是 store 单一全局字段（无会话维度）——A 会话追问在 B 会话也弹；在 B 回答会提交到 B，A 的 `ask_user` 永久挂起。现追问绑定来源会话（气泡/提交/滚动跟随均按会话判定）
- **图片裂图（U8，用户报告）**：tauri CSP `default-src 'self'; ...` 无 `img-src` → `data:` URL 被 `default-src` 拦截（粘贴与消息展示同时“裂“）；现 CSP 增 `img-src 'self' data: blob:`
- **新建工作目录分组闪断（U9，用户报告）**：ChatPanel 创建成功后立即清目录 + SessionList 立即撤占位 + `reload` 不返回 Promise（清理与刷新间空窗）；现清理改为数据就绪驱动
- **配置保存段保全（T0-6）**：`save_to_file` 全量序列化覆盖清掉未建模键（自定义段/未来版本字段）；现保存前读取现有文件、未建模键递归合并
- **事件订阅快照补工具结果（T0-7）**：快照（打开/重连的唯一历史路径）走轻量转换（`tool_calls: None`）→ 历史工具卡片永久“运行中”；现抽出完整转换（跨消息合并工具结果）供历史与快照同源使用
- **委托深度守卫改按注册表层级（T0-8）**：旧为“在途计数”——并发兄弟委托被当嵌套层数，**第 4 个并列委托被误拒**；现子代理派生下一层注册表（父 + 1），并发互不累加
- **工具执行历史不再内存累积（T0-9）**：无消费者内存 Vec 线性泄漏（含工具完整输出）且与 `ExecutionLog` 重复存储；现删缓冲与死 API，记录唯一副本走数据层
- **子代理超时不再污染会话级取消标志（T0-10）**：超时置位的是父轮取消标志 → 父轮/后续委托被误取消；现子代理本地标志 + 镜像传播
- **定时任务失败不再记为 success（T0-11）**：失败分支不可达（调度器统计永远成功）；现 `Result` 语义 + `TaskResult::failed`
- **配置热重载重建快照管理器（T0-12）**：热重载沿用启动期实例 → 改工作目录后快照/回退仍在旧目录（或永久禁用）；现按新配置重建替换
- **子会话级联递归 + 上限清理事务（T0-13）**：级联只删一层 → 嵌套委托孙会话成永久孤儿；候选把中间节点当主会话；非事务；现 `WITH RECURSIVE` + 根会话候选 + 单事务
- **run_tests/verify_build 缺省 cwd 归属会话工作目录（T1-1）**：缺省落进程目录（桌面=安装目录）；现会话工作目录，沙箱/审批/执行同一口径
- **唤醒轮失败判定限定本会话 + 时间窗（T1-2）**：跨会话 + 吃 3 天历史终态 → 指令与事实不符；现本会话 + 1 小时窗
- **task_cancel 真正终止执行（T1-3）**：旧只改面板状态（继续烧 token/占许可）；现协作标志 + `AbortHandle` 兜底
- **显式 namespace 检索绕开意图推断（T1-4）**：意图把范围限到别 namespace → rules/memories 静默为空；现 namespace 直接下推 VFS 搜索
- 回归保护：core **1271** 全绿（0.4.5 基线 1256 → +15）· 前端 406 · tauri 13 · server 157 + 集成 21；**每条修复均判别力实证**（注入旧行为必红）；clippy 0 / fmt 干净

## [0.4.5] - 2026-09-15

### Fixed
- **无语言围栏代码块换行渲染（U6，用户报告）**：`pre` 组件透明化（避开与高亮器双容器嵌套）导致**无语言标记**的 ``` 围栏块只剩 inline `<code>`（无 `white-space: pre`），多行内容折叠成一行（目录树 ├── 各行挤在一起；数据层正常，纯渲染）；现 `code` 组件按 ReactMarkdown 约定（块级 children 以 \n 结尾）区分块级/内联，块级渲染自带 pre 语义容器
- **SSRF 重定向校验（T0-3，安全）**：web_fetch 只校验初始 URL，HTTP 客户端默认静默跟随重定向——公网 URL 302 到私网即绕过防护（判别力实证：旧代码成功抓回 127.0.0.1 内网内容）；现每一跳发出前 `validate_public_url`，拒绝则不发出请求
- **摘要刷新检测（T0-4）**：① `processed` 缓存短路在时间戳检测之前——条目一旦处理过，内容更新后摘要/向量永不刷新（直到 FIFO 淘汰/重启）；② `process_uri` 先写摘要后更新向量——向量失败时摘要已“完成”，向量永久缺失（检索漏条目）。现时间戳检测优先 + 反序（先向量、后摘要作提交点，失败下轮自愈）
- **Trace 落盘事务 RAII（T0-5）**：手写 `BEGIN`/`COMMIT` 且 `let _ =` 吞错——COMMIT 失败静默丢数据、INSERT 失败无 ROLLBACK（事务悬挂，`is_autocommit()` 实证）；现用 rusqlite `Transaction`（Drop 自动回滚 + 开启/提交错误上抛）
- **命令分段引号感知（T0-2 补充）**：分段判定不感知引号——命令中字符串字面量里的 `|`（如 `'lint|format|build'`）被切段后段首词恰为黑名单词 → 误拦合法命令（实测天演自身命令被拒）；现引号内不分段（未闭合引号保守退化，不漏检）
- 回归保护：core **1256** 全绿 + 前端 **403** 全绿；主回归先红后绿（判别力已证）；clippy 0 / fmt 干净 / eslint + tsc + build 全绿

## [0.4.4] - 2026-09-15

### Added
- 唤醒轮轮末压缩检查（C1）：`process_wake` 为独立实现（不走 `run_agent_turn`），此前无轮末压缩检查——高负载区间若主要由唤醒轮推进（等子代理报告 / 后台通知轮），上下文持续增长而压缩被无限推迟（实测 60.8%→81.7% 区间零压缩）；现唤醒轮末与用户轮共用同一压缩判定链

### Fixed
- **压缩空摘要静默失败治理（C2）**：生产现象“上下文 82% 未触发压缩”的根因不是未触发——压缩检查已通过、摘要请求已发出，但模型偶发返回空 content（思考模型“想完没说话”）：空摘要被静默丢弃（不落库压缩点、与成功路径共用“上下文压缩完成” info 日志——运维不可见）、空串污染增量摘要缓存、压缩被推迟到下一轮。现空摘要**重试一次**（对齐 AgentLoop 空响应重试，两笔真实消耗合并入账）、空摘要不进入缓存、丢弃时 **warn 告警**且不改写对话
- **路径沙箱 `..` 词法归一化（T0-1）**：`canonicalize` 失败（目标不存在，如写新文件）时回退不折叠 `..`——组件级前缀匹配被 `sub/../..` 欺骗：**白名单逃逸**（旧代码实测把 `allowed/ghost/../../escape.txt` 判为 Allowed）、**黑名单漏报**（`src/../.git/config` 漏过 `.git` 禁令）。现新增 `lexical_normalize`（has_root 语义不越根/盘符）+ `resolve_canonical`（词法折叠 × 最近已存在祖先物理解析，符号链接亦无法欺骗）+ `resolve_tool_path` 判定/执行统一口径
- **命令分段判定（T0-2）**：命令统一经 shell 执行，但安全判定只覆盖“整条首词 + 整条前缀”——**relaxed（默认）模式**下 `git status && rm -rf /` 第二段完全不做黑名单/白名单/解释器检查；**strict 模式**漏检换行分段（`echo hi\nrm -rf /`）；**审批层**危险命令被低估为 Medium（确认门被绕过）。现 `split_command_segments` 切段（`&&`/`||`/`;`/`|`/换行）+ `check_command` 逐段判定 + 换行入元字符检查 + `assess_risk` 逐段取最严
- task_status 工作目录视野（U5）：默认按本会话工作目录过滤（同目录跨会话可见 = 同目录竞争协调面），`scope="global"` 显式查全局（用完即回），跨目录信息不进入汇报；归属未知（旧数据）仍可见
- 回归保护：core **1248 全绿**（0.4.3 基线 1234 → +14 条）；C2/T0-1/T0-2 主回归**先红后绿**（判别力已证）；clippy 0；fmt 干净

## [0.4.3] - 2026-09-15

### Added
- **panic 隔离防线（release 构建行为变更）**：release `panic = "abort"` 改为 **`unwind`**——此前任何单点 panic 都会升级为**全进程无痕退出**（0.4.2 闪退事故的放大器；`catch_unwind` / `JoinError::is_panic` 类防线在 abort 下全部静默失效），且无现场可查；新增 panic hook（`common::panic_hook`）现场落盘 `%APPDATA%/com.tianyan.app/logs/panic.log`（消息 / 位置 / 回溯，防递归设计），tauri / server 两入口安装
- 异步任务纪律（U1）：soul「异步任务纪律」节 + `task_status` 工具描述强化 + 非终态查询返回「无需轮询」提醒（委派后频繁轮询的行为治理）
- 委托结果通知轻量化（U2）：子代理完整结果落盘 `{data_dir}/task_results/{id}.md`，任务通知只携带「结果路径 + ≤300 字摘要」（超长截断 / 界面污染根除）

### Fixed
- **外部链接守卫（U3）**：点击消息中的 http 链接此前由应用 webview 自身导航（无法回退、只能重启）；现插件级 `on_navigation` 守卫——外部 URL 一律取消导航并转交默认浏览器（放行 `tauri.localhost` / dev localhost）；无用途 shell 插件清理 → 官方 `tauri-plugin-opener`
- **消息正文软换行保留（U4）**：文本结构化内容（画线框图 ASCII art）与用户输入多行文本的换行 / 连续空格被折叠（Markdown 软换行 + 浏览器默认 `white-space` 折叠）；现正文渲染对段落 / 列表项应用 `whitespace-pre-wrap`——保留换行与空格对齐，且仍允许长行自动换行
- 顺带修复两处「按 unwind 语义编写、被 abort 编译静默失效」的既有防御（委托 watcher panic 转 fail、LSP 回调隔离）
- 回归保护：U1 task_status 3/3 + core 1229 全绿；U2 判别力已证（注入旧行为必红）；U3 tauri 12/12；U4 前端 3 条先红后绿 + 全量 400 全绿 + 构建产物 CSS 规则确认；panic hook 单测 3/3 + release 探针（JOIN_ERROR_IS_PANIC / HOOK_REPORT_OK / SURVIVED）

## [0.4.2] - 2026-09-14

### Fixed
- **应用闪退根因修复（后台任务/命令输出链 UTF-8 边界安全）**：后台任务输出缓冲的 32KB 尾部截断以**字节**定位丢弃起点（`String::drain(..excess)`），起点落在中文等多字节字符中间时必 panic；release 构建 `panic = "abort"` 使该 panic 升级为**全进程无痕退出**（无日志、GUI 直接消失——「闪退」根因；实测崩点 33270 = 32768 + 502，两次复现一致，纯 ASCII 不触发）。修复 = 新增 `common::truncate::truncate_keep_tail_bytes`（UTF-8 边界安全，对齐既有截断单点），两处截断点替换；顺带修复跨 8KB 读边界中文被 lossy 为 `�`（carry 拼接）
- **VFS sqlite 后端 NULL 层读取**：`read_content` 对 NULL 列直接取值报 `Invalid column type Null`——L0/L1 缺失为合法状态（`ContextEntry` 三层均 `Option<String>`，local 后端语义即 `not_found`），读取报错根因。修复为 NULL → `not_found`（后端语义契约对齐）
- 回归保护：截断边界新增 7 条测试 + 2 条反向验证（注入旧截断必红）；VFS NULL 新增回归测试 + 反向验证（注入旧行为必红，报错文本与用户检索所见一致）；core 1223 全绿，fmt / clippy 0

### Added
- 技能导入工具（`core/examples/skill_import.rs`）：外部标准化方法论（`abstract.md` + `content.md` 目录式）→ VFS 技能库导入器（`--dry-run` / `--verify` / `--data-dir` 三模式；幂等，重跑即更新；显式 `update_summary_vectors`）；随工具附 11 篇内置方法论源（`core/examples/import-skills/`：调试/并行 agent/评审/TDD/研究/交接等）

## [0.4.1] - 2026-09-14

### Fixed
- grep 工具搜索根工作区归属：相对 `path` 与缺省 `path` 此前以进程 cwd（桌面端为 exe 安装目录）为搜索基准，遍历不到目标时**静默返回 0 条假阴性**（脚手架排查被误导为「文档断链」的根因）；现与 glob/read_file 同一套规则解析到**会话工作目录**（无会话时保持旧回退语义），搜索输出同时回显解析后的搜索根
- **用户取消保留已收输出落库（对齐 DSH「中断先于分发」）**：点击停止时，流式中已收到的正文/思考（用户已看到的内容）整体丢弃、不落库——界面已渲染而库里没有（刷新即失、「已保留部分输出」提示名不副实）。现取消时：非空白的正文/推理**落库**（finish `interrupted`），**未分发的工具调用一律丢弃**（含未闭合参数的流式半截调用——保留就须捏造结果），下一次请求自动包含用户已看到的内容；完全无内容时不落库（与旧行为同）
- **关于页版本号动态读取**：此前硬编码「版本 0.1.0」（与发布版本长期漂移），现读取服务 `/health` 真实版本（后端不可达时显示占位符）
- **聊天自动追踪底部**：工具调用/流式内容增高时视图不跟底——滚动观察目标由固定高度的滚动容器改为**内容列**（`data-chat-flow`），保留容器观察
- 回归保护：grep 新增两条回归测试（相对路径 / 缺省 path 命中会话工作目录）+ 取消落库 4 条单元测试与端到端断言（含「无 tool_calls 落库」）+ 前端回归测试（关于页 / 滚动跟随）

## [0.4.0] - 2026-09-13

### Added
- 记忆巩固通道（ADR-034）：演化综述 `merge` 动作（目标原地重写 + `merge_from` 归档旧条）；`auto_consolidation` 配置兑现（prompt 巩固职责 + apply 层开关）
- 运维子域单一判定 `memory_paths::is_operational_path`（记忆面板 / 摘要生成 / 检索统一过滤）；GC TTL 白名单分层（cases/clipboard 90 天、evolution_reports 30 天、语义记忆与状态类豁免）
- 概览压缩契约：`generate_overview` 短内容直用（≤2000 token）+ 长度守卫（超原文回退）+ prompt 忠实原则
- 存量清洗工具 `core/examples/memory_cleanup.rs`（幂等 + dry-run）
- 真实后端集成测试（SqliteBackend + 内存 DB）：删除/合并链形态锁定

### Fixed
- `find_entry` 仅匹配目录条目 → 演化删除通道自上线从未生效（三个归档目录恒为空）→ 修复为匹配任意条目（文件/目录）
- GC `scan_memory` 仅扫一层 → 递归全树（90 天 TTL 从未生效）
- 综述清单：memory 递归条目明细（此前仅目录名）；skill root 修正（此前指向空目录）
- 记忆面板 / 摘要扫描含运维数据（状态/日志/归档）→ 消费面分离

### Changed
- 写入收口：过程记录（版本发布 / 功能完成 / 里程碑）不写记忆；过时、被证伪、重复条目主动列入删除
- 概览生成：短内容不再调用 LLM（直用原文）——消除扩写/脑补

## [0.3.18] - 2026-09-13

### Added
- 命令输出截断落盘：`execute_command` 截断前完整输出写入 `{data_dir}/command_logs/exec-{uuid8}.log`（header + stdout + `[stderr]` 分节，best effort）；返回新增 `stdout_total_bytes` / `stderr_total_bytes` / `log_file`（配合 `read_file` offset/limit 分页回读）——消除“截断即丢失”

### Changed
- 待办 `create` 语义改为整表替换（对齐 DSH last-write-wins）：无条件替换整批（`TodoStore::replace_many` 原子写、失败不触碰旧批）——模型重规划后废弃项随替换自然移除；删除单条快捷形态；响应新增 `replaced`；父子挂靠改经 `update`
- 截断实现对称化：新增 `truncate_tail_noted`（对称既有 `truncate_head_noted`），截断标记携带完整输出路径与回读指引

## [0.3.17] - 2026-09-13

### Added
- 嵌入调用用量入账：`EmbeddingUsageSink` 契约（model 层定义 + 装配层注入）+ `UsageLogEmbeddingSink`（异步落库）——嵌入 token 此前完全不写 `usage_logs`（不入账 = 统计/账单盲区）；VFS 实例与 Agent 实例（构造 + 热重载）均注入
- 查询嵌入缓存（键 `model|dimensions|text`，容量 256，FIFO）+ 空文本/空查询短路——同一 query 一次检索被嵌 2 次、`text_len=0` 空调用均被消除

### Changed
- 动态工具注册表 `HashMap` → 注册序 `Vec`（追加末尾、按名去重）；`definitions()` 声明稳定性契约（连续取定义逐字节一致）——消除工具定义顺序漂移对前缀缓存命中的干扰
- 角色清单与工具描述解耦：`delegate_to_agent` 描述移除运行时角色 L0 摘要注入（保留内置角色名 + 指向 `suggest_role`）；删除 `RoleRegistry::delegate_role_segment()`
- 会话级工具表变化检测：真用户轮在请求前比对 `toolset_fingerprint`（有序名 + 描述 + params schema），与基线不同则强制压缩一次（首轮只记基线；唤醒轮不检查）

### Fixed
- 终止/取消轮把**上一轮** assistant 结论当作本轮边界事件下发（前端合并进本轮占位气泡）→ 轮前记水位 `prev_assistant_id`，只下发本轮新产生消息（`select_turn_assistant` 水位纯函数）
- 子代理 `submit_result` 被执行侧角色白名单误拒 → 协议工具豁免单点（`PROTOCOL_TOOLS` / `is_protocol_tool`，请求注入与执行豁免同源；白名单外普通工具仍被拒）
- 停止按钮竞态：新会话首个请求未返回（会话 id 未就绪）时点停止 → 取消请求发不出；新增 `cancelWhenSessionIdReady`（轮询等待 id 就绪后补发）

## [0.3.16] - 2026-09-12

### Added
- 机制文档 4 份：`docs/architecture/context-pipeline.md`（组装+压缩+量化+故障模式）、`event-protocol.md`（事件协议+快照恢复+可靠性分层）、`model-provider-notes.md`（reasoning 契约+实测）、`task-runtime.md`（任务运行时模型）
- 运维手册 3 份：`docs/operations/{troubleshooting,data-health-check,release-msi}.md`（巡检 SQL 全部经 EXPLAIN 实测）
- 回归测试 5 个（VFS 前缀匹配 ×2、usage 统计口径 ×1、事件总线背压 ×1、命令输出节流 ×1），全部经反向验证（注入旧缺陷必红）

### Changed
- 结构重构（行为零变化）：`CommandManager::spawn_background` 308 → 65 行；`AgentLoop::run_stream` 226 → 46；`run_turns` 222 → 105；子代理委托入口 235 → 95
- 事件总线由无界 → **有界**（`EVENT_BUS_CAPACITY = 4096` + `try_send` 丢弃计数）；`task_event_tx` 的 `Lagged` 由静默 `continue` 改为显式告警
- 命令输出事件按 **100ms 时间窗合并**（对齐 ADR-028 声明）+ 流结束 flush 残留增量
- `db::SqliteDb::open` / `open_in_memory` / `init_all_schemas` 返回 `TianyanError`（rusqlite 类型不再外泄）；`Database` 门面去掉重复错误前缀
- 统计落盘 `flush_counts` 语句 prepare 一次复用（逐行插入仍是语义要求）

### Fixed
- VFS `list_directory` 的 `LIKE` 前缀匹配会把 URI 里的 `_` 当通配符（可能列出兄弟目录条目）→ 改 `substr(uri, 1, length(?1)) = ?1`；`delete_entry` 长度改由 SQL 侧 `length()` 计算（消除 Rust 字节长度与 SQL 字符长度混用）
- `db::UsageRepo::total_stat` 丢弃传入 SQL、按 `conds.len()` 硬编码重建 WHERE（过滤组合一改即静默失配）→ WHERE 子句单点构造
- 截断实现重复：`tool_registry::truncate_trace_params` 删除，统一走 `common::truncate::truncate_utf8_boundary`
- `scripts/build.ps1` 产物路径错误（查 `tauri/target`，实际在 workspace `<root>/target`）；补 `protoc` 依赖检查
- `docs/operations/data-health-check.md` 首版 `DELETE ... AS b` 语法（SQLite 不支持 DELETE 表别名）已修正

### Removed
- `core/src/agent/role_store.rs` 兼容 re-export（统一 `crate::role_store`）

## [0.1.0] - 2026-08

### Added
- 桌面应用（Tauri）：托盘常驻、系统通知、剪贴板、自动更新（用户确认后安装）
- GitHub Actions 发布流水线（签名构建 + latest.json + GitHub Release）
- 发布文档：known-issues.md / RELEASE_NOTES.md

### Changed
- 编辑链路重构：apply_patch 提为主力（unified diff + 上下文锚定，对齐 omo/Codex，@@ 可选）；apply_edit 改为内容匹配（old_string/new_string）
- read_file 输出纯内容（去掉行号/哈希前缀）
- 工具描述全部中文化；soul 清理（不列工具/技能，技能经 search_vfs 语义发现）
- search_knowledge 更名为 search_vfs（语义搜索整个 VFS：文档/记忆/规则/技能）
- 前端修复：\r 渲染归一化、回撤横幅残留、历史会话滚动定位

### Fixed
- 模型生成截断工具调用导致整轮 400（降级护栏）
- apply_patch 裸 @@ 块头报错（宽容解析 + 内容定位）
- apply_edit 长行锚点不一致（整行哈希 + 完整行返回）

## [0.3.15] - 2026-09-12

### Changed
- **安全策略收敛（ADR-033）**：审批行为收敛为 `ApprovalMode`（`autonomous` 默认 / `confirm` / `interactive`），命令检查收敛为 `SafetyMode` 四态（`relaxed` 默认：跳过元字符/解释器检查、黑名单仍强制）；`allow_all_operations`/`wait_for_approval`/`confirm_commands`/`unattended_mode` 四个旧开关下线（读取兼容 + 启动自动归一）
- 默认 soul 增加「思考语言」约束（内部思考必须中文；同义内容省 ~13% token）

### Fixed
- 文件日志层恒用配置级别（`file_filter` 接线：此前未挂载，`RUST_LOG` 会连带过滤文件层）
- 后台任务惰性加载失败回滚标志（锁不可用曾导致永不重试 → 历史任务不加载、中断任务不标 Failed、唤醒不触发）
- 写/读路径 `try_lock` → `lock().await`（7 处静默丢弃 → 任务状态/用量/GEPA 数据丢失）
- 模型错误语义分类单点（KIND 前缀）+ 配置面板连接测试改语义谓词（ADR-014）
- 流式 usage 解析去除生产路径唯一 `unwrap`；续读偏移按实际返回行数（字节截断场景曾跳行）

### Added
- CI 质量工作流（`.github/workflows/quality.yml`）：fmt / Rust 单测 / tool-catalog freshness / 前端 lint+typecheck+vitest

### Docs
- ADR-033；三处回归测试缺口补齐（f2/f1/e + 压缩点自身）；前端 prettier/eslint 清零；AGENTS/module-map/known-issues 口径同步

## [0.3.10] ~ [0.3.14] - 2026-09-11 ~ 2026-09-12

### Changed / Fixed / Added
- 详见 `docs/archive/release-notes.md`（历史发布说明）：记忆面板分类树、记忆浏览修复、唤醒轮实时性 + ollama 思考字段回传、压缩点体验与 user 锚定、预算误报修复 + 压缩阈值 60% + 读通道治理 + 思考块收起

## [Unreleased]

### Changed（技能系统回归 VFS 方法论文档，2026-09-09）
- **技能 = VFS 方法论文档，删除全部执行型基础设施**：6 个桥接技能（file_read/file_write/file_delete/file_list/system_command/http_request）与 `SkillExecutor`/`SkillHandler`/`SkillRegistry`/`ExecutorConfig`/`SkillExecutionRequest`/`SkillExecutionResult` 全部删除——文件/命令/网络能力由内置工具直接覆盖，技能只承载"怎么做"的方法论
- **`call_skill` 改为读 VFS**：按 ID 读 `tianyan://skill/{id}`（L0 摘要 + L2 详情）返回，由 LLM 参考后自行用工具执行；不再有 handler/执行语义
- **planning 预置进 VFS**：bootstrap 时写入 `skill/planning/`（原 PlanningHandler 静态指南），与 GEPA 学习技能同构，可被进化引擎完善/复审
- **注册表与刷新机制移除**：`SkillRefresher`/`SkillSync`/`refresh_registry`/会话边界技能刷新全部删除（VFS 实时读，无需注册表）；压缩点刷新只保留 injectable_context 清空
- **配置清理**：`security.skill_*` 6 个字段 + `allow_dangerous_skills` 删除（技能只剩 Safe 级文档，开关失去意义）
- **技能 API 改读 VFS**：`/api/v1/skills` 列表/详情/执行统一走 `SkillManager`（VFS 发现 + 读取）；"执行" = 返回技能文档

### Fixed（0.3.5 构建：唤醒轮可见性与事件通道重构，2026-09-08）
- **唤醒轮输出前端不可见**（切走再切回才看到）：后台命令完成 → 通知落库 → 唤醒轮跑 loop → 输出经 `chat_stream` 事件推送——但前端 `routeChatStreamEvent` 依赖**活跃流归约器注册表**（发消息时注册、流结束即注销），主循环空闲时事件到达无归约器可路由 → **静默丢弃**；且 `useUnifiedEvents` 挂在 `ChatPanel`/`AgentTasksPanel` 上，最后一个消费者卸载即 `stopUnifiedEvents()` **关闭 EventSource**——切到设置等面板期间订阅连接断开，切回才由 onopen 重放订阅（看到的其实是重连快照而非实时事件）
- **修复 1：EventSource 应用级常驻**——连接生命周期与组件卸载解耦（`startUnifiedEventsOnce` 模块级启动、进程存活期间不关闭），切到任何面板订阅连接保持，断线自动重连 + onopen 重放订阅不变
- **修复 2：chat_stream 归约器纯函数化**——删除 `createChatStreamReducer`/`activeStreamReducers` 注册表/`registerStreamReducer`/`unregisterStreamReducer`/`routeChatStreamEvent`（历史包袱：每个 SSE 响应一条独立连接时代的 per-stream 实例；ADR-028/031 收敛为统一事件通道后事件自带 session_id，实例前提消失）；改为无状态纯函数 `handleChatStreamEvent`（订阅级常驻，事件 → store 直接映射，唤醒轮/主对话流/子代理事件同一入口）；`liveWindow` 闭包状态一并移除（实际无消费点，圆环回退窗口恒为模型声明值）
- **副作用收敛**：纯函数不 `setCurrentSession`（唤醒轮事件不再拉回当前会话视图）；停止不再注销归约器（无注册表可注销）
- **回归测试**：chat-stream.test 改造为直接测 `handleChatStreamEvent`（10 用例，含唤醒轮消息边界事件写入 dict）；ChatPanel/AgentTasksPanel 同步更新

### Fixed（0.3.5 构建：唤醒轮空输出豁免移除，2026-09-08）
- **唤醒轮产生碎片垃圾消息**（"思考过程 @if"）：cmd 退出后唤醒轮执行时，模型返回仅含碎片思考（如 "@if"）、无正文无工具调用的空输出——`process_wake` 此前给唤醒轮加 `allow_empty_answer` 豁免（空响应直接放过不重试），垃圾消息被持久化到会话，用户重启后看到莫名其妙的"思考过程 @if"。
- **修复：唤醒轮与用户轮同构（统一循环框架）**——`AgentLoopConfig.allow_empty_answer` 字段与 `with_allow_empty_answer()` 方法移除；空响应（无正文无工具调用）在 `run` / `run_stream` 统一重试一次（同轮内，turn 不增加），重试仍空才作为合法结束（空输出 = completed，对齐 DSH 无工具调用收尾语义）；`process_wake` 不再调用 `with_allow_empty_answer()`。失败场景指令"必须汇报" + 空响应重试 = 模型获得第二次机会正确输出。
- **回归测试**：`test_run_empty_response_wake_turn_retries_once`（唤醒轮空响应重试一次，mock times(2)）+ `test_run_empty_response_retries_then_completes`（既有用户轮语义不变）

### Fixed（0.3.4 构建：压缩会话反馈与占用统计，2026-09-05）
- **压缩中无进行中反馈 + 可输入发送**：压缩（LLM 摘要生成，通常 10-30 秒）期间消息流底部无提示、输入框与发送按钮仍可用——用户可能在压缩完成前输入，与服务端压缩基于的分叉状态并发。压缩期间消息流底部显示「压缩中...」（spinner + aria-live），textarea 与发送按钮禁用（`compressing` 纳入 `canSend`/`disabled`/Enter 守卫），压缩完成/失败后恢复。
- **压缩后圆环占用不更新（下轮才变）**：圆环占用 = `lastMessageUsage`（从末尾向前找第一条带 usage 的消息）——压缩摘要消息 `tokens` 此前全零 → 前端映射 `usage:null` → 查找跳过摘要、命中压缩前最后一条 assistant 的 usage（压缩前完整占用）→ 圆环不变；下一轮新请求完成后才更新。同时摘要请求走 `chat()` 便捷方法，真实 usage 被丢弃（压缩消耗从未入账）。修复：
  - **摘要消息携带压缩请求真实用量**：`summarize`/`incremental_summarize` 改 `chat_completion()`（`CompressionResult.summary_usage` → `CompressionOutcome`）——摘要 StructuredMessage 的 tokens = 压缩请求真实 input/output/cache，随消息持久化（刷新后一致）
  - **圆环对摘要消息特殊处理**：`lastMessageUsage` 命中 `compression_marker` 消息时改用「第一条 assistant 的 prompt_tokens（≈系统前缀）+ 摘要 completion」估算压缩后上下文（摘要 input 是压缩前上下文，不能直接作占用）；新请求完成后新 assistant 消息优先命中
  - **会话消耗自动计入压缩**：`sumSessionUsage` 累加所有带 usage 消息——摘要消息自带压缩请求消耗（输入/输出/缓存），无需特殊分支即自动入账（最准：压缩请求 = 一次完整 LLM 请求）
  - **API 契约**：`ChatMessage` 新增 `compression_marker`（历史加载 + 流式边界事件从 `StructuredMessage.compression_marker` 映射），前端识别摘要消息

### Fixed（0.2.11 构建：唤醒轮失败场景静默，2026-09-03）
- **后台任务失败时主 agent 无反馈**：通知/注入/唤醒链路正常（System 通知入库 + 唤醒轮触发），但唤醒指令允许"空输出结束"，模型在失败场景下选择沉默——主 agent 静默无反馈（"任务失败但没通知"）。唤醒指令区分失败/完成场景：**失败必须向用户汇报**（ADR-013 shouldReply = allComplete || isTaskFailure 的语义落地），只有全部成功且无需输出才允许空输出；空输出日志从 debug 升级为 info（取证可见）。回归测试锁定失败场景指令含"必须汇报"、成功场景仍允许空输出

### Fixed（会话消耗汇总漏计工具轮输入，2026-09-03）
- **流式 usage 事件逐轮下发**：AgentLoop 每轮 LLM 调用都有真实 usage（完整上下文重发，O(n²) 量级），但流式事件只有最终轮经 `send_complete` 下发——中间工具轮的 usage 从未下发，前端本地消息只有每轮对话的最后一条 assistant 消息带 usage，`sumSessionUsage` 漏计所有中间轮输入（刷新历史后正确，流式过程中错误）。新增 `StreamEventSender::send_turn_usage`（delta 空、is_complete=false，前端归约器只消费 usage 字段，无正文/边界副作用），工具轮 persist 后逐轮下发（回归测试锁定）

### Fixed（ollama 思考字段回传，2026-09-11）
- **根因**：0.2.7 只修了"读"（`DeltaContent` 加 serde alias `reasoning`）没修"写"——`inject_reasoning_content` 把历史思考无条件写到 `reasoning_content`，而 ollama 的 OpenAI 兼容层（`openai/openai.go` 的 `Message.Reasoning`）**只解析 `reasoning`**。Go 的 `encoding/json` 静默忽略未知字段，所以请求照样成功，但思考内容根本没进 prompt——多轮上下文与思考一致性悄悄受损（实测：ollama cloud 上 `reasoning_content` 的 `prompt_tokens` 零增长，`reasoning` 则 +2300；类型探针也证实只有 `reasoning` 报 400）
- **修复**：新增 `ThinkingField` 传输层方言（`ReasoningContent` / `Ollama`），在 `AsyncOpenAIClient::from_provider` 按「**显式配置 > endpoint/名称嗅探 > 默认**」解析一次并缓存；`inject_reasoning_content` 按方言写字段名（互斥、不双写）。嗅探只认已知 ollama 域名与默认端口（`ollama` / `:11434`）及名称含 `ollama`，其余回落 `reasoning_content`——**刻意不猜自建域名**，猜不到时用 `thinking_field` 配置项显式覆盖
- **新增配置**：`[[models.providers]] thinking_field = "reasoning" | "reasoning_content"`（可选；缺省不序列化，不污染用户配置文件）
- 回归测试：方言写入互斥、嗅探命中/未命中、显式配置覆盖嗅探、TOML 解析与缺省省略

### Fixed（前端配置往返丢弃 provider 新字段，2026-09-11）
- **根因**：前端 `config-transform.ts` 对 provider 是**白名单映射**（from/to 双向都只列已知字段），而后端 `PUT /api/v1/config` 是**全量替换**——后端新增的 provider 级字段（本次的 `thinking_field`）不在白名单里，用户按文档手写进 `tianyan.toml` 后，只要打开设置页点一次"保存"，该字段就被静默抹掉。同类缺陷曾在 `learned_rules_top_k` / `shortlist_tools` / `safety_mode` 上发生过（契约快照测试的由来）
- **修复**：`ProviderConfigState` 增加 `thinking_field`，`fromBackendConfig` / `toBackendConfig` 双向透传（缺省不序列化）；设置页 provider 卡片新增「思考字段名」下拉（自动 / `reasoning_content` / `reasoning`）——逃生门字段必须能在 UI 里设置，否则只能手改 TOML
- **回归测试**：`config-transform.test.ts` 新增 from→to 往返保留用例（含缺省省略）；`contract.test.ts` 新增**通用防线**——逐字段断言后端 provider 的每个键都能往返回来，防止下一个新增 provider 字段重蹈覆辙

### Fixed（唤醒轮事件转发死锁，2026-09-11）
- **现象**：后台命令/任务完成后，唤醒轮的输出不实时显示，退出重进才看到
- **根因**：唤醒轮转发器先 `await` 整个 `process_wake` 完成，之后才去 `rx.recv()` 取事件——期间事件持续写入容量 100 的通道，唤醒轮输出超过缓冲即 `send().await` 阻塞，形成死锁（轮等转发器收、转发器等轮完）
- **修复**：`process_wake` 改收 `sender` 参数（与 `process_message_stream` 同构），转发器在轮开始前就建通道并立即消费；新增防死锁回归测试

### Changed（流式事件转发三处接线收敛为单一实现，ADR-032，2026-09-11）
- **根因**："chunk → 事件 JSON → 统一通道"的接线在用户轮 / 唤醒轮 / 子代理三处手写，已出现漂移（容量 100/100/64 不统一、字段注入各写一遍）——上述死锁 bug 正是该结构的产物（顺序写错从代码上看不出来）
- **重构**：core 新增 `agent/stream_forward.rs`——`spawn_stream_forwarder` 原子地建通道并启动消费任务（反向顺序从结构上写不出来），返回 `(sender, JoinHandle)`；`StreamEventMapper` / `StreamEventDeliver` 为有意保留的可插拔 seam（映射器与送达目标），内置 `BroadcastJsonDeliver`（用户轮）/ `TaskSinkDeliver`（子代理）/ `NullDeliver`；`inject_stream_event_fields` 单点注入路由字段。三处调用点改为复用该函数，`process_message_stream` 签名与 `process_wake` 同构
- **回归测试**：`stream_forward` 6 项单测 + 端到端 `test_wake_forwarder_delivers_events_while_turn_running`（锁定"轮运行中事件已送达"）

### Fixed（托盘退出卡死，2026-09-03）
- **常驻 SSE 流阻塞优雅关停**：`GET /tasks/stream`（后台任务聚合 SSE，ADR-026）forwarder 死等 broadcast 消息，前端 EventSource 常驻订阅——axum `with_graceful_shutdown` 等待所有活跃连接结束永不完成，托盘「退出」卡死只能杀进程。forwarder 加 shutdown 感知（`tokio::select!` 轮询 `shutdown_flag` 1s 间隔，与 `/chat/stream` 同模式）；ADR-026 补充「常驻 SSE 端点必须 shutdown 感知」约束

### Fixed（流式 usage 丢失根因修复，2026-09-03）
- **流式请求显式要求 usage**：`stream_options: {include_usage: true}`（OpenAI 规范：流式响应默认不返回 usage，除非请求显式要求）——ollama 等规范网关此前永远不返回 usage（实测"流式不返回"实为未请求）；对齐 DSH 同名参数（回归测试锁定请求体）
- **usage-only 尾块保留下发**：SSE 解析不再丢弃 `{"choices":[],"usage":{...}}` 尾块（include_usage=true 的正常流尾），构造带 usage 的空 chunk 下发供校准；纯 cost 块与空块仍跳过（回归测试锁定）
- **思考内容正确回传**（DeepSeek 官方要求）：携带 tools 的请求必须完整回传 `reasoning_content`（即使该轮未实际工具调用）——`convert_messages` 序列化后按索引回填 `inject_reasoning_content`（async-openai 0.34 类型无此字段，此前被静默丢弃）；`assembler` 无条件保留 reasoning；`TokenEstimator` 估算计入 reasoning 与 tool_calls 参数
- **换模型旧实测值失效**：`last_input_usage` 升级为 `(model, tokens)` 配对，切换 provider/model 后旧实测值退回全量估算（对齐 DSH token-meter header 不匹配语义）

### Fixed（ollama 网关兼容，2026-09-03）
- **思考过程不显示**：ollama 兼容层流式响应用 `delta.reasoning` 字段名（DeepSeek 用 `reasoning_content`）——`DeltaContent.reasoning_content` 加 serde alias `reasoning` 统一解析（回归测试锁定）
- **上下文圆环无数据**：ollama 流式 chunk 不携带 usage（非流式才返回）——流式 step 末尾加 usage 兜底（对齐 DSH token-meter 启发式：prompt 优先用上次实测值，completion 按正文+思考用 TokenEstimator 估算）；真实 usage 存在时不受影响

### Removed
- **工具短路选择（G1）回滚**：`[agent] shortlist_tools` 配置与 `definitions_shortlisted`/`dynamic_tool_matches`/`TOOL_SHORTLIST_THRESHOLD` 实现全量移除，`BUILTIN_TOOLS` 表去除 `core`/`keywords` 字段。原因：工具清单位于 OpenAI 请求前缀区（prompt 缓存 key），逐轮按 query 过滤使工具集合会话内漂移，破坏 ADR-012 前缀匹配缓存。全部工具改为恒常可见（确定性装配），前缀逐会话稳定。

### Fixed（前端交互审查落地，2026-08-25）
- **手动停止标记**：ChatPanel handleStop 给当前流式消息打 `interrupted:true`，残留部分输出显示「流式中断，已保留部分输出」，与服务端中断语义一致
- **发送竞态**：handleSend 改读 store 同步流状态防同帧双击并发两条流；useChatStream 增加代际计数，丢弃 stop 后旧流的迟到 onComplete/onError，不再覆盖新流 streaming 状态
- **后端运行时错误**：chat/stream 的 agent 运行失败分支发 `ChatStreamEvent::error`（原仅 log、SSE 干净结束 → 前端留空气泡无提示）
- **流式渲染**：chat-slice 文本 delta 若末段为 text 直接合并（O(n²) 段膨胀 → O(n)）；appendSkillCalls 按 skill_id 去重追加（不再整体覆盖丢多技能事件）
- **键盘快捷键**：焦点在可编辑元素时忽略全局快捷键（避免输入中误触 Ctrl+N / Ctrl+Shift+Delete 清空流式会话）
- **工具运行态**：ToolCallCard 结果未达时显示「运行中」spinner（区分执行中 vs 无结果）
- **知识库浏览**：切换 L0/L1/L2 层级时重取当前选中条目内容（原显示不变"点了没反应"）；知识搜索加「加载更多」分页（offset）
- **会话列表**：键盘导航改以 DOM 焦点为锚（修复分组/占位行导致的索引错位）；删除会话统一走 ConfirmDialog 二次确认；删除当前会话后跳回 /chat
- **文件树**：高度改为 ResizeObserver 自适应容器（原固定 600px 被裁剪）；子目录加载失败行内红色重试提示（原静默变空）
- **Diff 面板**：选中文件且存在当前会话时自动加载 diff（去掉手工填会话 ID + 点加载）；会话 ID 仍可手改以对比其他会话
- **侧边栏**：新增「文件」一级入口；审批/任务图标带待办角标（低频轮询）
- **洞察面板**：scheduler/stats 改 allSettled 分区容错（一处失败不再拖垮整面板，双失败保留原始错误）
- **任务面板**：结果/错误可展开全文；会话 ID 可点击跳转对应会话
- **错误边界**：路由级 ErrorBoundary 独立隔离各面板（单面板崩溃不拖垮整应用，导航按 pathname 重置）
- **列表搜索**：工具/技能/子智能体面板加名称/描述过滤（空结果有提示态）
- **审批倒计时**：待审批卡显示剩余自动处理时间（按 requested_at + timeout_secs 每秒刷新）
- **自动轮询**：检索轨迹/记忆面板 8s 静默刷新（useResource 新增 `silentReload` 不闪 Spinner；原仅手动刷新）
- **SSE 跑完再取（B）**：客户端断开不再取消 agent——本地助手后台任务不因 SSE 断线中断。后端每个 SSE 事件设 `id`；断线时 forwarder 进入排空模式（继续消费让 agent 跑完并持久化）；新增 `POST /chat/streams/{session_id}/cancel` 显式「停止」端点；前端停止走取消端点、断线显示「任务继续在后台运行」+「刷新结果」（不再 reload 覆盖 / 不再重跑该轮）
- **Toast 堆叠**：store 从单槽 `toast` 改为数组 `toasts`，多条提示各自 3s 自动消失、右上角纵向堆叠（连续错误不再互相覆盖）
- **死状态清理**：移除未使用的 `isSidebarOpen`/`toggleSidebar`/`setSidebarOpen` 及对应测试
- **记忆面板双栏**：列表 + 详情左右分栏（对齐工具/技能/角色面板布局），不再上下堆叠
- **apply_patch 提为主力编辑工具**：对齐 Aider/Codex/opencode 的业界共识（unified diff + 上下文锚定，抗行号漂移、无需逐字节复现整块原文）。工具描述/roles/ADR-009/default_soul 均改为「修改优先 apply_patch」；apply_edit 降为仅用于能精确复现原文的极小改动。**不做空白容差匹配**（容差会让模型漏掉的空行/格式问题被应用进文件，长期破坏格式）。
- **apply_edit 改为内容匹配（ADR-009 修订）**：`apply_edit` 从行号+hashline 锚点彻底改为 `old_string`/`new_string` 内容匹配（对齐 DSH/Claude Code），免疫行号漂移；`read_file` 输出纯内容（去掉行号/哈希前缀，省输入 token）；`ContentEdit{old_string,new_string,replace_all}` 唯一匹配，old_string 未找到/不唯一返回 409。移除 hashline 模块；同步更新工具描述、server workspace API、测试与全部文档（ADR-009/module-map/module-descriptions/gap-analysis/AGENTS.md）。
- **工具描述中文化 + 编辑链路说明**：全部内置工具描述改为中文（中文 token 更省）；read_file 说明行号+哈希供 apply_edit 用、apply_edit 说明哈希取自 read_file/报错返回值（可省略锚点用行号+内容）、apply_patch 说明超大单行文件应改用 diff 片段编辑
- **read_file 完整行返回**：read_file 不再截断行内内容（此前超长行被截断，模型读到不完整行 → 无法正确推理/整行替换）；改为返回完整行 + 整行哈希锚点，与 apply_edit 校验一致（长行锚点 bug 一并修复）。输出体量由 offset/limit 行数与统一字节预算兜底
- **输出 `\r` 归一化**：模型输出可能带裸回车符（CRLF/孤立 \r），渲染前统一转 \n（MessageBubble 正文 + 思考块），避免正文出现 `\r` 字符
- **回撤横幅残留修复**：发起新消息时清空 `lastRollbackMessageId`，「已回退—撤销回退」横幅不再残留在输出底部
- **历史会话定位**：进入会话（非流式）时自动滚动到最新输出位置，不再停在顶部；流式中仍仅近底部才跟随
- **定时智能体任务（新能力）**：可指令智能体（schedule_task 工具）或经 REST API 创建定时任务——按完整 cron 调用 agent 在指定工作区完成给定指令。任务定义持久化到 {data_dir}/scheduled_agent_tasks.json（重启恢复）。**调度基础设施收敛为一套**：核心 TaskScheduler 升级为完整 cron 语义（引入 cron crate 解析，替代原 */N 间隔）+ 支持运行期动态注册/注销；定时 agent 任务注册进同一 TaskScheduler（复用其调度循环/运行统计/状态查询），不再用独立循环。前端「任务」面板新增「定时任务」区（列表 + 新建 + 删除）。接口：GET/POST /api/v1/scheduled-tasks、DELETE /api/v1/scheduled-tasks/{id}。

### Added
- **Tauri + React + TypeScript + Axum** 桌面应用架构（替代原 CLI-only 模式）
- **Agent Loop 架构**：LLM 自主工具调用 + 流式 SSE 响应（6 种 chunk_type）
- **VFS 双层摘要索引**：L0/L1/L2 三层内容 + LanceDB RRF 融合检索
- **StructuredMessage** 单一真相源：持久化（JSONL）、会话组装、Token 统计
- **ToolRegistry**：14 个 OpenAI function calling 兼容工具
- **Skill 系统**：6 个内置技能 + GEPA 进化引擎自动学习
- **Scheduler 定时任务**：RuleTask、MemoryTask、SummaryTask、GcTask
- **ContextPipeline**：soul → rules → retrieval → compression → assemble
- **ModelServices** 容器：统一管理 ChatService / EmbeddingService / VlmService
- **PersistentSessionManager**：VFS 持久化会话管理
- **AgentMetrics**：可观测性存储和 Agent 自省接口
- **KnowledgeIngestor**：知识库导入管道（已通过 knowledge_ingest 工具接入 Agent 流程）
- **/chat/clarify 追问链路**：Agent 澄清问题 → 用户回答 → 继续执行（前端 ClarificationBubble）
- **会话标题编辑**：POST /sessions/{id}/title + Sidebar 双击重命名
- **审批降级询问用户**：高风险操作默认需用户确认，拒绝时自动转为追问（指纹确认缓存闭环）
- **前端质量门禁**：lint + typecheck + vitest 经 `scripts/test.ps1` 执行（CI `release.yml` 仅发布构建，质量门禁暂未接入 CI）
- **核心路径 P0 测试**：MemoryExtractor 提取链路、AgentLoop 完整循环（工具调用→回答）
- **MCP 工具桥接**：配置的 MCP 服务器工具注册进 ToolRegistry，对 LLM 可见可执行（此前仅可配置/测试连接）；跨 reload 保持连接一致，关闭时显式断开
- **记忆浏览 + 统计端点**：GET /api/v1/memory（VFS 记忆命名空间读路径）+ GET /api/v1/stats（UsageStats 摘要）——补齐 scheduler/observability"只写不读"缺口
- **检索轨迹持久化**：GET /api/v1/retrieval/traces — 单次检索完整过程快照（意图分析/每步搜索分数/内容加载层级/耗时），FIFO 保留 500 条；统计是"流量计"，轨迹是"黑匣子"，用于诊断上下文路由失败
- **调度器状态端点**：GET /api/v1/scheduler/status — 定时任务一览（ID/名称/优先级/Cron/执行次数/距上次执行），补齐 scheduler"只写不读"最后一块；无模型 Provider 时返回空状态
- **审批状态端点**：GET /api/v1/approval/status — 审批链路全景（风险分级配置/自动审批规则/待人工审批/询问用户降级队列/审计记录）——此前审批完全黑盒，危险操作被拒后只能从对话里感知
- **Tauri 端口管理**：首选 3000 被占用时动态选择空闲端口（消除 server.rs/lib.rs 两处硬编码重复）；实际端口经 `window.__TIANYAN_API_BASE__` 注入前端，`getApiBase()` 优先读取——修复"端口冲突导致桌面应用无法启动"的隐患（不含认证层，单独立项）
- **检索轨迹接入结果清单**：轨迹的 `results` 字段此前恒空，现在记录最终命中 URI；删除死代码（`add_l0_search` 无真实调用点、`TokenStats`/`TokenPercentages` 与分析辅助方法仅测试使用），摘除 4 处"为调试 UI 预留"的 dead_code 豁免
- **技能/工具安全路径测试**：85 个新测试覆盖文件读写删、系统命令、HTTP 处理器与 14 个工具执行器，测试驱动修复 3 个安全缺陷（IPv6 回环 SSRF、127/8 段 SSRF、Windows verbatim 路径误拒）
- **集成测试真实路由**：server/tests 驱动真实 `create_app()`（完整 VFS+AppState），替代手工模拟假 router
- **MCP 图片链路**：MCP 工具返回的图片（如浏览器截图）base64 解码落盘 `{data_dir}/mcp_images/` 并以路径追加到工具结果，截图对 LLM 可见可访问（`call_tool_detailed` + `McpImage`/`McpCallOutput`）
- **对话图片输入**：五层全打通（前端粘贴/拖拽/选图 → API `images` 字段 → 多模态 LLM 请求 → `Part::Image` 持久化 → 历史重放与回显）；`ContentPart`/`ImageUrl` 上移 common 基础层（ADR-010）
- **子 Agent 编排增强**：`delegate_to_agent` 支持嵌套委托（树状编排，深度上限 3 + RAII guard 防失控派生）+ `max_turns`/`timeout_secs` 参数；同轮多次委托经 `execute_parallel` 天然并行
- **回答质量评测**：`core/src/eval/` LLM-as-Judge 评分式（四维度 1-10 分 + 加权总分 + 分级判定），JSON→行格式→中性分回退链，`run_eval_suite` 批处理 + 5 个黄金用例（离线基准，不接入在线链路）
- **Web 搜索与抓取**：`web_search`（结构化结果：标题/URL/摘要；DuckDuckGo 零配置后端 + 可切换 SearXNG）与 `web_fetch`（可读正文提取：标题 + 主文本 + 链接）；SSRF 防护（仅公网 http/https，与 http_request 同策略）+ 响应大小上限 + TTL 缓存 + 防注入可信度提示（[web] 配置节）
- **后台任务**：`delegate_to_agent(background: true)` fire-and-forget——立即返回 task_id，任务独立运行；完成时自动向父会话注入 System 通知（结果摘要 + 剩余任务计数 join 信号），主 LLM 下一轮聚合继续（业界模式：opencode task(background) / Claude Code background subagents）；`task_status`/`task_cancel` 工具 + `GET /api/v1/tasks`；并发上限 4 + 任务注册表
- **会话边界技能刷新**：GEPA 进化出的新技能对新会话立即生效——新会话创建时增量注册（`SkillManager::refresh_registry` 幂等，仅注册新增）；会话内保持冻结，system 前缀稳定不破坏 prompt 缓存（启动时全量加载保留）
- **压缩点技能刷新 + 手动压缩**：上下文压缩（自动或手动触发）是会话内唯一的前缀重建时刻——压缩成功后同步清空注入上下文缓存（learned rules/memories 下一轮重新检索，GEPA 经验对会话后续阶段可见）并增量注册技能（`SkillRefresher` 钩子）；`POST /api/v1/sessions/{id}/compress` 手动压缩入口（与自动压缩共用 `maybe_compress_and_persist` 逻辑，仅触发点不同）
- **注入上下文快照持久化**：soul/rules/memories 前缀快照随会话固化（JSONL 首行 SessionHeader）——重启后旧会话沿用同一份快照，不重新检索，前缀内容与重启前一致（prompt 缓存不失效、语义不漂移）；仅在会话首次加载（无快照）与压缩点更新；旧格式会话兼容加载
- **后台任务并发正确性**：session_id 从共享可变字段（`current_session_id`）改为**调用链显式参数传递**（`execute_parallel`/`execute_single`/`delegate_to_agent`）——多会话并发 turn 不再互相覆盖归属，后台任务可靠挂到正确的父会话；任务注册表新增单调递增 `seq` 排序键（替代毫秒时间戳——同毫秒注册 + HashMap 随机迭代导致快照顺序不确定的竞态）
- **审批挂起通知**：wait_for_approval 模式（GUI 审批面板通道）挂起时，`ApprovalPendingNotifier` 把审批请求作为 System 消息注入所属会话——前台任务用户获得面板指引；**后台子 agent 的审批请求不再静默**（此前无人知晓、只能等超时拒绝），用户到审批面板批准/拒绝后任务经 oneshot 通道恢复继续
- **子任务无交互审批**（原则落地：子 agent 是主 agent 意图的执行器，任务下发即授权边界）：子任务（subagent）上下文审批**永不等待**——已确认指纹命中（主 agent 确认过）直接执行（指纹共享），未授权新危险操作立即拒绝（`request_approval_no_wait`，拒绝原因携带"主任务授权"标记）→ 子 agent 上报 → 主 agent 在主对话确认 → 指纹记录 → 重新委托；交互只发生在主 agent 与用户之间。同时修复审批调用的真实 session_id 传递（此前硬编码 "tool-execution"，挂起通知/归属全部错乱）
- **角色化子 Agent 委托**：`delegate_to_agent` 新增 `role` 参数——内置 researcher（检索/调研）/ editor（代码编辑）/ reviewer（验证/评审）三角色，各带中文系统提示与工具白名单；`tianyan.toml` 新增 `[agent_roles]` 配置节：同名角色整体覆盖内置定义，新名字新增角色；角色提供模型/系统提示/工具白名单/max_turns/timeout_secs。`model` 参数为显式模型逃生舱（优先级：显式 model > role.model > 主 Agent 模型；system_prompt：显式 > 角色 > 无；轮数/超时：显式 > 角色 > 默认 200）。角色白名单外工具调用不执行，合成错误结果回喂模型（模型可换用允许的工具重试，循环不硬失败）；未知角色在循环启动前报错并列出可用角色；后台委托与前台共用同一过滤路径
- **记忆溯源补强（G3）**：`MemoryEntry` 新增 `source_message_ids`（消息级引用）——MemoryTask 从会话 JSONL 解析消息 ID 随提取结果写入记忆（`**来源消息**` 字段）；记忆 L1 摘要携带 `来源会话`（注入上下文时出处对 LLM 可见）；`[memory] verify_preferences`（默认关闭 opt-in）开启后偏好类记忆先经 LLM 写前校验（是否稳定长期偏好），未通过/校验失败即丢弃（`MemoryExtractor::verify_preference`，保守拒绝策略）
- **技能激活可观测性（G2a）**：`AgentMetrics` 新增技能激活统计（`record_skill_call` + `query_skill_activation`，按技能 ID 计数、Top-20 排序）；`execute_call_skill` 自动记录；`self_check`/Harness 健康摘要新增 `skills_invoked` 与 `skill_calls_total`——Agent 自省可即时看到技能是否真的被激活（与 UsageStats 持久化统计互补：后者面向 `/api/v1/stats`）
- **工具短路选择（G1）**：LLM 可见工具数超过阈值（40）时按 query 相关性过滤工具 schema——核心工具集（19 个基础操作/通用检索）恒存；条件工具（knowledge_ingest/run_tests/discover_tests/verify_build/symbol_outline/lsp）按关键词表匹配；MCP 动态工具按名称/描述与 query 英文分词（≥3 字符）与中文片段（≥2 字符）重叠匹配。**执行层不受影响**（被过滤工具被调用仍正常执行，无"未加载"错误路径）；工具数 ≤40 或无用户消息时行为零变化。`[agent] shortlist_tools`（默认 true）可关闭。实现：`tool_registry/definitions_shortlisted` + `AgentLoop::tools_for_turn`
- **GEPA 候选技能验证门（G2b）**：`SkillLearningEngine` 新增 `verify_candidate`（LLM 质量审查：0-10 打分 + 问题清单）；新生成技能注册前经验证门，低于阈值（默认 6）标记为**试验性技能**——L2 内容带 `**状态**: 试验性` 标记、L0 摘要带 `[试验性]` 前缀（仍注册可发现，渐进式披露时提示谨慎使用）；验证不可用（LLM 错误/解析失败）降级正式注册，不阻塞学习回路。配置：`SkillLearningConfig.candidate_verification`（默认 true）/`candidate_score_threshold`（默认 6）
- **后台任务结果自审门（G4）**：`BackgroundTaskManager` 新增可选 `TaskReviewer`（`LlmTaskReviewer` 实现，复用 `VERDICT: PASS|FAIL|NEEDS_CHANGES` 判定格式）——后台任务完成通知（ADR-013）注入父会话前经 LLM 自审，未通过则结果前缀 `[自审未通过] {reason}` 标记（通知与 `task_status` 均携带），主 agent 复核决策，**不自动重跑**；空结果/自审不可用默认通过（不阻塞通知）。配置：`[agent] background_self_review`（默认 false opt-in，每任务多一次小调用）
- **结构化 Trace（G6）**：`observability/trace.rs`——span 模型（turn/tool/task 三类）持久化到 SQLite `trace_spans` 表（热路径内存缓冲 + 查询前自动 flush + 全局保留窗口 10K 条清理）；埋点：AgentLoop 每轮（含 token 消耗）、execute_single 每工具（参数摘要 + 耗时 + 成败）、BackgroundTaskManager 每任务终态（task_id 关联独立子树）；按 `(session_id, task_id, turn_index)` 分组回放还原调用树。API：`GET /api/v1/traces?session_id=&task_id=&limit=`（分组视图，前端回放面板数据源；G9 CI 评测闭环地基）
- **MCP streamable HTTP 传输（G7）**：`McpClient::connect_http` 支持远程 MCP 服务器（`rust-mcp-sdk` 启用 `streamable-http` feature，`with_transport_options` 入口，对齐 2026-07-28 stateless 核心规范）；配置 `[[mcp.servers]] transport = "http"` + `url`（http/https 绝对地址，非 http 前缀在发起连接前拒绝）；server 装配与 `POST /config/mcp/servers/{name}/test` 按传输方式分流（http → connect_http / 缺省 stdio 子进程）；旧配置无 transport/url 字段兼容（默认 stdio）
- **定时任务跨运行状态（G5）**：新增 `TaskStateStore`（VFS `tianyan://memory/events/task_states/` 命名空间，容错读写/删除）——`TaskContext.task_state` 供任何任务读写自己的持久状态（"carries state between runs"）；MemoryTask 示范用例：每次运行读上次周期摘要、结束后写入本次摘要（处理会话数/提取记忆数）；内置任务自包含不受影响

### Changed
- **死面清理包**：删除零调用的 `AgentMetrics::record_failure`/`failure_history`/`query_common_failures`（含 harness 摘要的 `common_failures_count` 字段）；删除恒为 Abstract 的 `SearchResult.matched_level`（无任何消费方）；删除无数据源的 `RetrievalResult.freshness_score`/`source_updated_at`（新鲜度常数 1.0 内联，排名行为逐位一致）；移除无人监听的 `tianyan-stop-stream` 快捷键死线（Ctrl+Alt+S，停止流式本就走 AbortController）
- **server 模块级静态清除**：事件 webhook 令牌与总线改经 `AppState` 直读（热更新即时生效，删 `set_event_bus`/`set_webhook_token` 及静态）；剪贴板 pending/outbox 迁入 AppState（`clipboard_outbox`/`clipboard_pending` 句柄注入，`ClipboardWriteTool::shared` 删除）——测试不再需要串行化锁（每个 AppState 独立状态）
- **调度器文档与实现对齐**：模块文档删除「使用 tokio-cron-scheduler」的不实声明（自研间隔循环 + `*/N` 简化 cron 解析，语义边界写入 `parse_cron_interval` 文档：固定值=相位忽略、日/月/星期不支持、回退 300s 告警）；移除只翻转运行标志、生产未使用的 `TaskScheduler::start()`（空操作易误导）
- **GcTask 配置接线**：`auto_cleanup` 从 `StorageConfig.auto_cleanup` 注入（原注释声称配置驱动但 new() 硬编码 true），注册处传 `[storage]` 配置；TTL 阈值保持模块默认值
- **VFS 内部重复收敛**：write/append 共用的 15 行幂等建目录块提取为 `VirtualFileSystemImpl::ensure_entry_exists`（已存在静默跳过，与 create_file 的报错语义区分）；知识摄入移除冗余双 upsert（update_metadata 前置写入会被 index_entry 的完整 payload 覆盖，content_hash 等元数据随向量 payload 一次写入）——每次摄入 LanceDB 写入减半
- **协调器三层穿透消除**：Agent 构造时从 ToolRegistry 提取后台任务/审批/待确认队列的**共享 Arc**（同一实例，非复制状态）——`approval_status`/`respond_approval`/`background_tasks`/`cancel_background_task`/`register_task_waker` 从 `Agent → AgentLoop → ToolRegistry` 穿透改为直连；删除 ToolRegistry 的纯转发 `set_task_waker`
- **LLM 输出截断收敛**：`common::llm_judge::truncate_output` 成为唯一实现（此前 4 份逐字复制：eval/judge、executor/judge、agent/background、executor/web），统一「内容被截断」标记并修复 UTF-8 字节边界 panic（CJK 安全）；`ChatCompletionResponse::first_choice_content` 收敛 3 处「取首个 choice」样板（实测探索报告高估了 judge 管道重复——提示词与回退链语义本就不同，未强行合并）
- **MCP 连接逻辑收敛**：传输分发唯一实现下沉 `mcp::McpClient::connect_from_config`（stdio/http/未知回退）；`McpClientManager` 补齐 `connect_from_config`/`sync` 并改为 `&self`（内部已同步）；server 层 `McpToolManager` 删除自建客户端注册表改为委托，配置测试端点同样走唯一分发——此前 3 处连接逻辑复制
- **`/chat` 与 `/chat/stream` 请求体瘦身**（破坏性变更）：`messages: [...]`（全量历史，服务端只读末条）→ `message: {role, content, images?}` 单条输入——历史由服务端会话持久化提供，消除冗余载荷、占位符耦合与双真相源
- **会话元数据持久化**：created_at/title/ended_at 收敛进 JSONL 首行 SessionHeader（重启恢复标题/排序，删除只写不读的 VFS custom metadata 路径）；`list_sessions` 按目录条目过滤，幽灵会话消失；记忆提取水位线迁出 Session 命名空间（`memory/events/extraction_state/`，旧 `_metadata` 自动迁移）
- **会话 JSONL 格式知识收敛**：`session::parse_message_lines` 成为唯一解析点（会话加载 / 记忆提取计数 / 消息溯源共用）；记忆提取水位线不再把首行 SessionHeader 计入（差一修复）
- **审批门控收敛**：6 个危险工具（write_file/apply_edit/apply_patch/execute_command/run_tests/verify_build）复制 6 份的审批序列合并为 `ToolRegistry::ensure_approved` 单一实现
- **使用统计刷盘接通**：`/api/v1/stats` 技能/文档计数恢复真实数据（查询前自动落库 + 每 1 分钟 `usage_stats_flush` 任务 + 退出前 shutdown 落盘）
- Workspace 多 Crate 重构（core/server/gui/tauri）
- `core/` → `tianyan-core`（lib name: `tianyan`）
- `Server` 层：知识 API 完成真实集成（ingestion + retrieval）
- `Server` 层：`anyhow` 迁移完成
- **KnowledgeIngestor** 泛型消除（4 泛型参数 → `Arc<dyn ...>` 具体 struct）
- **规则管线重构**：RuleRecorder/RuleSuggester 移至 `scheduler/tasks/`
- `DEFAULT_SOUL` 通过 `include_str!` 构建
- **审批默认关闭无人值守**：Medium/High 风险操作需用户确认；`wait_for_approval` 开关为 GUI 审批通道预留
- **AppState 复用 ModelServices**：消灭 3 处 block_in_place 重复重建（配置热更新时重建）
- **SummaryTask 已处理缓存**：超限 `clear()` 改为 FIFO 淘汰，避免全量重复 LLM 摘要
- **SSE 事件 id**：递增 chunk_id 改为每次响应唯一 id（Last-Event-ID 语义对齐）
- **前端类型契约对齐**：SkillParameter 序列化 `type` 字段、Ollama/MCP 类型统一收口、Skill 补 version/enabled
- **ToolRegistry 拆分**：execute_single 270 行拆为 14 个独立工具方法（均 ≤100 行）

### Removed
- `planner/` 模块（Planner-Executor 架构废弃）
- `ModelRouter`（被 `ModelServices` 替代）
- `TokenBudget`（被 `ContentLoadStrategy::from_score()` 替代）
- `Chunker` / `DocumentChunker` / `ChunkingConfig`（VFS 双层检索替代）
- `ConversationSummarizer`（被 `ContextCompressor` 替代）
- `VisionEncoder`（被 VFS 图像双通道替代）
- `AgentHarness` wrapper（功能由 `Agent` 直接持有）
- `AgentSkills` wrapper（功能由 `Agent` 直接持有）
- `MemoryExtractionTrait`（简化为 `MemoryExtractor`）
- `ContextRetriever` trait
- `RetryService`（Providers fail fast）
- `KnowledgeSearchResult`（遗留检索管道死代码）

### Fixed
- VFS write/append 自带容错，移除上层冗余检查
- 配置查找顺序规范化：`./tianyan.toml` → `~/.config/tianyan/tianyan.toml` → `~/.tianyan/tianyan.toml`
- **SkillParameter 前后端字段名漂移**：`param_type` 序列化为 `type`，参数表单按类型正确渲染
- **错误分类结构化**：`TianyanError::not_found()/is_not_found()` 统一 13 处字符串前缀判断
- **静默错误补日志**：压缩失败、流式发送失败、快照清理等 5+ 处补 tracing
- **README API 表对齐**：全量核对 /api/v1/ 前缀与 35 个端点
- **MSW mock 对齐真实路由**：/knowledge/search 等方法修正
- **前端 typecheck/lint 全绿**：修复 42 文件 prettier 格式 + 类型错误

## [0.1.0] - 2024-01-15

### Added
- Initial release
- Basic CLI interface with `chat`, `search`, `ingest` commands
- OpenAI model support
- Local file storage backend
- Basic memory system
- Configuration file support
- Environment variable configuration

### Architecture
- Unified context storage with `tianyan://` URI scheme
- Three-layer summary for efficient context retrieval
- Virtual file system mapping to local storage
- Qdrant-based vector storage for semantic search

### Documentation
- README with installation and usage instructions
- Configuration guide
- Development guide
- Example configuration files

### Infrastructure
- GitHub Actions CI/CD pipeline
- Cross-platform build support (Linux, macOS, Windows)
- Installation scripts for all platforms

---

## Version History

| Version | Date | Description |
|---------|------|-------------|
| 0.1.0 | 2024-01-15 | Initial release |

---

## Upgrade Guide

### From 0.1.0 to Unreleased

No breaking changes in the unreleased version.

---

## Roadmap

> ⚠️ 此 Roadmap 自 2024-01 后未更新。当前架构已大幅演进，参见 [系统架构文档](./docs/archive/system-architecture.md)。

---

## Contributing

See [README](./README.md) and [AGENTS.md](./AGENTS.md) for development information.

## License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.
