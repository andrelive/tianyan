//! 复现探针：流式输出期间用户上滚后的滚动位置。
//!
//! 用例对应 gui-native 的真实调用序列与用户现象：
//! 1. `one_pixel_scroll_up_does_not_re_engage_follow`
//!    —— 滚轮平滑后首帧增量 1px，也必须判成「用户要离开底部」；
//! 2. `streaming_growth_does_not_yank_user_back_to_tail`
//!    —— 上滚后每个 delta 内容变高，位置必须不动；
//! 3. `follow_tail_keeps_viewport_filled_when_tail_grows`
//!    —— 跟随态下末条快速增长，视口必须始终被内容填满（不许底部留白）；
//! 4. `no_measurement_noise_when_items_already_measured`
//!    —— 已测量项在内容不变时，布局不得改动位置（抖动护栏）。

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    div, list, point, px, size, AppContext, Context, Element, Entity, FollowMode, IntoElement,
    ListState, Render, ScrollDelta, ScrollEvent, Styled, TestAppContext, VisualTestContext,
    Window,
};

const VIEW_H: f32 = 400.;
/// 与 `app::MSG_LIST_OVERDRAW` 同值（官方 `MessageScroller` 的 `LIST_OVERDRAW`）。
const OVERDRAW: f32 = 400.;

/// 与 gui-native 的 `new_msg_list_state` 同口径：
/// Top 对齐 + 400px overdraw + Tail 跟随 + 预置视口高，**不**全量测量、**不**给估值。
fn build(cx: &mut VisualTestContext, tail_h: Rc<Cell<usize>>) -> (ListState, Entity<TestView>) {
    let state = ListState::new(12, gpui::ListAlignment::Top, px(OVERDRAW));
    state.set_follow_mode(FollowMode::Tail);
    // 0.3.15 起不再预置视口高（原 vendor patch 的 `seed_viewport_height` 已退役）：
    // 上游改为 pending anchor + overdraw/backfill，首帧视口高由布局本身给出。
    let s = state.clone();
    let view = cx.update(|_, cx| cx.new(|_| TestView { state: s, tail_h }));
    (state, view)
}

struct TestView {
    state: ListState,
    tail_h: Rc<Cell<usize>>,
}

impl Render for TestView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let tail = self.tail_h.get();
        list(self.state.clone(), move |ix, _, _| {
            let h = if ix == 11 { tail } else { 100 };
            div().h(px(h as f32)).w_full().into_any()
        })
        .w_full()
        .h_full()
    }
}

fn draw<V: Render>(cx: &mut VisualTestContext, view: &Entity<V>) {
    let v = view.clone();
    cx.draw(point(px(0.), px(0.)), size(px(300.), px(VIEW_H)), |_, _| {
        v.into_any_element()
    });
}

/// 跟随态下**逐帧小增量**（流式回答的真实节奏：每帧几十像素）：视口起点必须
/// 单调向上推进，且每帧都严格贴底。
///
/// 为什么要单独一条：另外三条用的是「跳着涨」的 tail 高度（100 → 250 → 900），
/// 而用户报的「流式输出时跳」发生在**每帧都在长**的那段时间里。帧内位置一旦
/// 来回翻（例如「末尾之后」与「贴底」两种表示交替），视觉上就是上下抖动。
#[gpui::test]
fn follow_tail_smooth_streaming_growth_is_monotonic(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    let tail_h = Rc::new(Cell::new(200usize));
    let (state, view) = build(cx, tail_h.clone());
    draw(cx, &view);

    let mut prev_top: Option<f32> = None;
    // 末条从 200px 长到 3200px，每帧 +37px（≈ 两行正文）
    let mut step = 200usize;
    while step <= 3200 {
        tail_h.set(step);
        draw(cx, &view);
        let top = state.logical_scroll_top();
        let top_px = f32::from(px(top.item_ix as f32 * 100.) + top.offset_in_item);
        let total = 11. * 100. + step as f32;
        assert!(
            top_px + VIEW_H <= total + 0.5,
            "tail={step}：视口越过了内容末尾（下方留白）top={top:?} top_px={top_px}"
        );
        assert!(
            top_px + VIEW_H >= total - 0.5,
            "tail={step}：没有贴到底 top={top:?} top_px={top_px}"
        );
        if let Some(prev) = prev_top {
            assert!(
                top_px >= prev - 0.5,
                "tail={step}：内容只增不减，视口起点却回退了 {prev} -> {top_px}"
            );
        }
        prev_top = Some(top_px);
        step += 37;
    }
}

