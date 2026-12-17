//! The Settings window (⌘,), as Fork has one: a window of its own with its
//! pages listed on the left. A change applies at once, with no Save button.
//!
//! Randori's own preferences go to the session (`DisplaySettings`); the ones
//! jj and GG read (`user.*`, `ui.*`, `gg.*`) go to the user's jj config, so the
//! jj CLI sees the same values. A jj write that fails says so in a
//! notification instead of pretending the setting changed.

mod fields;
mod pages;

use std::collections::HashSet;
use std::path::Path;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, Theme, TitleBar, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    notification::Notification,
    radio::RadioGroup,
    setting::{
        NumberFieldOptions, SettingField, SettingGroup, SettingItem, SettingPage, Settings as Pages,
    },
    v_flex,
};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, Decorations, Entity, Focusable as _, Global,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render,
    SharedString, Styled as _, Subscription, WeakEntity, Window, WindowBounds, WindowOptions, div,
    prelude::FluentBuilder as _, px, size,
};

use crate::app_view::{RandoriApp, ThemeChoice};
use crate::settings::{
    self, AUTO_FETCH_CHOICES, ChangeMarks, DIFF_FORMATTER_KEY, DiffLayout, DisplaySettings,
    IssueLink, MERGE_EDITOR_KEY, PULL_REFRESH_CHOICES, USER_EMAIL_KEY, USER_NAME_KEY,
};
use pages::{describe_page, diff_page, general_page, integration_page, jj_page, revisions_page};

/// The main window's app, which keeps the appearance (it re-themes windows),
/// and the display it is on, which Settings opens on. The main window keeps
/// the display as it moves: Settings opens from inside it, where the window
/// cannot be asked.
pub struct MainApp {
    pub app: WeakEntity<RandoriApp>,
    pub window: AnyWindowHandle,
    pub display: std::rc::Rc<std::cell::Cell<Option<gpui_kit::DisplayId>>>,
}

impl Global for MainApp {}

/// The Settings window while it is open, so ⌘, brings it forward.
struct OpenWindow(AnyWindowHandle);

impl Global for OpenWindow {}

/// The Settings window is being opened.
struct Opening;

impl Global for Opening {}

/// The theme's code font before Randori's setting replaced it, shown as the
/// default and put back when the setting is cleared.
#[derive(Clone)]
pub struct ThemeCodeFont {
    pub family: SharedString,
    pub size: f32,
}

impl Global for ThemeCodeFont {}

/// Installed fonts that look monospaced, for the font pickers. Looked up once,
/// off the UI thread.
#[derive(Default)]
pub struct CodeFonts(pub Vec<String>);

impl Global for CodeFonts {}

/// Whether `family` is an installed code font. Unknown until the lookup has
/// finished, so a saved font waits for it.
pub fn font_installed(family: &str, cx: &App) -> bool {
    cx.try_global::<CodeFonts>()
        .is_some_and(|fonts| fonts.0.iter().any(|font| font == family))
}

/// Lists the installed fonts once at startup, in the background (it takes a
/// while on a Mac with many): the code fonts for Settings and the symbol fonts
/// the terminal falls back on, from the one listing.
pub fn find_installed_fonts(cx: &mut App) {
    let text_system = cx.text_system().clone();
    cx.spawn(async move |cx| {
        let fonts = cx
            .background_spawn(async move {
                let names = text_system.all_font_names();
                crate::terminal::remember_symbol_fonts(&names);
                code_fonts(names)
            })
            .await;
        cx.update(|cx| cx.set_global(CodeFonts(fonts)));
    })
    .detach();
}

/// Names that read as a code font: a word programmers' fonts carry, or a
/// well-known family.
fn code_fonts(names: Vec<String>) -> Vec<String> {
    const WORDS: [&str; 6] = ["mono", "code", "nerd font", "courier", "consol", "terminal"];
    const FAMILIES: [&str; 9] = [
        "menlo",
        "monaco",
        "hack",
        "iosevka",
        "inconsolata",
        "d2coding",
        "pragmata",
        "input",
        "fira",
    ];
    let mut fonts: Vec<String> = names
        .into_iter()
        .filter(|name| !name.starts_with('.'))
        .filter(|name| {
            let lower = name.to_lowercase();
            WORDS.iter().any(|word| lower.contains(word))
                || FAMILIES.iter().any(|family| lower.starts_with(family))
        })
        .collect();
    fonts.sort_by_key(|name| name.to_lowercase());
    fonts.dedup();
    fonts
}

