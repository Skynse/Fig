//! What the pointer does on the timeline. A press decides the gesture from what's under it; moves change the
//! timeline live (`TimelineEditor::begin_live`), and letting go records the whole drag as one undo step.

use std::collections::{HashMap, HashSet};

use fig_edit::markers::MarkerEdit;
use fig_edit::SnapExclude;
use fig_timeline::fade::FadeOf;
use fig_timeline::{ClipKind, KeyframePoint, TrackKind, clip_time};
use indexmap::IndexMap;
use rune::{Drag, Mods, Phase, PointerButton, Tx};

use super::geometry::*;
use crate::app::AppState;
use crate::editor::{Editor, Tool};

#[derive(Default)]
pub enum Gesture {
    #[default]
    Idle,
    Scrub,
    /// The view held with the middle button: it follows the pointer both ways, and coasts on if flung.
    Pan(Box<PanDrag>),
    /// The horizontal scrollbar held: its thumb pans, its ends zoom.
    HBar {
        grab: BarGrab,
        x0: f32,
        scroll0: f64,
        /// The time span and the thumb as they were when pressed (so the thumb stays under the pointer).
        span: f64,
        thumb: (f32, f32),
        /// The view's left and right times when pressed.
        t0: f64,
        t1: f64,
    },
    VBar {
        y0: f32,
        scroll_y0: f32,
    },
    /// A track header's bottom edge held: the track's lane scale follows it.
    TrackHeight {
        id: String,
        y0: f32,
        scale0: f32,
        /// The clip body's height when pressed (it grows in step with the scale).
        body0: f32,
    },
    Marquee {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        additive: bool,
        base: Vec<String>,
        /// The clip pressed with Shift/Ctrl: a click (no box) still selects it.
        click_clip: Option<String>,
        /// The empty space clicked (for picking a gap).
        gap: Option<(usize, f64)>,
    },
    Clip(Box<ClipDrag>),
    Copy(Box<CopyDrag>),
    Marker {
        id: String,
        grab: RangeGrab,
        offset: f64,
    },
    Transition {
        key: String,
        cut: f64,
        max: f64,
    },
    /// A track header held: `to` is where it would be inserted; it moves once the pointer leaves `y0` by a few points.
    Track {
        id: String,
        to: usize,
        y0: f32,
        moved: bool,
    },
    /// A keyframe diamond held: where it is now (from its host's start); a copy lands on release; a speed point also
    /// drags up and down.
    Keyframe {
        host: fig_edit::KeyframeHostRef,
        from: f64,
        copy: bool,
        value: bool,
        gesture: String,
    },
    Rack(Box<RackDrag>),
}

/// A middle-button pan: where it started, and how fast the pointer was going (points a second) to fling with.
pub struct PanDrag {
    scroll0: f64,
    scroll_y0: f32,
    x0: f32,
    y0: f32,
    last: (f32, f32, std::time::Instant),
    velocity: (f32, f32),
}

/// An effect bar as a drag found it, to move from.
#[derive(Clone)]
pub struct BarOrig {
    owner: String,
    effect: String,
    start: f64,
    dur: f64,
    /// Limited to part of its owner; else it covers the whole and `start`/`dur` are that whole.
    ranged: bool,
    /// How far the bar may go: its clip's length, or no limit on a track.
    limit: f64,
    keys: fig_timeline::KeyframeMap,
}

impl BarOrig {
    fn of(doc: &fig_timeline::Timeline, owner: &str, effect: &str) -> Option<BarOrig> {
        let fx = fig_edit::effects::owner_effects(doc, owner)?.iter().find(|f| f.id == effect)?;
        let limit = doc.find_clip(owner).map_or(f64::INFINITY, |c| c.dur_sec);
        let whole = || match doc.find_track(owner) {
            Some(t) => t.clips.iter().map(fig_timeline::Clip::end_sec).fold(0.0, f64::max),
            None => limit,
        };
        let (start, dur, ranged) = match (fx.start_sec, fx.dur_sec) {
            (Some(s), Some(d)) => (s, d, true),
            _ => (0.0, whole(), false),
        };
        Some(BarOrig { owner: owner.into(), effect: effect.into(), start, dur, ranged, limit, keys: fx.keyframes.clone() })
    }
}

/// Slides bars by `delta` from where they were, as one: no bar leaves time zero or the end of its clip.
/// Slides bars by `delta` from where they were, as one: no bar leaves time zero or the end of its clip.
fn slide_bars(doc: &mut fig_timeline::Timeline, bars: &[BarOrig], delta: f64) {
    let d = slide_limit(bars, delta);
    for b in bars.iter().filter(|b| b.ranged) {
        set_bar(doc, b, b.start + d, b.dur, Some(d));
    }
}

/// How far bars can slide together, from `delta`: no ranged bar leaves time zero or the end of its clip.
fn slide_limit(bars: &[BarOrig], delta: f64) -> f64 {
    let mut d = delta;
    for b in bars.iter().filter(|b| b.ranged) {
        d = d.max(-b.start);
        if b.limit.is_finite() {
            d = d.min((b.limit - b.start - b.dur).max(0.0));
        }
    }
    d
}

/// The owner a dragged bar lands on: a track's bar goes as many lanes over as the pointer did, to a track of the same
/// kind; the held bar of a clip goes to the clip of the same kind under the pointer. Anything else stays put.
fn bar_target(doc: &fig_timeline::Timeline, b: &BarOrig, held: bool, lanes: isize, hover: Option<usize>, t: f64) -> String {
    let index_of = |id: &str| doc.tracks.iter().position(|tr| tr.id == id || tr.clips.iter().any(|c| c.id == id));
    let Some(home) = index_of(&b.owner) else { return b.owner.clone() };
    let kind = doc.tracks[home].kind;
    if doc.find_track(&b.owner).is_some() {
        let to = home as isize + lanes;
        return usize::try_from(to)
            .ok()
            .and_then(|i| doc.tracks.get(i))
            .filter(|tr| tr.kind == kind)
            .map_or_else(|| b.owner.clone(), |tr| tr.id.clone());
    }
    if !held {
        return b.owner.clone();
    }
    hover
        .and_then(|i| doc.tracks.get(i))
        .filter(|tr| tr.kind == kind)
        .and_then(|tr| tr.clips.iter().find(|c| t >= c.start_sec && t < c.end_sec()))
        .map_or_else(|| b.owner.clone(), |c| c.id.clone())
}

/// Puts a bar on `target` (taking it off its owner, unless `copy_id` makes it a copy), slid by `delta`. Returns where
/// it landed.
fn place_bar(doc: &mut fig_timeline::Timeline, b: &BarOrig, target: &str, delta: f64, copy_id: Option<&str>) -> Option<(String, String)> {
    use fig_edit::effects::{owner_effects, owner_effects_mut};
    if target == b.owner && copy_id.is_none() {
        if b.ranged {
            set_bar(doc, b, b.start + delta, b.dur, Some(delta));
        }
        return Some((b.owner.clone(), b.effect.clone()));
    }
    let mut fx = owner_effects(doc, &b.owner)?.iter().find(|f| f.id == b.effect)?.clone();
    let limit = doc.find_clip(target).map_or(f64::INFINITY, |c| c.dur_sec);
    match copy_id {
        Some(id) => fx.id = id.to_string(),
        None => owner_effects_mut(doc, &b.owner)?.retain(|f| f.id != b.effect),
    }
    fx.keyframes = b.keys.clone();
    if b.ranged {
        let dur = b.dur.min(limit);
        let start = (b.start + delta).clamp(0.0, (limit - dur).max(0.0));
        fx.start_sec = Some(start);
        fx.dur_sec = Some(dur);
        for keys in fx.keyframes.values_mut() {
            for k in keys {
                k.time_sec = (k.time_sec + start - b.start).clamp(0.0, limit);
            }
        }
    }
    let list = owner_effects_mut(doc, target)?;
    fx.order = list.iter().map(|f| f.order).max().map_or(0, |m| m + 1);
    let landed = (target.to_string(), fx.id.clone());
    list.push(fx);
    Some(landed)
}

/// Puts a bar at a range; `shift` moves its keyframes with it from where they were.
fn set_bar(doc: &mut fig_timeline::Timeline, b: &BarOrig, start: f64, dur: f64, shift: Option<f64>) {
    let Some(fx) = fig_edit::effects::owner_effects_mut(doc, &b.owner).and_then(|l| l.iter_mut().find(|f| f.id == b.effect)) else {
        return;
    };
    fx.start_sec = Some(start);
    fx.dur_sec = Some(dur);
    if let Some(by) = shift {
        fx.keyframes = b.keys.clone();
        for keys in fx.keyframes.values_mut() {
            for k in keys {
                k.time_sec = (k.time_sec + by).clamp(0.0, b.limit);
            }
        }
    }
}

/// A rack bar being dragged: its body moves it (and the other selected bars, and the selected clips when it is on a
/// track), to other times and other tracks or clips; its ends resize it. With Ctrl, copies of the bars move instead.
pub struct RackDrag {
    part: RackPart,
    origin: f64,
    bar: BarOrig,
    press_t: f64,
    x0: f32,
    y0: f32,
    /// Past a few points from the press; until then nothing changes.
    moved: bool,
    /// Ctrl: the ids the copies take, the held bar's first, then the others'.
    copies: Option<Vec<String>>,
    /// The lane the press was on.
    lane0: usize,
    /// Where the bars are now, as (owner, effect).
    landed: Vec<(String, String)>,
    /// The other selected bars that slide with it.
    others: Vec<BarOrig>,
    /// Selected clips carried along, and where they started.
    clips: Vec<(String, f64)>,
    /// A plain click on a bar inside a multi-selection narrows to it when it wasn't dragged.
    collapse_to: Option<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Move,
    Start,
    End,
    FadeIn(FadeOf),
    FadeOut(FadeOf),
}

#[derive(Clone)]
struct Orig {
    start: f64,
    dur: f64,
    src_in: f64,
    src_out: f64,
    curve: Option<Vec<KeyframePoint>>,
    track: String,
}

struct Partner {
    id: String,
    start: f64,
    dur: f64,
    src_in: f64,
    src_out: f64,
    curve: Option<Vec<KeyframePoint>>,
}

pub struct ClipDrag {
    pub mode: Mode,
    pub clip: String,
    t0: f64,
    x0: f32,
    members: Vec<String>,
    orig: HashMap<String, Orig>,
    roll: HashMap<String, Partner>,
    roll_lo: f64,
    roll_hi: f64,
    snap_exclude: HashSet<String>,
    magnet: Option<Magnet>,
    /// A blocked move: where the clips wanted to go, and the track they wanted.
    blocked: Option<(IndexMap<String, f64>, String)>,
    /// Drawn while blocked: the track the ghost is on and how far it moved.
    pub ghost: Option<(String, f64)>,
    collapse_to: Option<String>,
    /// Selected effect bars (not on a moving clip) carried along by a move.
    carry: Vec<BarOrig>,
}

struct Magnet {
    track: usize,
    /// A trim: the main track's clips in order, packed after each step.
    order: Option<Vec<String>>,
    /// A move: the dragged clips that can go on the main track, earliest first; and its other clips.
    block: Option<Vec<String>>,
    others: Vec<String>,
    origins: Vec<(String, f64)>,
    insert: Option<usize>,
}

