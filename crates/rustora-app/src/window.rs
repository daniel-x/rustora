// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The client window on the main thread: the winit event loop, the window, the surface, the GPU, the hardware cursors
//! of `Sdl2PlatformWindow` and the links. It forwards the window events to the simulation thread of
//! [`crate::game_loop`] and presents the frames that come back. Without threads, as in the browser, or with the
//! `Launch.InlineSim=True` argument, the simulation runs its passes inside the event loop instead.

use rustora_core::hash::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;
use web_time::Instant;

use rustora_client::settings::{Settings, WindowMode};
use rustora_render::{GpuBackend, wgpu};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, AsyncRequestSerial, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{CustomCursor, Fullscreen, Window, WindowId};

use crate::frames::{FrameQueue, Presented, Skip, Surface};
use crate::game_loop::{CursorChange, GameLoop, ShownCursor, Start, ToMain, ToSim, Wake};

/// A requested redraw that has not come after this time means that the window system does not let the window draw,
/// like Wayland for a hidden window, which sends no frame callbacks. The frames then only upload until it draws.
const REDRAW_STALL: Duration = Duration::from_millis(100);
/// How often a stalled redraw is requested again.
const STALLED_REDRAW_INTERVAL: Duration = Duration::from_millis(100);
/// How long a link waits for an activation token of the window system before it opens without one.
const ACTIVATION_TOKEN_WAIT: Duration = Duration::from_secs(1);

/// Asks the window system for an activation token, which X11 and Wayland deliver with `ActivationTokenDone`.
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
fn request_activation_token(window: &Window) -> Option<AsyncRequestSerial> {
    use winit::platform::startup_notify::WindowExtStartupNotify;
    window.request_activation_token().ok()
}

/// Other systems let the browser come to the front without a token.
#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
)))]
fn request_activation_token(_window: &Window) -> Option<AsyncRequestSerial> {
    None
}

struct Gpu {
    window: Arc<Window>,
    surface: Surface,
    /// The surface offers a present mode without vertical sync.
    vsync_optional: bool,
}

impl Gpu {
    /// The presents wait for the vertical sync. Only then the redraws wait for the frame callbacks of the window system,
    /// which winit's `pre_present_notify` asks for: on Wayland they come at the refresh rate of the display, and the frame
    /// rate without vertical sync would stay at that rate.
    fn waits_for_vsync(&self) -> bool {
        self.surface.config.present_mode == wgpu::PresentMode::Fifo || !self.vsync_optional
    }
}

/// The present mode with or without vertical sync. With it, the presents wait like OpenRA's swap interval 1; without
/// it, wgpu takes `Immediate`, else `Mailbox`, else `Fifo`.
fn present_mode(vsync: bool) -> wgpu::PresentMode {
    if vsync {
        wgpu::PresentMode::Fifo
    } else {
        wgpu::PresentMode::AutoNoVsync
    }
}

/// The simulation and the channel of its messages to the main thread.
struct Sim {
    rx: Receiver<ToMain>,
    runner: Runner,
}

/// Where the simulation runs.
enum Runner {
    /// On a thread of its own, which takes the messages of the main thread through a channel.
    #[cfg(not(target_arch = "wasm32"))]
    Thread {
        tx: std::sync::mpsc::Sender<ToSim>,
        thread: std::thread::JoinHandle<()>,
    },
    /// In passes inside the event loop of the main thread.
    Inline(Box<GameLoop>),
}

struct App {
    engine: PathBuf,
    support: String,
    args: Vec<String>,
    proxy: EventLoopProxy<Wake>,
    size: (u32, u32),
    fullscreen: Option<Fullscreen>,
    /// The benchmark runs without vertical sync.
    no_vsync: bool,
    gpu: Option<Gpu>,
    /// The window and its graphics connection were requested.
    gpu_requested: bool,
    /// The graphics connection that a browser hands out asynchronously.
    #[cfg(target_arch = "wasm32")]
    arriving_gpu: std::rc::Rc<std::cell::RefCell<Option<Gpu>>>,
    sim: Option<Sim>,
    /// The frames that wait for the next redraw.
    queue: FrameQueue,
    suspended: bool,
    /// When the redraw that the window waits for was requested.
    redraw_requested: Option<Instant>,
    /// When a stalled redraw is requested again.
    forced_redraw: Instant,
    /// The time spent in the event handlers since the last report to the simulation thread.
    busy: Duration,
    /// The mod cursor frames that the simulation thread sent.
    hardware_cursors: HashMap<(String, usize), CustomCursor>,
    /// The links that wait for an activation token of the window system, with the time they were requested.
    links_awaiting_token: Vec<(AsyncRequestSerial, String, Instant)>,
}

