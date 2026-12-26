//! A single remote Core Animation context lives in the player. WallpaperAgent
//! hosts its ID on each Space, even while the app window plane is faded out.
use super::super::{Presenter, ScaleMode};
use crate::render::Gpu;
use anyhow::{Context, Result, ensure};
use objc2::{
    class, msg_send, msg_send_id,
    rc::Retained,
    runtime::{AnyClass, AnyObject},
    sel,
};
use objc2_foundation::{NSPoint, NSRect};
use std::sync::Arc;

pub(super) struct Native {
    pub(super) presenter: Presenter<'static>,
    pub(super) id: u32,
    _context: Retained<AnyObject>,
    layer: Retained<AnyObject>,
}

impl Native {
    pub(super) fn new(mut bounds: NSRect, scale: f64, mode: ScaleMode) -> Result<Self> {
        let class = AnyClass::get("CAContext").context("CAContext unavailable")?;
        ensure!(
            class.class_method(sel!(remoteContext)).is_some()
                && class.instance_method(sel!(contextId)).is_some()
                && class.instance_method(sel!(setLayer:)).is_some(),
            "unsupported CAContext API"
        );
        bounds.origin = NSPoint::default();
        // SAFETY: All layer operations run on the AppKit thread. Check the
        // private selectors first and retain both objects for the surface.
        let (context, layer, id) = unsafe {
            let context: Option<Retained<AnyObject>> = msg_send_id![class, remoteContext];
            let context = context.context("cannot create remote CAContext")?;
            let id: u32 = msg_send![&*context, contextId];
            ensure!(id != 0, "invalid CAContext identifier");
            let layer: Retained<AnyObject> = msg_send_id![class!(CAMetalLayer), new];
            let _: () = msg_send![&*layer, setFrame: bounds];
            let _: () = msg_send![&*layer, setContentsScale: scale];
            let _: () = msg_send![&*context, setLayer: &*layer];
            let _: () = msg_send![class!(CATransaction), flush];
            (context, layer, id)
        };
        let instance = Arc::new(wgpu::Instance::new(&wgpu::InstanceDescriptor::default()));
        // SAFETY: The object is a CAMetalLayer. wgpu retains its own reference
        // and the presenter is dropped before the context and our reference.
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(
                Retained::as_ptr(&layer).cast_mut().cast(),
            ))?
        };
        let gpu = pollster::block_on(Gpu::from_instance(instance, Some(&surface)))?;
        let (width, height) = pixels(bounds, scale);
        let presenter = Presenter::new(gpu, surface, width, height, mode)?;
        Ok(Self {
            presenter,
            id,
            _context: context,
            layer,
        })
    }

    pub(super) fn resize(&mut self, mut bounds: NSRect, scale: f64) {
        let (width, height) = pixels(bounds, scale);
        bounds.origin = NSPoint::default();
        // SAFETY: The layer is retained and updated on the AppKit thread.
        unsafe {
            let _: () = msg_send![class!(CATransaction), begin];
            let _: () = msg_send![class!(CATransaction), setDisableActions: true];
            let _: () = msg_send![&*self.layer, setFrame: bounds];
            let _: () = msg_send![&*self.layer, setContentsScale: scale];
            let _: () = msg_send![class!(CATransaction), commit];
        }
        self.presenter.resize(width, height);
    }
}

fn pixels(bounds: NSRect, scale: f64) -> (u32, u32) {
    (
        (bounds.size.width * scale).round() as u32,
        (bounds.size.height * scale).round() as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::Frame;
    use objc2_foundation::NSSize;
    #[test]
    #[ignore = "requires a macOS Metal device and WindowServer"]
    fn remote_metal_layer_presents_without_a_window() -> Result<()> {
        objc2::rc::autoreleasepool(|_| {
            let rect = NSRect::new(NSPoint::default(), NSSize::new(120., 80.));
            let mut native = Native::new(rect, 2., ScaleMode::Fill)?;
            assert_eq!(native.presenter.size(), (240, 160));
            let image = native.presenter.gpu.upload_rgba(2, 2, &[255; 16])?;
            let frame = Frame { image };
            for _ in 0..6 {
                assert!(native.presenter.present(&frame)?);
            }
            native.resize(rect, 1.);
            assert_eq!(native.presenter.size(), (120, 80));
            assert!(native.presenter.present(&frame)?);
            Ok(())
        })
    }
}
