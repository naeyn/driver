//! Trails: a session as an attention field. Every call moves a cursor to the file it reads or
//! edits (on a spiral around the center) or to one of the satellites of a station on the rim
//! (search, shell, checks, tools, agents; one satellite per kind of call, like `git status`),
//! leaving a fading trail. Clicking a place zooms in: a breakdown of its calls on the field and
//! only its calls in the log. The strip above says how the session is going (flowing, exploring,
//! drifting, looping, waiting on you), the timeline below shows its pace and seeks, and the log
//! on the right follows what the agent says; a call in it opens its input and output in place.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::f32::consts::PI;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
    text::TextView,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::assets::X;
use crate::core::*;
use crate::model::toolmd;
use crate::model::trail::*;
use crate::store::Store;

/// Golden angle: successive files spread evenly on the spiral.
const GOLDEN: f32 = PI * (3. - 2.236_068);
/// Seconds a trail point stays visible.
const TRAIL_SECS: f32 = 1.6;
const SPARK_SECS: f32 = 1.1;
const WAVE_SECS: f32 = 1.6;
const CAPTION_SECS: f32 = 6.;
/// More new events than this while following are fast-forwarded instead of played one by one.
const CATCH_UP: usize = 24;
/// Most log entries kept on screen (the transcript has everything).
const LOG_ENTRIES: usize = 240;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Pt {
    x: f32,
    y: f32,
}

impl Pt {
    fn lerp(self, o: Pt, t: f32) -> Pt {
        Pt { x: self.x + (o.x - self.x) * t, y: self.y + (o.y - self.y) * t }
    }
}

/// Colors by meaning; resolved against the theme when painting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hue {
    Read,
    Edit,
    Search,
    Shell,
    Check,
    Tools,
    Agent,
    Err,
    User,
    Ink,
}

struct Palette {
    read: Hsla,
    edit: Hsla,
    search: Hsla,
    shell: Hsla,
    check: Hsla,
    tools: Hsla,
    agent: Hsla,
    think: Hsla,
    err: Hsla,
    wait: Hsla,
    user: Hsla,
    ink: Hsla,
}

impl Palette {
    fn new(cx: &App) -> Self {
        let t = cx.theme();
        Palette {
            read: t.blue,
            // Orange between warning and danger, so edits read apart from waits.
            edit: Hsla { h: 0.075, ..t.warning },
            search: t.cyan,
            shell: t.muted_foreground,
            check: t.green,
            tools: t.primary,
            agent: t.magenta,
            think: Hsla { h: 0.72, s: 0.6, ..t.magenta },
            err: t.danger,
            wait: t.warning,
            user: t.cyan,
            ink: t.foreground,
        }
    }

    fn get(&self, h: Hue) -> Hsla {
        match h {
            Hue::Read => self.read,
            Hue::Edit => self.edit,
            Hue::Search => self.search,
            Hue::Shell => self.shell,
            Hue::Check => self.check,
            Hue::Tools => self.tools,
            Hue::Agent => self.agent,
            Hue::Err => self.err,
            Hue::User => self.user,
            Hue::Ink => self.ink,
        }
    }
}

fn station_hue(s: Station) -> Hue {
    match s {
        Station::Search => Hue::Search,
        Station::Shell => Hue::Shell,
        Station::Check => Hue::Check,
        Station::Tools => Hue::Tools,
        Station::Agent => Hue::Agent,
    }
}

fn station_pos(s: Station) -> Pt {
    let a = s.angle().to_radians();
    Pt { x: 0.94 * a.cos(), y: -0.94 * a.sin() }
}

fn file_pos(ix: usize, n: usize) -> Pt {
    let r = 0.2 + 0.52 * ((ix as f32 + 0.5) / n.max(10) as f32).sqrt();
    let a = ix as f32 * GOLDEN - PI / 2.;
    Pt { x: r * a.cos(), y: r * a.sin() }
}

/// Satellites inside a station: the first seven fan out around the inward direction, the next
/// eight on a second, deeper arc; later ones share the last place.
fn group_pos(st: Station, slot: usize) -> Pt {
    let a = st.angle().to_radians();
    let hub = station_pos(st);
    let (d, off) = if slot < 7 {
        let k = slot as f32;
        (0.11, if slot % 2 == 1 { -(k + 1.) / 2. } else { k / 2. })
    } else {
        let k = (slot - 7).min(7) as f32;
        (0.2, if (slot - 7) % 2 == 0 { -(k / 2. + 0.5) } else { (k - 1.) / 2. + 0.5 })
    };
    let dir = a + PI + off * 0.42;
    Pt { x: hub.x + d * dir.cos(), y: hub.y - d * dir.sin() }
}

/// Normalized field coordinates to pixels in the field's bounds (the rim is an ellipse).
#[derive(Clone, Copy)]
struct FieldMap {
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
}

impl FieldMap {
    fn new(b: Bounds<Pixels>) -> Self {
        let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
        FieldMap { cx: f32::from(b.origin.x) + w / 2., cy: f32::from(b.origin.y) + h / 2., rx: (w / 2. - 56.).max(40.), ry: (h / 2. - 34.).max(40.) }
    }

    fn map(&self, p: Pt) -> Point<Pixels> {
        point(px(self.cx + p.x * self.rx), px(self.cy + p.y * self.ry))
    }
}

fn ease(u: f32) -> f32 {
    if u < 0.5 { 4. * u * u * u } else { 1. - (-2. * u + 2.).powi(3) / 2. }
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    from: Pt,
    to: Pt,
    ctrl: Pt,
    start: f32,
    dur: f32,
    on: bool,
}

impl Cursor {
    fn pos(&self, now: f32) -> Pt {
        if self.dur <= 0. {
            return self.to;
        }
        let e = ease(((now - self.start) / self.dur).clamp(0., 1.));
        let a = self.from.lerp(self.ctrl, e);
        let b = self.ctrl.lerp(self.to, e);
        a.lerp(b, e)
    }

    fn moving(&self, now: f32) -> bool {
        now - self.start < self.dur
    }
}

struct Spark {
    at: Pt,
    born: f32,
    hue: Hue,
    big: bool,
    gain: f32,
}

struct Wave {
    born: f32,
    hue: Hue,
    gain: f32,
}

struct Caption {
    text: String,
    thinking: bool,
    born: f32,
}

/// Animation state: what the field shows of the items applied so far.
struct Anim {
    epoch: Instant,
    main: Cursor,
    sub: Cursor,
    trail: VecDeque<(Pt, f32, bool)>,
    sparks: Vec<Spark>,
    waves: Vec<Wave>,
    /// Last hit (time, strength) per place.
    heat: HashMap<Target, (f32, f32)>,
    touches: HashMap<Target, u32>,
    edited: HashSet<usize>,
    edges: HashMap<(Target, Target), u32>,
    last_key: Option<Target>,
    think: (f32, f32),
    caption: Option<Caption>,
    files: usize,
    /// Groups seen so far: their station and slot.
    groups: Vec<(Station, usize)>,
    bend: f32,
}

impl Anim {
    fn new(epoch: Instant) -> Self {
        Anim {
            epoch,
            main: Cursor::default(),
            sub: Cursor::default(),
            trail: VecDeque::new(),
            sparks: Vec::new(),
            waves: Vec::new(),
            heat: HashMap::new(),
            touches: HashMap::new(),
            edited: HashSet::new(),
            edges: HashMap::new(),
            last_key: None,
            think: (-100., 0.),
            caption: None,
            files: 0,
            groups: Vec::new(),
            bend: 1.,
        }
    }

    fn now(&self) -> f32 {
        self.epoch.elapsed().as_secs_f32()
    }

    fn pos(&self, t: Target) -> Pt {
        match t {
            Target::File(ix) => file_pos(ix, self.files),
            Target::Group(g) => self.groups.get(g).map(|(s, slot)| group_pos(*s, *slot)).unwrap_or_default(),
            Target::Station(s) => station_pos(s),
        }
    }

    fn hue(&self, t: Target) -> Hue {
        match t {
            Target::File(ix) if self.edited.contains(&ix) => Hue::Edit,
            Target::File(_) => Hue::Read,
            Target::Group(g) => self.groups.get(g).map(|(s, _)| station_hue(*s)).unwrap_or(Hue::Tools),
            Target::Station(s) => station_hue(s),
        }
    }

    /// Calls that landed in a station's groups.
    fn station_touches(&self, st: Station) -> u32 {
        self.groups.iter().enumerate().filter(|(_, (s, _))| *s == st).map(|(g, _)| self.touches.get(&Target::Group(g)).copied().unwrap_or(0)).sum()
    }

    fn move_to(&mut self, sub: bool, to: Pt, now: f32, speed: f32) {
        let bend = self.bend;
        self.bend = -self.bend;
        let c = if sub { &mut self.sub } else { &mut self.main };
        let from = if c.on { c.pos(now) } else { Pt::default() };
        let mid = from.lerp(to, 0.5);
        let pulled = Pt { x: mid.x * 0.65, y: mid.y * 0.65 };
        let (dx, dy) = (to.x - from.x, to.y - from.y);
        let len = (dx * dx + dy * dy).sqrt().max(1e-4);
        let k = 0.16 * len * bend / len;
        *c = Cursor {
            from,
            to,
            ctrl: Pt { x: pulled.x - dy * k, y: pulled.y + dx * k },
            start: now,
            dur: (110f32).max(420. / (1. + speed / 3.).sqrt()) / 1000.,
            on: true,
        };
    }

