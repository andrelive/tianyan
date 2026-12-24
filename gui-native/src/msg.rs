//! 消息解析与渲染：把后端 `structured message` 变成可折叠的界面块。
//!
//! 两个层次：
//! - **解析**：`parse_segments` / `parse_msg_usage` / `parse_msg_images` —— JSON → 结构；
//! - **渲染**：`render_msg_body` 及其子函数（思考块 / 工具卡 / 页脚 / 折叠态）。
//!
//! 折叠态放 `Rc<RefCell>` 而不是 `ClientApp` 字段：`gpui_list` 的渲染闭包签名是
//! `FnMut(usize, &mut Window, &mut App)`，**拿不到** `&ClientApp`；而点击回调又必须
//! 能把状态写回并触发重绘——共享句柄 + `AppRef` 是这套框架下不引入第二份真相的写法。

use crate::theme::colors;
use crate::*;
use gpui_kit::assets::IconName;
// 呼吸圆点（`pulse_dot`）：GPUI 的动画按 `ElementId` 记账，缓动
// `pulsating_between` 是它内置的「呼吸」曲线（透明度来回摆）。`with_animation`
// 由 `AnimationExt` 提供，那个 trait 已经在 `crate::*` 的 glob 里（不必重复导入）。
use gpui_kit::{pulsating_between, Animation};
// 摘要卡片限高后可滚动（`.overflow_y_scrollbar()` 来自这个 trait）
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

/// 用户消息里图片的显示上限（对齐 vite `max-w-[240px] max-h-[240px]`）。
///
/// 宽度取**气泡内宽**：气泡上限 640 − `px_4` 两侧各 16 = 608。宽度上限比高度
/// 宽松是有意的——横截图（1024×640）按高度 240 缩放后是 384×240，正是 vite 的
/// 观感；窄窗口下再由气泡自身收窄。
const BUBBLE_IMG_MAX_W: f32 = 608.0;
/// 会话内图片的**统一高度**（不是上限，是锁定值）。
///
/// 用户实测提出两条：①「图片还保持原有大小，太影响视野」②「应该缩小并保持同一
/// 高度」。所以这里不再是 `max_h`（每张图按自己比例缩，小图还维持原高），而是
/// **锁高**：所有图高度一致、宽度按比例（见 [`fit_image_size_locked_h`]），
/// 连续多张图并排时视觉整齐。
const BUBBLE_IMG_LOCK_H: f32 = 160.0;

/// 按**锁定高度**等比缩放：高度恒为 `lock_h`，宽度按原比例；超宽图（全景/长截图）
/// 再按 `max_w` 二次收缩，避免一张超宽图把整列撑满。
pub(crate) fn fit_image_size_locked_h(w: u32, h: u32, max_w: f32, lock_h: f32) -> (f32, f32) {
    if w == 0 || h == 0 {
        return (lock_h.max(1.0), lock_h.max(1.0));
    }
    let mut sw = w as f32 * (lock_h / h as f32);
    let mut sh = lock_h;
    if sw > max_w {
        let k = max_w / sw;
        sw *= k;
        sh *= k;
    }
    (sw.max(1.0), sh.max(1.0))
}

/// 从消息 JSON 取 `usage`；`prompt_tokens == 0` 视为没有（老消息 / 提供商未上报）。
pub(crate) fn parse_msg_usage(msg: &serde_json::Value) -> Option<MsgUsage> {
    let u = msg.get("usage")?;
    let prompt_tokens = u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
    if prompt_tokens == 0 {
        return None;
    }
    Some(MsgUsage {
        prompt_tokens,
        completion_tokens: u
            .get("completion_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        cache_read: u.get("cache_read").and_then(|v| v.as_u64()).unwrap_or(0),
    })
}

/// 消息里的图片 data URL 列表（仅用户消息；空 = 没有图片）。
pub(crate) fn parse_msg_images(msg: &serde_json::Value) -> Vec<String> {
    msg.get("images")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// 后端 `timestamp`（RFC3339）→ 本地 `HH:mm:ss`；缺失/非法返回 `None`。
///
/// 历史消息**也带** `timestamp`：`ChatMessage.timestamp` 由
/// `StructuredMessage.time.created`（epoch 毫秒，落库时写入 `session_messages.ts`）
/// 转成 RFC3339（`101573f`）。所以流式与历史走**同一份**解析，界面上的落点差异只
/// 由 `ts_anchor_flags` 决定（该轮最后一条有正文的 assistant + 用户消息气泡内）。
pub(crate) fn parse_msg_ts(msg: &serde_json::Value) -> Option<String> {
    let raw = msg.get("timestamp").and_then(|v| v.as_str())?;
    let dt = chrono::DateTime::parse_from_rfc3339(raw).ok()?;
    Some(
        dt.with_timezone(&chrono::Local)
            .format("%H:%M:%S")
            .to_string(),
    )
}

/// 当前本地时钟 `HH:mm:ss`（新一轮 assistant 消息打点用）。
pub(crate) fn now_clock() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// 正文片段：纯文本 or 文件引用。
///
/// `File` 里存的是**完整绝对路径**（显示时由 [`crate::widgets::file_chip`] 省略成
/// 文件名；语义与模型读到的一致）。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InlinePiece {
    Text(String),
    File(String),
}

/// 把一段正文按行切成片段（每行一组，行内可混排文本与文件引用）。
///
/// 两种格式都认（与 Web 版 `attachments.ts` 同一口径）：
/// - **行内** `` `@file:"<路径>"` ``（当前写入口径：草稿区 chip 在发送时展开成它，
///   一行里可以有多个）；
/// - **整行** `@file:"<路径>"`（批次 1 的历史格式，**独占一行**时才认——否则
///   用户手打的「把 @file:"x.ts" 放这里」会被误判成引用）。
///
/// 半截引用（`` `@file:" 没闭合 ``）原样留在文本里：宁可显示原文，也不吞掉内容。
pub(crate) fn split_file_chips(text: &str) -> Vec<Vec<InlinePiece>> {
    const OPEN: &str = "`@file:\"";
    text.split('\n')
        .map(|line| {
            let mut out: Vec<InlinePiece> = Vec::new();
            // 整行旧格式（trim 后整行就是一个引用）
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("@file:\"") {
                if let Some(path) = rest.strip_suffix('"') {
                    if !path.is_empty() && !path.contains('"') {
                        out.push(InlinePiece::File(path.to_string()));
                        return out;
                    }
                }
            }
            let mut rest = line;
            loop {
                let Some(i) = rest.find(OPEN) else {
                    if !rest.is_empty() {
                        out.push(InlinePiece::Text(rest.to_string()));
                    }
                    break;
                };
                let after = &rest[i + OPEN.len()..];
                let Some(j) = after.find("\"`") else {
                    // 没闭合：这一行的剩余部分全是文本
                    out.push(InlinePiece::Text(rest.to_string()));
                    break;
                };
                let path = &after[..j];
                if i > 0 {
                    out.push(InlinePiece::Text(rest[..i].to_string()));
                }
                if path.is_empty() {
                    // `@file:""` 这种空路径：原样保留（不产生空 chip）
                    out.push(InlinePiece::Text(
                        rest[..i + OPEN.len() + j + 2].to_string(),
                    ));
                } else {
                    out.push(InlinePiece::File(path.to_string()));
                }
                rest = &after[j + 2..];
            }
            out
        })
        .collect()
}

/// 用户消息正文（气泡内）：文本 + 行内文件 chip。
///
/// 为什么不走 Markdown 渲染：用户气泡是强调色深底，`TextView::markdown` 用组件主题
/// 的 foreground（浅色面配色），落在深底上等于看不见（见 `render_msg_body` 里那段
/// 记录）。所以这里手排：**按行**（保留换行语义）+ **行内 flex_wrap**（文本与 chip
/// 混排），空行留一点高度，不至于把段间距吃掉。
pub(crate) fn render_user_body(text: &str) -> AnyElement {
    // ⚠️ 这里的**每一层都必须带宽度约束**（`w_full` / 文本叶节点 `min_w_0`）：
    // 改之前这里就是一句 `div().child(body_text)`，文本自然折行；改成「行内 chip 混排」
    // 后每行都包进 `flex_row`，而 taffy 里 flex 子项的 `min-width` 默认是 `auto`
    // （= 内容宽度），于是整行被文本撑到内容宽度、`flex_wrap` 永远不触发，
    // 长句直接溢出气泡被裁掉 —— 用户实测「对话流里文本不换行，后面被切掉」。
    //
    // 含文件引用时**改走自绘**（[`crate::composer_ui::RichTextBody`]）：flex 的换行以
    // item 为单位，chip 放不下就整块跳到下一行、把后面的文字一起带走（用户实测
    // 「chip 后面换行了」）。行内绕排只有自绘能表达 —— 复用输入框那套排版。
    if text.contains("`@file:\"") {
        return crate::composer_ui::RichTextBody {
            text: text.to_string(),
        }
        .into_any_element();
    }
    let mut col = div().w_full().flex().flex_col().gap_1();
    for line in split_file_chips(text) {
        let empty = line.is_empty()
            || line
                .iter()
                .all(|p| matches!(p, InlinePiece::Text(t) if t.trim().is_empty()));
        if empty {
            col = col.child(div().h(px(6.)));
            continue;
        }
        // 纯文本行（绝大多数）：**不做 flex 混排**，整段交给文本节点自己折行
        if !line.iter().any(|p| matches!(p, InlinePiece::File(_))) {
            let mut flat = String::new();
            for piece in &line {
                if let InlinePiece::Text(t) = piece {
                    flat.push_str(t);
                }
            }
            col = col.child(div().w_full().child(flat));
            continue;
        }
        // 含文件引用：文本段与 chip 混排（宽度必须有约束，见上）
        let mut row = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_1()
            .min_w_0();
        for piece in line {
            row = row.child(match piece {
                InlinePiece::Text(t) => div().min_w_0().child(t).into_any_element(),
                InlinePiece::File(p) => crate::widgets::file_chip(&p, true),
            });
        }
        col = col.child(row);
    }
    col.into_any_element()
}

/// 后端接受的图片 MIME 白名单（与 `server/src/api/chat/types.rs` 的
/// `ACCEPTED_IMAGE_DATA_URL_PREFIXES` 同一口径）。
pub(crate) const ACCEPTED_IMAGE_MIMES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/webp",
    "image/gif",
];

/// 任意图片字节 → **后端认的** `(mime, 字节)`。
///
/// 为什么需要：Windows 的剪贴板截图（Win+Shift+S / PrintScreen）给的是 **BMP**
/// （`CF_DIB`），而后端 data URL 白名单只有 PNG/JPEG/WebP/GIF —— 原样发
/// `data:image/bmp;...` 被 400 拒掉（实测：「不支持的图片格式（仅支持
/// PNG/JPEG/WebP/GIF）」）。非白名单格式在此解码后重编码成 PNG：无损，且
/// 截图 BMP 转 PNG 通常小一个量级。
///
/// 解码失败（数据损坏 / 缺对应 decoder）返回 `None`，调用方跳过该张不阻断整批。
pub(crate) fn normalize_image_for_api(mime: &str, bytes: &[u8]) -> Option<(String, Vec<u8>)> {
    if ACCEPTED_IMAGE_MIMES.contains(&mime) {
        return Some((mime.to_string(), bytes.to_vec()));
    }
    let decoded = image::load_from_memory(bytes).ok()?;
    let mut out = std::io::Cursor::new(Vec::new());
    decoded.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(("image/png".to_string(), out.into_inner()))
}

