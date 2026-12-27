//! Native wallpaper presentation with an AppKit window fallback.

mod native;
mod pictures;
mod spaces;

use self::{
    native::Native,
    pictures::Pictures,
    spaces::{Desktop, SpaceId, Spaces},
};
use super::{
    OutputOptions, Presenter,
    window::{Output, Target},
};
use crate::render::{Frame, Gpu};
use anyhow::{Context, Result, bail};
use objc2::rc::Retained;
use objc2_app_kit::{
    NSScreen, NSView, NSWindow, NSWindowAnimationBehavior, NSWindowCollectionBehavior,
    NSWindowOcclusionState,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use winit::{
    dpi::{LogicalSize, PhysicalSize},
    event_loop::{ActiveEventLoop, EventLoopBuilder},
    monitor::MonitorHandle,
    platform::macos::{
        ActivationPolicy, EventLoopBuilderExtMacOS, MonitorHandleExtMacOS, WindowAttributesExtMacOS,
    },
    window::{Window, WindowId},
};

// CGWindowLevelKey's public desktop key. Query the level rather than relying on
// a numeric window level, which macOS is free to change.
const DESKTOP_WINDOW_LEVEL_KEY: u32 = 2;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowLevelForKey(key: u32) -> i32;
    fn CGDisplayIsOnline(display: u32) -> libc::boolean_t;
}

pub(super) fn configure_event_loop(builder: &mut EventLoopBuilder<()>) {
    builder
        .with_activation_policy(ActivationPolicy::Accessory)
        .with_activate_ignoring_other_apps(false)
        .with_default_menu(false);
}

pub(super) fn create_output(
    event_loop: &ActiveEventLoop,
    options: &OutputOptions,
) -> Result<Output> {
    DesktopDisplay::new(event_loop, options).map(Output::Desktop)
}

fn screen_for(monitor: &MonitorHandle) -> Option<Retained<NSScreen>> {
    let screen_ptr = monitor.ns_screen()?;
    // SAFETY: winit supplies this NSScreen pointer on the main thread. Retain it
    // while reading the frame so a display notification cannot invalidate it.
    unsafe { Retained::<NSScreen>::retain(screen_ptr.cast()) }
}

// winit lists only active displays. A sleeping display can still be online,
// and AppKit may take a moment to restore its NSScreen after wake.
fn inactive_display_retry(online: bool, next_check: Instant) -> Result<Instant> {
    if !online {
        bail!("macOS wallpaper display was disconnected");
    }
    Ok(next_check)
}

struct DesktopWindow {
    target: Target,
    native: Retained<NSWindow>,
    space: Option<SpaceId>,
    primed: bool,
}

impl DesktopWindow {
    fn new(
        event_loop: &ActiveEventLoop,
        options: &OutputOptions,
        screen: &NSScreen,
        placement: Option<(&Spaces, SpaceId)>,
        shared: Option<&Arc<Gpu>>,
    ) -> Result<Self> {
        let frame = screen.frame();
        let window = event_loop
            .create_window(
                Window::default_attributes()
                    .with_title(&options.title)
                    .with_inner_size(LogicalSize::new(frame.size.width, frame.size.height))
                    .with_decorations(false)
                    .with_resizable(false)
                    .with_active(false)
                    .with_visible(false)
                    .with_has_shadow(false),
            )
            .context("create macOS desktop window")?;
        let native = native_window(&window)?;
        // One level above the system wallpaper and below desktop icons. Never use
        // normal/fullscreen window levels for a background.
        native.setLevel(unsafe { CGWindowLevelForKey(DESKTOP_WINDOW_LEVEL_KEY) } as isize + 1);
        native.setIgnoresMouseEvents(true);
        native.setMovable(false);
        // Use NSScreen's frame directly. It is in AppKit points, including the menu
        // bar and Dock areas, and handles mixed Retina/non-Retina display origins.
        native.setFrame_display(frame, false);
        // SAFETY: These flags do not change ownership or the window delegate. The
        // window remains owned by winit and every call occurs on the main thread.
        unsafe {
            native.setHidesOnDeactivate(false);
            native.setExcludedFromWindowsMenu(true);
            native.setAnimationBehavior(NSWindowAnimationBehavior::None);
            let mut behavior = NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary;
            if placement.is_none() {
                behavior |= NSWindowCollectionBehavior::CanJoinAllSpaces;
            }
            native.setCollectionBehavior(behavior);
        }
        let target = Target::new(window, options.scale, shared)?;
        if let Some((spaces, id)) = placement {
            spaces.assign(window_number(&native)?, id)?;
        }
        // SAFETY: Ordering after assignment keeps the new window off other Spaces.
        // Unlike winit's set_visible this never makes the window key.
        unsafe { native.orderFrontRegardless() };
        if let Some((spaces, id)) = placement {
            spaces.verify(window_number(&native)?, id)?;
        }
        Ok(Self {
            target,
            native,
            space: placement.map(|(_, id)| id),
            primed: false,
        })
    }
}