/// Opens the client window. Without an explicit `size`, the window follows the `Graphics.Mode` setting like
/// OpenRA: fullscreen modes cover the monitor, windowed mode uses `Graphics.WindowedSize`. Runs until the window
/// closes or the client quits; in a browser it returns at once and the page runs the event loop.
pub fn run(engine: &Path, support: &str, size: Option<(u32, u32)>, args: &[String]) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        rustora_core::log_channels::init(Path::new(support), rustora_core::log_channels::CLIENT_CHANNELS);
        rustora_core::log_channels::install_panic_hook(Path::new(support));
    }
    let event_loop = EventLoop::<Wake>::with_user_event().build().expect("event loop");
    let launcher = Launcher {
        engine: engine.to_path_buf(),
        support: support.to_string(),
        size,
        args: args.to_vec(),
        proxy: event_loop.create_proxy(),
        app: None,
    };
    #[cfg(target_arch = "wasm32")]
    winit::platform::web::EventLoopExtWebSys::spawn_app(event_loop, launcher);
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut launcher = launcher;
        event_loop.run_app(&mut launcher).expect("run event loop");
        if let Some(app) = launcher.app.take() {
            app.shut_down();
        }
    }
    log::logger().flush();
}

/// Creates the `App` once the event loop can report the monitor size, then forwards all events to it.
struct Launcher {
    engine: PathBuf,
    support: String,
    size: Option<(u32, u32)>,
    args: Vec<String>,
    proxy: EventLoopProxy<Wake>,
    app: Option<App>,
}

impl Launcher {
    fn window_layout(&self, el: &ActiveEventLoop) -> ((u32, u32), Option<Fullscreen>) {
        if let Some(size) = self.size {
            return (size, None);
        }
        let graphics = Settings::load(Path::new(&self.support).join("settings.yaml"), &self.args).graphics;
        let windowed = (graphics.windowed_size.0.max(1) as u32, graphics.windowed_size.1.max(1) as u32);
        let Some(monitor) = el.primary_monitor().or_else(|| el.available_monitors().next()) else {
            return (windowed, None);
        };
        let desktop = (monitor.size().width, monitor.size().height);
        match graphics.mode {
            WindowMode::Windowed => (windowed, None),
            WindowMode::PseudoFullscreen => (desktop, Some(Fullscreen::Borderless(Some(monitor)))),
            WindowMode::Fullscreen => {
                let wanted = (graphics.fullscreen_size.0 as u32, graphics.fullscreen_size.1 as u32);
                let mode = monitor
                    .video_modes()
                    .filter(|m| (m.size().width, m.size().height) == wanted)
                    .max_by_key(|m| (m.bit_depth(), m.refresh_rate_millihertz()));
                match mode {
                    Some(m) => (wanted, Some(Fullscreen::Exclusive(m))),
                    None => (desktop, Some(Fullscreen::Borderless(Some(monitor)))),
                }
            }
        }
    }
}

impl Launcher {
    /// Runs `handle` on the app and adds its time to the busy time of the main thread.
    fn timed(&mut self, handle: impl FnOnce(&mut App)) {
        if let Some(app) = self.app.as_mut() {
            let start = Instant::now();
            handle(app);
            app.busy += start.elapsed();
        }
    }
}

impl ApplicationHandler<Wake> for Launcher {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.app.is_none() {
            let (size, fullscreen) = self.window_layout(el);
            self.app = Some(App {
                engine: self.engine.clone(),
                support: self.support.clone(),
                args: self.args.clone(),
                proxy: self.proxy.clone(),
                size,
                fullscreen,
                no_vsync: self.args.iter().any(|a| a.starts_with("Launch.BenchTicks="))
                    && !self.args.iter().any(|a| a.eq_ignore_ascii_case("Launch.BenchRealtime=True")),
                gpu: None,
                gpu_requested: false,
                #[cfg(target_arch = "wasm32")]
                arriving_gpu: Default::default(),
                sim: None,
                queue: FrameQueue::default(),
                suspended: false,
                redraw_requested: None,
                forced_redraw: Instant::now(),
                busy: Duration::ZERO,
                hardware_cursors: HashMap::default(),
                links_awaiting_token: Vec::new(),
            });
        }
        self.timed(|app| app.resumed(el));
    }

    fn user_event(&mut self, el: &ActiveEventLoop, _event: Wake) {
        self.timed(|app| app.receive(el));
    }

    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        self.timed(|app| app.window_event(el, id, event));
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        self.timed(|app| app.about_to_wait(el));
    }
}

