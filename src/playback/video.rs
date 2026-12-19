//! A video-type wallpaper player. Decode is shared through `super::decoder`;
//! completed frames are converted to the compositor's image format on the GPU.

use std::{path::Path, time::Duration};

use super::decoder::VideoDecoder;
use crate::render::{Frame, Gpu};
use anyhow::Result;

pub(crate) struct VideoPlayer {
    decoder: VideoDecoder,
    uploaded: Option<Uploaded>,
}

/// The last converted frame, reused while neither the frame nor the output size
/// changes.
struct Uploaded {
    timestamp: Duration,
    size: (u32, u32),
    frame: Frame,
}

impl VideoPlayer {
    /// `max_fps` caps decoding at the rate the host presents at.
    pub(crate) fn open(path: impl AsRef<Path>, max_fps: f64) -> Result<Self> {
        Ok(Self {
            decoder: VideoDecoder::open(path, max_fps)?,
            uploaded: None,
        })
    }

    /// `time` is playback time with paused periods already removed. `size` is
    /// the output size to convert into, which the GPU pass also downscales to.
    pub(crate) fn render(&mut self, gpu: &Gpu, time: Duration, size: (u32, u32)) -> Result<Frame> {
        let decoded = self.decoder.frame_at(time)?;
        let color = self.decoder.info().color;
        let size = (size.0.max(1), size.1.max(1));
        if let Some(uploaded) = &self.uploaded
            && uploaded.timestamp == decoded.timestamp
            && uploaded.size == size
        {
            return Ok(uploaded.frame.clone());
        }
        let surface = gpu.upload_i420(decoded.width, decoded.height, &decoded.planes)?;
        let image = gpu.convert_video(&surface, color, size.0, size.1)?;
        let frame = Frame { image };
        self.uploaded = Some(Uploaded {
            timestamp: decoded.timestamp,
            size,
            frame: frame.clone(),
        });
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::super::file::MediaFile;
    use super::*;
    use anyhow::{Context, ensure};
    use std::{process::Command, sync::Arc};

    #[test]
    #[ignore = "requires FFmpeg and a GPU adapter, including software renderer"]
    fn reuses_uploads_and_converts_at_the_output_size() -> Result<()> {
        let output = Command::new("ffmpeg")
            .args([
                "-nostdin", "-v", "error", "-f", "lavfi", "-i",
                "color=c=red:s=8x8:r=4:d=0.5[r];color=c=blue:s=8x8:r=4:d=0.5[b];[r][b]concat=n=2:v=1:a=0",
                "-c:v", "ffv1", "-f", "matroska", "pipe:1",
            ])
            .output()
            .context("generate video fixture with FFmpeg")?;
        ensure!(
            output.status.success(),
            "FFmpeg fixture generation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let file = MediaFile::from_bytes(&output.stdout)?;
        let gpu = Gpu::headless()?;
        let mut player = VideoPlayer::open(file.path(), 4.)?;
        assert_eq!(
            (player.decoder.info().width, player.decoder.info().height),
            (8, 8)
        );

        let first = player.render(&gpu, Duration::ZERO, (8, 8))?;
        let same = player.render(&gpu, Duration::from_millis(100), (8, 8))?;
        assert!(
            Arc::ptr_eq(&first.image, &same.image),
            "same frame re-uploads"
        );
        let red = gpu.read_rgba(&first)?;
        assert!(red[0] > 200 && red[2] < 60, "first frame was {red:?}");

        // The fixture holds red for the first half second, then blue.
        let next = player.render(&gpu, Duration::from_millis(600), (8, 8))?;
        assert!(!Arc::ptr_eq(&first.image, &next.image));
        let blue = gpu.read_rgba(&next)?;
        assert!(blue[2] > 200 && blue[0] < 60, "second frame was {blue:?}");

        // A size change converts the same frame again at the new target size.
        let small = player.render(&gpu, Duration::from_millis(600), (4, 2))?;
        assert!(!Arc::ptr_eq(&next.image, &small.image));
        assert_eq!(
            (small.image.width, small.image.height),
            (4, 2),
            "the conversion pass scales to the output"
        );

        let looped = player.render(&gpu, Duration::from_millis(1100), (8, 8))?;
        let red_again = gpu.read_rgba(&looped)?;
        assert!(
            red_again[0] > 200 && red_again[2] < 60,
            "looped frame was {red_again:?}"
        );
        Ok(())
    }
}
