//! HIServices cannot round-trip a native or linked wallpaper. Preserve the
//! original store before the first write and undo only our own selections.
use super::extension;
use anyhow::{Context, Result, bail, ensure};
use core_foundation::url::CFURL;
use image::{ImageFormat, RgbaImage};
use plist::{Dictionary, Value};
use std::{
    fs::{self, File},
    io::{Cursor, Write},
    os::unix::{fs::DirBuilderExt, io::AsRawFd},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};
use tempfile::{Builder, NamedTempFile};

pub(super) struct Store {
    index: PathBuf,
    state: PathBuf,
    lock: File,
}

impl Store {
    pub(super) fn open(support: &Path) -> Result<Self> {
        let state = support.join("rxwpe/desktop-picture");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state)?;
        let lock = File::open(&state)?;
        // SAFETY: The directory descriptor stays open until restoration has
        // finished. WallpaperAgent's global defaults are shared by all displays.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("cannot lock desktop picture state");
        }
        Ok(Self {
            index: support.join("com.apple.wallpaper/Store/Index.plist"),
            state,
            lock,
        })
    }

    pub(super) fn recover(&self, reload: fn() -> Result<()>) -> Result<()> {
        for entry in fs::read_dir(&self.state)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && entry
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b"session-")
                && entry.path().join("original.plist").try_exists()?
            {
                // A previous process may have been killed during an asynchronous write.
                thread::sleep(Duration::from_secs(1));
                self.restore(&entry.path(), reload)?;
            }
        }
        Ok(())
    }

    pub(super) fn with_poster(
        &self,
        image: RgbaImage,
        reload: fn() -> Result<()>,
        play: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        let folder = Builder::new().prefix("session-").tempdir_in(&self.state)?;
        let poster = folder.path().join("poster.png");
        image.save_with_format(&poster, ImageFormat::Png)?;
        drop(image);
        File::open(&poster)?.sync_all()?;
        let original = fs::read(&self.index).context("read WallpaperAgent store")?;
        parse_store(&original)?;
        let mut backup = NamedTempFile::new_in(folder.path())?;
        backup.write_all(&original)?;
        backup.as_file().sync_all()?;
        backup.persist(folder.path().join("original.plist"))?;
        File::open(folder.path())?.sync_all()?;
        self.lock.sync_all()?;
        ensure!(
            fs::read(&self.index)? == original,
            "desktop picture changed during backup"
        );

        // From here on even a panic must leave enough information for recovery.
        let session = folder.keep();
        let result = play(&poster);
        self.restore(&session, reload)
            .with_context(|| format!("restore desktop pictures from {}", session.display()))?;
        result
    }

    pub(super) fn wait_for_poster(&self, poster: &Path) -> Result<()> {
        let url = file_url(poster)?;
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(100));
            let current = fs::read(&self.index)?;
            if references(&parse_store(&current)?, &url) {
                thread::sleep(Duration::from_millis(300));
                if fs::read(&self.index)? == current {
                    return Ok(());
                }
            }
        }
        bail!("WallpaperAgent did not persist the desktop picture")
    }

    pub(super) fn activate(&self, poster: &Path) -> Result<()> {
        let current = fs::read(&self.index)?;
        let url = file_url(poster)?;
        let mut root = parse_store(&current)?;
        ensure!(promote(&mut root, &url), "no owned pictures to activate");
        let mut file = NamedTempFile::new_in(self.index.parent().unwrap())?;
        file.as_file()
            .set_permissions(fs::metadata(&self.index)?.permissions())?;
        Value::Dictionary(root).to_writer_binary(&mut file)?;
        file.as_file().sync_all()?;
        ensure!(
            fs::read(&self.index)? == current,
            "wallpaper changed during activation"
        );
        file.persist(&self.index)?;
        reload_agent()
    }

    fn restore(&self, session: &Path, reload: fn() -> Result<()>) -> Result<()> {
        let original = fs::read(session.join("original.plist"))?;
        let url = file_url(&session.join("poster.png"))?;
        let pending = session.join("reload");
        for _ in 0..3 {
            let current = fs::read(&self.index)?;
            if let Some(restored) = restore_bytes(&original, &current, &url)? {
                let mut file = NamedTempFile::new_in(self.index.parent().unwrap())?;
                file.as_file()
                    .set_permissions(fs::metadata(&self.index)?.permissions())?;
                file.write_all(&restored)?;
                file.as_file().sync_all()?;
                File::create(&pending)?.sync_all()?;
                if fs::read(&self.index)? != current {
                    fs::remove_file(&pending)?;
                    continue;
                }
                file.persist(&self.index)?;
            }
            if pending.try_exists()? {
                reload()?;
                fs::remove_file(&pending)?;
            }
            let verified = fs::read(&self.index)?;
            if !references(&parse_store(&verified)?, &url) {
                extension::remove(session)?;
                let poster = session.join("poster.png");
                if poster.try_exists()? {
                    fs::remove_file(poster)?;
                }
                fs::remove_file(session.join("original.plist"))?;
                fs::remove_dir(session)?;
                return Ok(());
            }
        }
        bail!(
            "desktop pictures still in use, retaining {}",
            session.display()
        )
    }
}

