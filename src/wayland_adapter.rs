use crate::{
    WindowHandler,
    configure::WindowConf,
    skia_non_docs::SkiaWindowAdapter,
    slint_adapter::{ADAPTERS, QUIT_REQUESTED, SlintPlatform},
    wayland_adapter::{
        fractional_scaling::{
            FractionalScaleHandler, FractionalScaleState, delegate_fractional_scale,
        },
        viewporter::{Viewport, ViewporterState, delegate_viewporter},
        way_helper::{PointerState, set_config, set_event_sources},
    },
};
use i_slint_core::items::MouseCursor;
use i_slint_core::timers::TimerList;
use i_slint_renderer_skia::SkiaSharedContext;
use slint::platform::{WindowAdapter, WindowEvent};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm, delegate_touch,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{EventLoop, LoopHandle, ping::Ping},
        calloop_wayland_source::WaylandSource,
        client::{
            Connection, QueueHandle,
            globals::registry_queue_init,
            protocol::{wl_keyboard::WlKeyboard, wl_output, wl_shm, wl_surface},
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    seat::{SeatState, pointer::cursor_shape::CursorShapeManager},
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    error::Error,
    rc::Rc,
    sync::{Arc, Mutex, Once, atomic::Ordering},
};

mod fractional_scaling;
mod slint_to_wl_cursor_mapping;
mod viewporter;
mod way_helper;
mod win_impl;

static SET_SLINT_PLATFORM: Once = Once::new();

#[allow(clippy::type_complexity)]
pub(crate) type SlintTaskQueue = Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>;
pub(crate) type Qh = QueueHandle<AppData>;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// Slint task queue + wakeup handle, deliberately stored OUTSIDE `App`:
    /// the slint platform creates its event proxy during `set_platform()`,
    /// which happens *inside* `ensure_app()` while `APP` is already
    /// mutably borrowed.
    static SLINT_EVENTS: SlintTaskQueue = Arc::new(Mutex::new(Vec::new()));
    static SLINT_PING: RefCell<Option<Ping>> = const { RefCell::new(None) };
}

pub(crate) fn slint_task_queue() -> SlintTaskQueue {
    SLINT_EVENTS.with(|q| q.clone())
}

pub(crate) fn slint_ping() -> Ping {
    SLINT_PING.with(|p| {
        p.borrow()
            .as_ref()
            .expect("slint-layer-shell app must be initialized")
            .clone()
    })
}

struct App {
    event_loop: EventLoop<'static, AppData>,
    data: AppData,
    qh: Qh,
}

/// One shared Wayland application state for every window:
/// a single connection, a single event queue, a single calloop loop and one
/// set of bound globals. Each window only owns its surface-specific pieces.
pub(crate) struct AppData {
    pub(crate) shared: SharedStates,
    #[allow(clippy::type_complexity)]
    pub(crate) slint_events: SlintTaskQueue,
    pub(crate) windows: Vec<WaylandWindow>,
    /// Routes incoming events (keyed by wl_surface) to the owning window.
    pub(crate) surfaces: HashMap<wl_surface::WlSurface, usize>,
    pub(crate) keyboard_focus: Option<usize>,
}

pub(crate) struct SharedStates {
    pub(crate) registry_state: RegistryState,
    pub(crate) seat_state: SeatState,
    pub(crate) output_state: OutputState,
    pub(crate) compositor: CompositorState,
    pub(crate) layer_shell: LayerShell,
    pub(crate) shm: Shm,
    pub(crate) cursor_manager: CursorShapeManager,
    pub(crate) fractional_scale: FractionalScaleState,
    pub(crate) viewporter_state: ViewporterState,
    /// One Skia context shared by every window renderer.
    pub(crate) skia_ctx: SkiaSharedContext,
    pub(crate) monitors: HashMap<String, wl_output::WlOutput>,
    pub(crate) pointer_state: PointerState,
    pub(crate) keyboard_state: Option<WlKeyboard>,
}

/// Handle to a layer-shell surface and its Slint window.
///
/// Cloning is cheap (`Rc`); the window stays alive while any clone exists or
/// while it remains registered in the shared event loop.
#[derive(Clone)]
pub struct WaylandWindow(pub(crate) Rc<WaylandWindowInner>);

impl std::fmt::Debug for WaylandWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaylandWindow")
            .field("adapter", &self.0.adapter)
            .field("first_configure", &self.0.first_configure)
            .field("configured", &self.0.configured)
            .field("is_hidden", &self.0.is_hidden)
            .finish()
    }
}

