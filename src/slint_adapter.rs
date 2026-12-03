use slint::platform::{EventLoopProxy, Platform, WindowAdapter};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::skia_non_docs::SkiaWindowAdapter;
use smithay_client_toolkit::reexports::calloop::ping::Ping;

thread_local! {
    /// Adapters waiting for their Slint component.
    ///
    /// `WaylandWindow` creation pushes its adapter and the `Component::new()`
    /// that follows pops it: one adapter per component, in creation order. A
    /// plain list read with `.last()` would hand a new component the adapter
    /// of a different (possibly closed) window.
    static PENDING_ADAPTERS: RefCell<Vec<Rc<SkiaWindowAdapter>>> = const { RefCell::new(Vec::new()) };
}

/// Registers `adapter` for the next `Component::new()` on this thread.
pub(crate) fn push_pending_adapter(adapter: Rc<SkiaWindowAdapter>) {
    PENDING_ADAPTERS.with(|adapters| adapters.borrow_mut().push(adapter));
}

/// Set by [`SlintEventProxy::quit_event_loop`], consumed by the shared event
/// loop in `wayland_adapter::run_inner`.
pub(crate) static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

pub struct SlintPlatform;

impl Default for SlintPlatform {
    fn default() -> Self {
        SlintPlatform
    }
}

impl Platform for SlintPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let adapter = PENDING_ADAPTERS.with(|adapters| adapters.borrow_mut().pop());
        match adapter {
            Some(adapter) => Ok(adapter),
            None => Err("create_window_adapter sin ventana: crea el componente con \
                 <Win>Wl::spawn (antes del loop) o <Win>Wl::spawn_in_loop (desde \
                 un callback); un Component::new() suelto no tiene superficie"
                .into()),
        }
    }

    fn debug_log(&self, arguments: core::fmt::Arguments) {
        if let Some(val) = arguments.as_str() {
            log::info!("{val}");
        } else {
            log::info!("{arguments}");
        }
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        let (queue, ping) = crate::wayland_adapter::proxy_handles();
        Some(Box::new(SlintEventProxy { queue, ping }))
    }
}

#[allow(clippy::type_complexity)]
struct SlintEventProxy {
    queue: Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>,
    ping: Ping,
}

impl EventLoopProxy for SlintEventProxy {
    fn quit_event_loop(&self) -> Result<(), i_slint_core::api::EventLoopError> {
        QUIT_REQUESTED.store(true, Ordering::Release);
        self.ping.ping();
        Ok(())
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), i_slint_core::api::EventLoopError> {
        // The critical section only appends to the queue; queued closures run
        // after the lock is released. A blocking lock is therefore safe and,
        // unlike `try_lock`, it never silently drops the event under
        // contention (e.g. a second thread invoking while the loop drains).
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(event);
        self.ping.ping();
        Ok(())
    }
}
