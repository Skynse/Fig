//! The timeline panel: its tabs and toolbar, the lanes with their clips, the ruler, markers and playhead, and the
//! gestures that edit them.
//!
//! It is drawn as plain elements, rebuilt from the document each time it changes; only clips in view are built.
//! Horizontal position is the view's own scroll time, shown by the scrollbar along the bottom (whose ends also zoom),
//! and the ruler stays pinned while the lanes scroll under it. Mouse-wheel notches glide into place, a flung pan
//! coasts to a stop, and each track can be made taller or shorter than the rest.

pub mod draw;
pub mod geometry;
pub mod input;
pub mod menu;
pub mod rack;
pub mod toolbar;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use fig_timeline::{Timeline, Track};

use self::geometry::*;
use crate::settings::Preferences;

/// The timeline's own view state: zoom, scroll, lane height, and the gesture under way.
pub struct TimelineView {
    /// Pixels per second (1..2000, 100 by default).
    pub pps: f32,
    /// The time at the left edge of the lanes.
    pub scroll: f64,
    /// How far the lanes are scrolled down (the ruler stays).
    pub scroll_y: f32,
    /// Lane height scale for every track (0.4..2); each track's own height multiplies it (`heights`).
    pub scale: f32,
    /// Tracks made taller or shorter than the rest.
    pub heights: Heights,
    /// Where scrolling and zooming are gliding to, and a fling coasting.
    pub motion: Motion,
    /// The canvas's size, as last laid out.
    pub width: f32,
    pub height: f32,
    pub gesture: input::Gesture,
    /// Where the pointer is over the canvas (for hover effects and the blade line).
    pub pointer: Option<(f32, f32)>,
    /// The snap guide's time while a drag caught on something.
    pub snap_guide: Option<f64>,
    /// A gap picked by clicking empty space (track, start, end): Delete closes it.
    pub gap: Option<(String, f64, f64)>,
    /// Where library drags or dropped files would land: (track index or none, time).
    pub drop_preview: Option<(Option<usize>, f64)>,
    /// The track whose header was clicked.
    pub track_selected: Option<String>,
    /// The clip part under the pointer while idle (its edge or fade handle lights up, the cursor changes).
    pub hover: Option<(String, Part)>,
    /// Panned by hand during this play: the view stays put until the next play.
    pub panned: bool,
    /// Which tracks' effect racks are folded.
    pub folds: rack::Folds,
    /// Clips sliding into place after a ripple edit: how far from their new start they began, and when.
    pub slides: HashMap<String, (f64, Instant)>,
}

impl TimelineView {
    pub fn new(_prefs: &Preferences) -> TimelineView {
        TimelineView {
            pps: 100.0,
            scroll: 0.0,
            scroll_y: 0.0,
            scale: 1.0,
            heights: Heights::default(),
            motion: Motion::default(),
            width: 800.0,
            height: 300.0,
            gesture: input::Gesture::Idle,
            pointer: None,
            snap_guide: None,
            gap: None,
            drop_preview: None,
            track_selected: None,
            hover: None,
            panned: false,
            folds: rack::Folds::default(),
            slides: HashMap::new(),
        }
    }

    pub fn x_of(&self, t: f64) -> f32 {
        HEADER_W + ((t - self.scroll) as f32) * self.pps
    }

    pub fn t_of(&self, x: f32) -> f64 {
        self.scroll + f64::from((x - HEADER_W) / self.pps)
    }

    /// The seconds the lanes show.
    pub fn visible_secs(&self) -> f64 {
        f64::from(((self.width - HEADER_W).max(1.0)) / self.pps)
    }

    pub fn set_scroll(&mut self, t: f64) {
        self.scroll = t.max(0.0);
    }

    /// The furthest right the view scrolls by hand: until the end of the timeline is in the middle.
    pub fn scroll_max(&self, end: f64) -> f64 {
        (end - self.visible_secs() * 0.5).max(0.0)
    }

    /// Scrolls by hand, no further right than `scroll_max` (a drag may have taken it past; it isn't pulled back).
    pub fn scroll_by_hand(&mut self, t: f64, end: f64) {
        let max = self.scroll_max(end).max(self.scroll);
        self.scroll = t.clamp(0.0, max);
    }

    /// How far down the lanes scroll.
    pub fn scroll_y_max(&self, lanes: &[Lane]) -> f32 {
        (content_height(lanes) - self.height).max(0.0)
    }

