//! Clone a repository: a remote cloned with jj into a new folder (as
//! `jj git clone` does: origin added, every bookmark and tag fetched, the
//! default branch checked out), then opened in a tab.

use std::path::{Path, PathBuf};

use futures::StreamExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    notification::Notification,
    v_flex,
};
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement as _, PathPromptOptions, Render,
    SharedString, Styled as _, Subscription, WeakEntity, Window, div, prelude::FluentBuilder as _,
    px,
};

use crate::app_view::RandoriApp;
use crate::worker::{self, Worker};

/// Opens the Clone dialog. `parent` is the folder offered to clone into.
pub fn open(
    parent: PathBuf,
    app: WeakEntity<RandoriApp>,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let form = cx.new(|cx| CloneForm::new(parent, app, window, cx));
    let url = form.read(cx).url.clone();
    window.defer(cx, move |window, cx| {
        url.update(cx, |state, cx| state.focus(window, cx));
    });
    window.open_dialog(cx, move |dialog, _, cx| {
        // while git runs the dialog stays: what it made is cleaned up on failure
        let busy = form.read(cx).busy;
        dialog
            .title("Clone a repository")
            .w(px(560.))
            .overlay_closable(false)
            .keyboard(!busy)
            .close_button(!busy)
            .child(form.clone())
    });
}

pub struct CloneForm {
    url: Entity<InputState>,
    parent: Entity<InputState>,
    name: Entity<InputState>,
    /// The name was typed: a new URL no longer fills it.
    name_typed: bool,
    /// The form itself is writing the name (its change is not typing).
    filling_name: bool,
    colocated: bool,
    busy: bool,
    progress: Option<SharedString>,
    error: Option<SharedString>,
    app: WeakEntity<RandoriApp>,
    _subscriptions: Vec<Subscription>,
}

