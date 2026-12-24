//! 外观：色板数据 + 三套主题 + 偏好持久化。
//!
//! `Palette` 是 `Copy` 的纯数据（614 处引用都是「取一个颜色值」，为它引入 trait
//! 对象不值当）；`colors` 把这些值包成函数，与 Web 版 CSS 变量一一对应。
//!
//! ⚠️ `gpui_kit::*` 里**也有**一个 `colors` 模块（gpui 自带的颜色常量）。
//! 本模块定义自己的 `colors`，所以这里的 `use gpui_kit::*` 必须放在 `mod colors`
//! 声明之后也不会互相干扰——同名项在**本模块内**以本地定义为准。

/// 界面色板（运行时可切换：设置 → 外观）。
///
/// 用 `Copy` 的纯数据而不是 trait 对象：614 处引用都是「取一个颜色值」，
/// 为它引入间接层不值当。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Palette {
    pub(crate) bg_primary: u32,
    pub(crate) bg_secondary: u32,
    pub(crate) bg_tertiary: u32,
    pub(crate) bg_hover: u32,
    pub(crate) text_primary: u32,
    pub(crate) text_secondary: u32,
    pub(crate) text_tertiary: u32,
    pub(crate) border: u32,
    pub(crate) accent: u32,
    /// 用户消息气泡底色（**独立于 accent**：accent 还要给按钮/链接做前景色，
    /// 而气泡需要「深底 + 反白字」的成对关系，借用 accent 会让浅色主题下的
    /// 白字看不见）
    pub(crate) bubble_bg: u32,
    /// 用户消息气泡文字色（与 `bubble_bg` 成对，对比度 ≥ 4.5:1）
    pub(crate) bubble_text: u32,
    pub(crate) success: u32,
    pub(crate) error: u32,
    pub(crate) warning: u32,
}

/// 石墨灰（默认）：中性深灰，不带蓝调。
pub(crate) const PALETTE_GRAPHITE: Palette = Palette {
    bg_primary: 0x18181b,
    bg_secondary: 0x1f1f23,
    bg_tertiary: 0x2b2b31,
    bg_hover: 0x26262b,
    text_primary: 0xe9e9ec,
    text_secondary: 0xa1a1a8,
    text_tertiary: 0x75757d,
    border: 0x2f2f35,
    accent: 0x60a5fa,
    // 蓝 600 + 白字（vite `bg-blue-500 text-white` 同观感）
    bubble_bg: 0x2563eb,
    bubble_text: 0xffffff,
    success: 0x22c55e,
    error: 0xf87171,
    warning: 0xeab308,
};

/// 羊皮纸：暖米黄纸面 + 深棕墨字（白天长时间阅读比深色底省眼）。
pub(crate) const PALETTE_PARCHMENT: Palette = Palette {
    bg_primary: 0xf3ead6,
    bg_secondary: 0xe9dfc6,
    bg_tertiary: 0xdccea9,
    bg_hover: 0xe4d9bf,
    text_primary: 0x3b3226,
    text_secondary: 0x6a5c48,
    text_tertiary: 0x93856e,
    border: 0xd0c2a2,
    accent: 0x8a5524,
    // 深棕底 + 米白字（≈6.8:1）。此前是 accent 底 + 主题墨字（≈1.4:1，看不清）
    bubble_bg: 0x8a5524,
    bubble_text: 0xfff8ec,
    success: 0x4a7c3f,
    error: 0xa5372a,
    warning: 0x9a6b00,
};

/// 午夜蓝（原配色）：保留给习惯旧观感的人。
pub(crate) const PALETTE_MIDNIGHT: Palette = Palette {
    bg_primary: 0x1a1a2e,
    bg_secondary: 0x16213e,
    bg_tertiary: 0x0f3460,
    bg_hover: 0x1a1a3e,
    text_primary: 0xe4e4e7,
    text_secondary: 0xa1a1aa,
    text_tertiary: 0x71717a,
    border: 0x27272a,
    accent: 0x3b82f6,
    bubble_bg: 0x2563eb,
    bubble_text: 0xffffff,
    success: 0x22c55e,
    error: 0xef4444,
    warning: 0xeab308,
};

