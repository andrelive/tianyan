# gpui-pre 本地修改清单（天演 patch）

本目录是 `gpui-pre 0.3.15` 的 vendor 副本，经 `gui-native/Cargo.toml` 的
`[patch.crates-io]` 接入。**上游 crates.io 版本被替换成了这份代码** ——
它不再是「可随时 `cargo update` 的依赖」，而是一份需要维护的分叉。

## 现状：3 处滚动行为修改 + 3 处尺寸表钩子（2026-12-07 追加）

改动集中在 `src/elements/list.rs`，共 **8 个 `[天演 patch]` 标记**：3 处滚动行为修改 +
1 处 `#[allow(dead_code)]` + 尺寸表钩子 4 个（1 处 splice 行为 + 2 个 API + 1 处字段
声明）。检索：

```powershell
Select-String -Path (Get-ChildItem -Recurse gui-native\vendor\gpui-pre -Filter *.rs |
  ForEach-Object FullName) -Pattern '\[天演 patch\]'
```

### 保留的 3 处

| 位置 | 内容 | 为什么上游没覆盖 |
|------|------|------------------|
| `scroll()` | **先钳到 `scroll_max` 再减 delta** | 原式先减后钳：跟随态下 `scroll_top()` 是「末尾之后」的绝对像素（= 内容总高），比 `scroll_max`（总高 − 视口高）还大 ⇒ 任何上滚都被钳回贴底，滚一格纹丝不动 |
| `scroll()` | **跟随只由用户滚动驱动**：上滚停跟随，**向下滚到内容末尾**才重新跟随 | 上游只做了「上滚停跟随」，没有「下滚到末尾才重新跟随」；缺了它，用户回到底部后不再跟随新内容 |
| `layout_items()` | **删除布局阶段的「位置回到末尾 ⇒ 重新跟随」判据** | 它用 `summary().height` 推算底部（未测量项按 size_hint 计），上滚 1px 后位置恰在 `total − 1` 内 ⇒ 被判成「又回到末尾」⇒ 整表贴底 |
| `splice_focusable()` | 新项的 `size_hint` 取**应用层尺寸表**（原来一律 `None` ⇒ 高度按 `px(0.)` 计） | 上游把 `splice` 进来的项一律建成 `Unmeasured { size_hint: None }`，没有"预先提供尺寸"的入口 |
| `set_size_hint_provider()` | **新增 API**：注册「新项初始高度」来源 | 同上 |
| `known_heights()` | **新增 API**：导出全表已知高度，供应用层回写尺寸表 | `bounds_for_item()` 只覆盖 `ix >= scroll_top` 的已渲染项，拿不到视口上方那些正是需要缓存的 |

判别回路：`gui-native/scroll-probe` 的
`one_pixel_scroll_up_does_not_re_engage_follow`（删掉第 3 处必红）。

### 已退役（1.3.0 从 0.3.6 时代的 21 处降到 3 处）

上游在 0.3.6 → 0.3.15 之间重写了测量与滚动锚点（`ScrollAnchor` / `PendingScroll` /
`FollowMode` / `FollowState` / `pause_following_tail`），把我们当年打的多数补丁
**用另一套机制吸收**了，且带回归测试：

| 当年那处 patch 修的现象 | 上游现在的守卫（`gpui-pre` 自带用例） |
|---|---|
| 未测量项导致位置跳 / 累计高度失真 | `test_provisional_item_heights_keep_scroll_anchor`、`test_unready_measurements_preserve_pending_fraction` |
| re-measure 后位置漂回 | `test_remeasure_item_preserves_scroll_offset`、`test_remeasure_then_scroll_does_not_revert_scroll_position` |
| 首帧视口高 fallback（`seed_viewport_height`） | `test_unready_overdraw_and_backfill_preserve_scroll_anchor`、`test_unready_overdraw_stops_at_first_pending_item` |
| 子元素 autoscroll 抢占恢复位置（`suppress_autoscroll_once`） | `test_child_autoscroll_overrides_pending_and_release_fills_viewport` |
| 跟随态末条增长留白 | `test_follow_tail_stays_at_bottom_as_items_grow` |
| 跟随态被未测量项误判 | `test_follow_tail_reengagement_not_fooled_by_unmeasured_items` |

随之删除的自造 API（上游没有、应用层也已停用）：
`suppress_autoscroll` / `measure_all_requested` / `remeasure_all` /
`seed_viewport_height` / `set_uniform_item_height` / `average_item_height` /
`suppress_autoscroll_once`。

### 2026-12-07：用「尺寸表」替代当年的逐项行走定位

当年那条**逐项行走定位**没有再打 —— 换了一条更彻底的路：**给未测量项提供真实高度**。

为什么逐项行走不够：它只消除"累计求和的误差放大"，但走过的项**如果本身还没测量**，
拿到的仍然是 0 高 —— 上滚经过从未看过的高元素照样跳。

