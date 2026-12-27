#[cfg(target_os = "macos")]
use super::macos as desktop;
#[cfg(target_os = "linux")]
use super::x11 as desktop;
use super::{FrameRequest, OutputMode, OutputOptions, Presenter, ScaleMode};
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

pub(super) fn run<F>(options: OutputOptions, render: F) -> Result<()>
where
    F: FnMut(&Gpu, FrameRequest) -> Result<Option<Frame>> + 'static,
{
    let mut builder = EventLoop::builder();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let OutputMode::Desktop = options.mode {
        desktop::configure_event_loop(&mut builder);
    }
    let event_loop = builder.build().context("create window event loop")?;
    let mut app = App::new(options, render);
    event_loop
        .run_app(&mut app)
        .context("run window event loop")?;
    if let Some(error) = app.error {
        return Err(error);
    }
    Ok(())
}

/// Each window owns a surface. All surfaces use one device so a single
/// rendered frame can be presented without copying it back to the CPU.
pub(super) struct Target {
    pub(super) window: Arc<Window>,
    pub(super) presenter: Presenter<'static>,
}

impl Target {
    pub(super) fn new(window: Window, scale: ScaleMode, shared: Option<&Arc<Gpu>>) -> Result<Self> {
        let window = Arc::new(window);
        let size = window.inner_size();
        let instance = match shared {
            Some(gpu) => gpu.instance.clone(),
            None => Arc::new(wgpu::Instance::new(&wgpu::InstanceDescriptor::default())),
        };
        let surface = instance
            .create_surface(window.clone())
            .context("create window GPU surface")?;
        let gpu = match shared {
            Some(gpu) => gpu.clone(),
            None => pollster::block_on(Gpu::from_instance(instance, Some(&surface)))?,
        };
        let presenter = Presenter::new(gpu, surface, size.width, size.height, scale)?;
        Ok(Self { window, presenter })
    }
}

pub(super) enum Output {
    Window(Target),
    #[cfg(target_os = "macos")]
    Desktop(desktop::DesktopDisplay),
}

impl Output {
    fn new(event_loop: &ActiveEventLoop, options: &OutputOptions) -> Result<Self> {
        match options.mode {
            OutputMode::Preview((width, height)) => {
                let window = event_loop
                    .create_window(
                        Window::default_attributes()
                            .with_title(&options.title)
                            .with_inner_size(PhysicalSize::new(width, height)),
                    )
                    .context("create preview window")?;
                Ok(Self::Window(Target::new(window, options.scale, None)?))
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            OutputMode::Desktop => desktop::create_output(event_loop, options),
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            OutputMode::Desktop => anyhow::bail!("desktop playback is unsupported"),
        }
    }

    fn presenter(&self) -> &Presenter<'_> {
        match self {
            Self::Window(target) => &target.presenter,
            #[cfg(target_os = "macos")]
            Self::Desktop(display) => display.presenter(),
        }
    }

    fn resize(&mut self, id: WindowId, size: PhysicalSize<u32>) {
        match self {
            Self::Window(target) => {
                if target.window.id() == id {
                    target.presenter.resize(size.width, size.height);
                }
            }
            #[cfg(target_os = "macos")]
            Self::Desktop(display) => display.resize(id, size),
        }
    }

    fn present(&mut self, frame: &Frame) -> Result<()> {
        match self {
            Self::Window(target) => target.presenter.present(frame).map(|_| ()),
            #[cfg(target_os = "macos")]
            Self::Desktop(display) => display.present(frame),
        }
    }
}

struct App<F> {
    options: OutputOptions,
    render: F,
    output: Option<Output>,
    start: Instant,
    next_frame: Instant,
    /// False only while a preview is occluded. Desktop playback stays active.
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
    fn new(options: OutputOptions, render: F) -> Self {
        Self {
            options,
            render,
            output: None,
            start: Instant::now(),
            next_frame: Instant::now(),
            visible: true,
            hidden_delivered: false,
            error: None,
        }
    }

    fn occlusion_changed(&mut self, occluded: bool) {
        // Keep desktop playback running behind other windows.
        if let OutputMode::Desktop = self.options.mode {
            return;
        }
        self.visible = !occluded;
        if !self.visible {
            // Deliver one hidden frame so the player can pause now, then
            // stop drawing until the output is visible again.
            self.hidden_delivered = false;
        }
        self.next_frame = Instant::now();
    }