    /// Scrolls the lanes by `dy` points: a wheel notch glides there, a trackpad goes straight.
    pub fn wheel_y(&mut self, dy: f32, notch: bool, lanes: &[Lane]) {
        let max = self.scroll_y_max(lanes);
        self.motion.fling = None;
        if notch {
            let from = self.motion.to_y.unwrap_or(self.scroll_y);
            self.motion.to_y = Some((from - dy).clamp(0.0, max));
            self.motion.kick();
        } else {
            self.motion.to_y = None;
            self.scroll_y = (self.scroll_y - dy).clamp(0.0, max);
        }
    }

    /// Scrolls sideways by `dx` points, the same way.
    pub fn wheel_x(&mut self, dx: f32, notch: bool, end: f64) {
        self.motion.fling = None;
        let max = self.scroll_max(end).max(self.scroll);
        if notch {
            let from = self.motion.to_scroll.unwrap_or(self.scroll);
            self.motion.to_scroll = Some((from - f64::from(dx / self.pps)).clamp(0.0, max));
            self.motion.kick();
        } else {
            self.motion.to_scroll = None;
            self.scroll_by_hand(self.scroll - f64::from(dx / self.pps), end);
        }
    }

    /// Zooms by `factor` about `x`: a wheel notch glides there, a trackpad goes straight.
    pub fn wheel_zoom(&mut self, x: f32, factor: f32, notch: bool) {
        self.motion.to_scroll = None;
        if notch {
            let from = self.motion.to_pps.map_or(self.pps, |(p, _)| p);
            self.motion.to_pps = Some(((from * factor).clamp(MIN_PPS, MAX_PPS), x));
            self.motion.kick();
        } else {
            self.motion.to_pps = None;
            self.zoom_at(x, factor);
        }
    }

    /// Glides the view so `t` is in the middle (a click on the scrollbar, outside its thumb).
    pub fn glide_to_centre(&mut self, t: f64, end: f64) {
        let max = self.scroll_max(end).max(self.scroll);
        self.motion.to_scroll = Some((t - self.visible_secs() / 2.0).clamp(0.0, max));
        self.motion.kick();
    }

    /// Stops every glide and fling (something took hold of the view).
    pub fn hold(&mut self) {
        self.motion = Motion::default();
    }

    /// One frame of gliding and coasting. True while anything still moves.
    pub fn tick_motion(&mut self, end: f64, lanes: &[Lane]) -> bool {
        let now = Instant::now();
        let dt = now.duration_since(self.motion.last).min(Duration::from_millis(50)).as_secs_f32();
        self.motion.last = now;
        if !self.motion.moving() {
            return false;
        }
        // eased the same everywhere: most of the way in about a tenth of a second
        let k = 1.0 - (-dt / GLIDE_TAU).exp();
        if let Some((to, x)) = self.motion.to_pps {
            let step = (to / self.pps).ln() * k;
            if (to / self.pps).ln().abs() < 0.002 {
                self.zoom_at(x, to / self.pps);
                self.motion.to_pps = None;
            } else {
                self.zoom_at(x, step.exp());
            }
        }
        if let Some(to) = self.motion.to_scroll {
            let d = to - self.scroll;
            if (d as f32 * self.pps).abs() < 0.5 {
                self.scroll = to;
                self.motion.to_scroll = None;
            } else {
                self.scroll += d * f64::from(k);
            }
        }
        let max_y = self.scroll_y_max(lanes);
        if let Some(to) = self.motion.to_y {
            let to = to.min(max_y);
            let d = to - self.scroll_y;
            if d.abs() < 0.5 {
                self.scroll_y = to;
                self.motion.to_y = None;
            } else {
                self.scroll_y += d * k;
            }
        }
        if let Some((vx, vy)) = self.motion.fling {
            self.scroll_by_hand(self.scroll - f64::from(vx * dt / self.pps), end);
            self.scroll_y = (self.scroll_y - vy * dt).clamp(0.0, max_y);
            let decay = (-dt * FLING_FRICTION).exp();
            let (vx, vy) = (vx * decay, vy * decay);
            self.motion.fling = if vx.hypot(vy) < 15.0 { None } else { Some((vx, vy)) };
        }
        true
    }