struct LongTailView {
    state: ListState,
    tail_h: Rc<Cell<usize>>,
    count: Rc<Cell<usize>>,
}

impl Render for LongTailView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let tail = self.tail_h.get();
        let n = self.count.get();
        list(self.state.clone(), move |ix, _, _| {
            let h = if ix + 1 == n { tail } else { 100 };
            div().h(px(h as f32)).w_full().into_any()
        })
        .w_full()
        .h_full()
    }
}

/// **全新列表（所有项都未测量）** 前几帧的收敛：切换会话时就是这个状态。
///
/// 对应 2026-11-24 的现场：切到一个 160 条的会话后，`logical_scroll_top` 在
/// `(159, 840.7)` 与 `(159, 900.7)` 之间交替了 8 帧才稳定。若这条用例也抖，
/// 说明「未测量项 → 累计高度逐步修正」就是根因（1.2.13 删掉 `measure_all` /
/// 未测项估值之后才有的形态）。
#[gpui::test]
fn fresh_list_settles_without_oscillating(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    let tail_h = Rc::new(Cell::new(100usize));
    let (state, view) = build(cx, tail_h);
    let mut seq = Vec::new();
    for _ in 0..8 {
        draw(cx, &view);
        let t = state.logical_scroll_top();
        seq.push((t.item_ix, f32::from(t.offset_in_item)));
    }
    assert!(
        seq.windows(2).all(|w| w[0] == w[1]),
        "全新列表前 8 帧位置在变（未测量 → 逐步修正的签名）：{seq:?}"
    );
}

/// 跟随态 + **最后一条很长**（2400px）+ 内容不变：连续 draw 位置必须恒定。
///
/// 这条对应 2026-11-24 的现场：`gui-scroll.log` 里 `streaming=false`、
/// `following=true`、`item_ix` 停在最后一条（count-1），`off` 在 60px 的两个值之间
/// 往返（如 `1688.7 <-> 1748.7`）。若引擎在「末项高度不变」时也能保持位置恒定，
/// 抖动就只能来自**应用层那一条消息的渲染高度在两次布局间不一致**。
#[gpui::test]
fn follow_tail_long_last_item_is_stable(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    let state = ListState::new(12, gpui::ListAlignment::Top, px(OVERDRAW));
    state.set_follow_mode(FollowMode::Tail);
    // 0.3.15 起不再预置视口高（原 vendor patch 的 `seed_viewport_height` 已退役）：
    // 上游改为 pending anchor + overdraw/backfill，首帧视口高由布局本身给出。
    let s = state.clone();
    let view = cx.update(|_, cx| {
        cx.new(|_| LongTailView {
            state: s,
            tail_h: Rc::new(Cell::new(2400usize)),
            count: Rc::new(Cell::new(12usize)),
        })
    });
    draw(cx, &view);
    let first = state.logical_scroll_top();
    for step in 0..10 {
        draw(cx, &view);
        let now = state.logical_scroll_top();
        assert_eq!(
            (first.item_ix, f32::from(first.offset_in_item)),
            (now.item_ix, f32::from(now.offset_in_item)),
            "第 {step} 次重绘：内容未变，跟随态位置却动了 {first:?} -> {now:?}"
        );
    }
}