/// Opens the Settings window, or brings it forward when it is open.
pub fn open(cx: &mut App) {
    if let Some(handle) = cx.try_global::<OpenWindow>().map(|open| open.0)
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    // on the display Randori is on: without one GPUI picks the primary
    // display, another monitor than the main window's
    let display = cx
        .try_global::<MainApp>()
        .and_then(|main| main.display.get());
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(gpui_kit::Bounds::centered(
            display,
            size(px(880.), px(640.)),
            cx,
        ))),
        display_id: display,
        window_min_size: Some(size(px(640.), px(420.))),
        titlebar: Some(gpui_kit::TitlebarOptions {
            title: Some("Settings".into()),
            ..Default::default()
        }),
        app_id: Some(crate::linux_desktop::APP_ID.into()),
        #[cfg(target_os = "linux")]
        icon: crate::linux_desktop::window_icon(),
        ..Default::default()
    };
    // GPUI opens windows asynchronously: until this one is built, another
    // ⌘, would open a second.
    if cx.has_global::<Opening>() {
        return;
    }
    cx.set_global(Opening);
    let opened = gpui_kit::open_window(options, cx, |window, cx| {
        cx.set_global(OpenWindow(window.window_handle()));
        cx.new(|cx| SettingsWindow::new(window, cx))
    });
    cx.spawn(async move |cx| {
        let opened = opened.await;
        cx.update(|cx| cx.remove_global::<Opening>());
        if let Err(err) = opened {
            log::warn!("opening the Settings window: {err:#}");
        }
    })
    .detach();
}

/// The Settings window, while it is open (screenshots capture it).
#[cfg(feature = "screenshot")]
pub fn window_handle(cx: &App) -> Option<AnyWindowHandle> {
    cx.try_global::<OpenWindow>().map(|open| open.0)
}

/// Whether `handle` is the Settings window: closing the main window quits
/// even while it is open.
pub fn is_settings_window(handle: AnyWindowHandle, cx: &App) -> bool {
    cx.try_global::<OpenWindow>()
        .is_some_and(|open| open.0.window_id() == handle.window_id())
}

struct SettingsWindow {
    _subscriptions: Vec<Subscription>,
}

