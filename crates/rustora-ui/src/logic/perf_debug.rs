// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Ports of `PerfDebugLogic.cs` and `LoadIngamePerfLogic.cs`, with the figures of [`crate::perf_stats`] and the tick
//! profile of the world added to the text.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;
use web_time::Instant;

use rustora_engine::tick_profile::{TickPart, short_type_name};

use super::{NoLogic, Services, services};
use crate::draw::Rect;
use crate::input::{KeyEvent, KeyInput};
use crate::loader::cell;
use crate::perf;
use crate::perf_stats::{self, Target};
use crate::widget::{ChromeLogic, Ui, WidgetArgs, WidgetId};
use crate::widgets::{TextAlign, TextVAlign};

/// How often the parts of the tick profile are summed up.
const PROFILE_INTERVAL: Duration = Duration::from_secs(1);
/// The parts of the tick profile that the text shows.
const PROFILE_TOP: usize = 5;
/// The left edge and the width of the text.
const TEXT_X: i32 = 10;
const TEXT_WIDTH: i32 = 640;

/// `LoadIngamePerfLogic`.
pub fn load_ingame_perf(ui: &mut Ui, widget: WidgetId) -> Rc<RefCell<dyn ChromeLogic>> {
    let root = ui.child(widget, "PERF_ROOT");
    ui.load_widget("PERF_WIDGETS", Some(root), &WidgetArgs::default());
    cell(NoLogic)
}

/// `PerfDebugLogic`: the frame rate is the rolling average over the frames of the last second. Unlike in OpenRA, the
/// text is left aligned at the left edge, so that it does not move when its lines change their length. Its lines
/// without the lag table are always the same ones, centered vertically in the window, and the lag table follows below.
struct PerfDebug {
    services: Rc<Services>,
    text: Rc<RefCell<String>>,
    widget: WidgetId,
    start: Instant,
    timings: VecDeque<(u64, Duration)>,
    /// The parts of the tick profile in milliseconds per tick, the longest first, and when they were summed up.
    profile: Vec<(TickPart, f64)>,
    profile_at: Instant,
}

impl PerfDebug {
    fn fps(&mut self) -> f64 {
        self.timings.push_back((perf::render_frame(), self.start.elapsed()));
        let cutoff = self.timings.back().expect("timing").1.saturating_sub(Duration::from_secs(1));
        let first_past_cutoff = self.timings.iter().position(|t| t.1 >= cutoff).unwrap_or(0);
        if self.timings.len() - first_past_cutoff >= 2 {
            self.timings.drain(..first_past_cutoff);
        }
        let (oldest, newest) = (self.timings[0], *self.timings.back().expect("timing"));
        let seconds = (newest.1 - oldest.1).as_secs_f64();
        if seconds > 0.0 {
            (newest.0 - oldest.0) as f64 / seconds
        } else {
            0.0
        }
    }

    /// Sums up the tick profile of the world once per [`PROFILE_INTERVAL`].
    fn update_profile(&mut self) {
        if self.profile_at.elapsed() < PROFILE_INTERVAL {
            return;
        }
        self.profile_at = Instant::now();
        let ingame = self.services.ingame.borrow();
        let Some((ticks, parts)) = ingame.as_ref().map(|i| i.world.tick_profile.take()) else {
            self.profile.clear();
            return;
        };
        self.profile = parts
            .into_iter()
            .take(PROFILE_TOP)
            .map(|(part, total)| (part, total.as_secs_f64() * 1000.0 / ticks.max(1) as f64))
            .collect();
        if ticks == 0 {
            self.profile.clear();
        }
    }

