//! Trails: a session as an attention field. Every call moves a cursor to the file it reads or
//! edits (on a spiral around the center) or to a station on the rim (search, shell, checks,
//! tools, agents), leaving a fading trail. The strip above says how the session is going
//! (flowing, exploring, drifting, looping, waiting on you), the timeline below shows its pace and
//! seeks, and the log on the right follows what the agent says.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::f32::consts::PI;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
    text::TextView,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::assets::X;
use crate::core::*;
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
    let r = 0.2 + 0.58 * ((ix as f32 + 0.5) / n.max(10) as f32).sqrt();
    let a = ix as f32 * GOLDEN - PI / 2.;
    Pt { x: r * a.cos(), y: r * a.sin() }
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
            bend: 1.,
        }
    }

    fn now(&self) -> f32 {
        self.epoch.elapsed().as_secs_f32()
    }

    fn pos(&self, t: Target) -> Pt {
        match t {
            Target::File(ix) => file_pos(ix, self.files),
            Target::Station(s) => station_pos(s),
        }
    }

    fn hue(&self, t: Target) -> Hue {
        match t {
            Target::File(ix) if self.edited.contains(&ix) => Hue::Edit,
            Target::File(_) => Hue::Read,
            Target::Station(s) => station_hue(s),
        }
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
                if let Target::File(f) = target {
                    self.files = self.files.max(f + 1);
                    if *edit {
                        self.edited.insert(*f);
                    }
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

/// A log entry: an item, or a run of calls shown as chips.
enum Entry {
    Item(usize),
    Calls(Vec<usize>),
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
        // Edge web: where attention moved between, by how often.
        let mut edges: Vec<_> = a.edges.iter().collect();
        edges.sort_by(|x, y| y.1.cmp(x.1));
        for ((p, q), n) in edges.into_iter().take(160) {
            let (p, q) = (a.pos(*p), a.pos(*q));
            let mid = p.lerp(q, 0.5);
            s.edges.push((p, q, Pt { x: mid.x * 0.55, y: mid.y * 0.55 }, (0.05 + *n as f32 * 0.035).min(0.32)));
        }
        let glow = |t: Target| a.heat.get(&t).map(|(at, g)| g * (-(now - at) / 1.2).exp()).unwrap_or(0.);
        // Files: size by how often they were touched, the most touched labeled.
        let mut ranked: Vec<(usize, u32)> = (0..a.files).map(|ix| (ix, a.touches.get(&Target::File(ix)).copied().unwrap_or(0))).collect();
        for (ix, n) in &ranked {
            let t = Target::File(*ix);
            s.dots.push(Dot { at: a.pos(t), r: 2.2 + (*n as f32).sqrt().min(5.), color: pal.get(a.hue(t)), glow: glow(t) });
        }
        ranked.sort_by(|x, y| y.1.cmp(&x.1));
        for (ix, _) in ranked.into_iter().take(8) {
            if let Some(f) = log.files.get(ix) {
                s.labels.push((a.pos(Target::File(ix)), f.name.clone().into()));
            }
        }
        for st in Station::ALL {
            let t = Target::Station(st);
            let n = a.touches.get(&t).copied().unwrap_or(0);
            s.stations.push((station_pos(st), st.label(), pal.get(station_hue(st)), glow(t), n));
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
        for (ix, it) in log.items[..self.applied.min(log.items.len())].iter().enumerate() {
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
                let mut runs: Vec<(usize, usize)> = Vec::new();
                for &ix in calls {
                    match runs.last_mut() {
                        Some((first, n)) if same(*first, ix) => *n += 1,
                        _ => runs.push((ix, 1)),
                    }
                }
                h_flex().flex_wrap().gap_1().children(runs.into_iter().filter_map(|(ix, count)| {
                    let seq = log.items[ix].seq;
                    let Kind::Call { name, label, target, sub, .. } = &log.items[ix].kind else { return None };
                    let failed = failed_at(ix);
                    let hue = match target {
                        Target::File(f) if self.anim.edited.contains(f) => pal.edit,
                        Target::File(_) => pal.read,
                        Target::Station(s) => pal.get(station_hue(*s)),
                    };
                    Some(
                        h_flex()
                            .id(("trail-call", ix))
                            .flex_none()
                            .cursor_pointer()
                            .hover(|d| d.border_color(theme.muted_foreground.opacity(0.6)))
                            .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new("Open in Transcript").build(window, cx))
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(TrailsEvent::Reveal(seq))))
                            .max_w(px(300.))
                            .h(px(20.))
                            .px_1p5()
                            .gap_1()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(if failed { theme.danger.opacity(0.6) } else { theme.border })
                            .bg(if failed { theme.danger.opacity(0.08) } else { theme.secondary })
                            .text_xs()
                            .child(dot(if *sub { pal.agent } else { hue }).size(px(6.)))
                            .child(div().flex_none().child(name.clone()))
                            .when(!label.is_empty(), |d| d.child(div().min_w_0().truncate().font_family(theme.mono_font_family.clone()).text_color(muted).child(label.clone())))
                            .when(failed, |d| d.child(div().flex_none().text_color(theme.danger).child("failed")))
                            .when(count > 1, |d| d.child(div().flex_none().text_color(muted).child(format!("×{count}")))),
                    )
                }))
                .into_any_element()
            }
            Entry::Item(ix) => {
                let it = &log.items[*ix];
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
                        .child(div().min_w_0().max_h(px(220.)).overflow_hidden().text_sm().child(TextView::markdown(("trail-user", *ix), typed(*ix, text))))
                        .into_any_element(),
                    Kind::Thinking { text, sub } => h_flex()
                        .items_start()
                        .gap_2()
                        .text_xs()
                        .italic()
                        .text_color(muted)
                        .child(Icon::new(X::Brain).xsmall().text_color(if *sub { pal.agent } else { pal.think }))
                        .child(div().flex_1().min_w_0().max_h(px(160.)).overflow_hidden().child(TextView::markdown(("trail-think", *ix), typed(*ix, text))))
                        .into_any_element(),
                    Kind::Reply { text, sub } => div()
                        .min_w_0()
                        .max_h(px(320.))
                        .overflow_hidden()
                        .text_sm()
                        .when(*sub, |d| d.pl_3().border_l_2().border_color(pal.agent.opacity(0.5)).text_color(muted))
                        .child(TextView::markdown(("trail-reply", *ix), typed(*ix, text)))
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

        let field = div()
            .relative()
            .flex_1()
            .min_h(px(240.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .overflow_hidden()
            .child(canvas(|_, _, _| {}, move |bounds, _, window, cx| scene.paint(bounds, window, cx)).size_full())
            .children(banner.map(|b| div().absolute().top_3().left_0().right_0().flex().justify_center().child(b)))
            .children(caption);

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
        // Every entry opens its event in the transcript.
        let rows: Vec<AnyElement> = entries
            .iter()
            .map(|e| {
                let el = self.render_entry(e, cx);
                let Entry::Item(ix) = e else { return el };
                let seq = self.log.read(cx).items[*ix].seq;
                div()
                    .id(("trail-item", *ix))
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .cursor_pointer()
                    .rounded(theme.radius)
                    .hover(|d| d.bg(theme.list_hover))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(TrailsEvent::Reveal(seq))))
                    .child(el)
                    .into_any_element()
            })
            .collect();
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
                    .child(section_label(if self.follow { "LIVE LOG" } else { "LOG AT THE PLAYHEAD" }, cx))
                    .child(div().flex_1())
                    .child(div().text_xs().text_color(theme.muted_foreground).child("Click an entry for its detail")),
            )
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

// ---- painting ----------------------------------------------------------------------------------

struct Dot {
    at: Pt,
    r: f32,
    color: Hsla,
    glow: f32,
}

#[derive(Default)]
struct Scene {
    edges: Vec<(Pt, Pt, Pt, f32)>,
    dots: Vec<Dot>,
    labels: Vec<(Pt, SharedString)>,
    stations: Vec<(Pt, &'static str, Hsla, f32, u32)>,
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

fn text(window: &mut Window, cx: &mut App, at: Point<Pixels>, s: SharedString, font: &Font, size: f32, color: Hsla, center: bool) {
    let run = TextRun { len: s.len(), font: font.clone(), color, background_color: None, underline: None, strikethrough: None };
    let line = window.text_system().shape_line(s, px(size), &[run], None);
    let x = if center { at.x - line.width / 2. } else { at.x };
    let _ = line.paint(point(x, at.y), px(size * 1.3), TextAlign::Left, None, window, cx);
}

impl Scene {
    fn paint(self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        let (cx0, cy0) = (f32::from(bounds.origin.x) + w / 2., f32::from(bounds.origin.y) + h / 2.);
        let (rx, ry) = ((w / 2. - 56.).max(40.), (h / 2. - 34.).max(40.));
        let map = |p: Pt| point(px(cx0 + p.x * rx), px(cy0 + p.y * ry));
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
        for (at, label, color, heat, n) in &self.stations {
            let p = map(*at);
            glow(window, p, 6., *color, *heat);
            ring(window, p, 6., 1.5, color.opacity(if *n > 0 { 0.9 } else { 0.35 }));
            let label: SharedString = if *n > 0 { format!("{label} {n}").into() } else { (*label).into() };
            // The bottom station is labeled beside it, clear of the caption.
            if at.y > 0.5 {
                text(window, cx, point(p.x + px(11.), p.y - px(7.)), label, &self.font, 11., self.muted, false);
            } else {
                text(window, cx, point(p.x, p.y - px(24.)), label, &self.font, 11., self.muted, true);
            }
        }
        for d in &self.dots {
            let p = map(d.at);
            glow(window, p, d.r, d.color, d.glow);
            circle(window, p, d.r, d.color.opacity(0.85));
        }
        for (at, name) in &self.labels {
            let p = map(*at);
            text(window, cx, point(p.x + px(9.), p.y - px(7.)), name.clone(), &self.mono, 10.5, self.muted, false);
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
