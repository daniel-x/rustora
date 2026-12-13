// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The simulation thread: the client with its world, network, user interface and audio, the input translation of
//! `Sdl2Input.PumpInput`, and the timing of `Game.Loop`. It builds the frames and sends them to the main thread,
//! which owns the window and the GPU and presents them.
//!
//! The simulation thread builds the frames with the timing of `Game.Loop` and puts them into the [`FrameQueue`]. The
//! main thread takes the frames out one by one and draws each. A frame is due every `1000 / Graphics.MaxFramerate` ms
//! with `Graphics.CapFramerate`, every logic interval with `Graphics.CapFramerateToGameFps`, and otherwise every
//! millisecond. Between ticks a due frame is built only while the queue has room, so the presents of the main thread,
//! with vsync at the rate of the display, limit the frame rate, as the blocking `Clear` of `ThreadedGraphicsContext`
//! does in OpenRA. A frame is built anyway when the last one is `1 / MinReplayFps` ago, even if the logic is behind.
//! Only the simulation thread decides which frames are skipped, with `Graphics.FrameSkip`, a rustora addition:
//!
//! - Off: as in `Game.Loop`, regular gameplay builds a frame before the next tick, so every tick is drawn. The queue
//!   holds at most one frame. A built frame that finds the queue full waits outside of it, and the next tick waits
//!   until the frame is in the queue: the game slows down instead of skipping frames. At most three frames exist: the
//!   one drawn, the one in the queue and the one waiting to get in.
//! - On: ticks never wait for frames, and a frame is built anyway when the last one is `1 / Graphics.FrameSkipMinFps`
//!   ago. A tick without a frame puts the uploads that it recorded into the queue as a frame without draws. The queue
//!   holds at most two frames. A frame that finds it full replaces the newer of the two, which keeps only its
//!   uploads; a frame without draws adds its uploads to the newer one.
//!
//! Without threads, as in the browser, the main thread owns the [`GameLoop`] and runs its passes inside the event loop:
//! it hands over the messages with [`GameLoop::handle`] instead of a channel, runs [`GameLoop::pass`] before it waits
//! for events, and waits no longer than [`GameLoop::next_wake`].

use rustora_core::hash::{HashMap, HashSet};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;
use web_time::Instant;

use rustora_render::Renderer;
use rustora_ui::cursor::CursorImage;
use rustora_ui::input::{KeyEvent as UiKeyEvent, KeyInput, Modifiers, MouseButton, MouseEvent, MouseInput, TapHistory};
use rustora_ui::widget::AppRequest;
use rustora_ui::widget::Clipboard;
use winit::event::{ElementState, KeyEvent, MouseButton as WinitButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::EventLoopProxy;
use winit::keyboard::{Key, KeyLocation, ModifiersState, NamedKey};
#[cfg(not(target_arch = "wasm32"))]
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

use crate::client::{Client, Startup, VSync};
use crate::frames::{Frame, FrameQueue, Presented};

/// `MaxLogicTicksBehind` of `Game.Loop`.
const MAX_LOGIC_BEHIND: Duration = Duration::from_millis(250);
/// The longest wait for a message while a frame waits to get into the queue.
const QUEUE_WAIT: Duration = Duration::from_millis(100);
/// The longest time between two frames without `Graphics.FrameSkip`: `1 / MinReplayFps` of `Game.Loop`.
const MAX_RENDER_INTERVAL: Duration = Duration::from_millis(100);
/// How long the frame rate limits show the forced frames after the logic was last behind its schedule.
const BEHIND_WINDOW: Duration = Duration::from_secs(1);
const PIXELS_PER_SCROLL_STEP: f64 = 40.0;
/// The stack size of the simulation thread, that of the main thread on Linux.
#[cfg(not(target_arch = "wasm32"))]
const STACK_SIZE: usize = 8 << 20;

/// The user event that wakes the main thread when the simulation thread sent it a message.
#[derive(Debug)]
pub struct Wake;

/// Messages of the main thread to the simulation thread.
pub enum ToSim {
    /// The main thread took a frame out of the queue, so the queue has room.
    FrameTaken,
    /// An input or focus event of the window.
    Window(WindowEvent),
    /// The new size of the window in its pixels.
    Resized((u32, u32)),
    /// The window is hidden, or visible again.
    Occluded(bool),
    /// The scale factor of the window system for the window.
    ScaleFactor(f64),
    /// The main thread is done with a frame.
    Presented(Presented),
    /// The window closes.
    #[cfg(not(target_arch = "wasm32"))]
    Quit,
}

/// Messages of the simulation thread to the main thread.
pub enum ToMain {
    Cursor(CursorChange),
    /// A link to open in the browser.
    OpenUrl(String),
    /// The presents wait for the vertical sync of the display, or not: `Renderer.SetVSyncEnabled`.
    VSync(bool),
    /// The client quits.
    Quit,
}

/// The cursor that the window shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShownCursor {
    Hidden,
    /// A frame of a cursor of the mod.
    Mod(String, usize),
    /// The pointing hand of the system, over links.
    Link,
}