/// 图片字节 → data URL（`data:image/png;base64,...`）。
///
/// 两个入参都从 **剪贴板粘贴**（`ClipboardEntry::Image` 直接给原始字节 + 格式）与
/// **文件选择**共用：后端 `ChatRequest.message.images` 收的就是 data URL。
///
/// 8MB 上限：超大图既拖慢 base64 与 SSE 传输，也会撑爆模型上下文——超限直接跳过
/// （不阻断整批）。
pub(crate) fn bytes_to_data_url(mime: &str, bytes: &[u8]) -> Option<String> {
    use base64::Engine as _;
    if bytes.is_empty() || bytes.len() > 8 * 1024 * 1024 {
        return None;
    }
    Some(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

/// 解 data URL（`data:image/png;base64,...`）→ `(格式, 原始字节)`。
///
/// GPUI 的 `img()` 不认 data URL，但 `Image::from_bytes` 直接吃编码后的字节
/// （内部按 `ImageFormat` 解码），所以**不需要落盘**。非法/不支持的格式返回
/// `None`——图片退化为不渲染，不影响文字与气泡。
pub(crate) fn decode_data_url(src: &str) -> Option<(gpui_kit::ImageFormat, Vec<u8>)> {
    use base64::Engine as _;
    let rest = src.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    if !meta.contains(";base64") {
        return None;
    }
    let mime = meta.split(';').next().unwrap_or_default();
    let format = match mime {
        "image/png" => gpui_kit::ImageFormat::Png,
        "image/jpeg" | "image/jpg" => gpui_kit::ImageFormat::Jpeg,
        "image/webp" => gpui_kit::ImageFormat::Webp,
        "image/gif" => gpui_kit::ImageFormat::Gif,
        "image/bmp" => gpui_kit::ImageFormat::Bmp,
        _ => return None,
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    Some((format, bytes))
}

/// 读一张编码图片的**原始像素尺寸**（只解头部，不解全图）。
///
/// 为什么不用 `image::load_from_memory`：那个要整张解码（大截图 ~10ms），而这里
/// 是**渲染期**按需调用，每条消息每帧都可能命中，必须只读 header。
pub(crate) fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.into_dimensions().ok()
}

/// data URL 解码 + `Image` 构造的**一次成型**结果：`Arc<Image>` + 像素尺寸。
///
/// `Arc` 是关键（不是随手包的）：GPUI 的 `Image` 是「格式 + 字节 + id」，
/// `Image::from_bytes` 会把**整个字节缓冲再哈希一遍**求 id（大截图几 ms），而
/// `img()` 吃的正是 `Arc<Image>` —— 缓存一份即可跨帧复用同一个 id，下游
/// render-image 缓存也继续命中。
pub(crate) struct CachedImage {
    /// 可直接交给 `gpui_kit::img(ImageSource::Image(..))` 的图
    pub(crate) image: std::sync::Arc<gpui_kit::Image>,
    /// 原始像素尺寸（未知编码 → `None`，渲染侧退回 `max_w` / `max_h`）
    pub(crate) size: Option<(u32, u32)>,
}

/// 已解码图片缓存的上限（张数）。
///
/// **必须有界**：data URL 是「用户贴的截图」量级（几百 KB ~ 几 MB），无界缓存会把
/// 整段会话历史里的图片全留在内存里。24 张覆盖一屏可见图片 + 一点滚动余量。
const IMG_CACHE_CAP: usize = 24;

/// 已解码图片的有界缓存（近似 LRU：命中刷新计数值，超上限丢最小的一张）。
#[derive(Default)]
struct ImgCache {
    /// 单调计数（只在「命中 / 插入」时 +1，淘汰时丢最小的那个）
    tick: u64,
    /// 键 = `(data URL 长度, 哈希)`；值 = `(上次使用的 tick, 解码结果)`
    map: std::collections::HashMap<(usize, u64), (u64, std::sync::Arc<CachedImage>)>,
}

thread_local! {
    /// 渲染只在主线程 ⇒ 用 `thread_local` 而不是加锁的全局表（渲染期不抢锁）。
    static IMG_CACHE: std::cell::RefCell<ImgCache> = std::cell::RefCell::new(ImgCache::default());
}

/// 缓存键：`(data URL 长度, 哈希)`。
///
/// 不直接拿 data URL 当键：那是几百 KB 的字符串，键上再存一份等于内存翻倍。
/// 长度参与键，顺手把「哈希相同但长度不同」的巧合挡掉。
fn img_cache_key(src: &str) -> (usize, u64) {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    src.hash(&mut h);
    (src.len(), h.finish())
}

/// 取一张消息图片（**带缓存**）：命中则不解码、不重新哈希。
///
/// 为什么必须缓存：`render_msg_body` 每帧都跑（滚动 / 流式每个增量 / 3s 轮询都会
/// 触发整窗重渲染），有图消息一多，每帧就是 N 次 base64 全量解码 + N 次整图哈希，
/// 用户实测「消息里有几张截图时滚动发涩」。同一 data URL 永远解出同一张图，
/// 缓存命中后一帧只剩一次指针拷贝。
pub(crate) fn cached_image(src: &str) -> Option<std::sync::Arc<CachedImage>> {
    let key = img_cache_key(src);
    // 命中：只把 tick 刷一下（近似 LRU），顺手把 Arc 拷出来
    let hit = IMG_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let ImgCache { tick, map } = &mut *c;
        map.get_mut(&key).map(|(last, v)| {
            *tick += 1;
            *last = *tick;
            v.clone()
        })
    });
    if hit.is_some() {
        return hit;
    }
    // 未命中：解码（重活在借还之后做，不持任何借用）
    let (format, bytes) = decode_data_url(src)?;
    let size = image_dimensions(&bytes);
    let entry = std::sync::Arc::new(CachedImage {
        image: std::sync::Arc::new(gpui_kit::Image::from_bytes(format, bytes)),
        size,
    });
    IMG_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let ImgCache { tick, map } = &mut *c;
        if map.len() >= IMG_CACHE_CAP {
            // 淘汰最久未用的一张：容量只有两打，线性扫一遍比维护链表便宜
            let victim = map
                .iter()
                .min_by_key(|(_, (last, _))| *last)
                .map(|(k, _)| *k);
            if let Some(k) = victim {
                map.remove(&k);
            }
        }
        *tick += 1;
        map.insert(key, (*tick, entry.clone()));
    });
    Some(entry)
}

/// 消息尺寸表的键：`(seq, role 桶)`。
///
/// **为什么不是裸 `seq`**：本地占位消息（刚发出、还没落库的 user，以及正在流式的
/// assistant）`seq` 都是 0（见 `MsgRow::seq` 的约定），两个占位行于是共用一个键 ——
/// 助手那条长回复测出来的高度被记到用户气泡头上，用户气泡直接撑成一整屏空白。
/// 加上 role 桶后二者不再相撞；`seq > 0` 的历史消息本来就唯一，分桶不改变它。
pub(crate) type MsgHeightKey = (i64, u8);

/// 一条消息在尺寸表里的键（口径见 [`MsgHeightKey`]）。
pub(crate) fn msg_height_key(m: &MsgRow) -> MsgHeightKey {
    let bucket = match m.role.as_str() {
        "user" => 0u8,
        "assistant" => 1u8,
        _ => 2u8,
    };
    (m.seq, bucket)
}

/// 只拼 `text` 段（**不含**思考与工具）——`MsgRow.text` 的取值口径。
///
/// 历史教训（务必别改回去）：这里曾经是「把 segments 全拍平成一段可读文本」，
/// 思考段渲染成 Markdown 引用块 `> 🧠 思考：…`。当思考块末尾紧接正文时，
/// CommonMark 的 **lazy continuation** 会把正文第一段并进引用块——实测症状是
/// 「思考块里吞掉了回复的第一段」，正文直到第一个空行才出现；同时 `「**」`
/// 这类行内标记也被当引用块内的懒续行处理，加粗渲染随之错位。
///
/// 根因不是「拼接顺序」，而是**用一个纯文本字段承载了分块信息**。所以：
/// `MsgRow.text` 只放正文（宽度估算 / 纯文本回退用），分块真相源是 `MsgRow.segs`。
pub(crate) fn segments_body_text(msg: &serde_json::Value) -> String {
    let Some(arr) = msg.get("segments").and_then(|v| v.as_array()) else {
        return msg
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
    };
    let mut out = String::new();
    for seg in arr {
        if seg.get("type").and_then(|v| v.as_str()) != Some("text") {
            continue;
        }
        let Some(t) = seg.get("text").and_then(|v| v.as_str()) else {
            continue;
        };
        if t.is_empty() {
            continue;
        }
        // 相邻 text 段之间补一个换行（后端本会把连续正文并成一段，这里只是兜底）
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(t);
    }
    // 一个 text 段都没有（只有思考、只有工具调用，或老数据只写了顶层 thinking）：
    // 回退到 `content`。**这个兜底不能省**——修复前是「拼全部段」，那种消息至少
    // 还有思考文本可显示；只拼 text 段会让它的 `MsgRow.text` 变成空串，而
    // `render_msg_body` 在 `segs` 为空时正是靠 `text` 兜底渲染的（实测表现：
    // 消息整条空白，smoke 里「最后一条消息有正文」直接红）。
    if out.trim().is_empty() {
        return msg
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
    }
    out
}

