# AGENTS.md — Guía para agentes de desarrollo

Proyecto: `slint-layer-shell` — plataforma Slint custom sobre Wayland layer-shell.
Toda la infraestructura (conexión wayland, event loop, globals, Skia) es **compartida**
entre todas las ventanas. No la dupliques por ventana bajo ninguna circunstancia.

> **Regla de oro:** si vas a tocar el pipeline de renderizado, lee primero la
> sección 2 completa. La mayoría de los bugs históricos de este crate fueron
> "ventana en blanco" causados por violar una de las reglas R1–R5.

---

## 1. Arquitectura

- **Un solo** `Connection` wayland, un **solo** `EventLoop` de calloop y un
  **solo** `SkiaSharedContext`, viviendo en `AppData` dentro del thread-local `APP`.
- `ensure_app()` inicializa todo una vez; es idempotente.
- `SLINT_EVENTS` (cola de tareas) y `SLINT_PING` (wakeup de calloop) son
  thread-locals **separados de `APP`**: `proxy_handles()` se llama desde
  `set_platform()` mientras `APP` está prestado — no puede tocar `APP`.
- Flujo del bucle principal (`run_inner`):
  1. `timeout = TimerList::next_timeout()`
  2. `event_loop.dispatch(timeout)`
  3. `data.sweep(qh)` → pinta ventanas con trabajo pendiente
  4. **flush**: `dispatch(Some(Duration::ZERO))` → ejecuta idles encolados
     durante el sweep (calloop corre los idles al FINAL de cada dispatch;
     sin este flush, hide/show esperan hasta el próximo despertar real)
  5. segundo `sweep` barato + `handler.on_call()`

---

## 2. ⚠️ REGLAS DE RENDERIZADO (crítico)

### R1 — `needs_redraw` se consume UNA sola vez
- El gate de `render_window` consulta con `.get()`. **Solo** `draw()` /
  `draw_if_needed()` hace `needs_redraw.replace(false)` y pinta.
- Si un gate consume el flag antes, skia nunca pinta y se adjunta un buffer
  recién creado (memoria en ceros = transparente). Síntoma: *"separa espacio
  pero no se ve nada"*.
- Patrón correcto (`render_window`):
  ```rust
  let first_configure = inner.first_configure.get();
  if !first_configure && !inner.adapter.needs_redraw.get() { return; }
  inner.adapter.draw_if_needed();      // consume + pinta
  inner.first_configure.set(false);
  // …damage/attach/frame/commit…
  ```

### R2 — attach solo tras configure vigente
- Per wlr-layer-shell: todo commit que cambia configuración de capa
  (`set_size`, margins, anchor, `exclusive_zone`, interactividad de teclado,
  remapeo tras `hide`) obliga a esperar un nuevo `configure` antes de
  adjuntar buffers.
- Por eso esos métodos ponen `configured.set(false)`; el handler de
  `configure` restaura `configured=true` + `sweep()`.
- Síntomas de violación:
  - `wl_display@1.error: "layerSurface was not configured, but a buffer was attached"`
  - Tras ese error el socket queda legible para siempre → busy-spin 100% CPU.
- Excepciones que NO requieren gating (estado de superficie, no de capa):
  input/opaque regions, viewport, attach(None) de `hide`, y los movimientos
  puros (`WinHandle::set_margins`/`set_anchor`: no cambian tamaño ni buffer y
  el compositor no está obligado a responder con un `configure`).
- `set_margins`/`set_anchor` son deliberadamente **baratos**: un `insert_idle`,
  un `commit` que solo lleva estado de capa (ninguno si la ventana está
  oculta, porque `show_again` reaplica `WindowConf`) y un early-return si el
  valor no cambió. Nada de redraw ni de frame callbacks.

### R3 — buffer age correcto
- En `with_buffer` (skia_non_docs.rs): buffer fresco → `age=0`
  (**repaint completo**); resto → `age=1` (**repaint parcial**).
- Semántica exacta en i-slint-renderer-skia `lib.rs`: `age==0` usa dirty
  region = ventana completa; `age>=1` repinta solo el historial de dirty
  regions. Un buffer nuevo reportando `age>=1` = contenido basura visible.
- `refresh_buffer()` crea slot NUEVO en cada cambio de escala; debe dejar
  `primary_slot` apuntando al mismo slot del `Buffer` que se guarda en
  `inner.buffer`. Canvas y buffer adjunto deben ser SIEMPRE la misma memoria.

### R4 — frame callbacks solo con trabajo pendiente
- `animating = timers pendientes || needs_redraw`. Solo entonces
  `surface.frame(...)` + commit con daño.
- Pedir frames perpetuamente (código viejo) = ciclo infinito de repaints.
  El objetivo del proyecto es **idle ≈ 0% CPU**: no lo rompas.

### R5 — `set_size` = surface + buffer + ventana Slint
- `WinHandle::set_size(w, h)` (lógico) tiene que hacer las tres cosas juntas:
  `layer.set_size` (estado de capa, gate por R2), buffer shm nuevo al tamaño
  físico (`refresh_buffer`, guardado en `inner.buffer`) y `adapter.set_size`
  (para que Slint relea y `render_window` dañe/adjunte el tamaño correcto).
