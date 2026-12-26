//! One signed, sandboxed provider per playback session. Only a context ID and
//! the poster cross the sandbox boundary. No file or network grants are needed.
use anyhow::{Context, Result, bail, ensure};
use plist::{Dictionary, Value};
use std::{
    ffi::CString,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};

pub(super) const PROVIDER: &str = "org.rxwpe.player.wallpaper";
const HOST: &str = "org.rxwpe.player";
const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
const PLUGINKIT: &str = "/usr/bin/pluginkit";
const CODESIGN: &str = "/usr/bin/codesign";
const APP: &str = "Rxwpe.app";
const EXT: &str = "Contents/Extensions/Wallpaper.appex";

unsafe extern "C" {
    fn notify_register_check(name: *const libc::c_char, token: *mut i32) -> u32;
    fn notify_check(token: i32, changed: *mut i32) -> u32;
    fn notify_cancel(token: i32) -> u32;
}

pub(super) struct Extension {
    token: i32,
}

impl Extension {
    pub(super) fn start(poster: &Path, context: u32) -> Result<Self> {
        let session = poster.parent().context("missing wallpaper session")?;
        let name = session
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid session")?;
        let app = build(poster, name, context)?;
        run(Command::new(app.join("Contents/MacOS/Host")).arg("--check"))?;
        let ready = CString::new(format!("org.rxwpe.wallpaper.{name}"))?;
        let mut token = 0;
        // SAFETY: Both pointers live through registration. The token is owned
        // by this worker until Drop, including on partial startup failures.
        ensure!(
            unsafe { notify_register_check(ready.as_ptr(), &mut token) } == 0,
            "cannot listen for wallpaper activation"
        );
        let extension = Self { token };
        extension.acquired()?; // The first check always reports a change.
        let ext = app.join(EXT);
        run(Command::new(LSREGISTER).arg("-f").arg(&app))?;
        run(Command::new(PLUGINKIT).arg("-a").arg(&ext))?;
        for _ in 0..15 {
            if registered(&ext)? {
                return Ok(extension);
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("WallpaperAgent extension was not registered")
    }

    fn acquired(&self) -> Result<bool> {
        let mut changed = 0;
        // SAFETY: The token is registered and the out parameter is writable.
        ensure!(
            unsafe { notify_check(self.token, &mut changed) } == 0,
            "cannot check wallpaper activation"
        );
        Ok(changed != 0)
    }

    pub(super) fn wait(&self) -> Result<()> {
        for _ in 0..30 {
            if self.acquired()? {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("WallpaperAgent did not acquire the live context")
    }
}

impl Drop for Extension {
    fn drop(&mut self) {
        // SAFETY: This token belongs exclusively to this instance.
        unsafe {
            notify_cancel(self.token);
        }
    }
}

fn registered(path: &Path) -> Result<bool> {
    let output = Command::new(PLUGINKIT)
        .args([
            "-m",
            "-A",
            "-D",
            "-v",
            "-p",
            "com.apple.wallpaper",
            "-i",
            PROVIDER,
        ])
        .output()?;
    ensure!(output.status.success(), "cannot query wallpaper extension");
    let output = String::from_utf8(output.stdout)?;
    Ok(output
        .lines()
        .filter_map(|line| line.rsplit_once('\t'))
        .any(|(_, location)| Path::new(location) == path))
}

// Called only after the store no longer references this session, including
// during crash recovery. Never unregister another installation by identifier.
pub(super) fn remove(session: &Path) -> Result<()> {
    let app = session.join(APP);
    if !app.try_exists()? {
        return Ok(());
    }
    let ext = app.join(EXT);
    if app.join("Contents/Info.plist").is_file() {
        if registered(&ext)? {
            run(Command::new(PLUGINKIT).arg("-r").arg(&ext))?;
        }
        let _ = Command::new(LSREGISTER).arg("-u").arg(&app).output();
        ensure!(!registered(&ext)?, "wallpaper extension still registered");
    }
    fs::remove_dir_all(app)?;
    Ok(())
}

fn run(command: &mut Command) -> Result<()> {
    let output = command
        .output()
        .with_context(|| format!("run {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?}: {} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn bundle(dir: &Path, name: &str, id: &str, kind: &str, executable: &[u8]) -> Result<Dictionary> {
    let bin = dir.join("Contents/MacOS");
    fs::create_dir_all(&bin)?;
    let path = bin.join(name);
    fs::write(&path, executable)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok([
        ("CFBundleExecutable", name),
        ("CFBundleName", name),
        ("CFBundleIdentifier", id),
        ("CFBundlePackageType", kind),
        ("CFBundleShortVersionString", env!("CARGO_PKG_VERSION")),
        ("CFBundleVersion", "1"),
        ("LSMinimumSystemVersion", "26.0"),
    ]
    .into_iter()
    .map(|(k, v)| (k, Value::from(v)))
    .collect())
}

fn build(poster: &Path, name: &str, context: u32) -> Result<PathBuf> {
    let app = poster.with_file_name(APP);
    let ext = app.join(EXT);
    let mut host = bundle(
        &app,
        "Host",
        HOST,
        "APPL",
        include_bytes!(concat!(env!("OUT_DIR"), "/Host")),
    )?;
    host.insert("LSBackgroundOnly".into(), true.into());
    let mut info = bundle(
        &ext,
        "Extension",
        PROVIDER,
        "XPC!",
        include_bytes!(concat!(env!("OUT_DIR"), "/Extension")),
    )?;
    let attributes = Dictionary::from_iter([(
        "EXExtensionPointIdentifier",
        Value::from("com.apple.wallpaper"),
    )]);
    info.insert("EXAppExtensionAttributes".into(), attributes.into());
    info.insert("RxwpeSession".into(), name.into());
    info.insert("RxwpeContext".into(), context.into());
    fs::create_dir(ext.join("Contents/Resources"))?;
    fs::hard_link(poster, ext.join("Contents/Resources/poster.png"))?;
    Value::Dictionary(info).to_file_binary(ext.join("Contents/Info.plist"))?;
    Value::Dictionary(host).to_file_binary(app.join("Contents/Info.plist"))?;
    let entitlements = tempfile::NamedTempFile::new()?;
    Value::Dictionary(Dictionary::from_iter([(
        "com.apple.security.app-sandbox",
        Value::Boolean(true),
    )]))
    .to_file_xml(entitlements.path())?;
    run(Command::new(CODESIGN)
        .args(["--force", "--sign", "-", "--entitlements"])
        .arg(entitlements.path())
        .arg(&ext))?;
    run(Command::new(CODESIGN)
        .args(["--force", "--sign", "-"])
        .arg(&app))?;
    run(Command::new(CODESIGN)
        .args(["--verify", "--strict", "--deep"])
        .arg(&app))?;
    Ok(app)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires macOS 26 with WallpaperExtensionKit and codesign"]
    fn native_bundle_decodes_context_and_snapshot_without_registration() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let poster = dir.path().join("poster.png");
        image::RgbaImage::new(32, 16).save(&poster)?;
        let app = build(&poster, "session-test", 42)?;
        run(Command::new(app.join("Contents/MacOS/Host")).arg("--check"))
    }
}