/// Edits typed but not yet written (they are written on Enter or when the
/// field loses focus), by field: closing the window writes them, since a
/// closing window may not tell its fields they lost focus.
#[derive(Default)]
struct PendingEdits(std::collections::HashMap<&'static str, PendingEdit>);

struct PendingEdit {
    /// What was typed. The field shows it for as long as it waits, also one
    /// made again (its page left and come back to), so that no text is
    /// written that the window does not show.
    text: SharedString,
    write: WriteEdit,
    /// Writing it failed once, which the user was told.
    refused: bool,
}

/// Writes one field's typed value to where it belongs; `false` when that
/// failed, which it has reported.
type WriteEdit = std::rc::Rc<dyn Fn(&mut App) -> bool>;

impl Global for PendingEdits {}

fn pend(field: &'static str, text: SharedString, write: WriteEdit, cx: &mut App) {
    // Enter tells of a change too, of the same text: what failed stays failed
    if pending_text(field, cx).as_ref() == Some(&text) {
        return;
    }
    let edit = PendingEdit {
        text,
        write,
        refused: false,
    };
    cx.default_global::<PendingEdits>().0.insert(field, edit);
}

/// No edit of `field` waits any more: it has its setting's value.
fn unpend(field: &'static str, cx: &mut App) {
    cx.default_global::<PendingEdits>().0.remove(field);
}

/// The text `field` shows instead of its setting, while an edit waits.
fn pending_text(field: &'static str, cx: &App) -> Option<SharedString> {
    let edit = cx.try_global::<PendingEdits>()?.0.get(field)?;
    Some(edit.text.clone())
}

/// Writes the edit of `field` as it loses focus. Not one that failed before:
/// a field loses focus whenever the window does, and each time would tell of
/// the failure again.
fn write_left(field: &'static str, cx: &mut App) {
    let edits = &cx.default_global::<PendingEdits>().0;
    if edits.get(field).is_some_and(|edit| !edit.refused) {
        write_pending(field, cx);
    }
}

/// Writes the edit of `field` now, if one is waiting. One that fails goes on
/// waiting: Enter or closing tries it again. Returns whether the window may
/// close over it.
fn write_pending(field: &'static str, cx: &mut App) -> bool {
    let Some(edit) = cx.default_global::<PendingEdits>().0.remove(field) else {
        return true;
    };
    if (edit.write)(cx) {
        return true;
    }
    let told = edit.refused;
    let failed = PendingEdit {
        refused: true,
        ..edit
    };
    cx.default_global::<PendingEdits>().0.insert(field, failed);
    told
}

/// Writes every edit that is waiting, before the window closes. `false` when
/// one failed for the first time: the window then stays open to say so. One
/// that fails again does not hold it, or it could never be closed.
fn write_all_pending(cx: &mut App) -> bool {
    let fields: Vec<_> = cx
        .default_global::<PendingEdits>()
        .0
        .keys()
        .copied()
        .collect();
    let mut may_close = true;
    for field in fields {
        may_close &= write_pending(field, cx);
    }
    may_close
}

/// What the app does wherever the keys are: opening Settings, and Quit where
/// the main window did not take it (it asks about unsaved descriptions
/// itself), as from Settings.
pub fn register_actions(cx: &mut App) {
    cx.on_action(|_: &crate::app_view::actions::OpenSettings, cx| open(cx));
    cx.on_action(|_: &crate::app_view::actions::Quit, cx| quit(cx));
}

/// Quit, asked for while the Settings window is in front: what is typed in it
/// is written, and the main window asks about unsaved descriptions.
fn quit(cx: &mut App) {
    if !write_all_pending(cx) {
        return;
    }
    // after the main window has seen the settings just written, which it saves
    cx.defer(|cx| {
        let main = cx
            .try_global::<MainApp>()
            .map(|main| (main.app.clone(), main.window));
        let asked = main.is_some_and(|(app, window)| {
            window
                .update(cx, |_, window, cx| {
                    app.update(cx, |app, cx| {
                        window.activate_window();
                        app.request_quit(window, cx);
                    })
                })
                .is_ok_and(|updated| updated.is_ok())
        });
        if !asked {
            cx.quit();
        }
    });
}

impl SettingsWindow {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        // the pages read every value from the settings when they are drawn
        // what is typed but not written yet is written before the window goes
        window.on_window_should_close(cx, |_, cx| write_all_pending(cx));
        let _subscriptions = vec![
            cx.observe_global::<settings::Settings>(|_, cx| cx.notify()),
            cx.observe_global::<Theme>(|_, cx| cx.notify()),
            cx.observe_global::<CodeFonts>(|_, cx| cx.notify()),
            // GPUI also tells of a change of who draws the title bar this way
            cx.observe_window_appearance(window, |_, _, cx| cx.notify()),
            cx.on_release_in(window, |_, _, cx| {
                cx.remove_global::<OpenWindow>();
                // what could not be written goes with its fields
                cx.default_global::<PendingEdits>().0.clear();
            }),
        ];
        Self { _subscriptions }
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        // GNOME's Wayland draws no title bar for an application; where the
        // system draws one, ours would be a second
        let draws_title_bar = matches!(window.window_decorations(), Decorations::Client { .. });
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .when(draws_title_bar, |this| {
                this.child(
                    TitleBar::new()
                        // its close button does not ask `on_window_should_close`
                        .on_close_window(|_, window, cx| {
                            if write_all_pending(cx) {
                                window.remove_window();
                            }
                        })
                        .child(
                            div()
                                .debug_selector(|| "settings-title".into())
                                .text_sm()
                                .child("Settings"),
                        ),
                )
            })
            .child(
                div().flex_1().min_h_0().w_full().child(
                    Pages::new("randori-settings")
                        .sidebar_width(px(220.))
                        .default_selected_index(first_page())
                        .pages([
                            general_page(cx),
                            revisions_page(),
                            diff_page(cx),
                            describe_page(),
                            jj_page(),
                            integration_page(cx),
                        ]),
                ),
            )
    }
}

/// The page shown first. Screenshot builds take it from
/// `RANDORI_SETTINGS_PAGE`, so each page can be captured.
fn first_page() -> gpui_kit::component::setting::SelectIndex {
    #[cfg(feature = "screenshot")]
    let page_ix = std::env::var("RANDORI_SETTINGS_PAGE")
        .ok()
        .and_then(|page| page.parse().ok())
        .unwrap_or(0);
    #[cfg(not(feature = "screenshot"))]
    let page_ix = 0;
    gpui_kit::component::setting::SelectIndex {
        page_ix,
        group_ix: None,
    }
}

