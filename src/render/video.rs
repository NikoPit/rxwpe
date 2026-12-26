//! Decoded YUV planes and their conversion into compositor images.
//!
//! FFmpeg delivers frames as I420 (a full-resolution luma plane followed by
//! half-resolution U and V planes) because that is the decoder's native output
//! and a third of the bytes an RGBA frame needs. The conversion to the sRGB
//! images the compositor samples happens here, on the GPU, so it also serves as
//! the downscale when a frame is converted below its decoded size.

use super::{FRAME_FORMAT, Gpu, GpuImage};
use anyhow::{Context, Result, bail};
use bytemuck::{Pod, Zeroable};
use std::ops::Range;
use std::sync::Arc;
use wgpu::util::DeviceExt;

/// Total bytes of one tightly packed I420 frame, or `None` on overflow.
pub(crate) fn i420_len(width: u32, height: u32) -> Option<usize> {
    let luma = (width as usize).checked_mul(height as usize)?;
    let chroma = (width.div_ceil(2) as usize).checked_mul(height.div_ceil(2) as usize)?;
    luma.checked_add(chroma.checked_mul(2)?)
}

fn plane_ranges(width: u32, height: u32) -> (Range<usize>, Range<usize>, Range<usize>) {
    let luma = width as usize * height as usize;
    let chroma = width.div_ceil(2) as usize * height.div_ceil(2) as usize;
    (
        0..luma,
        luma..luma + chroma,
        luma + chroma..luma + 2 * chroma,
    )
}

/// The matrix that turns decoded YUV back into the sRGB values of the source.
///
/// Values are the rows of the matrix applied to `(Y, U, V)` plus an offset that
/// removes the chroma midpoint and the limited-range luma bias.
#[derive(Debug, Clone, Copy)]
pub(crate) struct YuvColor {
    rows: [[f32; 3]; 3],
    offset: [f32; 3],
}

impl Default for YuvColor {
    /// BT.709 limited range, the HD default and the safest choice when a stream
    /// does not declare its colour space.
    fn default() -> Self {
        Self::new(0.2126, 0.0722, true)
    }
}

impl YuvColor {
    /// `kr` and `kb` are the BT.709/601/2020 luma coefficients. Limited range
    /// input uses 16..235 for luma and 16..240 for chroma; full range uses the
    /// whole 0..255 span with chroma centred at 128.
    fn new(kr: f32, kb: f32, limited: bool) -> Self {
        let kg = 1. - kr - kb;
        let (y_offset, y_scale, chroma_center, chroma_scale) = if limited {
            (16. / 255., 255. / 219., 128. / 255., 255. / 224.)
        } else {
            (0., 1., 0.5, 1.)
        };
        let red_v = 2. * (1. - kr) * chroma_scale;
        let blue_u = 2. * (1. - kb) * chroma_scale;
        let green_u = -2. * kb * (1. - kb) / kg * chroma_scale;
        let green_v = -2. * kr * (1. - kr) / kg * chroma_scale;
        let rows = [
            [y_scale, 0., red_v],
            [y_scale, green_u, green_v],
            [y_scale, blue_u, 0.],
        ];
        let base = y_offset * y_scale;
        Self {
            rows,
            offset: [
                -(base + red_v * chroma_center),
                -(base + (green_u + green_v) * chroma_center),
                -(base + blue_u * chroma_center),
            ],
        }
    }