    /// Applies one item. `gain` is 1 for live and played items and smaller for items replayed by
    /// a seek (older ones leave less of a mark).
    fn apply(&mut self, log: &TrailLog, ix: usize, gain: f32, speed: f32) {
        let now = self.now();
        let item = &log.items[ix];
        match &item.kind {
            Kind::Call { target, edit, sub, .. } => {
                match target {
                    Target::File(f) => {
                        self.files = self.files.max(f + 1);
                        if *edit {
                            self.edited.insert(*f);
                        }
                    }
                    Target::Group(g) => {
                        while self.groups.len() <= *g {
                            let n = &log.groups[self.groups.len()];
                            self.groups.push((n.station, n.slot));
                        }
                    }
                    Target::Station(_) => {}
                }
                let p = self.pos(*target);
                self.move_to(*sub, p, now, speed);
                if !*sub {
                    if let Some(last) = self.last_key.filter(|l| l != target) {
                        let key = if format!("{last:?}") < format!("{target:?}") { (last, *target) } else { (*target, last) };
                        *self.edges.entry(key).or_default() += 1;
                    }
                    self.last_key = Some(*target);
                }
                *self.touches.entry(*target).or_default() += 1;
                self.heat.insert(*target, (now, gain));
                if gain > 0.05 {
                    self.sparks.push(Spark { at: p, born: now, hue: self.hue(*target), big: false, gain });
                }
            }
            Kind::Result { call, err: true } => {
                if let Kind::Call { target, .. } = &log.items[*call].kind {
                    if gain > 0.05 {
                        self.sparks.push(Spark { at: self.pos(*target), born: now, hue: Hue::Err, big: true, gain });
                    }
                }
            }
            Kind::Thinking { text, sub: false } => {
                self.think = (now, gain);
                if gain > 0.3 {
                    self.caption = Some(Caption { text: text.clone(), thinking: true, born: now });
                }
            }
            Kind::Reply { text, sub: false } if gain > 0.3 => {
                self.caption = Some(Caption { text: text.clone(), thinking: false, born: now });
            }
            Kind::User { .. } if gain > 0.05 => self.waves.push(Wave { born: now, hue: Hue::User, gain }),
            Kind::Changeset { .. } if gain > 0.05 => self.waves.push(Wave { born: now, hue: Hue::Ink, gain }),
            Kind::Check { passed } if gain > 0.05 => self.waves.push(Wave { born: now, hue: if *passed { Hue::Check } else { Hue::Err }, gain }),
            _ => {}
        }
    }

    /// Samples the cursors into the trail and drops what has faded. True while anything moves.
    fn advance(&mut self) -> bool {
        let now = self.now();
        for (c, sub) in [(self.main, false), (self.sub, true)] {
            if c.on && (c.moving(now) || self.trail.iter().rev().find(|p| p.2 == sub).is_none_or(|p| p.0 != c.pos(now))) {
                self.trail.push_back((c.pos(now), now, sub));
            }
        }
        while self.trail.front().is_some_and(|p| now - p.1 > TRAIL_SECS) {
            self.trail.pop_front();
        }
        self.sparks.retain(|s| now - s.born < SPARK_SECS * if s.big { 1.6 } else { 1. });
        self.waves.retain(|w| now - w.born < WAVE_SECS);
        let hot = self.heat.values().any(|(t, _)| now - t < 2.5) || now - self.think.0 < 3.;
        let captioned = self.caption.as_ref().is_some_and(|c| now - c.born < CAPTION_SECS);
        !self.trail.is_empty() || !self.sparks.is_empty() || !self.waves.is_empty() || hot || captioned || self.main.moving(now) || self.sub.moving(now)
    }
}

/// A log entry: an item, a run of calls shown as chips, or (zoomed in on a place) one call as
/// a row.
enum Entry {
    Item(usize),
    Calls(Vec<usize>),
    Row(usize),
}

/// Asks the session view to open an event in the transcript.
pub enum TrailsEvent {
    Reveal(i64),
}

impl EventEmitter<TrailsEvent> for TrailsView {}

pub struct TrailsView {
    store: Entity<Store>,
    session_id: SessionId,
    log: Entity<TrailLog>,
    anim: Anim,
    /// Items applied to the field (all at or before the playhead).
    applied: usize,
    /// Playhead, in ms since the session's first event.
    play_t: f64,
    /// Pinned to the newest event (live).
    follow: bool,
    playing: bool,
    speed: f32,
    skip_idle: bool,
    last_frame: Option<Instant>,
    /// Timeline bounds from the last paint, for seeking; and its span in session ms.
    timeline: Rc<Cell<Bounds<Pixels>>>,
    span: i64,
    scrubbing: bool,
    log_scroll: ScrollHandle,
    stick: bool,
    /// The newest text item, typed out from this moment.
    typing: Option<(usize, Instant)>,
    /// Field bounds from the last paint, for hovering and clicking places.
    field: Rc<Cell<Bounds<Pixels>>>,
    hover: Option<Target>,
    /// Zoomed in on a place (a station, one of its groups, a file): the breakdown shows on the
    /// field and the log lists only its calls.
    focus: Option<Target>,
    /// The call whose detail is open in the log.
    selected: Option<usize>,
    /// Text entries shown in full.
    expanded: HashSet<usize>,
    _tick: Task<()>,
    _subs: Vec<Subscription>,
}

