use slint_layer_shell::{
    layer_properties::{LayerAnchor, LayerType, WindowConf},
    wayland_adapter::WinHandle,
};
use std::{cell::RefCell, rc::Rc};

slint::slint! {
    export component BarUi inherits Window {
        background: #101018f0;
        HorizontalLayout {
            padding-left: 12px;
            padding-right: 12px;
            Text {
                text: "slint-layer-shell · shared event loop";
                color: white;
                vertical-alignment: center;
            }
            Rectangle {}
            Text { text: "idle = 0% cpu"; color: gray; vertical-alignment: center; }
        }
    }

    export component PanelUi inherits Window {
        background: transparent;
        callback toggle-bar();
        Rectangle {
            background: #1e1e2eee;
            border-radius: 12px;
            VerticalLayout {
                padding: 20px;
                spacing: 12px;
                Text { text: "Panel flotante"; color: white; font-size: 16px; }
                Rectangle {
                    height: 44px;
                    border-radius: 8px;
                    background: ta.pressed ? #45475a : #313244;
                    ta := TouchArea {
                        clicked => {
                            box.x = box.x > 0 ? 0 : parent.width - box.width;
                        }
                    }
                    HorizontalLayout {
                        alignment: center;
                        Text { text: "Animar caja"; color: white; }
                    }
                }
                Rectangle {
                    height: 44px;
                    border-radius: 8px;
                    background: ta2.pressed ? #45475a : #313244;
                    ta2 := TouchArea {
                        clicked => { root.toggle-bar(); }
                    }
                    HorizontalLayout {
                        alignment: center;
                        Text { text: "Toggle barra"; color: white; }
                    }
                }
                box := Rectangle {
                    x: 0;
                    width: 36px;
                    height: 36px;
                    border-radius: 18px;
                    background: #f5c2e7;
                    animate x { duration: 800ms; easing: ease-in-out; }
                }
            }
        }
    }
}

fn bar_conf() -> WindowConf {
    WindowConf::builder()
        .width(1366_u32)
        .height(36_u32)
        .anchor_1(LayerAnchor::TOP | LayerAnchor::LEFT | LayerAnchor::RIGHT)
        .exclusive_zone(36)
        .layer_type(LayerType::Top)
        .build()
        .unwrap()
}

fn panel_conf() -> WindowConf {
    WindowConf::builder()
        .width(300_u32)
        .height(280_u32)
        .anchor_1(LayerAnchor::TOP | LayerAnchor::RIGHT)
        .margins(60, 20, 0, 0)
        .layer_type(LayerType::Overlay)
        .build()
        .unwrap()
}

// Ventana que el autotest crea y cierra en caliente, sin colisionar con las
// otras dos.
fn dynamic_conf() -> WindowConf {
    WindowConf::builder()
        .width(260_u32)
        .height(160_u32)
        .anchor_1(LayerAnchor::TOP | LayerAnchor::LEFT)
        .margins(80, 0, 0, 400)
        .layer_type(LayerType::Overlay)
        .build()
        .unwrap()
}

// Una sola declaración: genera BarUiWl/PanelUiWl, los spawnea y deja
// `Shell::run` con el event loop compartido.
slint_layer_shell::shell! {
    struct Shell {
        bar: BarUi = "demo-bar" => bar_conf(),
        panel: PanelUi = "demo-panel" => panel_conf(),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::builder()
        .filter_level(log::LevelFilter::Info)
        .init();

    let shell = Shell::new();

    // Toggle the bar from the panel: exercises WinHandle + hide/show path.
    let bar_handle = shell.bar.get_handler();
    shell.panel.on_toggle_bar(move || {
        bar_handle.toggle();
    });

    // Optional scripted check: DEMO_AUTOTEST=1 hides/shows the bar through
    // slint timers (also validates the TimerList -> calloop timeout path),
    // resizes the panel and then quits the shared loop cleanly.
    if std::env::var_os("DEMO_AUTOTEST").is_some() {
        let h1 = shell.bar.get_handler();
        let h2 = shell.bar.get_handler();
        slint::Timer::single_shot(std::time::Duration::from_secs(2), move || {
            log::info!("AUTOTEST: hiding bar");
            h1.hide();
            slint::Timer::single_shot(std::time::Duration::from_secs(2), move || {
                log::info!("AUTOTEST: showing bar");
                h2.show_again();
            });
        });

        // Resize del panel (WinHandle::set_size): crece por encima del tamaño
        // inicial (el pool de shm se agranda solo) y vuelve.
        let p1 = shell.panel.get_handler();
        let p2 = shell.panel.get_handler();
        slint::Timer::single_shot(std::time::Duration::from_secs(4), move || {
            log::info!("AUTOTEST: panel 300x420");
            p1.set_size(300, 420);
            slint::Timer::single_shot(std::time::Duration::from_secs(2), move || {
                log::info!("AUTOTEST: panel 300x280");
                p2.set_size(300, 280);
            });
        });

        // Ciclo de vida: crear desde un timer (spawn diferido, el loop ya
        // corre), cerrar dejando el componente vivo y volver a crear en el
        // mismo slot liberado.
        type Dynamic = Rc<RefCell<Option<(PanelUiWl, WinHandle)>>>;
        let dynamic: Dynamic = Rc::new(RefCell::new(None));

        let spawn_slot = dynamic.clone();
        slint::Timer::single_shot(std::time::Duration::from_secs(6), move || {
            log::info!("AUTOTEST: spawning a dynamic window");
            PanelUiWl::spawn_in_loop("demo-dynamic", dynamic_conf(), move |win| {
                log::info!("AUTOTEST: dynamic window ready (alive={})", win.is_alive());
                let handle = win.get_handler();
                *spawn_slot.borrow_mut() = Some((win, handle));
            });
        });

        // Cierra la ventana conservando el componente: la superficie debe
        // destruirse igualmente y el handle quedar muerto.
        let close_slot = dynamic.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(6500), move || {
            let borrowed = close_slot.borrow();
            if let Some((win, handle)) = borrowed.as_ref() {
                log::info!("AUTOTEST: closing dynamic window");
                handle.close();
                assert!(!handle.is_alive(), "el handle debe morir con close()");
                // No-op sobre una ventana cerrada (no debe crear ni pintar).
                handle.set_size(200, 120);
                handle.toggle();
                assert!(!win.is_alive(), "la ventana debe estar muerta tras close()");
            }
            drop(borrowed);
            // Suelta el componente: ya no hay ventana Slint a la que dibujar.
            *close_slot.borrow_mut() = None;
        });

        let respawn_slot = dynamic.clone();
        slint::Timer::single_shot(std::time::Duration::from_secs(7), move || {
            log::info!("AUTOTEST: respawning a dynamic window");
            PanelUiWl::spawn_in_loop("demo-dynamic-2", dynamic_conf(), move |win| {
                let handle = win.get_handler();
                *respawn_slot.borrow_mut() = Some((win, handle));
            });
        });

        let final_slot = dynamic.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(7800), move || {
            if let Some((_, handle)) = final_slot.borrow().as_ref() {
                log::info!("AUTOTEST: closing respawned window");
                handle.close();
            }
            *final_slot.borrow_mut() = None;
        });

        slint::Timer::single_shot(std::time::Duration::from_secs(9), || {
            log::info!("AUTOTEST: quitting shared event loop");
            slint::quit_event_loop().unwrap();
        });
    }

    shell.run()
}