    /// The lines of the text without the lag table, always the same ones, and the lines of the lag table.
    fn compose(&mut self) -> (Vec<String>, Vec<String>) {
        let fps = self.fps();
        self.update_profile();
        let samples = self.services.settings.borrow().debug.samples.max(1) as usize;
        let tick = self.services.ingame.borrow().as_ref().map_or(0, |i| i.world.world_tick());
        let viewport = self
            .services
            .ingame
            .borrow()
            .as_ref()
            .map_or((0, 0), |i| i.viewport.borrow().size());
        let wfb = perf::world_buffer().map_or("none".to_string(), |(w, h)| format!("{w} x {h}"));
        let frames = perf_stats::frame_stats();
        let ticks = perf_stats::tick_stats();
        let mut lines = vec![
            format!("{fps:.1} fps ({})", limits_text(&frames.limits)),
            format!(
                "fps: {} built, {} drawn, {} skipped, longest gap {:.0} ms",
                frames.built,
                frames.drawn,
                frames.built.saturating_sub(frames.drawn),
                frames.longest_gap_ms
            ),
            format!("{:.1} tps ({})", ticks.rate, target_text(ticks.target.as_ref(), "tps")),
            format!(
                "Tick {tick} @ {:.1} ms (world {:.1}, other {:.1})",
                perf::with_item("tick_time", |i| i.average(samples)),
                ticks.world_ms,
                (ticks.average_ms - ticks.world_ms).max(0.0)
            ),
        ];
        let parts: Vec<String> = self
            .profile
            .iter()
            .map(|(part, ms)| format!("{} {ms:.1}", part_name(*part)))
            .collect();
        lines.push(if parts.is_empty() {
            "World:".to_string()
        } else {
            format!("World: {} ms", parts.join(", "))
        });
        let window = perf_stats::SLOWEST_WINDOW.as_secs();
        lines.push(match ticks.slowest {
            Some((tick, ms)) => format!("Slowest tick in {window} s: {tick} @ {ms:.1} ms"),
            None => format!("Slowest tick in {window} s:"),
        });
        lines.extend([
            format!(
                "Render {} @ {:.1} ms",
                perf::render_frame(),
                perf::with_item("render", |i| i.average(samples))
            ),
            format!("Batches: {}", perf::with_item("batches", |i| i.last_value())),
            format!("Viewport Size: {} x {} / 1", viewport.0, viewport.1),
            format!("WFB Size: {wfb}"),
        ]);
        (lines, perf_stats::lag_lines())
    }

    /// Puts the text at the left edge, so that its first `fixed` lines are centered vertically in the window.
    fn place(&self, ui: &mut Ui, fixed: usize) {
        let font = ui.label(self.widget).font.clone();
        let height = fixed as i32 * ui.measure(&font, "").1;
        let top = (ui.resolution.1 - height) / 2;
        ui.node_mut(self.widget).bounds = Rect {
            x: TEXT_X,
            y: top.max(0),
            w: TEXT_WIDTH,
            h: 0,
        };
    }
}

impl ChromeLogic for PerfDebug {
    fn tick(&mut self, ui: &mut Ui) {
        let enabled = self.services.settings.borrow().debug.perf_text;
        if let Some(ingame) = self.services.ingame.borrow().as_ref() {
            ingame.world.tick_profile.set_enabled(enabled);
        }
        if enabled {
            let (mut lines, lag) = self.compose();
            self.place(ui, lines.len());
            lines.extend(lag);
            *self.text.borrow_mut() = lines.join("\n");
        }
    }
}

/// `PerfDebugLogic`.
pub fn perf_debug(ui: &mut Ui, widget: WidgetId) -> Rc<RefCell<dyn ChromeLogic>> {
    let settings = services(ui).settings.clone();
    let graph = ui.child(widget, "GRAPH_BG");
    let s = settings.clone();
    ui.set_visible_fn(graph, move || s.borrow().debug.perf_graph);
    let text_widget = ui.child(widget, "PERF_TEXT");
    let s = settings.clone();
    ui.set_visible_fn(text_widget, move || s.borrow().debug.perf_text);
    let text = Rc::new(RefCell::new(String::new()));
    let shown = text.clone();
    {
        let mut label = ui.label(text_widget);
        label.get_text = Some(Rc::new(move || shown.borrow().clone()));
        label.align = TextAlign::Left;
        label.valign = TextVAlign::Top;
    }
    let now = Instant::now();
    cell(PerfDebug {
        services: services(ui),
        text,
        widget: text_widget,
        start: now,
        timings: VecDeque::from([(perf::render_frame(), Duration::ZERO)]),
        profile: Vec::new(),
        profile_at: now,
    })
}

