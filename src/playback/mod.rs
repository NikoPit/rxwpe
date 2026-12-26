//! Wallpaper selection and playback on the display's GPU.

use std::time::Duration;

use crate::project::{Project, WallpaperType};
use crate::render::{Frame, Gpu};
use anyhow::{Result, bail};

mod audio;
mod decoder;
mod file;
mod particles;
mod scene;
mod video;

use scene::ScenePlayer;
use video::VideoPlayer;

/// Playback time excluding periods when the host paused the preview.
#[derive(Default)]
struct PlaybackClock {
    paused_at: Option<Duration>,
    paused_duration: Duration,
}

impl PlaybackClock {
    fn time(&self, elapsed: Duration) -> Duration {
        self.paused_at
            .unwrap_or(elapsed)
            .saturating_sub(self.paused_duration)
    }

    fn pause(&mut self, elapsed: Duration) {
        self.paused_at.get_or_insert(elapsed);
    }

    fn resume(&mut self, elapsed: Duration) {
        if let Some(paused_at) = self.paused_at.take() {
            self.paused_duration += elapsed.saturating_sub(paused_at);
        }
    }
}

enum Kind {
    Scene(ScenePlayer),
    Video(VideoPlayer),
}

pub(crate) struct Player {
    kind: Kind,
    clock: PlaybackClock,
}

impl Player {
    /// `max_fps` is the rate the host presents at, which caps video decoding.
    /// `audio` plays scene sounds; video wallpapers have no audio support yet.
    pub(crate) fn open(
        project: &Project,
        gpu: &Gpu,
        allow_partial: bool,
        max_fps: f64,
        audio: bool,
    ) -> Result<Self> {
        let kind = match project.metadata.kind {
            WallpaperType::Scene => {
                let player = ScenePlayer::open(project, gpu, allow_partial, max_fps, audio)?;
                for warning in player.warnings() {
                    eprintln!("warning: {warning}");
                }
                Kind::Scene(player)
            }
            WallpaperType::Video => {
                if audio {
                    eprintln!("Video audio is not implemented yet; playback is muted.");
                }
                Kind::Video(VideoPlayer::open(project.entry_path()?, max_fps)?)
            }
            WallpaperType::Web => bail!(
                "web wallpaper playback is not implemented yet: {}",
                project.metadata.file
            ),
        };
        Ok(Self {
            kind,
            clock: PlaybackClock::default(),
        })
    }

    /// `elapsed` is time since playback started, measured by the host. `size` is
    /// the output size, which video frames are converted for.
    pub(crate) fn render(
        &mut self,
        gpu: &Gpu,
        elapsed: Duration,
        size: (u32, u32),
    ) -> Result<Frame> {
        let time = self.clock.time(elapsed);
        match &mut self.kind {
            Kind::Scene(player) => player.render(gpu, time),
            Kind::Video(player) => player.render(gpu, time, size),
        }
    }

    /// Freezes playback at `elapsed`. Repeated calls are ignored.
    pub(crate) fn pause(&mut self, elapsed: Duration) {
        self.clock.pause(elapsed);
    }

    /// Resumes playback, excluding the time spent paused.
    pub(crate) fn resume(&mut self, elapsed: Duration) {
        self.clock.resume(elapsed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_freezes_until_resume_and_excludes_paused_time() {
        let mut clock = PlaybackClock::default();
        assert_eq!(clock.time(Duration::from_secs(2)), Duration::from_secs(2));
        clock.pause(Duration::from_secs(2));
        clock.pause(Duration::from_secs(5));
        assert_eq!(clock.time(Duration::from_secs(8)), Duration::from_secs(2));
        clock.resume(Duration::from_secs(8));
        assert_eq!(clock.time(Duration::from_secs(8)), Duration::from_secs(2));
        assert_eq!(clock.time(Duration::from_secs(9)), Duration::from_secs(3));
    }

    #[test]
    fn clock_accumulates_multiple_pauses_and_ignores_duplicate_resume() {
        let mut clock = PlaybackClock::default();
        clock.resume(Duration::from_secs(1));
        clock.pause(Duration::from_secs(2));
        clock.resume(Duration::from_secs(5));
        clock.resume(Duration::from_secs(6));
        clock.pause(Duration::from_secs(7));
        clock.resume(Duration::from_secs(11));
        assert_eq!(clock.time(Duration::from_secs(12)), Duration::from_secs(5));
    }

    #[test]
    fn clock_saturates_when_host_time_moves_backwards() {
        let mut clock = PlaybackClock::default();
        clock.pause(Duration::from_secs(5));
        clock.resume(Duration::from_secs(2));
        assert_eq!(clock.time(Duration::from_secs(3)), Duration::from_secs(3));
        clock.pause(Duration::from_secs(5));
        clock.resume(Duration::from_secs(10));
        assert_eq!(clock.time(Duration::from_secs(1)), Duration::ZERO);
    }
}