/// Creates the window. In a browser, its canvas goes at the end of the page body, and the style of the page sets its
/// size.
fn create_window(el: &ActiveEventLoop, size: (u32, u32), fullscreen: Option<Fullscreen>) -> Arc<Window> {
    let attributes = Window::default_attributes().with_title("rustora");
    #[cfg(not(target_arch = "wasm32"))]
    let attributes = attributes
        .with_resizable(false)
        .with_fullscreen(fullscreen)
        .with_inner_size(winit::dpi::PhysicalSize::new(size.0, size.1));
    #[cfg(target_arch = "wasm32")]
    let attributes = {
        let _ = (size, fullscreen);
        winit::platform::web::WindowAttributesExtWebSys::with_append(attributes, true)
    };
    Arc::new(el.create_window(attributes).expect("create window"))
}

/// Shows `cursor` on `window`, or hides the cursor. A browser does it after the current event: winit holds the canvas
/// while it reports a resize, also to the handlers that run in that report, and a cursor change needs the canvas.
fn show_cursor(window: &Arc<Window>, cursor: Option<winit::window::Cursor>) {
    let window = window.clone();
    let apply = move || match cursor {
        Some(cursor) => {
            window.set_cursor(cursor);
            window.set_cursor_visible(true);
        }
        None => window.set_cursor_visible(false),
    };
    #[cfg(not(target_arch = "wasm32"))]
    apply();
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move { apply() });
}

/// Connects the graphics device to the surface of `window`. A browser without a WebGPU adapter gets WebGL2. The
/// argument `Launch.Gpu=<backends>` limits the backends to a comma separated list of wgpu names, e.g. `gl` for
/// WebGL2 in a browser or `vulkan` natively. Validation errors of the device are logged instead of ending the game.
async fn connect_gpu(descriptor: wgpu::InstanceDescriptor, window: Arc<Window>, no_vsync: bool) -> Gpu {
    let instance = wgpu::util::new_instance_with_webgpu_detection(descriptor).await;
    let surface = instance.create_surface(window.clone()).expect("create surface");
    let adapter = instance
        .request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        })
        .await
        .expect("graphics adapter");
    let info = adapter.get_info();
    log::info!(
        "Graphics: {:?} on {} ({:?}, vendor {:#06x}, device {:#06x}), driver {} {}",
        info.backend,
        info.name,
        info.device_type,
        info.vendor,
        info.device,
        info.driver,
        info.driver_info
    );
    #[cfg(not(target_arch = "wasm32"))]
    let limits = wgpu::Limits::default();
    #[cfg(target_arch = "wasm32")]
    let limits = wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits());
    let descriptor = wgpu::DeviceDescriptor {
        required_limits: limits,
        ..Default::default()
    };
    let (device, queue) = adapter.request_device(&descriptor).await.expect("graphics device");
    device.on_uncaptured_error(Arc::new(|e: wgpu::Error| log::error!("Graphics error: {e}")));
    let size = window.inner_size();
    let mut config = surface
        .get_default_config(&adapter, size.width.max(1), size.height.max(1))
        .expect("surface config");
    let caps = surface.get_capabilities(&adapter);
    config.format = caps.formats.iter().copied().find(|f| !f.is_srgb()).unwrap_or(config.format);
    config.present_mode = present_mode(!no_vsync);
    let vsync_optional = caps
        .present_modes
        .iter()
        .any(|m| matches!(m, wgpu::PresentMode::Immediate | wgpu::PresentMode::Mailbox));
    surface.configure(&device, &config);
    let backend = GpuBackend::new(device, queue, config.format);
    Gpu {
        window,
        surface: Surface { surface, config, backend },
        vsync_optional,
    }
}

