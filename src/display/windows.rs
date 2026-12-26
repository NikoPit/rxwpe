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
        Graphics::Gdi::ScreenToClient,
        UI::WindowsAndMessaging::*,
    },
    core::w,
};
use winit::{
    dpi::PhysicalSize,
    event_loop::ActiveEventLoop,
    monitor::MonitorHandle,
    window::{Window, WindowId},
};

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

    fn place(&self, window: &Window, monitor: &MonitorHandle) -> Result<()> {
        let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
            bail!("expected a Win32 wallpaper window");
        };
        let hwnd = handle.hwnd.get() as HWND;
        let position = monitor.position();
        let size = monitor.size();
        let mut origin = POINT {
            x: position.x,
            y: position.y,
        };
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
            let monitors: Vec<_> = event_loop.available_monitors().collect();
            let names = monitors
                .iter()
                .map(|m| m.name().context("missing Windows display name"))
                .collect::<Result<Vec<_>>>()?;
            monitors[display_index(&names, selector)?].clone()
        } else {
            event_loop
                .primary_monitor()
                .context("no primary Windows display")?
        };
        let name = monitor.name().context("missing Windows display name")?;
        let host = Host::find()?;
        let parent = NonZeroIsize::new(host.parent as isize).context("invalid desktop handle")?;
        let attributes = Window::default_attributes()
            .with_title(&options.title)
            .with_visible(false)
            .with_active(false)
            .with_decorations(false)
            .with_resizable(false)
            .with_inner_size(monitor.size());
        // The parent is an Explorer window found above, borrowed only to
        // create a WS_CHILD. Windows destroys the child if the host exits.
        let attributes = unsafe {
            attributes
                .with_parent_window(Some(RawWindowHandle::Win32(Win32WindowHandle::new(parent))))
        };
        let window = event_loop
            .create_window(attributes)
            .context("create Windows wallpaper")?;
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
        host.place(&window, &monitor)?;
        let target = Target::new(window, options.scale, None)?;
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
        Ok(Self {
            target,
            host,
            name,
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
                .find(|m| m.name().as_ref() == Some(&self.name))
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
    fn selects_device_names_and_zero_based_indices() {
        let names = [r"\\.\DISPLAY2".into(), r"\\.\DISPLAY1".into()];
        assert_eq!(display_index(&names, "0").unwrap(), 0);
        assert_eq!(display_index(&names, r"\\.\display1").unwrap(), 1);
        assert!(display_index(&names, "2").is_err());
        assert!(display_index(&[], "0").is_err());
    }
}