/// 可选外观。判别值（0/1/2）被 `ACTIVE_THEME` 当作索引，**顺序不要动**。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThemeKind {
    /// 石墨灰（默认）
    Graphite,
    /// 羊皮纸
    Parchment,
    /// 午夜蓝（旧配色）
    Midnight,
}

impl ThemeKind {
    /// 全部可选外观（设置页按此顺序列出）。
    pub(crate) const ALL: [ThemeKind; 3] = [
        ThemeKind::Graphite,
        ThemeKind::Parchment,
        ThemeKind::Midnight,
    ];

    /// 稳定标识（配置文件与自动化 API 的契约值）。
    pub(crate) fn key(self) -> &'static str {
        match self {
            ThemeKind::Graphite => "graphite",
            ThemeKind::Parchment => "parchment",
            ThemeKind::Midnight => "midnight",
        }
    }

    /// 中文名（设置页展示）。
    pub(crate) fn label(self) -> &'static str {
        match self {
            ThemeKind::Graphite => "石墨灰",
            ThemeKind::Parchment => "羊皮纸",
            ThemeKind::Midnight => "午夜蓝",
        }
    }

    /// 一句话说明（设置页副标题）。
    pub(crate) fn hint(self) -> &'static str {
        match self {
            ThemeKind::Graphite => "中性深灰，长时间盯屏不偏色",
            ThemeKind::Parchment => "暖米黄纸面 + 深棕墨字，白天看更省眼",
            ThemeKind::Midnight => "原来的深蓝配色（保留）",
        }
    }

    /// 对应色板。
    pub(crate) fn palette(self) -> Palette {
        match self {
            ThemeKind::Graphite => PALETTE_GRAPHITE,
            ThemeKind::Parchment => PALETTE_PARCHMENT,
            ThemeKind::Midnight => PALETTE_MIDNIGHT,
        }
    }

    /// 由标识反查。
    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|t| t.key() == key)
    }
}

/// 会话内容块的**几何皮肤**：只描述形状，不含任何色值。
///
/// # 为什么单独一个维度
///
/// 块体三套候选（扁平 / 细边框 / 左竖线）的差别**全在几何上**：描边宽、填充有无、
/// 圆角、左缩进、竖线宽、段间分隔线。一个色值都不含，取色一律走 [`colors`] 的
/// **角色**（`BORDER` / `TEXT_TERTIARY` / `ERROR` / `SUCCESS`），因此它与
/// [`ThemeKind`] 天然正交：3 主题 × 3 皮肤 = 9 组合，不需要为任何一格单独调色。
///
/// # 硬约束（防止退化成本质上还是硬编码）
///
/// 本结构里**不许出现 `u32` 色值**。一旦有人往里塞一个
/// `error: 0xf87171`，"主题化"就变成 9 份硬编码，正交性当场失效。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BlockSkin {
    /// 容器描边宽度（0 = 无容器）。
    pub(crate) border_w: f32,
    /// 是否用次级面（`BG_SECONDARY`）填充容器。
    pub(crate) filled: bool,
    /// 容器圆角。
    pub(crate) radius: f32,
    /// 块左侧竖线宽度（0 = 无）。**画在块自己身上**，不画在宿主容器上。
    ///
    /// 画在宿主容器的版本会把 assistant 的正文（含代码块）一起圈进去 —— 宿主容器是
    /// 整条消息，而一条消息里既有块也有正文（用户截图指出）。
    pub(crate) rail_w: f32,
    /// 展开内容的左右内边距。
    ///
    /// **必须等于 `head_pad.0`**（展开内容从**箭头列**起步）。这样 body 里的子折叠行
    /// （「工具结果」）箭头、以及代码面的左边缘，都落在与头部 chevron 同一条竖线上。
    ///
    /// 这里试过对齐「名称列」（`head_pad.0 + HEAD_GRID_W`），结果是子箭头右移 42px、
    /// 层级指示列断开 —— 用户两次圈出来否掉。名称列不参与对齐。
    /// 一致性由 `body_indent_aligns_with_chevron_column` 单测钉住。
    pub(crate) body_pad_x: f32,
    /// 头部内边距（水平, 垂直）。
    pub(crate) head_pad: (f32, f32),
    /// 展开内容与头部之间是否画分隔线。
    pub(crate) divider: bool,
    /// 无容器时，块与块之间的纵向呼吸（容器本身有边界时不需要）。
    pub(crate) block_gap: f32,
}