    fn draw(&mut self) -> Result<()> {
        let Some(output) = &mut self.output else {
            return Ok(());
        };
        let presenter = output.presenter();
        let request = FrameRequest {
            elapsed: self.start.elapsed().as_secs_f64(),
            size: presenter.size(),
            visible: self.visible,
        };
        if let Some(frame) = (self.render)(&presenter.gpu, request)? {
            output.present(&frame)?;
        }
        if self.visible {
            self.next_frame =
                Instant::now() + Duration::from_secs_f64(1. / self.options.fps as f64);
        } else {
            self.hidden_delivered = true;
        }
        Ok(())
    }

    fn initialize(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        self.output = Some(Output::new(event_loop, &self.options)?);
        self.start = Instant::now();
        self.next_frame = self.start;
        Ok(())
    }
    fn fail(&mut self, event_loop: &ActiveEventLoop, error: anyhow::Error) {
        self.error = Some(error);
        event_loop.exit();
    }
}

impl<F> ApplicationHandler for App<F>
where
    F: FnMut(&Gpu, FrameRequest) -> Result<Option<Frame>> + 'static,
{
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let initialized = if self.output.is_some() {
            Ok(())
        } else {
            self.initialize(event_loop)
        };
        if let Err(error) = initialized {
            self.fail(event_loop, error);
        }
    }
    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed
                    && event.logical_key == Key::Named(NamedKey::Escape) =>
            {
                event_loop.exit()
            }
            WindowEvent::Resized(size) => {
                if let Some(output) = &mut self.output {
                    output.resize(id, size);
                }
            }
            WindowEvent::Occluded(occluded) => self.occlusion_changed(occluded),
            WindowEvent::RedrawRequested => {
                if let Some(Output::Window(target)) = &self.output
                    && target.window.id() == id
                    && let Err(error) = self.draw()
                {
                    self.fail(event_loop, error);
                }
            }
            _ => {}
        }
    }
    #[cfg(target_os = "macos")]
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // AppKit termination can end the process before run_app returns.
        if let Some(Output::Desktop(display)) = &mut self.output {
            display.restore_pictures();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_os = "macos")]
        if let Some(Output::Desktop(display)) = &mut self.output {
            if display.stopping() {
                event_loop.exit();
                return;
            }
            match display.refresh(event_loop, &self.options) {
                Ok(Some(retry)) => self.next_frame = retry,
                Ok(None) => {}
                Err(error) => {
                    self.fail(event_loop, error);
                    return;
                }
            }
        }
        let due = self.visible && Instant::now() >= self.next_frame;
        let needs_hidden_frame = !self.visible && !self.hidden_delivered;
        if let Some(output) = self.output.as_ref().filter(|_| due || needs_hidden_frame) {
            match output {
                Output::Window(target) => target.window.request_redraw(),
                // A desktop may have no NSWindow to deliver redraw events.
                #[cfg(target_os = "macos")]
                Output::Desktop(_) => {
                    if let Err(error) = self.draw() {
                        self.fail(event_loop, error);
                        return;
                    }
                }
            }
        }
        // A covered preview only needs one redraw to deliver the pause.
        let control = if self.visible {
            self.next_frame
        } else {
            Instant::now() + Duration::from_secs(1)
        };
        event_loop.set_control_flow(ControlFlow::WaitUntil(control));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_keeps_its_frame_schedule_across_occlusion_changes() {
        let mut app = App::new(OutputOptions::default(), |_, _| unreachable!());
        let deadline = Instant::now() + Duration::from_secs(1);
        app.next_frame = deadline;

        for occluded in [true, false] {
            app.occlusion_changed(occluded);
            assert!(app.visible);
            assert_eq!(app.next_frame, deadline);
        }
    }

    #[test]
    fn preview_pauses_when_covered_and_resumes_when_uncovered() {
        let mut app = App::new(
            OutputOptions {
                mode: OutputMode::Preview((1280, 720)),
                ..Default::default()
            },
            |_, _| unreachable!(),
        );
        for _ in 0..2 {
            app.occlusion_changed(true);
            assert!(!app.visible);
            assert!(!app.hidden_delivered);
            app.hidden_delivered = true;
            app.occlusion_changed(false);
            assert!(app.visible);
        }
    }
}