/// A change of the hardware cursors. The images of the mod cursors go to the main thread once per mod and scale,
/// the first time they are shown; after that only their key does.
pub enum CursorChange {
    /// The mod or the cursor scale changed: the main thread drops its cursors.
    Reset,
    /// The image of a mod cursor frame, already scaled.
    Image {
        key: (String, usize),
        image: CursorImage,
    },
    Show(ShownCursor),
}

/// The sending side of the simulation thread: messages to the main thread, each followed by a [`Wake`].
struct MainLink {
    tx: Sender<ToMain>,
    proxy: EventLoopProxy<Wake>,
}

impl MainLink {
    fn send(&self, message: ToMain) {
        if self.tx.send(message).is_ok() {
            self.wake();
        }
    }

    /// Wakes the main thread, which then looks at its messages and the frame queue.
    fn wake(&self) {
        let _ = self.proxy.send_event(Wake);
    }
}

impl Drop for MainLink {
    /// Tells the main thread to quit when the simulation thread ends, also when it panics.
    fn drop(&mut self) {
        self.send(ToMain::Quit);
    }
}

/// What the simulation thread needs to start the client.
pub struct Start {
    pub engine: PathBuf,
    pub support: String,
    /// The requested window size, the resolution of the client.
    pub size: (u32, u32),
    /// The size of the created window in its pixels.
    pub window_size: (u32, u32),
    /// The scale factor of the window system for the window.
    pub scale_factor: f64,
    /// The presents may wait for the vertical sync of the display; false for the benchmark, which runs without it.
    pub vsync: bool,
    /// The surface offers a present mode without vertical sync, so turning it off has an effect.
    pub vsync_optional: bool,
    /// The refresh rate of the display of the window, if known.
    pub refresh_hz: Option<f64>,
    pub args: Vec<String>,
    pub queue: FrameQueue,
}

/// Starts the simulation thread, which builds the client and runs [`GameLoop::run`].
#[cfg(not(target_arch = "wasm32"))]
pub fn spawn(start: Start, rx: Receiver<ToSim>, tx: Sender<ToMain>, proxy: EventLoopProxy<Wake>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("simulation".to_string())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            let link = MainLink { tx, proxy };
            GameLoop::new(start, link).run(rx);
        })
        .expect("spawn the simulation thread")
}

/// Builds the client on the calling thread, for passes inside the event loop of the main thread.
pub fn build(start: Start, tx: Sender<ToMain>, proxy: EventLoopProxy<Wake>) -> GameLoop {
    GameLoop::new(start, MainLink { tx, proxy })
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    static PAGE_CLIPBOARD: RefCell<Option<Rc<dyn Clipboard>>> = const { RefCell::new(None) };
}

/// Sets the clipboard of the web page, which the client uses instead of one inside the process.
#[cfg(target_arch = "wasm32")]
pub fn set_page_clipboard(clipboard: Rc<dyn Clipboard>) {
    PAGE_CLIPBOARD.set(Some(clipboard));
}

/// The system clipboard. It is empty and ignores writes where the system offers none.
#[cfg(not(target_arch = "wasm32"))]
struct SystemClipboard(RefCell<Option<arboard::Clipboard>>);

#[cfg(not(target_arch = "wasm32"))]
impl Clipboard for SystemClipboard {
    fn get(&self) -> String {
        self.0.borrow_mut().as_mut().and_then(|c| c.get_text().ok()).unwrap_or_default()
    }

    fn set(&self, text: &str) {
        if let Some(clipboard) = self.0.borrow_mut().as_mut()
            && let Err(e) = clipboard.set_text(text)
        {
            eprintln!("cannot write the clipboard: {e}");
        }
    }
}