    /// Maps FFprobe's `color_space` and `color_range` names onto a matrix.
    pub(crate) fn from_ffprobe(color_space: Option<&str>, color_range: Option<&str>) -> Self {
        let (kr, kb) = match color_space {
            Some("smpte170m" | "bt470bg" | "bt601") => (0.299, 0.114),
            Some("bt2020nc" | "bt2020c" | "bt2020") => (0.2627, 0.0593),
            _ => (0.2126, 0.0722),
        };
        let limited = !matches!(color_range, Some("pc" | "full" | "jpeg"));
        Self::new(kr, kb, limited)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Transform {
    rows: [[f32; 4]; 3],
    offset: [f32; 4],
}

impl From<YuvColor> for Transform {
    fn from(color: YuvColor) -> Self {
        Self {
            rows: std::array::from_fn(|index| {
                let row = color.rows[index];
                [row[0], row[1], row[2], 0.]
            }),
            offset: [color.offset[0], color.offset[1], color.offset[2], 0.],
        }
    }
}

/// One decoded I420 frame uploaded as three single-channel planes.
///
/// The views keep the textures alive; only sampling is needed here.
pub(crate) struct VideoSurface {
    luma: wgpu::TextureView,
    chroma_u: wgpu::TextureView,
    chroma_v: wgpu::TextureView,
}

/// Converts `VideoSurface` planes into sRGB images.
pub(crate) struct VideoProcessor {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

impl VideoProcessor {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("video planes"),
            entries: &[
                plane_entry(0),
                plane_entry(1),
                plane_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("video conversion layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("video conversion"),
            source: wgpu::ShaderSource::Wgsl(include_str!("video.wgsl").into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("video conversion"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: FRAME_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("video plane sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipeline,
            layout,
            sampler,
        }
    }

    fn draw(&self, gpu: &Gpu, surface: &VideoSurface, color: YuvColor, target: &wgpu::TextureView) {
        let transform = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("video colour transform"),
                contents: bytemuck::bytes_of(&Transform::from(color)),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let bind = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("video planes"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&surface.luma),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&surface.chroma_u),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&surface.chroma_v),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: transform.as_entire_binding(),
                },
            ],
        });
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("convert video frame"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("convert video frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
    }
}

fn plane_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

impl Gpu {
    /// Uploads one decoded I420 frame.
    pub(crate) fn upload_i420(
        &self,
        width: u32,
        height: u32,
        planes: &[u8],
    ) -> Result<VideoSurface> {
        self.validate_size(width, height)?;
        let expected = i420_len(width, height).context("video dimensions overflow")?;
        if planes.len() != expected {
            bail!("I420 frame requires {expected} bytes, got {}", planes.len());
        }
        let (luma, u, v) = plane_ranges(width, height);
        let chroma_width = width.div_ceil(2);
        let chroma_height = height.div_ceil(2);
        Ok(VideoSurface {
            luma: self.upload_plane(width, height, &planes[luma]),
            chroma_u: self.upload_plane(chroma_width, chroma_height, &planes[u]),
            chroma_v: self.upload_plane(chroma_width, chroma_height, &planes[v]),
        })
    }

    fn upload_plane(&self, width: u32, height: u32, bytes: &[u8]) -> wgpu::TextureView {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("video plane"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        texture.create_view(&wgpu::TextureViewDescriptor::default())
    }

    /// Converts a surface into an sRGB image of `width`x`height`, scaling the
    /// planes when the target differs from the decoded size.
    pub(crate) fn convert_video(
        &self,
        surface: &VideoSurface,
        color: YuvColor,
        width: u32,
        height: u32,
    ) -> Result<Arc<GpuImage>> {
        let image = self.create_image(width, height)?;
        self.video.draw(self, surface, color, &image.view);
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BT.709 limited range samples: neutral grey and the classic pure red.
    #[test]
    fn bt709_limited_maps_known_samples_to_srgb() {
        let color = YuvColor::default();
        let matrix_at = |y: f32, u: f32, v: f32| {
            let sample = [y, u, v];
            std::array::from_fn::<_, 3, _>(|row| {
                let row_values = color.rows[row];
                (0..3).map(|i| row_values[i] * sample[i]).sum::<f32>() + color.offset[row]
            })
        };
        let grey = matrix_at(126. / 255., 128. / 255., 128. / 255.);
        for channel in grey {
            assert!((channel - 0.502).abs() < 0.01, "grey was {grey:?}");
        }
        let red = matrix_at(63. / 255., 102. / 255., 240. / 255.);
        assert!((red[0] - 1.).abs() < 0.01, "red was {red:?}");
        assert!(red[1] < 0.02, "red was {red:?}");
        assert!(red[2] < 0.02, "red was {red:?}");
    }

    #[test]
    fn full_range_and_bt601_change_the_matrix() {
        let limited = YuvColor::from_ffprobe(Some("bt709"), Some("tv"));
        let full = YuvColor::from_ffprobe(Some("bt709"), Some("pc"));
        assert_ne!(limited.rows[0][0], full.rows[0][0]);
        assert_eq!(full.rows[0][0], 1.);
        let bt601 = YuvColor::from_ffprobe(Some("smpte170m"), Some("tv"));
        assert_ne!(bt601.rows[0][2], limited.rows[0][2]);
    }

    #[test]
    fn i420_length_covers_odd_dimensions() {
        assert_eq!(i420_len(2, 2), Some(4 + 2));
        // Odd sizes round the chroma planes up, matching FFmpeg's packing.
        assert_eq!(i420_len(3, 3), Some(9 + 2 * 4));
        assert_eq!(i420_len(u32::MAX, u32::MAX), None);
    }

    #[test]
    #[ignore = "requires a GPU adapter, including software renderer"]
    fn converts_planes_scales_and_keeps_orientation() -> Result<()> {
        let gpu = Gpu::headless()?;
        // Neutral chroma with a bright top row and a dark bottom row, so the
        // result shows where row zero of the luma plane lands.
        let planes = vec![126u8, 126, 63, 63, 128, 128];
        let surface = gpu.upload_i420(2, 2, &planes)?;
        let image = gpu.convert_video(&surface, YuvColor::default(), 2, 2)?;
        let frame = super::super::Frame { image };
        let rgba = gpu.read_rgba(&frame)?;
        assert!(rgba[0].abs_diff(128) < 6, "top row was {rgba:?}");
        assert!(rgba[8].abs_diff(55) < 6, "bottom row was {rgba:?}");
        assert!(rgba[0] > rgba[8], "row zero is the top of the image");

        // BT.709 limited red: the chroma planes decide the colour.
        let red_planes = vec![63u8, 102, 240];
        let red = gpu.upload_i420(1, 1, &red_planes)?;
        let image = gpu.convert_video(&red, YuvColor::default(), 1, 1)?;
        let pixel = gpu.read_rgba(&super::super::Frame { image })?;
        assert!(
            pixel[0] > 240 && pixel[1] < 20 && pixel[2] < 20,
            "red sample was {pixel:?}"
        );

        // A smaller target still fills the whole image: the pass scales.
        let image = gpu.convert_video(&surface, YuvColor::default(), 1, 1)?;
        assert_eq!((image.width, image.height), (1, 1));
        Ok(())
    }
}