pub(crate) struct WaylandWindowInner {
    pub(crate) id: usize,
    /// El buffer vive en el adaptador (`adapter.buffer`): así cualquier cambio
    /// de tamaño, venga de la UI (`WinHandle::set_size`) o de Slint, deja el
    /// canvas y el buffer adjunto en el mismo slot y tamaño (R3).
    pub(crate) adapter: Rc<SkiaWindowAdapter>,
    pub(crate) layer: LayerSurface,
    pub(crate) viewport: Viewport,
    pub(crate) config: RefCell<WindowConf>,
    pub(crate) input_region: Region,
    /// True si el cliente recortó la input region a mano: al redimensionar
    /// solo se rehace la región si sigue siendo la default (todo el surface).
    pub(crate) input_region_custom: Cell<bool>,
    pub(crate) opaque_region: Region,
    /// True when the viewport source/destination must be updated in the next
    /// commit that attaches a buffer. Updating it earlier is unsafe: a commit
    /// carrying the new source while the previous buffer is still attached
    /// raises `wp_viewport` `out_of_buffer`.
    pub(crate) viewport_dirty: Cell<bool>,
    pub(crate) first_configure: Cell<bool>,
    /// True once the layer surface received its first configure; buffers may
    /// only be attached afterwards (protocol requirement).
    pub(crate) configured: Cell<bool>,
    /// True while a committed frame awaits its `wl_surface.frame` ack. With a
    /// single reused SHM buffer, writing again before the ack races against the
    /// compositor still scanning the buffer out (tearing artifacts).
    pub(crate) frame_pending: Cell<bool>,
    pub(crate) natural_scroll: bool,
    pub(crate) is_hidden: Cell<bool>,
    pub(crate) loop_handle: LoopHandle<'static, AppData>,
    pub(crate) span: String,
    pub(crate) layer_name: String,
}

fn ensure_app() {
    APP.with_borrow_mut(|slot| {
        if slot.is_some() {
            return;
        }
        let conn =
            Connection::connect_to_env().expect("Failed to connect to the Wayland compositor");
        let (globals, mut event_queue) =
            registry_queue_init::<AppData>(&conn).expect("Failed to init the registry queue");
        let qh: Qh = event_queue.handle();

        let compositor =
            CompositorState::bind(&globals, &qh).expect("wl_compositor is not available");
        let layer_shell = LayerShell::bind(&globals, &qh).expect("layer shell is not available");
        let shm = Shm::bind(&globals, &qh).expect("wl_shm is not available");
        let cursor_manager =
            CursorShapeManager::bind(&globals, &qh).expect("cursor shape is not available");
        let fractional_scale =
            FractionalScaleState::bind(&globals, &qh).expect("Fractional Scale couldn't be set");
        let viewporter_state =
            ViewporterState::bind(&globals, &qh).expect("Couldn't set viewporter");

        let (slint_ping, ping_source) =
            smithay_client_toolkit::reexports::calloop::ping::make_ping()
                .expect("Failed to create the slint wakeup source");
        SLINT_PING.with(|p| *p.borrow_mut() = Some(slint_ping));

        let mut data = AppData {
            shared: SharedStates {
                registry_state: RegistryState::new(&globals),
                seat_state: SeatState::new(&globals, &qh),
                output_state: OutputState::new(&globals, &qh),
                compositor,
                layer_shell,
                shm,
                cursor_manager,
                fractional_scale,
                viewporter_state,
                skia_ctx: SkiaSharedContext::default(),
                monitors: HashMap::new(),
                pointer_state: PointerState {
                    pointer: None,
                    current_wayland_cursor: MouseCursor::Default,
                    last_cursor_enter_serial: None,
                },
                keyboard_state: None,
            },
            slint_events: slint_task_queue(),
            windows: Vec::new(),
            surfaces: HashMap::new(),
            keyboard_focus: None,
        };

        let event_loop: EventLoop<'static, AppData> =
            EventLoop::try_new().expect("Failed to initialize the event loop!");
        set_event_sources(event_loop.handle(), ping_source, qh.clone());

        // Discover outputs once with a single roundtrip.
        if event_queue.roundtrip(&mut data).is_ok() {
            let outputs: HashMap<String, wl_output::WlOutput> = data
                .shared
                .output_state
                .outputs()
                .filter_map(|output| {
                    let info = data.shared.output_state.info(&output)?;
                    Some((info.name?, output))
                })
                .collect();
            data.shared.monitors = outputs;
        } else {
            log::warn!("Initial roundtrip failed; monitor discovery skipped");
        }

        WaylandSource::new(conn.clone(), event_queue)
            .insert(event_loop.handle())
            .expect("Failed to register the wayland source");

        SET_SLINT_PLATFORM.call_once(|| {
            log::trace!("Slint platform set");
            if let Err(err) = slint::platform::set_platform(Box::new(SlintPlatform)) {
                log::warn!("Error setting slint platform: {err}");
            }
        });

        *slot = Some(App {
            event_loop,
            data,
            qh,
        });
    });
}

impl WaylandWindow {
    /// Creates the layer surface, its SHM buffer and the Skia adapter.
    ///
    /// Must be called on the thread that will run the event loop, before
    /// [`run_event_loop`](crate::run_event_loop) starts.
    pub fn spawn(name: &str, window_conf: WindowConf) -> Self {
        ensure_app();
        APP.with_borrow_mut(|slot| {
            let app = slot
                .as_mut()
                .expect("slint-layer-shell app must be initialized");
            Self::create_window(app, name.to_string(), window_conf)
        })
    }