/// The state of the simulation thread.
pub struct GameLoop {
    client: Client,
    renderer: Renderer,
    link: MainLink,
    window_size: (u32, u32),
    scale_factor: f64,
    /// The presents may wait for the vertical sync, see [`Start::vsync`].
    vsync_allowed: bool,
    vsync_optional: bool,
    /// The vertical sync that the main thread was told to apply.
    vsync_sent: Option<bool>,
    refresh_hz: Option<f64>,
    /// The mod whose cursor images the main thread has.
    cursor_mod: String,
    /// The pixel doubling of the cursor images.
    cursor_scale: u16,
    /// The mod cursor frames whose images the main thread has.
    sent_cursors: HashSet<(String, usize)>,
    shown_cursor: ShownCursor,
    /// The window is hidden: `Renderer.WindowIsSuspended`.
    suspended: bool,
    modifiers: Modifiers,
    mouse: (i32, i32),
    held: [bool; 3],
    pending_motion: bool,
    scroll_remainder: f64,
    mouse_taps: HashMap<WinitButton, TapHistory>,
    key_taps: HashMap<(String, [bool; 4]), TapHistory>,
    next_logic: Instant,
    /// `nextRender` of `Game.Loop`: when the next frame is due.
    next_render: Instant,
    /// `forcedNextRender` of `Game.Loop`: when a frame is built even if the logic is behind.
    forced_next_render: Instant,
    /// `renderBeforeNextTick` of `Game.Loop`: the next tick waits for a frame.
    render_before_next_tick: bool,
    bench: Option<crate::bench::Bench>,
    /// When the last logic tick ran, to log gaps.
    last_logic_tick: Instant,
    /// When a pass last found the logic more than one tick behind its schedule, for the limits of the frame rate.
    last_behind: Option<Instant>,
    quit: bool,
    queue: FrameQueue,
    /// A built frame that found the queue full.
    waiting: Option<Frame>,
    /// The time spent waiting for messages.
    idle: Duration,
}

impl GameLoop {
    fn new(start: Start, link: MainLink) -> GameLoop {
        let resolution = (start.size.0 as i32, start.size.1 as i32);
        let mut renderer = Renderer::new();
        let mut send = |renderer: &mut Renderer| {
            let frame = Frame {
                commands: renderer.take_frame(),
                size: start.window_size,
                screenshot: false,
            };
            if let Some(left) = start.queue.push_merging(frame) {
                renderer.recycle(left);
            }
            link.wake();
        };
        let mut startup = Startup::new(&mut renderer, start.window_size, &mut send);
        let mut client = Client::new(&start.engine, &start.support, resolution, &start.args, Some(&mut startup));
        #[cfg(not(target_arch = "wasm32"))]
        {
            client.ui.clipboard = Rc::new(SystemClipboard(RefCell::new(arboard::Clipboard::new().ok())));
        }
        #[cfg(target_arch = "wasm32")]
        if let Some(clipboard) = PAGE_CLIPBOARD.with_borrow(Clone::clone) {
            client.ui.clipboard = clipboard;
        }
        client.logic_tick();
        let now = Instant::now();
        let bench = client.bench_ticks().map(|t| crate::bench::Bench::new(t, client.bench_realtime()));
        let cursor_mod = client.mod_id().to_string();
        GameLoop {
            client,
            renderer,
            link,
            window_size: start.window_size,
            scale_factor: start.scale_factor,
            vsync_allowed: start.vsync,
            vsync_optional: start.vsync_optional,
            vsync_sent: None,
            refresh_hz: start.refresh_hz,
            cursor_mod,
            cursor_scale: 1,
            sent_cursors: HashSet::default(),
            shown_cursor: ShownCursor::Hidden,
            suspended: false,
            modifiers: Modifiers::default(),
            mouse: (0, 0),
            held: [false; 3],
            pending_motion: false,
            scroll_remainder: 0.0,
            mouse_taps: HashMap::default(),
            key_taps: HashMap::default(),
            next_logic: now,
            next_render: now,
            forced_next_render: now,
            render_before_next_tick: false,
            bench,
            last_logic_tick: now,
            last_behind: None,
            quit: false,
            queue: start.queue,
            waiting: None,
            idle: Duration::ZERO,
        }
    }

