//! Desktop and ordinary-window presentation of GPU frames.

use crate::render::{Blend, Compositor, Frame, Gpu, Layer};
use anyhow::{Context, Result, bail};
use std::sync::Arc;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
mod wayland_runner;
mod window;
#[cfg(target_os = "linux")]
mod x11;

#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
pub(crate) enum ScaleMode {
    Fit,
    #[default]
    Fill,
    Stretch,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum OutputMode {
    Preview((u32, u32)),
    Desktop,
}

#[derive(Debug, Clone)]
pub(crate) struct OutputOptions {
    pub(crate) mode: OutputMode,
    pub(crate) fps: u32,
    pub(crate) title: String,
    pub(crate) scale: ScaleMode,
    pub(crate) display: Option<String>,
}

impl Default for OutputOptions {
    fn default() -> Self {
        Self {
            mode: OutputMode::Desktop,
            fps: 30,
            title: "rxwpe".into(),
            scale: ScaleMode::Fill,
            display: None,
        }
    }
}

/// What the host asks the renderer for on each frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameRequest {
    /// Seconds since playback started.
    pub(crate) elapsed: f64,
    /// Output size in pixels, which video frames are converted for.
    pub(crate) size: (u32, u32),
    /// False when a covered preview should pause and return no frame.
    /// Desktop outputs stay active even when fully covered.
    pub(crate) visible: bool,
}

pub(crate) fn run<F>(options: OutputOptions, render: F) -> Result<()>
where
    F: FnMut(&Gpu, FrameRequest) -> Result<Option<Frame>> + 'static,
{
    if options.fps == 0 || matches!(options.mode, OutputMode::Preview((0, _) | (_, 0))) {
        bail!("output dimensions and frame rate must be greater than zero");
    }
    match options.mode {
        OutputMode::Preview(_) => window::run(options, render),
        #[cfg(target_os = "linux")]
        OutputMode::Desktop => {
            let set = |key| std::env::var_os(key).is_some_and(|value| !value.is_empty());
            match linux_backend(
                set("WAYLAND_DISPLAY") || set("WAYLAND_SOCKET"),
                set("DISPLAY"),
            )? {
                LinuxBackend::Wayland => wayland_runner::run(options, render),
                LinuxBackend::X11 => window::run(options, render),
            }
        }
        #[cfg(target_os = "macos")]
        OutputMode::Desktop => window::run(options, render),
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        OutputMode::Desktop => bail!(
            "desktop playback requires Linux with Wayland or X11, or macOS; use --window for a preview"
        ),
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq, Eq)]
enum LinuxBackend {
    Wayland,
    X11,
}

#[cfg(any(target_os = "linux", test))]
fn linux_backend(wayland: bool, x11: bool) -> Result<LinuxBackend> {
    // XWayland also sets DISPLAY in a Wayland session.
    match (wayland, x11) {
        (true, _) => Ok(LinuxBackend::Wayland),
        (false, true) => Ok(LinuxBackend::X11),
        (false, false) => {
            bail!("no desktop session found: set WAYLAND_DISPLAY, WAYLAND_SOCKET or DISPLAY")
        }
    }
}

pub(crate) struct Presenter<'a> {
    pub(crate) gpu: Arc<Gpu>,
    surface: wgpu::Surface<'a>,
    config: wgpu::SurfaceConfiguration,
    compositor: Compositor,
    scale: ScaleMode,
}

impl<'a> Presenter<'a> {
    pub(crate) fn new(
        gpu: Arc<Gpu>,
        surface: wgpu::Surface<'a>,
        width: u32,
        height: u32,
        scale: ScaleMode,
    ) -> Result<Self> {
        let capabilities = surface.get_capabilities(&gpu.adapter);
        let format = capabilities
            .formats
            .iter()
            .find(|f| f.is_srgb())
            .copied()
            .or_else(|| capabilities.formats.first().copied())
            .context("surface exposes no texture formats")?;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: capabilities.alpha_modes[0],
            view_formats: vec![],
        };
        surface.configure(&gpu.device, &config);
        let compositor = Compositor::new(&gpu.device, format);
        Ok(Self {
            gpu,
            surface,
            config,
            compositor,
            scale,
        })
    }
    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.gpu.device, &self.config);
    }
    pub(crate) fn size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }
    fn output_layer(&self, frame: &Frame) -> Layer {
        let (width, height) = self.size();
        let [draw_width, draw_height] =
            scaled_size(frame.width(), frame.height(), width, height, self.scale);
        Layer {
            corners: None,
            uv: [0., 0., 1., 1.],
            image: frame.image.clone(),
            center: [width as f32 / 2., height as f32 / 2.],
            size: [draw_width, draw_height],
            rotation: 0.,
            color: [1.; 4],
            blend: Blend::Replace,
        }
    }

    /// Returns false if no buffer was committed and the caller should retry.
    pub(crate) fn present(&mut self, frame: &Frame) -> Result<bool> {
        let target = match self.surface.get_current_texture() {
            Ok(target) => target,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.gpu.device, &self.config);
                return Ok(false);
            }
            Err(wgpu::SurfaceError::Timeout) => return Ok(false),
            Err(error) => return Err(error).context("acquire output frame"),
        };
        let (width, height) = self.size();
        let layer = self.output_layer(frame);
        let view = target
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.compositor
            .draw(&self.gpu, &view, width, height, [0., 0., 0., 1.], &[layer]);
        target.present();
        Ok(true)
    }
}

fn scaled_size(
    source_width: u32,
    source_height: u32,
    width: u32,
    height: u32,
    mode: ScaleMode,
) -> [f32; 2] {
    let sw = source_width as f32;
    let sh = source_height as f32;
    let sx = width as f32 / sw;
    let sy = height as f32 / sh;
    match mode {
        ScaleMode::Stretch => [width as f32, height as f32],
        ScaleMode::Fit => [sw * sx.min(sy), sh * sx.min(sy)],
        ScaleMode::Fill => [sw * sx.max(sy), sh * sx.max(sy)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn linux_desktop_prefers_wayland_over_xwayland() {
        assert_eq!(linux_backend(true, true).unwrap(), LinuxBackend::Wayland);
        assert_eq!(linux_backend(true, false).unwrap(), LinuxBackend::Wayland);
        assert_eq!(linux_backend(false, true).unwrap(), LinuxBackend::X11);
        assert!(linux_backend(false, false).is_err());
    }

    #[test]
    fn scaling_keeps_aspect_ratio_and_distinguishes_crop() {
        let fit = scaled_size(1920, 1080, 1000, 1000, ScaleMode::Fit);
        assert!((fit[0] - 1000.).abs() < 0.001);
        assert!((fit[1] - 562.5).abs() < 0.001);
        let fill = scaled_size(1920, 1080, 1000, 1000, ScaleMode::Fill);
        assert!((fill[0] - 1777.7778).abs() < 0.001);
        assert!((fill[1] - 1000.).abs() < 0.001);
        assert_eq!(
            scaled_size(1920, 1080, 1000, 1000, ScaleMode::Stretch),
            [1000., 1000.]
        );
    }
}