/// 把消息 JSON 的 `segments` 解析成展示块。
///
/// ADR-002：正文的单一事实源是 `segments`（不是 `content`——后者只用于请求方向）。
/// 与 [`segments_body_text`] 的区别：那个只取正文段拼成一段纯文本（`MsgRow.text`
/// 的取值口径，给宽度估算与纯文本回退用），
/// 这个保留块类型，交给渲染层分别画成 Markdown / 灰字思考 / 工具卡片。
/// 解析消息的时间线段与工具调用（含结果）。
///
/// 返回 `(段, 工具调用)`：段只负责**顺序**，工具结果挂在消息级 `tool_calls`
/// （后端 `ToolCallWithResult`），渲染时按 `id` 关联 —— 与 Web 版
/// `SegmentBlocks` 的合并口径一致。
pub(crate) fn parse_segments(msg: &serde_json::Value) -> (Vec<Seg>, Vec<ToolCall>) {
    let mut segs: Vec<Seg> = Vec::new();
    if let Some(arr) = msg.get("segments").and_then(|v| v.as_array()) {
        for seg in arr {
            match seg.get("type").and_then(|v| v.as_str()).unwrap_or_default() {
                "text" => {
                    if let Some(t) = seg.get("text").and_then(|v| v.as_str()) {
                        if !t.trim().is_empty() {
                            segs.push(Seg::Text(t.to_string()));
                        }
                    }
                }
                "thinking" | "reasoning" => {
                    if let Some(t) = seg.get("text").and_then(|v| v.as_str()) {
                        if !t.trim().is_empty() {
                            segs.push(Seg::Thinking(t.to_string()));
                        }
                    }
                }
                "tool" => {
                    // 真实结构：{ type: "tool", tool_call: { id, name, arguments, presentation } }
                    let tc = seg.get("tool_call");
                    segs.push(Seg::Tool {
                        id: tc
                            .and_then(|v| v.get("id"))
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        name: tc
                            .and_then(|v| v.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("工具")
                            .to_string(),
                        arguments: tc
                            .and_then(|v| v.get("arguments"))
                            .map(json_as_string)
                            .unwrap_or_default(),
                        presentation: tc
                            .and_then(|v| v.get("presentation"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("generic")
                            .to_string(),
                    });
                }
                _ => {}
            }
        }
    }
    let mut tools: Vec<ToolCall> = Vec::new();
    if let Some(arr) = msg.get("tool_calls").and_then(|v| v.as_array()) {
        for tc in arr {
            let Some(id) = tc.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            tools.push(ToolCall {
                id: id.to_string(),
                name: tc
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("工具")
                    .to_string(),
                arguments: tc.get("arguments").map(json_as_string).unwrap_or_default(),
                presentation: tc
                    .get("presentation")
                    .and_then(|v| v.as_str())
                    .unwrap_or("generic")
                    .to_string(),
                result: tc
                    .get("result")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                duration_ms: tc.get("duration_ms").and_then(|v| v.as_i64()),
                error: tc
                    .get("error")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
            });
        }
    }

    // 顶层 `thinking` 回退（vite `MessageBubble` 同口径：用 `message.thinking`）。
    //
    // 后端消息既有顶层 `thinking` 字段、也有 `segments[type=thinking]`；但**早期
    // 消息只写了顶层 `thinking`**（`segments` 为空/空串）。只认 `segments` 的话，
    // 这些历史会话的思考块会凭空消失，而 Web 版正常显示——同一个会话在两个客户端
    // 里看起来不一样。放最前：思考总在正文之前。
    let has_thinking_seg = segs.iter().any(|s| matches!(s, Seg::Thinking(_)));
    if !has_thinking_seg {
        if let Some(t) = msg.get("thinking").and_then(|v| v.as_str()) {
            if !t.trim().is_empty() {
                segs.insert(0, Seg::Thinking(t.to_string()));
            }
        }
    }

    (segs, tools)
}

/// 百分号编码（查询参数值用；路径里常有空格、中文、反斜杠）。
pub(crate) fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 剥掉 hashline 行前缀（`12#AB|内容` → `内容`）。
///
/// 那是给模型做行定位用的标识（读文件工具返回的原样格式），界面展示不需要；
/// 非该格式的行原样保留，避免误伤正文里本来就有的 `|`。
pub(crate) fn strip_hashline(content: &str) -> String {
    content
        .lines()
        .map(|line| match line.split_once('|') {
            Some((head, rest)) => match head.split_once('#') {
                Some((num, _id)) if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) => {
                    rest.to_string()
                }
                _ => line.to_string(),
            },
            None => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 文件大小 → 人类可读（`1.2 KB` / `23.4 MB` / `25.3 GB`），列表里做次要信息。
pub(crate) fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= KB * KB * KB {
        format!("{:.1} GB", b / (KB * KB * KB))
    } else if b >= KB * KB {
        format!("{:.1} MB", b / (KB * KB))
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// 角色来源 → `(展示名, 颜色)`（对齐 Web 版 `SOURCE_LABEL` / `SOURCE_STYLE`：
/// 内置蓝 / 用户配置绿 / 学习演化紫）。
pub(crate) fn source_of(source: &str) -> (&'static str, u32) {
    match source {
        "builtin" => ("内置", colors::ACCENT()),
        "user" => ("用户配置", colors::SUCCESS()),
        "learned" => ("学习演化", 0xa855f7),
        _ => ("未知", colors::TEXT_TERTIARY()),
    }
}

/// JSON 值 → 字符串：字符串原样取，对象/数组序列化（工具参数可能两种形态）。
pub(crate) fn json_as_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 工具展示意图 → `(图标, 标签)`。
///
/// 与 Web 版 `tool-presentation.ts` / `TOOL_PRESENTATION_LABELS` 逐项对齐：
/// 后端在工具注册时声明 `presentation`，前端只做投影 —— 同一个工具在主对话流
/// 与子代理活动流里必须叫同一个名字（两处各维护一套是口径漂移的经典来源）。
pub(crate) fn presentation_of(presentation: &str) -> (IconName, &'static str) {
    match presentation {
        "read" => (IconName::FileText, "读取文件"),
        "write" => (IconName::FilePlus, "写入文件"),
        "terminal" => (IconName::Terminal, "执行命令"),
        "diff" => (IconName::PenLine, "编辑文件"),
        "search" => (IconName::Search, "搜索"),
        "web" => (IconName::Globe, "浏览网页"),
        "skill" => (IconName::Brain, "调用技能"),
        "knowledge" => (IconName::FilePlus, "导入知识"),
        "delegate" => (IconName::GitBranch, "委托子代理"),
        "code" => (IconName::Code, "代码分析"),
        "image" => (IconName::Image, "查看图片"),
        _ => (IconName::Wrench, "工具"),
    }
}

/// 毫秒 → 人类可读耗时（≥1s 用秒、两位小数），对齐 Web 版 `formatDuration`。
pub(crate) fn format_duration(ms: i64) -> String {
    if ms >= 1000 {
        format!("{:.2}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}
/// 工具参数 JSON 美化（缩进 2）。
///
/// 非法 JSON **原样返回**——宁可显示原始参数，也不要把内容吞掉（对齐 Web 版
/// `formatArguments`）。`apply_patch` 这类工具的参数是包在 JSON 里的 diff 文本，
/// 美化后换行才可读。
pub(crate) fn format_arguments(raw: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) => serde_json::to_string_pretty(&v).unwrap_or_else(|_| raw.to_string()),
        Err(_) => raw.to_string(),
    }
}

/// 从工具参数里提取「一句话目标」（窄列单行展示用）。
///
/// 只挑常见字段、**不做语义推断**：猜错比截断更误导，取不到就把原始参数压成
/// 一行截断（与 Web 版 `summarizeToolTarget` 同口径）。`apply_patch` 的参数是
/// diff 信封而不是 JSON，单独走 `*** Update File: <路径>` 提取。
pub(crate) fn summarize_tool_target(raw: &str) -> String {
    const FIELDS: [&str; 13] = [
        "path",
        "file_path",
        "filePath",
        "pattern",
        "query",
        "command",
        "cmd",
        "url",
        "title",
        "task",
        "goal",
        "description",
        "name",
    ];
    fn clip(text: &str) -> String {
        let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if one.chars().count() > 80 {
            format!("{}…", one.chars().take(80).collect::<String>())
        } else {
            one
        }
    }
    for marker in ["*** Update File:", "*** Add File:", "*** Delete File:"] {
        if let Some(pos) = raw.find(marker) {
            let line = raw[pos + marker.len()..].lines().next().unwrap_or_default();
            if !line.trim().is_empty() {
                return clip(line.trim());
            }
        }
    }
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw) {
        for field in FIELDS {
            if let Some(serde_json::Value::String(v)) = map.get(field) {
                if !v.trim().is_empty() {
                    return clip(v.trim());
                }
            }
        }
        for v in map.values() {
            if let serde_json::Value::String(s) = v {
                if !s.trim().is_empty() {
                    return clip(s.trim());
                }
            }
        }
        return String::new();
    }
    clip(raw.trim())
}

/// 收起态的「调用形态 + 参数数 + 关键参数」（L4）。
///
/// # 为什么要换掉「取常见字段 → 从头截 80 字」
///
/// 长命令被切在中间，**尾部的关键参数全丢**（`-OutputDir …`、重定向、
/// `-Configuration Release`），而它往往正是"这条命令在干什么"的答案。L4 的取舍：
/// 收起态只回答「调了什么、几个参数、关键那一个」，完整命令与全部参数留在展开体
/// —— 要看 / 复制完整命令必须展开，这是它"最克制"的代价（已知并接受）。
///
/// # 分派按工具语义，不做跨工具猜测
///
/// - **命令类**（参数里有 `command` / `cmd`）：按 shell 分词（尊重引号），形态取
///   「可读目标」（`.ps1` / `.py` / `.exe` 或带路径的 token，取 basename），
///   参数数 = 以 `-` 开头的 token 数，关键参数 = 第一个开关及其取值；
/// - **文件类 / 其他**：形态取路径的 basename（`summarize_tool_target` 负责挑字段），
///   关键参数取首个分页/计数类数值字段（`offset` / `limit` / `count` …）。
pub(crate) struct CallShape {
    /// 形态（等宽展示，最宽 40 字符）
    pub(crate) shape: String,
    /// 参数个数
    pub(crate) param_count: usize,
    /// 关键参数（可为空）
    pub(crate) key: String,
}

/// 是否像一个命令行开关（`-File` / `--output-dir`）。
///
/// 刻意**不把 `/xxx` 当开关**：那与 Unix 绝对路径同形，猜错比不猜更误导
/// （Windows 的 `/qn` 这类会漏计，代价只是参数数少一个）。
///
/// 用 `len() > 1` 而不是切 `[1..]` 判第二个字节：后者遇到多字节字符
/// （`-中文`）会在 UTF-8 边界上 panic。
fn is_flag(token: &str) -> bool {
    token.len() > 1 && token.starts_with('-')
}

/// 按空白切分命令行，**引号内的空白不切**（`-File "a b.ps1"` 是一个 token）。
fn shell_tokens(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 命令行的「可读目标」：优先脚本/可执行文件名，其次第一个非开关 token。
fn command_shape(tokens: &[String]) -> String {
    fn basename(t: &str) -> String {
        t.rsplit(['\\', '/'])
            .next()
            .unwrap_or(t)
            .chars()
            .take(40)
            .collect()
    }
    const EXEC_EXT: [&str; 6] = [".ps1", ".py", ".exe", ".cmd", ".bat", ".sh"];
    for t in tokens.iter().skip(1) {
        let lower = t.to_ascii_lowercase();
        if EXEC_EXT.iter().any(|e| lower.ends_with(e)) {
            return basename(t);
        }
    }
    tokens
        .iter()
        .find(|t| !is_flag(t) && !t.contains('>'))
        .map(|t| basename(t))
        .unwrap_or_default()
}

/// 关键参数：优先第一个**带取值**的开关（`-Configuration Release` 比裸开关
/// `-NoProfile` 信息量大），其次裸开关，最后重定向片段。
///
/// `shape` 用来跳过「取值就是形态本身」的开关：`-File build-msi.ps1` 里的
/// `build-msi.ps1` 已经在头部作形态展示过，重复一遍只会把真正有信息量的那个开关
/// 挤出去（实测 `-Configuration Release` 就是这么被挤掉的）。
fn command_key(tokens: &[String], shape: &str) -> String {
    for (ix, t) in tokens.iter().enumerate() {
        if !is_flag(t) {
            continue;
        }
        if let Some(v) = tokens
            .get(ix + 1)
            .filter(|v| !is_flag(v) && !v.contains('>'))
        {
            let repeats_shape = !shape.is_empty()
                && (v.as_str() == shape
                    || v.ends_with(&format!("\\{shape}"))
                    || v.ends_with(&format!("/{shape}")));
            if repeats_shape {
                continue;
            }
            return format!("{t} {v}").chars().take(40).collect();
        }
    }
    if let Some(bare) = tokens.iter().find(|t| is_flag(t)) {
        return bare.chars().take(40).collect();
    }
    tokens
        .iter()
        .find(|t| t.contains('>'))
        .map(|t| t.chars().take(40).collect())
        .unwrap_or_default()
}

/// L4 摘要：见 [`CallShape`] 文档。
pub(crate) fn summarize_call(raw: &str) -> CallShape {
    let map = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.as_object().cloned());

    if let Some(cmd) = map.as_ref().and_then(|m| {
        m.get("command")
            .or_else(|| m.get("cmd"))
            .and_then(|v| v.as_str())
    }) {
        let tokens = shell_tokens(cmd);
        let param_count = tokens.iter().filter(|t| is_flag(t)).count();
        let shape = command_shape(&tokens);
        return CallShape {
            key: command_key(&tokens, &shape),
            shape,
            param_count,
        };
    }

    // 文件类 / 其他：形态取 basename，关键参数取首个分页/计数类字段。
    let target = summarize_tool_target(raw);
    let shape = target
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(target.as_str())
        .chars()
        .take(40)
        .collect::<String>();
    let key = map
        .as_ref()
        .and_then(|m| {
            ["offset", "limit", "head_limit", "max_results", "count"]
                .iter()
                .find_map(|f| {
                    m.get(*f)
                        .and_then(|v| v.as_u64())
                        .map(|n| format!("{f}={n}"))
                })
        })
        .unwrap_or_default();
    CallShape {
        shape,
        param_count: map.as_ref().map_or(0, |m| m.len()),
        key,
    }
}

/// 工具结果当前的展开态（三态判定的**唯一实现**）。
///
/// 三态：缺省（失败卡缺省展开）/ 手动展开 / 手动收起。渲染与点击各算一次，
/// 必须同源 —— 否则会出现「看着是展开的，点一下却什么都没变」。
pub(crate) fn tool_result_is_open(
    in_open_set: bool,
    in_closed_set: bool,
    default_open: bool,
) -> bool {
    in_open_set || (default_open && !in_closed_set)
}

/// 失败时是否要在正文里**单独**渲染一块错误文本。
///
/// 只有「有 error 且**没有** result」才需要：多数工具失败时 `result` 就是那段错误
/// 文本，两者都画等于同一句话念两遍（用户截图），而头部 ✗ 与红色边框/竖线已经
/// 表达了状态。纯函数便于钉住 —— 判据一旦回退，用户看到的就是重复的错误。
pub(crate) fn shows_error_block(has_error: bool, has_result: bool) -> bool {
    has_error && !has_result
}

/// 把折叠键写回 view 并重绘（`gpui_list` 的渲染闭包只有 `&mut App`）。
pub(crate) fn toggle_expand(
    app: &AppRef,
    key: String,
    which: fn(&mut ExpandState) -> &mut std::collections::HashSet<String>,
    cx: &mut App,
) {
    let weak = app.lock().ok().and_then(|g| g.clone());
    if let Some(w) = weak {
        let _ = w.update(cx, |this: &mut ClientApp, cx| {
            let mut state = this.data().expand.borrow_mut();
            let set = which(&mut state);
            if !set.remove(&key) {
                set.insert(key.clone());
            }
            cx.notify();
        });
    }
}

/// 工具结果的展开切换，支持**缺省展开**（失败卡）。
///
/// 二态的 [`toggle_expand`] 不够用：失败卡的结果缺省就是展开的（错误原因在里面），
/// 而那个 fn 的语义是「在集合里 = 展开、不在 = 收起」，无法表达第三态
/// 「缺省展开但用户手动关掉了」。所以这里用「展开集合 ∨ (缺省展开 ∧ 未被手动关)」
/// 算当前态，点击时把 `tool_result_closed` 一起维护。
pub(crate) fn toggle_tool_result(app: &AppRef, key: String, default_open: bool, cx: &mut App) {
    let weak = app.lock().ok().and_then(|g| g.clone());
    if let Some(w) = weak {
        let _ = w.update(cx, |this: &mut ClientApp, cx| {
            let mut state = this.data().expand.borrow_mut();
            let open_now = tool_result_is_open(
                state.tool_result.contains(&key),
                state.tool_result_closed.contains(&key),
                default_open,
            );
            if open_now {
                state.tool_result.remove(&key);
                if default_open {
                    state.tool_result_closed.insert(key.clone());
                }
            } else {
                state.tool_result_closed.remove(&key);
                state.tool_result.insert(key.clone());
            }
            cx.notify();
        });
    }
}

/// 流式思考指示器的**归属**（单点判定，对齐 vite `components/chat/streaming-indicator.ts`）。
///
/// 用户实测报的现象：「输入之后，界面上没有『思考中……』这种提示」——
/// 首 token 之前模型可能静默十几秒，界面只剩一条空 assistant 气泡，
/// 看起来就像没发出去。
///
/// 三态**互斥**由 [`stream_pending`] 一处保证：气泡内与消息区下方两个调用方
/// 各自只认自己那一态，任一调用方改判据另一侧自动跟随 —— 不会双显
/// （一个「思考中」在气泡里、另一个在列表下方），也不会都不显。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamPending {
    /// 正文还空、但已有思考内容 → 气泡内「思考中 · N 字」
    Bubble,
    /// 正文还空、思考也空（首 token 之前的长静默）→ 消息区下方「思考中…」
    Below,
    /// 已有正文 / 非流式 / 不是本轮末尾 → 都不显示
    None,
}

/// 判定 `msg` 此刻属于哪一类思考指示（`is_tail_streaming` = 这条是当前流式轮的末尾 assistant）。
///
/// 判据与 vite 同口径：**正文为空**才算「还在思考」。一旦有正文，思考块自己会显示
/// （`render_thinking`），再挂一个「思考中」就是重复。
///
/// 为什么还要区分「有没有思考内容」：思考块（折叠态）已经占了一行，
/// 此时气泡内只需要补一个「· N 字」的活跃信号；而思考都没开始时，
/// 气泡整条是空的，指示器必须放到消息区下方才看得见。
pub(crate) fn stream_pending(msg: &MsgRow, is_tail_streaming: bool) -> StreamPending {
    if !is_tail_streaming || msg.role != "assistant" || msg.compression {
        return StreamPending::None;
    }
    if !msg.text.trim().is_empty() {
        return StreamPending::None;
    }
    if thinking_chars(msg) > 0 {
        StreamPending::Bubble
    } else {
        StreamPending::Below
    }
}

/// 思考段的总字数（vite 口径 `message.thinking.length`：中文一字算 1）。
///
/// 按 `chars()` 而不是字节数：`"思考".len()` 是 6，显示成「思考中 · 6 字」会露馅。
pub(crate) fn thinking_chars(msg: &MsgRow) -> usize {
    msg.segs
        .iter()
        .filter_map(|s| match s {
            Seg::Thinking(t) => Some(t.chars().count()),
            _ => None,
        })
        .sum()
}

/// 呼吸圆点（vite `animate-pulse` 的等价物）：透明度 0.25 ↔ 1.0 循环。
///
/// 为什么不能是静态点：首 token 之前可能静默十几秒，静态点看起来就是「卡住了」——
/// 这正是用户报的问题。框架自带 `App::reduce_motion` 支持：系统开了「减少动效」
/// 就渲染成静态，不会有人被强制看动画。
pub(crate) fn pulse_dot(id: impl Into<ElementId>, color: u32, size: f32) -> AnyElement {
    div()
        .flex_shrink_0()
        .size(px(size))
        .rounded_full()
        .bg(rgb(color))
        .with_animation(
            id,
            Animation::new(std::time::Duration::from_millis(1200))
                .repeat()
                .with_easing(pulsating_between(0.25, 1.0)),
            |el, delta| el.opacity(delta),
        )
        .into_any_element()
}

/// 「思考中」指示器本体（气泡内与消息区下方**共用**，只换文案与 id）。
///
/// `id` 必须全局唯一：动画按 `ElementId` 记账，两处用同一个 id 会争抢帧
/// （表现为其中一个不动）。
pub(crate) fn render_stream_hint(id: impl Into<ElementId>, label: impl Into<String>) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(pulse_dot(id, colors::TEXT_TERTIARY(), 8.0))
        .child(
            div()
                .text_size(px(13.))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child(label.into()),
        )
        .into_any_element()
}

/// 块的**状态角色**：决定外壳取哪一个颜色角色（不是具体色值）。
///
/// 为什么用角色而不是色值：块体外壳由皮肤（`theme::BlockSkin`）参数化，颜色一律
/// 走 `colors::*()`，这样同一套皮肤在三个配色下自动成立（见 `theme::BlockSkin`
/// 文档里的"硬约束"）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockStatus {
    /// 中性（进行中 / 信息类）
    Neutral,
    /// 成功
    Ok,
    /// 失败
    Err,
}

/// 统一块体外壳：**所有可折叠块共用这一个实现**。
///
/// 改造前思考块（1px 边框 + 三级面填充）、工具卡（1px 边框 + 二级面填充 + 内部还有
/// 第二个折叠头）、后台事件行（自成一套）三种长相，连展开面的分隔线策略都不一致
/// —— 同一会话里三种可折叠块三种长相，互相衬得难看（用户截图）。
///
/// 皮肤参数化之后，**差异只允许来自皮肤**：任何块都不再自己写边框、填充、圆角、
/// 头部内边距。要加新块时只提供「头部」和「展开内容」两段。
///
/// 结构：
///
/// ```text
/// container(border? / fill? / radius? / rail?)
///   ├─ head_wrap(padding = skin.head_pad)
///   │    └─ header                          ← 调用方：图标 + 名称 + 目标 + 状态
///   └─ body_wrap(divider? / padding = skin.body_pad_x)
///        └─ body                           ← 调用方：展开内容
/// ```
///
/// `body` 为 `None` 时只有头部 —— 这正是"收起态就是一行"的形态（U1 + L4 的目标：
/// 长工具调用在收起态也只是一行事件，完整命令留在展开体里）。
pub(crate) fn render_block_shell(
    kind: BlockSkinKind,
    status: BlockStatus,
    header: AnyElement,
    body: Option<AnyElement>,
) -> AnyElement {
    let s = kind.skin();
    // `w_full` 与改造前事件行的显式宽度一致：三个块都该占满消息列宽，
    // 收窄会让同一个会话里的块出现不同左边界。
    let mut container = div().w_full().overflow_hidden();
    if s.rail_w > 0. {
        // 轨道画在**块自己**身上（不是宿主容器）：容器是整条消息，会把正文和代码块
        // 一起圈进去（用户截图指出）。块级之后，"连续步骤一条线"靠间距进块内
        // padding 实现 —— 见下面的 `py`，以及 `render_msg_body` 里 U3 的 gap=0。
        container = container
            .border_l(px(s.rail_w))
            .border_color(rgb(colors::TEXT_TERTIARY()))
            .py(px(s.block_gap / 2.));
    }
    if s.border_w > 0. {
        container = container.border_1().border_color(rgb(match status {
            BlockStatus::Err => colors::ERROR(),
            _ => colors::BORDER(),
        }));
    }
    if s.filled {
        container = container.bg(rgb(colors::BG_SECONDARY()));
    }
    if s.radius > 0. {
        container = container.rounded(px(s.radius));
    }

    container = container.child(
        div()
            .px(px(s.head_pad.0))
            .py(px(s.head_pad.1))
            .child(header),
    );

    if let Some(b) = body {
        // 展开面的上下内边距收紧到 4px：原来 6/8 让「工具结果」与头部之间、以及块与
        // 下一块之间都松（用户实测："工具调用之间的上下间隔有点大"）。
        let mut wrap = div().px(px(s.body_pad_x)).pb(px(4.));
        wrap = if s.divider {
            wrap.border_t_1()
                .border_color(rgb(colors::BORDER()))
                .pt(px(4.))
        } else {
            wrap.pt(px(2.))
        };
        container = container.child(wrap.child(b));
    }
    container.into_any_element()
}

/// 头部栅格第一个槽的宽度：chevron（展开指示）。
const HEAD_SLOT_CHEVRON: f32 = 12.;
/// 头部栅格第二个槽的宽度：语义图标（工具图标 / 状态图标）。
const HEAD_SLOT_ICON: f32 = 14.;
/// 头部栅格与槽之间的间距（与 GPUI `gap_2()` 的 8px 同值，但显式写成常量：
/// `BlockSkin::body_pad_x` 依赖这个总宽来对齐名称列）。
pub(crate) const HEAD_GAP: f32 = 8.;

/// 槽容器：固定宽度 + 内容居中（不同尺寸的图标也落在同一条中线上）。
fn head_slot(w: f32, child: AnyElement) -> AnyElement {
    div()
        .w(px(w))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .child(child)
        .into_any_element()
}

/// 头部栅格的第一个槽：chevron。**所有可折叠块都必须有**。
///
/// 为什么需要固定栅格：改造前三个块的头部结构各不相同 —— 事件行是
/// 「chevron + 状态图标」（两个槽）、思考块只有 chevron（一个槽）、工具卡
/// **用工具图标代替了 chevron**（零个槽，而且图标 14px）。于是三者的文字起点
/// 各不相同，整列看起来是歪的（用户截图："这两个样式，没对齐"）。
///
/// 工具卡此前没有 chevron 还带来一个隐蔽问题：它的头部本来就能点开参数，却没有
/// 任何"可展开"的指示 —— 补上之后"可折叠"才是可见的。
pub(crate) fn head_chevron(open: bool) -> AnyElement {
    let icon = if open {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };
    head_slot(
        HEAD_SLOT_CHEVRON,
        svg()
            .path(icon.path())
            .size(px(12.))
            .text_color(rgb(colors::TEXT_TERTIARY()))
            .into_any_element(),
    )
}

/// 头部栅格的第二个槽：语义图标（工具图标 / 状态图标）。
pub(crate) fn head_icon(icon: IconName, color: u32) -> AnyElement {
    head_slot(
        HEAD_SLOT_ICON,
        svg()
            .path(icon.path())
            .size(px(14.))
            .text_color(rgb(color))
            .into_any_element(),
    )
}

/// 第二个槽的**文字符号**版本（取消态的 `⊘`：图标集里没有与它等价的语义）。
pub(crate) fn head_icon_text(symbol: &'static str, color: u32) -> AnyElement {
    head_slot(
        HEAD_SLOT_ICON,
        div()
            .text_size(px(12.))
            .text_color(rgb(color))
            .child(symbol)
            .into_any_element(),
    )
}

/// 同轮后续步骤的上下留白（纯函数，便于用单测钉住）。
///
/// 现状的 `1px` 是**为有容器的块定的**：边框 / 填充本身提供了分界，1px 只让两块
/// 贴紧而不重叠。换成无容器的皮肤（U1 扁平 / U3 竖线）后，1px 等于没有分界 ——
/// 连续两次工具调用会粘成一行，读者看不出那是两步（用户要看的是"几步"）。
///
/// 所以间距跟着皮肤走：
/// - 有**面状**容器（描边或填充）：1px，不浪费纵向空间；
/// - 无面状容器：取 `skin.block_gap`（U1 8px / U3 6px）。
///
/// 竖线（rail）不算面状容器：它不封闭上下边界，两块贴太近时两条竖线会连成一根
/// 贯穿轨道，反而看不出是两步。
pub(crate) fn pad_y_for(skin: BlockSkin, compression: bool, is_continuation: bool) -> f32 {
    if compression {
        16.0
    } else if is_continuation {
        if skin.border_w > 0. || skin.filled {
            1.0
        } else {
            skin.block_gap
        }
    } else {
        14.0
    }
}

/// 可折叠的思考块（对齐 Web 版 `ThinkingBlock`）。
///
/// 收起态在 header 上单行显示思考输出的**最后一行**（流式期间实时更新）——
/// 用户既能一眼看到模型在想什么，又不会被大段思考撑满屏幕。
pub(crate) fn render_thinking(
    mi: usize,
    si: usize,
    text: String,
    expand: &ExpandRef,
    app: &AppRef,
) -> AnyElement {
    let key = format!("t:{mi}:{si}");
    let open = expand.borrow().thinking.contains(&key);
    let banner = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_string();
    // 头部内边距交给外壳（`skin.head_pad`）：块自己写 padding 会让皮肤切换失效，
    // 也是改造前"三种长相"的来源之一。栅格按 `chevron + 图标 + 名称`，思考块没有
    // 语义图标，所以**不占图标槽**：空槽会把「思考过程」推离箭头 22px（14 槽 + 8
    // 间距），用户实测"距离过大"。栅格只保证**箭头列**对齐，名称列不参与对齐。
    let mut head = div()
        .id(("think-head", mi * 1000 + si))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(HEAD_GAP))
        .cursor_pointer()
        .child(head_chevron(open))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(13.))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child("思考过程"),
        );
    if !open && !banner.is_empty() {
        head = head.child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_nowrap()
                .text_ellipsis()
                .overflow_hidden()
                .italic()
                .text_size(px(13.))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child(banner),
        );
    }
    let app2 = app.clone();
    let key2 = key.clone();
    let head = head.on_click(move |_, _, cx| {
        toggle_expand(&app2, key2.clone(), |s| &mut s.thinking, cx);
    });
    // 展开面恒为**一个面**（不是又一层容器）：思考块与工具卡、事件行共用同一条
    // 规范，避免"容器里再套容器"的层次堆叠（用户截图里的三层色块就是这么来的）。
    let body = open.then(|| {
        div()
            .rounded_md()
            .bg(rgb(colors::BG_TERTIARY()))
            .px_2()
            .py(px(6.))
            .italic()
            .text_size(px(13.))
            .text_color(rgb(colors::TEXT_SECONDARY()))
            .child(text)
            .into_any_element()
    });
    render_block_shell(
        current_skin(),
        BlockStatus::Neutral,
        head.into_any_element(),
        body,
    )
}