    fn create_window(app: &mut App, layer_name: String, window_conf: WindowConf) -> Self {
        let qh = app.qh.clone();
        let width = window_conf.width;
        let height = window_conf.height;
        let natural_scroll = window_conf.natural_scroll;

        let surface = app.data.shared.compositor.create_surface(&qh);

        let target_output: Option<wl_output::WlOutput> =
            window_conf.monitor_name.as_ref().and_then(|name| {
                let output = app.data.shared.monitors.get(name).cloned();
                if output.is_none() {
                    log::warn!("Monitor '{name}' not found, using default monitor");
                }
                output
            });

        let layer = app.data.shared.layer_shell.create_layer_surface(
            &qh,
            surface.clone(),
            window_conf.layer_type,
            Some(layer_name.clone()),
            target_output.as_ref(),
        );

        let fractional_scale = app
            .data
            .shared
            .fractional_scale
            .get_scale(layer.wl_surface(), &qh);
        let viewport = app.data.shared.viewporter_state.get_viewport(
            layer.wl_surface(),
            &qh,
            fractional_scale,
        );

        let stride = width as i32 * 4;
        let mut pool = SlotPool::new((width * height * 4) as usize, &app.data.shared.shm)
            .expect("Failed to create pool");
        let (way_pri_buffer, _) = pool
            .create_buffer(
                width as i32,
                height as i32,
                stride,
                wl_shm::Format::Argb8888,
            )
            .expect("Creating Buffer");
        let primary_slot = way_pri_buffer.slot();

        let input_region =
            Region::new(&app.data.shared.compositor).expect("Couldn't create region");
        let opaque_region =
            Region::new(&app.data.shared.compositor).expect("Couldn't create opaque region");
        input_region.add(0, 0, width as i32, height as i32);

        set_config(&window_conf, &layer, Some(input_region.wl_region()), None);
        layer.commit();

        let adapter_value = SkiaWindowAdapter::new(
            Rc::new(RefCell::new(pool)),
            RefCell::new(primary_slot),
            width,
            height,
            &app.data.shared.skia_ctx,
        );
        *adapter_value.buffer.borrow_mut() = Some(way_pri_buffer);
        ADAPTERS.with_borrow_mut(|v| v.push(adapter_value.clone()));

        let id = app.data.windows.len();
        app.data.surfaces.insert(surface, id);

        let win = WaylandWindow(Rc::new(WaylandWindowInner {
            id,
            adapter: adapter_value,
            layer,
            viewport,
            config: RefCell::new(window_conf),
            input_region,
            input_region_custom: Cell::new(false),
            opaque_region,
            viewport_dirty: Cell::new(true),
            first_configure: Cell::new(true),
            configured: Cell::new(false),
            frame_pending: Cell::new(false),
            natural_scroll,
            is_hidden: Cell::new(false),
            loop_handle: app.event_loop.handle(),
            span: layer_name.clone(),
            layer_name,
        }));
        app.data.windows.push(win.clone());

        log::info!("Win: {} layer created successfully.", win.0.span);
        win
    }

    /// Detaches the buffer and hides the layer surface.
    ///
    /// The window keeps its buffer and config; [`Self::show_again`] re-applies
    /// the layer state and waits for a fresh configure before painting.
    pub fn hide(&self) {
        let inner = &*self.0;
        if !inner.is_hidden.replace(true) {
            log::info!("Win: Hiding window {}", inner.span);
            let layer = &inner.layer;
            layer.wl_surface().attach(None, 0, 0);
            layer.commit();
        }
    }

    /// Maps the layer surface again after [`Self::hide`].
    pub fn show_again(&self) {
        let inner = &*self.0;
        if inner.is_hidden.replace(false) {
            log::info!("Win: Showing window again {}", inner.span);
            {
                let config = inner.config.borrow();
                set_config(
                    &config,
                    &inner.layer,
                    Some(inner.input_region.wl_region()),
                    Some(inner.opaque_region.wl_region()),
                );
            }
            // Re-applying layer state requires waiting for a fresh configure
            // round: attaching a buffer before it is a protocol error.
            inner.first_configure.set(true);
            inner.configured.set(false);
            inner.frame_pending.set(false);
            inner.layer.commit();
        }
    }

    /// Hides the window if visible, shows it again otherwise.
    pub fn toggle(&self) {
        log::info!("Win: view toggled {}", self.0.span);
        if self.0.is_hidden.get() {
            self.show_again();
        } else {
            self.hide();
        }
    }

    /// Adds a rectangle to the input region (surface-local logical px).
    pub fn add_input_region(&self, x: i32, y: i32, width: i32, height: i32) {
        let inner = &*self.0;
        log::info!(
            "Win: {} input region added: [x: {}, y: {}, width: {}, height: {}]",
            inner.span,
            x,
            y,
            width,
            height
        );
        inner.input_region.add(x, y, width, height);
        inner.input_region_custom.set(true);
        self.apply_regions_and_commit();
    }

    /// Removes a rectangle from the input region.
    pub fn subtract_input_region(&self, x: i32, y: i32, width: i32, height: i32) {
        let inner = &*self.0;
        log::info!(
            "Win: {} input region removed: [x: {}, y: {}, width: {}, height: {}]",
            inner.span,
            x,
            y,
            width,
            height
        );
        inner.input_region.subtract(x, y, width, height);
        inner.input_region_custom.set(true);
        self.apply_regions_and_commit();
    }

