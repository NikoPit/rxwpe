//! Present a child window behind Explorer's desktop icons.

use super::{OutputOptions, Presenter, window::Target};
use crate::render::Frame;
use anyhow::{Context, Result, bail, ensure};
use raw_window_handle::{HasWindowHandle, RawWindowHandle, Win32WindowHandle};
use std::{
    num::NonZeroIsize,
    ptr::null_mut,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{HWND, POINT},
        Graphics::Gdi::{GetMonitorInfoW, MONITORINFOEXW, ScreenToClient},
        UI::WindowsAndMessaging::*,
    },
    core::w,
};
use winit::{
    dpi::PhysicalSize,
    event_loop::ActiveEventLoop,
    monitor::MonitorHandle,
    platform::windows::MonitorHandleExtWindows,
    window::{Window, WindowId},
};

struct Display {
    name: String,
    origin: POINT,
    size: PhysicalSize<u32>,
}

impl Display {
    // winit's Windows name() and size() unwrap GetMonitorInfoW, which can
    // fail after enumeration if the user disconnects a monitor.
    fn snapshot(monitor: MonitorHandle) -> Option<Self> {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // MONITORINFOEXW begins with MONITORINFO and cbSize selects the extended form.
        if unsafe { GetMonitorInfoW(monitor.hmonitor() as _, (&raw mut info).cast()) } == 0 {
            return None;
        }
        let rect = info.monitorInfo.rcMonitor;
        let end = info.szDevice.iter().position(|&c| c == 0)?;
        Some(Self {
            name: String::from_utf16_lossy(&info.szDevice[..end]),
            origin: POINT {
                x: rect.left,
                y: rect.top,
            },
            size: PhysicalSize::new(
                (rect.right - rect.left) as u32,
                (rect.bottom - rect.top) as u32,
            ),
        })
    }
}

struct Host {
    parent: HWND,
    after: HWND,
}

impl Host {
    fn find() -> Result<Self> {
        // Explorer's undocumented 0x052c message requests a separate wallpaper
        // layer. Bound the wait in case the shell is unresponsive.
        unsafe {
            let shell = FindWindowW(w!("Progman"), null_mut());
            ensure!(
                !shell.is_null() && shell == GetShellWindow(),
                "Windows Explorer desktop unavailable"
            );
            ensure!(
                SendMessageTimeoutW(shell, 0x052c, 0xd, 1, SMTO_ABORTIFHUNG, 1000, null_mut()) != 0,
                "Explorer did not respond to the wallpaper request"
            );

            // Windows 11's raised desktop places both the icon view and
            // wallpaper WorkerW inside Progman. Insert between those siblings.
            let icons = FindWindowExW(shell, null_mut(), w!("SHELLDLL_DefView"), null_mut());
            if !icons.is_null() && !FindWindowExW(shell, icons, w!("WorkerW"), null_mut()).is_null()
            {
                return Ok(Self {
                    parent: shell,
                    after: icons,
                });
            }

            // Classic layout: the wallpaper WorkerW follows the top-level
            // window containing the icon view in desktop Z order.
            let mut owner = shell;
            loop {
                if !FindWindowExW(owner, null_mut(), w!("SHELLDLL_DefView"), null_mut()).is_null() {
                    let parent = FindWindowExW(null_mut(), owner, w!("WorkerW"), null_mut());
                    if !parent.is_null() {
                        return Ok(Self {
                            parent,
                            after: HWND_TOP,
                        });
                    }
                    break;
                }
                owner = FindWindowExW(
                    null_mut(),
                    if owner == shell { null_mut() } else { owner },
                    w!("WorkerW"),
                    null_mut(),
                );
                if owner.is_null() {
                    break;
                }
            }
        }
        bail!("Explorer has no supported wallpaper layer; use --window for a preview")
    }

    fn place(&self, window: &Window, monitor: &Display) -> Result<()> {
        let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
            bail!("expected a Win32 wallpaper window");
        };
        let hwnd = handle.hwnd.get() as HWND;
        let size = monitor.size;
        let mut origin = monitor.origin;
        // Monitor coordinates can be negative. Child coordinates are relative
        // to the Explorer host, which may span the entire virtual desktop.
        unsafe {
            ensure!(
                GetParent(hwnd) == self.parent,
                "Explorer wallpaper host was lost"
            );
            ensure!(
                ScreenToClient(self.parent, &mut origin) != 0,
                "cannot locate Explorer wallpaper layer"
            );
            ensure!(
                SetWindowPos(
                    hwnd,
                    self.after,
                    origin.x,
                    origin.y,
                    size.width as i32,
                    size.height as i32,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW
                ) != 0,
                "cannot position wallpaper behind desktop icons"
            );
        }
        Ok(())
    }
}

