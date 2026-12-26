//! Manage WallpaperAgent ownership and rollback off the AppKit thread.
mod api;
mod extension;
mod store;

use super::spaces::Desktop;
use crate::{display::Presenter, render::Frame};
use anyhow::{Context, Result, ensure};
use image::RgbaImage;
use std::{
    collections::HashSet,
    sync::mpsc::{self, Sender},
    thread::{self, JoinHandle},
};

#[derive(Default)]
pub(super) struct Pictures {
    desktops: Vec<String>,
    worker: Option<(Sender<Vec<String>>, JoinHandle<()>)>,
}

impl Pictures {
    pub(super) fn update(&mut self, desktops: &[Desktop]) -> Result<()> {
        let ids = desktops
            .iter()
            .map(|d| d.uuid.clone())
            .collect::<Option<Vec<_>>>()
            .context("missing desktop UUID")?;
        ensure!(
            ids.iter().collect::<HashSet<_>>().len() == ids.len(),
            "duplicate desktop UUID"
        );
        if self.desktops != ids {
            self.desktops = ids;
            if let Some((sender, _)) = &self.worker {
                sender
                    .send(self.desktops.clone())
                    .context("picture worker stopped")?;
            }
        }
        Ok(())
    }

    pub(super) fn failed(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|(_, job)| job.is_finished())
    }

    pub(super) fn start(
        &mut self,
        display: u32,
        context: Option<u32>,
        presenter: &Presenter<'_>,
        frame: &Frame,
    ) -> Result<()> {
        if self.worker.is_some() {
            return Ok(());
        }
        let (width, height) = presenter.size();
        let scaled = presenter.gpu.render_layers(
            width,
            height,
            [0., 0., 0., 1.],
            &[presenter.output_layer(frame)],
        )?;
        let mut pixels = presenter.gpu.read_rgba(&scaled)?;
        // The desktop surface is opaque even for scenes with partial alpha.
        for alpha in pixels.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
        let image = RgbaImage::from_raw(width, height, pixels).context("invalid frame size")?;
        let (sender, receiver) = mpsc::channel();
        sender.send(self.desktops.clone())?;
        let worker = thread::Builder::new()
            .name("desktop-picture".into())
            .spawn(move || {
                if let Err(error) =
                    objc2::rc::autoreleasepool(|_| synchronize(display, context, image, receiver))
                {
                    eprintln!("Cannot synchronize macOS desktop pictures: {error:#}");
                }
            })?;
        self.worker = Some((sender, worker));
        Ok(())
    }
}

impl Drop for Pictures {
    fn drop(&mut self) {
        if let Some((sender, worker)) = self.worker.take() {
            drop(sender);
            if worker.join().is_err() {
                eprintln!("Desktop picture worker panicked. Recovery will retry on next launch.");
            }
        }
    }
}

fn synchronize(
    display: u32,
    context: Option<u32>,
    image: RgbaImage,
    updates: mpsc::Receiver<Vec<String>>,
) -> Result<()> {
    let support = std::env::home_dir()
        .context("missing home directory")?
        .join("Library/Application Support");
    let store = store::Store::open(&support)?;
    store.recover(store::reload_agent)?;
    let api = api::DesktopPictures::load(display)?;
    let mut seen = HashSet::new();
    store.with_poster(image, store::reload_agent, |poster| {
        let extension = context
            .map(|id| extension::Extension::start(poster, id))
            .transpose()?;
        for desktops in updates {
            // Never reassert a picture the user changed while rxwpe was running.
            let added: Vec<_> = desktops
                .into_iter()
                .filter(|id| seen.insert(id.clone()))
                .collect();
            if !added.is_empty() {
                objc2::rc::autoreleasepool(|_| api.apply(&added, poster))?;
                store.wait_for_poster(poster)?;
                if let Some(extension) = &extension {
                    store.activate(poster)?;
                    extension.wait()?;
                }
            }
        }
        Ok(())
    })
}
