//! HIServices can address inactive Spaces without switching the user's desktop.
use anyhow::{Context, Result, bail, ensure};
use core_foundation::{
    array::CFArray,
    base::{CFType, TCFType},
    bundle::CFBundle,
    dictionary::{CFDictionary, CFDictionaryRef},
    number::CFNumber,
    string::{CFString, CFStringRef},
    url::CFURL,
};
use objc2_foundation::NSProcessInfo;
use std::{path::Path, thread, time::Duration};

type CopyPicture = unsafe extern "C" fn(u32, i32, CFStringRef) -> CFDictionaryRef;
type SetPicture = unsafe extern "C" fn(u32, CFDictionaryRef, i32, i32, CFStringRef);

pub(super) struct DesktopPictures {
    _bundle: CFBundle,
    display: u32,
    copy: CopyPicture,
    set: SetPicture,
}

impl DesktopPictures {
    pub(super) fn load(display: u32) -> Result<Self> {
        let url = CFURL::from_path("/System/Library/Frameworks/ApplicationServices.framework/Frameworks/HIServices.framework", true)
            .context("invalid HIServices path")?;
        let bundle = CFBundle::new(url).context("HIServices is unavailable")?;
        let copy = bundle.function_pointer_for_name("DesktopPictureCopyDisplayForSpace".into());
        let set = bundle.function_pointer_for_name("DesktopPictureSetDisplayForSpace".into());
        ensure!(
            !copy.is_null() && !set.is_null(),
            "per-Space desktop picture API unavailable"
        );
        // SAFETY: Each private symbol has the corresponding C ABI. Retain the
        // framework for the lifetime of the function pointers.
        unsafe {
            Ok(Self {
                _bundle: bundle,
                display,
                copy: std::mem::transmute::<*const _, CopyPicture>(copy),
                set: std::mem::transmute::<*const _, SetPicture>(set),
            })
        }
    }

    fn picture(&self, id: &CFString) -> Result<CFDictionary> {
        // SAFETY: The Space string lives through the call. Copy returns an
        // owned property list. An empty dictionary is a valid native choice.
        let ptr = unsafe { (self.copy)(self.display, 0, id.as_concrete_TypeRef()) };
        ensure!(!ptr.is_null(), "cannot read desktop picture");
        unsafe { CFType::wrap_under_create_rule(ptr.cast()) }
            .downcast_into()
            .context("unexpected desktop picture data")
    }

    pub(super) fn apply(&self, desktops: &[String], poster: &Path) -> Result<()> {
        let ids: Vec<_> = desktops
            .iter()
            .map(|id| CFString::from(id.as_str()))
            .collect();
        for id in &ids {
            self.picture(id)?;
        }
        let path = poster.to_str().context("invalid desktop picture path")?;
        // Older agents expand an absolute home path into /~. Newer sandboxed
        // agents resolve relative paths inside their own container.
        let path = if NSProcessInfo::processInfo()
            .operatingSystemVersion()
            .majorVersion
            >= 27
        {
            path
        } else {
            path.strip_prefix('/')
                .context("expected absolute picture path")?
        };
        let key = CFString::from("ImageFilePath");
        let options = CFDictionary::from_CFType_pairs(&[
            (key.clone(), CFString::from(path).into_CFType()),
            (
                CFString::from("Placement"),
                CFString::from("FillScreen").into_CFType(),
            ),
            (
                CFString::from("BackgroundColor"),
                CFArray::from_CFTypes(&[0.0; 3].map(CFNumber::from)).into_CFType(),
            ),
        ]);
        for id in &ids {
            // SAFETY: Both CF objects remain alive for the entire call.
            unsafe {
                (self.set)(
                    self.display,
                    options.as_concrete_TypeRef(),
                    0,
                    0,
                    id.as_concrete_TypeRef(),
                )
            };
        }
        // The setter has no status result and writes asynchronously.
        for _ in 0..40 {
            thread::sleep(Duration::from_millis(100));
            if ids.iter().all(|id| {
                let Ok(picture) = self.picture(id) else {
                    return false;
                };
                let Some(ptr) = picture.find(key.as_CFTypeRef()) else {
                    return false;
                };
                // SAFETY: The borrowed value is retained before downcasting.
                unsafe { CFType::wrap_under_get_rule(*ptr) }
                    .downcast::<CFString>()
                    .is_some_and(|s| matches_path(&s.to_string(), poster))
            }) {
                return Ok(());
            }
        }
        bail!("macOS did not confirm every desktop picture")
    }
}

fn matches_path(value: &str, poster: &Path) -> bool {
    if value.starts_with("file:") {
        return CFURL::from_path(poster, false).is_some_and(|url| url.get_string() == value);
    }
    let value = value.strip_prefix('/').unwrap_or(value);
    if let Some(relative) = value.strip_prefix("~/") {
        return std::env::home_dir().is_some_and(|home| home.join(relative) == poster);
    }
    Path::new("/").join(value) == poster
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_path_forms_used_by_different_agents() {
        let path = Path::new("/Users/test/Application Support/poster.png");
        for value in [
            "/Users/test/Application Support/poster.png",
            "Users/test/Application Support/poster.png",
            "file:///Users/test/Application%20Support/poster.png",
        ] {
            assert!(matches_path(value, path));
        }
        let home = std::env::home_dir().unwrap().join("poster.png");
        assert!(matches_path("/~/poster.png", &home));
        assert!(!matches_path("~/other.png", &home));
    }
}