impl TrailsView {
    pub fn new(store: Entity<Store>, session_id: SessionId, log: Entity<TrailLog>, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&log, |_, _, cx| cx.notify()), cx.observe(&store, |_, _, cx| cx.notify())];
        // Clocks (elapsed, calls per minute, the wait timer) move without events.
        let tick = cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(500)).await;
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                break;
            }
        });
        let mut this = Self {
            store,
            session_id,
            log,
            anim: Anim::new(Instant::now()),
            applied: 0,
            play_t: 0.,
            follow: true,
            playing: true,
            speed: 4.,
            skip_idle: true,
            last_frame: None,
            timeline: Rc::new(Cell::new(Bounds::default())),
            span: 1,
            scrubbing: false,
            log_scroll: ScrollHandle::new(),
            stick: true,
            typing: None,
            field: Rc::new(Cell::new(Bounds::default())),
            hover: None,
            focus: None,
            selected: None,
            expanded: HashSet::new(),
            _tick: tick,
            _subs: subs,
        };
        let end = this.log.read(cx).end_t();
        this.seek(end as f64, cx);
        this
    }

    fn effective_speed(&self) -> f32 {
        if self.follow { 1. } else { self.speed }
    }

    /// Rebuilds the field as of session time `t`: everything before it is applied at once, the
    /// recent past leaving the strongest marks.
    fn seek(&mut self, t: f64, cx: &App) {
        let log = self.log.read(cx);
        self.anim = Anim::new(self.anim.epoch);
        let n = log.count_at(t as i64);
        for ix in 0..n {
            let age = (t - log.items[ix].t as f64) as f32;
            self.anim.apply(log, ix, (-age / 1200.).exp(), 1.);
        }
        // The latest words stay readable after a jump.
        let now = self.anim.now();
        self.anim.caption = log.items[..n].iter().rev().find_map(|i| match &i.kind {
            Kind::Thinking { text, sub: false } => Some(Caption { text: text.clone(), thinking: true, born: now }),
            Kind::Reply { text, sub: false } => Some(Caption { text: text.clone(), thinking: false, born: now }),
            _ => None,
        });
        self.applied = n;
        self.play_t = t;
        self.typing = None;
        self.stick = true;
    }

    fn seek_to(&mut self, frac: f32, cx: &mut Context<Self>) {
        let frac = frac.clamp(0., 1.);
        let end = self.log.read(cx).end_t();
        let t = (frac as f64 * self.span as f64).min(end as f64);
        self.seek(t, cx);
        self.follow = frac > 0.995;
        self.playing = true;
        cx.notify();
    }

    fn seek_x(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let b = self.timeline.get();
        if b.size.width > px(0.) {
            self.seek_to(((x - b.origin.x) / b.size.width) as f32, cx);
        }
    }

    fn go_live(&mut self, cx: &mut Context<Self>) {
        let end = self.log.read(cx).end_t();
        self.seek(end as f64, cx);
        self.follow = true;
        self.playing = true;
        cx.notify();
    }

    /// Moves the playhead and applies what it passed. True while the field animates.
    fn step(&mut self, cx: &App) -> bool {
        let now = Instant::now();
        let dt = self.last_frame.map(|l| now.duration_since(l).min(Duration::from_millis(100))).unwrap_or_default();
        self.last_frame = Some(now);
        let log = self.log.read(cx);
        let end = log.end_t() as f64;
        if !self.follow && self.playing {
            self.play_t += dt.as_secs_f64() * 1000. * self.speed as f64;
            if self.skip_idle {
                // Long quiet stretches shrink to a moment.
                if let Some(next) = log.items.get(self.applied) {
                    let prev = self.applied.checked_sub(1).map(|i| log.items[i].t as f64).unwrap_or(0.);
                    let next = next.t as f64;
                    if next - prev > 6_000. && self.play_t - prev >= 1_500. && next - self.play_t > 1_500. {
                        self.play_t = next - 1_500.;
                    }
                }
            }
            if self.play_t >= end {
                self.follow = true;
            }
        }
        if self.follow {
            self.play_t = end;
        }
        let target = log.count_at(self.play_t as i64);
        if self.follow && target.saturating_sub(self.applied) > CATCH_UP {
            self.seek(self.play_t, cx);
        } else {
            let speed = self.effective_speed();
            let log = self.log.read(cx);
            for ix in self.applied..target {
                self.anim.apply(log, ix, 1., speed);
                if matches!(log.items[ix].kind, Kind::Thinking { .. } | Kind::Reply { .. } | Kind::User { .. }) {
                    self.typing = Some((ix, now));
                }
            }
            self.applied = self.applied.max(target);
        }
        let typing = self.typing.is_some_and(|(ix, since)| (self.chars_shown(since) as usize) < item_text(&self.log.read(cx).items[ix]).chars().count());
        self.anim.advance() || (!self.follow && self.playing) || typing || self.scrubbing
    }

    fn chars_shown(&self, since: Instant) -> f32 {
        since.elapsed().as_secs_f32() * 70. * self.effective_speed().powf(0.75)
    }

    // ---- rendering -----------------------------------------------------------------------------

    fn render_stats(&self, m: &Metrics, active: bool, cx: &App) -> Div {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let mono = theme.mono_font_family.clone();
        let cell = |label: &'static str, value: AnyElement| {
            v_flex().flex_none().gap_0p5().child(div().text_xs().text_color(muted).child(label)).child(div().text_sm().font_family(mono.clone()).child(value))
        };
        let txt = |s: String| div().child(s).into_any_element();
        let color = state_color_of(m.state, cx);
        h_flex()
            .flex_none()
            .px_5()
            .py_2()
            .gap_6()
            .border_b_1()
            .border_color(theme.border)
            .child(
                // Takes the slack and gives it up first: the hint truncates before anything overflows.
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(div().text_xs().text_color(muted).child(if active { "Now" } else { "At the playhead" }))
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_2()
                            .child(div().flex_none().child(pill(m.state.label(), color, cx)))
                            .child(div().min_w_0().truncate().text_xs().text_color(muted).child(m.state.hint())),
                    ),
            )
            .child(cell("Elapsed", txt(fmt_clock(m.elapsed))))
            .child(cell("Calls/min", txt(m.per_minute.to_string())))
            .child(cell("Read", txt(m.read.to_string())))
            .child(cell("Edited", txt(m.edited.to_string())))
            .child(cell(
                "Failed",
                div().when(m.failed > 0, |d| d.text_color(theme.danger)).child(m.failed.to_string()).into_any_element(),
            ))
            .child(cell(
                "Diff",
                match m.diff {
                    Some((a, d)) => plus_minus(a, d, cx).into_any_element(),
                    None => div().text_color(muted).child("–").into_any_element(),
                },
            ))
    }

    fn scene(&self, m: &Metrics, now_t: i64, cx: &App) -> Scene {
        let a = &self.anim;
        let now = a.now();
        let pal = Palette::new(cx);
        let log = self.log.read(cx);
        let mut s = Scene::default();
        let focus = self.focus;
        // Zoomed in: places outside the focus fade back.
        let lit = |t: Target| focus.is_none_or(|f| t == f || log.within(t, f));
        let touches = |t: Target| a.touches.get(&t).copied().unwrap_or(0);
        // Edge web: where attention moved between, by how often.
        let mut edges: Vec<_> = a.edges.iter().collect();
        edges.sort_by(|x, y| y.1.cmp(x.1));
        for ((p, q), n) in edges.into_iter().take(160) {
            let dim = if lit(*p) || lit(*q) { 1. } else { 0.3 };
            let (p, q) = (a.pos(*p), a.pos(*q));
            let mid = p.lerp(q, 0.5);
            s.edges.push((p, q, Pt { x: mid.x * 0.55, y: mid.y * 0.55 }, (0.05 + *n as f32 * 0.035).min(0.32) * dim));
        }
        let glow = |t: Target| a.heat.get(&t).map(|(at, g)| g * (-(now - at) / 1.2).exp()).unwrap_or(0.);
        // Files: size by how often they were touched, the most touched labeled.
        let mut ranked: Vec<(usize, u32)> = (0..a.files).map(|ix| (ix, touches(Target::File(ix)))).collect();
        for (ix, n) in &ranked {
            let t = Target::File(*ix);
            s.dots.push(Dot { at: a.pos(t), r: 2.2 + (*n as f32).sqrt().min(5.), color: pal.get(a.hue(t)), glow: glow(t), faded: !lit(t) });
        }
        ranked.sort_by(|x, y| y.1.cmp(&x.1));
        for (ix, _) in ranked.into_iter().take(8) {
            if let Some(f) = log.files.get(ix) {
                s.labels.push((a.pos(Target::File(ix)), f.name.clone().into(), 0., !lit(Target::File(ix))));
            }
        }
        // Satellites: each kind of call around its station, tied to it by a spoke.
        for (g, (st, _)) in a.groups.iter().enumerate() {
            let t = Target::Group(g);
            let n = touches(t);
            s.spokes.push((station_pos(*st), a.pos(t), lit(t)));
            s.dots.push(Dot { at: a.pos(t), r: 1.8 + (n as f32).sqrt().min(4.), color: pal.get(station_hue(*st)), glow: glow(t), faded: !lit(t) });
        }
        for st in Station::ALL {
            let mine: Vec<(usize, u32)> = {
                let mut v: Vec<(usize, u32)> = a.groups.iter().enumerate().filter(|(_, (s, _))| *s == st).map(|(g, _)| (g, touches(Target::Group(g)))).collect();
                v.sort_by(|x, y| y.1.cmp(&x.1));
                v
            };
            // The two busiest kinds are named; all of them when the station is in focus.
            let all = focus == Some(Target::Station(st));
            for (g, n) in mine.iter().take(if all { 15 } else { 2 }).filter(|(_, n)| all || *n >= 2) {
                let t = Target::Group(*g);
                if focus == Some(t) || self.hover == Some(t) {
                    continue;
                }
                let p = a.pos(t);
                // Labels point inward so they stay inside the field.
                let anchor = if p.x > 0.35 { 1. } else if p.x < -0.35 { 0. } else { 0.5 };
                s.labels.push((p, format!("{} {n}", log.groups[*g].name).into(), anchor, !lit(t)));
            }
            let heat = mine.iter().map(|(g, _)| glow(Target::Group(*g))).fold(0., f32::max);
            let total: u32 = a.station_touches(st);
            s.stations.push((station_pos(st), st.label(), pal.get(station_hue(st)), heat, total, !lit(Target::Station(st))));
        }
        // Marks: the place in focus, the one under the pointer and the selected call's.
        let selected = self.selected.and_then(|ix| match log.items.get(ix).map(|i| &i.kind) {
            Some(Kind::Call { target, .. }) => Some(*target),
            _ => None,
        });
        // A place the playhead has not reached yet has no spot on the field.
        let known = |t: &Target| match t {
            Target::File(f) => *f < a.files,
            Target::Group(g) => *g < a.groups.len(),
            Target::Station(_) => true,
        };
        for (t, strong) in [(focus, true), (selected, true), (self.hover, false)] {
            let Some(t) = t.filter(known) else { continue };
            let r = match t {
                Target::File(_) => 2.2 + (touches(t) as f32).sqrt().min(5.) + 4.,
                Target::Group(_) => 1.8 + (touches(t) as f32).sqrt().min(4.) + 4.,
                Target::Station(_) => 11.,
            };
            s.marks.push((a.pos(t), r, pal.ink.opacity(if strong { 0.9 } else { 0.5 })));
        }
        if let Some(t) = self.hover.or(focus.filter(|f| !matches!(f, Target::Station(_)))).filter(known) {
            let n = match t {
                Target::Station(st) => a.station_touches(st),
                _ => touches(t),
            };
            s.tip = Some((a.pos(t), format!("{} · {n} {}", log.place_name(t), if n == 1 { "call" } else { "calls" }).into()));
        }
        for (i, (p, t, sub)) in a.trail.iter().enumerate() {
            let Some((q, _, _)) = a.trail.iter().skip(i + 1).find(|x| x.2 == *sub) else { continue };
            let fade = (1. - (now - t) / TRAIL_SECS).max(0.);
            let color = if *sub { pal.agent } else { pal.ink };
            s.trail.push((*p, *q, fade * fade, color));
        }
        if a.main.on {
            s.cursors.push((a.main.pos(now), pal.ink));
        }
        if a.sub.on && (a.sub.moving(now) || now - a.sub.start < 3.) {
            s.cursors.push((a.sub.pos(now), pal.agent));
        }
        for sp in &a.sparks {
            let life = SPARK_SECS * if sp.big { 1.6 } else { 1. };
            let u = (now - sp.born) / life;
            let r = if sp.big { 6. + u * 46. } else { 3. + u * 18. };
            s.sparks.push((sp.at, r, (1. - u).powi(2) * sp.gain * if sp.big { 0.9 } else { 0.7 }, pal.get(sp.hue), if sp.big { 2. } else { 1.2 }));
        }
        for w in &a.waves {
            let u = (now - w.born) / WAVE_SECS;
            s.waves.push((0.08 + u * 1.0, (1. - u).powi(2) * 0.45 * w.gain, pal.get(w.hue)));
        }
        let thinking = if m.state == FlowState::Thinking { 0.35 } else { 0. };
        s.think = (a.think.1 * (-(now - a.think.0) / 1.5).exp()).max(thinking);
        s.think_color = pal.think;
        s.wait = m.waiting_since.map(|w| (now_t - w).max(0) as f32 / 1000.);
        s.wait_color = pal.wait;
        s.dim = if m.state == FlowState::Waiting { 0.35 } else if m.state == FlowState::Idle { 0.2 } else { 0. };
        s.bg = cx.theme().background;
        s.muted = cx.theme().muted_foreground;
        s.ink = pal.ink;
        s.font = font(cx.theme().font_family.clone());
        s.mono = font(cx.theme().mono_font_family.clone());
        s
    }

    fn timeline_data(&self, now_t: i64, width: usize, cx: &App) -> Timeline {
        let log = self.log.read(cx);
        let pal = Palette::new(cx);
        let span = self.span.max(1) as f32;
        let frac = |t: i64| t as f32 / span;
        let samples = (width / 3).clamp(40, 400);
        let vel = log.velocity(self.span, samples);
        let peak = vel.iter().copied().max().unwrap_or(0);
        let mut tl = Timeline { peak, vel, color: pal.read, ..Default::default() };
        let mut open: Option<i64> = None;
        for it in &log.items {
            match &it.kind {
                Kind::Waiting => {
                    open.get_or_insert(it.t);
                }
                Kind::Answered | Kind::TurnEnded { .. } => {
                    if let Some(w) = open.take() {
                        tl.spans.push((frac(w), frac(it.t)));
                    }
                }
                Kind::Result { err: true, .. } => tl.ticks.push((frac(it.t), pal.err, 0.35)),
                Kind::Changeset { .. } | Kind::Check { .. } => tl.ticks.push((frac(it.t), pal.ink.opacity(0.7), 1.)),
                Kind::User { .. } => tl.ticks.push((frac(it.t), pal.user, 1.)),
                _ => {}
            }
        }
        if let Some(w) = open {
            tl.spans.push((frac(w), frac(now_t.max(w))));
        }
        tl.wait = pal.wait;
        tl.head = if self.follow { frac(now_t.max(log.end_t())).min(1.) } else { frac(self.play_t as i64) };
        tl.ink = pal.ink;
        tl.border = cx.theme().border;
        tl
    }

    fn entries(&self, cx: &App) -> Vec<Entry> {
        let log = self.log.read(cx);
        let mut out: Vec<Entry> = Vec::new();
        let items = &log.items[..self.applied.min(log.items.len())];
        // Zoomed in: only that place's calls, one per row.
        if let Some(f) = self.focus {
            out.extend(items.iter().enumerate().filter(|(_, it)| matches!(&it.kind, Kind::Call { target, .. } if log.within(*target, f))).map(|(ix, _)| Entry::Row(ix)));
            let skip = out.len().saturating_sub(LOG_ENTRIES);
            out.drain(..skip);
            return out;
        }
        for (ix, it) in items.iter().enumerate() {
            match &it.kind {
                Kind::Call { .. } => match out.last_mut() {
                    Some(Entry::Calls(v)) => v.push(ix),
                    _ => out.push(Entry::Calls(vec![ix])),
                },
                Kind::Result { .. } => {}
                // Redacted thinking (and empty text blocks) would render as a blank row and split
                // the run of calls around it.
                Kind::Thinking { text, .. } | Kind::Reply { text, .. } if text.trim().is_empty() => {}
                _ => out.push(Entry::Item(ix)),
            }
        }
        let skip = out.len().saturating_sub(LOG_ENTRIES);
        out.drain(..skip);
        out
    }

    fn render_entry(&self, entry: &Entry, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let log = self.log.read(cx);
        let pal = Palette::new(cx);
        let typed = |ix: usize, text: &str| -> String {
            match self.typing {
                Some((t, since)) if t == ix => text.chars().take(self.chars_shown(since) as usize).collect(),
                _ => text.to_string(),
            }
        };
        // Under words cut at their height cap: says the rest is a click away.
        let more = || h_flex().pt_0p5().gap_1().text_xs().text_color(muted).child(Icon::new(X::ChevronDown).xsmall()).child("Show more");
        let sys = |icon: X, text: String, color: Hsla| {
            h_flex().gap_1p5().text_xs().text_color(color).child(Icon::new(icon).xsmall()).child(text).into_any_element()
        };
        match entry {
            Entry::Calls(calls) => {
                let failed_at = |ix: usize| match &log.items[ix].kind {
                    Kind::Call { result, .. } => result.is_some_and(|(t, err)| err && t as f64 <= self.play_t),
                    _ => false,
                };
                // Back-to-back calls that look the same (same tool, label, agent and outcome) share
                // one chip with a count.
                let same = |a: usize, b: usize| match (&log.items[a].kind, &log.items[b].kind) {
                    (Kind::Call { name: n1, label: l1, sub: s1, .. }, Kind::Call { name: n2, label: l2, sub: s2, .. }) => {
                        n1 == n2 && l1 == l2 && s1 == s2 && failed_at(a) == failed_at(b)
                    }
                    _ => false,
                };
                let mut runs: Vec<Vec<usize>> = Vec::new();
                for &ix in calls {
                    match runs.last_mut() {
                        Some(run) if same(run[0], ix) => run.push(ix),
                        _ => runs.push(vec![ix]),
                    }
                }
                // The open call's detail goes under the chips.
                let open = self.selected.and_then(|s| runs.iter().find(|r| r.contains(&s)).map(|r| (s, r.clone())));
                let chips = h_flex().flex_wrap().gap_1().children(runs.into_iter().filter_map(|run| {
                    let ix = run[0];
                    let count = run.len();
                    let Kind::Call { name, label, target, sub, .. } = &log.items[ix].kind else { return None };
                    let failed = failed_at(ix);
                    let hue = self.target_color(*target, &pal);
                    let on = self.selected.is_some_and(|s| run.contains(&s));
                    Some(
                        h_flex()
                            .id(("trail-call", ix))
                            .flex_none()
                            .cursor_pointer()
                            .hover(|d| d.border_color(theme.muted_foreground.opacity(0.6)))
                            .on_click(cx.listener(move |this, _, _, cx| this.select(if on { None } else { Some(ix) }, cx)))
                            .max_w(px(300.))
                            .h(px(20.))
                            .px_1p5()
                            .gap_1()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if on { theme.foreground.opacity(0.7) } else if failed { theme.danger.opacity(0.6) } else { theme.border })
                            .bg(if failed { theme.danger.opacity(0.08) } else { theme.secondary })
                            .text_xs()
                            .child(dot(if *sub { pal.agent } else { hue }).size(px(6.)))
                            .child(div().flex_none().child(name.clone()))
                            .when(!label.is_empty(), |d| d.child(div().min_w_0().truncate().font_family(theme.mono_font_family.clone()).text_color(muted).child(label.clone())))
                            .when(failed, |d| d.child(div().flex_none().text_color(theme.danger).child("failed")))
                            .when(count > 1, |d| d.child(div().flex_none().text_color(muted).child(format!("×{count}")))),
                    )
                }));
                v_flex().gap_1p5().child(chips).children(open.map(|(s, run)| self.render_detail(s, &run, cx))).into_any_element()
            }
            Entry::Row(ix) => {
                let ix = *ix;
                let it = &log.items[ix];
                let Kind::Call { name, input, target, sub, result, .. } = &it.kind else { return div().into_any_element() };
                let done = result.filter(|(t, _)| *t as f64 <= self.play_t);
                let on = self.selected == Some(ix);
                let row = h_flex()
                    .id(("trail-row", ix))
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .px_1p5()
                    .py_0p5()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .when(on, |d| d.bg(theme.secondary))
                    .hover(|d| d.bg(theme.list_hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.select(if on { None } else { Some(ix) }, cx)))
                    .text_xs()
                    .child(div().flex_none().w(px(44.)).font_family(theme.mono_font_family.clone()).text_color(muted).child(fmt_clock(it.t)))
                    .child(dot(if *sub { pal.agent } else { self.target_color(*target, &pal) }).size(px(6.)))
                    .child(div().flex_1().min_w_0().truncate().font_family(theme.mono_font_family.clone()).child(call_line(name, input)))
                    .child(match done {
                        Some((_, true)) => div().flex_none().text_color(theme.danger).child("failed"),
                        Some((t, false)) => div().flex_none().text_color(muted).child(fmt_dur(t - it.t)),
                        None => div().flex_none().text_color(muted).child("…"),
                    });
                v_flex().gap_1().child(row).when(on, |d| d.child(self.render_detail(ix, &[ix], cx))).into_any_element()
            }
            Entry::Item(ix) => {
                let it = &log.items[*ix];
                let full = self.expanded.contains(ix);
                match &it.kind {
                    Kind::User { text, origin } => v_flex()
                        .gap_1()
                        .px_3()
                        .py_2()
                        .rounded(theme.radius_lg)
                        .bg(theme.secondary)
                        .border_1()
                        .border_color(theme.border)
                        .child(h_flex().gap_1p5().text_xs().text_color(muted).child(dot(pal.user).size(px(6.))).child(origin.label()))
                        .child(div().min_w_0().when(!full, |d| d.max_h(px(220.))).overflow_hidden().text_sm().child(TextView::markdown(("trail-user", *ix), typed(*ix, text))))
                        .when(!full && clipped(text, 43, 10), |d| d.child(more()))
                        .into_any_element(),
                    Kind::Thinking { text, sub } => h_flex()
                        .items_start()
                        .gap_2()
                        .text_xs()
                        .italic()
                        .text_color(muted)
                        .child(Icon::new(X::Brain).xsmall().text_color(if *sub { pal.agent } else { pal.think }))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().min_w_0().when(!full, |d| d.max_h(px(160.))).overflow_hidden().child(TextView::markdown(("trail-think", *ix), typed(*ix, text))))
                                .when(!full && clipped(text, 50, 9), |d| d.child(more())),
                        )
                        .into_any_element(),
                    Kind::Reply { text, sub } => v_flex()
                        .min_w_0()
                        .child(
                            div()
                                .min_w_0()
                                .when(!full, |d| d.max_h(px(320.)))
                                .overflow_hidden()
                                .text_sm()
                                .when(*sub, |d| d.pl_3().border_l_2().border_color(pal.agent.opacity(0.5)).text_color(muted))
                                .child(TextView::markdown(("trail-reply", *ix), typed(*ix, text))),
                        )
                        .when(!full && clipped(text, 46, 15), |d| d.child(more()))
                        .into_any_element(),
                    Kind::TurnEnded { completed, output_tokens } => h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(muted)
                        .child(div().flex_1().h(px(1.)).bg(theme.border))
                        .child(if *completed { format!("Turn done · {} tokens out", fmt_tokens(*output_tokens)) } else { "Turn cut short".into() })
                        .into_any_element(),
                    Kind::Waiting => sys(X::ShieldAlert, "Waiting on you".into(), warn_text(cx)),
                    Kind::Answered => {
                        let asked = log.items[..*ix].iter().rev().find(|i| matches!(i.kind, Kind::Waiting)).map(|i| it.t - i.t);
                        sys(X::CornerDownLeft, asked.map(|ms| format!("Answered after {}", fmt_clock(ms))).unwrap_or("Answered".into()), muted)
                    }
                    Kind::Changeset { additions, deletions } => sys(X::FileDiff, format!("Changeset updated  +{additions} −{deletions}"), muted),
                    Kind::Check { passed } => sys(X::ListChecks, if *passed { "Checks passed".into() } else { "Checks failed".into() }, if *passed { theme.green } else { theme.danger }),
                    Kind::Task { started, background } => sys(
                        X::Workflow,
                        match (background, started) {
                            (true, true) => "Background task started",
                            (true, false) => "Background task finished",
                            (false, true) => "Subagent started",
                            (false, false) => "Subagent finished",
                        }
                        .into(),
                        muted,
                    ),
                    Kind::Error => sys(X::TriangleAlert, "Error".into(), theme.danger),
                    Kind::Call { .. } | Kind::Result { .. } => div().into_any_element(),
                }
            }
        }
    }

    fn target_color(&self, t: Target, pal: &Palette) -> Hsla {
        match t {
            Target::File(f) if self.anim.edited.contains(&f) => pal.edit,
            Target::File(_) => pal.read,
            Target::Group(g) => self.anim.groups.get(g).map(|(s, _)| pal.get(station_hue(*s))).unwrap_or(pal.get(Hue::Tools)),
            Target::Station(s) => pal.get(station_hue(s)),
        }
    }

    /// Opens a call's detail in the log (and stops the log following so it stays put).
    fn select(&mut self, ix: Option<usize>, cx: &mut Context<Self>) {
        self.selected = ix;
        if ix.is_some() {
            self.stick = false;
        }
        cx.notify();
    }

    fn set_focus(&mut self, t: Option<Target>, cx: &mut Context<Self>) {
        self.focus = t;
        self.selected = None;
        self.stick = true;
        cx.notify();
    }

    /// The place on the field under `p`: the nearest dot within reach.
    fn place_at(&self, p: Point<Pixels>) -> Option<Target> {
        let b = self.field.get();
        if b.size.width <= px(0.) {
            return None;
        }
        let fm = FieldMap::new(b);
        let a = &self.anim;
        let touches = |t: Target| a.touches.get(&t).copied().unwrap_or(0) as f32;
        let places = (0..a.files)
            .map(|f| (Target::File(f), 2.2 + touches(Target::File(f)).sqrt().min(5.)))
            .chain((0..a.groups.len()).map(|g| (Target::Group(g), 1.8 + touches(Target::Group(g)).sqrt().min(4.))))
            .chain(Station::ALL.into_iter().map(|s| (Target::Station(s), 7.)));
        places
            .filter_map(|(t, r)| {
                let q = fm.map(a.pos(t));
                let d = f32::from(q.x - p.x).hypot(f32::from(q.y - p.y));
                (d <= r + 6.).then_some((t, d - r))
            })
            .min_by(|x, y| x.1.total_cmp(&y.1))
            .map(|(t, _)| t)
    }

    /// A call opened in the log: what went in and what came out, rendered as markdown. `run` is
    /// the run of look-alike calls it belongs to, stepped through with ‹ ›.
    fn render_detail(&self, ix: usize, run: &[usize], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let log = self.log.read(cx);
        let it = &log.items[ix];
        let Kind::Call { name, input, target, result, output, .. } = &it.kind else { return div().into_any_element() };
        let seq = it.seq;
        let target = *target;
        let done = result.filter(|(t, _)| *t as f64 <= self.play_t);
        let workspace = self.store.read(cx).session(&self.session_id).map(|s| s.workspace.clone()).unwrap_or_default();
        let rel = |p: &str| relative_to_workspace(p, &workspace);
        let pos = run.iter().position(|&i| i == ix).unwrap_or(0);
        let (prev, next) = (pos.checked_sub(1).map(|p| run[p]), run.get(pos + 1).copied());
        let (status, status_color) = match done {
            Some((_, true)) => ("failed".to_string(), theme.danger),
            Some((t, false)) => (format!("took {}", fmt_dur(t - it.t)), muted),
            None => ("running…".to_string(), muted),
        };
        let mono = theme.mono_font_family.clone();
        let zoomed = self.focus.is_some_and(|f| log.within(target, f));
        v_flex()
            .id(("trail-detail", ix))
            .w_full()
            .min_w_0()
            .gap_2()
            .p_2()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            // Selecting text in it should not toggle anything behind it.
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child(name.clone()))
                    .child(
                        div()
                            .id(("trail-detail-place", ix))
                            .min_w_0()
                            .truncate()
                            .font_family(mono.clone())
                            .text_color(muted)
                            .when(!zoomed, |d| {
                                d.cursor_pointer()
                                    .hover(|d| d.text_color(theme.foreground))
                                    .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new("Zoom in on this place").build(window, cx))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_focus(Some(target), cx);
                                        this.selected = Some(ix);
                                    }))
                            })
                            .child(log.place_name(target)),
                    )
                    .child(div().flex_1())
                    .child(div().flex_none().font_family(mono.clone()).text_color(muted).child(format!("at {}", fmt_clock(it.t))))
                    .child(div().flex_none().text_color(status_color).child(status))
                    .child(Button::new(("trail-detail-close", ix)).xsmall().ghost().icon(IconName::Close).on_click(cx.listener(|this, _, _, cx| this.select(None, cx)))),
            )
            .child(tool_md(("trail-in", ix), toolmd::input_markdown(name, input, &rel), false, cx))
            .child(match done {
                Some((_, err)) => v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(muted).child("Output"))
                    .child(tool_md(("trail-out", ix), toolmd::result_markdown(name, input, output.as_deref().unwrap_or("")), err, cx)),
                None => v_flex().child(div().text_xs().italic().text_color(muted).child("Still running at the playhead")),
            })
            .child(
                h_flex()
                    .gap_1()
                    .text_xs()
                    .when(run.len() > 1, |d| {
                        d.child(Button::new(("trail-prev", ix)).xsmall().ghost().icon(IconName::ChevronLeft).disabled(prev.is_none()).on_click(cx.listener(move |this, _, _, cx| this.select(prev, cx))))
                            .child(div().text_color(muted).child(format!("{} of {}", pos + 1, run.len())))
                            .child(Button::new(("trail-next", ix)).xsmall().ghost().icon(IconName::ChevronRight).disabled(next.is_none()).on_click(cx.listener(move |this, _, _, cx| this.select(next, cx))))
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new(("trail-reveal", ix))
                            .xsmall()
                            .ghost()
                            .icon(X::SquareArrowOutUpRight)
                            .label("Open in Transcript")
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(TrailsEvent::Reveal(seq)))),
                    ),
            )
            .into_any_element()
    }

    /// Zoomed in: the breakdown of the place in focus, over the field's corner. A station lists
    /// its kinds of call; a kind or a file lists what its calls did.
    fn render_focus_panel(&self, focus: Target, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let pal = Palette::new(cx);
        let log = self.log.read(cx);
        let items = &log.items[..self.applied.min(log.items.len())];
        let failed = |r: &Option<(i64, bool)>| r.is_some_and(|(t, e)| e && t as f64 <= self.play_t);
        // (key, label, calls, failures, color)
        let mut rows: Vec<(Option<Target>, String, u32, u32, Hsla)> = Vec::new();
        let mut total = 0u32;
        let mut fails = 0u32;
        match focus {
            Target::Station(st) => {
                for (g, node) in log.groups.iter().enumerate().filter(|(_, n)| n.station == st) {
                    let (mut n, mut f) = (0, 0);
                    for it in items {
                        match &it.kind {
                            Kind::Call { target: Target::Group(x), result, .. } if *x == g => {
                                n += 1;
                                f += failed(result) as u32;
                            }
                            _ => {}
                        }
                    }
                    if n > 0 {
                        rows.push((Some(Target::Group(g)), node.name.clone(), n, f, pal.get(station_hue(st))));
                    }
                }
            }
            _ => {
                let mut ix: HashMap<String, usize> = HashMap::new();
                for it in items {
                    let Kind::Call { name, input, target, result, .. } = &it.kind else { continue };
                    if *target == focus {
                        let line = call_line(name, input);
                        let k = *ix.entry(line.clone()).or_insert_with(|| {
                            rows.push((None, line, 0, 0, self.target_color(*target, &pal)));
                            rows.len() - 1
                        });
                        rows[k].2 += 1;
                        rows[k].3 += failed(result) as u32;
                    }
                }
            }
        }
        for r in &rows {
            total += r.2;
            fails += r.3;
        }
        rows.sort_by(|a, b| b.2.cmp(&a.2));
        let shown = 14;
        let more = rows.len().saturating_sub(shown);
        let max = rows.first().map(|r| r.2).unwrap_or(1).max(1) as f32;
        let up = match focus {
            Target::Group(g) => log.groups.get(g).map(|n| n.station),
            _ => None,
        };
        let title = match focus {
            Target::Station(st) => st.label().to_string(),
            _ => log.place_name(focus),
        };
        v_flex()
            .id("trails-focus")
            .occlude()
            .absolute()
            .top_3()
            .left_3()
            .w(px(280.))
            .max_h(px(360.))
            .p_2()
            .gap_1()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background.opacity(0.94))
            .shadow_md()
            .text_xs()
            .child(
                h_flex()
                    .gap_1p5()
                    .when_some(up, |d, st| {
                        d.child(
                            Button::new("trails-focus-up")
                                .xsmall()
                                .ghost()
                                .icon(IconName::ChevronLeft)
                                .tooltip(format!("Back to {}", st.label()))
                                .on_click(cx.listener(move |this, _, _, cx| this.set_focus(Some(Target::Station(st)), cx))),
                        )
                    })
                    .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).when(!matches!(focus, Target::Station(_)), |d| d.font_family(theme.mono_font_family.clone())).child(title))
                    .child(div().flex_none().text_color(muted).child(format!("{total} {}", if total == 1 { "call" } else { "calls" })))
                    .when(fails > 0, |d| d.child(div().flex_none().text_color(theme.danger).child(format!("{fails} failed"))))
                    .child(div().flex_1())
                    .child(Button::new("trails-focus-close").xsmall().ghost().icon(IconName::Close).tooltip("Zoom out").on_click(cx.listener(|this, _, _, cx| this.set_focus(None, cx)))),
            )
            .child(
                v_flex().id("trails-focus-rows").min_h_0().overflow_y_scroll().gap_0p5().children(rows.into_iter().take(shown).enumerate().map(|(i, (key, label, n, f, color))| {
                    h_flex()
                        .id(("trails-focus-row", i))
                        .gap_2()
                        .px_1()
                        .py_0p5()
                        .rounded(theme.radius)
                        .when_some(key, |d, t| d.cursor_pointer().hover(|d| d.bg(theme.list_hover)).on_click(cx.listener(move |this, _, _, cx| this.set_focus(Some(t), cx))))
                        .child(
                            // A bar under the label says how it compares to the busiest.
                            div()
                                .relative()
                                .flex_1()
                                .min_w_0()
                                .child(div().absolute().top_0().bottom_0().left_0().w(relative(n as f32 / max)).rounded(px(2.)).bg(color.opacity(0.16)))
                                .child(div().relative().px_1().truncate().font_family(theme.mono_font_family.clone()).child(label)),
                        )
                        .when(f > 0, |d| d.child(div().flex_none().text_color(theme.danger).child(format!("{f}✕"))))
                        .child(div().flex_none().w(px(28.)).text_right().text_color(muted).child(n.to_string()))
                })),
            )
            .when(more > 0, |d| d.child(div().px_1().text_color(muted).child(format!("+{more} more"))))
            .into_any_element()
    }

    fn render_controls(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let speed_button = |id: &'static str, v: f32, cx: &mut Context<Self>| {
            Button::new(id).xsmall().ghost().label(format!("{v}×")).selected(!self.follow && self.speed == v).on_click(cx.listener(move |this, _, _, cx| {
                this.speed = v;
                cx.notify();
            }))
        };
        let end = self.log.read(cx).end_t();
        h_flex()
            .flex_none()
            .gap_1()
            .text_xs()
            .child(if self.follow {
                Button::new("trails-replay")
                    .xsmall()
                    .ghost()
                    .icon(X::RotateCcw)
                    .label("Replay")
                    .tooltip("Play the session from the start")
                    .on_click(cx.listener(|this, _, _, cx| this.seek_to(0., cx)))
            } else {
                Button::new("trails-play")
                    .xsmall()
                    .ghost()
                    .icon(if self.playing { X::CirclePause } else { X::CirclePlay })
                    .label(if self.playing { "Pause" } else { "Play" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.playing = !this.playing;
                        cx.notify();
                    }))
            })
            .child(speed_button("speed-1", 1., cx))
            .child(speed_button("speed-4", 4., cx))
            .child(speed_button("speed-16", 16., cx))
            .child(
                Button::new("trails-skip")
                    .xsmall()
                    .ghost()
                    .label("Skip idle")
                    .selected(self.skip_idle)
                    .tooltip("Shorten quiet stretches when replaying")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.skip_idle = !this.skip_idle;
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(div().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(format!(
                "{} / {}",
                fmt_clock(self.play_t as i64),
                fmt_clock(end)
            )))
            .child(
                Button::new("trails-live")
                    .xsmall()
                    .ghost()
                    .child(dot(if self.follow { theme.green } else { theme.muted_foreground }).size(px(6.)))
                    .label("Live")
                    .selected(self.follow)
                    .on_click(cx.listener(|this, _, _, cx| this.go_live(cx))),
            )
    }
}