    /// Runs passes of `Game.Loop` and handles the messages of the main thread in between until the client or the
    /// window quits.
    #[cfg(not(target_arch = "wasm32"))]
    fn run(mut self, rx: Receiver<ToSim>) {
        while !self.quit {
            self.pass();
            if self.quit {
                break;
            }
            let wait = Instant::now();
            let received = rx.recv_timeout(self.next_wake().saturating_duration_since(wait));
            self.idle += wait.elapsed();
            match received {
                Ok(message) => self.handle(message),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(message) = rx.try_recv() {
                self.handle(message);
            }
        }
    }

    /// True once the client or the window quits.
    pub fn quits(&self) -> bool {
        self.quit
    }

    /// The time of the next logic tick or frame. While the queue is full, a frame waits for the main thread to take
    /// one out, which sends a message, and so does a tick that waits for a frame. Without a time, the wait for a
    /// message lasts up to [`QUEUE_WAIT`].
    pub fn next_wake(&self) -> Instant {
        let now = Instant::now();
        if self.waiting.is_some() {
            return now + QUEUE_WAIT;
        }
        if self.suspended {
            return self.next_logic;
        }
        let room = self.queue.has_room();
        let logic = (room || !self.render_before_next_tick).then_some(self.next_logic);
        let render = room.then_some(self.next_render);
        logic.into_iter().chain(render).min().unwrap_or(now + QUEUE_WAIT)
    }

    pub fn handle(&mut self, message: ToSim) {
        match message {
            ToSim::Window(event) => self.window_event(event),
            ToSim::Resized(size) => {
                self.window_size = size;
                self.client.resize((size.0 as i32, size.1 as i32));
            }
            ToSim::Occluded(occluded) => self.suspended = occluded,
            ToSim::ScaleFactor(scale) => self.scale_factor = scale,
            ToSim::FrameTaken => {}
            ToSim::Presented(report) => self.presented(report),
            #[cfg(not(target_arch = "wasm32"))]
            ToSim::Quit => self.quit = true,
        }
    }

    fn window_event(&mut self, event: WindowEvent) {
        match event {
            WindowEvent::ModifiersChanged(state) => {
                self.modifiers = to_modifiers(state.state());
                self.client.ui.modifiers = self.modifiers;
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.client.user_acted();
                let scale = f64::from(self.client.ui_scale());
                self.mouse = ((position.x / scale) as i32, (position.y / scale) as i32);
                self.pending_motion = true;
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.client.user_acted();
                self.mouse_button(state, button)
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.client.user_acted();
                self.scroll(delta)
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.client.user_acted();
                self.keyboard(&event)
            }
            WindowEvent::Focused(focused) => self.client.ui.window_has_focus = focused,
            _ => {}
        }
    }

    fn mouse_input(&self, event: MouseEvent, button: MouseButton, scroll_delta: i32, multi_tap: i32) -> MouseInput {
        MouseInput {
            event,
            button,
            x: self.mouse.0,
            y: self.mouse.1,
            scroll_delta,
            modifiers: self.modifiers,
            multi_tap,
        }
    }

    /// The button of a move event. C# passes all held buttons as flags, here the first held one is enough for `==` tests.
    fn held_button(&self) -> MouseButton {
        match self.held {
            [true, _, _] => MouseButton::Left,
            [_, true, _] => MouseButton::Right,
            [_, _, true] => MouseButton::Middle,
            _ => MouseButton::None,
        }
    }

    fn flush_motion(&mut self) {
        if std::mem::take(&mut self.pending_motion) {
            let mi = self.mouse_input(MouseEvent::Move, self.held_button(), 0, 0);
            self.client.ui.handle_input(&mi);
        }
    }

    fn mouse_button(&mut self, state: ElementState, button: WinitButton) {
        let (ui_button, index) = match button {
            WinitButton::Left => (MouseButton::Left, 0),
            WinitButton::Right => (MouseButton::Right, 1),
            WinitButton::Middle => (MouseButton::Middle, 2),
            WinitButton::Back => return self.key_press(state, "MOUSE4".into(), false),
            WinitButton::Forward => return self.key_press(state, "MOUSE5".into(), false),
            WinitButton::Other(_) => return,
        };
        self.flush_motion();
        self.held[index] = state == ElementState::Pressed;
        let taps = self.mouse_taps.entry(button).or_default();
        let (event, count) = match state {
            ElementState::Pressed => (MouseEvent::Down, taps.press(Instant::now(), self.mouse)),
            ElementState::Released => (MouseEvent::Up, taps.count()),
        };
        let mi = self.mouse_input(event, ui_button, 0, count);
        self.client.ui.handle_input(&mi);
    }

    fn scroll(&mut self, delta: MouseScrollDelta) {
        let steps = match delta {
            MouseScrollDelta::LineDelta(_, y) => y as f64,
            MouseScrollDelta::PixelDelta(p) => p.y / PIXELS_PER_SCROLL_STEP,
        };
        self.scroll_remainder += steps;
        let whole = self.scroll_remainder.trunc();
        self.scroll_remainder -= whole;
        if whole != 0.0 {
            self.flush_motion();
            let mi = self.mouse_input(MouseEvent::Scroll, MouseButton::None, whole as i32, 0);
            self.client.ui.handle_input(&mi);
        }
    }

    fn key_press(&mut self, state: ElementState, key: String, repeat: bool) {
        let m = self.modifiers;
        let taps = self.key_taps.entry((key.clone(), [m.shift, m.ctrl, m.alt, m.meta])).or_default();
        let (event, multi_tap) = match state {
            ElementState::Pressed => (UiKeyEvent::Down, taps.press(Instant::now(), (0, 0))),
            ElementState::Released => (UiKeyEvent::Up, taps.count()),
        };
        let input = KeyInput {
            event,
            key,
            modifiers: m,
            multi_tap,
            repeat,
        };
        if !self.client.ui.handle_key(&input) {
            rustora_ui::logic::perf_debug::toggle_by_hotkey(&mut self.client.ui, &input);
        }
    }

    fn keyboard(&mut self, event: &KeyEvent) {
        self.flush_motion();
        if let Some(name) = key_name(&key_without_modifiers(event), event.location) {
            self.key_press(event.state, name, event.repeat);
        }
        let m = self.modifiers;
        let command = (m.ctrl || m.meta) && !m.alt;
        if event.state == ElementState::Pressed
            && !command
            && let Some(text) = text_with_all_modifiers(event).filter(|t| !t.chars().any(char::is_control))
        {
            self.client.ui.handle_text(text);
        }
    }

    /// Hands the links that the client asked for to the main thread, which opens them.
    fn open_links(&mut self) {
        for url in std::mem::take(&mut self.client.open_urls) {
            self.link.send(ToMain::OpenUrl(url));
        }
    }

    /// `Sdl2PlatformWindow.CreateHardwareCursor`: cursors are pixel doubled when the window scale is above 1.5 and
    /// again when the player chose doubled cursors. Sends the changes of the shown cursor to the main thread.
    fn apply_cursor(&mut self) {
        let cursor_scale = cursor_scale(self.client.cursor_double(), self.scale_factor);
        if self.cursor_mod != self.client.mod_id() || cursor_scale != self.cursor_scale {
            self.cursor_mod = self.client.mod_id().to_string();
            self.cursor_scale = cursor_scale;
            self.sent_cursors.clear();
            self.shown_cursor = ShownCursor::Hidden;
            self.link.send(ToMain::Cursor(CursorChange::Reset));
        }
        self.client.update_cursor(self.mouse);
        let wanted = if self.client.link_cursor {
            ShownCursor::Link
        } else {
            match self.client.cursor.current(&self.client.cursors) {
                Some((name, frame)) => ShownCursor::Mod(name.to_string(), frame),
                None => ShownCursor::Hidden,
            }
        };
        if wanted == self.shown_cursor {
            return;
        }
        if let ShownCursor::Mod(name, frame) = &wanted {
            let key = (name.clone(), *frame);
            if !self.sent_cursors.contains(&key) {
                let image = self.client.cursors.image(name, *frame).expect("known cursor").scaled(cursor_scale);
                self.sent_cursors.insert(key.clone());
                self.link.send(ToMain::Cursor(CursorChange::Image { key, image }));
            }
        }
        self.link.send(ToMain::Cursor(CursorChange::Show(wanted.clone())));
        self.shown_cursor = wanted;
    }

    /// Puts the uploads that the ticks since the last frame recorded into the queue, for a tick whose build is skipped.
    fn send_uploads(&mut self) {
        let commands = self.renderer.take_frame();
        if commands.is_empty() {
            self.renderer.recycle(commands);
            return;
        }
        self.push_merging(Frame {
            commands,
            size: self.window_size,
            screenshot: false,
        });
    }

    /// Puts `frame` into the queue with `Graphics.FrameSkip`, merging it if the queue is full.
    fn push_merging(&mut self, frame: Frame) {
        let draws = frame.commands.has_draws();
        if let Some(left) = self.queue.push_merging(frame) {
            self.renderer.recycle(left);
            if draws && let Some(bench) = &mut self.bench {
                bench.merged();
            }
        }
        self.link.wake();
    }

    /// Builds a frame and puts it into the queue: `Game.RenderTick` up to the present. The perf items of the frame
    /// take their sample when a frame is drawn, so that they and the frame rate describe the frames on screen.
    fn render(&mut self) {
        let start = Instant::now();
        let render = rustora_ui::perf::PerfSample::new("render");
        self.apply_cursor();
        let frame = build_frame(&mut self.client, &mut self.renderer, self.window_size);
        rustora_ui::perf_stats::frame_built();
        if let Some(bench) = &mut self.bench {
            bench.built(start.elapsed());
        }
        if self.client.frame_skip() {
            self.push_merging(frame);
        } else {
            self.waiting = Some(frame);
            self.enqueue_waiting();
        }
        drop(render);
    }

    /// Puts the waiting frame into the queue if it has room.
    fn enqueue_waiting(&mut self) {
        if self.queue.push_waiting(&mut self.waiting) {
            self.link.wake();
        }
    }

    /// Takes the report of a presented frame: the perf counters, the screenshot, and the buffers for reuse.
    fn presented(&mut self, report: Presented) {
        if let Some(bench) = &mut self.bench {
            bench.presented(&report);
        }
        rustora_ui::perf::increment("batches", report.draw_calls as f64);
        rustora_ui::perf::set_world_buffer(report.world_buffer);
        if report.skipped.is_none() {
            rustora_ui::perf::increment("render_flip", 1000.0 * report.present.as_secs_f64());
            rustora_ui::perf::frame_tick();
            rustora_ui::perf_stats::frame_drawn();
        }
        if let Some(pixels) = &report.screenshot {
            self.client.save_screenshot(pixels, report.size.0, report.size.1);
        }
        self.renderer.recycle(report.commands);
    }

    /// Runs a logic tick and tells the benchmark. Returns true if the benchmark ended, which quits the client.
    fn logic_tick(&mut self) -> bool {
        let now = Instant::now();
        let gap = now.saturating_duration_since(self.last_logic_tick);
        if gap > rustora_launch::net_client::DIAGNOSTIC_GAP {
            log::warn!(target: "client", "No logic tick ran for {:.1} s.", gap.as_secs_f64());
        }
        self.last_logic_tick = now;
        self.client.logic_tick();
        if let Some(bench) = &mut self.bench
            && bench.after_logic_tick(self.client.running_world_tick(), self.idle, self.client.world_busy(), || {
                self.client.speed_state()
            })
        {
            if let Some((x, y)) = self.client.view_center() {
                println!("BENCH view center {x},{y}");
            }
            self.quit = true;
            return true;
        }
        false
    }

    /// Tells the main thread the `Graphics.VSync` setting when it changed, like `Renderer.SetVSyncEnabled`. Returns
    /// whether the presents wait for the vertical sync.
    fn apply_vsync(&mut self) -> VSync {
        let wanted = self.vsync_allowed && self.client.vsync_setting();
        if self.vsync_sent != Some(wanted) {
            self.vsync_sent = Some(wanted);
            self.link.send(ToMain::VSync(wanted));
        }
        match (wanted, self.vsync_optional) {
            (true, _) => VSync::On,
            (false, true) => VSync::Off,
            (false, false) => VSync::Forced,
        }
    }

    /// One pass of `Game.Loop`: at most one logic tick and at most one frame, when they are due. A tick waits while
    /// a frame waits to get into the queue. While the window is hidden, the logic runs on without frames.
    pub fn pass(&mut self) {
        self.flush_motion();
        self.open_links();
        self.enqueue_waiting();
        let logic_interval = Duration::from_millis(self.client.logic_interval() as u64);
        let render_interval = Duration::from_millis(self.client.render_interval() as u64);
        let frame_skip = self.client.frame_skip();
        let vsync = self.apply_vsync();
        let now = Instant::now();
        if now > self.next_logic + logic_interval {
            self.last_behind = Some(now);
        }
        let reason = if self.client.unthrottled() {
            Some("Maximum speed")
        } else {
            self.last_behind
                .filter(|t| now.saturating_duration_since(*t) < BEHIND_WINDOW)
                .map(|_| "Ticks behind")
        };
        let forced = reason.map(|r| {
            let interval = if frame_skip {
                self.client.frame_skip_max_interval()
            } else {
                MAX_RENDER_INTERVAL
            };
            (r, 1.0 / interval.max(render_interval).as_secs_f64())
        });
        rustora_ui::perf_stats::set_frame_limits(self.client.frame_limits(vsync, self.refresh_hz, forced));
        if now.saturating_duration_since(self.next_logic) > MAX_LOGIC_BEHIND {
            self.next_logic = now;
        }
        if self.suspended {
            self.render_before_next_tick = false;
        }
        if now >= self.next_logic.min(self.next_render) {
            let force_render = self.render_before_next_tick || now >= self.forced_next_render;
            let mut ticked = false;
            if self.waiting.is_none() && now >= self.next_logic && !self.render_before_next_tick {
                self.next_logic = if self.client.unthrottled() {
                    now
                } else {
                    self.next_logic + logic_interval
                };
                if self.logic_tick() {
                    return;
                }
                self.render_before_next_tick = !frame_skip && self.client.renders_every_tick();
                ticked = true;
            }
            let have_time = now < self.next_logic;
            let time_to_render = now >= self.next_render;
            let mut rendered = false;
            if !self.suspended && self.waiting.is_none() && ((time_to_render && have_time && self.queue.has_room()) || force_render) {
                self.next_render = now + render_interval;
                let max_interval = if frame_skip {
                    self.client.frame_skip_max_interval()
                } else {
                    MAX_RENDER_INTERVAL
                };
                self.forced_next_render = now + max_interval.max(render_interval);
                self.render();
                self.render_before_next_tick = false;
                rendered = true;
            }
            if self.suspended && time_to_render {
                self.next_render = now + render_interval;
            }
            if ticked && !rendered && !self.suspended && frame_skip {
                self.send_uploads();
                if let Some(bench) = &mut self.bench {
                    bench.skipped_build();
                }
            }
        }
        if self.client.ui.requests.iter().any(|r| matches!(r, AppRequest::Quit)) {
            self.quit = true;
        }
    }
}

/// The pixel doubling of the hardware cursors for the `CursorDouble` setting and the scale of the window system.
fn cursor_scale(cursor_double: bool, window_scale: f64) -> u16 {
    let native = if window_scale > 1.5 { 2 } else { 1 };
    if cursor_double { 2 * native } else { native }
}

/// Prepares and records one frame of `client` for a window of `size` pixels.
fn build_frame(client: &mut Client, renderer: &mut Renderer, size: (u32, u32)) -> Frame {
    client.prepare(renderer, size);
    client.render(renderer, size);
    Frame {
        commands: renderer.take_frame(),
        size,
        screenshot: std::mem::take(&mut client.screenshot_requested),
    }
}

fn char_key_name(c: char) -> Option<&'static str> {
    Some(match c {
        ' ' => "SPACE",
        '!' => "EXCLAIM",
        '"' => "QUOTEDBL",
        '#' => "HASH",
        '%' => "PERCENT",
        '$' => "DOLLAR",
        '&' => "AMPERSAND",
        '\'' => "QUOTE",
        '(' => "LEFTPAREN",
        ')' => "RIGHTPAREN",
        '*' => "ASTERISK",
        '+' => "PLUS",
        ',' => "COMMA",
        '-' => "MINUS",
        '.' => "PERIOD",
        '/' => "SLASH",
        ':' => "COLON",
        ';' => "SEMICOLON",
        '<' => "LESS",
        '=' => "EQUALS",
        '>' => "GREATER",
        '?' => "QUESTION",
        '@' => "AT",
        '[' => "LEFTBRACKET",
        '\\' => "BACKSLASH",
        ']' => "RIGHTBRACKET",
        '^' => "CARET",
        '_' => "UNDERSCORE",
        '`' => "BACKQUOTE",
        _ => return None,
    })
}