fn make_click_through(window: &Window) -> Result<()> {
    window.set_cursor_hittest(false)?;
    // winit enables WS_EX_LAYERED for click-through. Windows requires
    // an explicit opacity before it can show a layered child.
    let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
        bail!("expected a Win32 wallpaper window");
    };
    unsafe {
        ensure!(
            SetLayeredWindowAttributes(handle.hwnd.get() as HWND, 0, 255, LWA_ALPHA) != 0,
            "cannot set wallpaper opacity"
        );
    }
    Ok(())
}

fn display_index(names: &[String], selector: &str) -> Result<usize> {
    selector
        .parse::<usize>()
        .ok()
        .filter(|&i| i < names.len())
        .or_else(|| {
            names
                .iter()
                .position(|name| name.eq_ignore_ascii_case(selector))
        })
        .with_context(|| {
            format!(
                "no Windows display {selector:?}; available displays: {}",
                names.join(", ")
            )
        })
}

pub(super) struct DesktopDisplay {
    target: Target,
    host: Host,
    name: String,
    next_check: Instant,
    stop: Arc<AtomicBool>,
}

impl DesktopDisplay {
    pub(super) fn new(event_loop: &ActiveEventLoop, options: &OutputOptions) -> Result<Self> {
        let monitor = if let Some(selector) = &options.display {
            let mut monitors: Vec<_> = event_loop
                .available_monitors()
                .filter_map(Display::snapshot)
                .collect();
            let names: Vec<_> = monitors.iter().map(|m| m.name.clone()).collect();
            monitors.swap_remove(display_index(&names, selector)?)
        } else {
            event_loop
                .primary_monitor()
                .and_then(Display::snapshot)
                .context("no primary Windows display")?
        };
        let host = Host::find()?;
        let parent = NonZeroIsize::new(host.parent as isize).context("invalid desktop handle")?;
        let attributes = Window::default_attributes()
            .with_title(&options.title)
            .with_visible(false)
            .with_active(false)
            .with_decorations(false)
            .with_resizable(false)
            .with_inner_size(monitor.size);
        // The parent is an Explorer window found above, borrowed only to
        // create a WS_CHILD. Windows destroys the child if the host exits.
        let attributes = unsafe {
            attributes
                .with_parent_window(Some(RawWindowHandle::Win32(Win32WindowHandle::new(parent))))
        };
        let window = event_loop
            .create_window(attributes)
            .context("create Windows wallpaper")?;
        make_click_through(&window)?;
        host.place(&window, &monitor)?;
        let target = Target::new(window, options.scale, None)?;
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
        Ok(Self {
            target,
            host,
            name: monitor.name,
            next_check: Instant::now(),
            stop,
        })
    }

    pub(super) fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub(super) fn presenter(&self) -> &Presenter<'_> {
        &self.target.presenter
    }

    pub(super) fn resize(&mut self, id: WindowId, size: PhysicalSize<u32>) {
        if self.target.window.id() == id {
            self.target.presenter.resize(size.width, size.height);
        }
    }

    pub(super) fn present(&mut self, frame: &Frame) -> Result<()> {
        self.target.presenter.present(frame).map(|_| ())
    }

    pub(super) fn refresh(
        &mut self,
        event_loop: &ActiveEventLoop,
        _: &OutputOptions,
    ) -> Result<()> {
        if Instant::now() >= self.next_check {
            self.next_check = Instant::now() + Duration::from_secs(1);
            let monitor = event_loop
                .available_monitors()
                .filter_map(Display::snapshot)
                .find(|m| m.name == self.name)
                .context("Windows wallpaper display was disconnected")?;
            self.host.place(&self.target.window, &monitor)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layered_child_accepts_opacity_without_an_explorer_session() -> Result<()> {
        use winit::{event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows};

        struct Probe;
        impl winit::application::ApplicationHandler for Probe {
            fn resumed(&mut self, event_loop: &ActiveEventLoop) {
                let hidden = Window::default_attributes()
                    .with_visible(false)
                    .with_active(false);
                let parent = event_loop.create_window(hidden.clone()).unwrap();
                let handle = parent.window_handle().unwrap();
                // The parent outlives the child.
                let attributes = unsafe { hidden.with_parent_window(Some(handle.as_raw())) };
                let child = event_loop.create_window(attributes).unwrap();
                make_click_through(&child).unwrap();
                event_loop.exit();
            }

            fn window_event(
                &mut self,
                _: &ActiveEventLoop,
                _: WindowId,
                _: winit::event::WindowEvent,
            ) {
            }
        }

        EventLoop::builder()
            .with_any_thread(true)
            .build()?
            .run_app(&mut Probe)?;
        Ok(())
    }

    #[test]
    fn selects_device_names_and_zero_based_indices() {
        let names = [r"\\.\DISPLAY2".into(), r"\\.\DISPLAY1".into()];
        assert_eq!(display_index(&names, "0").unwrap(), 0);
        assert_eq!(display_index(&names, r"\\.\display1").unwrap(), 1);
        assert!(display_index(&names, "2").is_err());
        assert!(display_index(&[], "0").is_err());
    }
}