impl ClipDrag {
    /// Where the moved clips will drop into the main track: (track index, cut time, length).
    pub fn insert_mark(&self, doc: &fig_timeline::Timeline) -> Option<(usize, f64, f64)> {
        let m = self.magnet.as_ref()?;
        let index = m.insert?;
        let block = m.block.as_ref()?;
        let cut = if index == 0 { 0.0 } else { doc.find_clip(&m.others[index - 1]).map_or(0.0, |c| c.end_sec()) };
        let len = block.iter().filter_map(|id| doc.find_clip(id)).map(|c| c.dur_sec).sum();
        Some((m.track, cut, len))
    }
}

pub struct CopyDrag {
    pub ids: Vec<String>,
    pub anchor: String,
    pub anchor_start: f64,
    pub t0: f64,
    pub x0: f32,
    pub y0: f32,
    pub delta: f64,
    pub track: Option<usize>,
    pub started: bool,
}

/// What's under a canvas point.
pub fn hit(e: &Editor, x: f32, y: f32) -> Hit {
    let doc = e.doc();
    let tl = &e.tl;
    let lanes = e.lanes();
    let t = tl.t_of(x);
    // markers in the top lane
    if y < MARKER_LANE_H && x > HEADER_W {
        let mut best: Option<(f32, String, RangeGrab)> = None;
        for m in &doc.markers {
            let mx = tl.x_of(m.start_sec);
            if m.is_range() {
                let ex = tl.x_of(m.end_sec());
                let grab = if (x - mx).abs() <= 5.0 {
                    RangeGrab::Start
                } else if (x - ex).abs() <= 5.0 {
                    RangeGrab::End
                } else if x > mx && x < ex {
                    RangeGrab::Body
                } else {
                    continue;
                };
                return Hit::Marker { id: m.id.clone(), grab };
            }
            let d = (x - mx).abs();
            if d <= 8.0 && best.as_ref().is_none_or(|b| d < b.0) {
                best = Some((d, m.id.clone(), RangeGrab::None));
            }
        }
        if let Some((_, id, grab)) = best {
            return Hit::Marker { id, grab };
        }
    }
    if y < RULER_H {
        return if x > HEADER_W { Hit::Ruler } else { Hit::Empty { track: None, time: t } };
    }
    if let Some(bar) = scrollbar_hit(e, &lanes, x, y) {
        return bar;
    }
    let cy = tl.content_y(y);
    if x < HEADER_W
        && let Some(ti) = lanes.iter().position(|l| l.sized && (cy - (l.top + l.height)).abs() <= RESIZE_GRAB)
    {
        return Hit::TrackEdge { track: ti };
    }
    let add = add_track_rect(&lanes);
    if x >= add[0] && x <= add[0] + add[2] && cy >= add[1] && cy <= add[1] + add[3] {
        return Hit::AddTrack;
    }
    let Some(ti) = tl.track_at(&lanes, y) else { return Hit::Empty { track: None, time: t } };
    let track = &doc.tracks[ti];
    let lane = lanes[ti];
    if x < HEADER_W {
        if super::rack::has_rack(track) && super::rack::contains(rack_toggle_rect(&lane), x, cy) {
            return Hit::Header { track: ti, button: Some(HeaderButton::Rack) };
        }
        let mid = lane.top + lane.height / 2.0 - HEADER_BUTTON / 2.0;
        for (button, bx) in header_buttons(track) {
            if x >= bx && x <= bx + HEADER_BUTTON && cy >= mid && cy <= mid + HEADER_BUTTON {
                return Hit::Header { track: ti, button: Some(button) };
            }
        }
        return Hit::Header { track: ti, button: None };
    }
    // clip markers (`HitsClipMarker`): a generous target round the pin, and a thin one down the clip, so the body stays
    // clickable
    let top = lane.clip_top();
    if cy >= top - 7.0 && cy <= top + lane.clip_height() {
        let mut best: Option<(f32, &str)> = None;
        for clip in track.clips.iter().filter(|c| !c.markers.is_empty()) {
            for m in clip.markers.iter().filter(|m| (0.0..=clip.dur_sec).contains(&m.start_sec)) {
                let d = (x - tl.x_of(clip.start_sec + m.start_sec)).abs();
                let on_pin = d <= 11.0 && cy <= top + lane.label + 14.0;
                if (on_pin || d <= 4.0) && best.is_none_or(|b| d < b.0) {
                    best = Some((d, &m.id));
                }
            }
        }
        if let Some((_, id)) = best {
            return Hit::Marker { id: id.to_string(), grab: RangeGrab::None };
        }
    }
    // transition badges on cuts (only worth listing when a clip with a transition ends near the pointer)
    let near_cut = track.clips.iter().any(|c| c.transition_out.is_some() && (tl.x_of(c.end_sec()) - x).abs() <= 16.0);
    for cut in fig_edit::transitions::transitions_on(doc, &track.id).into_iter().filter(|_| near_cut) {
        let cx = tl.x_of(cut.cut_sec);
        let body_mid = lane.clip_top() + lane.label + lane.body / 2.0;
        if (x - cx).abs() <= 15.0 && (cy - body_mid).abs() <= 16.0 {
            return Hit::Transition { key: cut.key(), cut: cut.cut_sec };
        }
    }
    if cy >= top && cy <= top + lane.clip_height() {
        // the latest clip drawn wins where they overlap
        for clip in track.clips.iter().rev() {
            let x0 = tl.x_of(clip.start_sec);
            let x1 = tl.x_of(clip.end_sec());
            if x < x0 - 1.0 || x > x1 + 1.0 {
                continue;
            }
            // speed points on the speed line
            if let Some(keys) = clip_time::curve(clip) {
                let band = speed_band(&lane);
                for k in keys.iter().filter(|k| k.time_sec <= clip.dur_sec + 1e-6) {
                    let (kx, ky) = (tl.x_of(clip.start_sec + k.time_sec), speed_to_y(band, k.value.as_number()));
                    if (x - kx).abs() <= SPEED_GRAB && (cy - ky).abs() <= SPEED_GRAB {
                        let host = fig_edit::KeyframeHostRef::of_speed(&clip.id);
                        return Hit::Keyframe { host, time: k.time_sec, value: true };
                    }
                }
            }
            // keyframe diamonds on the body's top edge
            let body_top = top + lane.label;
            if (cy - body_top).abs() <= 6.0 {
                for k in clip_keyframe_times(clip) {
                    let kx = tl.x_of(clip.start_sec + k);
                    if (x - kx).abs() <= 6.0 {
                        return Hit::Keyframe { host: fig_edit::KeyframeHostRef::of_clip(&clip.id), time: k, value: false };
                    }
                }
            }
            let w = x1 - x0;
            let in_strip = lane.strip > 0.0 && cy >= top + lane.clip_height() - lane.strip;
            let of = fade_of(clip, in_strip);
            let (fi, fo) = fig_timeline::fade::get(clip, of);
            let near_top = cy <= body_top + 10.0 || in_strip;
            let part = if w > 3.0 * TRIM_EDGE_PX && near_top && fi > 0.0 && (x - tl.x_of(clip.start_sec + fi)).abs() <= 5.0 {
                Part::FadeIn(of)
            } else if w > 3.0 * TRIM_EDGE_PX && near_top && fo > 0.0 && (x - tl.x_of(clip.end_sec() - fo)).abs() <= 5.0 {
                Part::FadeOut(of)
            } else if x - x0 <= TRIM_EDGE_PX.min(w / 3.0) {
                if near_top && w > 4.0 * FADE_ZONE_PX && x - x0 <= TRIM_EDGE_PX && cy <= body_top + 10.0 && false {
                    Part::FadeIn(of)
                } else {
                    Part::Left
                }
            } else if x1 - x <= TRIM_EDGE_PX.min(w / 3.0) {
                Part::Right
            } else if near_top && w > 4.0 * FADE_ZONE_PX && x - x0 <= FADE_ZONE_PX && cy <= body_top + 10.0 {
                Part::FadeIn(of)
            } else if near_top && w > 4.0 * FADE_ZONE_PX && x1 - x <= FADE_ZONE_PX && cy <= body_top + 10.0 {
                Part::FadeOut(of)
            } else {
                Part::Body
            };
            return Hit::Clip { track: ti, clip: clip.id.clone(), part };
        }
    }
    if let Some(h) = hit_rack(e, ti, &lane, x, cy) {
        return h;
    }
    Hit::Empty { track: Some(ti), time: t }
}

/// A bar of a track's racks, or of its clips', under the pointer (`cy` in content coordinates).
fn hit_rack(e: &Editor, ti: usize, lane: &Lane, x: f32, cy: f32) -> Option<Hit> {
    use super::rack::{self, Owner};
    let track = &e.doc().tracks[ti];
    let tl = &e.tl;
    let open = lane.rack_open;
    let owners = track.clips.iter().map(|c| (Owner::Clip(c), lane.clip_rack_top())).chain([(Owner::Track(track), lane.track_rack_top())]);
    for (owner, top) in owners {
        let x0 = tl.x_of(owner.origin() + tl.slide_offset(owner.id()));
        let items = rack::items(owner);
        for item in items.iter() {
            let r = rack::bar_rect(item, x0, top, tl.pps, open);
            // thin bars get a taller grab area
            if !rack::contains([r[0] - 4.0, r[1] - 2.0, r[2] + 8.0, r[3] + 4.0], x, cy) {
                continue;
            }
            let in_keys = open && item.effect.is_some() && cy >= r[1] + rack::LABEL_ROW;
            let mut part = RackPart::Body;
            if in_keys {
                part = RackPart::Keys;
                let fx = item.effect.clone().unwrap_or_default();
                for &k in &item.keys {
                    if (x - (x0 + k as f32 * tl.pps)).abs() <= 8.0 {
                        return Some(Hit::Keyframe { host: fig_edit::KeyframeHostRef::of_effect(owner.id(), &fx), time: k, value: false });
                    }
                }
            } else if item.effect.is_some() {
                if open && r[2] >= rack::BUTTONS_W {
                    let [animate, power, remove] = rack::buttons(r);
                    for (b, p) in [(animate, RackPart::Animate), (power, RackPart::Power), (remove, RackPart::Remove)] {
                        if rack::contains(b, x, cy) {
                            return Some(Hit::Rack { owner: owner.id().to_string(), item: item.clone(), part: p });
                        }
                    }
                }
                let edge = (r[2] / 3.0).clamp(3.0, 8.0);
                if (x - r[0]).abs() <= edge {
                    part = RackPart::Left;
                } else if (x - (r[0] + r[2])).abs() <= edge {
                    part = RackPart::Right;
                }
            }
            return Some(Hit::Rack { owner: owner.id().to_string(), item: item.clone(), part });
        }
    }
    None
}