/// 工具调用卡片（对齐 Web 版 `ToolCallCard`）：头部徽标 + 目标摘要 + 状态，
/// 展开看完整参数；结果单独一层折叠（`tool.result` 是完整内容，不截断）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_tool_card(
    mi: usize,
    si: usize,
    name: String,
    arguments: String,
    presentation: String,
    tool: Option<&ToolCall>,
    expand: &ExpandRef,
    app: &AppRef,
) -> AnyElement {
    let args_key = format!("a:{mi}:{si}");
    let result_key = format!("r:{mi}:{si}");
    // `label`（"命令" / "读取"…）不再展示：图标已经表达动作，而 L4 的头部要塞
    // 「形态 + 参数数 + 关键参数」，8 个元素在 896px 列宽里会把关键参数挤没。
    let (icon, _label) = presentation_of(&presentation);
    let error = tool.and_then(|t| t.error.clone());
    let failed = error.is_some();
    let has_result = tool.and_then(|t| t.result.as_ref()).is_some();
    let duration = tool.and_then(|t| t.duration_ms);
    let call = summarize_call(&arguments);
    // 失败卡的结果**缺省展开**：错误原因就在结果里，收起等于让用户看不到为什么失败
    // （用户截图里点开"工具结果"才看到同一段错误文本 —— 因为它同时在两处渲染）。
    let (args_open, result_open) = {
        let state = expand.borrow();
        (
            state.tool_args.contains(&args_key),
            tool_result_is_open(
                state.tool_result.contains(&result_key),
                state.tool_result_closed.contains(&result_key),
                failed,
            ),
        )
    };

    // 头部内边距交给外壳（`skin.head_pad`），理由同思考块。
    let mut head = div()
        .id(("tool-head", mi * 1000 + si))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(HEAD_GAP))
        .cursor_pointer()
        // 工具卡此前**用工具图标代替了 chevron**：既没有"可展开"的指示（头部本来
        // 就能点开参数），文字起点也与事件行/思考块不同 —— 见 [`head_chevron`] 文档。
        // 头部的 chevron **只反映参数展开了没有**（点头部展开的就是参数）。
        // 早先写成 `args_open || result_open`，于是展开「工具结果」时头部箭头也会
        // 跟着朝下，一行里出现两个朝下箭头，看着像两个都展开了（用户截图报的 bug）。
        .child(head_chevron(args_open))
        .child(head_icon(icon, colors::TEXT_TERTIARY()))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(13.))
                .text_color(rgb(colors::TEXT_PRIMARY()))
                .child(name),
        )
        // L4：调用形态（脚本 / 路径 / 查询的 basename），等宽、不省略——它本身很短
        .child(
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .font_family("Consolas")
                .text_size(px(12.))
                .text_color(rgb(colors::TEXT_PRIMARY()))
                .child(call.shape.clone()),
        );
    if call.param_count > 0 {
        head = head.child(
            div()
                .flex_shrink_0()
                .rounded(px(3.))
                .border_1()
                .border_color(rgb(colors::BORDER()))
                .px(px(5.))
                .text_size(px(10.5))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child(format!("×{}", call.param_count)),
        );
    }
    // 关键参数占满剩余宽度（唯一的弹性项），没有时补一个空弹性项把状态推到右侧。
    head = head.child(if call.key.is_empty() {
        div().flex_1().into_any_element()
    } else {
        div()
            .flex_1()
            .min_w_0()
            .whitespace_nowrap()
            .text_ellipsis()
            .overflow_hidden()
            .font_family("Consolas")
            .text_size(px(12.))
            .text_color(rgb(colors::TEXT_TERTIARY()))
            .child(call.key.clone())
            .into_any_element()
    });
    // 状态角标：失败红 ✗ / 有结果绿 ✓ / 还没结果时省略号
    if failed {
        head = head.child(
            svg()
                .path(IconName::CircleX.path())
                .size(px(13.))
                .text_color(rgb(colors::ERROR())),
        );
    } else if has_result {
        head = head.child(
            svg()
                .path(IconName::CircleCheck.path())
                .size(px(13.))
                .text_color(rgb(colors::SUCCESS())),
        );
    } else {
        head = head.child(
            div()
                .text_size(px(13.))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child("…"),
        );
    }
    if let Some(ms) = duration {
        head = head.child(
            div()
                .text_size(px(11.))
                .text_color(rgb(colors::TEXT_TERTIARY()))
                .child(format_duration(ms)),
        );
    }
    let app_args = app.clone();
    let key_args = args_key.clone();
    let head = head.on_click(move |_, _, cx| {
        toggle_expand(&app_args, key_args.clone(), |s| &mut s.tool_args, cx);
    });

    // 展开面：错误 / 参数 / 结果三段，**段间不再画分隔线**（靠 gap 分隔）。
    // 结果入口也从「第二个带边框的折叠头」降级成 body 内一行小链接 —— 旧工具卡
    // "显重"正是这两点叠加：双层折叠 + 两条 `border-top`。
    let mut stack = div().flex().flex_col().gap(px(6.));
    let mut has_body = false;
    // 失败时错误**只出现一次**：`tool.error` 与 `tool.result` 在多数工具里是同一份
    // 内容（apply_patch 失败时 result 就是那段错误文本），而头部 ✗ 与红色边框/竖线
    // 已经表达了状态 —— 再加一块红字就是把同一句话念两遍（用户截图）。
    // 只有**没有 result** 时才用 error 兜底当正文，否则错误会彻底看不见。
    if shows_error_block(error.is_some(), has_result) {
        if let Some(err) = error.clone() {
            has_body = true;
            stack = stack.child(
                div()
                    .rounded_md()
                    .bg(rgb(colors::BG_TERTIARY()))
                    .px_2()
                    .py(px(6.))
                    .text_size(px(12.))
                    .text_color(rgb(colors::ERROR()))
                    .child(err),
            );
        }
    }
    if args_open {
        has_body = true;
        stack = stack.child(
            div()
                .rounded_md()
                .bg(rgb(colors::BG_TERTIARY()))
                .px_2()
                .py(px(6.))
                .max_h(px(180.))
                .overflow_hidden()
                .font_family("Consolas")
                .text_size(px(12.))
                .text_color(rgb(colors::TEXT_SECONDARY()))
                .child(format_arguments(&arguments)),
        );
    }
    if let Some(result) = tool.and_then(|t| t.result.clone()) {
        has_body = true;
        let chevron = if result_open {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };
        let app_res = app.clone();
        let key_res = result_key.clone();
        stack = stack.child(
            div()
                .id(("tool-result-head", mi * 1000 + si))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .child(
                    svg()
                        .path(chevron.path())
                        .size(px(12.))
                        .text_color(rgb(colors::TEXT_TERTIARY())),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(colors::TEXT_TERTIARY()))
                        .child("工具结果"),
                )
                .on_click(move |_, _, cx| {
                    toggle_tool_result(&app_res, key_res.clone(), failed, cx);
                }),
        );
        if result_open {
            stack = stack.child(
                div()
                    .rounded_md()
                    .bg(rgb(colors::BG_TERTIARY()))
                    .px_2()
                    .py(px(6.))
                    .max_h(px(320.))
                    .overflow_hidden()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child(result),
            );
        }
    }
    let status = if failed {
        BlockStatus::Err
    } else if has_result {
        BlockStatus::Ok
    } else {
        BlockStatus::Neutral
    };
    let body = has_body.then(|| stack.into_any_element());
    render_block_shell(current_skin(), status, head.into_any_element(), body)
}