/// U1 扁平：去掉容器，靠间距与缩进组织层级。
///
/// `body_pad_x = head_pad.0`：展开内容从**箭头列**起步（子折叠行的箭头与头部 chevron
/// 同一条竖线）。`block_gap = 8` 是无容器的**必要条件** —— 见 [`crate::msg::pad_y_for`]。
const SKIN_FLAT: BlockSkin = BlockSkin {
    border_w: 0.,
    filled: false,
    radius: 0.,
    rail_w: 0.,
    body_pad_x: 2.,
    head_pad: (2., 3.),
    divider: false,
    block_gap: 8.,
};

/// U2 细边框无填充：只留一条 1px 边界，不铺底色。
const SKIN_HOLLOW: BlockSkin = BlockSkin {
    border_w: 1.,
    filled: false,
    radius: 8.,
    rail_w: 0.,
    body_pad_x: 10.,
    head_pad: (10., 4.),
    divider: true,
    block_gap: 0.,
};
/// U3 竖线轨道：块自身左侧一条 2px 竖线（其余几何同 U1）。
///
/// 轨道**画在块上**而不是宿主容器上：容器是整条消息，会把正文也圈进去。
/// 「连续步骤一条线」靠**间距进块内 padding** 实现 —— 相邻块紧贴，两根 border-left
/// 直接相接；遇到正文（没有 border-left）自然断开。见 [`crate::msg::rail_inline`]。
const SKIN_RAIL: BlockSkin = BlockSkin {
    border_w: 0.,
    filled: false,
    radius: 0.,
    rail_w: 2.,
    body_pad_x: 2.,
    head_pad: (2., 3.),
    divider: false,
    block_gap: 8.,
};

/// 块体风格的稳定标识（配置文件与自动化 API 的契约值）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockSkinKind {
    /// U1 扁平
    Flat,
    /// U2 细边框
    Hollow,
    /// U3 竖线轨道
    Rail,
}

impl BlockSkinKind {
    /// 全部可选皮肤（设置页按此顺序列出）。
    /// 顺序即设置页的列出顺序；**Hollow 排第一**（默认档，用户实测三档里只有细边框
    /// 边框观感成立，扁平与竖线都不好看）。
    pub(crate) const ALL: [BlockSkinKind; 3] = [
        BlockSkinKind::Hollow,
        BlockSkinKind::Flat,
        BlockSkinKind::Rail,
    ];

    /// 稳定标识。
    pub(crate) fn key(self) -> &'static str {
        match self {
            BlockSkinKind::Flat => "flat",
            BlockSkinKind::Hollow => "hollow",
            BlockSkinKind::Rail => "rail",
        }
    }

    /// 中文名（设置页展示）。
    pub(crate) fn label(self) -> &'static str {
        match self {
            BlockSkinKind::Flat => "扁平",
            BlockSkinKind::Hollow => "细边框",
            BlockSkinKind::Rail => "竖线轨道",
        }
    }

    /// 一句话说明（设置页副标题）。
    pub(crate) fn hint(self) -> &'static str {
        match self {
            BlockSkinKind::Flat => "去掉容器，只靠间距与缩进分层（最轻）",
            BlockSkinKind::Hollow => "只留一条细边界，不铺底色（默认）",
            BlockSkinKind::Rail => "左侧一条贯穿整组步骤的轨道（块自身无容器）",
        }
    }

    /// 对应几何参数。
    pub(crate) fn skin(self) -> BlockSkin {
        match self {
            BlockSkinKind::Flat => SKIN_FLAT,
            BlockSkinKind::Hollow => SKIN_HOLLOW,
            BlockSkinKind::Rail => SKIN_RAIL,
        }
    }

    /// 由标识反查。
    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|s| s.key() == key)
    }
}

/// 当前块体皮肤（无锁原子索引，理由同 [`ACTIVE_THEME`]）。
pub(crate) static ACTIVE_SKIN: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(BlockSkinKind::Hollow as u8);