/// The scrollbars under a point, if any.
fn scrollbar_hit(e: &Editor, lanes: &[Lane], x: f32, y: f32) -> Option<Hit> {
    let tl = &e.tl;
    if let Some((track, (top, h))) = tl.vbar(lanes)
        && x >= track[0]
        && y >= track[1]
        && y <= track[1] + track[3]
    {
        return Some(Hit::VBar { thumb: y >= top && y <= top + h, y });
    }
    let (track, (left, w)) = tl.hbar(e.doc().duration_sec(), lanes);
    if y < track[1] || x < track[0] || x > track[0] + track[2] {
        return None;
    }
    let ends = (w / 4.0).clamp(4.0, 9.0);
    Some(Hit::HBar(if x >= left && x <= left + ends {
        BarGrab::Start
    } else if x >= left + w - ends && x <= left + w {
        BarGrab::End
    } else if x > left && x < left + w {
        BarGrab::Thumb
    } else {
        BarGrab::Track(x)
    }))
}

/// The clip whose speed line passes near a point, and the time on it (from the clip's start).
fn speed_line_at(e: &Editor, x: f32, cy: f32) -> Option<(String, f64)> {
    let doc = e.doc();
    let tl = &e.tl;
    let lanes = e.lanes();
    for (ti, track) in doc.tracks.iter().enumerate() {
        let band = speed_band(&lanes[ti]);
        if cy < band.0 - SPEED_GRAB || cy > band.0 + band.1 + SPEED_GRAB {
            continue;
        }
        for clip in track.clips.iter().filter(|c| clip_time::has_curve(c)) {
            let (x0, x1) = (tl.x_of(clip.start_sec), tl.x_of(clip.end_sec()));
            if x < x0 || x > x1 {
                continue;
            }
            let local = f64::from((x - x0) / tl.pps);
            if (cy - speed_to_y(band, clip_time::speed_at(clip, local))).abs() <= SPEED_GRAB {
                return Some((clip.id.clone(), local));
            }
        }
    }
    None
}

/// The times (from the clip's start) its own keyframes are at, any property.
pub fn clip_keyframe_times(clip: &fig_timeline::Clip) -> Vec<f64> {
    let mut times: Vec<f64> = clip
        .keyframes
        .iter()
        .filter(|(k, _)| k.as_str() != fig_timeline::automation_keys::SPEED)
        .flat_map(|(_, pts)| pts.iter().map(|p| p.time_sec))
        .collect();
    times.sort_by(f64::total_cmp);
    times.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    times
}

fn snap(e: &Editor, t: f64, exclude: &SnapExclude, alt: bool) -> (f64, bool) {
    if alt {
        return (e.ed.snap_time(t), false);
    }
    let r = e.ed.snap_magnetic(t, exclude);
    (r.time, r.caught())
}

/// Keeps the snap settings in step with the zoom and the playhead.
fn prepare_snap(e: &mut Editor, prefs: &crate::settings::Preferences) {
    e.ed.snap.window_sec = prefs.editing.snap_reach_px / f64::from(e.tl.pps);
    e.ed.snap.playhead_sec = Some(e.playhead);
    e.ed.snap.grid_sec = Some(ruler_scale(f64::from(e.tl.pps), e.fps()).1);
}

/// The canvas's drag handler: press, move and release of the primary (or middle) button.
pub fn on_drag(app: &mut AppState, d: &mut Drag, tx: &mut Tx) {
    let mods = tx.mods();
    match d.phase {
        Phase::Down => {
            app.popup = None;
            if tx.button() == PointerButton::Middle {
                if app.gestures.resolve("Middle") != crate::settings::TimelineGesture::Pan {
                    return;
                }
                let playing = app.playback.is_playing();
                if let Some(e) = app.editor.as_mut() {
                    e.tl.panned |= playing;
                    e.tl.hold();
                    e.tl.gesture = Gesture::Pan(Box::new(PanDrag {
                        scroll0: e.tl.scroll,
                        scroll_y0: e.tl.scroll_y,
                        x0: d.x,
                        y0: d.y,
                        last: (d.x, d.y, std::time::Instant::now()),
                        velocity: (0.0, 0.0),
                    }));
                }
                tx.instant();
                return;
            }
            press(app, d.x, d.y, d.clicks, mods);
        }
        Phase::Move => moved(app, d.x, d.y, mods),
        Phase::Up => released(app, d.x, d.y, d.cancelled(), mods),
    }
    tx.instant();
}