impl Render for TrailsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let animating = self.step(cx);
        if animating {
            window.request_animation_frame();
        }
        let session = self.store.read(cx).session(&self.session_id).cloned();
        let active = session.as_ref().is_some_and(|s| s.state.is_active());
        let finished = session.as_ref().is_some_and(|s| s.state.is_final());
        let log = self.log.read(cx);
        let Some(start) = log.start_ms() else {
            return empty_state(X::Activity, "No activity yet", "The field fills as the agent reads, edits and runs things.", cx).into_any_element();
        };
        let wall_t = now_ms() - start;
        let end = log.end_t();
        // The clock runs on while the session works or waits; otherwise it stops at the last event.
        let now_t = if self.follow { if active { wall_t.max(end) } else { end } } else { self.play_t as i64 };
        self.span = if active { wall_t.max(end) } else { end }.max(1);
        let m = log.metrics(self.applied, now_t);
        let theme = cx.theme().clone();
        let scene = self.scene(&m, now_t, cx);
        let width = f32::from(self.timeline.get().size.width) as usize;
        let tl = self.timeline_data(now_t, width.max(300), cx);
        let peak = tl.peak;

        // Caption: the latest thought or reply, fading out.
        let now = self.anim.now();
        let caption = self.anim.caption.as_ref().filter(|c| now - c.born < CAPTION_SECS).map(|c| {
            let fade = (1. - ((now - c.born) - (CAPTION_SECS - 1.5)).max(0.) / 1.5).clamp(0., 1.);
            let text: String = plain_text(c.text.split("\n\n").next().unwrap_or("")).chars().take(240).collect();
            div()
                .absolute()
                .bottom_4()
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .px_6()
                .child(
                    div()
                        .max_w(px(620.))
                        .px_3()
                        .py_1p5()
                        .rounded(theme.radius_lg)
                        .bg(theme.background.opacity(0.75 * fade))
                        .text_sm()
                        .line_clamp(2)
                        .text_color(if c.thinking { theme.muted_foreground.opacity(fade) } else { theme.foreground.opacity(fade) })
                        .when(c.thinking, |d| d.italic())
                        .child(text),
                )
        });
        let banner = match m.state {
            FlowState::Waiting => Some(
                h_flex()
                    .gap_2()
                    .px_3()
                    .h(px(26.))
                    .rounded(px(13.))
                    .border_1()
                    .border_color(theme.warning.opacity(0.6))
                    .bg(theme.warning.opacity(0.12))
                    .text_xs()
                    .child(Icon::new(X::ShieldAlert).xsmall().text_color(warn_text(cx)))
                    .child(format!("Waiting on you · {}", fmt_clock(m.waiting_since.map(|w| now_t - w).unwrap_or(0)))),
            ),
            FlowState::Idle => Some(
                h_flex()
                    .gap_2()
                    .px_3()
                    .h(px(26.))
                    .rounded(px(13.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background.opacity(0.8))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if finished { "Session ended" } else if self.follow { "Idle · waiting for a message" } else { "Idle" }),
            ),
            _ => None,
        };

        let field_bounds = self.field.clone();
        let panel = self.focus.map(|f| self.render_focus_panel(f, cx));
        let field = div()
            .relative()
            .flex_1()
            .min_h(px(240.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .overflow_hidden()
            .child(
                // Hover names a place; a click zooms in on it, or out when it is the one in focus
                // or nothing is there.
                div()
                    .id("trails-field")
                    .size_full()
                    .when(self.hover.is_some(), |d| d.cursor_pointer())
                    .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                        let at = this.place_at(e.position);
                        if at != this.hover {
                            this.hover = at;
                            cx.notify();
                        }
                    }))
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        if !*hovered && this.hover.is_some() {
                            this.hover = None;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(|this, e: &ClickEvent, _, cx| {
                        let at = this.place_at(e.position());
                        this.set_focus(if at == this.focus { None } else { at }, cx);
                    }))
                    .child(canvas(move |bounds, _, _| field_bounds.set(bounds), move |bounds, _, window, cx| scene.paint(bounds, window, cx)).size_full()),
            )
            .children(banner.map(|b| div().absolute().top_3().left_0().right_0().flex().justify_center().child(b)))
            .children(caption)
            .children(panel);

        let tl_bounds = self.timeline.clone();
        let timeline = div()
            .id("trails-timeline")
            .relative()
            .flex_none()
            .h(px(64.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .overflow_hidden()
            .cursor_pointer()
            .child(
                canvas(
                    move |bounds, _, _| tl_bounds.set(bounds),
                    move |bounds, _, window, cx| tl.paint(bounds, window, cx),
                )
                .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .top_1()
                    .left_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("velocity · peak {peak} calls/min")),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, cx| {
                    this.scrubbing = true;
                    this.seek_x(e.position.x, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                if this.scrubbing && e.dragging() {
                    this.seek_x(e.position.x, cx);
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.scrubbing = false;
                cx.notify();
            }))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, _| this.scrubbing = false));

        // Log: follows the newest entry unless scrolled up.
        let entries = self.entries(cx);
        if self.stick {
            self.log_scroll.scroll_to_bottom();
        } else {
            // Scrolled back down by hand: follow again.
            let off = -f32::from(self.log_scroll.offset().y);
            let max = f32::from(self.log_scroll.max_offset().y);
            self.stick = max > 0. && off >= max - 4.;
        }
        // Calls open their detail in place; words unfold to full length; the rest opens its event
        // in the transcript.
        let rows: Vec<AnyElement> = entries
            .iter()
            .map(|e| {
                let el = self.render_entry(e, cx);
                // Rows never shrink: in this scrolling column a row that clips its overflow
                // would otherwise be squeezed to fit, cutting text and overlapping rows.
                let Entry::Item(ix) = e else { return div().flex_none().w_full().min_w_0().child(el).into_any_element() };
                let ix = *ix;
                let it = &self.log.read(cx).items[ix];
                let seq = it.seq;
                let words = matches!(it.kind, Kind::User { .. } | Kind::Thinking { .. } | Kind::Reply { .. });
                div()
                    .id(("trail-item", ix))
                    .flex_none()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .cursor_pointer()
                    .rounded(theme.radius)
                    .hover(|d| d.bg(theme.list_hover))
                    .when(!words, |d| d.tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new("Open in Transcript").build(window, cx)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if words {
                            if !this.expanded.remove(&ix) {
                                this.expanded.insert(ix);
                            }
                            this.stick = false;
                            cx.notify();
                        } else {
                            cx.emit(TrailsEvent::Reveal(seq));
                        }
                    }))
                    .child(el)
                    .into_any_element()
            })
            .collect();
        let zoom = self.focus.map(|f| self.log.read(cx).place_name(f));
        let log_col = v_flex()
            .relative()
            .w(px(380.))
            .flex_none()
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .flex_none()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .child(section_label(
                        match (zoom.is_some(), self.follow) {
                            (true, _) => "CALLS AT",
                            (false, true) => "LIVE LOG",
                            (false, false) => "LOG AT THE PLAYHEAD",
                        },
                        cx,
                    ))
                    .children(zoom.map(|z| div().min_w_0().truncate().text_xs().font_family(theme.mono_font_family.clone()).child(z)))
                    .child(div().flex_1())
                    .child(if self.focus.is_some() {
                        Button::new("trails-unzoom").xsmall().ghost().label("Show all").on_click(cx.listener(|this, _, _, cx| this.set_focus(None, cx))).into_any_element()
                    } else {
                        div().text_xs().text_color(theme.muted_foreground).child("Click a call for its detail").into_any_element()
                    }),
            )
            .when(self.focus.is_some() && entries.is_empty(), |d| {
                d.child(div().px_4().text_xs().text_color(theme.muted_foreground).child("No calls here yet at the playhead."))
            })
            .child(
                v_flex()
                    .id("trails-log")
                    .flex_1()
                    .min_h_0()
                    .px_4()
                    .pb_4()
                    .gap_2p5()
                    .overflow_x_hidden()
                    .overflow_y_scroll()
                    .track_scroll(&self.log_scroll)
                    .on_scroll(cx.listener(|this, e: &ScrollEvent, _, cx| {
                        if e.delta.pixel_delta(px(16.)).y > px(0.) && this.stick {
                            this.stick = false;
                            cx.notify();
                        }
                    }))
                    .children(rows),
            )
            .when(!self.stick, |d| {
                d.child(
                    div().absolute().bottom_3().left_0().right_0().flex().justify_center().child(
                        // Outline buttons are see-through; back it so the log does not show through.
                        div().rounded(theme.radius).bg(theme.background).shadow_md().child(
                            Button::new("trails-latest")
                                .xsmall()
                                .outline()
                                .icon(X::CircleArrowDown)
                                .label("Jump to latest")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.stick = true;
                                    this.log_scroll.scroll_to_bottom();
                                    cx.notify();
                                })),
                        ),
                    ),
                )
            });

        v_flex()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .child(self.render_stats(&m, active && self.follow, cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(v_flex().flex_1().min_w_0().h_full().p_4().gap_2().child(field).child(timeline).child(self.render_controls(cx)))
                    .child(log_col),
            )
            .into_any_element()
    }
}