/// 当前块体皮肤。
pub(crate) fn current_skin() -> BlockSkinKind {
    match ACTIVE_SKIN.load(std::sync::atomic::Ordering::Relaxed) {
        1 => BlockSkinKind::Hollow,
        2 => BlockSkinKind::Rail,
        _ => BlockSkinKind::Flat,
    }
}

/// 当前皮肤对应的几何参数（渲染热路径每帧调用，所以直接读原子）。
pub(crate) fn skin() -> BlockSkin {
    current_skin().skin()
}

/// 切换块体皮肤（只改变量；调用方负责 `cx.notify()` 触发重绘）。
pub(crate) fn set_skin(kind: BlockSkinKind) {
    ACTIVE_SKIN.store(kind as u8, std::sync::atomic::Ordering::Relaxed);
}

/// 当前外观（**无锁原子索引**：`colors::*()` 每帧被调几百次，连读锁都嫌重）。
pub(crate) static ACTIVE_THEME: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(ThemeKind::Graphite as u8);

/// 当前色板。
pub(crate) fn palette() -> Palette {
    match ACTIVE_THEME.load(std::sync::atomic::Ordering::Relaxed) {
        1 => PALETTE_PARCHMENT,
        2 => PALETTE_MIDNIGHT,
        _ => PALETTE_GRAPHITE,
    }
}

/// 切换外观（只改变量；调用方负责 `cx.notify()` 触发重绘）。
pub(crate) fn set_theme(kind: ThemeKind) {
    ACTIVE_THEME.store(kind as u8, std::sync::atomic::Ordering::Relaxed);
}

/// 当前外观。
pub(crate) fn current_theme() -> ThemeKind {
    match ACTIVE_THEME.load(std::sync::atomic::Ordering::Relaxed) {
        1 => ThemeKind::Parchment,
        2 => ThemeKind::Midnight,
        _ => ThemeKind::Graphite,
    }
}

/// 行内代码底色的「墨色浓度」。代码块取 0.6 倍：同样浓度下面积越大越显重。
///
/// 为什么用「主题墨色 + 低透明度」而不是某个中间面（`bg_tertiary` / `bg_secondary`）：
/// 墨色本身的方向就是对的 —— 浅色主题里它是深色，叠出来是**加深**；深色主题里它是浅色，
/// 叠出来是**提亮**。所以同一张表对三个主题都成立，将来加新主题也不必再找一个
/// 「不太深也不太浅」的中间色（午夜蓝的 `bg_hover` 就几乎和页面分不开）。
/// 浓度只是一个数，觉得重就调小。
const INLINE_CODE_INK: f32 = 0.10;

/// placeholder（输入框占位符）相对三级文字的浓度。
///
/// 占位符的颜色来源是 `muted_foreground`（`gpui-base` 的 `TextElement` 在文本为空时
/// 用它画），原来取 `text_secondary` —— 和用户填进去的真值同一浓度，空框与填好的框
/// 看起来一样，分不出哪格还没填。压到 75%：一眼看得出是示例，凑近仍读得清。
const PLACEHOLDER_INK: f32 = 0.75;

