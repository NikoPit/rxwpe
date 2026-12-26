//! Optional SkyLight support. AppKit can join all Spaces but cannot target one.
//! Resolve every private entry point at runtime and verify each assignment.

use anyhow::{Context, Result, bail, ensure};
use core_foundation::{
    ConcreteCFType,
    array::{CFArray, CFArrayRef},
    base::{CFType, CFTypeRef, TCFType},
    bundle::CFBundle,
    dictionary::CFDictionary,
    number::CFNumber,
    string::CFString,
    uuid::{CFUUID, CFUUIDCreateString, CFUUIDRef},
};
use std::ptr;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> CFUUIDRef;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SpaceId(u64);

#[derive(Debug, PartialEq)]
pub(super) struct Desktop {
    pub id: SpaceId,
    // The primary desktop can have an empty UUID. A missing key is different.
    pub uuid: Option<String>,
}

type MainConnection = unsafe extern "C" fn() -> i32;
type CopyDisplays = unsafe extern "C" fn(i32) -> CFArrayRef;
type MoveWindows = unsafe extern "C" fn(i32, CFArrayRef, u64);
type CopyMembership = unsafe extern "C" fn(i32, i32, CFArrayRef) -> CFArrayRef;

pub(super) struct Spaces {
    _bundle: CFBundle,
    connection: i32,
    display: CFString,
    copy_displays: CopyDisplays,
    move_windows: MoveWindows,
    copy_membership: CopyMembership,
}

impl Spaces {
    pub(super) fn load(display: u32) -> Result<Self> {
        let bundle = CFBundle::bundle_with_identifier("com.apple.SkyLight".into())
            .context("SkyLight is unavailable")?;
        macro_rules! symbol {
            ($name:literal, $signature:ty) => {{
                let address = bundle.function_pointer_for_name($name.into());
                ensure!(!address.is_null(), "missing SkyLight symbol {}", $name);
                // SAFETY: Each name below is paired with its C ABI. Keep the
                // framework retained for the lifetime of the function pointers.
                unsafe { std::mem::transmute::<*const std::ffi::c_void, $signature>(address) }
            }};
        }
        let main = symbol!("SLSMainConnectionID", MainConnection);
        // SAFETY: Called on the AppKit thread after winit initialized the app.
        let connection = unsafe { main() };
        ensure!(connection != 0, "no WindowServer connection");
        Ok(Self {
            connection,
            display: display_uuid(display)?,
            copy_displays: symbol!("SLSCopyManagedDisplaySpaces", CopyDisplays),
            move_windows: symbol!("SLSMoveWindowsToManagedSpace", MoveWindows),
            copy_membership: symbol!("SLSCopySpacesForWindows", CopyMembership),
            _bundle: bundle,
        })
    }

    pub(super) fn desktops(&self) -> Result<Vec<Desktop>> {
        // SAFETY: The Copy function returns an owned CF array or null.
        let displays = unsafe { (self.copy_displays)(self.connection) };
        ensure!(!displays.is_null(), "cannot enumerate displays");
        let displays = unsafe { copied_array(displays) }?;
        desktops_for_display(&displays, &self.display)
    }

    /// Only call for a newly created, still hidden wallpaper window.
    pub(super) fn assign(&self, window: i32, space: SpaceId) -> Result<()> {
        let windows = CFArray::from_CFTypes(&[CFNumber::from(window)]);
        // SAFETY: The array contains our own window number and lives through
        // the call. A successful return alone does not guarantee placement.
        unsafe { (self.move_windows)(self.connection, windows.as_concrete_TypeRef(), space.0) };
        self.verify(window, space)
    }

    pub(super) fn verify(&self, window: i32, space: SpaceId) -> Result<()> {
        const ALL_SPACES: i32 = 7; // Include inactive Spaces in the membership check.
        let windows = CFArray::from_CFTypes(&[CFNumber::from(window)]);
        // SAFETY: As above. Copy returns an owned array of Space numbers.
        let ids = unsafe {
            (self.copy_membership)(self.connection, ALL_SPACES, windows.as_concrete_TypeRef())
        };
        ensure!(!ids.is_null(), "cannot read wallpaper Space membership");
        let ids = unsafe { copied_array(ids) }?;
        ensure!(
            exclusively_on(&ids, space),
            "window {window} was not assigned exclusively to {space:?}"
        );
        Ok(())
    }
}

// SAFETY: The caller must pass a non-null owned CF object from a Copy call.
unsafe fn copied_array(array: CFArrayRef) -> Result<CFArray> {
    unsafe { CFType::wrap_under_create_rule(array.cast()) }
        .downcast_into::<CFArray>()
        .context("SkyLight did not return an array")
}

fn exclusively_on(ids: &CFArray, space: SpaceId) -> bool {
    ids.len() == 1
        && ids
            .get(0)
            .and_then(|id| value::<CFNumber>(*id).ok())
            .and_then(|id| id.to_i64())
            == Some(space.0 as i64)
}

fn display_uuid(display: u32) -> Result<CFString> {
    // SAFETY: Both Create functions return owned objects. Use the default
    // allocator and keep the UUID alive while constructing its string.
    unsafe {
        let uuid = CGDisplayCreateUUIDFromDisplayID(display);
        ensure!(!uuid.is_null(), "no UUID for display {display}");
        let uuid = CFUUID::wrap_under_create_rule(uuid);
        let string = CFUUIDCreateString(ptr::null(), uuid.as_concrete_TypeRef());
        ensure!(!string.is_null(), "cannot format display UUID");
        Ok(CFString::wrap_under_create_rule(string))
    }
}

