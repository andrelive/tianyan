# ADR-066：唤醒轮剥离上一轮 reasoning（消除续写重放诱导）

**日期**: 2026-12-10
**状态**: 已实施
**影响面**: `core/src/agent/agent_core.rs`（`prepare_wake_context` + 新增纯函数 + 2 条单测）

---

## 1. 问题：唤醒轮的输入形态诱导模型"续写"

唤醒轮的输入由 [`assemble_context`] 组装，尾部形态是：

```
… assistant(reasoning_content = 上一轮思考, content = 上一轮正文)
   system(## 自动唤醒轮 …)                       ← prepare_wake_context 追加的唤醒提示
```

天演把 `reasoning_content` 回传给 provider（`model-provider-notes`：DeepSeek 的续写
需要它，**用户轮依赖这份连续性**）。但唤醒轮**不是续写**——它是"收到后台通知后新起
一轮处理"。当输入尾部是"带 reasoning 的 assistant + 一条 system"时，模型很容易把这
整段当成**尚未完成的文本**继续写。

### 1.1 实测症状（2026-12-10，`session-18efd616f0c09938` `seq=320`）

用户在 GUI 里看到一段明显错乱的正文（截图现象）：一条 assistant 消息里同时出现了

1. **上一轮**的 reasoning（"两个都在跑。等通知…"）——发起轮的内部思考；
2. **上一轮**的正文（"两路验证在跑…"）；
3. 一条 `user[后台命令完成] …`——下一条消息的**角色标记**加通知全文。

`user` 与 `[` 紧贴，是 Markdown 吞掉单换行造成的（`notice.rs` 模块文档记录过这个坑），
所以直观上像"渲染缺陷"，实际是数据层。

### 1.2 归属确认（时间戳对齐）

- 日志：`09:06:53 流式处理完成` → `09:07:21/29 两条 ExecuteCommand` → `09:07:37 唤醒轮完成`
- 该消息 `message_id` 解码时间 ＝ `09:07:37.788Z`，与"唤醒轮完成 `09:07:37.789Z`"同瞬
- 而它的 `reasoning` 是**发起轮**（09:06 之前）的思考

即：这条消息由唤醒轮写出，内容却重放了发起轮的 reasoning 与正文。

### 1.3 它不是确定性代码缺陷（全库统计）

| 判据 | 结果 |
|---|---|
| assistant 正文含 `[后台命令完成]` | **56 条 / 10 个会话**（17、14、9、4…） |
| 其中带角色标记前缀的 | **仅 1 条**（就是 `seq=320`） |
| system 通知正常落库 | 每会话 100+（121、316、211…） |

agent 在回复里**引用**通知内容是常态且正确；带 `user[` 前缀的是孤例。确定性拼接不会
只发生在一条消息上，这与"模型偶发行为"一致。

### 1.4 已排除的确定性路径（逐条带证据）

GUI 渲染（DB 正文即含）· notice 解析（要求 `role=="system"`）· provider role 映射
（`chat.rs:659-663` 正确）· assembler 的 system 分支（`assembler.rs:335` 正确）·
`message_text`（纯拼接）· 写入是否 UPDATE（`store.rs` 无 `UPDATE … SET text`）·
流式累积（`loop.rs:746` 只累积 `choice.delta.content`）· `working_set::append`
（独立 push + 落库）。

## 2. 决策

**只在唤醒轮剥离历史末条 assistant 的 `reasoning_content`。**

```rust
// prepare_wake_context 内，assemble_context 之后
strip_last_assistant_reasoning(&mut messages);
```

纯函数语义（`agent_core.rs`，`fn strip_last_assistant_reasoning(&mut [Message]) -> bool`）：

- 从尾部找到**第一条** assistant，`take()` 它的 `reasoning_content`；
- 更早的 assistant、非 assistant 消息、唤醒提示一律不动；
- 幂等（已剥过返回 `false`，供日志/测试断言）。

### 2.1 为什么只动唤醒轮，不动用户轮

用户轮的 `reasoning_content` 回传是 provider 续写的**正常输入**——DeepSeek 的思考
模型依赖它保持上下文连续。在共用组装路径（`assemble_context`）上剥离会破坏用户轮。

### 2.2 为什么不做"落库侧剥前缀"的防御

在写 assistant 消息前检测"正文是否以 `user`/`assistant`/`system` 紧跟 `[` 开头并剥掉"
也能盖住症状，但它：

- 无法区分"模型真的想输出以 `user` 开头的文本"（如解释 prompt 格式）；
- **掩盖诱导源**：真正的成因（结尾形态让模型以为在续写）会继续存在，只是被削掉一角；
- 属于启发式补丁，将来引入新的角色标记形态又要加一条规则。

先修诱导源；若剥离后仍复现，再考虑落库侧防御（届时它会作为"第二道闸"而非唯一手段）。

### 2.3 代价（诚实记录）

1. **概率性修复**：剥离 reasoning 只是**降低**诱导强度，不能保证模型永不再重放。
   DeepSeek 续写行为本身不可完全约束。可观测判据：再次出现"assistant 正文含角色标记
   前缀"的新样本，即说明本措施不足。
2. **唤醒轮失去 reasoning 连续性**：若某天需要"唤醒轮承接上一轮的思考"，本决策会成为
   障碍——那时应改为"把上一轮思考改写进唤醒提示的正文"（显式文本），而不是恢复回传。
3. **只针对最后一条**：更早的 assistant 仍带 reasoning。这是刻意的——越早的 reasoning
   离"当前续写点"越远，诱导越弱；全剥会显著改变上下文体积（reasoning 可能很长）。

## 3. 验收

```
cargo test -p tianyan-core --lib strip_last_assistant_reasoning
  strip_last_assistant_reasoning_only_touches_last_assistant … ok
  strip_last_assistant_reasoning_is_noop_without_assistant … ok
```

两条测试分别钉住：只动最后一条（更早的与唤醒提示不受影响）+ 无 assistant 时不动作。

## 4. 后续演进

- 若复现：加落库侧角色标记剥离（作为第二道闸），并在本文补记样本 id。
- 若需要唤醒轮承接思考：改为在唤醒提示里显式写入"上一轮在做什么"的摘要，而非回传
  `reasoning_content`。