- Si se redimensiona la ventana Slint sin recrear el buffer, el renderer pinta
  un canvas mayor que el slot: contenido cortado o pánico en Skia. Si se
  recrea el buffer sin `adapter.set_size`, `with_buffer` recibe un `size` que
  no es el del canvas.
- Antes de crear el buffer nuevo se hace `attach(None)` + `commit` (si la
  ventana está visible): el buffer viejo ya no mide lo que el surface.
- La input region **default** (todo el surface) se rehace al tamaño nuevo; si
  no, el compositor sigue mandando input en la franja que ya no se ve (clicks
  que no llegan a lo de debajo). Si el cliente la recortó a mano
  (`input_region_custom`), se deja como está: es suya.
- El `wp_viewport` se actualiza en `render_window`, en el **mismo commit** que
  adjunta el buffer nuevo: `source` = tamaño físico de ese buffer,
  `destination` = tamaño **lógico** del surface (el de `config`). Aplicarlo
  antes (p. ej. en `preferred_scale`) es un `out_of_buffer` en cuanto otro
  commit adjunta el buffer viejo con el source nuevo. El buffer se dibuja a
  resolución física (`w * scale`), pero el surface mide en lógicos: si el
  destino se queda con un tamaño anterior, el compositor estira el buffer y el
  contenido sale deformado (el menú del tray se veía más alto que su contenido
  y con las filas espaciadas). Por lo mismo, `preferred_scale` tampoco escribe
  medidas físicas en `config`.
- Ojo con los `.slint`: si el root de la `Window` tiene alto fijo y `set_size`
  lo reduce, Slint centra el root (contenido desplazado). El root debe seguir
  al tamaño (p. ej. `height: menu-height`).

### R6 — primer frame intacto
- Estado inicial obligatorio: `first_configure=true`, `needs_redraw=true`,
  `configured=false`. El primer attach debe ocurrir únicamente después de
  (configure recibido) ∧ (skia pintó realmente).
- Al depurar renders invisibles, sospecha primero: flag consumido dos veces,
  attach sin configure, o canvas/buffer desincronizados (en ese orden).

---

## 3. Ciclo de vida de ventanas y monitores

- **Id estable.** `windows` es un `Vec<Option<WaylandWindow>>` y cada ventana
  guarda un `WindowId { index, generation }`. Los huecos se reutilizan y toda
  búsqueda compara la generación: un `WinHandle` viejo nunca actúa sobre la
  ventana nueva que ocupe ese slot.
- **Nunca `spawn` desde un callback.** `run_inner` tiene `App` tomado
  (`APP.take()`): `WaylandWindow::spawn` paniquea con un mensaje explícito.
  Usa `WaylandWindow::spawn_deferred` / `<Win>Wl::spawn_in_loop`, que encola en
  `SPAWN_QUEUE` y deja que `sweep` la drene con `&mut AppData` y
  `QueueHandle`. El motivo no es estético: `ensure_app` vería `APP == None` y
  abriría una **segunda** conexión Wayland, con la ventana en un loop que no
  corre.
- **Un adapter por componente.** `create_window` empuja el
  `SkiaWindowAdapter` a `PENDING_ADAPTERS` y el `Component::new()` que viene
  justo después lo saca con `pop()`. No vuelvas al `.last()` global: una
  ventana nueva recibiría el adapter de otra (posiblemente cerrada).
- **Cierre determinista.** `close()` pone `alive=false` (handles y métodos
  pasan a no-op al instante) y encola `AppData::close_window`, que saca la
  ventana del vector, destruye el `zwlr_layer_surface_v1` (drop del
  `LayerSurface`) y el `wp_viewport`, quita la superficie del mapa y limpia
  teclado/pointer. El rol se destruye antes de soltar el buffer y todo ocurre
  en un idle: `LayerShellHandler::closed` llega en mitad del dispatch, mutar
  `windows` ahí es reentrancia.
- **No iteres `windows` mientras cierras.** Recolecta `WindowId` y cierra
  después (dentro de un `insert_idle` si vienes de un handler).
- **Monitores.** `new_output`/`update_output` insertan o renombran en
  `shared.monitors` (una entrada por `WlOutput`); `output_destroyed` la quita y
  cierra, desde un idle, las ventanas cuyo `monitor_name` o último
  `surface_enter` era ese output. El protocolo no tiene `set_output` para una
  layer surface ya creada: recrearla es la única alternativa y no se hace.
- **Globals opcionales.** `wp_fractional_scale_v1`, `wp_viewporter` y
  `wp_cursor_shape_v1` se bindean con `optional_global`. Sin viewporter el
  buffer se escala con `set_buffer_scale` entero; sin fractional se usa la
  escala entera del output en `surface_enter`. Prueba ambos caminos con
  `SLINT_LS_DISABLE_GLOBALS=fractional_scale,viewporter,cursor_shape`.