/// Toggles the perf text or graph if `e` presses the `TogglePerfText` or `TogglePerfGraph` hotkey, a rustora
/// addition. Returns true if it did.
pub fn toggle_by_hotkey(ui: &mut Ui, e: &KeyInput) -> bool {
    if e.event != KeyEvent::Down {
        return false;
    }
    let (text, graph) = {
        let hotkeys = &ui.assets.borrow().hotkeys;
        (
            hotkeys.is_activated("TogglePerfText", e),
            hotkeys.is_activated("TogglePerfGraph", e),
        )
    };
    if !text && !graph {
        return false;
    }
    let settings = services(ui).settings.clone();
    let debug = &mut settings.borrow_mut().debug;
    if text {
        debug.perf_text ^= true;
    }
    if graph {
        debug.perf_graph ^= true;
    }
    true
}

/// "<label>: <rate> <unit>", the label alone without a limit, or "unknown".
fn target_text(target: Option<&Target>, unit: &str) -> String {
    match target {
        Some(Target { label, rate: Some(rate) }) => format!("{label}: {rate:.1} {unit}"),
        Some(Target { label, rate: None }) => label.clone(),
        None => "unknown".to_string(),
    }
}

/// The limits of the frame rate, separated by commas, or "Uncapped" without any.
fn limits_text(limits: &[Target]) -> String {
    if limits.is_empty() {
        return "Uncapped".to_string();
    }
    limits.iter().map(|t| target_text(Some(t), "fps")).collect::<Vec<_>>().join(", ")
}

fn part_name(part: TickPart) -> String {
    match part {
        TickPart::Activity(name) => format!("{} (activity)", short_type_name(name)),
        TickPart::Trait(name) => short_type_name(name).to_string(),
        TickPart::Effects => "effects".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use rustora_fs::ReadFs;

    use crate::assets::Assets;
    use crate::loader::WidgetLoader;
    use crate::widget::{Ui, WidgetArgs};

    struct Chrome(Vec<u8>);

    impl ReadFs for Chrome {
        fn try_open(&self, filename: &str) -> Option<Vec<u8>> {
            (filename == "ingame-perf.yaml").then(|| self.0.clone())
        }

        fn exists(&self, filename: &str) -> bool {
            filename == "ingame-perf.yaml"
        }
    }

    #[test]
    fn text_has_fixed_lines_centered_vertically() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/mods/common/chrome/ingame-perf.yaml");
        let fs: Rc<dyn ReadFs> = Rc::new(Chrome(std::fs::read(path).expect("ingame-perf.yaml")));
        let loader = WidgetLoader::new(&["ingame-perf.yaml".to_string()], &*fs).expect("layouts");
        let services = Rc::new(crate::logic::Services::default());
        services.settings.borrow_mut().debug.perf_text = true;
        let mut ui = Ui::new(Rc::new(RefCell::new(Assets::empty(fs))), Rc::new(loader), (800, 600), services);
        let root = ui.root;
        let widgets = ui.load_widget("PERF_WIDGETS", Some(root), &WidgetArgs::default());
        ui.tick();
        let label = ui.child(widgets, "PERF_TEXT");
        let text = ui.label(label).get_text.clone().expect("text")();
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(lines.len(), 10, "{text}");
        assert_eq!(lines[4], "World:");
        assert_eq!(lines[5], "Slowest tick in 5 s:");
        let font = ui.label(label).font.clone();
        let line_height = ui.measure(&font, "").1;
        let bounds = ui.node(label).bounds;
        assert_eq!((bounds.x, bounds.y), (10, (600 - 10 * line_height) / 2));
    }
}
