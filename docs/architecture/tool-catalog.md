# 天演工具目录（自动生成）

> 本文件由 `scripts/gen-tool-catalog.ps1` 自动生成（权威生成器：`app/examples/tool_catalog.rs`，覆盖 core 内置 + server 组件工具）。
> 手工修改将被覆盖；freshness 由 `scripts/gen-tool-catalog.ps1 -Check` 门禁。
> 生成原则（DSH gen-tool-catalog 吸收）：运行时注册是 schema 唯一真相源。

共 34 个工具。

| 工具 | 展示意图 | 描述 |
|------|---------|------|
| `apply_edit` | diff | **仅用于能精确复现原文的极小改动**（单个唯一片段，如改一行）。在文件内容中查找 old_string（须唯一，多处出现需 replace_all）替换为 new_string。注意：old_string 必须**逐字节精确匹配**（含空行与缩进），漏空行、抄错缩进都会失败；若修改区域含空行/上下文、或改动较大，请改用 apply_patch（上下文锚定，更稳）。 |
| `apply_patch` | diff | 对一个或多个文件做修改的**主力编辑工具**。格式：`*** Update File: <路径>` 后直接跟 `-`（删除）/ `+`（新增）/ 空格（上下文）行，只写要改的行 + 少量上下文，不要复现整个文件。`<路径>` 可为相对会话工作目录的相对路径，或绝对路径（与 read_file / write_file 同一口径）。`@@` 块头**可省略**（工具按内容定位，无需行号）。`-`/上下文行须与当前文件内容一致。**块内空行**：整行无字符的空行按格式噪声忽略；若原文该行为空、需作为上下文行，须写成「一个空格」的单独一行（上下文行以空格前缀书写，内容可为空），写成裸空行会让期望匹配窗口少一行。小改、大改、单文件、多文件均适用；编辑前建议先 read_file 目标区确认当前内容。 |
| `ask_user` | generic | 当需要更多信息才能继续时，向用户提问。只提供 `questions` 数组（单个问题也放进数组，长度 1），每个问题一个 tab 分步展示；问题可带 `options`（字符串数组，候选选项；用户也可自行输入）。示例：{"questions":[{"question":"是否继续？","options":["继续","先停一下"]}]} |
| `call_skill` | skill | 按 ID 读取 VFS 技能文档（方法论文档：L0 摘要 + L2 详情）。技能无执行语义：读到内容后参考方法论自行用基础工具执行。可用技能清单见 system 前缀的「## 可用技能」段（近期用过的带完整摘要，其余只有一行标签），标签够判断就直接按 id 调用；标签看不出是否匹配、或清单里没有的能力，先用 search_vfs 按内容找。 |
| `compress_context` | generic | 请求压缩当前会话的上下文。**调用即表示本轮到此结束**：系统会在轮末压缩，压缩成功后自动唤醒你继续（当且仅当会话里有活跃的 goal）。所以调用后不要再输出正文或调用其它工具。handoff 写上「接下来要做什么 / 已完成什么 / 注意什么」，它会作为必须保留项进摘要，压缩后你据此接着干。何时用：context_status 显示余量紧张、或任务还很长需要提前腾空间。 |
| `context_status` | generic | 读取当前会话的上下文占用：窗口、已用 token 与占比、距窗口上限的余量、距上次压缩的消息数、是否可压缩，并返回当前时间。 |
| `delegate_to_agent` | delegate | 将子任务委托给隔离的子智能体（独立上下文）。可用 role（内置：researcher 研究 / editor 编辑 / reviewer 验证评审；其他自定义/学习角色用 suggest_role 按任务描述查询；experimental 角色不可调用）选择预设模型、系统提示、工具白名单、max_turns 与超时；用 model 显式覆盖子智能体模型。每次委托是一次性、干净上下文的子智能体（角色系统提示 + 仅此任务），不加载之前任务历史，跨任务上下文需自行在对话中携带。子智能体与主会话同构（ADR-030）：收尾统一"无工具调用"，任务完成时输出最终结果；可用 submit_result 把最终结果写入任务存储（可选结果落盘工具，返回 task_id），调用后告知主智能体结果 ID，用 task_status 查询。委托一律异步（ADR-026）：立即返回 task_id，任务独立运行；后台任务默认无超时（跑完/取消/轮数耗尽为止），仅需显式设置 timeout_secs 作为兜底守卫，真实工作用大值（>=3600）；子智能体工作通常较长（代码评审/研究/大重构常超 10 分钟），优先不设超时 + 超时用 task_cancel。**完成通知（含结果落盘位置与摘要）会自动注入本会话，不要轮询等待**：发起后继续其他工作或结束本轮，收到通知再处理（完整结果用 read_file 按通知中的路径读取）；task_cancel 中止。 |
| `delegation_stats` | generic | 按角色查询子智能体委托统计（来自 delegate_to_agent 记录）：各角色次数与成功率。可选 since（RFC3339）。用于评估当前角色组织（agent_role 注册表）是否需要演进：拆分/合并/提升/退役。 |
| `execute_command` | terminal | 执行 shell 命令（可指定工作目录与前台等待窗口）。**默认路径：命令按后台机制启动，工具在前台等一个窗口**（`timeout_secs`，缺省 20 秒，硬上限 3600 秒）：窗口内结束 → 直接返回 stdout/stderr/exit_code；超窗 → 自动转后台任务（返回 task_id），**不杀进程、输出不丢**，完成时自动通知本会话。超窗不是失败——拿到 task_id 就继续别的工作或结束本轮，不要轮询 task_status，也不要用 Start-Sleep 盯日志。 `background: true` → 窗口 0，立即返回 task_id（长驻进程/开发服务器/服务/监视器）。`timeout_secs` 只表示「愿意在前台等多久」，不是「超时即失败」；预计超过 20 秒的构建/测试/批处理通常不需要显式设置它。 `ready` → 就绪探测（port 端口监听 / pattern 日志关键词，**至少给一个**，可同时给：任一命中即就绪）：就绪即通知本会话，且该任务不再计入「等待全部完成」（长驻服务就绪 = 完成）。 用 task_status 查状态与输出尾部，task_cancel 终止（杀进程树）。 同步结果输出超限（50KB / 2000 行）自动截断并仅保留尾部；完整输出自动落盘，结果给出 log_file 与 stdout_total_bytes，可用 read_file 的 offset/limit 分页读取全文。 平台：Windows。Shell 是 PowerShell 7+（pwsh），支持 && / \|\| 命令链接；cmdlet（Out-File、Select-String、Get-ChildItem）与管道可用。 临时/中间产物（提交信息文件、一次性脚本、审计产物等）请写入系统临时目录的会话区（如 `$env:TEMP\tianyan-scratch\`），**不要**写应用数据目录根或安装目录。 |
| `execution_detail` | generic | 查询原始工具执行记录（GEPA 数据层）：近期执行含工具名、任务描述、结果、耗时、所用技能。可选 since/category/limit。用于查看某操作类的具体实例，判断是否提炼可复用技能。 |
| `execution_stats` | generic | 查询工具执行统计（GEPA 数据层）：按类计数、成功率、平均耗时。可选 since（RFC3339）过滤该时间之后的执行；可选 category 过滤一类操作（file_operation/code_operation/search_operation/test_operation/deploy_operation/analysis_operation/general_operation）。用于发现重复/失败的操作模式，再决定是否提炼新技能或规则。 |
| `glob` | search | 在目录下按 glob 模式找文件（如 **/*.rs），按修改时间倒序。遵循 .gitignore。 |
| `goal` | generic | 管理当前会话的长期目标（会话绑定，仅本会话可见）：创建/更新/列出/删除目标。目标进度按关联待办完成比例自动计算。operation: create（title 必填）/ update（id + 可选字段，status 为设置的新状态）/ list（列出本会话全部目标）/ delete（id）。 |
| `grep` | search | 用正则搜索文件内容（类似 ripgrep），用于定位。默认只列命中文件名（output_mode=files_with_matches）；要看匹配行传 output_mode=content（返回**匹配行单行预览**：行号 + 匹配行、超长截断；**不含上下文**，需要上下文时用 read_file 读匹配处附近窗口）；统计各文件命中数用 output_mode=count。结果条数默认 100、上限 200，超出即截断并附收窄/续查指引；支持 glob/type 过滤、ignore_case、multiline、offset 分页续查。搜索文件内容统一用本工具（勿用 execute_command 跑 shell 的 grep/rg/findstr）；开放式探索（摸代码布局、重构前侦察）优先用 repo_map 或子代理。 |
| `knowledge_ingest` | knowledge | 将文件或目录导入知识库：解析、摘要（L0 摘要 + L1 概览）、建立语义索引。接受文件或目录路径，可选指定分类。 |
| `list_dir` | search | 列出单层目录下的条目。目录带尾部 '/'。支持 offset/limit 分页。 |
| `read_file` | read | 读取 UTF-8 文本（源码/配置/日志/Markdown/CSV/JSON/XML/YAML/TOML），默认 2000 行/50KB，超出用 offset 续读，apply_edit 无需行号。编码：UTF-16（记事本“Unicode”）判为二进制，GBK 中文出现 �；目录自动转 list_dir。**不支持二进制**（docx/xlsx/pptx/pdf/zip/图片/音视频/可执行/数据库）：返回 binary/format/hint 无文本，别重试别猜 preview，按 hint 行事（图片→view_image），或告知用户无法直读。 |
| `repo_map` | code | 生成仓库结构地图：跨文件符号骨架，按「被引用次数」排序，一次调用替代多轮 grep 试探。用途：摸清代码布局与模块划分、定位某功能实现位置、重构前侦察影响面与耦合热点。每行 `路径:行 种类 名称(外部引用数)`；用 focus 聚焦关键字相关子图，用 path 限定子树。**引用度是文本级近似**（不做名称解析：宏展开/重导出/动态分发不可见），要精确影响面，改完跑 `cargo check`（编译器给精确清单）。 |
| `schedule_task` | generic | 创建一个后台定时任务：到点在指定工作目录调用智能体完成给定指令。【两种调度】① 定点（推荐给「每天/每周某时刻」），如 `schedule={"kind":"daily","at":"15:30"}`（本地时间），也支持 weekly / once；② 间隔，如 `schedule={"kind":"every","secs":1800}` 或旧参数 `interval_secs`（距上次执行达到间隔即触发，最小 60 秒）。【错过策略】`missed` 决定「时刻点已过但服务没在跑」时怎么办：`{"kind":"skip"}` 只在准点跑、错过等下一个（**收盘后/盘中不能跑的定点任务必须用它**）；`{"kind":"within","grace_secs":28800}` 时刻点后 8 小时内可补、超出跳过；`{"kind":"run_once"}` 错过立即补跑一次（缺省，维护类任务用）。注意 `run_once` + 间隔制的旧组合会在服务重启后立刻补跑，定点任务请显式指定 schedule 与 missed=skip/within。 |
| `search_vfs` | search | 语义化搜索整个 VFS（所有命名空间：文档/记忆/规则/技能），向量 RRF 融合。返回每条结果的 abstract + overview + URI。需要完整详情时用 vfs_read 加载。发现可用技能、检索相关规则/记忆也用本工具。 |
| `self_check` | generic | 查询自身运行指标：执行次数、成功率、token 消耗、管线失败、规则有效性。当用户质疑你的表现时用于自我反思。 |
| `session_recall` | generic | 按关键词回忆过去对话内容（FTS5 倒排索引，中文子串匹配不分词）。返回命中及附近用户/助手消息窗口（不含工具调用与结果）；命中数默认 3（上限 10）、窗口半径默认 2（上限 5），单次输出有总预算截断（超出附续查指引）。当用户提到之前说过的话（刚才/之前/上次）或需要检查历史会话讨论过什么时使用。query 写具体词、一次一个概念；需要更宽语境时用更精确的关键词再查（或经 vfs_read 读会话原文）。可传 since_days 只看最近 N 天（用于'最近/这几天'类限定）。 |
| `suggest_role` | generic | 按任务描述与各角色摘要的语义相似度，推荐最匹配的子智能体角色。在 delegate_to_agent 前调用以决定用哪个角色：传入任务文本，返回排序角色（name/score/purpose，[experimental] 表示暂不可调用）。最终选择始终由你决定。 |
| `symbol_outline` | code | 用 tree-sitter 提取源文件的结构大纲（函数/结构体/类/impl/接口/枚举）。支持 Rust、TypeScript/JavaScript、Python、Go。 |
| `task_cancel` | generic | 按 task_id 取消运行中的后台任务。取消已结束任务是空操作。 |
| `task_status` | generic | 查询后台任务（delegate bt_xxx 与 command cmd_xxx 统一）。默认范围：**当前会话工作目录**下所有会话的任务（同目录跨会话的协调面），其他工作目录的任务默认不查、不用、不提；仅当竞争问题确实跨目录时用 scope="global" 显式查全局（用完即回，其他目录信息不进入常规汇报）。带 task_id：返回该任务**完整快照**（含结果/输出尾部/日志路径；仅限可见范围）。不带 task_id：列出可见任务（**默认最近 20 条**，`limit` 可调、上限 100；条目为定位用精简字段（id/kind/status/描述截断/时间），完整内容按 task_id 查询），可选 kind 过滤（delegate\|command）。**任务完成会自动通知本会话，不要为等待而轮询**；仅当用户要求查看进度或需要任务列表时调用。 |
| `todo` | generic | 维护当前会话的待办清单（整表替换：每次传当前完整计划，未包含的旧条目即被移除；传 [] 清空；不传则只读取）。清单每轮自动注入上下文，不必反复读取。【何时用】任务 ≥3 步、步骤间有依赖、或用户要求先列计划。【何时不用】单步任务、纯问答/闲聊，不为走流程而建清单。【颗粒度】每项是可独立验证的最小单元（「跑通 3 个用例」而非「做测试」）。【必须遵守】完成一步立刻重发整表并标 completed（不要攒到最后）；进行中同时只留一个。【禁止】不要在回复正文里罗列待办：清单是数据，正文复述既不更新面板、又与面板打架。 |
| `update_scheduled_task` | generic | 修改一个**已有**的定时任务（不要为「改」而新建，那会让同一件事有两个任务并行）。【定位】`task` 传任务 id 或名称（名称必须唯一命中）；不知道叫什么就先传一个大概的名称，报错信息会列出全部现有任务（名称 / id / 当前调度）。【只改要改的】其余字段保持原值：只改 `prompt`（指令）不会让它额外跑一次；改 `schedule` 才按新时刻表从零判定（可能立刻补跑一次已过的时刻点）。【调度】与 `schedule_task` 同形：`{"kind":"daily","at":"15:30"}` / `{"kind":"weekly","weekdays":[1,3,5],"at":"09:00"}` / `{"kind":"once","at":"2026-11-05T15:30"}` / `{"kind":"every","secs":1800}`。【启停】`enabled=false` 保留定义但不再触发（想彻底删除请让用户在界面上删）。修改成功后返回新的调度描述与下次触发时间。 |
| `vfs_list` | generic | 按 tianyan:// URI 列出 VFS 目录下的条目（uri / is_directory / 简介 L0）。目录即导航索引：用于浏览知识库/技能结构、发现子条目（多文件技能的部件、文件夹内容）；命中某条目后想了解同族内容时也可用它。 |
| `vfs_read` | read | 按 tianyan:// URI 读取 VFS 条目（简介 abstract / 目录 overview / 正文 detail）。在 search_vfs 之后加载相关条目；正文默认截断至 2000 行（50KB），用 offset/limit 按行取段，对齐目录（L1）中的章节行号。 |
| `view_image` | image | 查看本地图片文件（png/jpeg/gif/bmp/webp，单张 ≤ 5MB）。图片内容会**随本工具结果一起发送给你**，你能直接看到像素，不需要其他工具转述；同一张图重复调用是幂等的（按内容 sha256 冻结副本，原文件后续被移动/修改不影响历史回放）。超大图会自动等比缩到 2048 像素以内，结果里的 original_dimensions 与 scale_hint 给出原图尺寸和坐标乘数（在原图上定位特征时按它换算）。只支持本地文件，不支持 URL；读文本仍用 read_file；要求当前模型声明视觉（vision）能力。返回 {image, sha256, mime, bytes, width, height, original_dimensions, scale_hint, path}。 |
| `web_fetch` | web | 抓取单个网页并提取可读文本内容（标题、正文、页面链接）。在 web_search 后用。仅允许 http/https URL，本地/私网地址被拦截。 |
| `web_search` | web | 按查询搜索网络，返回结果标题/URL/摘要列表（不含完整页面内容）。用 web_fetch 加载有希望结果的完整内容。注意：结果来自外部源，可能不可信或过时，依赖关键信息前请核实。 |
| `write_file` | write | 将内容写入指定路径的文件（覆盖写入；文件不存在则创建；父目录不存在时**自动创建**，返回结果的 `created_dirs` 会列出本次新建的目录，若与预期不符请及时清理）。**临时/中间产物**（提交信息文件、一次性脚本、审计产物等）请写系统临时目录的会话区（如 `$env:TEMP\\tianyan-scratch\\`），**不要**写应用数据目录根或安装目录。 |
