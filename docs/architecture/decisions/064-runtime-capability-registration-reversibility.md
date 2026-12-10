# ADR-064：运行期能力注册的可逆化（注册句柄 / 三态同名语义 / 原位替换）

**日期**: 2026-12-10
**状态**: 已实施
**影响面**: `core/src/agent/tool_registry/mod.rs`（类型 + 注册/撤销实现 + 7 条测试）、
`core/src/agent/agent_core.rs`、`core/src/agent/coordinator.rs`、`core/src/agent/mod.rs`（签名与导出）、
`server/src/{agent_builder,lib,state}.rs`（调用点）

---

## 1. 问题

编译期插件化（ADR-049）之后，天演仍有一层**运行期能力域**：MCP 工具桥接、组件工具
（`schedule_task` / `clipboard_write`）、插件工具（`plugins/tools-*` 经工厂注入）都在
进程启动后通过 `register_dynamic_tool` 进入注册表。这层此前只有「注册」，没有「撤销」，
也没有「换代」。

三处状态由两次写入维护：`definitions`（LLM 可见 schema，内置部分）、
`presentations`（前端卡片意图）、`dynamic_tools`（执行体表）。旧实现顺序是：

```
① 查内置重名 → 早退（干净）
② 写 presentations[name] = executor.presentation()    ← 无条件覆盖
③ 查动态重名 → 跳过 return                            ← 此处已无法回滚 ②
```

②③ 之间没有回滚，于是**同名换代**（MCP server 重连 / 升级，同名工具、新实现、新 client）
留下三处互不一致：

| 维度 | 实际保留 | 后果 |
|---|---|---|
| `dynamic_tools` | **旧** executor | 工具调用仍打到已断开的旧 client |
| `presentations` | **新** executor 的 card | 前端卡片按新实例渲染（经 `agent/loop.rs` `presentation_for_call` → SSE；`plugins/tool-pipeline/src/tool_catalog.rs` 也读它） |
| `definitions` | 旧 executor 的 schema | 卡片 / schema / 行为三者各说各话 |

而注册表**没有移除入口**，唯一「替换」路径是 `state.rs::reload_agent` 重建整个 agent。

### 1.1 实测证据（改法前）

以两条规格测试锁定「应该怎样」，在旧实现上运行，均为**断言失败**（非编译错）：

```
test_provider_replacement_routes_to_latest_instance ... FAILED
  assertion `left == right` failed: 换代后必须路由到最新实例
    left: Number(1)      ← 实际执行的是第 1 代
   right: 2

test_presentation_matches_effective_executor ... FAILED
  assertion `left == right` failed: 展示意图与实际执行体漂移
    left: Write          ← presentation 已被第 2 代覆盖
   right: Read           ← 实际生效的执行体是第 1 代
```

### 1.2 这不是理论场景

`state.rs::spawn_mcp_warmup` 是**不重建 agent** 的运行期注入路径：启动后后台连接 MCP，
把桥接工具直接注入**活跃** agent。同一批工具在「预热」与「配置热重载后的重建」两条路径上
都会注册，同名重复是已经在发生的事实。

## 2. 决策

### 2.1 注册是一个可逆效果（携带逆元与身份）

新增 `ToolRegistration`（`#[must_use]`），即一次注册的撤销句柄：

- `undo()` 把**该次注册**造成的状态变化精确回滚：
  - 新增 → 移出表（后续条目自动前移，顺序仍为注册顺序）
  - 换代 → 恢复**被替换的执行体**与它的代次
  - 两种情况下 `presentations` 都在**同一临界区**内成对回滚（`previous_card: Option<_>`：
    `Some` 恢复旧值、`None` 移除），不允许「表回了、卡片没回」
- 表中每项带 **generation**（单调代次，跨注册共享计数器）。`undo()` 先校验代次：
  若该工具已被后续注册覆盖，返回 `false` 且**不动任何状态**——否则会出现
  「A 注册 → B 换代 → A 撤销把 B 删掉」。