fn window_number(window: &NSWindow) -> Result<i32> {
    // SAFETY: The NSWindow is owned by a live winit window on this thread.
    let number = i32::try_from(unsafe { window.windowNumber() })?;
    anyhow::ensure!(number > 0, "wallpaper window has no WindowServer number");
    Ok(number)
}

pub(super) struct DesktopDisplay {
    monitor_id: u32,
    frame: [f64; 5],
    native: Option<Box<Native>>,
    next_check: Instant,
    spaces: Option<Spaces>,
    pictures: Option<Pictures>,
    stopping: Arc<AtomicBool>,
    windows: Vec<DesktopWindow>,
}

impl DesktopDisplay {
    fn new(event_loop: &ActiveEventLoop, options: &OutputOptions) -> Result<Self> {
        let monitor = select_monitor(event_loop, options.display.as_deref())?;
        let monitor_id = monitor.native_id();
        let screen = screen_for(&monitor).context("selected display has no NSScreen")?;
        let frame = screen.frame();
        let stopping = Arc::new(AtomicBool::new(false));
        let flag = stopping.clone();
        let pictures = match ctrlc::set_handler(move || flag.store(true, Ordering::Relaxed)) {
            Ok(()) => Some(Pictures::default()),
            Err(error) => {
                eprintln!("Cannot restore desktop pictures on termination: {error}");
                None
            }
        };
        let mut display = Self {
            stopping,
            pictures,
            monitor_id,
            frame: [
                frame.origin.x,
                frame.origin.y,
                frame.size.width,
                frame.size.height,
                screen.backingScaleFactor(),
            ],
            native: None,
            next_check: Instant::now() + Duration::from_secs(1),
            spaces: match Spaces::load(monitor_id) {
                Ok(spaces) => Some(spaces),
                Err(error) => {
                    eprintln!("Using one wallpaper window across Spaces: {error:#}");
                    None
                }
            },
            windows: Vec::new(),
        };
        if display.spaces.is_some()
            && display.pictures.is_some()
            && objc2_foundation::NSProcessInfo::processInfo()
                .operatingSystemVersion()
                .majorVersion
                >= 26
        {
            match Native::new(frame, screen.backingScaleFactor(), options.scale) {
                Ok(native) => display.native = Some(Box::new(native)),
                Err(error) => eprintln!("Using wallpaper windows: {error:#}"),
            }
        }
        display.sync(event_loop, options, &screen)?;
        Ok(display)
    }

    pub(super) fn restore_pictures(&mut self) {
        self.pictures = None;
    }

    pub(super) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    pub(super) fn presenter(&self) -> &Presenter<'_> {
        match &self.native {
            Some(native) => &native.presenter,
            None => &self.windows[0].target.presenter,
        }
    }

    pub(super) fn resize(&mut self, id: WindowId, size: PhysicalSize<u32>) {
        if let Some(window) = self.windows.iter_mut().find(|w| w.target.window.id() == id) {
            window.target.presenter.resize(size.width, size.height);
            window.primed = false;
        }
    }

    pub(super) fn present(&mut self, frame: &Frame) -> Result<()> {
        if let Some(native) = &mut self.native {
            if native.presenter.present(frame)?
                && let Some(pictures) = &mut self.pictures
                && let Err(error) =
                    pictures.start(self.monitor_id, Some(native.id), &native.presenter, frame)
            {
                eprintln!("Cannot start native wallpaper: {error:#}");
                self.pictures = None;
                self.next_check = Instant::now();
            }
            return Ok(());
        }
        for window in &mut self.windows {
            // Seed every Space before the first switch. Update both sides of
            // a transition when visible, and the active desktop even if covered.
            // Other Spaces keep their last drawable.
            // SAFETY: All windows are live and owned by this AppKit thread.
            if !window.primed
                || window.space.is_none()
                || unsafe { window.native.isOnActiveSpace() }
                || window
                    .native
                    .occlusionState()
                    .contains(NSWindowOcclusionState::Visible)
            {
                window.primed = window.target.presenter.present(frame)?;
            }
        }
        if self.windows[0].primed
            && let Some(pictures) = &mut self.pictures
            && let Err(error) = pictures.start(
                self.monitor_id,
                None,
                &self.windows[0].target.presenter,
                frame,
            )
        {
            eprintln!("Cannot prepare desktop picture: {error:#}");
            self.pictures = None;
        }
        Ok(())
    }

    /// Returns a retry deadline when the display is connected but cannot draw.
    pub(super) fn refresh(
        &mut self,
        event_loop: &ActiveEventLoop,
        options: &OutputOptions,
    ) -> Result<Option<Instant>> {
        if Instant::now() < self.next_check {
            return Ok(None);
        }
        self.next_check = Instant::now() + Duration::from_secs(1);
        let screen = event_loop
            .available_monitors()
            .find(|monitor| monitor.native_id() == self.monitor_id)
            .as_ref()
            .and_then(screen_for);
        let Some(screen) = screen else {
            // SAFETY: CoreGraphics accepts the previously selected display ID.
            let online = unsafe { CGDisplayIsOnline(self.monitor_id) } != 0;
            return inactive_display_retry(online, self.next_check).map(Some);
        };
        let frame = screen.frame();
        let coordinates = [
            frame.origin.x,
            frame.origin.y,
            frame.size.width,
            frame.size.height,
            screen.backingScaleFactor(),
        ];
        if self.frame != coordinates {
            if let Some(native) = &mut self.native {
                native.resize(frame, screen.backingScaleFactor());
            }
            for window in &mut self.windows {
                window.native.setFrame_display(frame, false);
                window.primed = false;
            }
            self.frame = coordinates;
        }
        self.sync(event_loop, options, &screen)?;
        Ok(None)
    }

    fn sync(
        &mut self,
        event_loop: &ActiveEventLoop,
        options: &OutputOptions,
        screen: &NSScreen,
    ) -> Result<()> {
        if self.native.is_some() {
            if let (Some(spaces), Some(pictures)) = (&self.spaces, &mut self.pictures)
                && !pictures.failed()
            {
                match spaces
                    .desktops()
                    .and_then(|desktops| pictures.update(&desktops))
                {
                    Ok(()) => return Ok(()),
                    Err(error) => eprintln!("Cannot update native wallpaper: {error:#}"),
                }
            }
            // Keep the player's device and all uploaded textures alive while
            // switching to desktop windows. Retry the static poster only once.
            eprintln!("Falling back to wallpaper windows");
            self.pictures = Some(Pictures::default());
        }
        let native = self.native.take();
        let gpu = native.as_ref().map(|n| &n.presenter.gpu);
        if let Some(spaces) = &self.spaces {
            match sync_spaces(spaces, &mut self.windows, event_loop, options, screen, gpu) {
                Ok(desktops) => {
                    if let Some(pictures) = &mut self.pictures
                        && let Err(error) = pictures.update(&desktops)
                    {
                        eprintln!("Cannot synchronize desktop pictures: {error:#}");
                        self.pictures = None;
                    }
                    return Ok(());
                }
                Err(error) => {
                    eprintln!("Using one wallpaper window across Spaces: {error:#}");
                    self.spaces = None;
                }
            }
        }
        self.pictures = None;
        if self.windows.first().is_none_or(|w| w.space.is_some()) {
            let shared = self
                .windows
                .first()
                .map(|w| &w.target.presenter.gpu)
                .or(gpu);
            let fallback = DesktopWindow::new(event_loop, options, screen, None, shared)?;
            self.windows = vec![fallback];
        }
        Ok(())
    }
}

