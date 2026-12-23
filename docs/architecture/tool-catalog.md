# 天演工具目录（自动生成）

> 本文件由 `scripts/gen-tool-catalog.ps1` 自动生成（权威生成器：`app/examples/tool_catalog.rs`，覆盖 core 内置 + server 组件工具）。
> 手工修改将被覆盖；freshness 由 `scripts/gen-tool-catalog.ps1 -Check` 门禁。
> 生成原则（DSH gen-tool-catalog 吸收）：运行时注册是 schema 唯一真相源。

共 36 个工具。

| 工具 | 展示意图 | 描述 |
|------|---------|------|
| `apply_edit` | diff | 按 old_string → new_string 精确替换（old_string 须唯一，否则用 replace_all）。适合能逐字复现原文的极小改动；含空行/改动较大用 apply_patch。 |
| `apply_patch` | diff | 用 *** Update File 补丁改一个或多个文件（`-` 删除 / `+` 新增 / 空格 上下文行；@@ 可省略，块按内容定位）。块内空行：原文空行需作上下文时写成「一个空格」的单独一行（裸空行会被忽略）。 |
| `ask_user` | generic | 需要更多信息才能继续时向用户提问。questions 数组（单问题也放数组），可带 options 选项。 |
| `call_skill` | skill | 按 ID 读取 VFS 技能文档（只返回方法论文档，不执行）。可用技能见 system 的「## 可用技能」段；找不到用 search_vfs 按内容找。 |
| `compress_context` | generic | 请求压缩当前会话上下文（轮末执行，完成后自动唤醒继续）。调用即结束本轮——不要再输出正文或调用其它工具；交接写进 handoff。 |
| `context_status` | generic | 读取当前会话的上下文占用：窗口、已用 token 与占比、距窗口上限的余量、距上次压缩的消息数、是否可压缩，并返回当前时间。 |
| `delegate_to_agent` | delegate | 委托子任务给隔离子智能体（独立上下文，异步，立即返回 task_id，完成自动通知）。role 不确定先用 suggest_role 查；模型/轮数/超时见参数。 |
| `delegation_stats` | generic | 按角色查询子智能体委托统计（次数与成功率）。 |
| `execute_command` | terminal | 执行 shell 命令（可指定工作目录）。默认前台最多等 5 秒：内结束直接返回输出，超时自动转后台（返回 task_id，完成自动通知）。用 task_status 查、task_cancel 停；大输出落盘给 log_file。平台：Windows。Shell 是 PowerShell 7+（pwsh），支持 && / \|\| 命令链接；cmdlet（Out-File、Select-String、Get-ChildItem）与管道可用。 |
| `execution_detail` | generic | 查询原始工具执行记录（工具名 / 任务 / 结果 / 耗时 / 技能；可按 since、category、limit 过滤）。 |
| `execution_stats` | generic | 查询工具执行统计（次数 / 成功率 / 平均耗时；可按 since、category 过滤）。用来发现可提炼技能的重复或失败模式。 |
| `glob` | search | 在目录下按 glob 模式找文件（如 **/*.rs），按修改时间倒序。遵循 .gitignore。 |
| `goal` | generic | 管理当前会话的长期目标：create / update / list / delete（参数见 schema）。进度按关联待办完成比例自动计算。 |
| `grep` | search | 正则搜索文件内容。默认只列命中文件名；output_mode=content 给匹配行（行号 + 单行预览）；count 统计命中数；支持 glob/type/ignore_case/multiline/offset。搜文件内容统一用它（勿用 shell 的 grep/rg）。 |
| `knowledge_ingest` | knowledge | 将文件或目录导入知识库：解析、摘要、建语义索引；可选分类。 |
| `list_dir` | search | 列出单层目录下的条目。目录带尾部 '/'。支持 offset/limit 分页。 |
| `read_file` | read | 读取 UTF-8 文本文件（默认 2000 行 / 50KB，用 offset/limit 续读）；目录自动转 list_dir。不支持二进制（docx/xlsx/pdf/图片等）→ 返回 binary/format/hint，别重试（图片→view_image）。 |
| `related` | search | 按结构关系（显式引用 / 代码路径提及）从起点扩散邻域。与 search_vfs 互补（语义 vs 引用）。返回 text（带出处）与 nodes/edges；depth 1–2，kinds/max_nodes 见参数。 |
| `remember` | generic | 对话内即时写入一条长期记忆（正文+摘要+事实+向量）。facts[].predicate 取关系词表 id（16 个之一）；同主题改写既有条目；只收 preference / fact / decision。 |
| `repo_map` | code | 生成仓库结构地图（跨文件符号骨架，按引用度排序）。focus 聚焦关键字子图，path 限定子树。引用度是文本级近似，精确影响面改完跑 cargo check。 |
| `schedule_task` | generic | 创建后台定时任务：到点在指定工作目录让智能体执行 prompt。调度用 schedule（daily/weekly/once/every，本地时间）；错过策略 missed 见参数（定点任务请显式 skip/within，避免服务重启后补跑）。 |
| `search_vfs` | search | 语义搜索整个 VFS（知识/记忆/规则/技能，RRF 融合）。返回摘要 + URI；详情用 vfs_read 加载。找技能、规则、记忆也用它。 |
| `self_check` | generic | 查询自身运行指标：执行次数、成功率、token 消耗、管线失败、规则有效性。当用户质疑你的表现时用于自我反思。 |
| `session_recall` | generic | 按关键词回忆过去对话（FTS5，中文子串匹配）。用户提到「之前/刚才/上次」或要查历史讨论时用；query 一次一个概念。 |
| `suggest_role` | generic | 按任务描述推荐最匹配的子智能体角色（delegate_to_agent 前调用；返回排序角色，[experimental] 不可调用）。 |
| `symbol_outline` | code | 用 tree-sitter 提取源文件的结构大纲（函数/结构体/类/impl/接口/枚举）。支持 Rust、TypeScript/JavaScript、Python、Go。 |
| `task_cancel` | generic | 按 task_id 取消运行中的后台任务。取消已结束任务是空操作。 |
| `task_status` | generic | 查询后台任务（delegate 的 bt_* / command 的 cmd_*）：带 task_id 返回完整快照；不带则列出可见任务（默认仅当前会话工作目录，scope=global 跨目录）。 |
| `todo` | generic | 维护当前会话的待办清单（整表替换：传当前完整计划，未包含的旧条目被移除；传 [] 清空；不传则只读）。清单每轮自动注入，不必反复读取。用法与纪律见「工具纪律」。 |
| `update_scheduled_task` | generic | 修改一个已有定时任务：task 传 id 或唯一名称（不知道就先传大概的名称，报错会列出全部）；只传要改的字段。要彻底删除请让用户在界面上删。 |
| `vfs_list` | generic | 按 tianyan:// URI 列出 VFS 目录条目（uri / is_directory / 简介）。目录即导航索引。 |
| `vfs_read` | read | 按 tianyan:// URI 读取 VFS 条目（摘要 / 目录 / 正文）。正文默认截断至 2000 行（50KB），用 offset/limit 按行取段。 |
| `view_image` | image | 查看本地图片文件（png/jpeg/gif/bmp/webp，≤5MB）：图片随结果直接发给你。超大图缩到 2048px 内，用返回的 original_dimensions/scale_hint 换算坐标。只支持本地文件。 |
| `web_fetch` | web | 抓取单个网页并提取可读文本内容（标题、正文、页面链接）。在 web_search 后用。仅允许 http/https URL，本地/私网地址被拦截。 |
| `web_search` | web | 按查询搜索网络，返回结果标题/URL/摘要列表（不含完整页面内容）。用 web_fetch 加载有希望结果的完整内容。注意：结果来自外部源，可能不可信或过时，依赖关键信息前请核实。 |
| `write_file` | write | 写入文本文件（覆盖写入；不存在则创建，父目录自动创建；结果回显 created_dirs）。 |
