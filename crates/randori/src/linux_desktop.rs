//! Linux desktop integration: the launcher entry and the icons.
//!
//! A Linux desktop knows an application only by its desktop entry: the app
//! menu lists it, the dock pins it, and Wayland, where a window cannot carry
//! an icon, takes the icon from the entry named as the window's `app_id`. The
//! release is a bare binary in a tarball, so Randori writes its own entry and
//! icons to the user's data folder (`~/.local/share`) at every start, where
//! they differ: a moved binary points the entry at its new place, and the
//! self-update installs in place, so one start is enough after that.
//!
//! On X11 the window also carries the icon itself (`window_icon`), for
//! desktops that do not look up the entry.

// the entry and its tests build everywhere; only Linux calls them
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::path::{Path, PathBuf};

/// The windows' `app_id` (Wayland) and `WM_CLASS` (X11): the desktop entry and
/// the icons are named after it, which is how the desktop pairs them.
pub const APP_ID: &str = "io.github.jeonsu0609.randori";

const ICON_PNG: &[u8] = include_bytes!("../assets/icon/randori-128.png");
const ICON_SVG: &[u8] = include_bytes!("../assets/icon/randori.svg");

/// The X11 window icon (`WindowOptions::icon`), decoded once.
#[cfg(target_os = "linux")]
pub fn window_icon() -> Option<std::sync::Arc<image::RgbaImage>> {
    use std::sync::{Arc, OnceLock};
    static ICON: OnceLock<Option<Arc<image::RgbaImage>>> = OnceLock::new();
    ICON.get_or_init(|| {
        match image::load_from_memory_with_format(ICON_PNG, image::ImageFormat::Png) {
            Ok(icon) => Some(Arc::new(icon.into_rgba8())),
            Err(err) => {
                log::warn!("decoding the window icon: {err}");
                None
            }
        }
    })
    .clone()
}

/// Writes the desktop entry and the icons for this binary, off the main
/// thread. Not for a debug build, whose entry would point a pinned Randori at
/// `target/debug`.
#[cfg(target_os = "linux")]
pub fn register() {
    if cfg!(debug_assertions) {
        return;
    }
    std::thread::spawn(|| {
        use etcetera::BaseStrategy as _;
        let Ok(strategy) = etcetera::choose_base_strategy() else {
            return;
        };
        // an AppImage runs from a mount that goes away; it names itself
        let exe = std::env::var_os("APPIMAGE")
            .map(PathBuf::from)
            .or_else(|| std::env::current_exe().ok().map(undeleted));
        let Some(exe) = exe else {
            return;
        };
        if let Err(err) = install(&strategy.data_dir(), &exe) {
            log::warn!("registering Randori with the desktop: {err:#}");
        }
    });
}

/// `exe` without the ` (deleted)` Linux appends to `current_exe` once the
/// running binary's file is replaced: the new file is at the old path.
fn undeleted(exe: PathBuf) -> PathBuf {
    match exe
        .to_str()
        .and_then(|path| path.strip_suffix(" (deleted)"))
    {
        Some(path) => PathBuf::from(path),
        None => exe,
    }
}

/// Writes under `data_dir` (`~/.local/share`) the files that differ from what
/// they should be, and says how many it wrote.
fn install(data_dir: &Path, exe: &Path) -> anyhow::Result<usize> {
    let entry = desktop_entry(exe);
    let files: [(PathBuf, &[u8]); 3] = [
        (
            data_dir.join(format!("icons/hicolor/128x128/apps/{APP_ID}.png")),
            ICON_PNG,
        ),
        (
            data_dir.join(format!("icons/hicolor/scalable/apps/{APP_ID}.svg")),
            ICON_SVG,
        ),
        // last: a desktop that sees the entry finds its icon already there
        (
            data_dir.join(format!("applications/{APP_ID}.desktop")),
            entry.as_bytes(),
        ),
    ];
    let mut written = 0;
    for (path, contents) in files {
        if std::fs::read(&path).is_ok_and(|current| current == contents) {
            continue;
        }
        write_atomically(&path, contents)?;
        written += 1;
    }
    Ok(written)
}

