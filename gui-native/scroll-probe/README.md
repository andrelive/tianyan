# scroll-probe — 消息列表滚动语义的回归回路

给 `gui-native/vendor/gpui-pre`（`list.rs` 的 21 处 `[天演 patch]`）提供一条**能跑**的
自动化验证。GUI 层面测不到这些：引擎的滚动/跟随/测量状态在 `ListState` 内部，
人肉点界面无法判定「1px 的上滚到底有没有被吞掉」「位置是不是被某帧悄悄挪了」。

```powershell
# 首次会完整编译一次 gpui-pre（含 test-support），之后是增量
cargo test --manifest-path gui-native\scroll-probe\Cargo.toml
```

## 它锁住的 13 条

**跟随语义**（滚轮 / 触控板 / 流式增量）：

| 用例 | 用户现象 |
|------|----------|
| `one_pixel_scroll_up_does_not_re_engage_follow` | 想往上看就被弹回底部（滚轮/触控板平滑后的第一帧增量只有 1px） |
| `streaming_growth_does_not_yank_user_back_to_tail` | 流式输出中上滚看历史，被每个新 delta 拽回底部 |
| `follow_tail_keeps_viewport_filled_when_tail_grows` | 贴底时最后一条正在增长，视口下方留白 |
| `follow_tail_smooth_streaming_growth_is_monotonic` | 每帧都在长（流式真实节奏）时位置来回翻 = 上下抖动 |
| `follow_tail_long_last_item_is_stable` | 末条本身很长时贴底不稳 |
| `fresh_list_settles_without_oscillating` | 首次打开会话首帧闪一下 |

**恢复语义**（park → 切走 → 切回）：

| 用例 | 用户现象 |
|------|----------|
| `no_measurement_noise_when_items_already_measured` | 内容没变却「跳一下」（高度重算把位置挪了） |
| `bottom_park_restore_keeps_pixel_position` | 上滚后切回，位置回到原处（含长消息内部偏移） |
| `followed_bottom_park_restore_stays_at_bottom` | 在底部切走切回，仍在底部 |
| `pinned_bottom_park_anchor_has_positive_offset` | （前提断言）0.3.15 贴底锚点带正偏移，应用层不得用「偏移 > 0」反推上滚 |
| `pinned_bottom_park_restore_stays_pinned` | 贴底切走期间末条长高，切回仍贴底（1.3.x 实测偏 200px 的那条） |

**高元素**（长输出 / 工具卡，用户原话「全都和高元素有关」）：

| 用例 | 用户现象 |
|------|----------|
| `scroll_up_steps_are_pixel_exact_with_tall_items` | 短消息 + 3000px 长输出混排，上滚 2400px（跨出已测量区 3 倍）每次仍精确移动 60px |
| `restore_anchor_beyond_shrunk_tall_item_keeps_the_item` | 切回时锚点所在长条缩到 1/6（思考块折叠），锚点不得离开那条消息 |

改动 `list.rs` 的任何 patch、或 `app.rs` 里 `new_msg_list_state` /
`scroll_to_end_if_following` / `follows_tail` / 各条 `splice` 路径，都要跑一次。

判别力说明（别把绿当成「已覆盖」）：

- 只有第 1 条是**被反向验证过**的 —— 把 `list.rs` 的「上滚 ⇒ 停跟随 / 到末尾 ⇒
  跟随」两条判断拆回两个独立 `if`，它必红（2026-11-18 那次的定案证据）；
- 其余在当前实现下是绿的，锁的是**已经修对的行为**（回归护栏）。其中第 2 条在上滚
  300px 的旧实现下也是绿的（滚得够多就踩不到那条 1px 判据）——**不能**拿它们当
  「问题已修复」的证明。
- 2026-12-10 新增的两条高元素用例同样是绿护栏，但价值在**排除**：把「引擎重算
  导致切回错位」这个当时最可疑的方向实测排除掉（2400px 上滚逐次精确、长条缩到
  1/6 锚点不离开），矛头才指向应用层判据（`restore_is_exact` 的两个旁路输入）。

## 构造口径必须与 app 一致

`build()` 里那 4 行就是 `app::new_msg_list_state` 的全部：`Top` + `400px overdraw`
+ `FollowMode::Tail` + `seed_viewport_height`。**刻意不做** `measure_all()`、不给
未测量项估值 —— 那两件事会让 `summary().height` 在「估值/真值」之间跳，是抖动的
来源（详见 `app.rs` 该函数文档）。用例里若要模拟「新项未测量」，直接 `splice` 即可。

## 为什么单独一个 workspace

- 不进 `gui-native`：那是单一根包 + 一套 MSI 打包脚本，多一个成员会给 `cargo build`
  和打包脚本引入无关的编译目标；
- 不进主 workspace：它要 `test-support` 特性，会把 `proptest`、`wayland`、`x11`
  一串测试依赖拉进内核构建图。

## 诊断日志

运行时排查用 `gui-native/src/scroll_diag.rs`（默认开启，产物在
`%LOCALAPPDATA%\tianyan\logs\gui-scroll.log`，超过 2 MB 轮转一次）。它与本目录
互补：这里锁**语义**，日志抓**现场**。
