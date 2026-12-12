//! The Settings window's own fields: text that is written when the user is
//! done with it, not on every keystroke.

use super::*;

/// A text field written when the user is done (Enter, or leaving it), not on
/// every keystroke: for values that go to the jj config file.
pub(super) fn committed_input(
    id: &'static str,
    value: impl Fn(&App) -> String + 'static,
    commit: impl Fn(String, &mut App) -> bool + 'static,
) -> SettingField<SharedString> {
    let value = std::rc::Rc::new(value);
    let commit = std::rc::Rc::new(commit);
    SettingField::render(move |_, window, cx| {
        let shown = pending_text(id, cx).unwrap_or_else(|| value(cx).into());
        let state = window.use_keyed_state(SharedString::from(format!("committed-{id}")), cx, {
            let shown = shown.clone();
            let commit = commit.clone();
            let value = value.clone();
            move |window, cx| {
                let input = cx.new(|cx| InputState::new(window, cx).default_value(shown));
                let subscription =
                    cx.subscribe(
                        &input,
                        move |_, input, event: &InputEvent, cx| match event {
                            InputEvent::Change => {
                                let typed = input.read(cx).value();
                                // typed back, or just written: nothing waits
                                if typed.trim() == value(cx).trim() {
                                    unpend(id, cx);
                                    return;
                                }
                                let (text, commit) = (typed.to_string(), commit.clone());
                                let write: WriteEdit =
                                    std::rc::Rc::new(move |cx| commit(text.clone(), cx));
                                pend(id, typed, write, cx);
                            }
                            InputEvent::PressEnter { .. } => {
                                write_pending(id, cx);
                            }
                            InputEvent::Blur => write_left(id, cx),
                            _ => {}
                        },
                    );
                // another page shown takes the field away without a blur
                cx.on_release(move |_, cx| write_left(id, cx)).detach();
                CommittedInput {
                    input,
                    _subscription: subscription,
                }
            }
        });
        let input = state.read(cx).input.clone();
        // a change made elsewhere shows, unless the field is being edited
        if !input.read(cx).focus_handle(cx).is_focused(window) && input.read(cx).value() != shown {
            input.update(cx, |input, cx| input.set_value(shown, window, cx));
        }
        div()
            .debug_selector(move || id.into())
            .child(Input::new(&input).w_64())
    })
}

struct CommittedInput {
    input: Entity<InputState>,
    _subscription: Subscription,
}

struct IssueLinksEditor {
    input: Entity<TextareaState>,
    _subscription: Subscription,
}

/// The issue link rules as lines of text, read back when the field loses
/// focus. A rule whose pattern does not compile is kept, and named below.
pub(super) fn issue_links_editor(window: &mut Window, cx: &mut App) -> gpui_kit::AnyElement {
    let text = pending_text("issue-links", cx)
        .unwrap_or_else(|| issue_links_text(&display(cx).issue_links).into());
    let state = window.use_keyed_state("issue-links", cx, {
        let text = text.clone();
        move |window, cx| {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(3, 8)
                    .placeholder("PROJ-\\d+ https://example.atlassian.net/browse/$0")
                    .default_value(text)
            });
            let subscription =
                cx.subscribe(&input, |_, input, event: &InputEvent, cx| match event {
                    InputEvent::Change => {
                        let typed = input.read(cx).value();
                        let text = typed.clone();
                        let write: WriteEdit = std::rc::Rc::new(move |cx| {
                            let links = parse_issue_links(&text);
                            if links != display(cx).issue_links {
                                settings::update_display(cx, |d| d.issue_links = links);
                            }
                            true
                        });
                        pend("issue-links", typed, write, cx);
                    }
                    InputEvent::Blur => write_left("issue-links", cx),
                    _ => {}
                });
            // another page shown takes the field away without a blur
            cx.on_release(|_, cx| write_left("issue-links", cx))
                .detach();
            IssueLinksEditor {
                input,
                _subscription: subscription,
            }
        }
    });
    let input = state.read(cx).input.clone();
    let invalid: Vec<String> = display(cx)
        .issue_links
        .iter()
        .filter(|link| regex::Regex::new(&link.pattern).is_err())
        .map(|link| link.pattern.clone())
        .collect();
    let danger = cx.theme().danger;
    v_flex()
        .w_full()
        .gap_1()
        .child(Textarea::new(&input).small())
        .when(!invalid.is_empty(), |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(danger)
                    .child(format!("Not a regular expression: {}", invalid.join(", "))),
            )
        })
        .into_any_element()
}