pub(super) fn reload_agent() -> Result<()> {
    // Limit the restart to this user's launchd job. No Dock or Finder restart.
    let uid = unsafe { libc::getuid() };
    let status = Command::new("/bin/launchctl")
        .args([
            "kill",
            "SIGTERM",
            &format!("gui/{uid}/com.apple.wallpaper.agent"),
        ])
        .status()?;
    ensure!(
        status.success(),
        "could not reload WallpaperAgent: {status}"
    );
    thread::sleep(Duration::from_secs(2));
    Ok(())
}

fn file_url(path: &Path) -> Result<String> {
    Ok(CFURL::from_path(path, false)
        .context("invalid desktop picture URL")?
        .get_string()
        .to_string())
}

// The outer plist can be XML or binary. Also check opaque configuration
// blobs for the unique session name before deleting a potentially live file.
fn references(root: &Dictionary, url: &str) -> bool {
    fn mentions(value: &Value, name: &str) -> bool {
        match value {
            Value::Dictionary(d) => d.values().any(|v| mentions(v, name)),
            Value::Array(a) => a.iter().any(|v| mentions(v, name)),
            Value::String(s) => s.contains(name),
            Value::Data(bytes) => bytes
                .windows(name.len())
                .any(|part| part == name.as_bytes()),
            _ => false,
        }
    }
    let name = url
        .rsplit('/')
        .nth(1)
        .filter(|s| s.starts_with("session-"))
        .unwrap_or(url);
    root.values().any(|v| mentions(v, name))
}

fn parse_store(bytes: &[u8]) -> Result<Dictionary> {
    let Value::Dictionary(root) = Value::from_reader(Cursor::new(bytes))? else {
        bail!("invalid wallpaper store");
    };
    for key in ["Spaces", "Displays", "SystemDefault"] {
        ensure!(
            root.get(key).is_some_and(|v| v.as_dictionary().is_some()),
            "unsupported wallpaper store: missing {key}"
        );
    }
    ensure!(
        matches!(
            field(&root["SystemDefault"], "Type").and_then(Value::as_string),
            Some("linked" | "desktop" | "individual" | "idle")
        ),
        "unsupported wallpaper store selection"
    );
    Ok(root)
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_dictionary()?.get(key)
}

fn owns_choice(content: &Dictionary, url: &str) -> bool {
    let Some(choices) = content.get("Choices").and_then(Value::as_array) else {
        return false;
    };
    let [choice] = choices.as_slice() else {
        return false;
    };
    let provider = field(choice, "Provider").and_then(Value::as_string);
    let Some(data) = field(choice, "Configuration").and_then(Value::as_data) else {
        return false;
    };
    match provider {
        Some(extension::PROVIDER) => return data == url.as_bytes(),
        Some("com.apple.wallpaper.choice.image") => {}
        _ => return false,
    }
    let Ok(config) = Value::from_reader(Cursor::new(data)) else {
        return false;
    };
    field(&config, "url")
        .and_then(|v| field(v, "relative"))
        .and_then(Value::as_string)
        == Some(url)
}