    /// Adds a rectangle to the opaque region (surface-local logical px).
    pub fn add_opaque_region(&self, x: i32, y: i32, width: i32, height: i32) {
        let inner = &*self.0;
        log::info!(
            "Win: {} opaque region added: [x: {}, y: {}, width: {}, height: {}]",
            inner.span,
            x,
            y,
            width,
            height
        );
        inner.opaque_region.add(x, y, width, height);
        self.apply_regions_and_commit();
    }

    /// Removes a rectangle from the opaque region.
    pub fn subtract_opaque_region(&self, x: i32, y: i32, width: i32, height: i32) {
        let inner = &*self.0;
        log::info!(
            "Win: {} opaque region removed: [x: {}, y: {}, width: {}, height: {}]",
            inner.span,
            x,
            y,
            width,
            height
        );
        inner.opaque_region.subtract(x, y, width, height);
        self.apply_regions_and_commit();
    }

    fn apply_regions_and_commit(&self) {
        let inner = &*self.0;
        {
            let config = inner.config.borrow();
            set_config(
                &config,
                &inner.layer,
                Some(inner.input_region.wl_region()),
                Some(inner.opaque_region.wl_region()),
            );
        }
        inner.layer.commit();
    }

    /// Requests exclusive keyboard interactivity for this layer.
    pub fn grab_focus(&self) {
        let inner = &*self.0;
        if !inner.is_hidden.get()
            && inner.config.borrow().board_interactivity.get() != KeyboardInteractivity::Exclusive
        {
            inner
                .config
                .borrow()
                .board_interactivity
                .set(KeyboardInteractivity::Exclusive);
            inner
                .layer
                .set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
            // Keyboard interactivity is layer state -> wait for re-configure.
            inner.configured.set(false);
            inner.layer.commit();
        }
    }

    /// Restores keyboard interactivity to `None`.
    pub fn remove_focus(&self) {
        let inner = &*self.0;
        if !inner.is_hidden.get()
            && inner.config.borrow().board_interactivity.get() != KeyboardInteractivity::None
        {
            inner
                .config
                .borrow()
                .board_interactivity
                .set(KeyboardInteractivity::None);
            inner
                .layer
                .set_keyboard_interactivity(KeyboardInteractivity::None);
            inner.configured.set(false);
            inner.layer.commit();
        }
    }

    /// Reserves `val` logical px at the anchored edge.
    pub fn set_exclusive_zone(&self, val: i32) {
        let inner = &*self.0;
        inner.config.borrow_mut().exclusive_zone = Some(val);
        inner.layer.set_exclusive_zone(val);
        // Exclusive zone is layer state -> wait for re-configure.
        inner.configured.set(false);
        inner.layer.commit();
    }

    /// Moves the layer surface by changing its margins, in logical px
    /// (`top`, `right`, `bottom`, `left`).
    ///
    /// Position-only state: it does not resize the surface, so the attached
    /// buffer and the frame pacing stay valid. The compositor is not required
    /// to answer a margin change with a new `configure`, so this deliberately
    /// leaves `configured` untouched (gating here would freeze rendering on a
    /// compositor that does not re-send it). One commit is issued, and none at
    /// all while hidden: `show_again` re-applies the whole config anyway.
    pub fn set_margins(&self, top: i32, right: i32, bottom: i32, left: i32) {
        let inner = &*self.0;
        {
            let mut config = inner.config.borrow_mut();
            if config.margin == (top, right, bottom, left) {
                return;
            }
            config.margin = (top, right, bottom, left);
        }
        log::info!(
            "Win: {} margins set: [top: {top}, right: {right}, bottom: {bottom}, left: {left}]",
            inner.span
        );
        inner.layer.set_margin(top, right, bottom, left);
        if !inner.is_hidden.get() {
            inner.layer.commit();
        }
    }

    /// Changes which screen edges the surface is anchored to (an empty set
    /// centres it). Same position-only handling as [`Self::set_margins`]:
    /// no `configure` gating, one commit (none while hidden).
    pub fn set_anchor(&self, anchor: Anchor) {
        let inner = &*self.0;
        {
            let mut config = inner.config.borrow_mut();
            let current = config.anchor.iter().flatten().copied().reduce(|a, b| a | b);
            if current == Some(anchor) {
                return;
            }
            config.anchor = [Some(anchor), None, None, None];
        }
        log::info!("Win: {} anchor set: {anchor:?}", inner.span);
        inner.layer.set_anchor(anchor);
        if !inner.is_hidden.get() {
            inner.layer.commit();
        }
    }

