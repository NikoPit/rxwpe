use super::{FrameRequest, OutputOptions, Presenter};
use crate::render::{Frame, Gpu};
use anyhow::{Context, Result};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::{ElementState, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::{Key, NamedKey},
    window::{Window, WindowId},
};

pub(crate) fn run<F>(options: OutputOptions, render: F) -> Result<()>
where
    F: FnMut(&Gpu, FrameRequest) -> Result<Option<Frame>> + 'static,
{
    let mut builder = EventLoop::builder();
    #[cfg(target_os = "macos")]
    if !options.window {
        super::macos::configure_event_loop(&mut builder);
    }
    let event_loop = builder.build().context("create window event loop")?;
    let mut app = App {
        options,
        render,
        window: None,
        presenter: None,
        #[cfg(target_os = "macos")]
        desktop_display: None,
        start: Instant::now(),
        next_frame: Instant::now(),
        visible: true,
        hidden_delivered: false,
        error: None,
    };
    event_loop
        .run_app(&mut app)
        .context("run window event loop")?;
    if let Some(error) = app.error {
        return Err(error);
    }
    Ok(())
}

struct App<F> {
    options: OutputOptions,
    render: F,
    window: Option<Arc<Window>>,
    presenter: Option<Presenter<'static>>,
    #[cfg(target_os = "macos")]
    desktop_display: Option<super::macos::DesktopDisplay>,
    start: Instant,
    next_frame: Instant,
    /// False while the output is fully covered or hidden.
    visible: bool,
    /// Whether the hidden state was already delivered, so the player paused
    /// exactly once instead of drawing forever behind other windows.
    hidden_delivered: bool,
    error: Option<anyhow::Error>,
}

impl<F> App<F>
where
    F: FnMut(&Gpu, FrameRequest) -> Result<Option<Frame>> + 'static,
{
    fn initialize(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        #[cfg(target_os = "macos")]
        let desktop = !self.options.window;
        #[cfg(target_os = "macos")]
        let window = if desktop {
            let (window, display) = super::macos::create_desktop_window(event_loop, &self.options)?;
            self.desktop_display = Some(display);
            window
        } else {
            create_window(event_loop, &self.options)?
        };
        #[cfg(not(target_os = "macos"))]
        let window = create_window(event_loop, &self.options)?;
        let window = Arc::new(window);
        let size = window.inner_size();
        let instance = Arc::new(wgpu::Instance::new(&wgpu::InstanceDescriptor::default()));
        let surface = instance
            .create_surface(window.clone())
            .context("create window GPU surface")?;
        let gpu = pollster::block_on(Gpu::from_instance(instance, Some(&surface)))?;
        self.presenter = Some(Presenter::new(
            gpu,
            surface,
            size.width,
            size.height,
            self.options.scale,
        )?);
        #[cfg(target_os = "macos")]
        if desktop {
            super::macos::show_desktop_window(&window)?;
        }
        self.window = Some(window);
        self.start = Instant::now();
        self.next_frame = self.start;
        Ok(())
    }
    fn fail(&mut self, event_loop: &ActiveEventLoop, error: anyhow::Error) {
        self.error = Some(error);
        event_loop.exit();
    }
}

fn create_window(event_loop: &ActiveEventLoop, options: &OutputOptions) -> Result<Window> {
    event_loop
        .create_window(
            Window::default_attributes()
                .with_title(&options.title)
                .with_inner_size(PhysicalSize::new(options.width, options.height)),
        )
        .context("create wallpaper window")
}

impl<F> ApplicationHandler for App<F>
where
    F: FnMut(&Gpu, FrameRequest) -> Result<Option<Frame>> + 'static,
{
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let initialized = if self.window.is_some() {
            Ok(())
        } else {
            self.initialize(event_loop)
        };
        if let Err(error) = initialized {
            self.fail(event_loop, error);
        }
    }
    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed
                    && event.logical_key == Key::Named(NamedKey::Escape) =>
            {
                event_loop.exit()
            }
            WindowEvent::Resized(size) => {
                if let Some(presenter) = &mut self.presenter {
                    presenter.resize(size.width, size.height);
                }
            }
            WindowEvent::Occluded(occluded) => {
                self.visible = !occluded;
                if !self.visible {
                    // Deliver one hidden frame so the player can pause now, then
                    // stop drawing until the output is visible again.
                    self.hidden_delivered = false;
                }
                self.next_frame = Instant::now();
            }
            WindowEvent::RedrawRequested => {
                let Some(presenter) = &mut self.presenter else {
                    return;
                };
                let request = FrameRequest {
                    elapsed: self.start.elapsed().as_secs_f64(),
                    size: presenter.size(),
                    visible: self.visible,
                };
                let frame = match (self.render)(&presenter.gpu, request) {
                    Ok(frame) => frame,
                    Err(error) => {
                        self.fail(event_loop, error);
                        return;
                    }
                };
                if let Some(frame) = frame
                    && let Err(error) = presenter.present(&frame)
                {
                    self.fail(event_loop, error);
                    return;
                }
                if self.visible {
                    self.next_frame =
                        Instant::now() + Duration::from_secs_f64(1. / self.options.fps as f64);
                } else {
                    self.hidden_delivered = true;
                }
            }
            _ => {}
        }
    }
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_os = "macos")]
        if let (Some(display), Some(window)) = (&mut self.desktop_display, &self.window) {
            if let Err(error) = display.refresh(event_loop, window) {
                self.fail(event_loop, error);
                return;
            }
        }
        let due = self.visible && Instant::now() >= self.next_frame;
        let needs_hidden_frame = !self.visible && !self.hidden_delivered;
        if let Some(window) = self.window.as_ref().filter(|_| due || needs_hidden_frame) {
            window.request_redraw();
        }
        // Keep waking while hidden so display changes are still picked up, but
        // never redraw once the pause was delivered.
        let control = if self.visible {
            self.next_frame
        } else {
            Instant::now() + Duration::from_secs(1)
        };
        event_loop.set_control_flow(ControlFlow::WaitUntil(control));
    }
}