impl CloneForm {
    fn new(
        parent: PathBuf,
        app: WeakEntity<RandoriApp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let url = cx
            .new(|cx| InputState::new(window, cx).placeholder("https://github.com/owner/repo.git"));
        let parent = cx.new(|cx| {
            let mut state = InputState::new(window, cx);
            state.set_value(parent.display().to_string(), window, cx);
            state
        });
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Folder name"));
        let subscriptions =
            vec![
                cx.subscribe_in(&url, window, |form, url, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::Change if !form.name_typed => {
                            let name = name_from_url(&url.read(cx).value()).unwrap_or_default();
                            form.filling_name = true;
                            form.name
                                .update(cx, |state, cx| state.set_value(name, window, cx));
                            form.filling_name = false;
                        }
                        InputEvent::PressEnter { .. } => form.start(window, cx),
                        _ => {}
                    }
                }),
                cx.subscribe_in(
                    &name,
                    window,
                    |form, _, event: &InputEvent, window, cx| match event {
                        InputEvent::Change if !form.filling_name => form.name_typed = true,
                        InputEvent::PressEnter { .. } => form.start(window, cx),
                        _ => {}
                    },
                ),
                cx.subscribe_in(
                    &parent,
                    window,
                    |form, _, event: &InputEvent, window, cx| {
                        if let InputEvent::PressEnter { .. } = event {
                            form.start(window, cx)
                        }
                    },
                ),
            ];
        Self {
            url,
            parent,
            name,
            name_typed: false,
            filling_name: false,
            colocated: true,
            busy: false,
            progress: None,
            error: None,
            app,
            _subscriptions: subscriptions,
        }
    }

    fn choose_parent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Clone Here".into()),
        });
        cx.spawn_in(window, async move |form, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = form.update_in(cx, |form, window, cx| {
                form.parent.update(cx, |state, cx| {
                    state.set_value(path.display().to_string(), window, cx)
                });
            });
        })
        .detach();
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let url = self.url.read(cx).value().trim().to_owned();
        let parent = expand_home(self.parent.read(cx).value().trim());
        let name = self.name.read(cx).value().trim().to_owned();
        let destination = match destination(&url, &parent, &name) {
            Ok(destination) => destination,
            Err(message) => {
                self.error = Some(message.into());
                cx.notify();
                return;
            }
        };
        let spawned =
            gg_lib::read_config(None).and_then(|(settings, _, _, _)| Worker::spawn(None, settings));
        let (worker, mut events) = match spawned {
            Ok(spawned) => spawned,
            Err(err) => {
                self.error = Some(format!("{err:#}").into());
                cx.notify();
                return;
            }
        };
        self.busy = true;
        self.error = None;
        self.progress = Some("Connecting…".into());
        cx.notify();

        // git's progress, until the worker ends with the clone
        cx.spawn(async move |form, cx| {
            while let Some(event) = events.next().await {
                if event.name != "gg://progress" {
                    continue;
                }
                if let Some(text) = progress_text(&event.payload) {
                    let _ = form.update(cx, |form, cx| {
                        if form.busy {
                            form.progress = Some(text);
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();

        let existed = destination.exists();
        let colocated = self.colocated;
        let target = destination.clone();
        cx.spawn_in(window, async move |form, cx| {
            let result = worker::on_own_thread("clone", move || {
                worker.clone_workspace(url, target, colocated)
            })
            .await;
            if result.is_err() {
                remove_partial_clone(&destination, existed);
            }
            let _ = form.update_in(cx, |form, window, cx| {
                form.busy = false;
                form.progress = None;
                match result {
                    Ok(path) => {
                        window.close_dialog(cx);
                        let opened = form
                            .app
                            .update(cx, |app, cx| app.open_tab(path.clone(), None, window, cx));
                        if let Ok(Err(err)) = opened {
                            window.push_notification(
                                Notification::error(format!("{err:#}"))
                                    .title(format!("Cannot open {}", path.display())),
                                cx,
                            );
                        }
                    }
                    Err(err) => form.error = Some(format!("{err:#}").into()),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for CloneForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let busy = self.busy;
        let field = |label: &'static str| div().text_sm().text_color(muted).child(label);
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .child(field("Repository URL"))
                    .child(Input::new(&self.url).disabled(busy)),
            )
            .child(
                v_flex().gap_1().child(field("Clone into")).child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&self.parent).disabled(busy)),
                        )
                        .child(
                            Button::new("clone-choose")
                                .outline()
                                .label("Choose…")
                                .disabled(busy)
                                .on_click(cx.listener(|form, _, window, cx| {
                                    form.choose_parent(window, cx)
                                })),
                        ),
                ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(field("Folder name"))
                    .child(Input::new(&self.name).disabled(busy)),
            )
            .child(
                Checkbox::new("clone-colocated")
                    .label("Colocate with Git (git commands work in the folder too)")
                    .checked(self.colocated)
                    .disabled(busy)
                    .on_click(cx.listener(|form, checked: &bool, _, cx| {
                        form.colocated = *checked;
                        cx.notify();
                    })),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(danger).child(error))
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(muted)
                            .truncate()
                            .when_some(self.progress.clone(), |this, progress| {
                                this.child(progress)
                            }),
                    )
                    .child(
                        Button::new("clone-cancel")
                            .outline()
                            .label("Cancel")
                            .disabled(busy)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("clone-start")
                            .primary()
                            .label(if busy { "Cloning…" } else { "Clone" })
                            .loading(busy)
                            .on_click(cx.listener(|form, _, window, cx| form.start(window, cx))),
                    ),
            )
            .text_color(theme.foreground)
    }
}

/// The folder a URL clones into by default: its last path part, without `.git`.
pub(crate) fn name_from_url(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches(['/', '\\']);
    let url = url.strip_suffix(".git").unwrap_or(url);
    let name = url.rsplit(['/', '\\', ':']).next()?;
    (!name.is_empty() && name != "." && name != "..").then(|| name.to_owned())
}

/// Where the clone goes, or why it cannot: the parent must be a folder, and
/// the destination new or an empty folder (jj's clone refuses anything else).
pub(crate) fn destination(url: &str, parent: &Path, name: &str) -> Result<PathBuf, String> {
    if url.is_empty() {
        return Err("Enter the repository's URL.".into());
    }
    if parent.as_os_str().is_empty() {
        return Err("Choose a folder to clone into.".into());
    }
    if !parent.is_dir() {
        return Err(format!("{} is not a folder.", parent.display()));
    }
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        return Err("Enter a name for the new folder.".into());
    }
    let destination = parent.join(name);
    let empty =
        || std::fs::read_dir(&destination).is_ok_and(|mut entries| entries.next().is_none());
    if destination.exists() && !(destination.is_dir() && empty()) {
        return Err(format!(
            "{} already exists and is not an empty folder.",
            destination.display()
        ));
    }
    Ok(destination)
}

/// After a failed clone: the folder it made, or, in a folder that was there
/// (empty), what jj puts first (`.jj`, `.git`), so trying again is not
/// refused as not empty. Nothing else is touched.
fn remove_partial_clone(destination: &Path, existed: bool) {
    if !existed {
        let _ = std::fs::remove_dir_all(destination);
        return;
    }
    for made in [".jj", ".git"] {
        let path = destination.join(made);
        if path.is_dir() && !path.is_symlink() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// `~` or `~/…` as the home folder.
fn expand_home(path: &str) -> PathBuf {
    let home = || std::env::home_dir();
    match path.strip_prefix('~') {
        Some("") => home().unwrap_or_else(|| PathBuf::from(path)),
        Some(rest) if rest.starts_with(['/', '\\']) => home()
            .map(|home| home.join(&rest[1..]))
            .unwrap_or_else(|| PathBuf::from(path)),
        _ => PathBuf::from(path),
    }
}

/// A `gg://progress` event as one line: git's percent or its message.
fn progress_text(payload: &serde_json::Value) -> Option<SharedString> {
    match payload.get("type")?.as_str()? {
        "Progress" => payload
            .get("overall_percent")?
            .as_u64()
            .map(|percent| format!("Cloning… {percent}%").into()),
        "Message" => payload
            .get("text")?
            .as_str()
            .map(|text| text.trim().to_owned().into()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_name_is_the_url_s_last_part() {
        assert_eq!(
            name_from_url("https://github.com/jj-vcs/jj.git").as_deref(),
            Some("jj")
        );
        assert_eq!(
            name_from_url("https://github.com/jj-vcs/jj/").as_deref(),
            Some("jj")
        );
        assert_eq!(
            name_from_url("git@github.com:jj-vcs/jj.git").as_deref(),
            Some("jj")
        );
        assert_eq!(
            name_from_url("ssh://git@host:22/team/app").as_deref(),
            Some("app")
        );
        assert_eq!(name_from_url("/Users/me/src/repo").as_deref(), Some("repo"));
        assert_eq!(name_from_url(" "), None);
        assert_eq!(name_from_url("https://host/.."), None);
    }

    #[test]
    fn the_destination_is_new_or_an_empty_folder() {
        let holder = tempfile::tempdir().unwrap();
        let parent = holder.path();
        let url = "https://example.com/repo.git";
        assert_eq!(destination(url, parent, "repo"), Ok(parent.join("repo")));

        std::fs::create_dir(parent.join("empty")).unwrap();
        assert_eq!(destination(url, parent, "empty"), Ok(parent.join("empty")));

        std::fs::create_dir(parent.join("full")).unwrap();
        std::fs::write(parent.join("full/file"), "").unwrap();
        assert!(destination(url, parent, "full").is_err());
        std::fs::write(parent.join("file"), "").unwrap();
        assert!(destination(url, parent, "file").is_err());

        assert!(destination("", parent, "repo").is_err());
        assert!(destination(url, parent, "").is_err());
        assert!(destination(url, parent, "a/b").is_err());
        assert!(destination(url, parent, "..").is_err());
        assert!(destination(url, &parent.join("missing"), "repo").is_err());
        assert!(destination(url, Path::new(""), "repo").is_err());
    }

    #[test]
    fn a_failed_clone_leaves_what_was_there() {
        let holder = tempfile::tempdir().unwrap();
        let made = holder.path().join("made");
        std::fs::create_dir_all(made.join(".jj")).unwrap();
        remove_partial_clone(&made, false);
        assert!(!made.exists());

        let there = holder.path().join("there");
        std::fs::create_dir_all(there.join(".jj")).unwrap();
        std::fs::create_dir_all(there.join(".git")).unwrap();
        std::fs::write(there.join("keep"), "").unwrap();
        remove_partial_clone(&there, true);
        assert!(there.join("keep").exists());
        assert!(!there.join(".jj").exists() && !there.join(".git").exists());
    }

    /// The app's worker started with no workspace clones (what the dialog
    /// runs), from a git repository on disk, its default branch checked out.
    #[test]
    fn a_worker_with_no_workspace_clones() {
        let holder = tempfile::tempdir().unwrap();
        let source = holder.path().join("source");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&source)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Randori Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Randori Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("git runs");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        std::fs::create_dir(&source).unwrap();
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(source.join("hello.txt"), "hello\n").unwrap();
        git(&["add", "hello.txt"]);
        git(&["commit", "-q", "-m", "first"]);

        let (settings, _, _, _) = gg_lib::read_config(None).expect("jj's config is read");
        let (worker, _events) = Worker::spawn(None, settings).expect("a worker");
        let destination = holder.path().join("clone");
        let cloned = worker
            .clone_workspace(source.display().to_string(), destination.clone(), true)
            .expect("the clone");
        assert_eq!(
            std::fs::canonicalize(&cloned).unwrap(),
            std::fs::canonicalize(&destination).unwrap()
        );
        assert!(destination.join(".jj").is_dir());
        assert!(destination.join(".git").exists());
        assert_eq!(
            std::fs::read_to_string(destination.join("hello.txt")).unwrap(),
            "hello\n"
        );
    }

    #[test]
    fn a_tilde_is_the_home_folder() {
        let Some(home) = std::env::home_dir() else {
            return;
        };
        assert_eq!(expand_home("~"), home);
        assert_eq!(expand_home("~/src"), home.join("src"));
        assert_eq!(expand_home("/tmp"), PathBuf::from("/tmp"));
        assert_eq!(expand_home("~other"), PathBuf::from("~other"));
    }
}