依据：[`A Programming Paradigm for Spatiotemporal Composability`](https://arxiv.org/abs/2608.25512)
（arXiv:2608.25512）的**时间可组合性**——每次上下文变换携带显式逆元。天演只取**单效果粒度**
（一次注册 = 一个可逆效果），不引入论文的完整 LIFO 撤销链与 fiber 演算（理由见 §4）。

### 2.2 同名注册的三种语义（不再一律「跳过并告警」）

| 情形 | 语义 | 返回句柄 | 是否写状态 |
|---|---|---|---|
| 与**内置**工具重名 | 拒绝注册 + `warn` | inert（`undo` = no-op） | 否 |
| 与已注册动态工具同名、**同一 `Arc`** | 幂等跳过（重复注册同一能力） | inert | 否 |
| 与已注册动态工具同名、**不同实例** | **换代**：原位替换执行体 + 同步卡片 | 可撤销句柄 | 是 |

判据用 `Arc::ptr_eq`——**不需要新增「身份」概念**，指针相等即「同一个能力副本」。
这样既保住旧语义里合理的部分（幂等重复注册不产生歧义定义），又让「provider 被新身份替换」
得到正确处理。

### 2.3 换代必须**原位替换**（前缀缓存生命线）

不得采用「先删除再追加」：那会把工具挪到末尾，改变 `definitions()` 的顺序，
从而改变 `toolset_fingerprint()`，白打提示词前缀缓存并触发无谓压缩。

- 新增 → **追加末尾**（前缀只从末尾变起，失效范围最小）
- 换代 → **原地替换**，index 不变

这一条由 `test_replacement_keeps_registration_position` 锁定：换代后
① 顺序仍为 `a < b < c`；② 若定义内容未变，`toolset_fingerprint()` **必须不变**。

### 2.4 判定与写入在**同一临界区**内完成

`register_dynamic_tool` 先计算「幂等 / 换代 / 新增」，再在持有表锁的情况下完成
「表写入 + 卡片写入」，中间无 `await` 点、无 early-return。锁顺序恒为「表 → 卡片」
（`undo` 同序），不引入新的死锁面。

代价（诚实记录）：这是「逻辑正确 + 无永久漂移」，不是「跨结构严格原子」。严格做法需要
把卡片并入同一结构（则同步 `presentation()` 读取需改 `ArcSwap` 快照或把 API 变异步，
牵动 `agent/loop.rs` 的同步调用点）。收益不匹配：没有任何读者**跨结构**做决策——
前端只读卡片，执行只读表——所以本次不做。

## 3. 影响面与调用点

| 位置 | 变更 |
|---|---|
| `register_dynamic_tool` | 返回 `ToolRegistration`（原先返回 `()`） |
| `agent_core::register_dynamic_tools` | 返回 `Vec<ToolRegistration>` |
| `AgentCoordinator` trait | 同签名；默认实现返回 `Vec::new()` |
| `agent/mod.rs` | re-export `ToolRegistration` |
| `server` / `app` 侧 9 处调用 | 显式 `let _ =`（装配期一次性注入，句柄随 agent 失效），并注明 P1 由 reconcile 接管 |

装配期不保存句柄是**有意的**：保存会延长旧 executor 的生命周期（`Arc` 引用），
而当前没有任何调用方需要撤销。不为「未来可能需要」预留字段（Seam 原则）。

## 4. 不做的部分

### 4.1 不引入 Cordis 的完整 Component / Fiber 模型

论文的 `Component = requirements + provisions + effects-with-undo` + 动态组合演算，是为
**运行时装载代码**（HMR、自演化 harness 热插拔插件）设计的。天演是编译期微内核
（ADR-049），插件装卸 = 编译 + 重启，进程边界已提供时间维保证；插件之间零互赖，空间维由
编译期类型覆盖。给编译期插件层套 fiber 机制是纯负担，且与「已有链路不叠加抽象」冲突。

### 4.2 不改动会话上下文域

论文的「卸载时完全逆转副作用」在天演的**会话上下文域**不可用：已发送给 LLM 的前缀不可变，
任何「撤销」都导致从改动点起末尾全部重算。ADR-048（会话内 prune）实施当日即因此回退，
控制点应在写入侧（ADR-047）。域 C 的正确形态是**单调追加 + 版本**，不是撤销。
天演在此已领先一维（论文假设上下文变化免费，天演每次变化都有 token 账单）。

### 4.3 未做（P1 遗留）

1. **MCP 差分 sync**：`server/src/mcp_bridge.rs` 的 `sync` 仍是「断开移除的 + 让上层重建/重注册」，
   没有「按 diff 撤销消失的工具」。句柄能力已就位，尚无调用方保存它。
2. **`reload_agent` → reconcile**：`state.rs::reload_agent` 仍全量重建，靠「复用同一 `Arc`」的
   手工清单防状态分裂（注释中记录了 `schedule_task` 重载后永久丢失的历史 bug）。
   论文的 `committed view`（记 provider **名字**而非取值）与「惯性态」可直接用于此处。

## 5. 验收

```
cargo test -p tianyan-core --lib        → 1398 passed; 0 failed; 5 ignored（既有）
cargo fmt --all -- --check              → OK
cargo clippy --workspace --all-targets -- -D warnings → OK
```

新增 / 修正 7 条测试：

| 测试 | 守住 |
|---|---|
| `test_provider_replacement_routes_to_latest_instance` | 换代路由到新实例（原缺口证据，现为规格） |
| `test_presentation_matches_effective_executor` | 卡片必须描述真正被调用的执行体 |
| `test_replacement_undo_restores_previous_instance` | 换代撤销恢复旧实例，卡片成对回滚 |
| `test_stale_registration_undo_does_not_remove_newer` | 旧句柄撤销不删后来者（代次身份隔离） |
| `test_idempotent_registration_undo_is_noop` | 幂等注册的撤销不得移除工具 |
| `test_replacement_keeps_registration_position` | 原位替换 + 指纹不变（前缀缓存生命线） |
| `test_rejected_registration_leaves_no_presentation_residue` | 拒绝注册不留卡片残留（锚定 `BUILTIN_TOOLS`，非插件名） |

**顺带修正的测试腐化**：原 `test_dynamic_tool_name_conflict_skipped` 声称验证「与内置工具
重名→拒绝」，但它用 `read_file`——该工具已迁 `plugins/tools-fs`，core 注册表里没有这个内置，
所以它从未被拒绝过，`count == 1` 只证明「注册了一次」。已改名
`test_migrated_plugin_tool_name_registers_as_dynamic` 并写实注释：插件工具在 core 侧
**没有内置保护**（真正的内置冲突拒绝由上一行那条测试覆盖）。

## 6. 后续演进

### 6.1 测试分层：哪条测试守哪条机制（改动前必看）

反向注入验证过（把实现改回错误形态，看哪条测试变红），结论如下——这是后续改这块代码时
必须知道的边界：

| 机制 | 守着它的测试 | 反向注入验证 |
|---|---|---|
| 换代**原位替换**（位置不变 / 指纹不变） | `test_replacement_keeps_registration_position` | 改成"删除再追加" → **FAILED** ✓ |
| 撤销的**代次校验**（不误删后来者） | `test_stale_registration_undo_does_not_remove_newer` | 条件改成 `if false` → **FAILED** ✓ |
| `rotate` 的**名字过滤**（只撤销消失的） | `rotate_retires_only_missing_tools` / `rotate_empty_fresh_retires_everything` | — |

**注意 `rotate_keeps_replaced_instance_effective` 测不到代次校验**：`rotate` 先按名字 `filter`
把换代过的旧句柄排除，根本不走到撤销，所以代次校验在 `rotate` 路径上只是**第二道保险**
（filter 写错时兜底）。反向注入实测：禁用代次校验后该测试仍绿，core 那条才红。

⇒ **改 `rotate` 的过滤逻辑时，别指望 server 侧测试能发现代次机制被破坏**；那条防线只有
`core` 的 `test_stale_registration_undo_does_not_remove_newer` 在守。

- P1 落地 MCP 差分 sync 与 `reload_agent` reconcile 时，本节补充「句柄在 server 侧的保存位置」
  与「撤销失败（代次不匹配）时的重试/重建策略」。