// HIServices has materialized the target display and Spaces for us. Replace
// only this session's poster, retaining the per-display and idle selections.
fn promote(node: &mut Dictionary, url: &str) -> bool {
    if let Some(content) = node
        .get_mut("Desktop")
        .and_then(Value::as_dictionary_mut)
        .and_then(|desktop| desktop.get_mut("Content"))
        .and_then(Value::as_dictionary_mut)
        && owns_choice(content, url)
    {
        let choice = Dictionary::from_iter([
            ("Provider", Value::from(extension::PROVIDER)),
            ("Configuration", Value::Data(url.as_bytes().to_vec())),
            ("Files", Value::Array(Vec::new())),
        ]);
        content.insert("Choices".into(), Value::Array(vec![choice.into()]));
        return true;
    }
    if node.contains_key("Type") {
        return false;
    }
    let mut changed = false;
    for child in node.values_mut().filter_map(Value::as_dictionary_mut) {
        changed |= promote(child, url);
    }
    changed
}

fn idle(node: &Dictionary) -> Option<&Value> {
    node.get("Idle")
        .or_else(|| node.get("Linked"))
        .and_then(|v| field(v, "Content"))
}

// Visit only the store's selection hierarchy. A newly materialized Space may
// contain an inherited copy of the old idle choice, or a new user choice.
fn undo(
    node: &mut Dictionary,
    old: Option<&Dictionary>,
    inherited: Option<&Value>,
    url: &str,
) -> bool {
    if node
        .get("Desktop")
        .and_then(|desktop| field(desktop, "Content"))
        .and_then(Value::as_dictionary)
        .is_some_and(|content| owns_choice(content, url))
    {
        let previous = old.and_then(idle).or(inherited);
        if idle(node) == previous || !node.contains_key("Idle") {
            *node = old.cloned().unwrap_or_default();
        } else {
            // Preserve a separate screen saver chosen during playback.
            node.remove("Desktop");
            let desktop = old.and_then(|d| d.get("Desktop").or_else(|| d.get("Linked")));
            if let Some(desktop) = desktop {
                node.insert("Desktop".into(), desktop.clone());
                node.insert("Type".into(), "individual".into());
            } else {
                node.insert("Type".into(), "idle".into());
            }
        }
        return true;
    }
    if node.contains_key("Type") {
        return false;
    }
    let mut changed = false;
    node.retain(|key, value| {
        let Some(child) = value.as_dictionary_mut() else {
            return true;
        };
        let before = old.and_then(|d| d.get(key)).and_then(Value::as_dictionary);
        let removed = undo(child, before, inherited, url);
        changed |= removed;
        if removed
            && before.is_none()
            && child
                .get("Displays")
                .and_then(Value::as_dictionary)
                .is_some_and(Dictionary::is_empty)
        {
            child.remove("Displays");
        }
        !removed || before.is_some() || !child.is_empty()
    });
    changed
}