    /// Resizes the layer surface and its Slint window, in logical px.
    ///
    /// Unlike margins, the size is layer state: the compositor answers with a
    /// new `configure` and rendering waits for it (same gate as `show_again`),
    /// so the first frame after the change already has the final size. The
    /// shm buffer and the Slint window are resized here too: the renderer
    /// writes into that buffer, and drawing a bigger window into the old one
    /// is out of bounds.
    ///
    /// The default input region (whole surface) is rebuilt for the new size:
    /// leaving the old rect behind makes the compositor deliver input in a
    /// strip that is no longer on screen. A region the client cut by hand
    /// (`add_input_region`/`subtract_input_region`) is left untouched.
    pub fn set_size(&self, width: u32, height: u32) {
        let inner = &*self.0;
        if width == 0 || height == 0 {
            log::warn!("Win: {} ignoring zero size", inner.span);
            return;
        }
        let (old_width, old_height);
        {
            let mut config = inner.config.borrow_mut();
            if config.width == width && config.height == height {
                return;
            }
            old_width = config.width;
            old_height = config.height;
            config.width = width;
            config.height = height;
        }
        log::info!("Win: {} size set: [{width}x{height}]", inner.span);

        // La input region default era `0,0,viejo`: se rehace al tamaño nuevo,
        // si no el compositor sigue dando input en la franja que ya no existe
        // (clicks que no llegan a lo de debajo). Si el cliente la recortó a
        // mano, es suya: se deja como está.
        if !inner.input_region_custom.get() {
            inner
                .input_region
                .subtract(0, 0, old_width as i32, old_height as i32);
            inner.input_region.add(0, 0, width as i32, height as i32);
        }

        // El buffer viejo ya no mide lo que el surface: se despega antes de
        // reemplazarlo para no mostrar un frame con el tamaño anterior.
        if !inner.is_hidden.get() {
            inner.layer.wl_surface().attach(None, 0, 0);
            inner.layer.commit();
        }
        // El adaptador rehace el buffer y avisa a Slint del tamaño nuevo.
        inner
            .adapter
            .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                width as f32,
                height as f32,
            )));

        // El buffer se dibuja a resolución física pero el surface mide en
        // lógicos. El viewport se actualiza en `render_window`, justo antes de
        // adjuntar el buffer nuevo: adelantarlo dejaría un commit con el
        // source nuevo y el buffer viejo (`out_of_buffer`).
        inner.viewport_dirty.set(true);

        {
            let config = inner.config.borrow();
            set_config(
                &config,
                &inner.layer,
                Some(inner.input_region.wl_region()),
                Some(inner.opaque_region.wl_region()),
            );
        }
        // Re-applying layer state requires a fresh configure round before the
        // next buffer is attached.
        inner.first_configure.set(true);
        inner.configured.set(false);
        inner.frame_pending.set(false);
        inner.layer.commit();
    }

    /// Adopts a size chosen by the compositor in a `configure` event.
    ///
    /// `width`/`height` are surface-local (logical) pixels. Unlike
    /// [`Self::set_size`] this does not request a new size: it rebuilds the
    /// buffer, the Slint window and the viewport for the size the compositor
    /// already decided, so no extra configure round-trip is needed. A zero
    /// hint means the client keeps its requested dimension; the caller
    /// resolves that before calling this.
    fn apply_configured_size(&self, width: u32, height: u32) {
        let inner = &*self.0;
        let (old_width, old_height) = {
            let mut config = inner.config.borrow_mut();
            if config.width == width && config.height == height {
                return;
            }
            let old = (config.width, config.height);
            config.width = width;
            config.height = height;
            old
        };
        log::info!(
            "Win: {} compositor size applied: [{width}x{height}] (was {old_width}x{old_height})",
            inner.span
        );

        // The default input region covers the whole surface and must follow
        // the new size (see `set_size`). A client-cut region is left alone.
        if !inner.input_region_custom.get() {
            inner
                .input_region
                .subtract(0, 0, old_width as i32, old_height as i32);
            inner.input_region.add(0, 0, width as i32, height as i32);
        }
        // Re-apply the region objects so the next commit carries their current
        // contents (the region itself was mutated above).
        inner
            .layer
            .set_input_region(Some(inner.input_region.wl_region()));
        inner
            .layer
            .set_opaque_region(Some(inner.opaque_region.wl_region()));

        // Recreates the buffer at `physical = logical × scale` and dispatches
        // `Resized` with the logical size.
        inner
            .adapter
            .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                width as f32,
                height as f32,
            )));

        inner.viewport_dirty.set(true);
        // `set_size` already marks the redraw when the physical size changes;
        // keep it explicit for the (rare) logical-only change at scale < 1.
        inner.adapter.request_redraw();
    }

    /// Returns a cloneable handle that queues window actions on the shared
    /// event loop.
    pub fn get_handler(&self) -> WinHandle {
        log::info!("Win: {} handle provided.", self.0.span);
        WinHandle {
            handle: self.0.loop_handle.clone(),
            idx: self.0.id,
        }
    }

    /// Layer namespace passed to the compositor at creation.
    pub fn layer_name(&self) -> &str {
        &self.0.layer_name
    }

    /// Human-readable name used for logs and handlers.
    pub fn span(&self) -> &str {
        &self.0.span
    }

    /// Whether the layer is currently mapped (the inverse of `is_hidden`).
    pub fn is_visible(&self) -> bool {
        !self.0.is_hidden.get()
    }
}

impl WindowHandler for WaylandWindow {
    fn on_call(&mut self) -> Result<(), Box<dyn Error>> {
        Ok(())
    }

    fn get_span(&self) -> String {
        self.0.span.clone()
    }
}

