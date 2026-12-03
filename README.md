# slint-layer-shell

Plataforma [Slint](https://slint.dev) para **Wayland layer-shell**: ventanas
Slint renderizadas con Skia sobre superficies `zwlr_layer_surface_v1`, con una
sola conexión Wayland, un solo event loop de calloop y un solo contexto Skia
compartidos por todas las ventanas.

Pensado para barras, paneles, menús y widgets de escritorio que deben quedar
por encima (o por debajo) de las ventanas normales sin participar en el
protocolo xdg-shell.

## Características

- Un único `Connection` + `EventLoop` + `SkiaSharedContext` por proceso.
- Idle real a ~0 % de CPU: solo despierta con eventos Wayland, timers,
  animaciones o tareas de Slint.
- Repintado por dirty regions y buffer age (sin repintar toda la superficie).
- `hide`/`show`, resize, márgenes, anchors, zonas exclusivas, regiones de
  input/opaque y foco de teclado en caliente.
- Crear y **cerrar** ventanas en caliente desde callbacks, con ids estables:
  un `WinHandle` de una ventana cerrada no hace nada.
- Escalado fraccional (`wp_fractional_scale_v1` + `wp_viewport`), adopción del
  tamaño que el compositor decida en `configure` y monitores conectados
  después del arranque.
- Globals opcionales: sin `wp_fractional_scale_v1`/`wp_viewporter`/`wp_cursor_shape_v1`
  la ventana sigue funcionando (escala entera, buffer lógico, sin cursor).
- Sin `unsafe` en el crate.

## Requisitos

- Linux + Wayland.
- Compositor con `zwlr_layer_shell_v1` (wlroots, Hyprland, Sway, KDE Plasma…).
- Globals imprescindibles: `wl_compositor`, `zwlr_layer_shell_v1` y `wl_shm`.
  `wp_fractional_scale_v1`, `wp_viewporter` y `wp_cursor_shape_v1` son
  opcionales y tienen fallback.
- Rust **1.92+** (lo exige Slint 1.17).

Las versiones de Slint (`=1.17.1`) y `smithay-client-toolkit` (`=0.20.0`)
están fijadas exactamente porque el crate usa APIs internas del renderer Skia.

## Inicio rápido

```toml
[dependencies]
slint = { version = "=1.17.1", default-features = false, features = ["renderer-skia", "compat-1-2"] }
slint-layer-shell = "0.1"
```

```rust
use slint_layer_shell::layer_properties::{LayerAnchor, LayerType, WindowConf};

slint::slint! {
    export component Bar inherits Window {
        background: #101018;
        Text { text: "slint-layer-shell"; color: white; }
    }
}

fn bar_conf() -> WindowConf {
    WindowConf::builder()
        .width(1920_u32)
        .height(36_u32)
        .anchor_1(LayerAnchor::TOP | LayerAnchor::LEFT | LayerAnchor::RIGHT)
        .exclusive_zone(36)
        .layer_type(LayerType::Top)
        .build()
        .unwrap()
}

slint_layer_shell::shell! {
    struct Shell {
        bar: Bar = "mi-barra" => bar_conf(),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let shell = Shell::new();
    shell.run()
}
```

`shell!` genera el struct, spawnea cada superficie en orden de declaración y
ofrece `run()` con el event loop compartido. Para ocultar ventanas al arrancar:

```rust
slint_layer_shell::shell! {
    struct Shell {
        bar: Bar = "mi-barra" => bar_conf(),
        panel: Panel = "mi-panel" => panel_conf(),
    }
    hidden: [panel]
}
```

También se puede usar `windows!` + `WaylandWindow::spawn` + `run_windows!` si
se prefiere montar las ventanas a mano, o `run_event_loop` con handlers
propios.

### Ventanas dinámicas

`shell!`/`windows!` generan para cada ventana un `<Win>Wl::spawn_in_loop` que
se puede llamar desde un callback o un timer sin abrir una segunda conexión
Wayland: la creación se encola y ocurre en el siguiente tick del loop.

```rust
// slot: Rc<RefCell<Option<PanelWl>>>  (mantiene vivo el componente)
PanelWl::spawn_in_loop("mi-panel", panel_conf(), move |win| {
    let handle = win.get_handler();
    *slot.borrow_mut() = Some((win, handle));
});

// Más tarde, desde otro callback:
handle.close();
assert!(!handle.is_alive());   // y cualquier acción posterior es no-op
```

Reglas:

- `WaylandWindow::spawn` / `<Win>Wl::spawn` son síncronos y solo valen
  **antes** de `run()`; dentro del loop usa `spawn_in_loop` (si llamas al
  síncrono, paniquea con un mensaje explícito).
- La ventana la posee la librería: vive hasta `close()` o hasta que el
  compositor la cierre. El `ComponentHandle` debe seguir vivo mientras quieras
  dibujarla.
- `close()` destruye el `zwlr_layer_surface_v1`, su `wp_viewport`, suelta el
  buffer y limpia el foco de teclado/pointer. Es idempotente y seguro desde
  callbacks.

### `WindowConf`

El builder acepta:

| Método | Descripción |
|---|---|
| `.width(px)` / `.height(px)` | Tamaño lógico solicitado (obligatorios). |
| `.anchor_1(..)` … `.anchor_4(..)` | Anchors del layer shell; se combinan con `\|`. |
| `.margins(top, right, bottom, left)` | Márgenes lógicos. |
| `.layer_type(..)` | `Background`, `Bottom`, `Top` (por defecto) u `Overlay`. |
| `.exclusive_zone(px)` | Reserva espacio en el borde. |
| `.board_interactivity(..)` | `None`, `OnDemand` o `Exclusive`. |
| `.monitor("HDMI-A-1")` | Nombre del output. |
| `.natural_scroll(bool)` | Invierte la dirección del scroll. |

### `WinHandle`

`get_handler()` devuelve un `WinHandle` clonable que encola acciones en el
event loop (seguro desde callbacks de Slint):

```rust
let bar = shell.bar.get_handler();
shell.panel.on_toggle_bar(move || bar.toggle());
```

Métodos: `hide`, `show_again`, `toggle`, `close`, `is_alive`, `grab_focus`,
`remove_focus`, `set_size`, `set_margins`, `set_anchor`, `set_exclusive_zone`
y las regiones `add_/subtract_` de input y opaque.

Para cerrar la aplicación de forma ordenada basta con
`slint::quit_event_loop()`; el event loop compartido despierta, retorna de
`run()` y deja de consumir CPU.

## Arquitectura

- `src/wayland_adapter.rs`: `AppData`, ventanas, routing de eventos por
  `wl_surface`, renderizado, delegates y `run_event_loop`.
- `src/wayland_adapter/win_impl.rs`: pointer/keyboard/touch → eventos Slint.
- `src/wayland_adapter/viewporter.rs` y `fractional_scaling.rs`: escalado.
- `src/skia_non_docs.rs`: `RenderBuffer` sobre shm y `SkiaWindowAdapter`.
- `src/slint_adapter.rs`: `Platform` de Slint y proxy de eventos.
- `src/event_macros.rs`: `windows!`, `shell!`, `run_windows!`.

Las reglas de renderizado R1–R6 y las recetas de depuración están en
[`AGENTS.md`](AGENTS.md).

## Desarrollo y verificación

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo test --doc

# Demo visible (barra + panel; requiere un compositor layer-shell)
cargo run --example demo

# Prueba scripted: hide/show, resize, ventanas dinámicas (crear/cerrar/
# recrear) y salida limpia del loop
DEMO_AUTOTEST=1 cargo run --example demo

# Probar los fallbacks sin cambiar de compositor
SLINT_LS_DISABLE_GLOBALS=fractional_scale,viewporter,cursor_shape \
  DEMO_AUTOTEST=1 cargo run --example demo
```

`SLINT_LS_DISABLE_GLOBALS` acepta `fractional_scale`, `viewporter` y
`cursor_shape` separados por comas. El CI de GitHub ejecuta formato, clippy y
tests.

## Limitaciones actuales

- El event loop y la plataforma son por proceso; no se pueden tener dos
  instancias independientes.
- El tamaño inicial es una petición: si el compositor impone otro tamaño en
  `configure`, se adopta y el buffer se redimensiona.
- Si un monitor desaparece no se puede reasignar su layer surface (el
  protocolo no tiene `set_output`): las ventanas que pedían ese monitor o que
  estaban mapeadas en él se cierran. Las demás quedan donde el compositor las
  reubique dentro del output que les toque.
- Cada cambio de tamaño/escala crea un slot nuevo en el `SlotPool` (no se
  reutilizan buffers todavía); el pool crece hasta el pico alcanzado.