#[gpui::test]
fn one_pixel_scroll_up_does_not_re_engage_follow(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    let tail_h = Rc::new(Cell::new(100usize));
    let (state, view) = build(cx, tail_h);
    draw(cx, &view);
    assert!(state.is_following_tail(), "首帧应当贴底跟随");
    let bottom = state.logical_scroll_top();
    let bottom_px = px(bottom.item_ix as f32 * 100.) + bottom.offset_in_item;

    // 滚轮/触控板经平滑后的**第一帧增量可能只有 1px**。旧实现在这里翻车：
    // 先 `stop_following()`，紧接着「已在末尾附近」（`new >= scroll_max - 1`）
    // 那条判断又 `start_following()` 把它盖回去 —— 上滚的第一小步被吞掉，
    // 下一帧整表贴底，用户感觉「一想往上看就弹回底部」。
    cx.simulate_event(ScrollEvent {
        position: point(px(150.), px(200.)),
        delta: ScrollDelta::Pixels(point(px(0.), px(1.))),
        ..Default::default()
    });
    assert!(
        !state.is_following_tail(),
        "上滚 1px 也必须判定为「用户要离开底部」"
    );
    draw(cx, &view);
    assert!(
        !state.is_following_tail(),
        "布局阶段不得把它改回跟随（那等于整表贴底）"
    );
    let after = state.logical_scroll_top();
    let after_px = px(after.item_ix as f32 * 100.) + after.offset_in_item;
    assert_eq!(
        after_px,
        bottom_px - px(1.),
        "上滚 1px 后位置应恰好上移 1px：{bottom:?} -> {after:?}"
    );
}

#[gpui::test]
fn streaming_growth_does_not_yank_user_back_to_tail(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    let tail_h = Rc::new(Cell::new(100usize));
    let (state, view) = build(cx, tail_h.clone());
    draw(cx, &view);
    assert!(state.is_following_tail(), "首帧应当贴底跟随");

    cx.simulate_event(ScrollEvent {
        position: point(px(150.), px(200.)),
        delta: ScrollDelta::Pixels(point(px(0.), px(300.))),
        ..Default::default()
    });
    draw(cx, &view);
    assert!(!state.is_following_tail(), "上滚后必须停止跟随");
    let before = state.logical_scroll_top();

    for step in [300usize, 600, 900] {
        tail_h.set(step);
        draw(cx, &view);
    }

    assert!(
        !state.is_following_tail(),
        "流式增长不得重新开启跟随（那会把用户拽回底部）"
    );
    let after = state.logical_scroll_top();
    assert_eq!(
        (before.item_ix, before.offset_in_item),
        (after.item_ix, after.offset_in_item),
        "流式增长期间用户的上滚位置被改动：{before:?} -> {after:?}"
    );
}

#[gpui::test]
fn follow_tail_keeps_viewport_filled_when_tail_grows(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    let tail_h = Rc::new(Cell::new(100usize));
    let (state, view) = build(cx, tail_h.clone());

    for step in [100usize, 250, 900, 1400] {
        tail_h.set(step);
        draw(cx, &view);

        let top = state.logical_scroll_top();
        let total = px(11. * 100. + step as f32);
        let top_px = px(top.item_ix as f32 * 100.) + top.offset_in_item;
        assert!(
            top_px + px(VIEW_H) <= total + px(1.),
            "tail={step}：视口底部越过内容末尾（下方留白），top={top:?} total={total:?}"
        );
        assert!(
            top_px + px(VIEW_H) >= total - px(1.),
            "tail={step}：没有贴到底，top={top:?} total={total:?}"
        );
    }
}

/// 抖动护栏：内容没变时，连布局几帧位置必须完全不动。
///
/// 用户报的「跳跃」多是这一类：某一帧的高度重算把 `summary().height` 改了，
/// 位置被钳一下又回来。这条断言把「静止即稳定」变成可执行判据。
#[gpui::test]
fn no_measurement_noise_when_items_already_measured(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    let tail_h = Rc::new(Cell::new(200usize));
    let (state, view) = build(cx, tail_h);

    // 先上滚到中间，离开「贴底」这条特殊路径。
    draw(cx, &view);
    cx.simulate_event(ScrollEvent {
        position: point(px(150.), px(200.)),
        delta: ScrollDelta::Pixels(point(px(0.), px(500.))),
        ..Default::default()
    });
    draw(cx, &view);
    let first = state.logical_scroll_top();
    let first_px = px(first.item_ix as f32 * 100.) + first.offset_in_item;

    for _ in 0..5 {
        draw(cx, &view);
        let now = state.logical_scroll_top();
        let now_px = px(now.item_ix as f32 * 100.) + now.offset_in_item;
        assert_eq!(
            now_px, first_px,
            "内容没变但布局把位置挪了：{first:?} -> {now:?}"
        );
    }
}

