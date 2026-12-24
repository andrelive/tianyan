# gpui 本地修改清单（天演 patch）

本目录是 **`gpui 0.3.0`**（Zed 独立仓库 `zed-industries/gpui` 的首个 crates.io 版本，
2026-12-09 发布，Apache-2.0）的 vendor 副本，经 `gui-native/Cargo.toml` 的
`[patch.crates-io] gpui = { path = "vendor/gpui" }` 接入。**上游 crates.io 版本被替换成
了这份代码** —— 它不再是「可随时 `cargo update` 的依赖」，而是一份需要维护的分叉。

> 2026-12-21：`gpui-kit 0.12`（绑 `gpui-pre 0.3.15` 快照）→ **`gpui-kit 1.1`**（默认
> 后端 = 官方 `gpui 0.3.0`，`gpui-pre` 引擎快照包消失）。旧 `vendor/gpui-pre`
> 已删除，本目录即其继任者；8 处 patch 从 0.3.15 的 `list.rs` 原样平移到 0.3.0。

## 现状：8 个 `[天演 patch]` 标记（与 0.3.15 时代同数）

改动集中在 `src/elements/list.rs`，共 **8 个 `[天演 patch]` 标记**：3 处滚动行为修改 +
1 处 `#[allow(dead_code)]` + 尺寸表钩子 4 个（1 处 splice 行为 + 2 个 API + 1 处字段
声明）。检索：

```powershell
Select-String -Path (Get-ChildItem -Recurse gui-native\vendor\gpui -Filter *.rs |
  ForEach-Object FullName) -Pattern '\[天演 patch\]'
```

| 位置 | 内容 | 为什么上游没覆盖 |
|------|------|------------------|
| `scroll()` | **先钳到 `scroll_max` 再减 delta** | 原式先减后钳：跟随态下 `scroll_top()` 是「末尾之后」的绝对像素（= 内容总高），比 `scroll_max`（总高 − 视口高）还大 ⇒ 任何上滚都被钳回贴底，滚一格纹丝不动 |
| `scroll()` | **跟随只由用户滚动驱动**：上滚停跟随，**向下滚到内容末尾**才重新跟随 | 上游只做了「上滚停跟随」，没有「下滚到末尾才重新跟随」 |
| `layout_items()` | **删除布局阶段的「位置回到末尾 ⇒ 重新跟随」判据** | 它用 `summary().height` 推算底部（未测量项按 size_hint 计），上滚 1px 后位置恰在 `total − 1` 内 ⇒ 被判成「又回到末尾」⇒ 整表贴底 |
| `splice_focusable()` | 新项的 `size_hint` 取**应用层尺寸表**（原来一律 `None` ⇒ 高度按 `px(0.)` 计） | 上游把 `splice` 进来的项一律建成 `Unmeasured { size_hint: None }`，没有「预先提供尺寸」的入口 |
| `set_size_hint_provider()` | **新增 API**：注册「新项初始高度」来源 | 同上 |
| `known_heights()` | **新增 API**：导出全表已知高度，供应用层回写尺寸表 | `bounds_for_item()` 只覆盖 `ix >= scroll_top` 的已渲染项，拿不到视口上方那些正是需要缓存的 |

判别回路：`gui-native/scroll-probe` 的
`one_pixel_scroll_up_does_not_re_engage_follow`（删掉第 3 处必红）。

### 尺寸表（2026-12-07 起）

**给未测量项提供真实高度**：尺寸表（`SessionData::msg_heights`）等价于官方
`VirtualList` 的「预先提供每项尺寸」：

- **回写**：渲染时用 `known_heights()` 把上一帧测出的真实高度记进 `seq → 高度`；
- **注入**：`splice` 时经 provider 按 `seq` 取回，作为新项的 `size_hint`；
- **兜底**：从未渲染过的项按 role 分桶的**最大值**估值（高估只是留白，低估会串行）；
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
  `anchor_offset > 0` 在贴底表示下恒真（贴底锚点是归一化后的具体项）；
  `msg_scrolled_up` 只由 `scroll()` 的滚动回调更新，**滚动条拖动**
  （`set_offset_from_scrollbar`）与 `scroll_by()` 都不经过那条路。两者同时为假时
  ——「视口顶恰好对齐某条消息的顶部，偏移 == 0」——判据会把「上滚看历史」读成
  「贴底」，切回跳到会话最底部（往往正是最后一条长输出的中下部），且该状态会
  自我延续（恢复值本身是 0 ⇒ 下次 park 又存 0）。用户原话：「切回来位置在长输出
  中间附近，不能 100% 复现」。
- `scroll_to_end_if_following`：只在引擎处于跟随态时贴底；
- `restore_view_state` 复用快照 `ListState`；**不再** `measure_all()` /
  `remeasure_all()`；`overdraw` 400px（官方值）。

## 升级 gpui 的流程（必做）

1. 下载新版 `.crate`（`https://static.crates.io/crates/gpui/gpui-<ver>.crate`），
   解包替换本目录（**保留本文件**）。
2. 与旧版逐文件 diff（`src/elements/list.rs` 是唯一有 patch 的文件）。
3. 把 **8 个 marker** 逐条平移到新版。上游可能又吸收了若干 —— 用 `scroll-probe`
   的 13 条用例判定：**删掉某处 patch 后 13 条仍全绿** 才允许退役。
   `cargo test --manifest-path gui-native\scroll-probe\Cargo.toml`
4. 跑行为自测（顺序无关，全部通过才算同步完成）：
   - 切回一个**上滚过**的会话：位置不跳、不贴底、不闪
   - 滚到长回复**内部**再切走切回：位置保持
   - 上滚经过「用户消息 + 长输出」：**不跳**（尺寸表命中）；首次经过从未渲染过的
     区域允许一次测量修正，之后往返不再跳
   - **在会话底部**切走再切回：仍在底部（贴底时锚点表示已变，应用层不得用「偏移 > 0」
     反推「用户上滚过」——修法见 `sessions.rs::restore_is_exact`）
   - 向上滚动经过高元素 / 用户消息：不跳过、不往返跳
   - 首次打开会话：不闪（首帧不落到「总高 − overdraw」）
   - 流式输出中上滚：不被拽回底部；回到底部后继续跟随
5. 门禁：`cargo fmt --check` / `cargo clippy -- -D warnings` / `cargo test`
   （gui-native 单测）+ `scroll-probe` 13 条 + 一次 `build-msi.ps1` 出包冒烟。

**漏同步的后果是静默的**：编译照过、测试照绿（单测覆盖不到滚动引擎内部），
只有用户切回会话时才表现为「又跳了」。