## 4. Recetas de debugging

```bash
# Trazar protocolo completo (buscar errores y orden de eventos)
WAYLAND_DEBUG=1 cargo run --example demo 2> wl.log
grep "Protocol error" wl.log

# Contadores temporales: patrón eprintln tras variable de entorno
if std::env::var_os("SLINT_LS_DEBUG_SPIN").is_some() { eprintln!(…); }
# ELIMINAR toda instrumentación temporal antes del commit

# Verificar idle CPU (muestrear tras 8s, cuando ya no hay actividad)
cargo build --release --example demo
DEMO_AUTOTEST=1 ./target/release/examples/demo & sleep 8
ps -o pid,stat,%cpu,time -p $(pgrep -x demo)

# Si gira al 100% sin logs: stack con gdb
gdb -p $(pgrep -x demo) -batch -ex bt
```

Interpretación rápida:
| Síntoma | Causa probable |
|---|---|
| Ventana en blanco desde el inicio | R1 (flag doble-consumido) |
| En blanco tras hide/show | R2 (attach pre-configure) |
| Contenido basura/girado | R3 (age/canvas-buffer desincronizados) |
| 100% CPU estable | socket muerto por error de protocolo (ver R2) o flush faltante |

---

## 5. Verificación obligatoria antes de commit

1. `cargo clippy --all-targets` — cero warnings nuevos.
2. Demo **visible** (confirmación humana: el agente no ve la pantalla).
3. `DEMO_AUTOTEST=1`: hide/show, resize y ciclo de vida (crear, cerrar y
   recrear una ventana) sin `Protocol error` en stderr.
4. `SLINT_LS_DISABLE_GLOBALS=fractional_scale,viewporter,cursor_shape` con
   `DEMO_AUTOTEST=1`: arranca y pinta con los fallbacks.
5. CPU idle ~0% tras 8 segundos.

---

## 6. Commits

- Conventional commits: tipo en inglés, cuerpo en español (≤72 cols).
- Cambios internos/rendimiento = `perf`; `feat` solo si la API pública
  (`windows!`, `shell!`, `run_windows!`, `WindowConf`, `spawn`, `WinHandle`)
  cambió.

---

## 7. Mapa del código

| Archivo | Responsabilidad |
|---|---|
| `src/lib.rs` | API pública: `windows!`, `shell!`, `run_windows!`, `run_event_loop` |
| `src/configure.rs` | `WindowConf` + builder (width/height/anchor/margins/layer…) |
| `src/event_macros.rs` | `windows!` → genera `<Comp>Wl::spawn/hide/toggle…`; `shell!` → además agrupa las ventanas en un struct con `new()`/`run()` |
| `src/wayland_adapter.rs` | `AppData`/`SharedStates`, `ensure_app`, `create_window`, `WindowId`, cierre y spawn diferido, `WaylandWindow`/`WinHandle`, `render_window`, `sweep`, handlers de capa/escala/output |
| `src/wayland_adapter/win_impl.rs` | Input: pointer/keyboard → `WindowEvent` de slint |
| `src/wayland_adapter/way_helper.rs` | `set_config`, `PointerState`+cursores, registro del ping de wakeup |
| `src/wayland_adapter/viewporter.rs` | Escalado por viewport |
| `src/wayland_adapter/fractional_scaling.rs` | wp_fractional_scale_v1 |
| `src/skia_non_docs.rs` | `SkiaSoftwareBufferReal` (RenderBuffer, age), `SkiaWindowAdapter` |
| `src/slint_adapter.rs` | `SlintPlatform`, pila `PENDING_ADAPTERS` (un adapter por componente), proxy de eventos slint→calloop |
| `examples/demo.rs` | Barra + panel flotante; `DEMO_AUTOTEST=1` prueba scripted (resize y ciclo de vida) |

Dependencias pinneadas: `slint`/`i-slint-core`/`i-slint-renderer-skia` 1.17,
`smithay-client-toolkit` 0.20 (calloop vía sus reexports — no añadir calloop
directo). Al actualizar slint/sctk, re-verificar R2–R4 contra las fuentes del
crate (`~/.cargo/registry/src/.../i-slint-renderer-skia-*/lib.rs`).

---

## 8. Trampas conocidas

- `LoopHandle`/`WinHandle` **no son Send**: closures hacia el loop deben
  quedar en el hilo principal. Para programar acciones usa
  `slint::Timer::single_shot`, no threads + `invoke_from_event_loop`.
- `SlotPool::create_buffer` asigna slot nuevo en cada llamada (el pool
  crece); no llamarlo en caliente, solo en cambios de escala/tamaño.
- Sin `wp_viewporter` no hay `destination`: la escala del buffer se redondea a
  entero y se aplica con `wl_surface.set_buffer_scale`. Toda ruta de render
  nueva debe respetar las dos ramas (viewport / sin viewport).
- El timer de slint usa ms enteros (`i_slint_core::animations::Instant`);
  calcular timeouts manualmente, no esperar `Duration` nativo.