fn issue_links_text(links: &[IssueLink]) -> String {
    links
        .iter()
        .map(|link| format!("{} {}", link.pattern, link.url))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Lines of `pattern url`; a line without both is left out.
fn parse_issue_links(text: &str) -> Vec<IssueLink> {
    text.lines()
        .filter_map(|line| {
            let (pattern, url) = line.trim().split_once(char::is_whitespace)?;
            let url = url.trim();
            (!pattern.is_empty() && !url.is_empty()).then(|| IssueLink {
                pattern: pattern.to_owned(),
                url: url.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_link_rules_read_one_a_line() {
        let links = parse_issue_links(
            "MELON-\\d+ https://jira.example.com/browse/$0\n\n  #(\\d+)   https://github.com/o/r/issues/$1 \nlonely",
        );
        assert_eq!(
            links,
            vec![
                IssueLink {
                    pattern: "MELON-\\d+".into(),
                    url: "https://jira.example.com/browse/$0".into()
                },
                IssueLink {
                    pattern: "#(\\d+)".into(),
                    url: "https://github.com/o/r/issues/$1".into()
                },
            ]
        );
        assert_eq!(parse_issue_links(&issue_links_text(&links)), links);
    }

    /// A setting that can or cannot be written, its field on the first of two
    /// pages.
    #[derive(Clone, Default)]
    struct Setting {
        value: std::rc::Rc<std::cell::RefCell<String>>,
        writable: std::rc::Rc<std::cell::Cell<bool>>,
        tries: std::rc::Rc<std::cell::Cell<u32>>,
    }

    impl Render for Setting {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let page = |title: &'static str, item| {
                SettingPage::new(title).group(SettingGroup::new().item(item))
            };
            let (read, setting) = (self.value.clone(), self.clone());
            let field = committed_input(
                "a-field",
                move |_| read.borrow().clone(),
                move |typed, _| {
                    setting.tries.set(setting.tries.get() + 1);
                    if setting.writable.get() {
                        *setting.value.borrow_mut() = typed;
                    }
                    setting.writable.get()
                },
            );
            let links = SettingField::render(|_, window, cx| {
                div()
                    .debug_selector(|| "links".into())
                    .w_64()
                    .child(issue_links_editor(window, cx))
            });
            let other = SettingField::render(|_, _, _| {
                div().debug_selector(|| "other".into()).child("other")
            });
            div().size_full().child(
                Pages::new("pages")
                    .sidebar_width(px(220.))
                    .page(
                        page("One", SettingItem::new("Field", field))
                            .group(SettingGroup::new().item(SettingItem::new("Links", links))),
                    )
                    .page(page("Two", SettingItem::new("Other", other))),
            )
        }
    }

    fn open_pages(
        setting: &Setting,
        cx: &mut gpui::TestAppContext,
    ) -> &'static mut gpui::VisualTestContext {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::install(cx);
            cx.set_global(settings::Settings::load(Default::default()));
        });
        let shown = setting.clone();
        let window = cx.add_window(move |window, cx| {
            let view = cx.new(|_| shown);
            gpui_kit::base::Root::new(view, window, cx)
        });
        let cx = gpui::VisualTestContext::from_window(window.into(), cx).into_mut();
        activate(cx);
        cx
    }

    fn activate(cx: &mut gpui::VisualTestContext) {
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
    }

    fn click(field: &'static str, cx: &mut gpui::VisualTestContext) {
        let field = cx.debug_bounds(field).expect("the field");
        cx.simulate_click(field.center(), Default::default());
    }

    /// Shows the page that has `shown`. The sidebar's entries have no name to
    /// find them by: down its side.
    fn go_to(shown: &'static str, cx: &mut gpui::VisualTestContext) {
        for y in (60..200).step_by(8) {
            cx.simulate_click(gpui_kit::point(px(60.), px(y as f32)), Default::default());
            cx.run_until_parked();
            if cx.debug_bounds(shown).is_some() {
                return;
            }
        }
        panic!("no page with {shown}");
    }

    /// An edit that could not be written stays in its field, its page left
    /// and come back to, and is what Enter writes then. Going to another
    /// window or page and back does not try it again.
    #[gpui::test]
    fn a_refused_edit_stays_in_its_field(cx: &mut gpui::TestAppContext) {
        let setting = Setting::default();
        let cx = open_pages(&setting, cx);
        click("a-field", cx);
        cx.simulate_input("new");
        cx.simulate_keystrokes("enter");
        assert_eq!(setting.tries.get(), 1);

        for _ in 0..3 {
            cx.deactivate_window();
            activate(cx);
        }
        assert_eq!(setting.tries.get(), 1, "not tried as the window is left");

        go_to("other", cx);
        go_to("a-field", cx);
        assert_eq!(setting.tries.get(), 1, "not tried as the page is left");
        setting.writable.set(true);
        click("a-field", cx);
        cx.simulate_keystrokes("end");
        cx.simulate_input("er");
        cx.simulate_keystrokes("enter");
        assert_eq!(*setting.value.borrow(), "newer");
        assert!(cx.update(|_, cx| pending_text("a-field", cx).is_none()));
    }

    /// What is typed is written as another page is shown: quitting from the
    /// main window then loses nothing.
    #[gpui::test]
    fn leaving_the_page_writes_its_fields(cx: &mut gpui::TestAppContext) {
        let setting = Setting::default();
        setting.writable.set(true);
        let cx = open_pages(&setting, cx);
        click("a-field", cx);
        cx.simulate_input("new");
        go_to("other", cx);
        assert_eq!(*setting.value.borrow(), "new");

        go_to("links", cx);
        click("links", cx);
        cx.simulate_input("A-1 https://example.com");
        assert!(cx.update(|_, cx| display(cx).issue_links.is_empty()));
        go_to("other", cx);
        let links = cx.update(|_, cx| issue_links_text(&display(cx).issue_links));
        assert_eq!(links, "A-1 https://example.com");
        assert_eq!(setting.tries.get(), 1);
    }
}
