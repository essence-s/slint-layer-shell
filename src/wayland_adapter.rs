use crate::{
    WindowHandler,
    configure::WindowConf,
    skia_non_docs::SkiaWindowAdapter,
    slint_adapter::{QUIT_REQUESTED, SlintPlatform},
    wayland_adapter::{
        fractional_scaling::{
            FractionalScale, FractionalScaleHandler, FractionalScaleState,
            delegate_fractional_scale,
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
    collections::{HashMap, VecDeque},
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

/// Trabajo de creación de una ventana encolado mientras el loop corre.
type SpawnTask = Box<dyn FnOnce(&mut AppData, &Qh)>;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// Slint task queue + wakeup handle, deliberately stored OUTSIDE `App`:
    /// the slint platform creates its event proxy during `set_platform()`,
    /// which happens *inside* `ensure_app()` while `APP` is already
    /// mutably borrowed.
    static SLINT_EVENTS: SlintTaskQueue = Arc::new(Mutex::new(Vec::new()));
    static SLINT_PING: RefCell<Option<Ping>> = const { RefCell::new(None) };
    /// Ventanas pedidas desde callbacks mientras el loop corre: `APP` está
    /// tomado por `run_inner`, así que la creación se aplaza al siguiente
    /// `sweep`, donde sí hay `&mut AppData` y `QueueHandle` (una segunda
    /// conexión Wayland dejaría la ventana en un loop que no corre).
    static SPAWN_QUEUE: RefCell<VecDeque<SpawnTask>> = const { RefCell::new(VecDeque::new()) };
    /// True mientras `run_inner` mantiene `App` fuera del thread-local.
    static LOOP_RUNNING: Cell<bool> = const { Cell::new(false) };
}

fn loop_is_running() -> bool {
    LOOP_RUNNING.with(Cell::get)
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

/// Stable identity of a window slot.
///
/// The index is reused after a window is closed, so every lookup also checks
/// the generation: a stale `WinHandle` must never act on (or match) a newer
/// window that happens to occupy the same slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WindowId {
    pub(crate) index: usize,
    pub(crate) generation: u64,
}

/// One shared Wayland application state for every window:
/// a single connection, a single event queue, a single calloop loop and one
/// set of bound globals. Each window only owns its surface-specific pieces.
pub(crate) struct AppData {
    pub(crate) shared: SharedStates,
    #[allow(clippy::type_complexity)]
    pub(crate) slint_events: SlintTaskQueue,
    /// Live windows; a closed window leaves `None` behind so the slot can be
    /// reused and `sweep` keeps iterating by index without allocations.
    pub(crate) windows: Vec<Option<WaylandWindow>>,
    /// Routes incoming events (keyed by wl_surface) to the owning window.
    pub(crate) surfaces: HashMap<wl_surface::WlSurface, WindowId>,
    pub(crate) keyboard_focus: Option<WindowId>,
    /// Source of window ids (never reused, even after a slot is recycled).
    pub(crate) next_generation: u64,
    /// Clone del handle del loop: el cierre diferido corre desde un idle,
    /// que solo recibe `&mut AppData`.
    pub(crate) loop_handle: LoopHandle<'static, AppData>,
}

pub(crate) struct SharedStates {
    pub(crate) registry_state: RegistryState,
    pub(crate) seat_state: SeatState,
    pub(crate) output_state: OutputState,
    pub(crate) compositor: CompositorState,
    pub(crate) layer_shell: LayerShell,
    pub(crate) shm: Shm,
    /// Optional globals: a compositor that does not expose them still gets a
    /// usable window (see the fallbacks in `ensure_app`).
    pub(crate) cursor_manager: Option<CursorShapeManager>,
    pub(crate) fractional_scale: Option<FractionalScaleState>,
    pub(crate) viewporter_state: Option<ViewporterState>,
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
    pub(crate) id: WindowId,
    /// `false` once the window is closed: every method becomes a no-op and
    /// the render loop skips it. Shared with the window's `WinHandle`s so
    /// `is_alive()` answers without a round-trip through the event loop.
    pub(crate) alive: Rc<Cell<bool>>,
    /// El buffer vive en el adaptador (`adapter.buffer`): así cualquier cambio
    /// de tamaño, venga de la UI (`WinHandle::set_size`) o de Slint, deja el
    /// canvas y el buffer adjunto en el mismo slot y tamaño (R3).
    pub(crate) adapter: Rc<SkiaWindowAdapter>,
    /// `None` after `close()`: dropping the layer surface destroys the
    /// `zwlr_layer_surface_v1` role (and with it the mapped surface) even if
    /// the UI still holds a clone of this window.
    pub(crate) layer: RefCell<Option<LayerSurface>>,
    pub(crate) viewport: RefCell<Option<Viewport>>,
    /// `wp_fractional_scale_v1` de esta superficie (si el compositor lo
    /// expone). No se lee: se guarda para que viva (y se destruya) con la
    /// ventana, igual que el viewport.
    #[allow(dead_code)]
    pub(crate) fractional_scale: Option<FractionalScale>,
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
    /// `wl_surface.set_buffer_scale` vigente (solo se usa sin viewporter).
    pub(crate) buffer_scale: Cell<i32>,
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
    /// Último output que anunció `surface_enter` (nombre, si el compositor lo
    /// expone): sirve para cerrar la ventana si ese monitor desaparece.
    pub(crate) current_output: RefCell<Option<String>>,
    /// True una vez recibido un `preferred_scale` fraccional: a partir de ahí
    /// la escala entera del output deja de usarse como fallback.
    pub(crate) scale_from_fractional: Cell<bool>,
    pub(crate) loop_handle: LoopHandle<'static, AppData>,
    pub(crate) span: String,
    pub(crate) layer_name: String,
}

impl WaylandWindowInner {
    /// Clone of the layer surface (the caller must stop using it if `None`).
    fn layer(&self) -> Option<LayerSurface> {
        self.layer.borrow().clone()
    }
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

        let compositor = CompositorState::bind(&globals, &qh)
            .expect("wl_compositor no está disponible: hace falta un compositor Wayland");
        let layer_shell = LayerShell::bind(&globals, &qh)
            .expect("zwlr_layer_shell_v1 no está disponible: el compositor no soporta layer-shell");
        let shm = Shm::bind(&globals, &qh)
            .expect("wl_shm no está disponible: no se puede crear el buffer compartido");

        // Globals opcionales. Si faltan se usa el fallback correspondiente en
        // vez de abortar; `SLINT_LS_DISABLE_GLOBALS` los fuerza a `None` para
        // poder probar esos caminos en un compositor que sí los ofrece.
        let cursor_manager = optional_global("cursor_shape", || {
            CursorShapeManager::bind(&globals, &qh).map_err(|err| err.to_string())
        })
        .inspect_err(|err| {
            log::warn!("wp_cursor_shape_v1 no disponible ({err}): sin cursor propio")
        })
        .ok();
        let fractional_scale = optional_global("fractional_scale", || {
            FractionalScaleState::bind(&globals, &qh).map_err(|err| err.to_string())
        })
        .inspect_err(|err| {
            log::warn!("wp_fractional_scale_v1 no disponible ({err}): escala entera")
        })
        .ok();
        let viewporter_state = optional_global("viewporter", || {
            ViewporterState::bind(&globals, &qh).map_err(|err| err.to_string())
        })
        .inspect_err(|err| {
            log::warn!("wp_viewporter no disponible ({err}): buffer a tamaño lógico")
        })
        .ok();

        let (slint_ping, ping_source) =
            smithay_client_toolkit::reexports::calloop::ping::make_ping()
                .expect("Failed to create the slint wakeup source");
        SLINT_PING.with(|p| *p.borrow_mut() = Some(slint_ping));

        let event_loop: EventLoop<'static, AppData> =
            EventLoop::try_new().expect("Failed to initialize the event loop!");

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
                    hovered: None,
                },
                keyboard_state: None,
            },
            slint_events: slint_task_queue(),
            windows: Vec::new(),
            surfaces: HashMap::new(),
            keyboard_focus: None,
            next_generation: 0,
            loop_handle: event_loop.handle(),
        };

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
    /// Must be called on the thread that will run the event loop and **before**
    /// [`run_event_loop`](crate::run_event_loop) starts: it runs synchronously
    /// and needs the `App` from the thread-local slot. From a Slint callback
    /// use [`Self::spawn_deferred`] (or `<Win>Wl::spawn_in_loop`, generated by
    /// [`windows!`](crate::windows)), which queues the creation for the next
    /// loop tick.
    ///
    /// # Panics
    ///
    /// Panics if the shared event loop is running: creating a second
    /// connection from a callback would leave the window in an event loop that
    /// never runs.
    pub fn spawn(name: &str, window_conf: WindowConf) -> Self {
        assert!(
            !loop_is_running(),
            "WaylandWindow::spawn crea la ventana de forma síncrona y no puede usarse \
             mientras el event loop compartido corre; usa \
             WaylandWindow::spawn_deferred (o <Win>Wl::spawn_in_loop)"
        );
        ensure_app();
        APP.with_borrow_mut(|slot| {
            let app = slot
                .as_mut()
                .expect("slint-layer-shell app must be initialized");
            let qh = app.qh.clone();
            app.data.create_window(&qh, name.to_string(), window_conf)
        })
    }

    /// Creates a window from a Slint callback.
    ///
    /// Before the loop starts this behaves like [`Self::spawn`]. While the loop
    /// runs `APP` is taken by `run_inner`, so the creation is queued and
    /// executed in the next `sweep`, on the same thread and connection:
    /// `on_ready` runs then, with the window registered and its adapter on the
    /// stack. Build the Slint component at that point;
    /// `<Win>Wl::spawn_in_loop` (generated by [`windows!`](crate::windows))
    /// does exactly that and hands you the wrapper.
    ///
    /// The returned window is owned by the library (it stays alive until
    /// [`WinHandle::close`] or the compositor closes it); keep the component
    /// alive in the callback for as long as you want to use it.
    pub fn spawn_deferred<F>(name: &str, window_conf: WindowConf, on_ready: F)
    where
        F: FnOnce(WaylandWindow) + 'static,
    {
        let layer_name = name.to_string();
        if loop_is_running() {
            SPAWN_QUEUE.with(|queue| {
                queue
                    .borrow_mut()
                    .push_back(Box::new(move |data: &mut AppData, qh: &Qh| {
                        let win = data.create_window(qh, layer_name, window_conf);
                        on_ready(win);
                    }));
            });
            return;
        }
        ensure_app();
        let win = APP.with_borrow_mut(|slot| {
            let app = slot
                .as_mut()
                .expect("slint-layer-shell app must be initialized");
            let qh = app.qh.clone();
            app.data.create_window(&qh, layer_name, window_conf)
        });
        on_ready(win);
    }

    /// Detaches the buffer and hides the layer surface.
    ///
    /// The window keeps its buffer and config; [`Self::show_again`] re-applies
    /// the layer state and waits for a fresh configure before painting.
    pub fn hide(&self) {
        let inner = &*self.0;
        // `replace` devuelve el valor anterior: si ya estaba oculta no hay
        // nada que desmapear.
        if !inner.alive.get() || inner.is_hidden.replace(true) {
            return;
        }
        log::info!("Win: Hiding window {}", inner.span);
        let layer = inner.layer.borrow();
        let Some(layer) = layer.as_ref() else {
            return;
        };
        layer.wl_surface().attach(None, 0, 0);
        layer.commit();
    }

    /// Maps the layer surface again after [`Self::hide`].
    pub fn show_again(&self) {
        let inner = &*self.0;
        if !inner.alive.get() || !inner.is_hidden.replace(false) {
            return;
        }
        log::info!("Win: Showing window again {}", inner.span);
        let layer = inner.layer.borrow();
        let Some(layer) = layer.as_ref() else {
            return;
        };
        {
            let config = inner.config.borrow();
            set_config(
                &config,
                layer,
                Some(inner.input_region.wl_region()),
                Some(inner.opaque_region.wl_region()),
            );
        }
        // Re-applying layer state requires waiting for a fresh configure
        // round: attaching a buffer before it is a protocol error.
        inner.first_configure.set(true);
        inner.configured.set(false);
        inner.frame_pending.set(false);
        layer.commit();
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
        if !inner.alive.get() {
            return;
        }
        let layer = inner.layer.borrow();
        let Some(layer) = layer.as_ref() else {
            return;
        };
        {
            let config = inner.config.borrow();
            set_config(
                &config,
                layer,
                Some(inner.input_region.wl_region()),
                Some(inner.opaque_region.wl_region()),
            );
        }
        layer.commit();
    }

    /// Requests exclusive keyboard interactivity for this layer.
    pub fn grab_focus(&self) {
        let inner = &*self.0;
        if !inner.alive.get() || inner.is_hidden.get() {
            return;
        }
        if inner.config.borrow().board_interactivity.get() != KeyboardInteractivity::Exclusive {
            let layer = inner.layer.borrow();
            let Some(layer) = layer.as_ref() else {
                return;
            };
            inner
                .config
                .borrow()
                .board_interactivity
                .set(KeyboardInteractivity::Exclusive);
            layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
            // Keyboard interactivity is layer state -> wait for re-configure.
            inner.configured.set(false);
            layer.commit();
        }
    }

    /// Restores keyboard interactivity to `None`.
    pub fn remove_focus(&self) {
        let inner = &*self.0;
        if !inner.alive.get() || inner.is_hidden.get() {
            return;
        }
        if inner.config.borrow().board_interactivity.get() != KeyboardInteractivity::None {
            let layer = inner.layer.borrow();
            let Some(layer) = layer.as_ref() else {
                return;
            };
            inner
                .config
                .borrow()
                .board_interactivity
                .set(KeyboardInteractivity::None);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            inner.configured.set(false);
            layer.commit();
        }
    }

    /// Reserves `val` logical px at the anchored edge.
    pub fn set_exclusive_zone(&self, val: i32) {
        let inner = &*self.0;
        if !inner.alive.get() {
            return;
        }
        let layer = inner.layer.borrow();
        let Some(layer) = layer.as_ref() else {
            return;
        };
        inner.config.borrow_mut().exclusive_zone = Some(val);
        layer.set_exclusive_zone(val);
        // Exclusive zone is layer state -> wait for re-configure.
        inner.configured.set(false);
        layer.commit();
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
        if !inner.alive.get() {
            return;
        }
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
        if let Some(layer) = inner.layer() {
            layer.set_margin(top, right, bottom, left);
            if !inner.is_hidden.get() {
                layer.commit();
            }
        }
    }

    /// Changes which screen edges the surface is anchored to (an empty set
    /// centres it). Same position-only handling as [`Self::set_margins`]:
    /// no `configure` gating, one commit (none while hidden).
    pub fn set_anchor(&self, anchor: Anchor) {
        let inner = &*self.0;
        if !inner.alive.get() {
            return;
        }
        {
            let mut config = inner.config.borrow_mut();
            let current = config.anchor.iter().flatten().copied().reduce(|a, b| a | b);
            if current == Some(anchor) {
                return;
            }
            config.anchor = [Some(anchor), None, None, None];
        }
        log::info!("Win: {} anchor set: {anchor:?}", inner.span);
        if let Some(layer) = inner.layer() {
            layer.set_anchor(anchor);
            if !inner.is_hidden.get() {
                layer.commit();
            }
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
        if !inner.alive.get() {
            return;
        }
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
        let layer = inner.layer.borrow();
        let Some(layer) = layer.as_ref() else {
            return;
        };
        if !inner.is_hidden.get() {
            layer.wl_surface().attach(None, 0, 0);
            layer.commit();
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
                layer,
                Some(inner.input_region.wl_region()),
                Some(inner.opaque_region.wl_region()),
            );
        }
        // Re-applying layer state requires a fresh configure round before the
        // next buffer is attached.
        inner.first_configure.set(true);
        inner.configured.set(false);
        inner.frame_pending.set(false);
        layer.commit();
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
        if !inner.alive.get() {
            return;
        }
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
        if let Some(layer) = inner.layer() {
            layer.set_input_region(Some(inner.input_region.wl_region()));
            layer.set_opaque_region(Some(inner.opaque_region.wl_region()));
        }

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
            id: self.0.id,
            alive: self.0.alive.clone(),
        }
    }

    /// Closes the window: destroys its layer surface and viewport, drops its
    /// buffer and unregisters it from the shared loop.
    ///
    /// Idempotent and safe to call from a Slint callback (the teardown is
    /// queued as an idle callback). After this call the window and every
    /// `WinHandle` derived from it become no-ops; a `ComponentHandle` for it
    /// must not be used anymore.
    pub fn close(&self) {
        let inner = &*self.0;
        if !inner.alive.replace(false) {
            return;
        }
        log::info!("Win: {} close requested", inner.span);
        let id = inner.id;
        inner
            .loop_handle
            .clone()
            .insert_idle(move |data: &mut AppData| data.close_window(id));
    }

    /// Whether the window is still open (not closed by the app or by the
    /// compositor).
    pub fn is_alive(&self) -> bool {
        self.0.alive.get()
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
        self.0.alive.get() && !self.0.is_hidden.get()
    }

    /// Applies a scale given in 1/120 units and recreates the buffer if the
    /// resulting physical size changed.
    ///
    /// Without `wp_viewporter` the protocol only accepts integer buffer scales,
    /// so the value is rounded to the nearest integer; with a viewport the
    /// fraction is kept as-is. Returns whether the buffer was recreated.
    fn apply_scale(&self, scale: u32) -> bool {
        let inner = &*self.0;
        if !inner.alive.get() {
            return false;
        }
        let fractional = inner.viewport.borrow().is_some();
        let scale = if fractional {
            scale
        } else {
            integer_scale_120(scale)
        };
        let (logical_width, logical_height) = {
            let config = inner.config.borrow();
            (config.width, config.height)
        };
        let (_, _, scale_factor, recreated) =
            inner
                .adapter
                .changed_scale_factor(scale, logical_width, logical_height);
        if !recreated {
            return false;
        }
        inner
            .adapter
            .try_dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor })
            .unwrap();
        // The viewport source/destination (or `set_buffer_scale`) is applied by
        // `render_window` in the same commit as the fresh buffer.
        inner.viewport_dirty.set(true);
        inner.adapter.request_redraw();
        true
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
    /// Builds the layer surface, its buffer and Skia adapter, then registers
    /// the window in this state. The caller owns the Slint component step.
    fn create_window(
        &mut self,
        qh: &Qh,
        layer_name: String,
        window_conf: WindowConf,
    ) -> WaylandWindow {
        let width = window_conf.width;
        let height = window_conf.height;
        let natural_scroll = window_conf.natural_scroll;

        let surface = self.shared.compositor.create_surface(qh);

        let target_output: Option<wl_output::WlOutput> =
            window_conf.monitor_name.as_ref().and_then(|name| {
                let output = self.shared.monitors.get(name).cloned();
                if output.is_none() {
                    log::warn!(
                        "Monitor '{name}' not found, using default monitor (known: {:?})",
                        self.shared.monitors.keys().collect::<Vec<_>>()
                    );
                }
                output
            });

        let layer = self.shared.layer_shell.create_layer_surface(
            qh,
            surface.clone(),
            window_conf.layer_type,
            Some(layer_name.clone()),
            target_output.as_ref(),
        );

        // Optional protocols: when they are missing the window still works
        // with an integer buffer scale and no viewport (see `apply_scale` and
        // `render_window`).
        let fractional_scale = self
            .shared
            .fractional_scale
            .as_ref()
            .map(|state| state.get_scale(layer.wl_surface(), qh));
        let viewport = self
            .shared
            .viewporter_state
            .as_ref()
            .map(|state| state.get_viewport(layer.wl_surface(), qh));

        let stride = width as i32 * 4;
        let mut pool = SlotPool::new((width * height * 4) as usize, &self.shared.shm)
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

        let input_region = Region::new(&self.shared.compositor).expect("Couldn't create region");
        let opaque_region =
            Region::new(&self.shared.compositor).expect("Couldn't create opaque region");
        input_region.add(0, 0, width as i32, height as i32);

        set_config(&window_conf, &layer, Some(input_region.wl_region()), None);
        layer.commit();

        let adapter_value = SkiaWindowAdapter::new(
            Rc::new(RefCell::new(pool)),
            RefCell::new(primary_slot),
            width,
            height,
            &self.shared.skia_ctx,
        );
        *adapter_value.buffer.borrow_mut() = Some(way_pri_buffer);
        // The Slint component built right after this call pops this adapter
        // from the pending stack (one adapter per component, never `.last()`
        // over every adapter ever created).
        crate::slint_adapter::push_pending_adapter(adapter_value.clone());

        let id = self.next_window_id();
        let win = WaylandWindow(Rc::new(WaylandWindowInner {
            id,
            alive: Rc::new(Cell::new(true)),
            adapter: adapter_value,
            layer: RefCell::new(Some(layer)),
            viewport: RefCell::new(viewport),
            fractional_scale,
            config: RefCell::new(window_conf),
            input_region,
            input_region_custom: Cell::new(false),
            opaque_region,
            viewport_dirty: Cell::new(true),
            buffer_scale: Cell::new(1),
            first_configure: Cell::new(true),
            configured: Cell::new(false),
            frame_pending: Cell::new(false),
            natural_scroll,
            is_hidden: Cell::new(false),
            current_output: RefCell::new(None),
            scale_from_fractional: Cell::new(false),
            loop_handle: self.loop_handle.clone(),
            span: layer_name.clone(),
            layer_name,
        }));
        self.windows[id.index] = Some(win.clone());
        self.surfaces.insert(surface, id);

        log::info!("Win: {} layer created successfully.", win.0.span);
        win
    }

    /// Reserves a window slot (reusing a freed one) and a fresh generation.
    fn next_window_id(&mut self) -> WindowId {
        let generation = self.next_generation;
        self.next_generation += 1;
        let index = match self.windows.iter().position(Option::is_none) {
            Some(index) => index,
            None => {
                self.windows.push(None);
                self.windows.len() - 1
            }
        };
        WindowId { index, generation }
    }

    /// Resolves an id, rejecting a stale one whose slot was reused.
    fn window(&self, id: WindowId) -> Option<&WaylandWindow> {
        self.windows
            .get(id.index)?
            .as_ref()
            .filter(|win| win.0.id == id)
    }

    /// Tears a window down. Safe to call twice or on a stale id: the first
    /// call for a given generation wins.
    fn close_window(&mut self, id: WindowId) {
        let Some(slot) = self.windows.get_mut(id.index) else {
            return;
        };
        if slot.as_ref().is_none_or(|win| win.0.id != id) {
            return;
        }
        let Some(win) = slot.take() else {
            return;
        };
        win.0.alive.set(false);
        log::info!("Win: {} closed", win.0.span);

        // Destroy the protocol objects even if the UI still holds a clone of
        // the window: the role surface must not stay mapped.
        let surface = win
            .0
            .layer
            .borrow()
            .as_ref()
            .map(|layer| layer.wl_surface().clone());
        win.0.layer.borrow_mut().take();
        win.0.viewport.borrow_mut().take();

        if let Some(surface) = surface {
            self.surfaces.remove(&surface);
            self.shared.pointer_state.clear_if_hovered(&surface);
        }
        if self.keyboard_focus == Some(id) {
            self.keyboard_focus = None;
        }
        // El buffer cae con la última `Rc` del adaptador; si el componente de
        // la UI sigue vivo, su `Window` solo guarda un Weak.
    }

    /// Creates the windows queued from callbacks (see `spawn_deferred`).
    fn drain_spawn_queue(&mut self, qh: &Qh) {
        loop {
            let Some(task) = SPAWN_QUEUE.with(|queue| queue.borrow_mut().pop_front()) else {
                break;
            };
            task(self, qh);
        }
    }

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
        // Los callbacks de Slint pueden pedir ventanas nuevas: se crean aquí,
        // con `&mut AppData` y el `QueueHandle` del loop (nunca abriendo una
        // segunda conexión Wayland).
        self.drain_spawn_queue(qh);
        slint::platform::update_timers_and_animations();
        // Los timers también pueden crearlas.
        self.drain_spawn_queue(qh);
        for index in 0..self.windows.len() {
            if self.windows[index].is_some() {
                self.render_window(index, qh);
            }
        }
    }

    /// Draw + commit only when the window has pending work. The wayland
    /// frame-callback chain is only kept alive while animations/timers are
    /// active, so an idle desktop shell costs zero wakeups.
    fn render_window(&mut self, idx: usize, qh: &Qh) {
        let Some(win) = self.windows.get(idx).and_then(Option::as_ref) else {
            return;
        };
        let inner = &*win.0;

        if !inner.alive.get() || inner.is_hidden.get() || !inner.configured.get() {
            return;
        }
        let Some(layer) = inner.layer() else {
            return;
        };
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
        let surface = layer.wl_surface();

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
        let viewport = inner.viewport.borrow();
        if let Some(viewport) = viewport.as_ref() {
            if inner.viewport_dirty.replace(false) {
                let physical = inner.adapter.size.get();
                let (logical_width, logical_height) = {
                    let config = inner.config.borrow();
                    (config.width, config.height)
                };
                viewport.set_source(0., 0., physical.width as f64, physical.height as f64);
                viewport.set_destination(logical_width as i32, logical_height as i32);
            }
        } else {
            // Sin `wp_viewporter` no hay destination con el que escalar: el
            // buffer se declara con una escala entera (fraccional no existe
            // en `set_buffer_scale`) y el compositor lo estira.
            inner.viewport_dirty.set(false);
            let integer = integer_scale(inner.adapter.scale_factor.get()) as i32;
            if inner.buffer_scale.get() != integer {
                surface.set_buffer_scale(integer);
                inner.buffer_scale.set(integer);
            }
        }

        surface.attach(Some(buffer.wl_buffer()), 0, 0);

        // Pacing: every real commit requests exactly one frame callback, so the
        // next draw only happens after the compositor has consumed the previous
        // buffer. Idle windows stay silent (early return above): zero wakeups.
        surface.frame(qh, surface.clone());
        inner.frame_pending.set(true);
        surface.commit();

        if let Some(cursor_manager) = self.shared.cursor_manager.as_ref() {
            self.shared.pointer_state.update_cursor(
                cursor_manager,
                inner.adapter.current_cursor.get(),
                qh,
            );
        }
    }

    fn window_for(&self, surface: &wl_surface::WlSurface) -> Option<&WaylandWindow> {
        self.surfaces.get(surface).and_then(|id| self.window(*id))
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
        LOOP_RUNNING.with(|running| running.set(true));
        let result = {
            let App {
                event_loop,
                data,
                qh,
            } = &mut app;
            run_inner(event_loop, data, qh, handlers)
        };
        LOOP_RUNNING.with(|running| running.set(false));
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
            .flatten()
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
    pub(crate) id: WindowId,
    /// Shared with the window: `is_alive()` answers immediately and a handle
    /// of a closed window never queues anything again.
    pub(crate) alive: Rc<Cell<bool>>,
}