impl AppData {
    fn drain_slint_events(&mut self) {
        if let Ok(mut list) = self.slint_events.try_lock()
            && !list.is_empty()
        {
            let events: Vec<_> = list.drain(..).collect();
            drop(list);
            for event in events {
                event();
            }
        }
    }

    /// Process all pending work: queued slint closures, timer/animation ticks
    /// and rendering of every window that actually needs a new frame.
    pub(crate) fn sweep(&mut self, qh: &Qh) {
        self.drain_slint_events();
        slint::platform::update_timers_and_animations();
        for idx in 0..self.windows.len() {
            self.render_window(idx, qh);
        }
    }

    /// Draw + commit only when the window has pending work. The wayland
    /// frame-callback chain is only kept alive while animations/timers are
    /// active, so an idle desktop shell costs zero wakeups.
    fn render_window(&mut self, idx: usize, qh: &Qh) {
        let Some(win) = self.windows.get(idx) else {
            return;
        };
        let inner = &*win.0;

        if inner.is_hidden.get() || !inner.configured.get() {
            return;
        }
        // A committed frame is still awaiting its frame() ack: reusing the SHM
        // buffer now would write into memory the compositor may still be
        // scanning out, producing tearing. Wait for the ack before drawing.
        if inner.frame_pending.get() {
            return;
        }
        // Query the flags WITHOUT consuming them: draw_if_needed() consumes
        // needs_redraw itself and only paints when it was set.
        let first_configure = inner.first_configure.get();
        if !first_configure && !inner.adapter.needs_redraw.get() {
            return;
        }

        inner.adapter.draw_if_needed();
        inner.first_configure.set(false);

        let size = inner.adapter.size.get();
        let surface = inner.layer.wl_surface();

        {
            let dirty = inner.adapter.buffer_slint.last_dirty_region.borrow();
            if let Some(ref region) = *dirty {
                let scale = inner.adapter.scale_factor.get();
                for box2d in region.iter() {
                    let phys = (box2d.to_rect() * scale).round_out();
                    surface.damage_buffer(
                        phys.min_x() as i32,
                        phys.min_y() as i32,
                        phys.width() as i32,
                        phys.height() as i32,
                    );
                }
            } else {
                surface.damage_buffer(0, 0, size.width as i32, size.height as i32);
            }
        }

        let buffer = inner.adapter.buffer.borrow();
        let Some(buffer) = buffer.as_ref() else {
            return;
        };

        // The buffer is drawn at physical resolution while the surface is
        // measured in logical pixels. Apply crop/scale in the same commit as
        // the buffer: a source rectangle that does not fit the attached
        // buffer is a `wp_viewport` `out_of_buffer` protocol error.
        if inner.viewport_dirty.replace(false) {
            let physical = inner.adapter.size.get();
            let (logical_width, logical_height) = {
                let config = inner.config.borrow();
                (config.width, config.height)
            };
            inner
                .viewport
                .set_source(0., 0., physical.width as f64, physical.height as f64);
            inner
                .viewport
                .set_destination(logical_width as i32, logical_height as i32);
        }

        surface.attach(Some(buffer.wl_buffer()), 0, 0);

        // Pacing: every real commit requests exactly one frame callback, so the
        // next draw only happens after the compositor has consumed the previous
        // buffer. Idle windows stay silent (early return above): zero wakeups.
        surface.frame(qh, surface.clone());
        inner.frame_pending.set(true);
        surface.commit();

        self.shared.pointer_state.update_cursor(
            &self.shared.cursor_manager,
            inner.adapter.current_cursor.get(),
            qh,
        );
    }

    fn window_for(&self, surface: &wl_surface::WlSurface) -> Option<&WaylandWindow> {
        self.surfaces
            .get(surface)
            .and_then(|idx| self.windows.get(*idx))
    }
}

pub(crate) fn start_event_loop(
    handlers: &mut [Box<dyn WindowHandler>],
) -> Result<(), Box<dyn Error>> {
    ensure_app();
    APP.with_borrow_mut(|slot| {
        let mut app = slot
            .take()
            .expect("slint-layer-shell app must be initialized");
        let result = {
            let App {
                event_loop,
                data,
                qh,
            } = &mut app;
            run_inner(event_loop, data, qh, handlers)
        };
        *slot = Some(app);
        result
    })
}