fn named_key_name(key: NamedKey, location: KeyLocation) -> Option<&'static str> {
    let right = location == KeyLocation::Right;
    Some(match key {
        NamedKey::Enter if location == KeyLocation::Numpad => "KP_ENTER",
        NamedKey::Enter => "RETURN",
        NamedKey::Escape => "ESCAPE",
        NamedKey::Backspace => "BACKSPACE",
        NamedKey::Tab => "TAB",
        NamedKey::Space => "SPACE",
        NamedKey::CapsLock => "CAPSLOCK",
        NamedKey::PrintScreen => "PRINTSCREEN",
        NamedKey::ScrollLock => "SCROLLLOCK",
        NamedKey::Pause => "PAUSE",
        NamedKey::Insert => "INSERT",
        NamedKey::Home => "HOME",
        NamedKey::PageUp => "PAGEUP",
        NamedKey::Delete => "DELETE",
        NamedKey::End => "END",
        NamedKey::PageDown => "PAGEDOWN",
        NamedKey::ArrowRight => "RIGHT",
        NamedKey::ArrowLeft => "LEFT",
        NamedKey::ArrowDown => "DOWN",
        NamedKey::ArrowUp => "UP",
        NamedKey::NumLock => "NUMLOCKCLEAR",
        NamedKey::Control if right => "RCTRL",
        NamedKey::Control => "LCTRL",
        NamedKey::Shift if right => "RSHIFT",
        NamedKey::Shift => "LSHIFT",
        NamedKey::Alt if right => "RALT",
        NamedKey::Alt => "LALT",
        NamedKey::Super if right => "RGUI",
        NamedKey::Super => "LGUI",
        NamedKey::F1 => "F1",
        NamedKey::F2 => "F2",
        NamedKey::F3 => "F3",
        NamedKey::F4 => "F4",
        NamedKey::F5 => "F5",
        NamedKey::F6 => "F6",
        NamedKey::F7 => "F7",
        NamedKey::F8 => "F8",
        NamedKey::F9 => "F9",
        NamedKey::F10 => "F10",
        NamedKey::F11 => "F11",
        NamedKey::F12 => "F12",
        NamedKey::AudioVolumeMute => "MUTE",
        NamedKey::AudioVolumeUp => "VOLUMEUP",
        NamedKey::AudioVolumeDown => "VOLUMEDOWN",
        NamedKey::MediaTrackNext => "AUDIONEXT",
        NamedKey::MediaTrackPrevious => "AUDIOPREV",
        NamedKey::MediaStop => "AUDIOSTOP",
        NamedKey::MediaPlayPause => "AUDIOPLAY",
        _ => return None,
    })
}