/// The desktop entry that starts `exe`.
fn desktop_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Randori\n\
         GenericName=Jujutsu Client\n\
         Comment=A desktop client for Jujutsu\n\
         Exec={} %F\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         Categories=Development;RevisionControl;\n\
         Keywords=jj;jujutsu;git;vcs;\n\
         StartupWMClass={APP_ID}\n\
         StartupNotify=true\n",
        exec_argument(&exe.to_string_lossy()),
    )
}

/// `path` as one argument of an entry's `Exec` key: quoted, with the
/// characters the specification reserves inside quotes escaped, and `%`
/// doubled so it is not read as a field code.
fn exec_argument(path: &str) -> String {
    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('"');
    for ch in path.chars() {
        match ch {
            '"' | '`' | '$' | '\\' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            '%' => quoted.push_str("%%"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    // the entry's own escape: a backslash in a string value is written twice
    quoted.replace('\\', "\\\\")
}

fn write_atomically(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let dir = path.parent().context("a path without a folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // the process id: two Randoris starting together do not write one file
    let temp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let written = std::fs::write(&temp, contents)
        .with_context(|| format!("writing {}", temp.display()))
        .and_then(|()| {
            std::fs::rename(&temp, path).with_context(|| format!("writing {}", path.display()))
        });
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_argument_quotes_and_escapes() {
        assert_eq!(exec_argument("/opt/randori"), r#""/opt/randori""#);
        assert_eq!(
            exec_argument("/home/me/My Apps/randori"),
            r#""/home/me/My Apps/randori""#
        );
        // `$` escaped for the shell-like quoting, then the backslash doubled
        // for the entry's string value
        assert_eq!(exec_argument("/a$b/r"), r#""/a\\$b/r""#);
        assert_eq!(exec_argument("/100%/r"), r#""/100%%/r""#);
    }

    #[test]
    fn undeleted_drops_the_replaced_binary_mark() {
        assert_eq!(
            undeleted(PathBuf::from("/opt/Randori/randori (deleted)")),
            PathBuf::from("/opt/Randori/randori")
        );
        assert_eq!(
            undeleted(PathBuf::from("/opt/Randori/randori")),
            PathBuf::from("/opt/Randori/randori")
        );
    }

    #[test]
    fn entry_names_the_binary_and_the_app_id() {
        let entry = desktop_entry(Path::new("/opt/Randori/randori"));
        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.contains("\nExec=\"/opt/Randori/randori\" %F\n"));
        assert!(entry.contains(&format!("\nIcon={APP_ID}\n")));
        assert!(entry.contains(&format!("\nStartupWMClass={APP_ID}\n")));
    }

    #[test]
    fn install_writes_once_and_follows_a_moved_binary() {
        let data = tempfile::tempdir().unwrap();
        let entry_path = data.path().join(format!("applications/{APP_ID}.desktop"));

        assert_eq!(
            install(data.path(), Path::new("/opt/a/randori")).unwrap(),
            3
        );
        assert!(
            data.path()
                .join(format!("icons/hicolor/128x128/apps/{APP_ID}.png"))
                .is_file()
        );
        assert!(
            data.path()
                .join(format!("icons/hicolor/scalable/apps/{APP_ID}.svg"))
                .is_file()
        );
        // the next start finds everything in place
        assert_eq!(
            install(data.path(), Path::new("/opt/a/randori")).unwrap(),
            0
        );

        // moved: only the entry changes
        assert_eq!(
            install(data.path(), Path::new("/opt/b/randori")).unwrap(),
            1
        );
        let entry = std::fs::read_to_string(&entry_path).unwrap();
        assert!(entry.contains("Exec=\"/opt/b/randori\""));
        // no temporary file left beside it
        let names: Vec<_> = std::fs::read_dir(entry_path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1);
    }
}