    /// The lanes' scroll when they shrank under it: no further down than there is to see.
    pub fn clamp_scroll_y(&mut self, lanes: &[Lane]) {
        self.scroll_y = self.scroll_y.min(self.scroll_y_max(lanes));
    }

    /// The time the horizontal scrollbar spans: the timeline and the room past its end, or wherever the view is.
    pub fn bar_span(&self, end: f64) -> f64 {
        (self.scroll_max(end) + self.visible_secs()).max(self.scroll + self.visible_secs())
    }

    /// The horizontal scrollbar, along the bottom of the lanes: its track and its thumb (x, width).
    pub fn hbar(&self, end: f64, lanes: &[Lane]) -> ([f32; 4], (f32, f32)) {
        let right = if self.vbar(lanes).is_some() { SCROLLBAR } else { 0.0 };
        let track = [HEADER_W, self.height - SCROLLBAR, (self.width - HEADER_W - right).max(1.0), SCROLLBAR];
        let span = self.bar_span(end);
        let w = ((self.visible_secs() / span) as f32 * track[2]).max(MIN_THUMB).min(track[2]);
        let x = track[0] + (self.scroll / span) as f32 * (track[2] - w).max(0.0) / (1.0 - self.visible_secs() / span).max(1e-6) as f32;
        (track, (x.min(track[0] + track[2] - w), w))
    }

    /// The vertical scrollbar, down the right of the lanes, while they don't all fit: its track and its thumb (y, height).
    pub fn vbar(&self, lanes: &[Lane]) -> Option<([f32; 4], (f32, f32))> {
        let total = content_height(lanes) - RULER_H;
        let seen = self.height - RULER_H;
        if total <= seen + 0.5 || seen <= 0.0 {
            return None;
        }
        let track = [self.width - SCROLLBAR, RULER_H, SCROLLBAR, (seen - SCROLLBAR).max(1.0)];
        let h = (seen / total * track[3]).max(MIN_THUMB).min(track[3]);
        let max = (total - seen).max(1.0);
        let y = track[1] + self.scroll_y / max * (track[3] - h);
        Some((track, (y, h)))
    }

    /// Zooms keeping the time under `x` where it is.
    pub fn zoom_at(&mut self, x: f32, factor: f32) {
        let t = self.t_of(x);
        self.pps = (self.pps * factor).clamp(MIN_PPS, MAX_PPS);
        self.scroll = (t - f64::from((x - HEADER_W) / self.pps)).max(0.0);
    }

    /// Zooms about the playhead when it's in view, else about the middle.
    pub fn zoom(&mut self, factor: f32, playhead: f64) {
        let x = self.x_of(playhead);
        let x = if x > HEADER_W && x < self.width { x } else { HEADER_W + (self.width - HEADER_W) / 2.0 };
        self.zoom_at(x, factor);
    }

    pub fn zoom_to_fit(&mut self, end: f64) {
        self.pps = (((self.width - HEADER_W - 20.0).max(50.0)) / end.max(0.5) as f32).clamp(MIN_PPS, MAX_PPS);
        self.scroll = 0.0;
    }

    /// The zoom slider's 0..1000 position (log-mapped from 1 to 2000 px/s).
    pub fn zoom_slider(&self) -> f64 {
        (f64::from(self.pps / MIN_PPS).ln() / f64::from(MAX_PPS / MIN_PPS).ln() * 1000.0).clamp(0.0, 1000.0)
    }

    pub fn set_zoom_slider(&mut self, v: f64, playhead: f64) {
        let pps = MIN_PPS * (MAX_PPS / MIN_PPS).powf((v / 1000.0) as f32);
        self.zoom(pps / self.pps, playhead);
    }

    /// While playing: when the playhead runs off the visible page, turn to the next one (10% lead).
    pub fn keep_in_view(&mut self, playhead: f64, forward: bool) {
        let visible = self.visible_secs();
        let lead = visible * 0.10;
        if forward && playhead > self.scroll + visible {
            self.scroll = (playhead - lead).max(0.0);
        } else if playhead < self.scroll {
            self.scroll = (playhead - visible + lead).max(0.0);
        }
    }

    pub fn taller(&mut self, step: f32) {
        let s = (self.scale * step).clamp(0.4, 2.0);
        // a stop at the usual height on the way through it (small trackpad steps still move off it)
        let crossed = (self.scale - 1.0) * (s - 1.0) < 0.0;
        self.scale = if crossed || (s - 1.0).abs() < 0.005 { 1.0 } else { s };
    }

