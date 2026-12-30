fn view_window(
    app: &midi_does::app::App,
    _window: iced::window::Id,
) -> iced::Element<'_, midi_does::app::AppMessage> {
    app.view()
}

fn main() -> iced::Result {
    // Hide-to-tray needs the X11 backend: native Wayland has no way to hide a
    // window or remove it from the taskbar. When XWayland is available
    // (DISPLAY is set), prefer it so closing the window hides it to the tray.
    if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
        // SAFETY: runs at the start of `main` before env_logger, iced, PipeWire,
        // MIDI, or any other threads are spawned.
        unsafe {
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::remove_var("WAYLAND_SOCKET");
        }
    }

    env_logger::init();

    iced::daemon(
        midi_does::app::App::new,
        midi_does::app::App::update,
        view_window,
    )
    .title(|app: &midi_does::app::App, _window: iced::window::Id| app.title())
    .theme(|app: &midi_does::app::App, _window: iced::window::Id| app.theme())
    .subscription(midi_does::app::App::subscription)
    .run()
}
