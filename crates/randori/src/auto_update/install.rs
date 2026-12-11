//! Puts a downloaded release where the running app is, the way each system
//! allows a running program to be replaced:
//!
//! - macOS: the disk image is attached and its `Randori.app` copied over the
//!   running bundle with `rsync`, which writes each file anew and renames it
//!   into place, so the running process keeps the files it has open.
//! - Linux: the new executable is written beside the running one and
//!   renamed over it.
//! - Windows: a running executable cannot be overwritten but can be renamed:
//!   the running one becomes `randori.exe.old` (removed on the next launch)
//!   and the new one takes its name.
//!
//! The system's own tools unpack: `hdiutil`, `tar` (Windows 10 ships a `tar`
//! that reads zip files).

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};

/// A temporary folder for one update, removed when dropped.
pub struct WorkDir(PathBuf);

impl WorkDir {
    pub fn new() -> Result<Self> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "randori-update-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // one an earlier process with this id left
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).with_context(|| format!("creating {}", path.display()))?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The app an update replaces: the `.app` bundle on macOS, the executable
/// elsewhere.
pub fn target(cx: &gpui_kit::App) -> Result<PathBuf> {
    if cfg!(target_os = "macos") {
        let bundle = cx.app_path()?;
        if bundle.extension().is_none_or(|ext| ext != "app") {
            bail!("Randori is not running from an app bundle");
        }
        Ok(bundle)
    } else {
        let exe = std::env::current_exe().context("finding the running executable")?;
        Ok(exe.canonicalize().unwrap_or(exe))
    }
}

/// Whether this user may replace `target`: write in its folder (and, for a
/// bundle, inside it).
pub fn can_replace(target: &Path) -> bool {
    let probe = |dir: &Path| {
        let file = dir.join(format!(".randori-update-probe-{}", std::process::id()));
        let written = std::fs::write(&file, b"").is_ok();
        let _ = std::fs::remove_file(&file);
        written
    };
    let Some(parent) = target.parent() else {
        return false;
    };
    probe(parent) && (!target.is_dir() || probe(&target.join("Contents")))
}

/// Installs `package` (downloaded into `work`) over `target`, and returns
/// what a restart should launch.
pub fn install(package: &Path, work: &WorkDir, target: &Path) -> Result<PathBuf> {
    if cfg!(target_os = "macos") {
        install_macos(package, work.path(), target)?;
    } else if cfg!(target_os = "windows") {
        install_windows(package, work.path(), target)?;
    } else {
        install_linux(package, work.path(), target)?;
    }
    Ok(target.to_owned())
}

/// Removes what the last update left: Windows' `randori.exe.old`, which the
/// process that renamed it was still running from.
pub fn clean_up_previous() {
    if cfg!(target_os = "windows")
        && let Ok(exe) = std::env::current_exe()
    {
        let _ = std::fs::remove_file(old_exe(&exe));
    }
}

fn old_exe(exe: &Path) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_owned();
    name.push(".old");
    exe.with_file_name(name)
}

fn run(command: &mut Command) -> Result<()> {
    output(command).map(drop)
}

/// What `command` prints, once it succeeded.
fn output(command: &mut Command) -> Result<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        // no console window flashing up behind the app
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command
        .output()
        .with_context(|| format!("running {command:?}"))?;
    if !output.status.success() {
        bail!(
            "{command:?} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn install_macos(dmg: &Path, work: &Path, bundle: &Path) -> Result<()> {
    let mount_root = work.join("mount");
    std::fs::create_dir_all(&mount_root)?;
    let device = attach(dmg, &mount_root)?;
    // the volume is named after the release ("Randori 0.2.6"): the one
    // folder under the mount root
    let volume = std::fs::read_dir(&mount_root)?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| path.is_dir())
        .context("the disk image mounted nowhere")?;
    let copied = (|| {
        let app = volume.join("Randori.app");
        if !app.is_dir() {
            bail!("the disk image has no Randori.app");
        }
        // the trailing slashes copy the bundle's contents into the bundle
        let mut from = app.into_os_string();
        from.push("/");
        let mut to = bundle.as_os_str().to_owned();
        to.push("/");
        // every file, not only those whose size or time differs: a rebuilt
        // file can keep both
        run(Command::new("/usr/bin/rsync")
            .args(["-a", "--delete", "--ignore-times"])
            .arg(from)
            .arg(to))
    })();
    // detached even when the copy failed, so the work folder can go
    let detached = detach(&device);
    copied?;
    if let Err(err) = detached {
        log::warn!("could not detach the update's disk image: {err:#}");
    }
    Ok(())
}

/// Attaches `dmg` under `mount_root`, returning its whole disk
/// ("/dev/disk9"). A busy system fails an attach as "resource temporarily
/// unavailable", at times with the image attached but not mounted: what such
/// an attempt left is detached, and it is tried again a few times.
fn attach(dmg: &Path, mount_root: &Path) -> Result<String> {
    const ATTEMPTS: u32 = 4;
    let mut attempt = 1;
    loop {
        let attached = output(
            Command::new("/usr/bin/hdiutil")
                .args([
                    "attach",
                    "-nobrowse",
                    "-readonly",
                    "-noautoopen",
                    "-mountroot",
                ])
                .arg(mount_root)
                .arg(dmg),
        );
        match attached {
            // the first device it lists
            Ok(attached) => {
                return attached
                    .split_whitespace()
                    .find(|word| word.starts_with("/dev/"))
                    .map(str::to_owned)
                    .context("hdiutil attached the disk image to no device");
            }
            Err(err) if attempt == ATTEMPTS => return Err(err),
            Err(_) => {
                for device in attached_devices(dmg) {
                    let _ = detach(&device);
                }
                std::thread::sleep(std::time::Duration::from_millis(500 * u64::from(attempt)));
                attempt += 1;
            }
        }
    }
}