fn draw_h<V: Render>(cx: &mut VisualTestContext, view: &Entity<V>, h: f32) {
    let v = view.clone();
    cx.draw(point(px(0.), px(0.)), size(px(300.), px(h)), |_, _| {
        v.into_any_element()
    });
}

/// **在会话底部**切走再切回：落点必须是「同一条消息的同一处」。
///
/// 复现 1.3.x 用户实测（1.2.13 之前正常）：会话底部、视口顶落在最后一条长回复
/// **内部**，切走再切回，位置偏几十~几百 px。
///
/// 序列照 `sessions.rs::restore_view_state` 的三步走：
/// `remeasure_items(ix..n)` → `scroll_to_end()`（清 pending）→ `scroll_to(park)`。
/// 切走期间最后一条高度变了一点（markdown 重排 / 工具结果到达），这在真实会话里
/// 几乎必然发生 —— 只要落点跟着变，用户看到的就是「切回来偏了」。
#[gpui::test]
fn bottom_park_restore_keeps_pixel_position(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    let state = ListState::new(12, gpui::ListAlignment::Top, px(OVERDRAW));
    state.set_follow_mode(FollowMode::Tail);
    let tail_h = Rc::new(Cell::new(2400usize));
    let count = Rc::new(Cell::new(12usize));
    let s = state.clone();
    let view = cx.update(|_, cx| {
        cx.new(|_| LongTailView {
            state: s,
            tail_h: tail_h.clone(),
            count: count.clone(),
        })
    });
    draw_h(cx, &view, 540.);
    draw_h(cx, &view, 540.);

    // 视觉贴底：视口顶落在最后一条内部（2400 − 540），但引擎未处于跟随态
    // （用户曾上滚 / 引擎判定「没回到末尾」时就是这个状态，park 走精确恢复）。
    state.scroll_to(gpui::ListOffset {
        item_ix: 11,
        offset_in_item: px(1860.),
    });
    draw_h(cx, &view, 540.);
    let park = state.logical_scroll_top();
    assert_eq!(
        (park.item_ix, f32::from(park.offset_in_item)),
        (11, 1860.0),
        "park 前位置应先落定"
    );

    // 切走期间内容变化：最后一条 2400 → 2600
    tail_h.set(2600);

    // restore（sessions.rs 的同一序列）
    state.remeasure_items(11..12);
    state.scroll_to_end();
    state.scroll_to(park);
    for _ in 0..4 {
        draw_h(cx, &view, 540.);
    }
    let now = state.logical_scroll_top();
    assert_eq!(
        (now.item_ix, f32::from(now.offset_in_item)),
        (park.item_ix, f32::from(park.offset_in_item)),
        "切回后落点偏了（同一条消息内偏移变了）：{park:?} -> {now:?}"
    );
}

/// 跟随态（视口贴底、anchor = `(count, 0)`）park → restore：切回必须仍然贴底。
///
/// 用户口中「在会话底部」的多数情况走这一条（应用层 `restored_ix == None` →
/// 只 `scroll_to_end()`）。切走期间末条长高一点，切回不得留白也不得悬空。
#[gpui::test]
fn followed_bottom_park_restore_stays_at_bottom(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    let state = ListState::new(12, gpui::ListAlignment::Top, px(OVERDRAW));
    state.set_follow_mode(FollowMode::Tail);
    let tail_h = Rc::new(Cell::new(2400usize));
    let count = Rc::new(Cell::new(12usize));
    let s = state.clone();
    let view = cx.update(|_, cx| {
        cx.new(|_| LongTailView {
            state: s,
            tail_h: tail_h.clone(),
            count: count.clone(),
        })
    });
    draw_h(cx, &view, 540.);
    draw_h(cx, &view, 540.);
    assert!(state.is_following_tail(), "贴底后引擎应处于跟随态");
    let park = state.logical_scroll_top();

    tail_h.set(2600);
    // 应用层：restored_ix == None → 只走 scroll_to_end()
    state.scroll_to_end();
    for _ in 0..4 {
        draw_h(cx, &view, 540.);
    }
    let top = state.logical_scroll_top();
    let total = px(11. * 100. + 2600.);
    let top_px = px(top.item_ix as f32 * 100.) + top.offset_in_item;
    assert!(
        top_px + px(540.) <= total + px(1.),
        "切回后视口底部越过内容末尾（留白）：park={park:?} top={top:?} total={total:?}"
    );
    assert!(
        top_px + px(540.) >= total - px(1.),
        "切回后没有贴底：park={park:?} top={top:?} total={total:?}"
    );
}