fn run_inner(
    event_loop: &mut EventLoop<'static, AppData>,
    data: &mut AppData,
    qh: &Qh,
    handlers: &mut [Box<dyn WindowHandler>],
) -> Result<(), Box<dyn Error>> {
    loop {
        // Sleep until the next timer, animation tick or wayland event:
        // no polling, no fixed 16ms spin.
        // `TimerList` no contempla animaciones activas: mientras alguna corra,
        // despertar ~60Hz para avanzarla aunque no haya timer pendiente.
        let animating = data
            .windows
            .iter()
            .any(|w| w.0.adapter.window.has_active_animations());
        let poll = std::time::Duration::from_millis(16);
        let timeout = TimerList::next_timeout().map(|deadline| {
            let now = i_slint_core::animations::Instant::now();
            if deadline > now {
                std::time::Duration::from_millis(deadline.as_millis() - now.as_millis())
            } else {
                std::time::Duration::ZERO
            }
        });
        // min(): un Timer más cercano nunca se retrasa por el poll.
        let timeout = match timeout {
            Some(t) if !animating => Some(t),
            Some(t) => Some(t.min(poll)),
            None if animating => Some(poll),
            None => None,
        };
        event_loop.dispatch(timeout, data)?;
        data.sweep(qh);
        // Sweep callbacks (slint timers, queued tasks, WinHandle actions)
        // may have queued calloop idle callbacks; flush them now instead of
        // letting them wait for the next real wakeup.
        event_loop.dispatch(Some(std::time::Duration::ZERO), data)?;
        // The flush above can deliver more wayland events -> render again
        // (cheap no-op when nothing is dirty).
        data.sweep(qh);
        for handler in handlers.iter_mut() {
            handler.on_call()?;
        }
        // `slint::quit_event_loop()` (or the platform proxy) sets this flag
        // and pings the loop, so a blocked `dispatch` wakes up here and the
        // shared loop returns cleanly to the caller.
        if QUIT_REQUESTED.swap(false, Ordering::AcqRel) {
            log::info!("slint-layer-shell: event loop quit requested");
            return Ok(());
        }
    }
}

/// Cloneable handle to a spawned window.
///
/// Every action is queued as an `insert_idle` callback and executed by the
/// shared event loop, so it is safe to call from Slint callbacks. Unlike
/// [`WaylandWindow`], it does not borrow the window; if the loop has not
/// started yet, the actions run as soon as it does.
#[derive(Clone, Debug)]
pub struct WinHandle {
    pub(crate) handle: LoopHandle<'static, AppData>,
    pub(crate) idx: usize,
}

impl WinHandle {
    #[allow(clippy::redundant_closure_for_method_calls)]
    fn with_window<F>(&self, f: F)
    where
        F: FnOnce(&WaylandWindow) + 'static,
    {
        let idx = self.idx;
        self.handle.insert_idle(move |data: &mut AppData| {
            if let Some(win) = data.windows.get(idx) {
                f(win);
            }
        });
    }

    /// Hides the window and drops any keyboard focus it held.
    pub fn hide(&self) {
        let idx = self.idx;
        self.handle.insert_idle(move |data: &mut AppData| {
            if let Some(win) = data.windows.get(idx) {
                win.hide();
            }
            // A hidden layer can still be the keyboard focus target until the
            // compositor sends `leave`; drop it now so no key reaches a window
            // the user can no longer see.
            if data.keyboard_focus == Some(idx) {
                data.keyboard_focus = None;
            }
        });
    }

    /// Shows a hidden window again.
    pub fn show_again(&self) {
        self.with_window(WaylandWindow::show_again);
    }

    /// Toggles visibility.
    pub fn toggle(&self) {
        let idx = self.idx;
        self.handle.insert_idle(move |data: &mut AppData| {
            let Some(win) = data.windows.get(idx) else {
                return;
            };
            win.toggle();
            if !win.is_visible() {
                data.keyboard_focus = None;
            }
        });
    }

    /// Requests exclusive keyboard interactivity.
    pub fn grab_focus(&self) {
        self.with_window(WaylandWindow::grab_focus);
    }

    /// Restores keyboard interactivity to `None`.
    pub fn remove_focus(&self) {
        self.with_window(WaylandWindow::remove_focus);
    }

    /// Adds a rectangle to the input region.
    pub fn add_input_region(&self, x: i32, y: i32, width: i32, height: i32) {
        self.with_window(move |win| win.add_input_region(x, y, width, height));
    }

    /// Removes a rectangle from the input region.
    pub fn subtract_input_region(&self, x: i32, y: i32, width: i32, height: i32) {
        self.with_window(move |win| win.subtract_input_region(x, y, width, height));
    }

    /// Adds a rectangle to the opaque region.
    pub fn add_opaque_region(&self, x: i32, y: i32, width: i32, height: i32) {
        self.with_window(move |win| win.add_opaque_region(x, y, width, height));
    }

    /// Removes a rectangle from the opaque region.
    pub fn subtract_opaque_region(&self, x: i32, y: i32, width: i32, height: i32) {
        self.with_window(move |win| win.subtract_opaque_region(x, y, width, height));
    }

    /// Reserves `val` logical px at the anchored edge.
    pub fn set_exclusive_zone(&self, val: i32) {
        self.with_window(move |win| win.set_exclusive_zone(val));
    }

    /// Moves the surface to `(top, right, bottom, left)` margins (logical px).
    /// Cheap: one queued idle callback and, if the window is visible, one
    /// commit that only carries layer state (no redraw, no new buffer).
    pub fn set_margins(&self, top: i32, right: i32, bottom: i32, left: i32) {
        self.with_window(move |win| win.set_margins(top, right, bottom, left));
    }

    /// Re-anchors the surface; changing anchors is also position-only.
    pub fn set_anchor(&self, anchor: Anchor) {
        self.with_window(move |win| win.set_anchor(anchor));
    }

