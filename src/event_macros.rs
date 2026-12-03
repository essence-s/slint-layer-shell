#[macro_export]
macro_rules! windows {
    ($($slint_win:ty),+) => {
        use $crate::wayland_adapter::WaylandWindow;
        #[allow(unused_imports)]
        use std::io::Write;
        $crate::macro_internal::paste! {
            $(
                struct [<$slint_win Wl>] {
                    ui: $slint_win ,
                    way: WaylandWindow,
                }

                impl std::fmt::Debug for [<$slint_win Wl>] {
                    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.debug_struct("WlWindow")
                        .field("wayland_side:", &self.way)
                        .finish()
                    }
                }

                impl [<$slint_win Wl>] {
                    pub fn spawn(name: &str, window_conf: $crate::configure::WindowConf) -> Self {
                        let way_win = WaylandWindow::spawn(name, window_conf);
                        [<$slint_win Wl>] {
                            ui: $slint_win::new().unwrap(),
                            way: way_win
                        }
                    }

                    /// Spawns the window from a Slint callback (or a timer).
                    ///
                    /// Before the loop starts this is a plain `spawn`. While
                    /// the loop runs the window is created in the next loop
                    /// tick and `on_ready` receives the wrapper with the
                    /// component already built. Keep that wrapper alive (the
                    /// library owns the wayland side until `close`).
                    pub fn spawn_in_loop<F>(name: &str, window_conf: $crate::configure::WindowConf, on_ready: F)
                    where
                        F: FnOnce(Self) + 'static,
                    {
                        WaylandWindow::spawn_deferred(name, window_conf, move |way_win| {
                            on_ready([<$slint_win Wl>] {
                                ui: $slint_win::new().unwrap(),
                                way: way_win,
                            });
                        });
                    }

                    /// Closes the window (destroys its layer surface).
                    pub fn close(&self) {
                        self.way.close();
                    }

                    /// Whether the window is still open.
                    pub fn is_alive(&self) -> bool {
                        self.way.is_alive()
                    }

                    pub fn hide(&self) {
                        self.way.hide();
                    }
                    pub fn show_again(&mut self) {
                        self.way.show_again();
                    }

                    pub fn toggle(&mut self) {
                        self.way.toggle();
                    }

                    pub fn grab_focus(&self) {
                        self.way.grab_focus();
                    }

                    pub fn remove_focus(&self) {
                        self.way.remove_focus();
                    }

                    pub fn add_input_region(&self, x: i32, y: i32, width: i32, height: i32) {
                        self.way.add_input_region(x, y, width, height);
                    }

                    pub fn subtract_input_region(&self, x: i32, y: i32, width: i32, height: i32) {
                        self.way.subtract_input_region(x, y, width, height);
                    }

                    pub fn add_opaque_region(&self, x: i32, y: i32, width: i32, height: i32) {
                        self.way.add_opaque_region(x, y, width, height);
                    }

                    pub fn subtract_opaque_region(&self, x: i32, y: i32, width: i32, height: i32) {
                        self.way.subtract_opaque_region(x, y, width, height);
                    }

                    pub fn set_exclusive_zone(&mut self, val: i32) {
                        self.way.set_exclusive_zone(val);
                    }

                    pub fn set_margins(&self, top: i32, right: i32, bottom: i32, left: i32) {
                        self.way.set_margins(top, right, bottom, left);
                    }

                    pub fn set_anchor(&self, anchor: $crate::layer_properties::LayerAnchor) {
                        self.way.set_anchor(anchor);
                    }

                    pub fn set_size(&self, width: u32, height: u32) {
                        self.way.set_size(width, height);
                    }

                    pub fn get_handler(&self) -> $crate::wayland_adapter::WinHandle {
                        self.way.get_handler()
                    }

                    pub fn parts(self) -> ($slint_win, WaylandWindow) {
                        let [<$slint_win Wl>] { ui, way } = self;
                        (ui, way)
                    }
                }

                impl $crate::WindowHandler for [<$slint_win Wl>] {
                    fn on_call(
                        &mut self,
                    ) -> Result<(), Box<dyn std::error::Error>> {
                        // All windows share one event loop owned by the app;
                        // `run_event_loop` drives it directly.
                        Ok(())
                    }

                    fn get_span(&self) -> String {
                        self.way.span().to_string()
                    }
                }

                impl std::ops::Deref for [<$slint_win Wl>] {
                    type Target = [<$slint_win>];
                    fn deref(&self) -> &Self::Target {
                        &self.ui
                    }
                }
            )+
        }
    };
}

/// Declares all windows of the app in one place: spawns them with their
/// `WindowConf`, hides the ones marked in `hidden`, and gives the whole set
/// to the event loop. Replaces `windows![] + spawn + hide + run_windows!`.
///
/// Every entry must end with a comma (the `expr` fragment rule).
///
/// ```ignore
/// slint_layer_shell::shell! {
///     pub struct Shell {
///         bar: StatusBarWindow = "barrita" => bar_conf(),
///         panel: ControlCenter = "control-center" => panel_conf(),
///     }
///     hidden: [panel]
/// }
///
/// let shell = Shell::new();   // spawn + hide
/// shell.run()                 // event loop
/// ```
#[macro_export]
macro_rules! shell {
    (
        $(#[$shell_meta:meta])*
        $vis:vis struct $shell:ident {
            $(
                $(#[$field_meta:meta])*
                $field:ident : $win:ty = $name:literal => $conf:expr
            ),+ $(,)?
        }
        $(hidden: [ $($hidden_field:ident),* $(,)? ])?
        $(,)?
    ) => {
        $crate::windows![$($win),+];

        $crate::macro_internal::paste! {
            $(#[$shell_meta])*
            #[derive(Debug)]
            $vis struct $shell {
                $(
                    $(#[$field_meta])*
                    pub $field: [<$win Wl>],
                )+
            }

            impl $shell {
                /// Spawns every surface in declaration order and hides the
                /// ones listed in `hidden`.
                pub fn new() -> Self {
                    let shell = Self {
                        $(
                            $field: [<$win Wl>]::spawn($name, $conf),
                        )+
                    };
                    $(
                        $(
                            shell.$hidden_field.hide();
                        )*
                    )?
                    shell
                }

            }

            impl Default for $shell {
                fn default() -> Self {
                    Self::new()
                }
            }
        }

        // Fuera del `paste!`: `$crate` no se puede usar dentro de su expansión.
        impl $shell {
            /// Consumes the shell and runs the shared event loop.
            pub fn run(self) -> Result<(), Box<dyn ::std::error::Error>> {
                $crate::run_event_loop(vec![
                    $(Box::new(self.$field) as Box<dyn $crate::WindowHandler>),+
                ])
            }
        }
    };
}

#[macro_export]
macro_rules! run_windows {
    (
        windows: [ $($entry:tt),+ $(,)? ]
        $(,)?
    ) => {{
        let mut windows = Vec::new();
        $(
            windows.push(Box::new($entry) as Box<dyn $crate::WindowHandler>);
        )+
        $crate::run_event_loop(windows)
    }};
}
