//! An unmanaged desktop window on one XRandR output.

use super::{
    OutputOptions,
    window::{Output, Target},
};
use anyhow::{Context, Result, bail};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use winit::{
    event_loop::{ActiveEventLoop, EventLoopBuilder},
    platform::x11::{EventLoopBuilderExtX11, WindowAttributesExtX11, WindowType},
    window::Window,
};
use x11_dl::xlib::Xlib;

pub(super) fn configure_event_loop(builder: &mut EventLoopBuilder<()>) {
    builder.with_x11();
}

pub(super) fn create_output(
    event_loop: &ActiveEventLoop,
    options: &OutputOptions,
) -> Result<Output> {
    let monitor = match options.display.as_deref() {
        Some(name) => event_loop
            .available_monitors()
            .find(|monitor| monitor.name().as_deref() == Some(name))
            .with_context(|| format!("no active X11 output named {name:?}"))?,
        None => event_loop
            .primary_monitor()
            // winit may synthesize a 1x1 primary when no outputs are active.
            .filter(|primary| event_loop.available_monitors().any(|m| m == *primary))
            .context("no active primary X11 output")?,
    };
    let window = event_loop
        .create_window(
            Window::default_attributes()
                .with_title(&options.title)
                .with_position(monitor.position())
                .with_inner_size(monitor.size())
                .with_decorations(false)
                .with_visible(false)
                .with_override_redirect(true)
                .with_x11_window_type(vec![WindowType::Desktop]),
        )
        .context("create X11 wallpaper window")?;
    window
        .set_cursor_hittest(false)
        .context("make X11 wallpaper click-through")?;

    // winit maps windows raised. An override-redirect window bypasses the
    // window manager, so lower it explicitly on the same connection.
    let xlib = Xlib::open().context("load Xlib")?;
    let (RawDisplayHandle::Xlib(display), RawWindowHandle::Xlib(handle)) = (
        window.display_handle()?.as_raw(),
        window.window_handle()?.as_raw(),
    ) else {
        bail!("expected Xlib handles for the X11 wallpaper");
    };
    let display = display
        .display
        .context("missing Xlib display")?
        .as_ptr()
        .cast();
    window.set_visible(true);
    // SAFETY: Both handles belong to this live window on the event loop thread.
    unsafe {
        (xlib.XLowerWindow)(display, handle.window);
        (xlib.XFlush)(display);
    }
    Ok(Output::Window(Target::new(window, options.scale, None)?))
}