fn restore_bytes(original: &[u8], current: &[u8], url: &str) -> Result<Option<Vec<u8>>> {
    let before = parse_store(original)?;
    let mut root = parse_store(current)?;
    let inherited = before
        .get("AllSpacesAndDisplays")
        .and_then(Value::as_dictionary)
        .and_then(idle)
        .or_else(|| before["SystemDefault"].as_dictionary().and_then(idle));
    if !undo(&mut root, Some(&before), inherited, url) {
        ensure!(
            !references(&root, url),
            "unrecognized desktop picture reference"
        );
        return Ok(None);
    }
    // Setting a per-Space picture splits a shared linked selection into
    // individual desktops and a global idle-only choice.
    let global = "AllSpacesAndDisplays";
    if let Some(now) = root.get(global).and_then(Value::as_dictionary)
        && now.get("Type").and_then(Value::as_string) == Some("idle")
        && let Some(old) = before.get(global).and_then(Value::as_dictionary)
        && idle(now) == idle(old)
        && root.get("Spaces") == before.get("Spaces")
        && root.get("Displays") == before.get("Displays")
        && root.get("SystemDefault") == before.get("SystemDefault")
    {
        root.insert(global.into(), before[global].clone());
    }
    if root == before {
        return Ok(Some(original.to_vec()));
    }
    ensure!(
        !references(&root, url),
        "unrecognized desktop picture reference"
    );
    let mut merged = Vec::new();
    Value::Dictionary(root).to_writer_binary(&mut merged)?;
    Ok(Some(merged))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict<const N: usize>(pairs: [(&str, Value); N]) -> Value {
        Value::Dictionary(pairs.into_iter().collect())
    }

    fn binary(value: &Value) -> Vec<u8> {
        let mut bytes = vec![];
        value.to_writer_binary(&mut bytes).unwrap();
        bytes
    }

    fn selection(provider: &str, url: &str) -> Value {
        let configuration = binary(&dict([("url", dict([("relative", url.into())]))]));
        let choice = dict([
            ("Provider", provider.into()),
            ("Configuration", Value::Data(configuration)),
        ]);
        dict([("Content", dict([("Choices", Value::Array(vec![choice]))]))])
    }

    fn native() -> Value {
        selection("com.apple.wallpaper.choice.sequoia", "")
    }

    fn desktop(url: &str, idle: Value) -> Value {
        dict([
            ("Type", "individual".into()),
            ("Idle", idle),
            (
                "Desktop",
                selection("com.apple.wallpaper.choice.image", url),
            ),
        ])
    }

    fn original() -> Vec<u8> {
        let linked = dict([("Type", "linked".into()), ("Linked", native())]);
        binary(&dict([
            ("SystemDefault", linked.clone()),
            ("AllSpacesAndDisplays", linked),
            ("Displays", dict([])),
            ("Spaces", dict([])),
        ]))
    }

    fn applied(url: &str, second: Value) -> Vec<u8> {
        let picture = desktop(url, native());
        let displays = dict([("screen", picture.clone())]);
        binary(&dict([
            ("SystemDefault", picture.clone()),
            (
                "AllSpacesAndDisplays",
                dict([("Type", "idle".into()), ("Idle", native())]),
            ),
            ("Displays", displays.clone()),
            (
                "Spaces",
                dict([
                    ("", dict([("Default", picture), ("Displays", displays)])),
                    ("other", dict([("Default", second)])),
                ]),
            ),
        ]))
    }

    #[test]
    fn restores_linked_wallpaper_and_removes_inherited_overrides() -> Result<()> {
        let url = "file:///Application%20Support/test/poster.png";
        let current = applied(url, desktop(url, native()));
        assert_eq!(restore_bytes(&original(), &current, url)?, Some(original()));
        Ok(())
    }

    #[test]
    fn native_activation_and_crash_recovery_respect_session_ownership() -> Result<()> {
        let (_dir, store) = setup()?;
        let folder = store.state.join("session-native");
        fs::create_dir(&folder)?;
        fs::write(folder.join("original.plist"), original())?;
        let url = file_url(&folder.join("poster.png"))?;
        let mut root = parse_store(&applied(&url, desktop(&url, native())))?;
        assert!(promote(&mut root, &url));
        let current = binary(&Value::Dictionary(root));
        assert_eq!(
            restore_bytes(&original(), &current, "file:///session-other/poster.png")?,
            None
        );
        fs::write(&store.index, current)?;
        store.recover(|| Ok(()))?;
        assert_eq!(fs::read(&store.index)?, original());
        assert!(!folder.exists());
        Ok(())
    }

    #[test]
    fn native_activation_preserves_an_unrelated_space_and_new_idle_choice() -> Result<()> {
        let url = "file:///session-owner/poster.png";
        let user = desktop("file:///user.png", native());
        let mut root = parse_store(&applied(url, user.clone()))?;
        assert!(promote(&mut root, url));
        let default = root
            .get_mut("SystemDefault")
            .unwrap()
            .as_dictionary_mut()
            .unwrap();
        let saver = selection("another.provider", "");
        default.insert("Idle".into(), saver.clone());
        let current = binary(&Value::Dictionary(root));
        let restored = parse_store(&restore_bytes(&original(), &current, url)?.unwrap())?;
        assert_eq!(field(&restored["SystemDefault"], "Idle"), Some(&saver));
        assert_eq!(
            field(field(&restored["Spaces"], "other").unwrap(), "Default"),
            Some(&user)
        );
        Ok(())
    }

    #[test]
    fn keeps_new_desktop_and_screen_saver_choices() -> Result<()> {
        let url = "file:///poster.png";
        let user = desktop("file:///user.png", native());
        let result = restore_bytes(&original(), &applied(url, user.clone()), url)?.unwrap();
        let root = parse_store(&result)?;
        let spaces = root["Spaces"].as_dictionary().unwrap();
        assert_eq!(spaces.len(), 1);
        assert_eq!(field(&spaces["other"], "Default"), Some(&user));

        let saver = selection("another.provider", "");
        let current = applied(url, desktop(url, saver.clone()));
        let root = parse_store(&restore_bytes(&original(), &current, url)?.unwrap())?;
        let other = field(&root["Spaces"], "other").unwrap();
        let node = field(other, "Default").unwrap();
        assert_eq!(field(node, "Idle"), Some(&saver));
        assert!(field(node, "Desktop").is_none());
        Ok(())
    }

    #[test]
    fn unrelated_pictures_are_never_rolled_back() -> Result<()> {
        let previous = applied("file:///old", desktop("file:///other", native()));
        let current = applied("file:///new", desktop("file:///new", native()));
        assert_eq!(restore_bytes(&previous, &current, "file:///absent")?, None);
        assert_eq!(
            restore_bytes(&previous, &current, "file:///new")?,
            Some(previous.clone())
        );
        assert!(restore_bytes(&previous, b"broken", "file:///new").is_err());
        Ok(())
    }

    fn setup() -> Result<(tempfile::TempDir, Store)> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        fs::create_dir_all(store.index.parent().unwrap())?;
        fs::write(&store.index, original())?;
        Ok((dir, store))
    }

    #[test]
    fn backs_up_before_writing_and_rolls_back_partial_failure() -> Result<()> {
        let (dir, store) = setup()?;
        assert!(Store::open(dir.path()).is_err());
        let result = store.with_poster(
            RgbaImage::new(1, 1),
            || Ok(()),
            |path| {
                assert_eq!(fs::read(path.with_file_name("original.plist"))?, original());
                let url = file_url(path)?;
                fs::write(&store.index, applied(&url, desktop(&url, native())))?;
                bail!("partial failure")
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "partial failure");
        assert_eq!(fs::read(&store.index)?, original());
        assert_eq!(fs::read_dir(&store.state)?.count(), 0);
        Ok(())
    }

    #[test]
    fn recovers_a_crashed_session_and_retries_failed_reload() -> Result<()> {
        let (_dir, store) = setup()?;
        let folder = store.state.join("session-crash");
        fs::create_dir(&folder)?;
        fs::write(folder.join("original.plist"), original())?;
        let poster = folder.join("poster.png");
        fs::write(&poster, [])?;
        let url = file_url(&poster)?;
        fs::write(&store.index, applied(&url, desktop(&url, native())))?;
        assert!(
            store
                .restore(&folder, || bail!("agent unavailable"))
                .is_err()
        );
        assert!(poster.exists() && folder.join("original.plist").exists());
        store.recover(|| Ok(()))?;
        assert_eq!(fs::read(&store.index)?, original());
        assert!(!folder.exists());
        Ok(())
    }

    #[test]
    fn retains_backup_if_an_unrecognized_choice_still_uses_the_poster() -> Result<()> {
        let (_dir, store) = setup()?;
        let result = store.with_poster(
            RgbaImage::new(1, 1),
            || unreachable!(),
            |path| {
                let url = file_url(path)?;
                let mut store_data = parse_store(&original())?;
                store_data.insert("OtherChoice".into(), selection("other.provider", &url));
                Value::Dictionary(store_data).to_file_xml(&store.index)?;
                Ok(())
            },
        );
        assert!(result.is_err());
        let session = fs::read_dir(&store.state)?.next().unwrap()?.path();
        assert!(session.join("poster.png").is_file());
        assert_eq!(fs::read(session.join("original.plist"))?, original());
        Ok(())
    }

    #[test]
    fn unsupported_store_prevents_writes() -> Result<()> {
        let (_dir, store) = setup()?;
        fs::write(&store.index, binary(&dict([])))?;
        assert!(
            store
                .with_poster(RgbaImage::new(1, 1), || unreachable!(), |_| unreachable!())
                .is_err()
        );
        assert_eq!(fs::read_dir(&store.state)?.count(), 0);
        Ok(())
    }
}