/// 把组件库主题里与 Markdown 相关的那几个 token 覆盖成天演 palette 的值。
///
/// # 为什么必须覆盖
///
/// `TextView::markdown` 渲染行内代码与代码块时，底色取自**组件库自己的** `Theme`：
/// `with_inline_code(HighlightStyle { background_color: Some(theme.accent) })` 与
/// `with_code_background(theme.muted)`（见 gpui-component `src/text/mod.rs`）。而组件库
/// 的 `Theme` 与我们的 palette 是两套 —— 我们只调 `Theme::change(ThemeMode::Light/Dark)`
/// 切模式，色值仍是它内置的 neutral 系。羊皮纸走 Light 模式，行内代码底色就是
/// `neutral-100`（近白 `#f5f5f5`），落在暖米黄页面上像贴了张白纸（用户实测提出）。
///
/// # 为什么只动这几个
///
/// 组件库有 40 多个 token（`chart.*` / `danger` / `info` / `sidebar` / `tab` / `table` …），
/// 而天演界面几乎全自己画，只用到它很少几个控件。全量映射是纯负担，且每个映射都可能
/// 是一个新 bug。这里只碰 Markdown 真正会读的那几个，外加同一份样式里的
/// `border` / `link` / `selection`。`foreground` 也一并覆盖：Markdown 正文吃的是组件库
/// 的 `foreground`（不继承外层 `text_color`），不覆盖就会是中性灰而不是主题墨色。
///
/// # 为什么按语义取色
///
/// 行内代码与代码块都不取固定面，而是**主题墨色的低透明度叠加**（见 [`INLINE_CODE_INK`]）：
/// 浅色主题下加深、深色主题下提亮，天然自适应。正文墨色、链接、边框才取 palette 的实色。
///
/// # 调用时机是硬约束
///
/// `Theme::change` 内部会重新 `install_text_view_defaults`，用组件库色值把我们盖掉的
/// 再盖回去。所以本函数必须在它**之后**调用，且**每次切主题都要重调一次**。
/// 参数取 `&mut App` 而不是 `impl AppContext`：`global_mut` 是 `App` 的固有方法，
/// 不在 `AppContext` trait 上；而 `Context<T>` 实现了 `DerefMut<Target = App>`，
/// 调用点直接传 `cx` 即可自动 deref。
///
/// # 为什么改的是 config 而不是 `theme.colors`
///
/// 第一版直接写 `theme.colors.accent = …`，界面**没有任何变化**（用户实测：羊皮纸
/// 下行内代码还是白底）。原因是 `install_text_view_defaults` 在 `Theme::change` 内部
/// 就已经把当时的色值抄进 `TextViewStyle` 存成 global 了，之后再改 `colors` 不会回写
/// 那份快照。真正喂给它的输入是 `apply_config` 用的 `light_theme` / `dark_theme`，
/// 所以要改的是那两份 `ThemeConfig`。
///
/// 改完 config 还**必须再 `change` 一次**：只有它会把 config 应用成实际色值，并重装
/// text view 默认样式。少了这一步，config 改了等于没改。
pub(crate) fn sync_component_theme(palette: Palette, cx: &mut gpui_kit::App) {
    use gpui_kit::component::theme::Theme;

    // 配置里的颜色是字符串（组件库的 `Colorize` 认 tailwind 名与 `#rrggbb`）。
    fn hex(v: u32) -> gpui_kit::SharedString {
        format!("#{v:06x}").into()
    }

    // 8 位 hex 是 `#RRGGBBAA`（组件库 `parse_hex` 前 6 位 RGB、后 2 位 alpha）。
    fn ink(v: u32, alpha: f32) -> gpui_kit::SharedString {
        let a = (alpha.clamp(0., 1.) * 255.).round() as u8;
        format!("#{v:06x}{a:02x}").into()
    }

    let mode = {
        let theme = cx.global_mut::<Theme>();
        // 只改当前模式那一套：切主题时会再走一遍本函数，另一套届时自然被覆盖。
        let cfg = if theme.mode.is_dark() {
            std::rc::Rc::make_mut(&mut theme.dark_theme)
        } else {
            std::rc::Rc::make_mut(&mut theme.light_theme)
        };
        cfg.colors.foreground = Some(hex(palette.text_primary));
        // `muted_foreground` 是**输入框 placeholder** 的取色口（见 `PLACEHOLDER_INK`）。
        cfg.colors.muted_foreground = Some(ink(palette.text_tertiary, PLACEHOLDER_INK));
        // 行内代码：底色 `accent`、字色 `accent_foreground`（组件库的语义叫法）
        cfg.colors.accent = Some(ink(palette.text_primary, INLINE_CODE_INK));
        cfg.colors.accent_foreground = Some(hex(palette.text_primary));
        // 代码块底色：面积大，浓度降到 0.6 倍
        cfg.colors.muted = Some(ink(palette.text_primary, INLINE_CODE_INK * 0.6));
        cfg.colors.border = Some(hex(palette.border));
        cfg.colors.link = Some(hex(palette.accent));
        theme.mode
    };

    // 让上面改过的 config 真正生效（`apply_config` + 重装 text view 默认样式都在里面）。
    Theme::change(mode, None, cx);
}

/// 客户端偏好文件名（配置目录侧，与 `tianyan.toml` 同级）。
const PREFS_FILE_NAME: &str = "gui-prefs.json";