fn display(cx: &App) -> &DisplaySettings {
    &settings::get(cx).display
}

/// A jj config write failed: say so in the Settings window. Returns whether
/// it was written.
fn report(result: anyhow::Result<()>, cx: &mut App) -> bool {
    let Err(err) = result else {
        return true;
    };
    log::warn!("changing the jj config: {err:#}");
    // a field writes from inside its window's update, where the window cannot
    // be updated again
    cx.defer(move |cx| {
        if let Some(handle) = cx.try_global::<OpenWindow>().map(|open| open.0) {
            let _ = handle.update(cx, |_, window, cx| {
                window.push_notification(
                    Notification::error(format!("{err:#}")).title("Could not change the jj config"),
                    cx,
                )
            });
        }
    });
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_fonts_are_picked_by_name() {
        let fonts = code_fonts(vec![
            "Helvetica".into(),
            "JetBrains Mono".into(),
            "Menlo".into(),
            ".SF NS Mono".into(),
            "Fira Code".into(),
            "menlo".into(),
        ]);
        assert_eq!(fonts, vec!["Fira Code", "JetBrains Mono", "Menlo", "menlo"]);
    }

    /// On GNOME's Wayland the window draws its own title bar, whose close
    /// button writes what is still being typed; where the system draws one,
    /// Settings adds no second.
    #[cfg(target_os = "linux")]
    #[gpui::test]
    fn the_window_draws_a_title_bar_where_the_system_draws_none(cx: &mut gpui::TestAppContext) {
        use gpui_kit::{Modifiers, Tiling, point};
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::install(cx);
            cx.set_global(settings::Settings::load(Default::default()));
            cx.set_global(CodeFonts::default());
        });
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| SettingsWindow::new(window, cx));
            gpui_kit::base::Root::new(view, window, cx)
        });
        let handle = cx.update(|window, cx| {
            cx.set_global(OpenWindow(window.window_handle()));
            window.window_handle()
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("settings-title").is_none());

        // tiled, so no shadow lies between the window's edge and the bar
        let tiling = Tiling::tiled();
        cx.simulate_window_decorations_change(handle, Decorations::Client { tiling });
        cx.run_until_parked();
        assert!(cx.debug_bounds("settings-title").is_some());

        let close = |cx: &mut gpui::VisualTestContext| {
            // a notification slides in over the button, then hangs below the bar
            cx.run_until_parked();
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(1));
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            let width = cx.update(|window, _| window.viewport_size().width);
            cx.simulate_click(point(width - px(17.), px(17.)), Modifiers::default());
            cx.run_until_parked();
        };
        // an edit that cannot be written keeps the window open, to say so,
        // and is tried again when the window is closed again
        let writable = std::rc::Rc::new(std::cell::Cell::new(false));
        let written = std::rc::Rc::new(std::cell::Cell::new(false));
        cx.update(|_, cx| {
            let (writable, written) = (writable.clone(), written.clone());
            let write = move |cx: &mut App| {
                written.set(writable.get());
                let refused = || anyhow::anyhow!("read-only");
                report(writable.get().then_some(()).ok_or_else(refused), cx)
            };
            pend("a-field", "typed".into(), std::rc::Rc::new(write), cx);
        });
        close(cx);
        assert!(cx.windows().contains(&handle), "the window stays");
        assert_eq!(cx.update(|window, cx| window.notifications(cx).len()), 1);
        writable.set(true);
        close(cx);
        assert!(written.get(), "the edit is written");
        assert!(!cx.windows().contains(&handle), "the window is closed");
    }

    /// An edit that cannot be written holds the window open once, not for
    /// good; typed anew, it is told of again.
    #[gpui::test]
    fn a_refused_edit_holds_the_window_once(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let refuse = |text: &'static str, cx: &mut App| {
                pend("a-field", text.into(), std::rc::Rc::new(|_| false), cx)
            };
            refuse("one", cx);
            assert!(!write_all_pending(cx));
            assert!(write_all_pending(cx));
            refuse("two", cx);
            assert!(!write_all_pending(cx));
        });
    }
}
