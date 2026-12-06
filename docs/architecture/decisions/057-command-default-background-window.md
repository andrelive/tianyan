# ADR-057：命令执行默认「后台启动 + 前台等待窗口」

- 状态：已实施（2026-12-05）
- 影响面：`core/src/executor/command.rs`、`core/src/agent/tool_registry/agent_ops.rs`、
  `core/src/agent/background.rs`、`core/src/agent/default_soul.md`、工具描述与目录

## 1. 问题

`execute_command` 只有两条路：同步（缺省，30s 超时即**杀进程树**并丢弃输出）与
显式 `background: true`（立即返回 task_id）。实测（`{data_dir}/tianyan.db`
`executions` 表，2026-11-13 → 12-05）：

| 指标 | 数值 |
|---|---|
| `execute_command` 调用（两个月） | 14,688 |
| `background: true` 占比 | 4.6% / 4.9%（按月） |
| 前台命令 ≥29s（撞 30s 上限） | 1,917 次（14.0%） |
| 其中**显式给了** `timeout_secs` | 1,494 次（78%），值域 300–2400s |

读法：模型不是不知道命令会久（四分之三以上的长前台命令是它自己把预算撑到
5–40 分钟），而是把「慢但会结束」的命令当成必须同步等待的步骤。工具描述
（2026-08-26 中文化时从 `long-running or persistent processes` 收窄为
「长驻进程/开发服务器/服务/监视器」）也只把 `background` 定义为常驻进程专用，
没有覆盖构建 / 测试 / 批处理。

## 2. 决策

`execute_command` 的**默认路径**改为：命令按后台机制启动（日志、输出泵、
任务注册、watcher 一条路），工具在前台等一个**窗口**。

- 窗口内结束 → 直接返回 `stdout/stderr/exit_code`（旧同步语义，零额外往返）；
- 超窗 → 转后台任务，返回 `task_id` + 已产生输出尾部，**不杀进程、不丢输出**；
- `background: true` → 窗口 0（立即返回，保持「长驻服务」语义）；
- `timeout_secs` 语义改为「愿意在前台等多久」（缺省 20s，硬上限 3600s），
  **不是「超时即失败」**；
- `ready` 不再要求显式 `background: true`（默认路径本身就按后台机制启动）；
- 窗口内完成的任务**不进任务列表、不发完成通知**（任务面板不为每条 `echo` 闪一下）；
- 后台命令完成通知**带 4KB 输出现尾部**（此前故意不带正文，模型每笔都要再调
  `task_status`，这一步是它不愿付的成本）；
- 并发上限 8 → 16（默认路径的命令也占额度，短命令窗口内结束即释放）。

默认窗口取 **20s**：实测 <5s 61.6%、5–9s 13.5%、10–19s 7.9%、20–29s 2.9%、
≥29s 14.0% —— 20s 覆盖约 83% 的命令走同步快路径，同时把 14% 的长尾挡在
主流程之外；30s 只多 3 个百分点却让长命令多卡 10 秒。

## 3. 否决的替代方案

| 方案 | 否决理由 |
|---|---|
| **纯默认后台**（每次命令都异步） | 85% 的命令在 20s 内结束，全部多一轮「结束本轮 → 通知 → 取结果」，按两个月 14,688 次估约 12,500 次额外 LLM 调用（约 200 次/天），而收益只落在 14% 的长尾 |
| **超时转后台**（保留前台路径，超时才移交） | 需要把已启动 child 的所有权、两个输出流与日志句柄移交给 watcher，双写 / 丢输出风险集中在最难的时序上；窗口方案进程只起一份，不存在移交，也不存在「超时后重启命令导致副作用执行两次」 |
| **保持现状 + only 改描述** | 无法解决 78% 的「显式给 1800s 硬等」——描述改得再准，模型仍会为「必须拿到结果」选择同步 |

## 4. 代价

- 执行层两条路径并存：新的 `spawn_with_wait`（工具默认路径）与旧的
- 执行层曾有两条路径并存：新的 `spawn_with_wait`（工具默认路径）与旧的
  `execute_command_action_cancellable`（**同步等满 `timeout_secs`、超时即报错**）。
  后者的消费者当时是 `run_tests` / `verify_build` / `discover_tests` 的内部同步执行，
  **这三个工具后来全部移除**，于是它已无任何生产调用者（只剩模块内的取消/超时测试）。
  2026-12-06 复核：函数文档已标注「非生产路径，新增调用一律用 `spawn_with_wait`」，
  两套超时语义的隐患收敛——生产路径只有一条，且语义是「超窗转后台」。
- 注册表新增 `announced` 标志：窗口内完成的任务由 watcher 删除条目并回传结果；
  超窗由 `announce_background` 置位并发 running 事件。交付判定与提升在同一把
  `tasks` 锁内串行化，避免「窗口到点」与「进程恰好退出」的竞态。
- 工具结果有两种形态（同步 JSON / `task_id`），模型与前端都必须两种都能处理
  （前端原本就支持后台命令卡片）。
- 短命令也占用并发额度（8 → 16 抵消排队风险）。

## 5. 验收

新增判别力测试（`core/src/executor/command.rs`、`core/src/agent/background.rs`、
`core/src/agent/tool_registry/agent_ops_tests.rs`）：

1. `test_spawn_with_wait_inline_completes_without_task_entry` —— 窗口内完成：
   返回同步输出、任务列表为空、会话计数归还；
2. `test_spawn_with_wait_exceeds_window_becomes_background` —— 超窗转后台、
   条目保留、跑完通知一次；
3. `test_spawn_with_wait_cancel_during_window` —— 窗口内取消：杀进程树、
   条目移除、返回取消错误（不分类为超时）；
4. `test_spawn_with_wait_background_does_not_rerun` —— 命令只执行一次
   （副作用不重复）；
5. `test_command_notification_includes_output_tail` + `..._tail_is_truncated`
   —— 通知直出输出尾部并按 4KB 截断；
6. `test_ready_spec_without_background_is_allowed` —— `ready` 不再要求
   `background`。