/// 用户气泡末尾的操作行：复制 / 回退（仅已落库消息）+ 右对齐时间。
///
/// 单独成函数是为了**控制 `render_msg_body` 的栈帧大小**——GPUI 的
/// prepaint/paint 是递归的，每层帧都计入栈；这段内联回去会让单帧翻倍
/// （实测：内联版在启动首帧就 `has overflowed its stack`）。
pub(crate) fn render_user_footer(
    msg: &MsgRow,
    mi: usize,
    app: &AppRef,
    session_id: &str,
) -> AnyElement {
    let mut footer = div().w_full().flex().flex_row().items_center().gap_2();
    let copy_text = msg.text.to_string();
    footer = footer.child(
        div()
            .id(("msg-copy", mi))
            .px_1()
            .rounded_md()
            .cursor_pointer()
            .opacity(0.65)
            .child(
                svg()
                    .path(IconName::Copy.path())
                    .size(px(11.))
                    .text_color(rgb(colors::BUBBLE_TEXT())),
            )
            .on_click(move |_, _, cx: &mut App| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copy_text.clone()));
            }),
    );
    // 回退只对**已落库**的用户消息开放（本地占位没有服务端 id）
    if !msg.id.is_empty() {
        let app_for_rb = app.clone();
        let sid = session_id.to_string();
        let mid = msg.id.clone();
        let text = msg.text.to_string();
        footer = footer.child(
            div()
                .id(("msg-rollback", mi))
                .px_1()
                .rounded_md()
                .cursor_pointer()
                .opacity(0.65)
                .child(
                    svg()
                        .path(IconName::Undo2.path())
                        .size(px(11.))
                        .text_color(rgb(colors::BUBBLE_TEXT())),
                )
                .on_click(move |_, _, cx| {
                    if let Some(w) = app_for_rb.lock().ok().and_then(|g| g.clone()) {
                        let (sid2, mid2, text2) = (sid.clone(), mid.clone(), text.clone());
                        let _ = w.update(cx, |this: &mut ClientApp, cx| {
                            this.request_rollback(sid2, mid2, text2, cx);
                        });
                    }
                }),
        );
    }
    footer = footer.child(div().flex_1());
    if let Some(ts) = &msg.ts {
        footer = footer.child(div().text_size(px(11.)).opacity(0.7).child(ts.clone()));
    }
    footer.into_any_element()
}

/// 消息项的上下留白（px）。三档，各有各的语义：
///
/// - **压缩点 16px**：它是分隔符（不是正文消息），上下都要有呼吸感，才看得出
///   「上下文在这儿被压过」。曾经被算成上一轮的后续步骤 → 1px，实测紧贴上一轮的
///   复制按钮和下方待办卡（2026-11 用户截图）；
/// - **同轮后续步骤**：有面状容器的皮肤 1px（卡片紧贴、不堆空白）；无容器的皮肤
///   取 `skin.block_gap`（U1 8px / U3 6px）——理由见 [`pad_y_for`]，1px 在无容器时
///   等于没有分界，连续两次工具调用会粘成一行；
/// - **其余 14px**：轮与轮的间隔（配合用户消息自身的 4px ≈ 18px）。
pub(crate) fn msg_pad_y(compression: bool, is_continuation: bool) -> f32 {
    pad_y_for(skin(), compression, is_continuation)
}

/// U3 的间距是否内化进块 padding（而不是靠容器 gap）。
///
/// 轨道要连贯，相邻块的 `border-left` 必须**直接相接** —— 而容器 `gap` 会在两个块之
/// 间留出无法被边框覆盖的空隙，于是线断成几根短棒。把间距挪进块内 `py` 之后，边框
/// 覆盖了这段 padding，线就接上了；正文（没有 border-left）照样在它那里断开。
pub(crate) fn rail_inline() -> bool {
    skin().rail_w > 0.
}

/// 给「非块元素」（正文 / 时间行）补纵向呼吸。
///
/// U3 下容器 `gap` 归零（让块的 `border-left` 相接），这些元素不是块、没有自己的
/// padding，不加就会贴着相邻块。其它皮肤返回原元素，行为不变。
pub(crate) fn body_prose(el: AnyElement) -> AnyElement {
    if rail_inline() {
        div().py(px(4.)).child(el).into_any_element()
    } else {
        el
    }
}

/// 这条消息是否属于**同一轮**的后续步骤（轮内第二步及以后）。
///
/// 判据：往前跳过 `tool` 消息，上一条非 `tool` 消息若是 `assistant`，即同轮后续
/// ——一轮多步时每步都是独立 `MsgRow`，只有这种情况才压紧上下留白。
///
/// **压缩点（`compression_marker`）不参与这套判定**，两个方向都要挡住：
/// - 它自己不是任何一轮的「下一步」——压缩点是分隔符，语义上划断上下文，
///   但它 `role = user`（模型侧口径），照抄角色判定就会被当成「上一轮 assistant
///   的后续」，套上 1px 紧凑间距（2026-11 用户截图：压缩点紧贴上一轮的复制按钮
///   和下方待办卡，正是这条）；
/// - 它也不能被穿越——压缩点之前的消息不属于它之后的轮。
///
/// 为什么单独成函数：这个判据只决定消息项的上下留白（同轮 1px / 跨轮 14px），
/// 错了表现为「间距怪」，靠截图核对太贵；纯函数用单测钉住。
pub(crate) fn same_turn_continuation(items: &[MsgRow], ix: usize) -> bool {
    match items.get(ix) {
        Some(m) if !m.compression => {}
        _ => return false,
    }
    let mut j = ix;
    while j > 0 {
        j -= 1;
        let prev = &items[j];
        if prev.compression {
            return false;
        }
        match prev.role.as_str() {
            "tool" => continue,
            "assistant" => return true,
            _ => return false,
        }
    }
    false
}

/// 每条消息是否**显示时间戳**（= 这一轮的时间锚点）。
///
/// 口径（2026-11 用户拍板）：只留两端 ——
/// - `user` 的时间在气泡内（[`render_user_footer`]），**恒显示**，不经过这里；
/// - `assistant` 只在**该轮最后一条有正文的消息**上显示；
/// - **兜底**：该轮所有 assistant 都没有正文（纯工具调用就结束），仍显示在**该轮
///   最后一条 assistant** 上 —— 否则「这一轮什么时候结束的」彻底失去锚点；
/// - `tool` 消息 / 压缩点 / 空轮：不显示。
///
/// 轮边界 = 下一条 `user` 消息（压缩点不打断轮）。
///
/// 为什么不再用「下一条不是 assistant」那句几何判据：`tool` 的 role 也不是
/// `assistant`，于是「assistant → 工具结果」的中间步会被误判成轮末，一轮里冒出
/// 好几个时刻；而真正的轮末落在工具卡（如待办）上时，时间戳挂在卡片下方 11px
/// 灰字里，看起来就像「时间不见了」。
pub(crate) fn ts_anchor_flags(items: &[MsgRow]) -> Vec<bool> {
    fn flush(items: &[MsgRow], round: &[usize], flags: &mut [bool]) {
        let assistants: Vec<usize> = round
            .iter()
            .copied()
            .filter(|&i| items[i].role == "assistant" && !items[i].compression)
            .collect();
        let anchor = assistants
            .iter()
            .rev()
            .find(|&&i| !items[i].text.trim().is_empty())
            .or_else(|| assistants.last());
        if let Some(&i) = anchor {
            flags[i] = true;
        }
    }
    let mut flags = vec![false; items.len()];
    let mut round: Vec<usize> = Vec::new();
    for (i, m) in items.iter().enumerate() {
        if m.role == "user" {
            flush(items, &round, &mut flags);
            round.clear();
        }
        round.push(i);
    }
    flush(items, &round, &mut flags);
    flags
}

/// assistant 消息末尾的操作行：复制 + 时间（低对比度小字）。
///
/// 同 [`render_user_footer`]：拆出来只为压 `render_msg_body` 的栈帧。
///
/// 每条消息是否**显示时间戳**（= 这一轮的时间锚点）。由 [`ts_anchor_flags`] 预计算。
///
/// 时间戳的落点四轮迭代（全为用户实测反馈）：
/// ① 每步都打 → 「两个工具调用本该一轮、却被时间戳分开」；
/// ② 只在轮首打 → 「轮与轮之间的时间不见了」（轮首常在正文处，滚到中段看不到时间）；
/// ③ 每步浅色打 → 「同一轮为什么调用时间不一样」；
/// ④ 只挂"几何轮末"（下一条不是 assistant）→ **仍有缺口**：`tool` 的 role 也不是
///    `assistant`，中间步会被误判成轮末；而真正的轮末落在工具卡（如待办）上时，
///    时间戳挂在卡片下方 11px 灰字里，看起来像消失了。
/// ⑤ **定稿（2026-11）**：只留两端 —— 用户消息（气泡内，恒显示）+ 该轮**最后一条
///    有正文的 assistant**；整轮没有正文时兜底到该轮最后一条 assistant。
///    轮内工具步、`tool` 消息、压缩点一律不显示。
pub(crate) fn render_assistant_footer(msg: &MsgRow, mi: usize, show_ts: bool) -> AnyElement {
    let mut footer = div().w_full().flex().flex_row().items_center().gap_2();
    if !msg.text.trim().is_empty() {
        let copy_text = msg.text.to_string();
        footer = footer.child(
            div()
                .id(("msg-copy-a", mi))
                .px_1()
                .rounded_md()
                .cursor_pointer()
                .opacity(0.65)
                .child(
                    svg()
                        .path(IconName::Copy.path())
                        .size(px(11.))
                        .text_color(rgb(colors::TEXT_TERTIARY())),
                )
                .on_click(move |_, _, cx: &mut App| {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copy_text.clone()));
                }),
        );
    }
    footer = footer.child(div().flex_1());
    // 时间戳只在这一轮的时间锚点上（见上方 `show_ts` 的说明）
    if show_ts {
        if let Some(ts) = &msg.ts {
            footer = footer.child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(colors::TEXT_TERTIARY()))
                    .child(ts.clone()),
            );
        }
    }
    footer.into_any_element()
}