/// The whole disks `dmg` is attached at, as `hdiutil info` lists them: each
/// image's path, then its devices, the whole disk first.
fn attached_devices(dmg: &Path) -> Vec<String> {
    let Ok(info) = output(Command::new("/usr/bin/hdiutil").arg("info")) else {
        return Vec::new();
    };
    let dmg = dmg.to_string_lossy();
    let mut devices = Vec::new();
    let mut ours = false;
    for line in info.lines() {
        if let Some(path) = line.strip_prefix("image-path") {
            ours = path.trim_start().trim_start_matches(':').trim() == dmg;
        } else if ours && line.starts_with("/dev/") {
            devices.extend(line.split_whitespace().next().map(str::to_owned));
            ours = false;
        }
    }
    devices
}

/// Detaches the disk image attached at `device`: its whole disk, not the
/// volume, so the image is ejected and not only unmounted. Something still
/// reading the volume (Spotlight, the copy's last files) makes a detach
/// fail as busy for a moment, which left the image attached under load; it
/// is asked again a few times before it is forced.
fn detach(device: &str) -> Result<()> {
    const ATTEMPTS: u32 = 4;
    for attempt in 1..=ATTEMPTS {
        let mut command = Command::new("/usr/bin/hdiutil");
        command.arg("detach").arg(device);
        if attempt == ATTEMPTS {
            command.arg("-force");
        }
        match run(&mut command) {
            Ok(()) => return Ok(()),
            Err(err) if attempt == ATTEMPTS => return Err(err),
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(500 * u64::from(attempt)))
            }
        }
    }
    unreachable!("the last attempt returns")
}

/// Unpacks `archive` into `work/unpacked`, returning that folder.
fn unpack(tar: &Path, archive: &Path, work: &Path) -> Result<PathBuf> {
    let unpacked = work.join("unpacked");
    std::fs::create_dir_all(&unpacked)?;
    run(Command::new(tar)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(&unpacked))?;
    Ok(unpacked)
}

fn install_linux(archive: &Path, work: &Path, exe: &Path) -> Result<()> {
    let unpacked = unpack(Path::new("tar"), archive, work)?;
    let new = unpacked.join("randori");
    if !new.is_file() {
        bail!("the archive has no randori");
    }
    // beside the running one, so the rename stays on one file system
    let staged = exe.with_file_name(".randori.update");
    std::fs::copy(&new, &staged).with_context(|| format!("copying to {}", staged.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&staged, exe).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })?;
    Ok(())
}

fn install_windows(archive: &Path, work: &Path, exe: &Path) -> Result<()> {
    // Windows' own tar (bsdtar) reads zip files; a GNU tar on PATH (Git's)
    // does not
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let tar = Path::new(&system_root).join("System32").join("tar.exe");
    let unpacked = unpack(&tar, archive, work)?;
    let new = unpacked.join("randori.exe");
    if !new.is_file() {
        bail!("the archive has no randori.exe");
    }
    let old = old_exe(exe);
    // one an update left that could not be removed then
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old).with_context(|| format!("renaming {}", exe.display()))?;
    if let Err(err) = std::fs::copy(&new, exe) {
        // put the running one back, so the next launch still finds Randori
        let _ = std::fs::rename(&old, exe);
        return Err(err).with_context(|| format!("copying to {}", exe.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_renamed_executable() {
        assert_eq!(
            old_exe(Path::new("/apps/randori.exe")),
            Path::new("/apps/randori.exe.old")
        );
    }

    #[test]
    fn can_replace_only_where_it_may_write() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("randori");
        std::fs::write(&exe, b"old").unwrap();
        assert!(can_replace(&exe));
        assert!(!can_replace(Path::new("/randori-no-such-folder/randori")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replaces_the_executable_from_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("randori");
        std::fs::write(&exe, b"old").unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("randori"), b"new").unwrap();
        let archive = dir.path().join("Randori.tar.gz");
        run(Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&source)
            .arg("randori"))
        .unwrap();
        let work = WorkDir::new().unwrap();
        install(&archive, &work, &exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replaces_the_bundle_from_the_disk_image() {
        let dir = tempfile::tempdir().unwrap();
        // the running app, with a file the new one no longer has
        let bundle = dir.path().join("Randori.app");
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::write(bundle.join("Contents/MacOS/randori"), b"old").unwrap();
        std::fs::write(bundle.join("Contents/gone"), b"old").unwrap();
        // a disk image as release.yml makes one: Randori.app at its root
        let source = dir.path().join("source");
        std::fs::create_dir_all(source.join("Randori.app/Contents/MacOS")).unwrap();
        std::fs::write(source.join("Randori.app/Contents/MacOS/randori"), b"new").unwrap();
        let dmg = dir.path().join("Randori.dmg");
        run(Command::new("/usr/bin/hdiutil")
            .args([
                "create",
                "-quiet",
                "-format",
                "UDZO",
                "-volname",
                "Randori 9.9.9",
            ])
            .arg("-srcfolder")
            .arg(&source)
            .arg(&dmg))
        .unwrap();
        let work = WorkDir::new().unwrap();
        install(&dmg, &work, &bundle).unwrap();
        assert_eq!(
            std::fs::read(bundle.join("Contents/MacOS/randori")).unwrap(),
            b"new"
        );
        assert!(!bundle.join("Contents/gone").exists());
        // detached: nothing left mounted in the work folder, and the image
        // ejected, not only unmounted
        assert_eq!(
            std::fs::read_dir(work.path().join("mount"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            attached_devices(&dmg),
            Vec::<String>::new(),
            "still attached"
        );
    }
}