尺寸表（`SessionData::msg_heights` + 上面三个钩子）等价于官方 `VirtualList` 的
"预先提供每项尺寸"：

- **回写**：渲染时用 `known_heights()` 把上一帧测出的真实高度记进 `seq → 高度`；
- **注入**：`splice` 时经 provider 按 `seq` 取回，作为新项的 `size_hint`；
- **兜底**：从未渲染过的项按已有样本均值估值（官方口径 *"If your items are
  genuinely unmeasurable until drawn, compute a good estimate"*）；
- **失效**：视口**宽度**变化会改变换行行数 ⇒ 整表清空重测。

官方在 `VirtualList` 文档里把这条路的代价写死：measure-as-you-scroll 就是
"scrollbar jumps; scroll position drifts"，要精确只能预先给尺寸。实测复现位置：
上滚经过「用户消息（短）+ 长输出（很高）」。

## 应用层的对应面（不在 vendor 里）

patch 只保证「引擎不主动改坏位置」。应用层按 `gpui_component::message_scroller`
的口径收敛（2026-11-18 起）：

- **跟随判定只有引擎一份**：`follows_tail() = is_following_tail()`；
  `msg_scrolled_up` 退化为 park / restore 与自动化 `/state` 的旁路值；
- **切回定位的判据只依赖引擎跟随状态**（2026-12-10）：
  `restore_is_exact = !followed_tail_at_park`。曾用过的两个旁路输入都已从签名里删掉：
  `anchor_offset > 0` 在 0.3.15 的贴底表示下恒真（0.3.15 贴底锚点是归一化后的具体项）；
  `msg_scrolled_up` 只由 `scroll()` 的滚动回调更新，**滚动条拖动**
  （`set_offset_from_scrollbar`）与 `scroll_by()` 都不经过那条路。两者同时为假时
  ——「视口顶恰好对齐某条消息的顶部，偏移 == 0」——判据会把「上滚看历史」读成
  「贴底」，切回跳到会话最底部（往往正是最后一条长输出的中下部），且该状态会
  自我延续（恢复值本身是 0 ⇒ 下次 park 又存 0）。用户原话：「切回来位置在长输出
  中间附近，不能 100% 复现」。
- `scroll_to_end_if_following`：只在引擎处于跟随态时贴底；
- `restore_view_state` 复用快照 `ListState`；**不再** `measure_all()` /
  `remeasure_all()`、**不再**给未测量项设估值，`overdraw` 400px（官方值）。

## 升级 gpui-pre 的流程（必做）

1. 下载新版 `.crate`（`https://static.crates.io/crates/gpui-pre/gpui-pre-<ver>.crate`），
   解包替换本目录（**保留本文件**）。
2. 与旧版逐文件 diff（`src/elements/list.rs` 是唯一有 patch 的文件）。
3. 把 **4 个 marker** 逐条平移到新版。上游可能又吸收了若干 —— 用 `scroll-probe`
   的 13 条用例判定：**删掉某处 patch 后 13 条仍全绿** 才允许退役。
   `cargo test --manifest-path gui-native\scroll-probe\Cargo.toml`
4. 跑行为自测（顺序无关，全部通过才算同步完成）：
   - 切回一个**上滚过**的会话：位置不跳、不贴底、不闪
   - 滚到长回复**内部**再切走切回：位置保持
   - 上滚经过「用户消息 + 长输出」：**不跳**（尺寸表命中）；首次经过从未渲染过的
     区域允许一次测量修正，之后往返不再跳
   - **在会话底部**切走再切回：仍在底部（贴底时锚点带 `offset > 0` 是 0.3.15 的
     正常表示，应用层不得用「偏移 > 0」反推「用户上滚过」——1.3.x 的「切回偏几百 px」
     正是这条判据失效，修法见 `sessions.rs::restore_is_exact`）
   - 向上滚动经过高元素 / 用户消息：不跳过、不往返跳
   - 首次打开会话：不闪（首帧不落到「总高 − overdraw」）
   - 流式输出中上滚：不被拽回底部；回到底部后继续跟随
5. 门禁：`cargo fmt --check` / `cargo clippy -- -D warnings` / `cargo test`
   （gui-native 157 个单测）+ `scroll-probe` 13 条 + 一次 `build-msi.ps1` 出包冒烟。

**漏同步的后果是静默的**：编译照过、测试照绿（单测覆盖不到滚动引擎内部），
只有用户切回会话时才表现为「又跳了」。

## 解析源（与 patch 无关但同批改动）

`gui-native/.cargo/config.toml` 固定走清华 TUNA 的 crates.io 稀疏索引：升级当天
阿里云 index 仍停在 gpui-kit 0.11.0（crates.io 已发 0.12.0），解析期直接报
`failed to select a version`。TUNA 同日已有 0.12.0。切回阿里云前请确认它已同步。