/// 单条消息的正文（口径对齐 Web 版 `SegmentBlocks`）。
///
/// **相邻同类段合并**（thinking / text 各自连成一块）：模型一次输出常被切成
/// 多个同类增量，逐段渲染会让同一条思考碎成十几个小卡片。
// 8 个参数都是单条消息渲染所需的语境（消息本体 / 索引 / 折叠态 / 回 app 的句柄 /
// 会话 id / 同轮后续 / 轮末 / 思考指示），收敛成结构体反而把调用点拆得更散。
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_msg_body(
    msg: &MsgRow,
    mi: usize,
    expand: &ExpandRef,
    app: &AppRef,
    session_id: &str,
    // 这条 assistant 消息是否属于**同一轮**的后续步骤。
    //
    // 一轮对话是**多步**的（LLM 响应 → 工具 → LLM 响应…），库里每步一条独立
    // assistant 消息（ADR-002 / f354e28 的「步边界新开消息」）。渲染上必须区分：
    // 轮内后续步骤不打时间戳，否则视觉上像「几条独立回复」（用户实测提出：
    // 两个工具调用本该同一轮，中间却被时间戳分开）。
    // 判据由调用方（消息列表闭包）算：往前跳过 `tool` 消息，上一条非 tool 若为
    // assistant，则本条是同轮后续。
    is_continuation: bool,
    // 这条是不是**这一轮的时间锚点**（该轮最后一条有正文的 assistant；整轮没有
    // 正文则兜底到最后一条）。由 `ts_anchor_flags` 预计算，判据是语义而非几何位置
    // （见 `render_assistant_footer` 里那段五轮迭代的记录）。
    show_ts: bool,
    // 这条消息此刻的思考指示归属（`stream_pending` 单点判定）：只有本轮末尾的
    // assistant 在正文还空时才会是 `Bubble` / `Below`，其余一律 `None`。
    pending: StreamPending,
) -> AnyElement {
    // 后台事件通知（`[后台命令完成]` / `[后台服务就绪]` 等 system 注入消息）走专用
    // 渲染：收一行事件行、展开给尾部直出。前缀判据来自核心（与通知生成同源），
    // 为什么不能按普通 Markdown 渲染见 `notice` 模块文档（单换行会被吞掉，
    // 4KB 尾部挤成一整段）。
    if let Some(notice) = crate::notice::parse_event_notice(msg.role.as_str(), msg.text.as_ref()) {
        // 与 assistant / tool **同一层宿主容器**。
        //
        // 早先这里直接 `return`，漏了函数末尾那层 `.px_4()` 与 `msg_pad_y` —— 于是
        // 事件行整行比旁边的思考块 / 工具卡**靠左 16px**（用户截图：它溢出到消息列
        // 左边界之外），上下间距也不跟皮肤走。块的外壳统一了，宿主容器没统一。
        let pad_y = msg_pad_y(msg.compression, is_continuation);
        return div()
            .px_4()
            .py(px(pad_y))
            .w_full()
            .child(crate::notice::render_event_notice(mi, &notice, expand, app))
            .into_any_element();
    }
    let is_user = msg.role == "user" && !msg.compression;
    if is_user {
        // 用户消息：强调色底 + 反白字，**右对齐**（vite `justify-end` +
        // `bg-blue-500 text-white rounded-2xl` 同形态）。
        //
        // 两个坑，都实测过：
        // ① 外层必须 `w_full()`——否则这一行按内容收缩，`justify_end()` 无从推挤，
        //    气泡仍贴在左边；
        // ② 正文**不能**走 `TextView::markdown`——它内部用组件主题的
        //    `foreground`（羊皮纸 = 深棕），不继承父级 `text_color`，落在深棕
        //    气泡上等于看不见。用户消息本就是短句纯文本，直接渲染文字即可。
        return div()
            .w_full()
            .px_4()
            .py_1()
            .flex()
            .flex_row()
            .justify_end()
            .child({
                let mut bubble = div()
                    // 气泡内纵向排：图片 → 正文 → 时间（vite 同序，时间在气泡内末尾）
                    .flex()
                    .flex_col()
                    .gap_2()
                    .rounded_2xl()
                    // 右下角小圆角（vite `rounded-br-sm`）：气泡指向发送者
                    .rounded_br_sm()
                    .bg(rgb(colors::BUBBLE_BG()))
                    .text_color(rgb(colors::BUBBLE_TEXT()))
                    .px_4()
                    .py_2()
                    .whitespace_normal();
                // 图片（vite：图在文字上方，单张 240px 上限）：data URL 解码成
                // GPUI `Image` 直接渲染，**不落盘**（`Image::from_bytes` 吃字节）
                if !msg.images.is_empty() {
                    let mut imgs = div().flex().flex_row().flex_wrap().gap_2();
                    for (k, src) in msg.images.iter().enumerate() {
                        // 解码 + `from_bytes` 走**跨帧缓存**（见 [`cached_image`]）：
                        // 这条路径每帧都跑，逐帧重解会把滚动拖涩。
                        let Some(cached) = cached_image(src) else {
                            continue;
                        };
                        // 显式等比尺寸（见 `fit_image_size` 的注释：只给
                        // `max_w`+`max_h` 会被 GPUI 钳成正方框，上下留白）。
                        // 宽度上限取气泡内宽（气泡 640 − `px_4` 两侧 32 = 608），
                        // 高度上限 240 对齐 vite 的 `max-h-[240px]`。
                        let sized = cached.size.map(|(w, h)| {
                            fit_image_size_locked_h(w, h, BUBBLE_IMG_MAX_W, BUBBLE_IMG_LOCK_H)
                        });
                        let arc = cached.image.clone();
                        // 点击放大（对齐 vite `ZoomableImage`）：把 Arc 交给
                        // ClientApp，根层渲染全屏遮罩 + 大图
                        let app_for_img = app.clone();
                        let arc_for_click = arc.clone();
                        imgs = imgs.child(
                            div()
                                .id(("msg-img", mi * 100 + k))
                                .cursor_pointer()
                                .child(match sized {
                                    Some((w, h)) => {
                                        gpui_kit::img(gpui_kit::ImageSource::Image(arc))
                                            .w(px(w))
                                            .h(px(h))
                                            .rounded_lg()
                                    }
                                    // 尺寸读不出来（未知编码）时退回旧写法：
                                    // 会有留白，但至少图还在
                                    None => gpui_kit::img(gpui_kit::ImageSource::Image(arc))
                                        .max_w(px(BUBBLE_IMG_MAX_W))
                                        .max_h(px(BUBBLE_IMG_LOCK_H))
                                        .rounded_lg(),
                                })
                                .on_click(move |_, _, cx| {
                                    if let Some(w) = app_for_img.lock().ok().and_then(|g| g.clone())
                                    {
                                        let _ = w.update(cx, |this: &mut ClientApp, cx| {
                                            this.zoomed_image = Some(arc_for_click.clone());
                                            cx.notify();
                                        });
                                    }
                                }),
                        );
                    }
                    bubble = bubble.child(imgs);
                }
                // 正文：`trim_end()` 去掉 `segments_body_text` 拼接时补的尾部换行——
                // 否则气泡内文字与时间之间会凭空多一个空行（用户截图指出的那条）
                let body_text = msg.text.trim_end().to_string();
                if !body_text.is_empty() {
                    // `@file:"…"` 渲染成 chip（与 vite 的消息区同口径）：直接铺原文时，
                    // 用户自己发的文件引用在气泡里就是一长串反引号包着的路径
                    bubble = bubble.child(render_user_body(&body_text));
                }
                // 气泡末尾的操作行（复制 / 回退 + 时间）单独成函数：GPUI 递归
                // prepaint 时每层帧都算进栈，把它内联进本函数会让单帧翻倍
                // （实测会 `has overflowed its stack`）。
                bubble = bubble.child(render_user_footer(msg, mi, app, session_id));
                // 宽度：短消息随内容（「你好」那种窄气泡），长消息给 640 上限。
                //
                // 实测记录（省得下次再试一圈）：本机 GPUI 下 `max_w` **压不住**
                // 宽度——`max_w` / `w_full + max_w` / 再加 `min_w_0` 三种写法都会
                // 撑满整列（900+px）；显式 `w(px(640.))` 在宽窗口下生效，窗口收窄
                // 时按父宽收缩（用户实测「缩短宽度也能正常显示」）。
                // 判据用**半角单位估算**（中文 1 字 ≈ 2 半角），60 单位 ≈ 30 汉字：
                // 阈值定 78 时 `请写一篇 800 字…`（77 单位）差 1 没触发，看着就像
                // 「改了没效果」——阈值不要卡在临界值上。
                let est_units: usize = msg
                    .text
                    .chars()
                    .map(|c| if (c as u32) > 0x2E80 { 2 } else { 1 })
                    .sum();
                // 含文件引用时也固定 640：正文走自绘排版（`RichTextBody`），
                // 它的宽度必须由外层给定（`relative(1.0)` 在内容宽的气泡里无解）
                if est_units > 60 || msg.text.contains("`@file:\"") {
                    bubble = bubble.w(px(640.)).min_w_0();
                }
                bubble
            })
            .into_any_element();
    }
    // U3 的间距内化进块内 padding（见 [`rail_inline`]）：容器 gap 必须归零，否则块与
    // 块之间会露出一段无法被 `border-left` 覆盖的空隙，轨道又断成几根短棒。
    // 其它皮肤用 4px：原来 8px 加上块自身的上下内边距，块与块之间会空出近 20px
    // （用户实测："工具调用之间的上下间隔有点大"）。
    let body_gap = if rail_inline() { 0. } else { 4. };
    let mut body = div().flex().flex_col().gap(px(body_gap));
    if msg.compression {
        // 压缩点 = 分隔符 + **可展开的摘要卡片**（默认收起）。胶囊与分割线保持
        // 原口径（一眼看出上下文在这儿被压过），摘要正文按需展开 —— 几百字铺开
        // 会把窗口占满，反而更难看清压缩点在哪。
        let key = format!("c:{mi}");
        let open = expand.borrow().compression.contains(&key);
        let has_text = !msg.text.trim().is_empty();
        let chevron = if open {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };
        let mut head = div()
            .id(("compress-head", mi))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_shrink_0()
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(colors::BORDER()))
                    .bg(rgb(colors::BG_HOVER()))
                    .px_2()
                    .py_1()
                    .text_size(px(11.))
                    .text_color(rgb(colors::TEXT_SECONDARY()))
                    .child("压缩点"),
            )
            .child(div().flex_1().h(px(1.)).bg(rgb(colors::BORDER())));
        if has_text {
            head = head.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        svg()
                            .path(chevron.path())
                            .size(px(12.))
                            .text_color(rgb(colors::TEXT_TERTIARY())),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(colors::TEXT_TERTIARY()))
                            .child("摘要"),
                    ),
            );
        }
        body = body.child(if has_text {
            let app2 = app.clone();
            let key2 = key.clone();
            head.cursor_pointer().on_click(move |_, _, cx| {
                toggle_expand(&app2, key2.clone(), |s| &mut s.compression, cx);
            })
        } else {
            head
        });
        if open && has_text {
            // 限高 + 可滚动。**不能**把 `max_h` 放在被 `overflow_y_scrollbar()`
            // 包裹的同一个元素上：`Scrollable` 会把尺寸样式复制到外层 root，而元素
            // 自己**仍带着** `max_h` → 内容高度被压到上限之内，「没有溢出」于是滚不
            // 动（用户实测：展开后只能看到摘最顶部一段，滚轮没反应）。
            //
            // 正确形状 = **外层给确定高度、内层滚动**（与 `dialogs.rs` 目录选择器
            // 同一条结论）。短摘要不套滚动容器：固定 320 高会留一大片空白。
            const MAX_H: f32 = 320.0;
            // 中文约 15px/字、卡片宽 640 → 约 20 行；按字数粗估（摘要是纯文本，
            // 不会像代码块那样行数暴涨）。
            let long = msg.text.chars().count() > 800;
            let card = div()
                .rounded_lg()
                .border_1()
                .border_color(rgb(colors::BORDER()))
                .bg(rgb(colors::BG_SECONDARY()))
                .px_3()
                .py_2();
            body = body.child(if long {
                card.h(px(MAX_H)).min_h_0().child(
                    div()
                        .id(("compress-scroll", mi))
                        .overflow_y_scrollbar()
                        .child(TextView::markdown(("compress-body", mi), msg.text.clone())),
                )
            } else {
                card.child(TextView::markdown(("compress-body", mi), msg.text.clone()))
            });
        }
        // 摘要已在上面按卡片画过，正文分支不再走
    } else if msg.segs.is_empty() {
        if !msg.text.is_empty() {
            body = body.child(body_prose(
                TextView::markdown(("msg", mi), msg.text.clone()).into_any_element(),
            ));
        }
    } else {
        let mut i = 0usize;
        while i < msg.segs.len() {
            match &msg.segs[i] {
                Seg::Thinking(_) => {
                    let start = i;
                    let mut merged = String::new();
                    while i < msg.segs.len() {
                        match &msg.segs[i] {
                            Seg::Thinking(t) => {
                                merged.push_str(t);
                                i += 1;
                            }
                            _ => break,
                        }
                    }
                    body = body.child(render_thinking(mi, start, merged, expand, app));
                }
                Seg::Text(_) => {
                    let start = i;
                    let mut merged = String::new();
                    while i < msg.segs.len() {
                        match &msg.segs[i] {
                            Seg::Text(t) => {
                                merged.push_str(t);
                                i += 1;
                            }
                            _ => break,
                        }
                    }
                    body = body.child(body_prose(
                        TextView::markdown(("msg", mi * 1000 + start), merged).into_any_element(),
                    ));
                }
                Seg::Tool {
                    id,
                    name,
                    arguments,
                    presentation,
                } => {
                    // 按 id 关联结果；无 id 时退回「同名且无 id」的调用（历史数据）
                    let tool = msg.tool_calls.iter().find(|t| &t.id == id).or_else(|| {
                        msg.tool_calls
                            .iter()
                            .find(|t| t.id.is_empty() && &t.name == name)
                    });
                    // 段里的参数/展示意图可能缺失（老数据只存了 name），用 `tool_calls`
                    // 里那份兜底：展示意图决定卡片图标与标签，不能默认成「工具」
                    let args = if arguments.is_empty() {
                        tool.map(|t| t.arguments.clone()).unwrap_or_default()
                    } else {
                        arguments.clone()
                    };
                    let pres = match tool {
                        Some(t) if !t.presentation.is_empty() => t.presentation.clone(),
                        _ => presentation.clone(),
                    };
                    body = body.child(render_tool_card(
                        mi,
                        i,
                        name.clone(),
                        args,
                        pres,
                        tool,
                        expand,
                        app,
                    ));
                    i += 1;
                }
            }
        }
    }
    // 压缩点是**分隔符**，不是一条消息：正文不显示（见上方 `if msg.compression`
    // 的胶囊 + 分割线），那么复制按钮与时间戳同样不该出现 —— 一个「能复制但看不见
    // 内容」的按钮比没有更糟，用户实测提出「压缩点不显示任何内容」。
    // 「思考中」**只在输入卡片控件行**显示一处（2026-11 用户二次反馈：气泡内这行
    // 在大模型开始输出思考内容后会冒出来，落点是被流式轮末尾的 assistant 气泡 ——
    // 左对齐，看起来就像「思考中指到了对话流左下角」，与控件行那处形成「跳来跳去」）。
    // 现在气泡内一律不画：状态行只属于控件行，落点恒定。
    let _ = pending;
    if !msg.compression {
        body = body.child(body_prose(render_assistant_footer(msg, mi, show_ts)));
    }
    // 同一轮的**后续步骤**（工具步）压紧上下留白。
    //
    // 一轮多工具时每一步都是一条独立 `MsgRow`，若都用 `py_2`，卡片之间会堆出
    // 16px（上下 padding）+ 8px（body gap）的空白 —— 用户实测「同一轮次的工具调用
    // 之间间隔过大，建议参考思考过程和工具的间隔」。轮与轮之间仍保留 `py_2`。
    // 同轮后续 1px（紧凑，卡片紧贴）；跨轮 14px（原来 8px）。
    //
    // 轮边界现在只靠两件事表达：**轮首的时间戳** + **这个更大的间距**
    // （见 `render_assistant_footer` 的注释：轮内不再报时刻，避免"每步都是独立
    // 回复"的错觉）。14px 与用户消息自身的 4px 相加 ≈ 18px，一轮结束后有明显
    // 空档，但仍比"一整屏"紧凑。
    //
    // 三档口径（含压缩点那一档）都在 [`msg_pad_y`] 一处。
    let pad_y = msg_pad_y(msg.compression, is_continuation);
    div()
        .px_4()
        .py(px(pad_y))
        .w_full()
        .child(body)
        .into_any_element()
}
/// 消息区里可折叠块的展开状态（思考块 / 工具参数 / 工具结果）。
///
/// 放 `Rc<RefCell>` 而不是放在 `ClientApp` 上：`gpui_list` 的渲染闭包签名是
/// `FnMut(usize, &mut Window, &mut App)`，**拿不到** `&ClientApp`；而点击回调
/// 又必须能把状态写回去并触发重绘 —— 共享句柄 + `AppRef` 是这套框架下唯一
/// 不引入第二份真相的写法。
#[derive(Default)]
pub(crate) struct ExpandState {
    pub(crate) thinking: std::collections::HashSet<String>,
    pub(crate) tool_args: std::collections::HashSet<String>,
    pub(crate) tool_result: std::collections::HashSet<String>,
    /// 失败工具卡里**被手动收起**的结果（key = `r:{mi}:{si}`）。
    ///
    /// 失败时结果默认展开（错误原因就在里面，收起等于让用户看不到为什么失败），
    /// 但用户仍可能想收起来。二态的 `tool_result` 表达不了「缺省展开」这个第三态
    /// —— 它在集合里才算展开，缺省是收起，无法区分「没点过」与「点回到收起」。
    pub(crate) tool_result_closed: std::collections::HashSet<String>,
    /// 子代理活动流里展开的那一行（Web 版同口径：同时只展开一个）
    pub(crate) activity: Option<String>,
    /// 压缩点摘要卡片（默认收起）：key = `c:{mi}`
    ///
    /// 摘要正文是给模型看的压缩结果（几百字），平时不该铺开占满窗口；但用户需要能
    /// 查证「这里到底压了什么」，所以给一个「摘要」入口，点开才显示。
    pub(crate) compression: std::collections::HashSet<String>,
    /// 轮末产出物块：列表展开全部（key = `a:{mi}`）。
    ///
    /// 默认只列前 [`crate::chat::ARTIFACTS_PREVIEW`] 个，文件多时不撑长会话。
    pub(crate) artifacts_more: std::collections::HashSet<String>,
    /// 后台事件通知的展开态（key = `n:{mi}`）：收一行事件行，展开给尾部直出。
    /// 见 [`crate::notice`]。
    pub(crate) notice: std::collections::HashSet<String>,
    /// 事件通知的「全部 N 行」那一层（key = `na:{mi}`）——与上一层分开，
    /// 是因为「看尾部 6 行」和「看完整输出」是两个独立意图。
    pub(crate) notice_all: std::collections::HashSet<String>,
}