/// **贴底状态下 park 的锚点带 `offset > 0`**（0.3.15 的贴底表示）。
///
/// 事实用例，不判好坏：它把「贴底 ≠ `(count, 0)`」这件事固定下来，
/// 因为应用层 `restore_view_state` 正是用 `anchor_offset > 0` 判断
/// 「用户离开时是否在上滚看历史」—— 一旦贴底也满足这个条件，判据就失效。
#[gpui::test]
fn pinned_bottom_park_anchor_has_positive_offset(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    let state = ListState::new(12, gpui::ListAlignment::Top, px(OVERDRAW));
    state.set_follow_mode(FollowMode::Tail);
    let s = state.clone();
    let view = cx.update(|_, cx| {
        cx.new(|_| LongTailView {
            state: s,
            tail_h: Rc::new(Cell::new(2400usize)),
            count: Rc::new(Cell::new(12usize)),
        })
    });
    draw_h(cx, &view, 540.);
    draw_h(cx, &view, 540.);
    assert!(state.is_following_tail(), "贴底后引擎应处于跟随态");
    let park = state.logical_scroll_top();
    assert!(
        f32::from(park.offset_in_item) > 0.,
        "前提已变：0.3.15 贴底锚点若回到 (count, 0)，应用层判据的误判就不再成立 \
         （park={park:?}）"
    );
}

/// **贴底 park → 切走期间末条长高 → 贴底恢复**：必须仍然贴底。
///
/// 这就是 1.3.x 用户实测的现场（1.2.13 之前正常）：在会话底部切走再切回，
/// 落在原处附近但偏几十~几百 px —— 偏的量恰好是**切走期间最后几条长的高度变化**。
///
/// 序列照修复后的 `sessions.rs::restore_view_state`：贴底 park ⇒
/// `restore_exact == false` ⇒ `remeasure_items(park.item_ix..n)` + `scroll_to_end()`。
///
/// 反例（1.3.x 的旧序列在末尾还跟一句 `scroll_to(park)`，即按像素精确恢复）：
/// 实测 `park=(11, 1860px)` 原样恢复，而末条从 2400 长到 2600 ⇒ 落点比贴底高
/// **200px**，正是用户看到的「偏几百 px」。
#[gpui::test]
fn pinned_bottom_park_restore_stays_pinned(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    let state = ListState::new(12, gpui::ListAlignment::Top, px(OVERDRAW));
    state.set_follow_mode(FollowMode::Tail);
    let tail_h = Rc::new(Cell::new(2400usize));
    let count = Rc::new(Cell::new(12usize));
    let s = state.clone();
    let view = cx.update(|_, cx| {
        cx.new(|_| LongTailView {
            state: s,
            tail_h: tail_h.clone(),
            count: count.clone(),
        })
    });
    draw_h(cx, &view, 540.);
    draw_h(cx, &view, 540.);
    assert!(state.is_following_tail(), "贴底后引擎应处于跟随态");
    let park = state.logical_scroll_top();

    // 切走期间最后一条长高 200px（markdown 重排 / 工具结果到达 / 图片加载）
    tail_h.set(2600);

    // 修复后的应用层序列：贴底 park ⇒ `restore_exact == false` ⇒ 只走 scroll_to_end
    let n = count.get();
    if park.item_ix < n {
        state.remeasure_items(park.item_ix..n);
    }
    state.scroll_to_end();
    for _ in 0..4 {
        draw_h(cx, &view, 540.);
    }

    let top = state.logical_scroll_top();
    let total = px(11. * 100. + 2600.);
    let top_px = px(top.item_ix as f32 * 100.) + top.offset_in_item;
    assert!(
        top_px + px(540.) >= total - px(1.),
        "贴底 park 切回后没有贴底（内容长了 200px，落点却没跟上）：\
         park={park:?} top={top:?} total={total:?} 差={}px",
        f32::from(total - px(540.) - top_px)
    );
}