    /// Resizes the surface and its Slint window (logical px). Layer state: the
    /// next frame waits for the matching `configure`.
    pub fn set_size(&self, width: u32, height: u32) {
        self.with_window(move |win| win.set_size(width, height));
    }
}

// ---------------------------------------------------------------------------
// Delegates: implemented once on the shared AppData, routed by wl_surface.
// ---------------------------------------------------------------------------

impl ProvidesRegistryState for AppData {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.shared.registry_state
    }
    fn runtime_add_global(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _name: u32,
        _interface: &str,
        _version: u32,
    ) {
    }
    fn runtime_remove_global(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _name: u32,
        _interface: &str,
    ) {
    }
}

impl ShmHandler for AppData {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shared.shm
    }
}

impl OutputHandler for AppData {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.shared.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        log::trace!("New output Source Added");
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        log::trace!("Existing output is updated");
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        log::trace!("Output is destroyed");
    }
}

impl CompositorHandler for AppData {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
        log::info!("Scale factor changed, compositor msg");
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
        log::trace!("Compositor transformation changed");
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        if let Some(win) = self.window_for(surface) {
            win.0.frame_pending.set(false);
        }
        self.sweep(qh);
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
        log::trace!("Surface entered");
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
        log::trace!("Surface left");
    }
}

impl FractionalScaleHandler for AppData {
    fn preferred_scale(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        scale: u32,
    ) {
        let Some(win) = self.window_for(surface) else {
            return;
        };
        let inner = &*win.0;
        log::info!("[scale] {} preferred scale: {scale}", inner.span);

        // Tamaño lógico del surface (el del layer-shell): no cambia con la
        // escala, es el destino del viewport.
        let (logical_width, logical_height) = {
            let config = inner.config.borrow();
            (config.width, config.height)
        };

        // Rebuild the buffer from the logical size at the new scale. Using the
        // old physical size here compounded rounding errors (450 px @1.5 ->
        // 563 px @1.25 instead of 375 px).
        let (_, _, scale_factor, recreated) =
            inner
                .adapter
                .changed_scale_factor(scale, logical_width, logical_height);
        if !recreated {
            // Same scale and buffer size: the viewport already matches.
            return;
        }

        inner
            .adapter
            .try_dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor })
            .unwrap();

        // The viewport source/destination is applied by `render_window` in the
        // same commit as the fresh buffer. Do not commit here: the old buffer
        // is still attached and the new source would not match it.
        inner.viewport_dirty.set(true);
        inner.adapter.request_redraw();
    }
}

impl LayerShellHandler for AppData {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        match self.window_for(layer.wl_surface()) {
            Some(win) => log::info!("Win: {} layer closed", win.0.span),
            None => log::trace!("Closure of unknown layer called"),
        }
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        serial: u32,
    ) {
        let Some(win) = self.window_for(layer.wl_surface()) else {
            return;
        };
        let inner = &*win.0;
        inner.configured.set(true);
        // A fresh configure supersedes any outstanding frame ack for this layer.
        inner.frame_pending.set(false);

        // The hint is in surface-local (logical) pixels. A zero means "client
        // decides this dimension", so keep the size requested in the config.
        let (requested_width, requested_height) = {
            let config = inner.config.borrow();
            (config.width, config.height)
        };
        let width = resolve_configured_dimension(configure.new_size.0, requested_width);
        let height = resolve_configured_dimension(configure.new_size.1, requested_height);
        log::info!(
            "[conf] {} serial={} hint={}x{} size={}x{} hidden={}",
            inner.span,
            serial,
            configure.new_size.0,
            configure.new_size.1,
            width,
            height,
            inner.is_hidden.get()
        );

        // Honor a compositor-decided size (e.g. anchored to both edges on a
        // narrower output) without asking for another configure round.
        win.apply_configured_size(width, height);
        self.sweep(qh);
    }
}

/// Resolves a `configure` size hint: zero means the client keeps its
/// requested size (surface-local logical pixels).
fn resolve_configured_dimension(hint: u32, requested: u32) -> u32 {
    if hint == 0 { requested } else { hint }
}

delegate_compositor!(AppData);
delegate_registry!(AppData);
delegate_output!(AppData);
delegate_shm!(AppData);
delegate_seat!(AppData);
delegate_keyboard!(AppData);
delegate_pointer!(AppData);
delegate_touch!(AppData);
delegate_layer!(AppData);
delegate_fractional_scale!(AppData);
delegate_viewporter!(AppData);

// ---------------------------------------------------------------------------
// Helpers used by slint_adapter before the loop starts running.
// ---------------------------------------------------------------------------

/// Handles for the global slint task queue + wakeup ping.
///
/// Reads independent thread-locals so it is safe to call from inside
/// `set_platform()` (i.e. while `APP` is borrowed by `ensure_app`).
pub(crate) fn proxy_handles() -> (SlintTaskQueue, Ping) {
    (slint_task_queue(), slint_ping())
}

#[cfg(test)]
mod tests {
    use super::resolve_configured_dimension;

    #[test]
    fn configure_zero_hint_keeps_requested_size() {
        assert_eq!(resolve_configured_dimension(0, 1366), 1366);
        assert_eq!(resolve_configured_dimension(1920, 1366), 1920);
    }
}