impl App {
    /// Creates the window and starts its graphics connection. Natively it is ready at once; in a browser it
    /// arrives later through [`App::take_arriving_gpu`].
    fn create_gpu(&mut self, el: &ActiveEventLoop) {
        let window = create_window(el, self.size, self.fullscreen.clone());
        let mut descriptor = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(el.owned_display_handle()));
        if let Some(list) = self.args.iter().find_map(|a| a.strip_prefix("Launch.Gpu=")) {
            descriptor.backends = wgpu::Backends::from_comma_list(list);
        }
        let connect = connect_gpu(descriptor, window, self.no_vsync);
        #[cfg(not(target_arch = "wasm32"))]
        self.gpu_ready(rustora_render::pollster_block_on(connect));
        #[cfg(target_arch = "wasm32")]
        {
            let (arriving, proxy) = (self.arriving_gpu.clone(), self.proxy.clone());
            wasm_bindgen_futures::spawn_local(async move {
                *arriving.borrow_mut() = Some(connect.await);
                let _ = proxy.send_event(Wake);
            });
        }
    }

    /// Takes the graphics connection once it arrived.
    #[cfg(target_arch = "wasm32")]
    fn take_arriving_gpu(&mut self) {
        let arrived = self.arriving_gpu.borrow_mut().take();
        if let Some(gpu) = arrived {
            self.gpu_ready(gpu);
        }
    }

    /// Shows a black frame and starts the simulation. In a browser the game takes the size of the canvas, and it
    /// starts with the first resize if the page has not laid out the canvas yet.
    fn gpu_ready(&mut self, mut gpu: Gpu) {
        let window = gpu.window.clone();
        #[cfg(target_arch = "wasm32")]
        {
            let size = window.inner_size();
            let s = &mut gpu.surface;
            if size.width > 1 && size.height > 1 && (size.width, size.height) != (s.config.width, s.config.height) {
                s.config.width = size.width;
                s.config.height = size.height;
                s.surface.configure(&s.backend.device, &s.config);
            }
        }
        gpu.surface.present_black(|| window.pre_present_notify());
        self.gpu = Some(gpu);
        #[cfg(target_arch = "wasm32")]
        self.start_sim_at_canvas_size();
        #[cfg(not(target_arch = "wasm32"))]
        self.start_sim();
    }

    /// Starts the simulation at the size of the canvas once it has one. It runs in `about_to_wait`: during a resize
    /// event winit still holds the canvas, which the start asks for its scale factor.
    #[cfg(target_arch = "wasm32")]
    fn start_sim_at_canvas_size(&mut self) {
        let Some(gpu) = &self.gpu else { return };
        let size = (gpu.surface.config.width, gpu.surface.config.height);
        if self.sim.is_none() && size.0 > 1 && size.1 > 1 {
            self.size = size;
            self.start_sim();
        }
    }

    /// Starts the simulation once the window exists.
    fn start_sim(&mut self) {
        let Some(gpu) = &self.gpu else { return };
        let (sim_tx, rx) = channel();
        let start = Start {
            engine: self.engine.clone(),
            support: self.support.clone(),
            size: self.size,
            window_size: (gpu.surface.config.width, gpu.surface.config.height),
            scale_factor: gpu.window.scale_factor(),
            vsync: !self.no_vsync,
            vsync_optional: gpu.vsync_optional,
            refresh_hz: gpu
                .window
                .current_monitor()
                .and_then(|m| m.refresh_rate_millihertz())
                .map(|mhz| f64::from(mhz) / 1000.0),
            args: self.args.clone(),
            queue: self.queue.clone(),
        };
        #[cfg(not(target_arch = "wasm32"))]
        if !self.args.iter().any(|a| a.eq_ignore_ascii_case("Launch.InlineSim=True")) {
            let (tx, sim_rx) = channel();
            let thread = crate::game_loop::spawn(start, sim_rx, sim_tx, self.proxy.clone());
            self.sim = Some(Sim {
                rx,
                runner: Runner::Thread { tx, thread },
            });
            return;
        }
        let game_loop = crate::game_loop::build(start, sim_tx, self.proxy.clone());
        self.sim = Some(Sim {
            rx,
            runner: Runner::Inline(Box::new(game_loop)),
        });
    }

    fn send(&mut self, message: ToSim) {
        match self.sim.as_mut().map(|sim| &mut sim.runner) {
            #[cfg(not(target_arch = "wasm32"))]
            Some(Runner::Thread { tx, .. }) => {
                let _ = tx.send(message);
            }
            Some(Runner::Inline(game_loop)) => game_loop.handle(message),
            None => {}
        }
    }

    /// Runs a pass of an inline simulation. Returns the time of its next pass, or `None` for a simulation thread.
    fn step_inline(&mut self, el: &ActiveEventLoop) -> Option<Instant> {
        let Some(Sim {
            runner: Runner::Inline(game_loop),
            ..
        }) = self.sim.as_mut()
        else {
            return None;
        };
        if game_loop.quits() {
            return None;
        }
        game_loop.pass();
        if game_loop.quits() {
            el.exit();
        }
        let wake = game_loop.next_wake();
        self.receive(el);
        Some(wake)
    }

    /// Reports a frame to the simulation thread, with the busy time of the main thread since the last report.
    fn report(&mut self, mut report: Presented) {
        report.main_busy = std::mem::take(&mut self.busy);
        self.send(ToSim::Presented(report));
    }

    /// `Renderer.SetVSyncEnabled`: configures the surface anew when the present mode changes.
    fn set_vsync(&mut self, on: bool) {
        let Some(gpu) = self.gpu.as_mut() else { return };
        let s = &mut gpu.surface;
        let mode = present_mode(on && !self.no_vsync);
        if s.config.present_mode != mode {
            s.config.present_mode = mode;
            s.surface.configure(&s.backend.device, &s.config);
        }
    }

    /// Takes the messages of the simulation thread.
    fn receive(&mut self, el: &ActiveEventLoop) {
        #[cfg(target_arch = "wasm32")]
        self.take_arriving_gpu();
        let Some(sim) = &self.sim else { return };
        let messages: Vec<ToMain> = sim.rx.try_iter().collect();
        for message in messages {
            match message {
                ToMain::Cursor(change) => self.change_cursor(el, change),
                ToMain::OpenUrl(url) => self.open_link(url),
                ToMain::VSync(on) => self.set_vsync(on),
                ToMain::Quit => el.exit(),
            }
        }
        if self.queue.is_empty() {
            return;
        }
        match &self.gpu {
            Some(gpu) if !self.suspended => {
                gpu.window.request_redraw();
                self.redraw_requested.get_or_insert_with(Instant::now);
            }
            _ => self.skip_frames(Skip::Hidden),
        }
    }

    fn change_cursor(&mut self, el: &ActiveEventLoop, change: CursorChange) {
        let Some(gpu) = &self.gpu else { return };
        match change {
            CursorChange::Reset => self.hardware_cursors.clear(),
            CursorChange::Image { key, image } => {
                let source = CustomCursor::from_rgba(image.rgba, image.width, image.height, image.hotspot.0, image.hotspot.1)
                    .expect("valid cursor image");
                self.hardware_cursors.insert(key, el.create_custom_cursor(source));
            }
            CursorChange::Show(ShownCursor::Hidden) => show_cursor(&gpu.window, None),
            CursorChange::Show(ShownCursor::Link) => {
                show_cursor(&gpu.window, Some(winit::window::CursorIcon::Pointer.into()));
            }
            CursorChange::Show(ShownCursor::Mod(name, frame)) => {
                if let Some(cursor) = self.hardware_cursors.get(&(name, frame)) {
                    show_cursor(&gpu.window, Some(cursor.clone().into()));
                }
            }
        }
    }

    /// Opens a link. Where the window system hands out activation tokens, the link waits for one, so that the browser
    /// may come to the front; without a token after [`ACTIVATION_TOKEN_WAIT`], it opens anyway.
    fn open_link(&mut self, url: String) {
        match self.gpu.as_ref().and_then(|gpu| request_activation_token(&gpu.window)) {
            Some(serial) => self.links_awaiting_token.push((serial, url, Instant::now())),
            None => rustora_ui::links::open(&url),
        }
    }

    /// Opens the links that waited for an activation token for [`ACTIVATION_TOKEN_WAIT`] without one.
    fn open_overdue_links(&mut self, now: Instant) {
        self.links_awaiting_token.retain(|(_, url, requested)| {
            let waiting = now.duration_since(*requested) < ACTIVATION_TOKEN_WAIT;
            if !waiting {
                rustora_ui::links::open(url);
            }
            waiting
        });
    }

    /// Runs only the uploads of all waiting frames and reports them to the simulation thread as skipped for `reason`.
    fn skip_frames(&mut self, reason: Skip) {
        while let Some(frame) = self.queue.pop() {
            let Some(gpu) = self.gpu.as_mut() else { return };
            let report = gpu.surface.skip(frame, reason);
            self.report(report);
        }
    }

    /// Takes the oldest waiting frame out of the queue and draws it. A frame without draws only uploads, and the next
    /// one is taken. The simulation thread learns at once that the queue has room, and the next redraw takes the next
    /// frame.
    fn render(&mut self) {
        self.redraw_requested = None;
        let frame = loop {
            let Some(frame) = self.queue.pop() else { return };
            self.send(ToSim::FrameTaken);
            let Some(gpu) = self.gpu.as_mut() else { return };
            if frame.commands.has_draws() {
                break frame;
            }
            let report = gpu.surface.skip(frame, Skip::NoDraws);
            self.report(report);
        };
        let Some(gpu) = self.gpu.as_mut() else { return };
        let window = gpu.window.clone();
        let vsync = gpu.waits_for_vsync();
        let report = gpu.surface.present(frame, || {
            if vsync {
                window.pre_present_notify();
            }
        });
        if !self.queue.is_empty() {
            window.request_redraw();
            self.redraw_requested = Some(Instant::now());
        }
        self.report(report);
    }

    /// Tells the simulation thread to quit and waits for it. A panic of the simulation thread goes on here.
    #[cfg(not(target_arch = "wasm32"))]
    fn shut_down(mut self) {
        let Some(sim) = self.sim.take() else { return };
        match sim.runner {
            Runner::Thread { tx, thread } => {
                let _ = tx.send(ToSim::Quit);
                drop(sim.rx);
                if let Err(panic) = thread.join() {
                    std::panic::resume_unwind(panic);
                }
            }
            Runner::Inline(_) => {}
        }
    }
}