impl WinHandle {
    #[allow(clippy::redundant_closure_for_method_calls)]
    fn with_window<F>(&self, f: F)
    where
        F: FnOnce(&WaylandWindow) + 'static,
    {
        if !self.alive.get() {
            return;
        }
        let id = self.id;
        self.handle.insert_idle(move |data: &mut AppData| {
            if let Some(win) = data.window(id) {
                f(win);
            }
        });
    }

    /// Hides the window and drops any keyboard focus it held.
    pub fn hide(&self) {
        if !self.alive.get() {
            return;
        }
        let id = self.id;
        self.handle.insert_idle(move |data: &mut AppData| {
            if let Some(win) = data.window(id) {
                win.hide();
            }
            // A hidden layer can still be the keyboard focus target until the
            // compositor sends `leave`; drop it now so no key reaches a window
            // the user can no longer see.
            if data.keyboard_focus == Some(id) {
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
        if !self.alive.get() {
            return;
        }
        let id = self.id;
        self.handle.insert_idle(move |data: &mut AppData| {
            let Some(win) = data.window(id) else {
                return;
            };
            win.toggle();
            if !win.is_visible() {
                data.keyboard_focus = None;
            }
        });
    }

    /// Closes the window: destroys its layer surface and viewport, drops the
    /// buffer and unregisters it from the shared loop.
    ///
    /// Safe from a Slint callback; idempotent, and every later call on this or
    /// any clone is a no-op. The UI component of that window must be dropped
    /// (its adapter is gone).
    pub fn close(&self) {
        if !self.alive.replace(false) {
            return;
        }
        log::info!("Win: close requested through handle");
        let id = self.id;
        self.handle
            .insert_idle(move |data: &mut AppData| data.close_window(id));
    }

    /// Whether the window is still open. Updated as soon as `close()` is
    /// called (or the compositor closes the layer), without a loop round-trip.
    pub fn is_alive(&self) -> bool {
        self.alive.get()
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
        output: wl_output::WlOutput,
    ) {
        // A monitor connected after startup must be usable by `.monitor(..)`
        // in a dynamically spawned window.
        self.track_output(&output);
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        // Handles renames too: the old name must not linger pointing here.
        self.track_output(&output);
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let Some(name) = self.output_name(&output) else {
            log::debug!("[output] destroyed without a known name");
            return;
        };
        self.shared.monitors.retain(|_, known| *known != output);
        log::info!(
            "[output] {name} removed (known: {:?})",
            self.shared.monitors.keys()
        );

        // El protocolo no permite reasignar el output de una layer surface ya
        // creada (solo destruirla). Política: cerrar las ventanas que pedían
        // ese monitor o que el compositor había mapeado en él; las demás se
        // quedan donde el compositor las reubique (dentro de su output).
        let ids: Vec<WindowId> = self
            .windows
            .iter()
            .flatten()
            .filter(|win| {
                win.0.alive.get()
                    && (win.0.config.borrow().monitor_name.as_deref() == Some(name.as_str())
                        || win.0.current_output.borrow().as_deref() == Some(name.as_str()))
            })
            .map(|win| win.0.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        log::info!("[output] closing {} window(s) on {name}", ids.len());
        let handle = self.loop_handle.clone();
        handle.insert_idle(move |data: &mut AppData| {
            for id in ids {
                data.close_window(id);
            }
        });
    }
}

impl AppData {
    /// Name the compositor gave this output, if any (`wl_output` v4).
    fn output_name(&self, output: &wl_output::WlOutput) -> Option<String> {
        self.shared
            .output_state
            .info(output)
            .and_then(|info| info.name)
            .or_else(|| {
                self.shared
                    .monitors
                    .iter()
                    .find(|(_, known)| *known == output)
                    .map(|(name, _)| name.clone())
            })
    }

    /// Inserts/renames an output in the monitor map (one entry per output).
    fn track_output(&mut self, output: &wl_output::WlOutput) {
        let Some(name) = self
            .shared
            .output_state
            .info(output)
            .and_then(|info| info.name)
        else {
            log::debug!("[output] sin nombre (wl_output < v4): no se puede usar `.monitor()`");
            return;
        };
        self.shared.monitors.retain(|_, known| known != output);
        self.shared.monitors.insert(name.clone(), output.clone());
        log::info!(
            "[output] {name} available (known: {:?})",
            self.shared.monitors.keys()
        );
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
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        let name = self.output_name(output);
        let scale = self
            .shared
            .output_state
            .info(output)
            .map(|info| info.scale_factor.max(1))
            .unwrap_or(1);
        let Some(win) = self.window_for(surface) else {
            return;
        };
        log::trace!("Surface entered output {:?}", name);
        *win.0.current_output.borrow_mut() = name;
        // Fallback when `wp_fractional_scale_v1` is missing (or has not sent a
        // `preferred_scale` yet): the integer scale of the output. With a
        // viewport the buffer is drawn at logical × scale and scaled down by
        // the destination; without it, `set_buffer_scale` does the same.
        if !win.0.scale_from_fractional.get() {
            win.apply_scale(scale as u32 * 120);
        }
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
        log::info!("[scale] {} preferred scale: {scale}", win.0.span);
        // Rebuild the buffer from the logical size at the new scale (using the
        // old physical size compounded rounding errors: 450 px @1.5 must go
        // back to 375 px @1.25, not 563 px). The viewport is applied by
        // `render_window` in the same commit as the fresh buffer.
        win.0.scale_from_fractional.set(true);
        let _ = win.apply_scale(scale);
    }
}

impl LayerShellHandler for AppData {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        let Some(win) = self.window_for(layer.wl_surface()) else {
            log::trace!("Closure of unknown layer called");
            return;
        };
        let id = win.0.id;
        log::info!("Win: {} closed by the compositor", win.0.span);
        win.0.alive.set(false);
        // `closed` arrives while sctk is dispatching: destroy and unregister
        // from an idle callback so the window list is not mutated mid-dispatch.
        let handle = win.0.loop_handle.clone();
        handle.insert_idle(move |data: &mut AppData| data.close_window(id));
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

/// Nearest integer scale (non-zero) of a scale given in 1/120 units, again in
/// 1/120 units. `wl_surface.set_buffer_scale` only accepts integers.
fn integer_scale_120(scale: u32) -> u32 {
    integer_scale(scale as f32 / 120.0) * 120
}

/// Nearest non-zero integer to a fractional scale factor.
fn integer_scale(scale: f32) -> u32 {
    scale.round().max(1.0) as u32
}

/// Binds an optional global, honoring `SLINT_LS_DISABLE_GLOBALS` so the
/// fallback paths can be exercised on a compositor that does support them.
fn optional_global<T>(name: &str, bind: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let disabled = std::env::var("SLINT_LS_DISABLE_GLOBALS")
        .map(|value| value.split(',').any(|item| item.trim() == name))
        .unwrap_or(false);
    if disabled {
        return Err(format!("deshabilitado por SLINT_LS_DISABLE_GLOBALS={name}"));
    }
    bind()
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
    use super::{integer_scale_120, resolve_configured_dimension};

    #[test]
    fn configure_zero_hint_keeps_requested_size() {
        assert_eq!(resolve_configured_dimension(0, 1366), 1366);
        assert_eq!(resolve_configured_dimension(1920, 1366), 1920);
    }

    #[test]
    fn integer_scale_rounds_and_never_reaches_zero() {
        // Escala entera: se mantiene.
        assert_eq!(integer_scale_120(120), 120);
        assert_eq!(integer_scale_120(240), 240);
        // Fracciones: sin viewporter solo hay enteros en set_buffer_scale.
        assert_eq!(integer_scale_120(180), 240); // 1.5 -> 2
        assert_eq!(integer_scale_120(150), 120); // 1.25 -> 1
        // Por debajo de 1 nunca puede dar 0 (buffer de tamaño cero).
        assert_eq!(integer_scale_120(60), 120);
    }
}