fn numpad_char_name(c: char) -> Option<String> {
    Some(match c {
        '0'..='9' => format!("KP_{c}"),
        '/' => "KP_DIVIDE".into(),
        '*' => "KP_MULTIPLY".into(),
        '-' => "KP_MINUS".into(),
        '+' => "KP_PLUS".into(),
        '.' => "KP_PERIOD".into(),
        '=' => "KP_EQUALS".into(),
        _ => return None,
    })
}

/// Names a key as the `Keycode` enum does. A character without a name becomes its code point, which `Hotkey.TryParse`
/// accepts too. Letters and digits ignore the shift state, as SDL key symbols do.
fn key_name(key: &Key, location: KeyLocation) -> Option<String> {
    match key {
        Key::Named(named) => named_key_name(*named, location).map(str::to_string),
        Key::Character(text) => {
            let c = text.chars().next()?;
            if location == KeyLocation::Numpad
                && let Some(name) = numpad_char_name(c)
            {
                return Some(name);
            }
            Some(match c {
                'a'..='z' | 'A'..='Z' => c.to_ascii_uppercase().to_string(),
                '0'..='9' => format!("NUMBER_{c}"),
                _ => char_key_name(c).map_or_else(|| (c as u32).to_string(), str::to_string),
            })
        }
        _ => None,
    }
}