fn state_color_of(s: FlowState, cx: &App) -> Hsla {
    let t = cx.theme();
    match s {
        FlowState::Flowing => t.green,
        FlowState::Exploring => t.cyan,
        FlowState::Thinking => Hsla { h: 0.72, s: 0.6, ..t.magenta },
        FlowState::Drifting => t.warning,
        FlowState::Looping => t.danger,
        FlowState::Waiting => t.warning,
        FlowState::Idle => t.muted_foreground,
    }
}

/// Markdown reduced to its words, for the caption over the field.
fn plain_text(md: &str) -> String {
    let mut out = String::new();
    for line in md.lines() {
        let mut l = line.trim_start().trim_start_matches(['#', '>']).trim_start();
        for bullet in ["- ", "* ", "+ "] {
            l = l.strip_prefix(bullet).unwrap_or(l);
        }
        if l.starts_with("```") {
            continue;
        }
        if !out.is_empty() && !l.is_empty() {
            out.push(' ');
        }
        // [text](url) -> text
        let mut rest = l;
        while let Some(open) = rest.find('[') {
            let Some(close) = rest[open..].find("](").map(|c| open + c) else { break };
            let Some(end) = rest[close..].find(')').map(|e| close + e) else { break };
            out.push_str(&rest[..open]);
            out.push_str(&rest[open + 1..close]);
            rest = &rest[end + 1..];
        }
        out.push_str(rest);
    }
    out.replace("**", "").replace("__", "").replace('`', "")
}