pub(crate) type ExpandRef = Rc<std::cell::RefCell<ExpandState>>;

/// 反向弱引用（点击回调里 `update` 回 view）。
pub(crate) type AppRef = Arc<Mutex<Option<WeakEntity<ClientApp>>>>;

#[cfg(test)]
mod stream_pending_tests {
    //! 「思考中」指示器归属的三态判定（用户报「输入之后界面上没有思考中提示」）。
    //!
    //! 为什么用单测：这是**互斥**判据，两个渲染点（气泡内 / 消息区下方）各自只认
    //! 自己那一态。判据错了的表现是「双显」或「都不显」，而这两种都需要真的等模型
    //! 静默十几秒才看得见 —— 靠截图验太贵，靠纯函数钉住最省。
    // ⚠️ 不写 `use super::*`（bin crate 根是 main.rs，glob 会撞 recursion_limit）。
    use crate::msg::{stream_pending, thinking_chars, StreamPending};
    use crate::types::{MsgRow, Seg};

    fn row(role: &str, text: &str, segs: Vec<Seg>) -> MsgRow {
        MsgRow {
            id: String::new(),
            seq: 0,
            role: role.to_string(),
            text: text.to_string().into(),
            segs,
            tool_calls: Vec::new(),
            compression: false,
            usage: None,
            images: Vec::new(),
            ts: None,
        }
    }

    #[test]
    fn empty_placeholder_shows_list_indicator() {
        // 刚发出、首 token 还没到：正文空、思考也空 → 消息区下方「思考中…」
        let m = row("assistant", "", Vec::new());
        assert_eq!(stream_pending(&m, true), StreamPending::Below);
    }

    #[test]
    fn thinking_without_body_moves_to_bubble() {
        // 思考已经在长：气泡内接管（「思考中 · N 字」），下方不再显示
        let m = row("assistant", "", vec![Seg::Thinking("让我想想".into())]);
        assert_eq!(stream_pending(&m, true), StreamPending::Bubble);
    }

    #[test]
    fn body_arrived_hides_both() {
        // 正文一出现，思考块自己会显示 → 两个指示器都必须消失
        let m = row(
            "assistant",
            "答案",
            vec![Seg::Thinking("想".into()), Seg::Text("答案".into())],
        );
        assert_eq!(stream_pending(&m, true), StreamPending::None);
    }

    #[test]
    fn non_tail_or_non_assistant_is_none() {
        // 非本轮末尾（历史消息）→ 不显示，否则每轮历史都会挂一个「思考中」
        let m = row("assistant", "", vec![Seg::Thinking("想".into())]);
        assert_eq!(stream_pending(&m, false), StreamPending::None);
        // 用户消息 → 不显示
        let u = row("user", "", Vec::new());
        assert_eq!(stream_pending(&u, true), StreamPending::None);
    }

    #[test]
    fn compression_marker_never_shows_indicator() {
        // 压缩点是分隔符（不是真消息），不该挂活跃指示
        let mut m = row("assistant", "", Vec::new());
        m.compression = true;
        assert_eq!(stream_pending(&m, true), StreamPending::None);
    }

    #[test]
    fn thinking_chars_counts_chars_not_bytes() {
        // 中文按字算：`"思考".len()` 是 6 字节，显示成「6 字」会露馅
        let m = row(
            "assistant",
            "",
            vec![Seg::Thinking("思考".into()), Seg::Thinking("再想".into())],
        );
        assert_eq!(thinking_chars(&m), 4);
    }
}

#[cfg(test)]
mod image_mime_tests {
    //! 「图片进后端前必须转成白名单格式」的回归（用户实测 400：`data:image/bmp`）。
    //!
    //! 判据是纯函数（字节进、字节出），不需要 UI、不需要剪贴板、不需要 LLM ——
    //! 用单测钉住比每次手动截图粘贴可靠得多。
    // ⚠️ 不要 `use super::*`：bin crate 根是 `main.rs`，glob 会拉进整棵模块树，
    // `#[test]` 宏展开直接撞 `recursion_limit`（与 `step_boundary_tests` 同一个坑）。
    use crate::msg::normalize_image_for_api;

    /// 2×2 / 24bpp 的最小 BMP（Windows 截图走的就是这条路：剪贴板给 `CF_DIB`）。
    fn tiny_bmp() -> Vec<u8> {
        let (w, h) = (2i32, 2i32);
        let row = (w as usize * 3).div_ceil(4) * 4;
        let pixel_bytes = (row * h as usize) as u32;
        let file_size = 54 + pixel_bytes;
        let mut b = Vec::with_capacity(file_size as usize);
        b.extend_from_slice(b"BM");
        b.extend_from_slice(&file_size.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&54u32.to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&w.to_le_bytes());
        b.extend_from_slice(&h.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&24u16.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&pixel_bytes.to_le_bytes());
        b.extend_from_slice(&2835u32.to_le_bytes());
        b.extend_from_slice(&2835u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.resize(file_size as usize, 0x40);
        b
    }

    #[test]
    fn bmp_is_converted_to_png() {
        let (mime, out) = normalize_image_for_api("image/bmp", &tiny_bmp())
            .expect("BMP 必须能解码（剪贴板截图就是 BMP）");
        assert_eq!(mime, "image/png", "非白名单格式必须转成 PNG");
        assert_eq!(
            &out[..8],
            &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
            "输出必须是真正的 PNG（magic 校验）"
        );
    }

    #[test]
    fn whitelisted_mime_passes_through_untouched() {
        let bytes = vec![1u8, 2, 3, 4];
        for mime in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
            let (out_mime, out) = normalize_image_for_api(mime, &bytes).unwrap();
            assert_eq!(out_mime, mime);
            assert_eq!(out, bytes, "白名单格式不得改写字节");
        }
    }

    #[test]
    fn garbage_is_rejected_instead_of_leaking_through() {
        assert!(
            normalize_image_for_api("image/bmp", b"not an image at all").is_none(),
            "解码失败必须返回 None，不能把原始字节当图片发出去"
        );
    }
}

#[cfg(test)]
mod image_layout_tests {
    //! 消息图片尺寸的回归（用户报的「图片上下大量空白」）。
    //!
    //! 为什么用单测：真因是 **GPUI 的布局算术**（`img()` 把 size 设成原始像素，
    //! `max_w`/`max_h` 各自独立钳制 → 正方框 + Contain 居中），这个结论无法靠
    //! 界面断言稳定表达；判据本身是纯函数，单测能钉住「等比、不放大、不超上限」。
    //! ⚠️ 不写 `use super::*`（bin crate 根是 main.rs，glob 会撞 recursion_limit）。
    use crate::msg::{fit_image_size_locked_h, image_dimensions};

    /// 会话内图片的**锁高**语义（用户实测提出的两条：`太影响视野` + `保持同一高度`）：
    /// 高度恒为锁定值，宽度按原比例；超宽图再按宽度二次收缩。
    #[test]
    fn wide_screenshot_keeps_locked_height() {
        // 1024×640 → 高 160 → 宽 256
        assert_eq!(
            fit_image_size_locked_h(1024, 640, 608.0, 160.0),
            (256.0, 160.0)
        );
    }

    #[test]
    fn tall_image_also_locked_height() {
        // 640×1024 竖图 → 高仍 160 → 宽 100（**同一高度**，这正是用户要的整齐观感）
        assert_eq!(
            fit_image_size_locked_h(640, 1024, 608.0, 160.0),
            (100.0, 160.0)
        );
    }

    #[test]
    fn small_image_is_upscaled_to_locked_height() {
        // 小图也拉到锁高（否则多图并排时高矮不齐）；100×80 → 200×160
        assert_eq!(
            fit_image_size_locked_h(100, 80, 608.0, 160.0),
            (200.0, 160.0)
        );
    }

    #[test]
    fn ultra_wide_is_capped_by_width() {
        // 3000×500 全景：先按锁高得 960 宽 → 超 608 → 二次收缩到 608×101
        let (w, h) = fit_image_size_locked_h(3000, 500, 608.0, 160.0);
        assert_eq!(w, 608.0);
        assert!((h - 101.33).abs() <= 1.0, "高度应约为 101，实际 {h}");
    }

    #[test]
    fn degenerate_input_never_yields_zero() {
        let (w, h) = fit_image_size_locked_h(0, 0, 608.0, 160.0);
        assert!(w >= 1.0 && h >= 1.0, "零尺寸必须兜成 1px，否则布局会 panic");
    }

    #[test]
    fn png_dimensions_are_read_from_header() {
        // 只读 header：2×3 的红点图
        let img = image::RgbaImage::from_pixel(2, 3, image::Rgba([255, 0, 0, 255]));
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .expect("编码 PNG");
        assert_eq!(image_dimensions(&buf), Some((2, 3)));
        assert_eq!(image_dimensions(b"not an image"), None);
    }
}

#[cfg(test)]
mod image_cache_tests {
    //! 「消息图片解码结果跨帧复用」与「尺寸表键不撞车」的回归。
    //!
    //! 为什么用单测：缓存命中与否在界面上只是「滚动顺不顺」，没法稳定断言；
    //! 而「同一 `Arc`」是纯函数可判的 —— 重新解码必然造新对象。尺寸表键同理：
    //! 撞键的症状是「用户气泡莫名拉成一整屏空白」，靠人眼复现太贵。
    //! ⚠️ 不写 `use super::*`（bin crate 根是 main.rs，glob 会撞 recursion_limit）。
    use crate::msg::{bytes_to_data_url, cached_image, msg_height_key};
    use crate::types::MsgRow;

    /// 2×3 红点 PNG 的 data URL（喂给解码入口的最小真实输入）。
    fn tiny_png_data_url() -> String {
        let img = image::RgbaImage::from_pixel(2, 3, image::Rgba([255, 0, 0, 255]));
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .expect("编码 PNG");
        bytes_to_data_url("image/png", &buf).expect("拼 data URL")
    }

    /// 同一个 data URL 取两次必须是**同一个 `Arc`**：只有缓存命中才可能
    /// （重新解码 + 重新哈希必然造新对象）—— 「每帧重解 base64」这条被钉住。
    #[test]
    fn same_src_reuses_one_decoded_image() {
        let src = tiny_png_data_url();
        let a = cached_image(&src).expect("必须解得出来");
        let b = cached_image(&src).expect("必须解得出来");
        assert!(
            std::sync::Arc::ptr_eq(&a, &b),
            "同一 data URL 必须复用同一份解码结果，否则每帧都在重解 base64"
        );
        assert_eq!(
            a.size,
            Some((2, 3)),
            "像素尺寸也要一起缓存（省掉重开 ImageReader）"
        );
    }

    /// 解不出来的输入返回 `None`（不得把脏结果写进缓存）。
    #[test]
    fn bad_src_yields_none() {
        assert!(cached_image("data:image/png;base64,!!!not-base64!!!").is_none());
        assert!(cached_image("http://example.com/a.png").is_none());
    }

    /// 占位消息（`seq == 0`）的 user / assistant 两行**不能**共用尺寸键 ——
    /// 否则刚发出的用户气泡套用助手长回复的高度，被撑成一整屏空白。
    #[test]
    fn placeholder_rows_do_not_share_height_key() {
        let mk = |role: &str| MsgRow {
            id: String::new(),
            seq: 0,
            role: role.to_string(),
            text: "x".to_string().into(),
            segs: Vec::new(),
            tool_calls: Vec::new(),
            compression: false,
            usage: None,
            images: Vec::new(),
            ts: None,
        };
        assert_ne!(
            msg_height_key(&mk("user")),
            msg_height_key(&mk("assistant")),
            "seq==0 的占位行必须按 role 分键，否则用户气泡拿到助手的高度"
        );
        // 有 seq 的历史消息：键由 seq 唯一确定，同 role 不同 seq 不相等
        let mut a = mk("assistant");
        a.seq = 7;
        let mut b = mk("assistant");
        b.seq = 8;
        assert_ne!(msg_height_key(&a), msg_height_key(&b));
    }
}

#[cfg(test)]
mod ts_anchor_tests {
    //! 时间戳落点（2026-11 用户口径）：只留两端 —— 用户消息的时间在气泡内
    //! （`render_user_footer`，恒显示，**不经过**这里）+ 该轮**最后一条有正文的
    //! assistant**；整轮没有正文时兜底到该轮最后一条 assistant。
    //!
    //! 为什么用单测：上一版用的是「下一条不是 assistant」的**几何**判据，而 `tool`
    //! 的 role 也不是 assistant ⇒ 中间工具步被误判成轮末（一轮冒出好几个时刻）；
    //! 而真正的轮末落在工具卡（如待办）上时，时间挂在卡片下方 11px 灰字里，看起来
    //! 像「时间不见了」。这类错误在界面上表现为「时间出现在奇怪的地方 / 该有的
    //! 时候没有」，靠截图翻历史核对太贵，纯函数钉住最省。
    use crate::msg::ts_anchor_flags;
    use crate::types::MsgRow;

    fn row(role: &str, text: &str) -> MsgRow {
        MsgRow {
            id: String::new(),
            seq: 0,
            role: role.to_string(),
            text: text.to_string().into(),
            segs: Vec::new(),
            tool_calls: Vec::new(),
            compression: false,
            usage: None,
            images: Vec::new(),
            ts: Some("10:00:00".to_string()),
        }
    }

    /// 返回被标记为「显示时间戳」的下标（便于断言，不必逐位比对）。
    fn flagged(items: &[MsgRow]) -> Vec<usize> {
        ts_anchor_flags(items)
            .iter()
            .enumerate()
            .filter(|(_, &f)| f)
            .map(|(i, _)| i)
            .collect()
    }

