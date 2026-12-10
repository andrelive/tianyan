# ADR-065：配置槽位可替换（热重载一致性 / 进程内两份配置合一）

**日期**: 2026-12-10
**状态**: 已实施
**影响面**: `core/src/config/mod.rs`（槽位类型 + `replace_config` + 测试）、
`core/src/agent/tool_context.rs`（一处 `Arc` 解引用）、
`server/src/state.rs`（`update_config` 同步槽位）、`gui-native/src/theme.rs`（依赖解引用，无需改）

---

## 1. 问题：进程内有**两份**配置，只有一份会热更新

| 位置 | 类型 | 热重载是否更新 |
|---|---|---|
| `AppState.config` | `Arc<RwLock<TianyanConfig>>` | ✅ `update_config` 写入 |
| 进程级槽位 `CONFIG` | `OnceLock<TianyanConfig>` | ❌ 只在启动 `load_and_install` 时 `set_config` 一次 |

`set_config` 的语义是「首次注入即权威」——重复注入返回 `Err(ConfigSlotOccupied)`，这是
**有意**的（让装配层察觉有人抢先注入过）。但它同时意味着槽位**永不跟随热重载**。

于是所有读槽位的消费者在热重载后会停在启动期配置。

### 1.1 实测受害者：`view_image` 的模型能力门控

`core/src/agent/tool_context.rs:295`（`chat_model_capabilities`）读 `try_get_config()`，
解析当前会话模型的**能力标签**；唯一消费者是 `plugins/tools-fs/src/view_image.rs:66`
（ADR-050 的图片能力门控）。

失效链条（用户可见）：

1. 启动时聊天模型是**无视觉**能力的模型 → 槽位里该标签为「不支持」。
2. 用户在设置里热切换到**有视觉**能力的模型（`PUT /api/v1/config` → `update_config`）。
3. `AppState.config` 更新了，槽位**没有**。
4. 模型调用本身用新模型（`ModelServices` 被重建），但 `view_image` 门控仍读旧标签 →
   **误拒**（`assert_vision_capable` 早失败并报错）。

反方向（有视觉 → 无视觉）表现为门控放行、由上游 400 兜底——错误信息更差，但不阻塞。

### 1.2 为什么不能只修 `view_image` 这一处

槽位是「全局配置」这一概念的载体。谁读它，谁就隐含假设「配置是进程常量」。当前只有 1 处
运行期热路径（`tool_context`），但**新增消费者会重复踩坑**，且这类失效是静默的（配置改了
行为不跟着变，只在特定路径暴露）。修一处留一片，不是这个缺陷的正确修法。

## 2. 决策

### 2.1 槽位从 `OnceLock` 改为可替换

```rust
static CONFIG: RwLock<Option<Arc<TianyanConfig>>>;          // 权威配置（可替换）
static FALLBACK_CONFIG: OnceLock<Arc<TianyanConfig>>;       // 未注入时的默认值（仍一次性）
```

- `get_config() -> Arc<TianyanConfig>`：**总是**可用（未注入回退默认），返回共享的 `Arc`。
- `try_get_config() -> Option<Arc<TianyanConfig>>`：未注入返回 `None`（装配期探针语义不变）。
- `set_config(config) -> Result<(), ConfigSlotOccupied>`：**语义完全不变**——首次注入即权威，
  重复注入仍返回 `Err`。既有测试断言（"槽位已满时应拒绝重复注入"）继续成立。
- **新增** `replace_config(config) -> Option<Arc<TianyanConfig>>`：无条件替换，返回被换掉的旧值。
  热重载是它的唯一调用方（`AppState::update_config`）。

两个函数并存而不是放宽 `set_config`：两者问的是不同问题——「我是不是第一个注入者」（诊断）
与「现在权威配置是什么」（运维）。把后者塞进前者会让装配层失去察觉能力。

### 2.2 `update_config` 同步两处

```rust
*self.config.write().await = config.clone();
tianyan::config::replace_config(config.clone());   // ← 新增：槽位跟随热重载
```

顺序上先写 `AppState`（agent 消费面）再写槽位（工具消费面），两者都在同一函数内、
无条件执行（包括 MCP-only 快路径）——**配置一致性不依赖"走了哪条分支"**。

### 2.3 返回 `Arc` 而非 `&'static`

原实现返回 `&'static TianyanConfig`（`OnceLock` 语义：指针永久稳定）。改成 `Arc` 后：

- `Arc::clone` 廉价（1.2 KB 配置只需一次引用计数），`get_config()` 可安全高频调用；
- **不要跨热重载缓存这个 `Arc`**——需要最新配置时重新调用。这条写进了函数文档。

调用点适配极小：`&config.logging` / `config.storage.data_dir` 这类字段访问经 `Deref` 自动工作；
唯一需要显式改的是把 `Arc<TianyanConfig>` 当 `&TianyanConfig` 传参处
（`tool_context.rs` 的 `lookup_model_capabilities(config.as_ref(), …)`）。

## 3. 代价（诚实记录）

1. **公开 API 语义变更**：`get_config()` 的返回类型从引用变 `Arc`。仓库内真实调用点仅 4 处
   （`core::init` 日志初始化、`tool_context` 能力门控、`server` 数据目录探针、`gui-native` 主题偏好路径），
   均已核对可编译；但外部使用者（若有）会感知到。
2. **每次 `get_config()` 多一次 `RwLock` 读 + 一次引用计数**。相比原来的一次 `OnceLock::get`
   是净成本；实测不在热循环里（能力门控每张图一次），可接受。
3. **`Arc::ptr_eq` 现在只保证「同一代」**。任何"缓存配置引用以便比较"的代码在热重载后会看到
   新指针——这正是想要的语义，但需要调用方不再假设指针永恒（原测试里的 `std::ptr::eq`
   断言已改为断言「回退值与 `get_config()` 共享同一份分配」，仍成立）。
4. **未解决**：`AppState.config` 与槽位仍是两次写入、非原子。极端情况（写 `AppState` 后、
   写槽位前有消费者读取）会看到一代偏差。当前两者都在同一函数的连续语句里、无 `await`
   夹在中间（`replace_config` 是同步函数），因此窗口不可观测；若将来在中间插入 IO，需要重新评估。

## 4. 与 ADR-064 / P1 的关系

ADR-064 的 P1 遗留写着「`reload_agent` → reconcile」。**审计否掉了那条路径的收益预期**：

- `approval_gate` / `context_port` / `task_reviewer` / `model_services` / `snapshot_manager`
  全部在 `build_agent_or_wizard` **时注入 agent 内部**，"某组件变了才重建"实际等价于
  "仍然要重建整个 agent"——收益≈0。
- 真正能"不重建"的只有**不进入 agent 构造**的段，而其中 `mcp` 已在 P1 落地（差分 + 快路径）。

因此 P2 的落点从「组件级 reconcile」转为「**保证热重载在所有消费面上都生效**」——本 ADR 即其第一块。
`reload_agent` 的全量重建保留（它是正确性保障，不是性能问题）。

## 5. 验收

```
cargo test -p tianyan-core --lib   → 含 config 槽位语义测试（含新增的热重载替换断言）
cargo test -p tianyan-server --lib → 含 config_diff / mcp_registrations
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

新增断言（`test_config_slot_injection_semantics` 第 3b 步）：

- `replace_config` 返回被替换掉的旧配置（`max_turns == 42`）；
- 替换后 `get_config().agent.max_turns == 99`——**读槽位的消费者必须看到新值**；
- `set_config` 在替换后仍被拒（首次注入语义未被削弱）。