fn press(app: &mut AppState, x: f32, y: f32, clicks: u32, mods: Mods) {
    let prefs = app.preferences.clone();
    let linked = prefs.editing.linked_selection;
    let Some(e) = app.editor.as_mut() else { return };
    prepare_snap(e, &prefs);
    e.tl.gap = None;
    let target = hit(e, x, y);
    // a press holds the view still: no coasting on under the pointer
    e.tl.motion.fling = None;
    if clicks >= 2
        && matches!(target, Hit::Clip { .. })
        && let Some((clip, local)) = speed_line_at(e, x, e.tl.content_y(y))
    {
        let at = e.ed.find_clip(&clip).map_or(0.0, |c| c.start_sec);
        let local = (e.ed.snap_time(at + local) - at).max(0.0);
        e.ed.add_keyframe(&fig_edit::KeyframeHostRef::of_speed(&clip), local);
        return;
    }
    let t = e.tl.t_of(x).max(0.0);
    match target {
        Hit::Marker { id, grab } => {
            if clicks >= 2
                && let Some(loc) = fig_edit::markers::find_marker(e.doc(), &id)
            {
                let at = loc.timeline_sec();
                crate::editor::seek(app, at, false);
                return;
            }
            let (toggle, extend) = (mods.cmd, mods.shift);
            e.ed.select_marker(&id, toggle, extend, None);
            if toggle || extend {
                return;
            }
            let start = fig_edit::markers::find_marker(e.doc(), &id).map_or(0.0, |l| l.marker.start_sec);
            e.ed.begin_live();
            e.tl.gesture = Gesture::Marker { id, grab, offset: t - start };
        }
        Hit::Ruler => {
            e.tl.gesture = Gesture::Scrub;
            let (st, _) = snap(e, t, &SnapExclude { no_playhead: true, ..Default::default() }, mods.alt);
            crate::editor::seek(app, st, true);
        }
        Hit::AddTrack => {
            use crate::ui::menu::{Item, Popup};
            let items = vec![
                Item::new("Video track", |s, _| add_track(s, TrackKind::Video)),
                Item::new("Audio track", |s, _| add_track(s, TrackKind::Audio)),
            ];
            let origin = crate::ui::layout::rect("timeline.canvas").unwrap_or([0.0; 4]);
            crate::ui::menu::open(app, Popup::at(origin[0] + x, origin[1] + y, items));
        }
        Hit::TrackEdge { track } => {
            let id = e.doc().tracks[track].id.clone();
            if clicks >= 2 {
                e.tl.heights.reset(&id);
                return;
            }
            let lane = e.lanes()[track];
            e.tl.gesture = Gesture::TrackHeight { id, y0: y, scale0: lane.scale, body0: lane.body.max(1.0) };
        }
        Hit::HBar(grab) => {
            let end = e.doc().duration_sec();
            let lanes = e.lanes();
            e.tl.hold();
            if let BarGrab::Track(bx) = grab {
                let (track, (_, w)) = e.tl.hbar(end, &lanes);
                let span = e.tl.bar_span(end);
                let frac = f64::from(((bx - track[0] - w / 2.0) / (track[2] - w).max(1.0)).clamp(0.0, 1.0));
                let at = frac * (span - e.tl.visible_secs()).max(0.0) + e.tl.visible_secs() / 2.0;
                e.tl.glide_to_centre(at, end);
                return;
            }
            let (_, thumb) = e.tl.hbar(end, &lanes);
            let (t0, t1) = (e.tl.scroll, e.tl.scroll + e.tl.visible_secs());
            e.tl.gesture = Gesture::HBar { grab, x0: x, scroll0: e.tl.scroll, span: e.tl.bar_span(end), thumb, t0, t1 };
        }
        Hit::VBar { thumb, y: by } => {
            let lanes = e.lanes();
            e.tl.hold();
            if !thumb {
                // a page towards the press
                let page = (e.tl.height - RULER_H) * 0.9;
                let (_, (top, _)) = e.tl.vbar(&lanes).unwrap_or(([0.0; 4], (0.0, 0.0)));
                let dy = if by < top { page } else { -page };
                e.tl.wheel_y(dy, true, &lanes);
                return;
            }
            e.tl.gesture = Gesture::VBar { y0: y, scroll_y0: e.tl.scroll_y };
        }
        Hit::Header { track, button } => {
            let tr = e.doc().tracks[track].clone();
            let lane_scale = e.lanes()[track].scale;
            match button {
                Some(HeaderButton::Toggle) if tr.kind == TrackKind::Video => {
                    e.ed.edit(|ed| ed.set_track_visible(&tr.id, !tr.visible));
                }
                Some(HeaderButton::Toggle) | Some(HeaderButton::Mute) => {
                    e.ed.edit(|ed| ed.set_track_muted(&tr.id, !tr.muted));
                }
                Some(HeaderButton::Delete) => {
                    e.ed.edit(|ed| ed.remove_track(&tr.id));
                    e.tl.track_selected = None;
                }
                Some(HeaderButton::Rack) => {
                    let open = e.tl.folds.is_open(&tr.id, lane_scale);
                    e.tl.folds.set_open(&tr.id, lane_scale, !open);
                }
                None => {
                    e.tl.track_selected = Some(tr.id.clone());
                    e.ed.selection.replace(fig_timeline::SelectionKey::new(fig_timeline::SelectionGroup::Track, &tr.id));
                    e.tl.gesture = Gesture::Track { id: tr.id.clone(), to: track, y0: y, moved: false };
                }
            }
        }
        Hit::Transition { key, cut } => {
            if clicks >= 2 {
                crate::editor::seek(app, cut, false);
                return;
            }
            e.ed.selection.select_transition(&key);
            let max = fig_edit::transitions::find_cut(e.doc(), &key)
                .map_or(1.0, |c| e.ed.max_transition_duration(&c.left_clip_id, &c.right_clip_id))
                .max(0.05);
            e.ed.begin_live();
            e.tl.gesture = Gesture::Transition { key, cut, max };
        }
        Hit::Keyframe { host, time, value } => {
            use fig_timeline::{SelectionGroup, SelectionKey};
            // double-click a speed point: back to 1×
            if value && clicks >= 2 {
                e.ed.set_keyframe_value(&host, fig_timeline::automation_keys::SPEED, time, 1.0, None);
                return;
            }
            let owner = match &host.effect_id {
                Some(fx) => {
                    e.inspector.effect = Some(fx.clone());
                    e.inspector.tab = Some(fig_timeline::Facet::EFFECTS);
                    SelectionKey::owned(SelectionGroup::Effect, fx.clone(), host.owner_id.clone())
                }
                None => SelectionKey::new(SelectionGroup::Clip, host.owner_id.clone()),
            };
            e.ed.selection.select_keyframe(owner, fig_edit::KeyframeRef { host: host.clone(), time_sec: time });
            let at = e.ed.find_keyframe_host(&host).map_or(0.0, |h| h.origin_sec) + time;
            e.ed.begin_live();
            e.tl.gesture = Gesture::Keyframe { host, from: time, copy: mods.cmd, value: value && !mods.cmd, gesture: fig_timeline::new_id() };
            let at = e.ed.snap_time(at);
            crate::editor::seek(app, at, false);
        }
        Hit::Rack { owner, item, part, .. } => press_rack(app, owner, item, part, t, (x, y), clicks, mods),
        Hit::Clip { track, clip, part } => {
            if e.tool == Tool::Blade {
                blade(app, &clip, t, mods.shift);
                return;
            }
            let roll = mods.cmd && !mods.shift && matches!(part, Part::Left | Part::Right);
            // Shift on a clip draws a box from there (a plain click still adds the clip)
            if !roll && mods.shift {
                let base = e.ed.selection.selected_clip_ids();
                let cy = e.tl.content_y(y);
                e.tl.gesture = Gesture::Marquee { x0: x, y0: cy, x1: x, y1: cy, additive: true, base, click_clip: Some(clip), gap: None };
                return;
            }
            // Ctrl-drag a clip's body: a copy of it, and of whatever else is selected, follows the pointer. A Ctrl-click
            // that doesn't move adds the clip to the selection or takes it out.
            if mods.cmd && part == Part::Body {
                let mut ids = e.ed.selection.selected_clip_ids();
                let group = if linked && !mods.alt { e.ed.link_group(&clip) } else { vec![clip.clone()] };
                for id in group {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
                let anchor_start = e.ed.find_clip(&clip).map_or(0.0, |c| c.start_sec);
                e.tl.gesture = Gesture::Copy(Box::new(CopyDrag {
                    ids,
                    anchor: clip,
                    anchor_start,
                    t0: t,
                    x0: x,
                    y0: y,
                    delta: 0.0,
                    track: Some(track),
                    started: false,
                }));
                return;
            }
            let collapse = click_select(e, &clip, if roll { Mods::default() } else { mods }, linked);
            begin_clip_drag(e, &clip, part, t, x, roll, mods.alt || !linked, collapse);
        }
        Hit::Empty { track, time } => {
            if e.tool == Tool::Blade {
                return;
            }
            let base = if mods.shift || mods.cmd { e.ed.selection.selected_clip_ids() } else { Vec::new() };
            let cy = e.tl.content_y(y);
            e.tl.gesture = Gesture::Marquee {
                x0: x,
                y0: cy,
                x1: x,
                y1: cy,
                additive: mods.shift || mods.cmd,
                base,
                click_clip: None,
                gap: track.map(|ti| (ti, time)),
            };
        }
    }
}

fn add_track(app: &mut AppState, kind: TrackKind) {
    if let Some(e) = app.editor.as_mut() {
        e.ed.edit(|ed| ed.add_track(kind));
    }
}

/// A click on a clip: plain picks it (with its linked partners), Ctrl toggles it, Shift adds it. A plain click
/// inside a multi-selection keeps the selection for a drag, and narrows to the clip if it was only a click.
fn click_select(e: &mut Editor, clip: &str, mods: Mods, linked: bool) -> Option<String> {
    let group = if linked && !mods.alt { e.ed.link_group(clip) } else { vec![clip.to_string()] };
    if mods.cmd {
        if e.ed.selection.is_selected(clip) {
            for id in &group {
                e.ed.selection.deselect(id);
            }
        } else {
            e.ed.selection.select_clips(group);
        }
        return None;
    }
    if mods.shift {
        e.ed.selection.select_clips(group);
        return None;
    }
    if e.ed.selection.is_selected(clip) && e.ed.selection.clip_count() > group.len() {
        return Some(clip.to_string());
    }
    e.ed.selection.set_clips(group);
    None
}

#[allow(clippy::too_many_arguments)]
fn begin_clip_drag(e: &mut Editor, clip_id: &str, part: Part, t: f64, x: f32, roll: bool, alone: bool, collapse: Option<String>) {
    let mode = match part {
        Part::Left => Mode::Start,
        Part::Right => Mode::End,
        Part::FadeIn(of) => Mode::FadeIn(of),
        Part::FadeOut(of) => Mode::FadeOut(of),
        Part::Body => Mode::Move,
    };
    let doc = e.doc();
    // who acts: a move carries everything selected; a trim or fade acts on the clip and its partners
    let mut members: Vec<String> = Vec::new();
    if mode == Mode::Move && e.ed.selection.is_selected(clip_id) {
        members = e.ed.selection.selected_clip_ids().into_iter().filter(|id| doc.find_clip(id).is_some()).collect();
    }
    if members.is_empty() {
        members = if alone { vec![clip_id.to_string()] } else { e.ed.link_group(clip_id) };
    }
    let mut orig = HashMap::new();
    for id in &members {
        let (Some(c), Some(track)) = (doc.find_clip(id), e.ed.find_clip_track_id(id)) else { continue };
        orig.insert(
            id.clone(),
            Orig {
                start: c.start_sec,
                dur: c.dur_sec,
                src_in: c.source_in(),
                src_out: c.source_out(),
                curve: clip_time::curve(c).map(<[_]>::to_vec),
                track,
            },
        );
    }
    let mut drag = ClipDrag {
        mode,
        clip: clip_id.to_string(),
        t0: t,
        x0: x,
        members,
        orig,
        roll: HashMap::new(),
        roll_lo: f64::NEG_INFINITY,
        roll_hi: f64::INFINITY,
        snap_exclude: HashSet::new(),
        magnet: None,
        blocked: None,
        ghost: None,
        collapse_to: collapse,
        carry: Vec::new(),
    };
    if mode == Mode::Move {
        let moving: HashSet<&String> = drag.members.iter().collect();
        drag.carry = e
            .ed
            .selection
            .selected_effects()
            .iter()
            .filter(|(owner, _)| !moving.contains(owner))
            .filter_map(|(owner, fx)| BarOrig::of(doc, owner, fx))
            .collect();
    }
    if matches!(mode, Mode::Start | Mode::End) {
        begin_roll(e, &mut drag, mode == Mode::End, roll);
    }
    begin_magnet(e, &mut drag, roll);
    e.ed.begin_live();
    e.tl.gesture = Gesture::Clip(Box::new(drag));
}

fn begin_roll(e: &Editor, d: &mut ClipDrag, at_end: bool, roll: bool) {
    let doc = e.doc();
    let members: HashSet<String> = d.members.iter().cloned().collect();
    d.snap_exclude = members.clone();
    for id in &d.members {
        let Some(c) = doc.find_clip(id) else { continue };
        let Some(track) = e.ed.find_clip_track(id) else { continue };
        if !roll && e.ed.is_magnetic(&track.id) {
            continue;
        }
        let others: Vec<_> = track.clips.iter().filter(|o| !members.contains(&o.id)).collect();
        let edge = if at_end { c.end_sec() } else { c.start_sec };
        let touching = if roll {
            others.iter().find(|o| ((if at_end { o.start_sec } else { o.end_sec() }) - edge).abs() < 1e-4).copied()
        } else {
            None
        };
        let Some(n) = touching else {
            if at_end {
                let wall = others.iter().filter(|o| o.start_sec >= edge - 1e-6).map(|o| o.start_sec - edge).fold(f64::INFINITY, f64::min);
                d.roll_hi = d.roll_hi.min(wall);
            } else {
                let wall = others.iter().filter(|o| o.end_sec() <= edge + 1e-6).map(|o| o.end_sec() - edge).fold(-edge, f64::max);
                d.roll_lo = d.roll_lo.max(wall);
            }
            continue;
        };
        let p = Partner {
            id: n.id.clone(),
            start: n.start_sec,
            dur: n.dur_sec,
            src_in: n.source_in(),
            src_out: n.source_out(),
            curve: clip_time::curve(n).map(<[_]>::to_vec),
        };
        d.snap_exclude.insert(n.id.clone());
        if at_end {
            d.roll_hi = d.roll_hi.min(p.dur - 0.1);
            if n.has_source_range() {
                d.roll_lo = d.roll_lo.max(clip_time::local_at(n, 0.0));
            }
        } else {
            d.roll_lo = d.roll_lo.max(-(p.dur - 0.1));
            if n.has_source_range()
                && let Some(len) = source_duration(e, n)
            {
                d.roll_hi = d.roll_hi.min((clip_time::local_at(n, len) - p.dur).max(0.0));
            }
        }
        d.roll.insert(id.clone(), p);
    }
}

fn begin_magnet(e: &Editor, d: &mut ClipDrag, roll: bool) {
    let doc = e.doc();
    let Some(main_id) = e.ed.main_track_id().map(str::to_string) else { return };
    if !e.ed.is_magnetic(&main_id) {
        return;
    }
    let Some(main_index) = doc.tracks.iter().position(|t| t.id == main_id) else { return };
    let main = &doc.tracks[main_index];
    let on_main = |id: &String| main.clips.iter().any(|c| &c.id == id);
    let mut m = Magnet { track: main_index, order: None, block: None, others: Vec::new(), origins: Vec::new(), insert: None };
    match d.mode {
        Mode::Start | Mode::End => {
            if roll || !d.members.iter().any(on_main) {
                return;
            }
            m.order = Some(fig_edit::magnet::in_time_order(main));
        }
        Mode::Move => {
            let mut block: Vec<String> =
                d.members.iter().filter(|id| doc.find_clip(id).is_some_and(|c| c.kind() != ClipKind::Audio)).cloned().collect();
            let homes: HashSet<&String> = block.iter().filter_map(|id| d.orig.get(id).map(|o| &o.track)).collect();
            if block.is_empty() || homes.len() != 1 {
                return;
            }
            block.sort_by(|a, b| d.orig[a].start.total_cmp(&d.orig[b].start));
            m.others = fig_edit::magnet::in_time_order(main).into_iter().filter(|id| !block.contains(id)).collect();
            m.block = Some(block);
        }
        _ => return,
    }
    for clip in &main.clips {
        for member in e.ed.link_group(&clip.id) {
            if let Some(c) = doc.find_clip(&member) {
                m.origins.push((member, c.start_sec));
            }
        }
    }
    d.magnet = Some(m);
}

fn source_duration(e: &Editor, clip: &fig_timeline::Clip) -> Option<f64> {
    let id = clip.media_id()?;
    e.find_media(id).map(|a| a.duration_sec).filter(|d| *d > 0.0)
}

fn moved(app: &mut AppState, x: f32, y: f32, mods: Mods) {
    let Some(e) = app.editor.as_mut() else { return };
    e.tl.pointer = Some((x, y));
    e.tl.snap_guide = None;
    let t = e.tl.t_of(x).max(0.0);
    let gesture = std::mem::take(&mut e.tl.gesture);
    let gesture = match gesture {
        Gesture::Idle => Gesture::Idle,
        Gesture::Pan(mut p) => {
            let end = e.doc().duration_sec();
            let lanes = e.lanes();
            e.tl.scroll_by_hand(p.scroll0 - f64::from((x - p.x0) / e.tl.pps), end);
            e.tl.scroll_y = (p.scroll_y0 - (y - p.y0)).clamp(0.0, e.tl.scroll_y_max(&lanes));
            let now = std::time::Instant::now();
            let (lx, ly, at) = p.last;
            let dt = now.duration_since(at).as_secs_f32();
            if dt > 0.0005 {
                let v = ((x - lx) / dt, (y - ly) / dt);
                // the last few moves count most
                let k = (dt / 0.05).min(1.0);
                p.velocity = (p.velocity.0 + (v.0 - p.velocity.0) * k, p.velocity.1 + (v.1 - p.velocity.1) * k);
                p.last = (x, y, now);
            }
            Gesture::Pan(p)
        }
        Gesture::HBar { grab, x0, scroll0, span, thumb, t0, t1 } => {
            let end = e.doc().duration_sec();
            let lanes = e.lanes();
            let (track, _) = e.tl.hbar(end, &lanes);
            let room = (track[2] - thumb.1).max(1.0);
            let per_px = (span - (t1 - t0)).max(0.0) / f64::from(room);
            let dx = x - x0;
            match grab {
                BarGrab::Thumb => e.tl.scroll_by_hand(scroll0 + f64::from(dx) * per_px, end),
                // an end of the thumb: the view's edge on that side goes where the pointer is on the bar
                BarGrab::Start | BarGrab::End => {
                    let secs_per_px = span / f64::from(track[2]);
                    let (mut a, mut b) = (t0, t1);
                    if grab == BarGrab::Start {
                        a = (t0 + f64::from(dx) * secs_per_px).clamp(0.0, b - MIN_VIEW_SECS);
                    } else {
                        b = (t1 + f64::from(dx) * secs_per_px).max(a + MIN_VIEW_SECS);
                    }
                    let lanes_w = (e.tl.width - HEADER_W).max(1.0);
                    e.tl.pps = (lanes_w / (b - a) as f32).clamp(MIN_PPS, MAX_PPS);
                    // the end not held stays put
                    e.tl.scroll = if grab == BarGrab::Start { (b - e.tl.visible_secs()).max(0.0) } else { a };
                }
                BarGrab::Track(_) => {}
            }
            Gesture::HBar { grab, x0, scroll0, span, thumb, t0, t1 }
        }
        Gesture::VBar { y0, scroll_y0 } => {
            let lanes = e.lanes();
            if let Some((track, (_, h))) = e.tl.vbar(&lanes) {
                let max = e.tl.scroll_y_max(&lanes);
                let per_px = max / (track[3] - h).max(1.0);
                e.tl.scroll_y = (scroll_y0 + (y - y0) * per_px).clamp(0.0, max);
            }
            Gesture::VBar { y0, scroll_y0 }
        }
        Gesture::TrackHeight { id, y0, scale0, body0 } => {
            let scale = scale0 * ((body0 + y - y0) / body0).max(0.05);
            let global = e.tl.scale;
            e.tl.heights.set(&id, global, scale);
            Gesture::TrackHeight { id, y0, scale0, body0 }
        }
        Gesture::Scrub => {
            let (st, caught) = snap(e, t, &SnapExclude { no_playhead: true, ..Default::default() }, mods.alt);
            if caught {
                e.tl.snap_guide = Some(st);
            }
            e.tl.gesture = Gesture::Scrub;
            crate::editor::seek(app, st, true);
            return;
        }
        Gesture::Marquee { x0, y0, additive, base, click_clip, gap, .. } => {
            let cy = e.tl.content_y(y.max(RULER_H));
            let g = Gesture::Marquee { x0, y0, x1: x, y1: cy, additive, base: base.clone(), click_clip, gap };
            if (x - x0).abs() >= 4.0 || (cy - y0).abs() >= 4.0 {
                let hits = marquee_hits(e, x0, y0, x, cy);
                let mut ids: Vec<String> = if additive { base } else { Vec::new() };
                for h in hits {
                    if !ids.contains(&h) {
                        ids.push(h);
                    }
                }
                let bars = bars_in_box(e, x0, y0, x, cy);
                e.ed.selection.set_clips(ids);
                if !bars.is_empty() {
                    e.ed.selection.select_effects(bars, true);
                }
            }
            g
        }
        Gesture::Marker { id, grab, offset } => {
            drag_marker(e, &id, grab, offset, t, mods.alt);
            Gesture::Marker { id, grab, offset }
        }
        Gesture::Transition { key, cut, max } => {
            let dx = f64::from((x - e.tl.x_of(cut)).abs() / e.tl.pps.max(1.0));
            let dur = e.ed.snap_time((2.0 * dx).clamp(0.05, max));
            if let Some(c) = fig_edit::transitions::find_cut(e.doc(), &key) {
                e.ed.set_transition_duration(&c.left_clip_id, &c.right_clip_id, dur);
            }
            Gesture::Transition { key, cut, max }
        }
        Gesture::Keyframe { host, from, copy, value, gesture } => {
            let Some(h) = e.ed.find_keyframe_host(&host) else {
                e.tl.gesture = Gesture::Idle;
                return;
            };
            let (st, _) = snap(e, t, &SnapExclude { no_playhead: true, ..Default::default() }, mods.alt);
            let to = (st - h.origin_sec).clamp(0.0, h.limit_sec);
            let taken = h.times(e.doc()).iter().any(|k| (k - to).abs() < 1e-3 && (k - from).abs() > 1e-6);
            let mut now = from;
            if !copy && !taken && (to - from).abs() > 1e-6 {
                e.ed.move_keyframes(&fig_edit::KeyframeRef { host: host.clone(), time_sec: from }, to, &gesture);
                e.ed.selection.move_keyframe(to);
                now = to;
            }
            // a speed point also follows the pointer up and down (with a little magnet at 1×)
            if value
                && let Some(ti) = e.ed.find_clip_track_id(&host.owner_id).and_then(|id| e.doc().tracks.iter().position(|t| t.id == id))
            {
                let lanes = e.lanes();
                let mut speed = y_to_speed(speed_band(&lanes[ti]), e.tl.content_y(y));
                if speed.ln().abs() < 0.06 {
                    speed = 1.0;
                }
                e.ed.set_keyframe_value(&host, fig_timeline::automation_keys::SPEED, now, speed, Some(&gesture));
            }
            if copy {
                e.tl.snap_guide = Some(h.origin_sec + to);
            }
            Gesture::Keyframe { host, from: if copy { from } else { now }, copy, value, gesture }
        }
        Gesture::Rack(mut r) => {
            r.moved |= (x - r.x0).abs() + (y - r.y0).abs() >= 3.0;
            if r.moved {
                let lanes = e.lanes();
                let hover = e.tl.track_at(&lanes, y);
                drag_rack(e, &mut r, t, hover, mods.alt);
            }
            Gesture::Rack(r)
        }
        Gesture::Track { id, y0, moved, .. } => {
            let lanes = e.lanes();
            let cy = e.tl.content_y(y);
            let to = lanes.iter().position(|l| cy < l.top + l.height / 2.0).unwrap_or(lanes.len());
            Gesture::Track { id, to, y0, moved: moved || (y - y0).abs() >= 3.0 }
        }
        Gesture::Copy(mut c) => {
            if !c.started && (x - c.x0).abs() < 4.0 && (y - c.y0).abs() < 4.0 {
                e.tl.gesture = Gesture::Copy(c);
                return;
            }
            c.started = true;
            let ids: HashSet<String> = c.ids.iter().cloned().collect();
            let raw = (c.anchor_start + t - c.t0).max(0.0);
            let (st, caught) = snap(e, raw, &SnapExclude { clips: Some(&ids), ..Default::default() }, mods.alt);
            if caught {
                e.tl.snap_guide = Some(st);
            }
            c.delta = st - c.anchor_start;
            let lanes = e.lanes();
            c.track = e.tl.track_at(&lanes, y).or(c.track);
            Gesture::Copy(c)
        }
        Gesture::Clip(mut d) => {
            drag_clip(e, &mut d, x, y, t, mods.alt);
            if !d.carry.is_empty() {
                let delta = e.ed.find_clip(&d.clip).map_or(0.0, |c| c.start_sec) - d.orig[&d.clip].start;
                slide_bars(e.ed.live_doc(), &d.carry, delta);
            }
            Gesture::Clip(d)
        }
    };
    e.tl.gesture = gesture;
}

fn marquee_hits(e: &Editor, x0: f32, y0: f32, x1: f32, y1: f32) -> Vec<String> {
    let (l, r) = (x0.min(x1), x0.max(x1));
    let (top, bottom) = (y0.min(y1), y0.max(y1));
    let doc = e.doc();
    let lanes = e.lanes();
    let mut out = Vec::new();
    for (i, track) in doc.tracks.iter().enumerate() {
        let lane = lanes[i];
        let (ct, cb) = (lane.clip_top(), lane.clip_top() + lane.clip_height());
        if cb < top || ct > bottom {
            continue;
        }
        for c in &track.clips {
            let (cx0, cx1) = (e.tl.x_of(c.start_sec), e.tl.x_of(c.end_sec()));
            if cx1 >= l && cx0 <= r {
                out.push(c.id.clone());
            }
        }
    }
    out
}

fn drag_marker(e: &mut Editor, id: &str, grab: RangeGrab, offset: f64, t: f64, alt: bool) {
    let Some(loc) = fig_edit::markers::find_marker(e.doc(), id) else { return };
    let ex = SnapExclude { marker_id: Some(id), ..Default::default() };
    if loc.marker.is_range() && grab != RangeGrab::None {
        let m = loc.marker.clone();
        const MIN: f64 = 0.1;
        match grab {
            RangeGrab::Start => {
                let (st, _) = snap(e, t, &ex, alt);
                let start = st.min(m.end_sec() - MIN);
                e.ed.edit_marker(id, MarkerEdit { start_sec: Some(start), dur_sec: Some(m.end_sec() - start), ..Default::default() });
            }
            RangeGrab::End => {
                let (st, _) = snap(e, t, &ex, alt);
                e.ed.edit_marker(id, MarkerEdit { dur_sec: Some((st - m.start_sec).max(MIN)), ..Default::default() });
            }
            _ => {
                let (st, _) = snap(e, (t - offset).max(0.0), &ex, alt);
                e.ed.edit_marker(id, MarkerEdit { start_sec: Some(st), ..Default::default() });
            }
        }
        return;
    }
    let raw = (t - loc.origin_sec).max(0.0);
    let (st, _) = snap(e, raw + loc.origin_sec, &ex, alt);
    e.ed.move_marker(id, (st - loc.origin_sec).max(0.0));
}

fn drag_clip(e: &mut Editor, d: &mut ClipDrag, x: f32, y: f32, t: f64, alt: bool) {
    let delta_t = t - d.t0;
    match d.mode {
        Mode::Move => {
            if (x - d.x0).abs() < 2.0 && d.ghost.is_none() && d.magnet.as_ref().is_none_or(|m| m.insert.is_none()) && (t - d.t0).abs() < 1e-9 {
                return;
            }
            let origin = d.orig[&d.clip].start;
            let members: HashSet<String> = d.members.iter().cloned().collect();
            let raw_start = (origin + delta_t).max(0.0);
            let (snapped, caught) = snap(e, raw_start, &SnapExclude { clip_id: Some(&d.clip), clips: Some(&members), ..Default::default() }, alt);
            if caught {
                e.tl.snap_guide = Some(snapped);
            }
            let earliest = d.orig.values().map(|o| o.start).fold(f64::INFINITY, f64::min);
            let delta = (snapped - origin).max(-earliest);
            let targets: IndexMap<String, f64> = d.members.iter().map(|id| (id.clone(), d.orig[id].start + delta)).collect();
            d.ghost = None;
            d.blocked = None;
            let lanes = e.lanes();
            let hover = e.tl.track_at(&lanes, y);
            if magnet_move(e, d, hover, raw_start - origin) {
                return;
            }
            let current = e.ed.find_clip_track_id(&d.clip);
            let hover_track = hover.map(|i| e.doc().tracks[i].clone());
            if let (Some(ht), Some(cur)) = (hover_track.as_ref(), current.as_ref())
                && &ht.id != cur
                && e.ed.find_track(cur).is_some_and(|c| c.kind == ht.kind)
            {
                let ids: Vec<String> = targets.keys().cloned().collect();
                if !e.ed.move_clips_to_track_live(&ids, &ht.id, &targets) {
                    d.ghost = Some((ht.id.clone(), delta));
                    d.blocked = Some((targets, ht.id.clone()));
                }
                pack_after_move(e, d);
                return;
            }
            if e.ed.would_overlap_move(&targets) {
                d.ghost = current.clone().map(|c| (c, delta));
                d.blocked = current.map(|c| (targets, c));
            } else {
                let doc = e.ed.live_doc();
                for (id, start) in &targets {
                    if let Some(c) = doc.find_clip_mut(id) {
                        c.start_sec = *start;
                    }
                }
            }
            pack_after_move(e, d);
        }
        Mode::Start => {
            resize_start(e, d, delta_t, alt);
            let moved = e.ed.find_clip(&d.clip).map_or(0.0, |c| c.start_sec) - d.orig[&d.clip].start;
            let clamped = moved.clamp(d.roll_lo.min(0.0), d.roll_hi.max(0.0));
            if (clamped - moved).abs() > 1e-9 {
                resize_start(e, d, delta_t + clamped - moved, true);
            }
            apply_roll(e, d, false);
            pack_live(e, d);
        }
        Mode::End => {
            resize_end(e, d, delta_t, alt);
            let moved = e.ed.find_clip(&d.clip).map_or(0.0, |c| c.dur_sec) - d.orig[&d.clip].dur;
            let clamped = moved.clamp(d.roll_lo.min(0.0), d.roll_hi.max(0.0));
            if (clamped - moved).abs() > 1e-9 {
                resize_end(e, d, delta_t + clamped - moved, true);
            }
            apply_roll(e, d, true);
            pack_live(e, d);
        }
        Mode::FadeIn(of) => {
            let start = e.ed.find_clip(&d.clip).map_or(0.0, |c| c.start_sec);
            e.ed.set_fade_in(&d.clip, (t - start).max(0.0), of);
        }
        Mode::FadeOut(of) => {
            let end = e.ed.find_clip(&d.clip).map_or(0.0, |c| c.end_sec());
            e.ed.set_fade_out(&d.clip, (end - t).max(0.0), of);
        }
    }
}

fn resize_start(e: &mut Editor, d: &ClipDrag, delta_t: f64, no_snap: bool) {
    let o = &d.orig[&d.clip];
    let raw = (o.start + delta_t).max(0.0);
    let ex = SnapExclude { clip_id: Some(&d.clip), clips: Some(&d.snap_exclude), ..Default::default() };
    let (snapped, caught) = snap(e, raw, &ex, no_snap);
    if caught {
        e.tl.snap_guide = Some(snapped);
    }
    let snap_delta = snapped - o.start;
    let lengths: HashMap<String, Option<f64>> =
        d.members.iter().map(|id| (id.clone(), e.ed.find_clip(id).and_then(|c| source_duration(e, c)))).collect();
    let doc = e.ed.live_doc();
    for id in &d.members {
        let o = &d.orig[id];
        let Some(c) = doc.find_clip_mut(id) else { continue };
        let orig_end = o.start + o.dur;
        let start = (o.start + snap_delta).max(0.0);
        if c.has_source_range()
            && let Some(curve) = &o.curve
        {
            let mut before = c.clone();
            before.set_source_range(o.src_in, o.src_out);
            before.keyframes.insert(fig_timeline::automation_keys::SPEED.to_string(), curve.clone());
            let delta = (start - o.start).max(clip_time::local_at(&before, 0.0)).min(o.dur - 0.1);
            c.start_sec = o.start + delta;
            c.dur_sec = orig_end - c.start_sec;
            clip_time::trim_start(c, curve, o.src_in, delta);
            clip_time::sync_source_out(c);
            continue;
        }
        clip_time::move_start_edge(c, start);
        c.dur_sec = (orig_end - start).max(0.1);
        if c.has_source_range() {
            let speed = c.speed.max(1e-6);
            let mut src_in = (o.src_in + (start - o.start) * speed).max(0.0);
            if src_in >= o.src_out {
                src_in = (o.src_out - 0.1).max(0.0);
            }
            c.set_source_range(src_in, o.src_out);
            c.dur_sec = ((o.src_out - src_in) / speed).max(0.1);
            c.start_sec = orig_end - c.dur_sec;
        }
        let _ = lengths.get(id);
    }
}

fn resize_end(e: &mut Editor, d: &ClipDrag, delta_t: f64, no_snap: bool) {
    let o = &d.orig[&d.clip];
    let raw = (o.start + o.dur + delta_t).max(o.start + 0.1);
    let ex = SnapExclude { clip_id: Some(&d.clip), clips: Some(&d.snap_exclude), ..Default::default() };
    let (snapped, caught) = snap(e, raw, &ex, no_snap);
    if caught {
        e.tl.snap_guide = Some(snapped);
    }
    let snap_delta = snapped - (o.start + o.dur);
    let lengths: HashMap<String, Option<f64>> =
        d.members.iter().map(|id| (id.clone(), e.ed.find_clip(id).and_then(|c| source_duration(e, c)))).collect();
    let doc = e.ed.live_doc();
    for id in &d.members {
        let o = &d.orig[id];
        let Some(c) = doc.find_clip_mut(id) else { continue };
        let max_src = lengths.get(id).copied().flatten();
        let speed = c.speed.max(1e-6);
        let has_curve = o.curve.is_some();
        let max_dur = if !c.has_source_range() {
            f64::MAX
        } else if let Some(max) = max_src.filter(|m| *m > o.src_in) {
            if has_curve { clip_time::local_at(c, max) } else { (max - o.src_in) / speed }
        } else {
            o.dur
        };
        let new_end = (o.start + o.dur + snap_delta).max(o.start + 0.1);
        let mut dur = (new_end - o.start).max(0.1);
        if max_dur > 0.1 {
            dur = dur.min(max_dur);
        }
        c.dur_sec = dur;
        if c.has_source_range() {
            let mut out = if has_curve { clip_time::source_at(c, dur) } else { o.src_in + dur * speed };
            if let Some(m) = max_src {
                out = out.min(m);
            }
            c.set_source_range(o.src_in, out);
        }
    }
}

fn apply_roll(e: &mut Editor, d: &ClipDrag, at_end: bool) {
    if d.roll.is_empty() {
        return;
    }
    let now: HashMap<String, (f64, f64)> =
        d.members.iter().filter_map(|id| e.ed.find_clip(id).map(|c| (id.clone(), (c.start_sec, c.dur_sec)))).collect();
    let doc = e.ed.live_doc();
    for id in &d.members {
        let (Some(p), Some(o), Some((start, dur))) = (d.roll.get(id), d.orig.get(id), now.get(id)) else { continue };
        let Some(c) = doc.find_clip_mut(&p.id) else { continue };
        if at_end {
            let delta = start + dur - (o.start + o.dur);
            c.start_sec = p.start + delta;
            c.dur_sec = p.dur - delta;
            if !c.has_source_range() {
                continue;
            }
            if let Some(curve) = &p.curve {
                clip_time::trim_start(c, curve, p.src_in, delta);
                clip_time::sync_source_out(c);
            } else {
                let mut restore = c.clone();
                restore.set_source_range(p.src_in, p.src_out);
                let src = clip_time::source_at(&restore, delta);
                c.set_source_range(src, p.src_out);
            }
        } else {
            let delta = start - o.start;
            c.dur_sec = p.dur + delta;
            if c.has_source_range() {
                let out = clip_time::source_at(c, c.dur_sec);
                c.set_source_range(p.src_in, out);
            }
        }
    }
}

fn pack_live(e: &mut Editor, d: &ClipDrag) {
    if let Some(m) = &d.magnet
        && let Some(order) = &m.order
    {
        e.ed.pack_track_live(m.track, order, None, 0.0);
    }
}

fn pack_after_move(e: &mut Editor, d: &ClipDrag) {
    if let Some(m) = &d.magnet
        && m.block.is_some()
        && let Some(track) = e.doc().tracks.get(m.track)
    {
        let order = fig_edit::magnet::in_time_order(track);
        e.ed.pack_track_live(m.track, &order, None, 0.0);
    }
}

/// A move step that could involve the magnetic main track: over it, the clips float under the pointer and the track
/// opens a hole at the nearest cut. True then; otherwise everything goes back and the ordinary move takes over.
fn magnet_move(e: &mut Editor, d: &mut ClipDrag, hover: Option<usize>, delta: f64) -> bool {
    let Some(m) = d.magnet.as_mut() else { return false };
    let Some(block) = m.block.clone() else { return false };
    {
        let doc = e.ed.live_doc();
        for (id, start) in &m.origins {
            if let Some(c) = doc.find_clip_mut(id) {
                c.start_sec = *start;
            }
        }
        for id in &d.members {
            if let Some(c) = doc.find_clip_mut(id) {
                c.start_sec = d.orig[id].start;
            }
        }
    }
    let home = d.orig[&block[0]].track.clone();
    let main_id = e.doc().tracks[m.track].id.clone();
    let from_main = home == main_id;
    let hover_kind = hover.map(|i| e.doc().tracks[i].kind);
    let over_main = hover == Some(m.track) || (from_main && hover_kind != Some(TrackKind::Video));
    if !over_main {
        m.insert = None;
        for id in &block {
            e.ed.put_on_track_live(id, &home);
        }
        let order = fig_edit::magnet::in_time_order(&e.doc().tracks[m.track]);
        e.ed.pack_track_live(m.track, &order, None, 0.0);
        return false;
    }
    for id in &block {
        e.ed.put_on_track_live(id, &main_id);
    }
    let block_dur: f64 = block.iter().map(|id| d.orig[id].dur).sum();
    let left = (d.orig[&block[0]].start + delta).max(0.0);
    let durations: Vec<f64> = m.others.iter().filter_map(|id| e.ed.find_clip(id).map(|c| c.dur_sec)).collect();
    let index = fig_edit::magnet::insert_index(durations, left + block_dur / 2.0);
    let others = m.others.clone();
    e.ed.pack_track_live(m.track, &others, Some(index), block_dur);
    let doc = e.ed.live_doc();
    let mut at = left;
    for id in &block {
        if let Some(c) = doc.find_clip_mut(id) {
            c.start_sec = at;
            at += c.dur_sec;
        }
    }
    let moved = left - d.orig[&block[0]].start;
    for id in d.members.iter().filter(|id| !block.contains(id)) {
        if let Some(c) = doc.find_clip_mut(id) {
            c.start_sec = (d.orig[id].start + moved).max(0.0);
        }
    }
    m.insert = Some(index);
    d.ghost = None;
    d.blocked = None;
    true
}

fn released(app: &mut AppState, x: f32, y: f32, cancelled: bool, mods: Mods) {
    let Some(e) = app.editor.as_mut() else { return };
    e.tl.snap_guide = None;
    let gesture = std::mem::take(&mut e.tl.gesture);
    if cancelled {
        if e.ed.is_live() {
            e.ed.cancel_live();
        }
        return;
    }
    match gesture {
        Gesture::Idle | Gesture::HBar { .. } | Gesture::VBar { .. } | Gesture::TrackHeight { .. } => {}
        Gesture::Pan(p) => {
            // let go while moving: it coasts on, slowing
            let fresh = p.last.2.elapsed() < std::time::Duration::from_millis(60);
            let (vx, vy) = p.velocity;
            if fresh && vx.hypot(vy) > 150.0 {
                e.tl.motion.fling = Some((vx.clamp(-6000.0, 6000.0), vy.clamp(-6000.0, 6000.0)));
                e.tl.motion.kick(true);
            }
        }
        Gesture::Scrub => {
            let t = e.playhead;
            crate::editor::seek(app, t, false);
        }
        Gesture::Marquee { x0, y0, x1, y1, click_clip, gap, .. } => {
            let moved = (x1 - x0).abs() >= 4.0 || (y1 - y0).abs() >= 4.0;
            if !moved {
                if let Some(clip) = click_clip {
                    let group = e.ed.link_group(&clip);
                    if mods.cmd && e.ed.selection.is_selected(&clip) {
                        for id in group {
                            e.ed.selection.deselect(&id);
                        }
                    } else {
                        e.ed.selection.select_clips(group);
                    }
                } else if !mods.shift && !mods.cmd {
                    e.ed.selection.clear();
                    if let Some((ti, time)) = gap
                        && let Some(track) = e.doc().tracks.get(ti)
                        && let Some((a, b)) = e.ed.gap_at(&track.id, time)
                    {
                        e.tl.gap = Some((track.id.clone(), a, b));
                    }
                }
            }
        }
        Gesture::Marker { .. } | Gesture::Transition { .. } => {
            e.ed.commit_live();
        }
        Gesture::Keyframe { host, from, copy, .. } => {
            if copy {
                let to = e.ed.find_keyframe_host(&host).map(|h| (e.tl.t_of(x).max(0.0), h)).map(|(t, h)| (e.ed.snap_time(t) - h.origin_sec).clamp(0.0, h.limit_sec));
                if let Some(to) = to
                    && (to - from).abs() > 1e-3
                {
                    e.ed.duplicate_keyframes(&fig_edit::KeyframeRef { host, time_sec: from }, to);
                }
            }
            e.ed.commit_live();
        }
        Gesture::Rack(r) => {
            if !r.moved {
                e.ed.cancel_live();
                // a Ctrl-click adds the bar to the selection or takes it out; a click in a group narrows to it
                if r.copies.is_some() {
                    e.ed.selection.toggle_effect(&r.bar.owner, &r.bar.effect);
                } else if let Some((owner, fx)) = r.collapse_to {
                    e.ed.selection.select_effect(&owner, &fx);
                }
            } else if cancelled {
                e.ed.cancel_live();
            } else {
                e.ed.commit_live();
                if r.part == RackPart::Body && !r.landed.is_empty() {
                    e.ed.selection.select_effects(r.landed.clone(), false);
                    e.inspector.effect = Some(r.landed[0].1.clone());
                }
            }
        }
        Gesture::Track { id, to, moved, .. } => {
            // `to` is an insertion index, as move_track takes it; a drop in place moves nothing
            if moved {
                e.ed.edit(|ed| ed.move_track(&id, to));
            }
        }
        Gesture::Copy(c) => {
            if !c.started {
                let group = e.ed.link_group(&c.anchor);
                if e.ed.selection.is_selected(&c.anchor) {
                    for id in group {
                        e.ed.selection.deselect(&id);
                    }
                } else {
                    for id in group {
                        e.ed.selection.select(&id);
                    }
                }
            } else if !cancelled
                && let Some(track) = c.track.and_then(|i| e.doc().tracks.get(i)).map(|t| t.id.clone())
            {
                let copies = e.ed.duplicate_clips_at(&c.ids, &c.anchor, c.anchor_start + c.delta, &track);
                if copies.is_empty() {
                    e.say("Can't copy onto that track");
                } else {
                    e.say(if copies.len() == 1 { "Copied 1 clip".to_string() } else { format!("Copied {} clips", copies.len()) });
                }
            }
        }
        Gesture::Clip(d) => {
            finish_magnet(e, &d);
            if let Some((targets, near)) = &d.blocked {
                let ids: Vec<String> = targets.keys().cloned().collect();
                e.ed.keep_main_track_closed(|ed| ed.move_clips_to_free_track(&ids, near, targets));
            }
            e.ed.commit_live();
            // clicking (not dragging) a clip in a multi-selection narrows the selection to it
            if let Some(only) = &d.collapse_to
                && (x - d.x0).abs() < 4.0
            {
                let group = if app.preferences.editing.linked_selection && !mods.alt {
                    e.ed.link_group(only)
                } else {
                    vec![only.clone()]
                };
                e.ed.selection.set_clips(group);
            }
            let _ = y;
        }
    }
}

fn finish_magnet(e: &mut Editor, d: &ClipDrag) {
    let Some(m) = &d.magnet else { return };
    if let (Some(block), Some(index)) = (&m.block, m.insert) {
        let mut order = m.others.clone();
        let at = index.min(order.len());
        for (i, id) in block.iter().enumerate() {
            order.insert(at + i, id.clone());
        }
        e.ed.pack_track_live(m.track, &order, None, 0.0);
    } else if let Some(order) = &m.order {
        e.ed.pack_track_live(m.track, order, None, 0.0);
    } else if d.blocked.is_none()
        && let Some(track) = e.doc().tracks.get(m.track)
    {
        let order = fig_edit::magnet::in_time_order(track);
        e.ed.pack_track_live(m.track, &order, None, 0.0);
    }
}

/// The blade: cuts the clip at the pointer (Shift: every track there).
fn blade(app: &mut AppState, clip: &str, t: f64, all: bool) {
    let Some(e) = app.editor.as_mut() else { return };
    let at = e.ed.snap_time(t);
    let cut = if all { e.ed.split_all_at_playhead(at) } else { e.ed.edit(|ed| ed.cut(clip, at)) };
    if cut.is_empty() {
        e.say("Nothing to cut there");
    }
}

/// Hover: remembers the pointer (the blade line and hover highlights follow it).
pub fn hover(app: &mut AppState, x: f32, y: f32, tx: &mut Tx) {
    let Some(e) = app.editor.as_mut() else { return };
    let before = e.tl.pointer;
    e.tl.pointer = Some((x, y));
    if !matches!(e.tl.gesture, Gesture::Idle) {
        return;
    }
    // whatever has edges to drag shows its handles and the resize cursor: clips, effect bars and range markers
    let over = match hit(e, x, y) {
        _ if e.tool == Tool::Blade => None,
        Hit::Clip { clip, part, .. } => Some((clip, part)),
        Hit::Rack { item, part, .. } => item.effect.map(|fx| {
            let part = match part {
                RackPart::Left => Part::Left,
                RackPart::Right => Part::Right,
                _ => Part::Body,
            };
            (fx, part)
        }),
        Hit::Marker { id, grab: RangeGrab::Start } => Some((id, Part::Left)),
        Hit::Marker { id, grab: RangeGrab::End } => Some((id, Part::Right)),
        _ => None,
    };
    let changed = over != e.tl.hover;
    e.tl.hover = over;
    // only the blade line and the handle under the pointer depend on it while idle
    if e.tool != Tool::Blade && before.is_some() && !changed {
        tx.live_only();
    }
}

/// The wheel: plain scrolls the lanes, Shift scrolls sideways, Ctrl zooms about the pointer, Alt changes lane height
/// (over a track's header, just that track's). Every step eases into place (a trackpad's more quickly).
pub fn wheel(app: &mut AppState, w: rune::WheelEvent) -> bool {
    let playing = app.playback.is_playing();
    let Some(e) = app.editor.as_mut() else { return false };
    let scroll = (e.tl.scroll, e.tl.motion.to_scroll);
    let handled = wheel_editor(app, w);
    if let Some(e) = app.editor.as_mut()
        && playing
        && (e.tl.scroll, e.tl.motion.to_scroll) != scroll
    {
        // scrolled sideways by hand while playing: stop paging along until the next play
        e.tl.panned = true;
    }
    handled
}

/// A trackpad pinch zooms time about the fingers.
///
/// Rune hands Ctrl + wheel to a pinch handler as a pinch (`MagnifyEvent::wheel`) instead of to the wheel handler, so
/// it is turned back into the Ctrl + wheel it was and goes through `wheel`, where what it does is a setting.
pub fn pinch(app: &mut AppState, m: rune::MagnifyEvent, mods: Mods) -> bool {
    if !m.wheel {
        let Some(e) = app.editor.as_mut() else { return false };
        e.tl.wheel_zoom(m.x.max(HEADER_W), (1.0 + m.delta).max(0.05), false);
        return true;
    }
    let mods = Mods { cmd: true, ..mods };
    // a mouse wheel's notches come as 1.2^ticks - 1; a trackpad's points as dy / 200
    let ticks = (1.0 + m.delta).max(1e-6).ln() / 1.2f32.ln();
    if m.delta > -1.0 && (ticks - ticks.round()).abs() < 1e-3 && ticks.round() != 0.0 {
        let n = ticks.round();
        let mut handled = false;
        for _ in 0..(n.abs() as usize).min(10) {
            let notch = rune::WheelEvent::new(0.0, WHEEL_NOTCH_PTS * n.signum()).at(m.x, m.y).mods(mods).precise(false);
            handled |= wheel(app, notch);
        }
        return handled;
    }
    wheel(app, rune::WheelEvent::new(0.0, m.delta * 200.0).at(m.x, m.y).mods(mods).precise(true))
}

/// How far one wheel notch scrolls, when a notch has to be made up (Ctrl + wheel arriving as a pinch).
const WHEEL_NOTCH_PTS: f32 = 50.0;

/// Points of trackpad travel that zoom as much as one wheel notch.
const PRECISE_ZOOM_PTS: f32 = 60.0;

fn wheel_editor(app: &mut AppState, w: rune::WheelEvent) -> bool {
    use crate::settings::TimelineGesture as G;
    let Some(e) = app.editor.as_mut() else { return false };
    let notch = !w.precise;
    let end = e.doc().duration_sec();
    let lanes = e.lanes();
    let dy = if w.dy.abs() > w.dx.abs() { w.dy } else { w.dx };
    // a notch steps by a fixed amount whatever its size; a trackpad by how far the fingers went
    let zoom = |dy: f32| if notch { ZOOM_STEP } else { ZOOM_STEP.powf(dy.abs() / PRECISE_ZOOM_PTS) };
    let taller = |dy: f32| if notch { 1.2 } else { 1.2f32.powf(dy.abs() / PRECISE_ZOOM_PTS) };
    // with a modifier the wheel does what gestures.json binds; plain it scrolls the lanes
    if (w.mods.cmd || w.mods.shift || w.mods.alt) && dy.abs() > 0.0 {
        let over_header = (w.x < HEADER_W).then(|| e.tl.track_at(&lanes, w.y)).flatten();
        match app.gestures.wheel(w.mods.cmd, w.mods.shift, w.mods.alt, dy > 0.0) {
            G::ZoomIn => e.tl.wheel_zoom(w.x.max(HEADER_W), zoom(dy), notch),
            G::ZoomOut => e.tl.wheel_zoom(w.x.max(HEADER_W), 1.0 / zoom(dy), notch),
            g @ (G::TallerTracks | G::ShorterTracks) => {
                let step = if g == G::TallerTracks { taller(dy) } else { 1.0 / taller(dy) };
                match over_header {
                    // over a header: only that track
                    Some(ti) => {
                        let (id, own) = (e.doc().tracks[ti].id.clone(), lanes[ti].scale);
                        let global = e.tl.scale;
                        e.tl.heights.set(&id, global, own * step);
                    }
                    None => e.tl.taller(step),
                }
            }
            G::ScrollHorizontal => e.tl.wheel_x(dy, notch, end),
            G::ScrollVertical => e.tl.wheel_y(dy, notch, &lanes),
            _ => return false,
        }
        return true;
    }
    if w.dx.abs() > w.dy.abs() {
        e.tl.wheel_x(w.dx, notch, end);
        return true;
    }
    e.tl.wheel_y(w.dy, notch, &lanes);
    true
}

/// While a drag is near the left or right edge, the view scrolls (faster the closer it is). Called each frame.
pub fn auto_scroll(e: &mut Editor, tx: &mut Tx) -> bool {
    let active = matches!(
        e.tl.gesture,
        Gesture::Clip(_) | Gesture::Copy(_) | Gesture::Marquee { .. } | Gesture::Scrub | Gesture::Marker { .. } | Gesture::Rack(_)
    );
    let Some((x, _)) = e.tl.pointer else { return false };
    if !active {
        return false;
    }
    let right = e.tl.width - x;
    let left = x - HEADER_W;
    let speed = if right < AUTO_SCROLL_ZONE {
        (AUTO_SCROLL_ZONE - right) / AUTO_SCROLL_ZONE * 22.0
    } else if left < AUTO_SCROLL_ZONE && e.tl.scroll > 0.0 {
        -(AUTO_SCROLL_ZONE - left.max(0.0)) / AUTO_SCROLL_ZONE * 22.0
    } else {
        return false;
    };
    e.tl.set_scroll(e.tl.scroll + f64::from(speed / e.tl.pps));
    tx.wake_after(std::time::Duration::from_millis(16));
    true
}

/// Escape during a drag puts everything back.
pub fn cancel(e: &mut Editor) -> bool {
    if matches!(e.tl.gesture, Gesture::Idle) {
        return false;
    }
    e.tl.gesture = Gesture::Idle;
    if e.ed.is_live() {
        e.ed.cancel_live();
    }
    true
}

/// A press on a rack bar (`TimelineView.Racks.cs` `HandleRackPress`).
#[allow(clippy::too_many_arguments)]
fn press_rack(app: &mut AppState, owner: String, item: super::rack::Item, part: RackPart, t: f64, (x, y): (f32, f32), clicks: u32, mods: Mods) {
    let playhead = app.editor.as_ref().map_or(0.0, |e| e.playhead);
    let Some(e) = app.editor.as_mut() else { return };
    let origin = e.ed.find_clip(&owner).map_or(0.0, |c| c.start_sec);
    let Some(fx) = item.effect.clone() else {
        // a level or fade bar: pick its clip and open the tab that edits it
        e.ed.selection.select_only(&owner);
        e.inspector.tab = Some(item.opens);
        return;
    };
    match part {
        RackPart::Animate => {
            // the stopwatch records: it adds a keyframe here and never takes any away
            let keyed = e.ed.record_effect_keyframe(&owner, &fx, (playhead - origin).max(0.0));
            pick_effect(e, &owner, &fx);
            if let Some(at) = keyed {
                use fig_timeline::{SelectionGroup, SelectionKey};
                let host = fig_edit::KeyframeHostRef::of_effect(&owner, &fx);
                e.ed.selection.select_keyframe(SelectionKey::owned(SelectionGroup::Effect, fx.clone(), owner.clone()), fig_edit::KeyframeRef { host, time_sec: at });
            }
            return;
        }
        RackPart::Power => return e.ed.toggle_effect(&owner, &fx),
        RackPart::Remove => return e.ed.remove_effect(&owner, &fx),
        _ => {}
    }
    // Shift adds the bar to the selection, or takes it out again; nothing is dragged
    if mods.shift && part != RackPart::Keys {
        e.ed.selection.toggle_effect(&owner, &fx);
        return;
    }
    // Ctrl on a bar's body copies it, with the rest of the selection when it is part of it
    let copy = mods.cmd && part == RackPart::Body;
    // a bar that is one of several keeps the selection so the group can be dragged; a click narrows to it
    let selected = e.ed.selection.selected_effects();
    let in_group = part == RackPart::Body && e.ed.selection.is_effect_selected(&fx) && selected.len() > 1;
    let collapse_to = (in_group && !copy).then(|| (owner.clone(), fx.clone()));
    if !in_group && !copy {
        pick_effect(e, &owner, &fx);
    }
    if part == RackPart::Keys && clicks >= 2 {
        // double-click the key lane: a keyframe holding the current look there
        e.ed.add_effect_keyframe(&owner, &fx, (t - origin).max(0.0));
        return;
    }
    if part == RackPart::Keys {
        return;
    }
    let doc = e.doc();
    let Some(bar) = BarOrig::of(doc, &owner, &fx) else { return };
    let (mut others, mut clips) = (Vec::new(), Vec::new());
    if part == RackPart::Body && (in_group || (!copy && e.ed.selection.is_effect_selected(&fx))) {
        others = e.ed.selection.selected_effects().iter().filter(|(_, id)| *id != fx).filter_map(|(o, id)| BarOrig::of(doc, o, id)).collect();
        // a track's bar carries the selected clips (a clip's bar moves inside its clip)
        if doc.find_track(&owner).is_some() && !copy {
            clips = e.ed.selection.selected_clip_ids().into_iter().filter_map(|id| doc.find_clip(&id).map(|c| (id, c.start_sec))).collect();
        }
    }
    let lane0 = doc.tracks.iter().position(|tr| tr.id == owner || tr.clips.iter().any(|c| c.id == owner)).unwrap_or(0);
    let copies = copy.then(|| (0..=others.len()).map(|_| fig_timeline::new_id()).collect());
    e.ed.begin_live();
    e.tl.gesture = Gesture::Rack(Box::new(RackDrag {
        part,
        origin,
        bar,
        press_t: t,
        x0: x,
        y0: y,
        moved: false,
        copies,
        lane0,
        landed: Vec::new(),
        others,
        clips,
        collapse_to,
    }));
}

/// Selects an effect bar and shows it in the inspector.
fn pick_effect(e: &mut Editor, owner: &str, fx: &str) {
    e.ed.selection.select_effect(owner, fx);
    e.inspector.effect = Some(fx.to_string());
    e.inspector.tab = Some(fig_timeline::Facet::EFFECTS);
}

fn drag_rack(e: &mut Editor, r: &mut RackDrag, t: f64, hover: Option<usize>, alt: bool) {
    const MIN_LENGTH: f64 = 0.1;
    let b = r.bar.clone();
    let on_track = !b.limit.is_finite();
    let ex = SnapExclude { no_playhead: true, ..Default::default() };
    let local = snap(e, t, &ex, alt).0 - r.origin;
    let (start, dur) = match r.part {
        RackPart::Left => {
            let end = b.start + b.dur;
            let start = local.clamp(0.0, end - MIN_LENGTH);
            (start, end - start)
        }
        RackPart::Right => {
            let dur = if on_track { local - b.start } else { (local - b.start).min(b.limit - b.start) };
            (b.start, dur.max(MIN_LENGTH))
        }
        _ => {
            let moved = b.start + (t - r.press_t);
            let max = if on_track { f64::INFINITY } else { (b.limit - b.dur).max(0.0) };
            ((snap(e, r.origin + moved, &ex, alt).0 - r.origin).clamp(0.0, max), b.dur)
        }
    };
    if r.part != RackPart::Body {
        set_bar(e.ed.live_doc(), &b, start, dur, None);
        return;
    }
    // every step redoes the move from where the bars began, so a bar can go over to another owner and back
    e.ed.reset_live();
    let mut bars = vec![b.clone()];
    bars.extend(r.others.iter().cloned());
    let delta = slide_limit(&bars, if b.ranged { start - b.start } else { t - r.press_t });
    let lanes = hover.map_or(0, |h| h as isize - r.lane0 as isize);
    let targets: Vec<String> = bars.iter().enumerate().map(|(i, bar)| bar_target(e.doc(), bar, i == 0, lanes, hover, t)).collect();
    let doc = e.ed.live_doc();
    r.landed = bars
        .iter()
        .zip(&targets)
        .enumerate()
        .filter_map(|(i, (bar, target))| place_bar(doc, bar, target, delta, r.copies.as_ref().map(|c| c[i].as_str())))
        .collect();
    if r.clips.is_empty() {
        return;
    }
    // the selected clips go with a track's bar, where they fit
    let earliest = r.clips.iter().map(|c| c.1).fold(f64::INFINITY, f64::min);
    let delta = delta.max(-earliest);
    let targets: IndexMap<String, f64> = r.clips.iter().map(|(id, s)| (id.clone(), s + delta)).collect();
    if !e.ed.would_overlap_move(&targets) {
        let doc = e.ed.live_doc();
        for (id, start) in &targets {
            if let Some(c) = doc.find_clip_mut(id) {
                c.start_sec = *start;
            }
        }
    }
}

/// The effect bars a marquee box touches (content coordinates).
fn bars_in_box(e: &Editor, x0: f32, y0: f32, x1: f32, y1: f32) -> Vec<(String, String)> {
    use super::rack::{self, Owner};
    let (l, r) = (x0.min(x1), x0.max(x1));
    let (top, bottom) = (y0.min(y1), y0.max(y1));
    let doc = e.doc();
    let tl = &e.tl;
    let lanes = e.lanes();
    let mut out = Vec::new();
    for (ti, track) in doc.tracks.iter().enumerate() {
        let lane = lanes[ti];
        let owners = track.clips.iter().map(|c| (Owner::Clip(c), lane.clip_rack_top())).chain([(Owner::Track(track), lane.track_rack_top())]);
        for (owner, rack_top) in owners {
            let ox = tl.x_of(owner.origin());
            for item in rack::items(owner).iter() {
                let Some(fx) = item.effect.clone() else { continue };
                let b = rack::bar_rect(item, ox, rack_top, tl.pps, lane.rack_open);
                if b[0] <= r && b[0] + b[2] >= l && b[1] <= bottom && b[1] + b[3] >= top {
                    out.push((owner.id().to_string(), fx));
                }
            }
        }
    }
    out
}