impl App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.gpu.is_none() && !self.gpu_requested {
            self.gpu_requested = true;
            self.create_gpu(el);
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Resized(size) => {
                if let Some(gpu) = self.gpu.as_mut() {
                    let s = &mut gpu.surface;
                    s.config.width = size.width.max(1);
                    s.config.height = size.height.max(1);
                    s.surface.configure(&s.backend.device, &s.config);
                    let size = (s.config.width, s.config.height);
                    self.send(ToSim::Resized(size));
                }
            }
            WindowEvent::Occluded(occluded) => {
                self.suspended = occluded;
                self.send(ToSim::Occluded(occluded));
            }
            WindowEvent::RedrawRequested => self.render(),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => self.send(ToSim::ScaleFactor(scale_factor)),
            WindowEvent::ActivationTokenDone { serial, token } => {
                if let Some(i) = self.links_awaiting_token.iter().position(|(s, _, _)| *s == serial) {
                    let (_, url, _) = self.links_awaiting_token.remove(i);
                    rustora_ui::links::open_with_activation_token(&url, &token.into_raw());
                }
            }
            WindowEvent::ModifiersChanged(_)
            | WindowEvent::CursorMoved { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::KeyboardInput { .. }
            | WindowEvent::Focused(_) => self.send(ToSim::Window(event)),
            _ => {}
        }
    }

    /// While the window is hidden or its redraws stall, the waiting frames only upload, so that the simulation
    /// thread runs on; a stalled redraw is requested again every [`STALLED_REDRAW_INTERVAL`]. Links that waited too long
    /// for an activation token open.
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        #[cfg(target_arch = "wasm32")]
        self.start_sim_at_canvas_size();
        let sim_wake = self.step_inline(el);
        let now = Instant::now();
        self.open_overdue_links(now);
        let redraw_stalled = self.redraw_requested.is_some_and(|t| now.duration_since(t) > REDRAW_STALL);
        if self.suspended {
            self.skip_frames(Skip::Hidden);
        } else if redraw_stalled {
            self.skip_frames(Skip::Stalled);
        }
        if redraw_stalled
            && now >= self.forced_redraw
            && let Some(gpu) = &self.gpu
        {
            self.forced_redraw = now + STALLED_REDRAW_INTERVAL;
            gpu.window.request_redraw();
        }
        let redraw_wake = match self.redraw_requested {
            Some(t) if !redraw_stalled => Some(t + REDRAW_STALL),
            Some(_) => Some(self.forced_redraw),
            None => None,
        };
        let link_wake = self.links_awaiting_token.iter().map(|(_, _, t)| *t + ACTIVATION_TOKEN_WAIT).min();
        el.set_control_flow(match redraw_wake.into_iter().chain(link_wake).chain(sim_wake).min() {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        });
    }
}