fn value<T: ConcreteCFType>(ptr: CFTypeRef) -> Result<T> {
    // SAFETY: These elements are borrowed from live SkyLight property lists.
    // Check the concrete type before accessing any private data.
    unsafe { CFType::wrap_under_get_rule(ptr) }
        .downcast::<T>()
        .context("unexpected SkyLight value type")
}

fn field<T: ConcreteCFType>(dict: &CFDictionary, key: &str) -> Result<T> {
    let key = CFString::from(key);
    value(
        *dict
            .find(key.as_CFTypeRef())
            .with_context(|| format!("missing {key}"))?,
    )
}

fn desktops_for_display(displays: &CFArray, uuid: &CFString) -> Result<Vec<Desktop>> {
    for entry in displays {
        let display = value::<CFDictionary>(*entry)?;
        let name = field::<CFString>(&display, "Display Identifier")?;
        // With separate Spaces disabled macOS reports one shared list.
        if &name != uuid && !(displays.len() == 1 && name == "Main") {
            continue;
        }
        let mut ids = Vec::<Desktop>::new();
        for entry in &field::<CFArray>(&display, "Spaces")? {
            let space = value::<CFDictionary>(*entry)?;
            // Only regular user desktops, never full-screen apps or system Spaces.
            if field::<CFNumber>(&space, "type")?
                .to_i32()
                .context("invalid Space type")?
                != 0
            {
                continue;
            }
            let id = field::<CFNumber>(&space, "ManagedSpaceID")?
                .to_i64()
                .filter(|id| *id > 0)
                .context("invalid desktop Space ID")?;
            let id = SpaceId(id as u64);
            ensure!(
                ids.iter().all(|desktop| desktop.id != id),
                "duplicate desktop Space ID"
            );
            ids.push(Desktop {
                id,
                uuid: field::<CFString>(&space, "uuid")
                    .ok()
                    .map(|s| s.to_string()),
            });
        }
        ensure!(!ids.is_empty(), "no desktop Spaces on selected display");
        return Ok(ids);
    }
    bail!("selected display missing from SkyLight")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(name: &str, spaces: &[(i64, i32)]) -> CFDictionary {
        let entries: Vec<_> = spaces
            .iter()
            .map(|&(id, kind)| {
                CFDictionary::from_CFType_pairs(&[
                    (
                        CFString::from("ManagedSpaceID"),
                        CFNumber::from(id).into_CFType(),
                    ),
                    (CFString::from("type"), CFNumber::from(kind).into_CFType()),
                    (
                        CFString::from("uuid"),
                        CFString::from(
                            if id == 8 {
                                String::new()
                            } else {
                                format!("uuid-{id}")
                            }
                            .as_str(),
                        )
                        .into_CFType(),
                    ),
                ])
            })
            .collect();
        CFDictionary::from_CFType_pairs(&[
            (
                CFString::from("Display Identifier"),
                CFString::from(name).into_CFType(),
            ),
            (
                CFString::from("Spaces"),
                CFArray::from_CFTypes(&entries).into_CFType(),
            ),
        ])
        .into_untyped()
    }

    #[test]
    fn selects_regular_spaces_by_display_uuid_and_preserves_managed_ids() {
        let displays = CFArray::from_CFTypes(&[
            display("internal", &[(1, 0)]),
            display("external", &[(27, 0), (12, 4), (19, 2), (5, 0)]),
        ])
        .into_untyped();
        assert_eq!(
            desktops_for_display(&displays, &"external".into()).unwrap(),
            [27, 5].map(|id| Desktop {
                id: SpaceId(id),
                uuid: Some(format!("uuid-{id}"))
            })
        );
        assert!(desktops_for_display(&displays, &"disconnected".into()).is_err());
    }

    #[test]
    fn shared_desktops_work_without_a_display_uuid_match() {
        let displays = CFArray::from_CFTypes(&[display("Main", &[(8, 0)])]).into_untyped();
        assert_eq!(
            desktops_for_display(&displays, &"external".into()).unwrap(),
            [Desktop {
                id: SpaceId(8),
                uuid: Some(String::new())
            }]
        );
    }

    #[test]
    fn unusable_space_lists_trigger_fallback() {
        for spaces in [vec![], vec![(3, 4)], vec![(0, 0)], vec![(7, 0), (7, 0)]] {
            let displays = CFArray::from_CFTypes(&[display("internal", &spaces)]).into_untyped();
            assert!(desktops_for_display(&displays, &"internal".into()).is_err());
        }
        let malformed = CFArray::from_CFTypes(&[CFString::from("invalid")]).into_untyped();
        assert!(desktops_for_display(&malformed, &"internal".into()).is_err());
    }

    #[test]
    fn rejects_missing_wrong_and_sticky_window_assignments() {
        for (members, expected) in [
            (vec![], false),
            (vec![1], false),
            (vec![5, 1], false),
            (vec![5], true),
        ] {
            let numbers: Vec<_> = members.into_iter().map(CFNumber::from).collect();
            let ids = CFArray::from_CFTypes(&numbers).into_untyped();
            assert_eq!(exclusively_on(&ids, SpaceId(5)), expected);
        }
    }
}