fn item_text(i: &Item) -> &str {
    match &i.kind {
        Kind::User { text, .. } | Kind::Thinking { text, .. } | Kind::Reply { text, .. } => text,
        _ => "",
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `m:ss`, or `h:mm:ss` from an hour.
fn fmt_clock(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// How long a call took: `840ms`, `3.2s`, `1:05`.
fn fmt_dur(ms: i64) -> String {
    let ms = ms.max(0);
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.)
    } else {
        fmt_clock(ms)
    }
}

// ---- painting ----------------------------------------------------------------------------------

struct Dot {
    at: Pt,
    r: f32,
    color: Hsla,
    glow: f32,
    /// Outside the place in focus.
    faded: bool,
}

#[derive(Default)]
struct Scene {
    edges: Vec<(Pt, Pt, Pt, f32)>,
    /// Station hub to satellite, and whether it is lit.
    spokes: Vec<(Pt, Pt, bool)>,
    dots: Vec<Dot>,
    /// Text, anchor (0 left of the text at the dot, 0.5 centered, 1 ending at it), faded.
    labels: Vec<(Pt, SharedString, f32, bool)>,
    stations: Vec<(Pt, &'static str, Hsla, f32, u32, bool)>,
    marks: Vec<(Pt, f32, Hsla)>,
    tip: Option<(Pt, SharedString)>,
    trail: Vec<(Pt, Pt, f32, Hsla)>,
    cursors: Vec<(Pt, Hsla)>,
    sparks: Vec<(Pt, f32, f32, Hsla, f32)>,
    waves: Vec<(f32, f32, Hsla)>,
    think: f32,
    think_color: Hsla,
    wait: Option<f32>,
    wait_color: Hsla,
    dim: f32,
    bg: Hsla,
    muted: Hsla,
    ink: Hsla,
    font: Font,
    mono: Font,
}

fn circle(window: &mut Window, c: Point<Pixels>, r: f32, color: Hsla) {
    let b = Bounds { origin: point(c.x - px(r), c.y - px(r)), size: size(px(2. * r), px(2. * r)) };
    window.paint_quad(quad(b, Corners::all(px(r)), color, Edges::all(px(0.)), transparent_black(), BorderStyle::default()));
}

fn ring(window: &mut Window, c: Point<Pixels>, r: f32, width: f32, color: Hsla) {
    let b = Bounds { origin: point(c.x - px(r), c.y - px(r)), size: size(px(2. * r), px(2. * r)) };
    window.paint_quad(quad(b, Corners::all(px(r)), transparent_black(), Edges::all(px(width)), color, BorderStyle::default()));
}

fn glow(window: &mut Window, c: Point<Pixels>, r: f32, color: Hsla, strength: f32) {
    if strength < 0.01 {
        return;
    }
    for (k, a) in [(4.5, 0.06), (3., 0.12), (1.9, 0.22)] {
        circle(window, c, r * k, color.opacity(a * strength));
    }
}

fn stroke(window: &mut Window, width: f32, color: Hsla, build: impl FnOnce(&mut PathBuilder)) {
    let mut b = PathBuilder::stroke(px(width));
    build(&mut b);
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
}

/// One line of text; `anchor` 0 starts it at `at`, 0.5 centers it, 1 ends it there. With a
/// `backing`, it sits on a rounded plate of that color.
#[allow(clippy::too_many_arguments)]
fn text(window: &mut Window, cx: &mut App, at: Point<Pixels>, s: SharedString, font: &Font, font_size: f32, color: Hsla, anchor: f32, backing: Option<Hsla>) {
    let run = TextRun { len: s.len(), font: font.clone(), color, background_color: None, underline: None, strikethrough: None };
    let line = window.text_system().shape_line(s, px(font_size), &[run], None);
    let x = at.x - line.width * anchor;
    if let Some(bg) = backing {
        let b = Bounds { origin: point(x - px(5.), at.y - px(2.)), size: size(line.width + px(10.), px(font_size * 1.3 + 4.)) };
        window.paint_quad(quad(b, Corners::all(px(4.)), bg, Edges::all(px(0.)), transparent_black(), BorderStyle::default()));
    }
    let _ = line.paint(point(x, at.y), px(font_size * 1.3), TextAlign::Left, None, window, cx);
}

impl Scene {
    fn paint(self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let fm = FieldMap::new(bounds);
        let (rx, ry) = (fm.rx, fm.ry);
        let map = |p: Pt| fm.map(p);
        let center = map(Pt::default());

        // Rim guide, faint.
        stroke(window, 1., self.muted.opacity(0.18), |b| {
            for i in 0..=96 {
                let a = i as f32 / 96. * 2. * PI;
                let p = map(Pt { x: 0.94 * a.cos(), y: 0.94 * a.sin() });
                if i == 0 { b.move_to(p) } else { b.line_to(p) }
            }
        });
        // Thinking: the center glows.
        glow(window, center, 18., self.think_color, self.think);
        circle(window, center, 3., self.muted.opacity(0.4));
        // Waves from the center: messages, changesets, checks.
        for (scale, alpha, color) in &self.waves {
            stroke(window, 1.5, color.opacity(*alpha), |b| {
                for i in 0..=72 {
                    let a = i as f32 / 72. * 2. * PI;
                    let p = map(Pt { x: scale * a.cos(), y: scale * a.sin() });
                    if i == 0 { b.move_to(p) } else { b.line_to(p) }
                }
            });
        }
        for (p, q, c, alpha) in &self.edges {
            stroke(window, 1., self.ink.opacity(*alpha * 0.6), |b| {
                b.move_to(map(*p));
                b.curve_to(map(*q), map(*c));
            });
        }
        for (p, q, lit) in &self.spokes {
            stroke(window, 1., self.muted.opacity(if *lit { 0.28 } else { 0.1 }), |b| {
                b.move_to(map(*p));
                b.line_to(map(*q));
            });
        }
        for (at, label, color, heat, n, faded) in &self.stations {
            let p = map(*at);
            let k = if *faded { 0.35 } else { 1. };
            glow(window, p, 6., *color, *heat * k);
            ring(window, p, 6., 1.5, color.opacity(if *n > 0 { 0.9 } else { 0.35 } * k));
            let label: SharedString = if *n > 0 { format!("{label} {n}").into() } else { (*label).into() };
            // The bottom station is labeled beside it, clear of the caption; the others outside
            // their satellites.
            if at.y > 0.5 {
                text(window, cx, point(p.x + px(11.), p.y - px(7.)), label, &self.font, 11., self.muted.opacity(k), 0., None);
            } else if at.x.abs() > 0.5 {
                // Beside it, on the rim's outer side.
                let x = p.x + px(10. * at.x.signum());
                text(window, cx, point(x, p.y - px(7.)), label, &self.font, 11., self.muted.opacity(k), if at.x > 0. { 0. } else { 1. }, None);
            } else {
                text(window, cx, point(p.x, p.y - px(24.)), label, &self.font, 11., self.muted.opacity(k), 0.5, None);
            }
        }
        for d in &self.dots {
            let p = map(d.at);
            if !d.faded {
                glow(window, p, d.r, d.color, d.glow);
            }
            circle(window, p, d.r, d.color.opacity(if d.faded { 0.22 } else { 0.85 }));
        }
        for (at, name, anchor, faded) in &self.labels {
            let p = map(*at);
            let x = p.x + px(9. * (1. - 2. * anchor));
            // Centered labels sit on the side away from their station: under the top one's
            // satellites, over the bottom one's.
            let y = if *anchor != 0.5 { p.y - px(7.) } else if at.y > 0. { p.y - px(21.) } else { p.y + px(7.) };
            text(window, cx, point(x, y), name.clone(), &self.mono, 10.5, self.muted.opacity(if *faded { 0.35 } else { 1. }), *anchor, None);
        }
        for (at, r, color) in &self.marks {
            ring(window, map(*at), *r, 1.5, *color);
        }
        // Trails: a soft wide pass under a thin bright one.
        for (p, q, alpha, color) in &self.trail {
            stroke(window, 6., color.opacity(alpha * 0.12), |b| {
                b.move_to(map(*p));
                b.line_to(map(*q));
            });
        }
        for (p, q, alpha, color) in &self.trail {
            stroke(window, 2., color.opacity(alpha * 0.85), |b| {
                b.move_to(map(*p));
                b.line_to(map(*q));
            });
        }
        for (at, r, alpha, color, width) in &self.sparks {
            ring(window, map(*at), *r, *width, color.opacity(*alpha));
        }
        for (at, color) in &self.cursors {
            let p = map(*at);
            glow(window, p, 4., *color, 0.9);
            circle(window, p, 3.5, *color);
        }
        if self.dim > 0. {
            window.paint_quad(fill(bounds, self.bg.opacity(self.dim)));
        }
        // The place under the pointer (or in focus), named on a plate above it.
        if let Some((at, label)) = self.tip {
            let p = map(at);
            let anchor = if at.x > 0.5 { 1. } else if at.x < -0.5 { 0. } else { 0.5 };
            text(window, cx, point(p.x, p.y - px(28.)), label, &self.mono, 11., self.ink, anchor, Some(self.bg.opacity(0.92)));
        }
        // Waiting: a timer arc around the center, one turn a minute.
        if let Some(secs) = self.wait {
            let r = 0.16;
            stroke(window, 2.5, self.wait_color.opacity(0.25), |b| {
                for i in 0..=64 {
                    let a = i as f32 / 64. * 2. * PI;
                    let p = map(Pt { x: r * a.cos() * ry / rx, y: r * a.sin() });
                    if i == 0 { b.move_to(p) } else { b.line_to(p) }
                }
            });
            let sweep = (secs % 60.) / 60.;
            let steps = (sweep * 64.).ceil().max(1.) as usize;
            stroke(window, 2.5, self.wait_color, |b| {
                for i in 0..=steps {
                    let a = -PI / 2. + i as f32 / steps as f32 * sweep * 2. * PI;
                    let p = map(Pt { x: r * a.cos() * ry / rx, y: r * a.sin() });
                    if i == 0 { b.move_to(p) } else { b.line_to(p) }
                }
            });
        }
    }
}

#[derive(Default)]
struct Timeline {
    vel: Vec<u32>,
    peak: u32,
    color: Hsla,
    spans: Vec<(f32, f32)>,
    wait: Hsla,
    ticks: Vec<(f32, Hsla, f32)>,
    head: f32,
    ink: Hsla,
    border: Hsla,
}

impl Timeline {
    fn paint(self, bounds: Bounds<Pixels>, window: &mut Window, _cx: &mut App) {
        let (x0, y0) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
        let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        let top = y0 + 18.;
        let base = y0 + h - 4.;
        let x = |f: f32| px(x0 + f.clamp(0., 1.) * w);
        for (a, b) in &self.spans {
            let r = Bounds { origin: point(x(*a), px(y0)), size: size(x(*b) - x(*a) + px(1.), px(h)) };
            window.paint_quad(fill(r, self.wait.opacity(0.16)));
        }
        let n = self.vel.len().max(2);
        let peak = self.peak.max(4) as f32;
        let y = |v: u32| px(base - (v as f32 / peak) * (base - top));
        let mut area = PathBuilder::fill();
        area.move_to(point(x(0.), px(base)));
        for (i, v) in self.vel.iter().enumerate() {
            area.line_to(point(x(i as f32 / (n - 1) as f32), y(*v)));
        }
        area.line_to(point(x(1.), px(base)));
        area.close();
        if let Ok(p) = area.build() {
            window.paint_path(p, self.color.opacity(0.22));
        }
        stroke(window, 1.5, self.color.opacity(0.9), |b| {
            for (i, v) in self.vel.iter().enumerate() {
                let p = point(x(i as f32 / (n - 1) as f32), y(*v));
                if i == 0 { b.move_to(p) } else { b.line_to(p) }
            }
        });
        for (f, color, len) in &self.ticks {
            let r = Bounds { origin: point(x(*f), px(base - (base - top) * len)), size: size(px(1.), px((base - top) * len + 4.)) };
            window.paint_quad(fill(r, *color));
        }
        window.paint_quad(fill(Bounds { origin: point(px(x0), px(base)), size: size(px(w), px(1.)) }, self.border));
        let hx = x(self.head);
        window.paint_quad(fill(Bounds { origin: point(hx - px(0.75), px(y0)), size: size(px(1.5), px(h)) }, self.ink.opacity(0.8)));
        circle(window, point(hx, px(y0 + 4.)), 3.5, self.ink);
    }
}

/// Whether `text` likely runs past `lines` lines of about `per_line` characters (the height
/// cap of a log entry). An estimate: wrapped lines are counted from their length, and a
/// blank line counts as one.
fn clipped(text: &str, per_line: usize, lines: usize) -> bool {
    let mut n = 0;
    for l in text.lines() {
        n += l.chars().count().div_ceil(per_line).max(1);
        if n > lines {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` brings GPUI's own `test` attribute into scope; use the standard one.
    use std::prelude::v1::test;

    #[test]
    fn caption_drops_markdown_markers() {
        assert_eq!(plain_text("## Plan\n- Fix **the** `parser` in [lib](src/lib.rs)"), "Plan Fix the parser in lib");
    }
}