fn sync_spaces(
    spaces: &Spaces,
    windows: &mut Vec<DesktopWindow>,
    event_loop: &ActiveEventLoop,
    options: &OutputOptions,
    screen: &NSScreen,
    gpu: Option<&Arc<Gpu>>,
) -> Result<Vec<Desktop>> {
    let desktops = spaces.desktops()?;
    // Add replacements before retiring old windows so even a complete change
    // of Space IDs preserves the GPU used by the running player.
    for &Desktop { id, .. } in &desktops {
        if let Some(window) = windows.iter().find(|w| w.space == Some(id)) {
            spaces.verify(window_number(&window.native)?, id)?;
        } else {
            let shared = windows.first().map(|w| &w.target.presenter.gpu).or(gpu);
            windows.push(DesktopWindow::new(
                event_loop,
                options,
                screen,
                Some((spaces, id)),
                shared,
            )?);
        }
    }
    windows.retain(|w| desktops.iter().any(|d| Some(d.id) == w.space));
    Ok(desktops)
}

fn native_window(window: &Window) -> Result<Retained<NSWindow>> {
    let handle = window.window_handle().context("get macOS window handle")?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        bail!("expected an AppKit window handle");
    };
    // SAFETY: The raw handle belongs to the live winit window, and the caller is
    // on the main thread. Retaining the NSView keeps it alive for this lookup.
    let view = unsafe { Retained::<NSView>::retain(handle.ns_view.as_ptr().cast()) }
        .context("macOS window has no NSView")?;
    view.window().context("macOS view has no NSWindow")
}

fn select_monitor(event_loop: &ActiveEventLoop, display: Option<&str>) -> Result<MonitorHandle> {
    let monitors: Vec<_> = event_loop.available_monitors().collect();
    let Some(display) = display else {
        return event_loop
            .primary_monitor()
            .or_else(|| monitors.first().cloned())
            .context("no macOS displays are available");
    };
    if let Ok(index) = display.parse::<usize>() {
        if let Some(monitor) = monitors.get(index) {
            return Ok(monitor.clone());
        }
    } else if let Some(monitor) = monitors
        .iter()
        .find(|monitor| monitor.name().as_deref() == Some(display))
    {
        return Ok(monitor.clone());
    }
    let available = monitors
        .iter()
        .enumerate()
        .map(|(index, monitor)| format!("{index}: {}", monitor.name().unwrap_or_default()))
        .collect::<Vec<_>>()
        .join(", ");
    bail!("macOS display {display:?} not found; available displays: {available}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactive_display_retries_only_while_connected() -> Result<()> {
        let next_check = Instant::now() + Duration::from_secs(1);
        assert_eq!(inactive_display_retry(true, next_check)?, next_check);
        assert!(inactive_display_retry(false, next_check).is_err());
        Ok(())
    }
}