fn to_modifiers(state: ModifiersState) -> Modifiers {
    Modifiers {
        shift: state.shift_key(),
        ctrl: state.control_key(),
        alt: state.alt_key(),
        meta: state.super_key(),
    }
}

/// The key of `event` as if no modifier was held.
#[cfg(not(target_arch = "wasm32"))]
fn key_without_modifiers(event: &KeyEvent) -> Key {
    event.key_without_modifiers()
}

/// The key of `event` as if no modifier was held. Browsers report the key with the modifiers only, so a character
/// key goes to lower case.
#[cfg(target_arch = "wasm32")]
fn key_without_modifiers(event: &KeyEvent) -> Key {
    match &event.logical_key {
        Key::Character(c) => Key::Character(c.to_lowercase().into()),
        key => key.clone(),
    }
}

/// The text that `event` enters.
#[cfg(not(target_arch = "wasm32"))]
fn text_with_all_modifiers(event: &KeyEvent) -> Option<&str> {
    event.text_with_all_modifiers()
}

/// The text that `event` enters.
#[cfg(target_arch = "wasm32")]
fn text_with_all_modifiers(event: &KeyEvent) -> Option<&str> {
    event.text.as_deref()
}

#[cfg(test)]
mod tests {
    use winit::keyboard::SmolStr;

    use super::*;

    fn character(text: &str, location: KeyLocation) -> Option<String> {
        key_name(&Key::Character(SmolStr::new(text)), location)
    }

    #[test]
    fn names_keys_as_the_keycode_enum() {
        assert_eq!(character("a", KeyLocation::Standard).as_deref(), Some("A"));
        assert_eq!(character("7", KeyLocation::Standard).as_deref(), Some("NUMBER_7"));
        assert_eq!(character("7", KeyLocation::Numpad).as_deref(), Some("KP_7"));
        assert_eq!(character("-", KeyLocation::Standard).as_deref(), Some("MINUS"));
        assert_eq!(character("ä", KeyLocation::Standard).as_deref(), Some("228"));
        assert_eq!(
            key_name(&Key::Named(NamedKey::Enter), KeyLocation::Standard).as_deref(),
            Some("RETURN")
        );
        assert_eq!(
            key_name(&Key::Named(NamedKey::Enter), KeyLocation::Numpad).as_deref(),
            Some("KP_ENTER")
        );
        assert_eq!(
            key_name(&Key::Named(NamedKey::Shift), KeyLocation::Right).as_deref(),
            Some("RSHIFT")
        );
    }
}