/// 客户端偏好文件路径：**配置目录侧**（与 `tianyan.toml` 同级，`~/.tianyan/gui-prefs.json`）。
///
/// 不进 `tianyan.toml`：那是**服务端配置**，改它要走 `PUT /config` 热更新
/// （整个 agent 会被重建）—— 为切个主题重建 agent 显然不对。也不进 VFS：
/// 这是本机 UI 偏好，属运行期状态文件。
///
/// 为什么**不**放数据目录（1.3.6 审查 Q4）：`{data_dir}` 是**服务端独占**的写域
/// （ADR-023 §4：整体搬迁是唯一的跨目录写通道）。客户端进程往里写自己的文件有
/// 两个后果：① 数据目录整体搬迁时把 UI 偏好一起搬走 —— 而它是「本机这份安装」
/// 的选择，换盘/换机器不该跟着跑；② 两个客户端指同一个数据目录时，读-改-写无锁，
/// 后写者覆盖先写者的整个文件（两个偏好维度一起丢）。配置目录（`~/.tianyan/`，
/// `find_config_file()` / `default_config_path()` 给的位置）本来就属于本机这份
/// 安装，才是对的地方。
///
/// 取不到配置目录（没有 home 目录这类极端情况）返回 `None`：调用方保持 best
/// effort —— 读走旧位置兼容，写直接放弃（丢了只是回默认主题），不 panic。
pub(crate) fn gui_prefs_path() -> Option<std::path::PathBuf> {
    let cfg = tianyan_service_config::find_config_file()
        .or_else(tianyan_service_config::default_config_path)?;
    Some(cfg.parent()?.join(PREFS_FILE_NAME))
}

/// 旧位置（1.3.6 之前）：`{data_dir}/gui_prefs.json`。
///
/// **只读**兼容：新位置没有文件时把旧值读出来（用户不会因为升级丢掉配色/块体风格），
/// 但不再往数据目录写 —— 下一次保存就落到新位置。
fn legacy_prefs_path() -> std::path::PathBuf {
    tianyan::config::get_config()
        .storage
        .data_dir
        .join("gui_prefs.json")
}

/// 读整份客户端偏好（缺失 / 损坏一律当空对象，不报错）。
///
/// 偏好文件里现在有**两个正交维度**（`theme` 配色、`block_skin` 块体风格），
/// 写任一维度都必须走「读-改-写」：早先 `save_theme_pref` 直接写
/// `{"theme": ...}` 整份覆盖，加了第二个键之后就会把另一个维度抹掉
/// （用户切配色 → 块体风格回默认，反之亦然）。
fn load_prefs() -> serde_json::Value {
    let raw = gui_prefs_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .or_else(|| std::fs::read_to_string(legacy_prefs_path()).ok());
    raw.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}))
}