    #[test]
    fn only_last_text_assistant_of_round() {
        // user → assistant(文本) → assistant(工具步) → tool → assistant(最终答复)
        let items = vec![
            row("user", "问题"),
            row("assistant", "先说一句"),
            row("assistant", ""),
            row("tool", "工具输出"),
            row("assistant", "最终答复"),
        ];
        assert_eq!(flagged(&items), vec![4]);
    }

    #[test]
    fn fallback_to_last_assistant_when_round_has_no_text() {
        // 整轮只有工具调用、没有正文 → 兜底到最后一条 assistant（否则这一轮彻底没锚点）
        let items = vec![
            row("user", "跑一下"),
            row("assistant", ""),
            row("tool", "输出"),
            row("assistant", ""),
            row("tool", "输出 2"),
        ];
        assert_eq!(flagged(&items), vec![3]);
    }

    #[test]
    fn one_anchor_per_round() {
        let items = vec![
            row("user", "第一问"),
            row("assistant", "第一答"),
            row("user", "第二问"),
            row("assistant", "中间步"),
            row("tool", "t"),
            row("assistant", "第二答"),
        ];
        assert_eq!(flagged(&items), vec![1, 5]);
    }

    #[test]
    fn user_is_never_flagged() {
        // 用户消息的时间在气泡内，不走这里
        let items = vec![row("user", "只有提问"), row("assistant", "答复")];
        let f = ts_anchor_flags(&items);
        assert!(!f[0]);
        assert!(f[1]);
    }

    #[test]
    fn trailing_tool_does_not_steal_anchor() {
        // 轮末落在工具消息上（如待办卡）→ 锚点仍在该轮最后一条有正文的 assistant
        let items = vec![
            row("user", "更新待办"),
            row("assistant", "我来更新"),
            row("tool", "todo 结果"),
        ];
        assert_eq!(flagged(&items), vec![1]);
    }

    #[test]
    fn empty_round_has_no_anchor() {
        // 只有 user、助手还没回 → 没有任何 assistant 锚点
        let items = vec![row("user", "刚发出")];
        assert!(flagged(&items).is_empty());
    }
}

#[cfg(test)]
mod same_turn_tests {
    //! 「同轮后续步骤」判据（决定消息项上下留白：同轮 1px / 跨轮 14px）。
    //!
    //! 为什么用单测：判据错了只表现为「间距怪」——压缩点被算成上一轮的下一步后，
    //! 它上下只剩 1px，紧贴复制按钮与待办卡（2026-11 用户截图）。这类问题靠截图
    //! 一寸寸核对太贵，纯函数直接钉住。
    use crate::msg::same_turn_continuation;
    use crate::types::MsgRow;

    fn row(role: &str) -> MsgRow {
        MsgRow {
            id: String::new(),
            seq: 0,
            role: role.to_string(),
            text: String::new().into(),
            segs: Vec::new(),
            tool_calls: Vec::new(),
            compression: false,
            usage: None,
            images: Vec::new(),
            ts: None,
        }
    }

    /// 压缩点：`role = user`（模型侧口径）+ `compression_marker`。
    fn marker() -> MsgRow {
        MsgRow {
            compression: true,
            ..row("user")
        }
    }

    #[test]
    fn round_first_step_is_not_continuation() {
        let items = vec![row("user"), row("assistant")];
        assert!(!same_turn_continuation(&items, 1));
        // 用户消息自己也不是（上面没有 assistant）
        assert!(!same_turn_continuation(&items, 0));
    }

    #[test]
    fn next_step_in_same_round_is_continuation() {
        let items = vec![row("user"), row("assistant"), row("assistant")];
        assert!(same_turn_continuation(&items, 2));
    }

    #[test]
    fn tool_between_steps_still_continuation() {
        // 一轮多步：assistant → tool → assistant，中间被 tool 隔开也仍是同轮后续
        let items = vec![row("user"), row("assistant"), row("tool"), row("assistant")];
        assert!(same_turn_continuation(&items, 3));
    }

    #[test]
    fn compression_marker_is_never_continuation() {
        // 压缩点紧跟上一轮的 assistant —— 曾经在这里被算成「同轮下一步」（1px）
        let items = vec![row("user"), row("assistant"), marker()];
        assert!(!same_turn_continuation(&items, 2));
    }

    #[test]
    fn marker_breaks_scan_for_following_message() {
        // 压缩点之后的 assistant 不属于压缩点之前那一轮
        let items = vec![row("user"), row("assistant"), marker(), row("assistant")];
        assert!(!same_turn_continuation(&items, 3));
    }

    #[test]
    fn marker_after_user_is_not_continuation_either() {
        // 压缩点落在轮首（刚发消息就压缩）同样不压紧
        let items = vec![row("user"), marker()];
        assert!(!same_turn_continuation(&items, 1));
    }

    #[test]
    fn pad_y_keeps_three_tiers() {
        // 压缩点一档（16）必须同时大于「跨轮 14」和「同轮」——它是分隔符，
        // 上下都要看得出空档；一旦退回 1px，就是用户截图里那个「贴着待办」的形态。
        //
        // 这里取**有面状容器**的皮肤（U2）：16 / 1 / 14 这套数字是当初为「有边框的
        // 卡片」定的。无容器皮肤（U1/U3）的同轮间距必须更大，另有专门断言
        // （`block_tests::flat_skin_never_collapses_to_one_pixel`）。
        let s = crate::theme::BlockSkinKind::Hollow.skin();
        assert_eq!(crate::msg::pad_y_for(s, true, true), 16.0);
        assert_eq!(crate::msg::pad_y_for(s, true, false), 16.0);
        assert_eq!(crate::msg::pad_y_for(s, false, true), 1.0);
        assert_eq!(crate::msg::pad_y_for(s, false, false), 14.0);
    }
}

#[cfg(test)]
mod file_ref_tests {
    //! 文件引用（`@file:` 标记）的解析与序列化。
    //!
    //! 为什么用单测：这条链路两头都是「看起来对了其实错了」的重灾区 ——
    //! ① 草稿区 chip 发送时若序列化漏掉反引号，消息区就认不出（用户看到一长串
    //!    路径原文）；② 行内匹配若把用户手打的 `把 @file:"x" 放这里` 也当引用，
    //!    正文会被悄悄吞掉。判据是纯函数，单测钉住比截图核对便宜得多。
    use crate::msg::{split_file_chips, InlinePiece};

    fn t(s: &str) -> InlinePiece {
        InlinePiece::Text(s.to_string())
    }
    fn f(s: &str) -> InlinePiece {
        InlinePiece::File(s.to_string())
    }

    #[test]
    fn inline_refs_split_keep_surrounding_text() {
        let lines = split_file_chips("帮我看下 `@file:\"C:\\a b\\c.docx\"` 的架构");
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0],
            vec![t("帮我看下 "), f("C:\\a b\\c.docx"), t(" 的架构")]
        );
    }

    #[test]
    fn multiple_refs_in_one_line() {
        let lines = split_file_chips("A `@file:\"/a.ts\"` B `@file:\"/b.md\"`");
        assert_eq!(lines[0], vec![t("A "), f("/a.ts"), t(" B "), f("/b.md")]);
    }

    #[test]
    fn legacy_whole_line_ref_is_recognized() {
        // 批次 1 的历史格式：整行一个引用（正文 + 空行 + 引用）
        let lines = split_file_chips("看这个文件\n\n@file:\"C:\\a.ts\"");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], vec![t("看这个文件")]);
        assert_eq!(lines[1], vec![]);
        assert_eq!(lines[2], vec![f("C:\\a.ts")]);
    }

    #[test]
    fn hand_typed_ref_inside_sentence_is_not_a_chip() {
        // 用户手打的（不带反引号、也不独占一行）→ 原样留在文本里，不能吞掉内容
        let lines = split_file_chips("把 @file:\"x.ts\" 放到这里");
        assert_eq!(lines[0], vec![t("把 @file:\"x.ts\" 放到这里")]);
    }

    #[test]
    fn unclosed_marker_stays_as_text() {
        let lines = split_file_chips("把 `@file:\"x.ts 放到这里");
        assert_eq!(lines[0], vec![t("把 `@file:\"x.ts 放到这里")]);
    }

    #[test]
    fn empty_ref_path_does_not_produce_empty_chip() {
        let lines = split_file_chips("`@file:\"\"` 后面");
        assert_eq!(lines[0], vec![t("`@file:\"\"`"), t(" 后面")]);
    }
}

#[cfg(test)]
mod block_tests {
    //! 块体外壳的**纯函数**回归：间距节奏（`pad_y_for`）与 L4 摘要器
    //! （`summarize_call`）。
    //!
    //! 为什么必须纯函数测：间距错了表现为"两块粘成一行"、摘要错了表现为"关键参数
    //! 不见了"，靠截图核对太贵且不稳定。这两处的判据都能脱离全局皮肤状态（皮肤
    //! 显式传入），所以能钉死；而且两条都带**判别力**——注入改造前的行为必红。
    //!
    //! ⚠️ 不写 `use super::*`：bin crate 根是 `main.rs`，glob 会把整棵模块树拉进来，
    //! 直接把 rustc 撞成 `recursion limit reached while expanding #[test]`
    //! （同一坑在本文件另两处测试模块头部有过记录）。
    use super::{pad_y_for, shows_error_block, summarize_call, tool_result_is_open};
    use crate::theme::{BlockSkin, BlockSkinKind};

    fn flat() -> BlockSkin {
        BlockSkinKind::Flat.skin()
    }
    fn hollow() -> BlockSkin {
        BlockSkinKind::Hollow.skin()
    }
    fn rail() -> BlockSkin {
        BlockSkinKind::Rail.skin()
    }

    /// 压缩点与轮间是**语义间距**，不能被皮肤改写（否则换皮肤会把会话的段落
    /// 结构也一起改了）。
    #[test]
    fn semantic_gaps_ignore_skin() {
        for s in [flat(), hollow(), rail()] {
            assert_eq!(pad_y_for(s, true, true), 16.0, "压缩点恒 16px");
            assert_eq!(pad_y_for(s, true, false), 16.0, "压缩点恒 16px");
            assert_eq!(pad_y_for(s, false, false), 14.0, "轮间恒 14px");
        }
    }

    /// **判别力**：同轮后续的旧值是 `1px`。U1 没有面状容器，1px 等于没有分界 ——
    /// 连续两次工具调用会粘成一行，读者看不出那是两步。这条断言注入旧实现必红。
    #[test]
    fn flat_skin_never_collapses_to_one_pixel() {
        assert_ne!(
            pad_y_for(flat(), false, true),
            1.0,
            "U1 无容器：同轮后续不得沿用 1px（会粘成一行）"
        );
        assert_eq!(pad_y_for(flat(), false, true), flat().block_gap);
        // 有面状容器的 U2 仍走 1px：边框本身提供分界，不该浪费纵向空间。
        assert_eq!(pad_y_for(hollow(), false, true), 1.0);
        // U3 竖线不封闭上下边界，同样需要间距。
        assert_ne!(pad_y_for(rail(), false, true), 1.0);
    }

    /// **判别力**：旧实现是「取常见字段 → 从头截 80 字」，长命令会把尾部的
    /// `-Configuration Release` 丢掉。这里断言形态是 **basename**、关键参数是
    /// **带取值的开关**，两者都不是"一段截断文本"。
    #[test]
    fn l4_long_command_yields_shape_and_key_parameter() {
        let raw = serde_json::json!({
            "command": "pwsh -NoProfile -File installer\\build-msi.ps1 -Configuration Release 2>&1",
            "cwd": "F:\\work\\git\\tianyan"
        })
        .to_string();
        let c = summarize_call(&raw);
        assert_eq!(c.shape, "build-msi.ps1", "形态取脚本 basename");
        assert_eq!(
            c.param_count, 3,
            "三个开关：-NoProfile / -File / -Configuration"
        );
        assert_eq!(c.key, "-Configuration Release", "关键参数优先带取值的开关");
        assert!(!c.shape.contains(' '), "形态不得是一段截断文本");
    }

    /// 引号内的空白不切 token（`-File "a b.ps1"` 是一个参数）。
    #[test]
    fn l4_quoted_argument_stays_one_token() {
        let raw = serde_json::json!({ "command": "pwsh -File \"a b.ps1\" -Out x" }).to_string();
        let c = summarize_call(&raw);
        assert_eq!(c.shape, "a b.ps1");
    }

    #[test]
    fn l4_file_tool_uses_basename_and_paging_key() {
        let raw = serde_json::json!({
            "path": "core/src/session/store.rs",
            "offset": 1300,
            "limit": 60
        })
        .to_string();
        let c = summarize_call(&raw);
        assert_eq!(c.shape, "store.rs");
        assert_eq!(c.param_count, 3);
        assert_eq!(c.key, "offset=1300");
    }

    #[test]
    fn l4_empty_arguments_do_not_panic() {
        let c = summarize_call("");
        assert!(c.shape.is_empty());
        assert_eq!(c.param_count, 0);
        assert!(c.key.is_empty());
    }

    /// `apply_patch` 的参数是 diff 信封而不是 JSON，形态仍要取到文件名。
    #[test]
    fn l4_diff_envelope_yields_file_basename() {
        let raw = "*** Update File: gui-native/src/msg.rs\n@@\n- a\n+ b";
        let c = summarize_call(raw);
        assert_eq!(c.shape, "msg.rs");
    }

    /// **判别力**：失败且**有结果**时必须不单独画错误块 —— 否则同一段红字出现两次
    /// （用户截图：中间一块，点开「工具结果」又是一块）。
    #[test]
    fn error_block_only_when_no_result() {
        assert!(
            !shows_error_block(true, true),
            "有结果时不得再画错误块（重复）"
        );
        assert!(shows_error_block(true, false), "只有 error 时必须兜底显示");
        assert!(!shows_error_block(false, true));
        assert!(!shows_error_block(false, false));
    }

    /// 三态展开：缺省展开的失败卡，点一次应收起，再点一次回到展开。
    #[test]
    fn tool_result_three_states() {
        // 普通卡（缺省收起）：不在任何集合 → 收起
        assert!(!tool_result_is_open(false, false, false));
        // 失败卡（缺省展开）：不在任何集合 → 展开
        assert!(tool_result_is_open(false, false, true));
        // 失败卡被手动收起：落在 closed 集合 → 收起
        assert!(!tool_result_is_open(false, true, true));
        // 手动展开压过 closed（用户又点开了）
        assert!(tool_result_is_open(true, true, true));
    }
}