    /// Scales lanes so every track fits the panel's height (tracks keep their heights relative to each other).
    pub fn fit_tracks(&mut self, doc: &Timeline, media: &[fig_timeline::MediaAsset]) {
        let (mut lo, mut hi) = (0.4f32, 2.0f32);
        let room = self.height;
        for _ in 0..24 {
            let mid = (lo + hi) / 2.0;
            if content_height(&lanes(doc, media, mid, &self.heights, &self.folds)) <= room { lo = mid } else { hi = mid }
        }
        self.scale = lo;
        self.scroll_y = 0.0;
        self.motion.to_y = None;
    }

    /// Starts the slide of clips a ripple edit moved: each is drawn from where it was and eases into place.
    pub fn slide_from(&mut self, before: &HashMap<String, f64>, doc: &Timeline) {
        let now = Instant::now();
        for clip in doc.tracks.iter().flat_map(|t| &t.clips) {
            if let Some(was) = before.get(&clip.id)
                && (was - clip.start_sec).abs() > 1e-6
            {
                self.slides.insert(clip.id.clone(), (was - clip.start_sec, now));
            }
        }
    }

    /// How far right of its start a clip is drawn while it slides (ease-out cubic over 220 ms).
    pub fn slide_offset(&self, clip_id: &str) -> f64 {
        let Some((from, at)) = self.slides.get(clip_id) else { return 0.0 };
        let t = (at.elapsed().as_secs_f64() / SLIDE_SECS).clamp(0.0, 1.0);
        from * (1.0 - t).powi(3)
    }

    /// Drops finished slides. True while any is still moving.
    pub fn tick_slides(&mut self) -> bool {
        self.slides.retain(|_, (_, at)| at.elapsed().as_secs_f64() < SLIDE_SECS);
        !self.slides.is_empty()
    }

    /// The content y of a canvas y (lanes scroll; the ruler doesn't).
    pub fn content_y(&self, y: f32) -> f32 {
        if y < RULER_H { y } else { y + self.scroll_y }
    }

    /// The track under a canvas y.
    pub fn track_at(&self, lanes: &[Lane], y: f32) -> Option<usize> {
        if y < RULER_H {
            return None;
        }
        let cy = self.content_y(y);
        lanes.iter().position(|l| cy >= l.top && cy < l.top + l.height)
    }
}

const SLIDE_SECS: f64 = 0.22;
/// The glide's time constant: a wheel notch is two-thirds of the way there after this long (done in about 0.25 s).
const GLIDE_TAU: f32 = 0.06;
/// How fast a fling slows (per second, exponential).
const FLING_FRICTION: f32 = 5.0;
/// The scrollbars' thinnest thumb.
const MIN_THUMB: f32 = 28.0;

/// Where the view is gliding to, and a pan coasting after it was let go.
pub struct Motion {
    pub to_scroll: Option<f64>,
    pub to_y: Option<f32>,
    /// A zoom gliding to this many pixels per second, about this x.
    pub to_pps: Option<(f32, f32)>,
    /// Coasting: points per second, sideways and down (content follows the pointer's direction).
    pub fling: Option<(f32, f32)>,
    last: Instant,
}

impl Default for Motion {
    fn default() -> Self {
        Motion { to_scroll: None, to_y: None, to_pps: None, fling: None, last: Instant::now() }
    }
}

impl Motion {
    pub fn moving(&self) -> bool {
        self.to_scroll.is_some() || self.to_y.is_some() || self.to_pps.is_some() || self.fling.is_some()
    }

    /// Starting to move: the first frame's step is measured from now, not from whenever it last moved.
    pub fn kick(&mut self) {
        if !self.moving() || self.last.elapsed() > Duration::from_millis(50) {
            self.last = Instant::now();
        }
    }
}

/// Every clip's start, to slide the ones an edit moves.
pub fn starts(doc: &Timeline) -> HashMap<String, f64> {
    doc.tracks.iter().flat_map(|t| &t.clips).map(|c| (c.id.clone(), c.start_sec)).collect()
}


/// The track's display name ("V1", "A2", or what it was called).
pub fn track_name(doc: &Timeline, track: &Track) -> String {
    fig_edit::track_label(doc, &track.id)
}