/// 读一个字符串偏好（缺失 / 损坏取 `None`，由调用方给默认值）。
fn pref_str(key: &str) -> Option<String> {
    load_prefs()
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// 把一对键值合并进偏好的 JSON（保留其它键）。
///
/// 抽成纯函数是为了可测：两个正交维度共用一个文件，**互相抹掉**是最容易复发的一类
/// bug（切配色 → 块体风格回默认）。文件读写在 [`save_pref`] 里，这里只管合并。
fn merge_pref(mut v: serde_json::Value, key: &str, value: &str) -> serde_json::Value {
    if !v.is_object() {
        v = serde_json::json!({});
    }
    if let Some(obj) = v.as_object_mut() {
        obj.insert(key.to_string(), serde_json::json!(value));
    }
    v
}

/// 合并写一个字符串偏好，保留其它键（失败静默：丢了只是回默认值）。
fn save_pref(key: &str, value: &str) {
    let merged = merge_pref(load_prefs(), key, value);
    let Ok(text) = serde_json::to_string_pretty(&merged) else {
        return;
    };
    // 取不到配置目录就放弃（见 [`gui_prefs_path`]）：偏好丢了只是回默认值，
    // 不值得为它落回数据目录或打扰用户。
    let Some(path) = gui_prefs_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // 原子写（同目录临时文件 → rename）：偏好是「读-改-写」，直接 `write` 中途被
    // 打断会留下半截 JSON，下次读把两个维度一起丢回默认值。
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    if std::fs::write(&tmp, text).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// 读上次选的外观（缺失/损坏一律回落默认，不报错）。
pub(crate) fn load_theme_pref() -> ThemeKind {
    pref_str("theme")
        .and_then(|k| ThemeKind::from_key(&k))
        .unwrap_or(ThemeKind::Graphite)
}

/// 写外观偏好（失败静默：丢了只是回默认主题，不值得打扰用户）。
pub(crate) fn save_theme_pref(kind: ThemeKind) {
    save_pref("theme", kind.key());
}

/// 读上次选的块体风格（缺失/损坏一律回落**细边框**，即默认档）。
pub(crate) fn load_skin_pref() -> BlockSkinKind {
    pref_str("block_skin")
        .and_then(|k| BlockSkinKind::from_key(&k))
        .unwrap_or(BlockSkinKind::Hollow)
}

/// 写块体风格偏好（与配色互不覆盖，见 [`load_prefs`]）。
pub(crate) fn save_skin_pref(kind: BlockSkinKind) {
    save_pref("block_skin", kind.key());
}

/// 天演主题色（**运行时读全局色板**，见 [`Palette`]）。
///
/// 为什么不直接用 gpui-component 的 `Theme`：两套色板不同，混用会出现「侧栏是天演的
/// 深灰、消息区是库的灰黑」这种割裂感。这里以自有色板为单一事实源；
/// `Theme::change` 仍然保留（组件库内部控件需要它）。
///
/// 为什么是「大写函数」而不是字段访问：614 处引用都是 `colors::BG_PRIMARY()` 这种
/// 点号取值。改成 `self.palette.bg_primary` 得让每处都拿到 `self`/`cx`（渲染函数
/// 签名连带全改），为一个取色动作不值当。
pub(crate) mod colors {
    #![allow(non_snake_case)]

    use super::palette;

    /// 页面底色。
    pub fn BG_PRIMARY() -> u32 {
        palette().bg_primary
    }
    /// 侧栏 / 次级面。
    pub fn BG_SECONDARY() -> u32 {
        palette().bg_secondary
    }
    /// 三级面（选中块 / 强调块）。
    pub fn BG_TERTIARY() -> u32 {
        palette().bg_tertiary
    }
    /// hover 底色。
    pub fn BG_HOVER() -> u32 {
        palette().bg_hover
    }
    /// 主文字。
    pub fn TEXT_PRIMARY() -> u32 {
        palette().text_primary
    }
    /// 次文字。
    pub fn TEXT_SECONDARY() -> u32 {
        palette().text_secondary
    }
    /// 弱文字。
    pub fn TEXT_TERTIARY() -> u32 {
        palette().text_tertiary
    }
    /// 分隔线。
    pub fn BORDER() -> u32 {
        palette().border
    }
    /// 强调色。
    pub fn ACCENT() -> u32 {
        palette().accent
    }
    /// 用户消息气泡底色。
    pub fn BUBBLE_BG() -> u32 {
        palette().bubble_bg
    }
    /// 用户消息气泡文字色（与 `BUBBLE_BG` 成对）。
    pub fn BUBBLE_TEXT() -> u32 {
        palette().bubble_text
    }
    /// 成功。
    pub fn SUCCESS() -> u32 {
        palette().success
    }
    /// 错误。
    pub fn ERROR() -> u32 {
        palette().error
    }
    /// 警告。
    pub fn WARNING() -> u32 {
        palette().warning
    }
    /// 一级导航栏宽度（`--sidebar-collapsed-width`：64px 图标 rail）
    pub const RAIL_WIDTH: f32 = 64.;
    /// 会话列表宽度（`--sidebar-width`：280px）
    pub const LIST_WIDTH: f32 = 280.;
    /// 会话内容列宽度（Tailwind `max-w-4xl` = 896px）：消息列、底部状态条与输入卡片
    /// 三者必须同宽同左边界——`原 Web 端` 的 `ChatPanel` 用 `w-full max-w-4xl mx-auto px-4`，
    /// `ChatInput` 用 `mx-auto max-w-4xl`，靠同一个 max-width 对齐。
    pub const CHAT_MAX_W: f32 = 896.;
}

#[cfg(test)]
mod preference_tests {
    //! 偏好的**合并语义**与皮肤标识的稳定性。
    //!
    //! 为什么值得单测：偏好文件里现在有两个**正交**维度（配色 / 块体风格），而
    //! 早先 `save_theme_pref` 是整份覆盖写 `{"theme": …}` —— 加上第二个键之后，
    //! 切配色就会把块体风格抹掉（反之亦然）。这种损坏**不报错**，只表现为
    //! 「重启后设置回默认」，靠肉眼极难定位。
    //!
    //! ⚠️ 不写 `use super::*`：`super` 就是 bin crate 根（`main.rs`），glob 会把
    //! 整棵模块树拉进来，直接在 `#[test]` 展开时撞 `recursion_limit`
    //! （msg.rs 里另两处测试模块头部有同一记录）。
    use super::{merge_pref, BlockSkinKind};

    #[test]
    fn merge_pref_keeps_other_keys() {
        let v = serde_json::json!({ "theme": "parchment" });
        let merged = merge_pref(v, "block_skin", "hollow");
        assert_eq!(
            merged.get("theme").and_then(|v| v.as_str()),
            Some("parchment"),
            "写块体风格不得抹掉配色"
        );
        assert_eq!(
            merged.get("block_skin").and_then(|v| v.as_str()),
            Some("hollow")
        );
    }

    #[test]
    fn merge_pref_overwrites_same_key() {
        let v = serde_json::json!({ "theme": "parchment" });
        let merged = merge_pref(v, "theme", "midnight");
        assert_eq!(
            merged.get("theme").and_then(|v| v.as_str()),
            Some("midnight")
        );
    }

    #[test]
    fn merge_pref_replaces_non_object() {
        // 文件被写坏成数组/字符串时不能 panic，要退化成空对象再写。
        let merged = merge_pref(serde_json::json!([1, 2]), "theme", "graphite");
        assert_eq!(
            merged.get("theme").and_then(|v| v.as_str()),
            Some("graphite")
        );
    }

    #[test]
    fn skin_keys_roundtrip_and_are_unique() {
        for k in BlockSkinKind::ALL {
            assert_eq!(
                BlockSkinKind::from_key(k.key()),
                Some(k),
                "皮肤标识必须可往返"
            );
        }
        let mut keys: Vec<&str> = BlockSkinKind::ALL.iter().map(|k| k.key()).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), BlockSkinKind::ALL.len(), "标识不得重复");
        assert_eq!(BlockSkinKind::from_key("nope"), None);
    }

    /// 三档皮肤的**几何必须真的不同**：否则 `pad_y_for` 的分支退化成常量，
    /// 「换皮肤」只是换了个名字。
    #[test]
    fn skins_differ_in_surface_and_gap() {
        let flat = BlockSkinKind::Flat.skin();
        let hollow = BlockSkinKind::Hollow.skin();
        assert!(flat.border_w == 0. && !flat.filled, "U1 必须无面状容器");
        assert!(hollow.border_w > 0., "U2 必须有描边");
        assert!(
            flat.block_gap > 1.0,
            "U1 必须带间距：1px 是无容器时的粘连值"
        );
        assert!(hollow.block_gap == 0., "U2 有边框分界，不需要额外间距");
        // U3 与 U1 的差别只有一条**块级**竖线（其余几何相同）。
        assert!(BlockSkinKind::Rail.skin().rail_w > 0., "U3 必须有块级竖线");
        assert!(flat.rail_w == 0., "U1 不得有竖线");
    }

    /// **判别力**：展开内容必须从**箭头列**起步。
    ///
    /// 这是**第三版才定对**的判据：用户要的是「层级指示列贯穿上下」—— 工具结果的
    /// `›` 与工具卡头部的 `›` 在同一条竖线上。试过对齐「名称列」
    /// （`head_pad.0 + HEAD_GRID_W`），结果是子箭头右移 42px、箭头列自己断开
    /// （用户两次圈出来否掉）。写回那个值必红。
    #[test]
    fn body_indent_aligns_with_chevron_column() {
        for k in BlockSkinKind::ALL {
            let s = k.skin();
            assert_eq!(
                s.body_pad_x, s.head_pad.0,
                "{k:?}：展开内容必须与头部 chevron 同列（箭头列对齐）"
            );
        }
    }
}
