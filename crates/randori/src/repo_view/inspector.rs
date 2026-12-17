//! The inspector (selected revision, description editor, changed files) and the
//! changes panel (diff of the selected file).

use gpui_kit::component::ElementExt as _;

use super::included::Inclusion;
use super::*;
use crate::harness_mark::HarnessMark as _;

impl RepoView {
    pub(super) fn render_inspector(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(compare) = &self.compare {
            return self.render_comparison(compare, cx);
        }
        // the working copy as the next commit: a message, and its changes
        // with a box each for whether the commit includes it
        let commit_mode = self.commit_mode();
        let commit_box = commit_mode.then(|| self.render_commit_box(cx));
        // under the description, read-only or edited (the commit box has its
        // own)
        let which = match &self.inspected.detail {
            Some(detail) if detail.header.is_immutable => message::MessageBox::ReadOnly,
            _ => message::MessageBox::Description,
        };
        let mut handle = (!commit_mode).then(|| self.render_message_handle(which, cx));
        let theme = cx.theme();
        let Some(detail) = &self.inspected.detail else {
            return v_flex()
                .size_full()
                .bg(theme.sidebar)
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(if self.inspected.loading {
                    Spinner::new().into_any_element()
                } else {
                    "Select a revision".into_any_element()
                })
                .into_any_element();
        };
        let header = &detail.header;
        let mut lines = header.description.lines.iter().map(String::as_str);
        let subject = lines.next().filter(|line| !line.trim().is_empty());
        let body: String = lines.collect::<Vec<_>>().join("\n").trim().to_owned();
        let (additions, deletions) = detail.files.iter().fold((0, 0), |(a, d), file| {
            (a + file.additions, d + file.deletions)
        });
        let refs = ref_chips(&header.refs);
        // what is being written, for an editable revision; what is saved otherwise
        let description_text = if header.is_immutable {
            header.description.lines.join("\n")
        } else {
            self.description.editor.text(cx)
        };
        let issues = crate::issue_links::find(&description_text, cx);
        let subject_limits = settings::get(cx).display.subject_limits;

        let primary = theme.primary;
        let fact = |label: &'static str, value: AnyElement| {
            v_flex()
                .gap_0p5()
                .min_w_0()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
                .child(div().text_sm().min_w_0().truncate().child(value))
        };

        let message_lines = self.message_lines(cx) as f32;
        // the revision above, its description in a box of its own height
        // (as GitKraken's, `message_lines`); the files below take the rest,
        // at least 10rem. A window too low for both scrolls the revision.
        let top = v_flex()
            .id("inspector")
            .min_h_0()
            .flex_shrink(1.)
            .overflow_y_scroll()
            .track_scroll(&self.inspector_scroll)
            .child(
                v_flex()
                    .px_4()
                    .pt_4()
                    .pb_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    // the change id as a label, GitKraken's "commit: b8daab": the
                    // description below is what the panel is about
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("change")
                            .child(
                                h_flex()
                                    .font_family(theme.mono_font_family.clone())
                                    .child(
                                        div()
                                            .font_semibold()
                                            .text_color(theme.primary)
                                            .child(header.id.change.prefix.clone()),
                                    )
                                    .child(
                                        header.id.change.rest.chars().take(6).collect::<String>(),
                                    ),
                            )
                            .child(div().flex_1())
                            .when(header.is_working_copy, |this| {
                                // another workspace's is named: GG marks every one
                                this.child(Tag::primary().small().child(
                                    match &header.working_copy_of {
                                        Some(name) => format!("Working copy of {name}"),
                                        None => "Working copy".to_owned(),
                                    },
                                ))
                            })
                            .when(header.has_conflict, |this| {
                                this.child(Tag::danger().small().child("Conflict"))
                            })
                            .when(header.is_immutable, |this| {
                                this.child(
                                    div()
                                        .id("immutable")
                                        .child(
                                            gpui_kit::component::Icon::new(IconName::Lock).xsmall(),
                                        )
                                        .tooltip(|window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new("Immutable")
                                                .build(window, cx)
                                        }),
                                )
                            }),
                    )
                    // Immutable history is read-only; anything else is described in place.
                    .when(header.is_immutable, |this| {
                        this.child(match subject {
                            Some(subject) => {
                                div().text_base().font_medium().child(subject.to_owned())
                            }
                            None => div()
                                .text_base()
                                .italic()
                                .text_color(theme.muted_foreground)
                                .child("(no description set)"),
                        })
                        // a long description scrolls in its box, the files
                        // keeping their room
                        .when(!body.is_empty(), |this| {
                            let line = message::LINE_REMS;
                            this.child(
                                v_flex()
                                    .relative()
                                    .max_h(gpui_kit::rems(line * message_lines))
                                    .child(
                                        div()
                                            .id("message-body")
                                            .flex_shrink(1.)
                                            .min_h_0()
                                            .overflow_y_scroll()
                                            .track_scroll(&self.message_scroll)
                                            .text_sm()
                                            .line_height(gpui_kit::rems(line))
                                            .text_color(theme.muted_foreground)
                                            .child(body.clone()),
                                    )
                                    .child(Scrollbar::vertical(&self.message_scroll)),
                            )
                            .children(handle.take())
                        })
                    })
                    // the working copy's description is the next commit's message
                    .children(commit_box)
                    .when(!header.is_immutable && !commit_mode, |this| {
                        let dirty = self.description_dirty(cx);
                        this.child(self.description.editor.render(subject_limits, cx))
                            .children(handle.take())
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(if dirty {
                                                "Unsaved · ⌘↩ to save"
                                            } else {
                                                "Press D to edit"
                                            }),
                                    )
                                    .child(
                                        Button::new("save-description")
                                            .small()
                                            .label("Save")
                                            .when(dirty, |button| button.primary())
                                            .disabled(!dirty || !self.busy.is_empty())
                                            .on_click(cx.listener(|view, _, window, cx| {
                                                view.save_description(window, cx)
                                            })),
                                    ),
                            )
                    })
                    // issue keys of the description, by Settings' issue link rules
                    .when(!issues.is_empty(), |this| {
                        this.child(h_flex().gap_1().flex_wrap().children(
                            issues.into_iter().enumerate().map(|(ix, issue)| {
                                let url = issue.url.clone();
                                Button::new(("issue-link", ix))
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::ExternalLink)
                                    .label(issue.key)
                                    .tooltip(issue.url)
                                    .on_click(move |_, _, cx| cx.open_url(&url))
                            }),
                        ))
                    })
                    .when(!refs.is_empty(), |this| {
                        this.child(
                            h_flex()
                                .gap_1()
                                .flex_wrap()
                                .children(refs.iter().map(|chip| {
                                    Tag::secondary().xsmall().child(chip.name.clone())
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .grid()
                    .grid_cols(2)
                    .gap_x_4()
                    .gap_y_3()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(fact(
                        "Author",
                        header.author.name.clone().into_any_element(),
                    ))
                    .child(fact(
                        "Date",
                        header
                            .author
                            .timestamp
                            .format("%Y-%m-%d %H:%M")
                            .to_string()
                            .into_any_element(),
                    ))
                    // the commit id copies, as GitKraken's SHA does; a parent
                    // goes to its row
                    .child(fact(
                        "Commit",
                        div()
                            .id("commit-id")
                            .font_family(theme.mono_font_family.clone())
                            .cursor_pointer()
                            .hover(|style| style.text_color(primary))
                            .child(
                                header.id.commit.prefix.clone()
                                    + &header.id.commit.rest[..6.min(header.id.commit.rest.len())],
                            )
                            .tooltip(|window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new("Copy commit ID")
                                    .build(window, cx)
                            })
                            .on_click(
                                cx.listener(|view, _, _, cx| view.copy_inspected_commit_id(cx)),
                            )
                            .into_any_element(),
                    ))
                    .child(fact(
                        "Parents",
                        if detail.parent_ids.is_empty() {
                            div()
                                .font_family(theme.mono_font_family.clone())
                                .child("none")
                                .into_any_element()
                        } else {
                            h_flex()
                                .gap_2()
                                .font_family(theme.mono_font_family.clone())
                                .children(detail.parents.iter().enumerate().map(|(n, label)| {
                                    div()
                                        .id(("parent", n))
                                        .cursor_pointer()
                                        .hover(|style| style.text_color(primary))
                                        .child(label.clone())
                                        .tooltip(|window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(
                                                "Go to parent",
                                            )
                                            .build(window, cx)
                                        })
                                        .on_click(cx.listener(move |view, _, window, cx| {
                                            view.go_to_parent(n, window, cx)
                                        }))
                                }))
                                .into_any_element()
                        },
                    )),
            );
        let files_header = h_flex()
            .h_10()
            .flex_none()
            .px_4()
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            // every file in the commit, or none
            .when(commit_mode && detail.has_changes(), |this| {
                let all = self.next_commit.included.all_files(&detail.files);
                this.child(
                    inclusion_box(
                        "include-all",
                        all,
                        if all == Inclusion::All {
                            "Leave every change out of the commit"
                        } else {
                            "Include every change in the commit"
                        },
                        theme,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.include_all(all != Inclusion::All, cx)
                    })),
                )
            })
            .child(div().text_sm().font_medium().child("Changed files"))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(detail.files.len().to_string()),
            )
            .when(self.inspected.marked.len() > 1, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("· {} picked", self.inspected.marked.len())),
                )
            })
            .child(div().flex_1())
            .when(detail.conflicts > 0, |this| {
                this.child(
                    Tag::danger()
                        .xsmall()
                        .child(format!("{} conflicts", detail.conflicts)),
                )
            })
            .child(
                div()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(count_color(
                        additions,
                        theme.success,
                        theme.muted_foreground,
                    ))
                    .child(format!("+{additions}")),
            )
            .child(
                div()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(count_color(deletions, theme.danger, theme.muted_foreground))
                    .child(format!("−{deletions}")),
            );
        v_flex()
            .size_full()
            .min_h_0()
            .bg(theme.sidebar)
            // the message box's handle, wherever the pointer goes
            .on_drag_move(cx.listener(
                |view, event: &gpui_kit::DragMoveEvent<message::MessageResize>, window, cx| {
                    view.drag_message(event, window, cx)
                },
            ))
            .child(
                v_flex()
                    .relative()
                    .flex_shrink(1.)
                    .min_h_0()
                    .child(top)
                    .child(Scrollbar::vertical(&self.inspector_scroll)),
            )
            .child(files_header)
            .children(self.render_merge_base(cx))
            .child(self.render_inspector_files(cx))
            .into_any_element()
    }

    /// Under an immutable merge's file header: what its files are counted
    /// from, and a switch to the other way (`merge_from_first_parent`).
    fn render_merge_base(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let detail = self.inspected.detail.as_ref()?;
        if !detail.header.is_immutable || detail.parent_ids.len() < 2 {
            return None;
        }
        let theme = cx.theme();
        let first_parent = detail.from_first_parent;
        let (note, switch) = if first_parent {
            let parent = detail.parents.first().cloned().unwrap_or_default();
            (
                format!("Changes from the first parent, {parent}"),
                "Merge only",
            )
        } else {
            (
                "Changes the merge itself makes".to_owned(),
                "From first parent",
            )
        };
        Some(
            h_flex()
                .flex_none()
                .px_4()
                .pb_2()
                .gap_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(div().flex_1().min_w_0().truncate().child(note))
                .child(
                    div()
                        .id("merge-base")
                        .flex_none()
                        .cursor_pointer()
                        .text_color(theme.primary)
                        .hover(|style| style.underline())
                        .child(switch)
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(if first_parent {
                                "Show only what the merge changes from its parents merged, as jj diff"
                            } else {
                                "Show everything the merge brought in from its other parents"
                            })
                            .build(window, cx)
                        })
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.set_merge_own_changes(first_parent, cx)
                        })),
                )
                .into_any_element(),
        )
    }

    /// Enter in the revisions: the keys go to the selected revision's files,
    /// the file shown kept. Nothing while it loads, or with no file listed
    /// (all files list some a revision does not change).
    pub(super) fn enter_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // a comparison's files are not the revision's, which are not drawn
        if self.inspected.loading || self.compare.is_some() {
            return;
        }
        if self.inspector_rows(cx).is_empty() {
            return;
        }
        // the first changed file, as a revision shows first; not a file
        // above it it does not change
        if self.inspected.file.is_none() && self.inspected.unchanged.is_none() {
            let first = self.first_changed(cx);
            self.select_file(first, cx);
        }
        self.files_focus.focus(window, cx);
        // the files can be under a long description, out of view
        self.scroll_file_into_view(cx);
    }

    /// ↑↓ in the changed files: the next or previous file shown, as a plain
    /// click shows it (the full view follows), and scrolled into view.
    pub(super) fn step_file(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.inspected.marked.clear();
        self.step_through_files(delta, cx);
    }

    /// The commit message box of the working copy's inspector, with Commit:
    /// the changes included, or every one when none is.
    fn render_commit_box(&self, cx: &mut Context<Self>) -> AnyElement {
        let handle = self.render_message_handle(message::MessageBox::Commit, cx);
        let theme = cx.theme();
        let files = self
            .inspected
            .detail
            .as_ref()
            .map_or(&[][..], |detail| &detail.files[..]);
        let included = &self.next_commit.included;
        let typed = !self.next_commit.message.text(cx).is_empty();
        let everything = included.is_empty() || included.all_files(files) == Inclusion::All;
        let nothing = !self
            .inspected
            .detail
            .as_ref()
            .is_some_and(Detail::has_changes);
        let hint = if nothing {
            "No changes to commit".to_owned()
        } else if self.next_commit.lines_left_out {
            "Included lines changed and were left out · ⌘↩".to_owned()
        } else if !typed {
            // why Commit is off, and what it will take
            if everything {
                "Type a summary to commit every change".to_owned()
            } else {
                "Type a summary to commit what is included; the rest stays".to_owned()
            }
        } else if included.is_empty() {
            "Nothing included: commits every change · ⌘↩".to_owned()
        } else if included.all_files(files) == Inclusion::All {
            "Commits every change · ⌘↩".to_owned()
        } else {
            "The rest stays in the working copy · ⌘↩".to_owned()
        };
        v_flex()
            .gap_2()
            .child(
                self.next_commit
                    .message
                    .render(settings::get(cx).display.subject_limits, cx),
            )
            .child(handle)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            // up to two lines: cut short, it hid what Commit does
                            .line_clamp(2)
                            .text_xs()
                            .text_color(if self.next_commit.lines_left_out {
                                theme.warning
                            } else {
                                theme.muted_foreground
                            })
                            .child(hint),
                    )
                    // `jj split`: what is included goes, with this message;
                    // the working copy keeps the rest, its description and
                    // its bookmarks
                    .when(!included.is_empty(), |this| {
                        this.child(
                            Button::new("split-included")
                                .harness_mark(|| "split-off")
                                .small()
                                .outline()
                                .label("Split off")
                                .tooltip(
                                    "Split what is included off with this message: the working \
                                     copy keeps the rest, its description and bookmarks (jj split)",
                                )
                                .disabled(!typed || !self.busy.is_empty())
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.split_included(window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new("commit")
                            .small()
                            .primary()
                            .label(if included.is_empty() {
                                "Commit all".to_owned()
                            } else {
                                format!("Commit {}", included.summary(files))
                            })
                            .tooltip(
                                "Commit with this message: the new working copy has what is \
                                 not included (jj commit)",
                            )
                            .disabled(!typed || nothing || !self.busy.is_empty())
                            .on_click(
                                cx.listener(|view, _, window, cx| view.commit_changes(window, cx)),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// The selected lines' buttons for a diff's header (in the working
    /// copy's, include them in the commit or leave them out, else Squash
    /// into parent; and Split off…), or how to get them.
    pub(super) fn render_line_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        let command = self
            .shown_diff_file()
            .and_then(|file| self.line_command(&file));
        let Some(selection) = self.selected_lines() else {
            return div()
                .min_w_0()
                .truncate()
                .map(|mut hint| {
                    hint.style().flex_shrink = Some(8.);
                    hint
                })
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(match command {
                    _ if self.shows_kept_conflict() => {
                        "The conflict comes from the parent: resolve it to change the file"
                    }
                    Some(LineCommand::Include) => {
                        "Tick lines, or drag over their numbers, to include them in the commit"
                    }
                    _ => "Drag over line numbers to squash or split lines off",
                })
                .into_any_element();
        };
        let one_hunk = selection.hunks.len() == 1;
        let main = match command {
            Some(LineCommand::Include) => {
                let all_in = self.selected_lines_included();
                Button::new("include-lines")
                    .harness_mark(|| "include-lines")
                    .small()
                    .outline()
                    .icon(if all_in {
                        IconName::Minus
                    } else {
                        IconName::Plus
                    })
                    .label(if all_in {
                        "Leave lines out"
                    } else {
                        "Include lines"
                    })
                    .tooltip(if all_in {
                        "Leave the selected lines out of the commit"
                    } else {
                        "Include the selected lines in the commit"
                    })
                    .on_click(cx.listener(|view, _, _, cx| view.toggle_selected_lines(cx)))
            }
            _ => Button::new("squash-lines")
                .small()
                .outline()
                .icon(IconName::ArrowDownToLine)
                .label("Squash into parent")
                .disabled(!one_hunk || selection.parent.is_none())
                .tooltip(if one_hunk {
                    "Move the selected lines into the parent revision"
                } else {
                    "Select lines in one hunk to squash them"
                })
                .on_click(
                    cx.listener(|view, _, window, cx| view.squash_hunk_into_parent(window, cx)),
                ),
        };
        h_flex()
            .gap_2()
            // a press anywhere else clears the diff's line selection, which
            // these buttons act on
            .keep_text_selection("line-actions")
            .child(main)
            .child(
                Button::new("split-lines")
                    .small()
                    .outline()
                    .icon(IconName::GitCommitHorizontal)
                    .label("Split off…")
                    .tooltip("Split the selected lines into a new commit")
                    .on_click(
                        cx.listener(|view, _, window, cx| view.prompt_split_lines(window, cx)),
                    ),
            )
            .into_any_element()
    }

    /// What a changed line's button does in `file`'s diff: in the working
    /// copy's, include it in the commit or leave it out, elsewhere squash it
    /// into the parent. `None` where the revision cannot be rewritten.
    pub(super) fn line_command(&self, file: &super::lines::ShownFile) -> Option<LineCommand> {
        if file.immutable {
            return None;
        }
        match (self.includes_lines(file), &file.parent) {
            (true, _) => Some(LineCommand::Include),
            (false, Some(_)) => Some(LineCommand::Squash),
            (false, None) => None,
        }
    }

    /// `diff` with a button beside each changed line of `file`. In the
    /// working copy's it is the line's box in the commit, ticked while the
    /// commit includes the line; elsewhere it shows while the pointer is on
    /// the line, and squashes the line into the parent.
    pub(super) fn with_line_buttons(
        &self,
        diff: gpui_kit::component::diff::Diff,
        file: &super::lines::ShownFile,
        cx: &mut Context<Self>,
    ) -> gpui_kit::component::diff::Diff {
        use gpui_kit::component::diff::{DiffGutterMarker, DiffLinePosition, DiffSide};
        let Some(command) = self.line_command(file) else {
            return diff;
        };
        let included = &self.next_commit.included;
        let markers = changed_line_positions(file.hunks)
            .into_iter()
            .enumerate()
            .map(|(ix, (side, line))| {
                let label = match command {
                    LineCommand::Include if included.line(&file.path.repo_path, (side, line)) => {
                        "Leave this line out of the commit"
                    }
                    LineCommand::Include => "Include this line in the commit",
                    LineCommand::Squash => "Squash this line into the parent",
                };
                let side = match side {
                    Side::Original => DiffSide::Original,
                    Side::Modified => DiffSide::Modified,
                };
                DiffGutterMarker::new(
                    ("line-command", ix),
                    DiffLinePosition::new(file.diff_path.clone(), side, line),
                )
                .with_label(label)
            });
        let owner = cx.entity().downgrade();
        let path = file.path.repo_path.clone();
        let picked: std::collections::HashSet<(Side, usize)> = match command {
            LineCommand::Include => changed_line_positions(file.hunks)
                .into_iter()
                .filter(|&key| included.line(&path, key))
                .collect(),
            LineCommand::Squash => Default::default(),
        };
        diff.gutter_markers(markers)
            .render_gutter_marker(move |marker, _, cx| {
                let side = super::lines::side_of(marker.position().side());
                let line = marker.position().line();
                let owner = owner.clone();
                match command {
                    LineCommand::Include => {
                        let state = if picked.contains(&(side, line)) {
                            Inclusion::All
                        } else {
                            Inclusion::Nothing
                        };
                        div()
                            .harness_mark(move || {
                                let side = match side {
                                    Side::Original => "old",
                                    Side::Modified => "new",
                                };
                                format!("line:{side}:{line}")
                            })
                            .child(
                                inclusion_box(
                                    marker.id().clone(),
                                    state,
                                    marker.label().clone(),
                                    cx.theme(),
                                )
                                .on_click(move |_, _, cx| {
                                    let _ = owner.update(cx, |view, cx| {
                                        view.toggle_lines((side, line), (side, line), cx)
                                    });
                                }),
                            )
                    }
                    LineCommand::Squash => div()
                        .invisible()
                        .group_hover("diff-line", |style| style.visible())
                        .child(
                            Button::new(marker.id().clone())
                                .xsmall()
                                .success()
                                .icon(IconName::Plus)
                                .tooltip(marker.label().clone())
                                .on_click(move |_, window, cx| {
                                    let _ = owner.update(cx, |view, cx| {
                                        view.squash_line(side, line, window, cx)
                                    });
                                }),
                        ),
                }
            })
    }

    pub(super) fn render_changes(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut styled = split_diff::styled_diff(&self.diff, cx).line_number(true);
        if let Some(file) = self.shown_diff_file() {
            styled = self.with_line_buttons(styled, &file, cx);
        }
        let diff = self.split_diff("changes-split", styled, &self.diff, cx);
        let theme = cx.theme();
        let comparing = self.compare.is_some();
        let file = if comparing {
            self.compared_file()
        } else {
            self.inspected
                .file
                .and_then(|ix| self.inspected.detail.as_ref()?.files.get(ix))
        };
        // a file the revision does not change, its text
        let unchanged = self.inspected.unchanged.as_ref().filter(|_| !comparing);
        let loading = match &self.compare {
            Some(compare) => compare.loading && compare.detail.is_none(),
            None => {
                (self.inspected.loading && self.inspected.detail.is_none())
                    || unchanged.is_some_and(|shown| shown.loading)
            }
        };
        let note = unchanged.and_then(|shown| shown.note.clone());
        let body = if loading {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(Spinner::new())
                .into_any_element()
        } else if let Some(note) = note {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(note)
                .into_any_element()
        } else if file.is_none() && unchanged.is_none() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("No changes")
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                // Fill the panel: without wrapping the diff would otherwise shrink to
                // its longest line and clip the file header of a short file.
                .child(diff)
                .into_any_element()
        };

        v_flex()
            .size_full()
            .min_h_0()
            .child(
                h_flex()
                    .h_10()
                    .px_4()
                    .gap_3()
                    .flex_none()
                    .bg(theme.list_head)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().text_sm().font_medium().child("Changes"))
                    .when_some(unchanged, |this, shown| {
                        this.child(
                            div()
                                .flex_shrink_0()
                                .max_w(gpui_kit::rems(16.))
                                // cut at the start, the name staying
                                .truncate()
                                .text_ellipsis_start()
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .child(shown.path.clone()),
                        )
                        .child(Tag::secondary().xsmall().child("Unchanged"))
                    })
                    .when_some(file, |this, file| {
                        // the file keeps up to 16rem, cut at its start so the
                        // name stays; the hint after it gives way first
                        this.child(
                            div()
                                .flex_shrink_0()
                                .max_w(gpui_kit::rems(16.))
                                .truncate()
                                .text_ellipsis_start()
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .child(file.path.clone()),
                        )
                    })
                    .child(div().flex_1())
                    .when(
                        file.is_some() && !comparing && !self.detail_is_immutable(),
                        |this| this.child(self.render_line_actions(cx)),
                    )
                    .child(
                        TabBar::new("diff-mode")
                            .segmented()
                            .xsmall()
                            .selected_index(if self.diff_mode == DiffMode::Split {
                                1
                            } else {
                                0
                            })
                            .on_click(cx.listener(|view, ix: &usize, _, cx| {
                                view.set_diff_mode(
                                    if *ix == 1 {
                                        DiffMode::Split
                                    } else {
                                        DiffMode::Unified
                                    },
                                    cx,
                                )
                            }))
                            .child("Unified")
                            .child("Split"),
                    )
                    // the full view is a revision's file, not a comparison's
                    .when(file.is_some() && !comparing, |this| {
                        this.child(
                            Button::new("open-full-view")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Maximize2)
                                .tooltip("Full view: diff, file, blame and history (⇧⌘D)")
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.open_focus(FocusTab::Diff, false, window, cx)
                                })),
                        )
                    }),
            )
            .child(body)
            .into_any_element()
    }
}

/// A file's name and, when `dir` is shown, its folder after it, dimmed: one
/// line, as every row of a file list is as high as the others. Narrow, the
/// folder gives way first, cut at its start so the folders nearest the file
/// stay (`…/src/pages`), as GitKraken's; the name is cut only when it alone
/// does not fit. Hovered, it shows the whole `path` when the file is in a
/// folder.
pub(super) fn file_label(
    path: &SharedString,
    name: &SharedString,
    dir: &SharedString,
    show_dir: bool,
    color: gpui_kit::Hsla,
    theme: &gpui_kit::component::Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let tip = path.clone();
    h_flex()
        .id(SharedString::from(format!("file-label:{path}")))
        .flex_1()
        .min_w_0()
        .gap_2()
        // the name never shrinks for the folder: a shrink shared by weight
        // would still take a fraction of a point from it, and cut it. At
        // most the label's width, it is cut only when it alone is wider.
        .child(
            div()
                .flex_shrink_0()
                .max_w_full()
                .truncate()
                .text_sm()
                .text_color(color)
                .child(name.clone()),
        )
        .when(show_dir && !dir.is_empty(), |this| {
            this.child(
                div()
                    .min_w_0()
                    .flex_shrink(1.)
                    .truncate()
                    .text_ellipsis_start()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(dir.clone()),
            )
        })
        // a file at the top shows its whole path already
        .when(path != name, |this| {
            this.tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
            })
        })
}

/// What a changed file's row shows: its change letter, name and (when
/// `show_dir`) directory, and its added and removed lines.
pub(super) fn file_summary(
    file: &FileItem,
    show_dir: bool,
    theme: &gpui_kit::component::Theme,
) -> gpui_kit::Div {
    let (letter, color) = match file.kind {
        ChangeKind::Added => ("A", theme.success),
        ChangeKind::Deleted => ("D", theme.danger),
        ChangeKind::Modified => ("M", theme.warning),
        ChangeKind::None => ("·", theme.muted_foreground),
    };
    h_flex()
        .w_full()
        .min_w_0()
        .gap_3()
        .child(
            div()
                .w_3()
                .flex_none()
                .text_xs()
                .font_semibold()
                .font_family(theme.mono_font_family.clone())
                .text_color(if file.has_conflict {
                    theme.danger
                } else {
                    color
                })
                .child(letter),
        )
        .child(file_label(
            &file.path,
            &file.name,
            &file.dir,
            show_dir,
            theme.foreground,
            theme,
        ))
        .child(
            h_flex()
                .flex_none()
                .gap_2()
                .text_xs()
                .font_family(theme.mono_font_family.clone())
                .child(
                    div()
                        .w_8()
                        .flex()
                        .justify_end()
                        .text_color(count_color(
                            file.additions,
                            theme.success,
                            theme.muted_foreground,
                        ))
                        .child(format!("+{}", file.additions)),
                )
                .child(
                    div()
                        .w_8()
                        .flex()
                        .justify_end()
                        .text_color(count_color(
                            file.deletions,
                            theme.danger,
                            theme.muted_foreground,
                        ))
                        .child(format!("−{}", file.deletions)),
                ),
        )
}

/// What the buttons beside a diff's changed lines do (see
/// [`RepoView::line_command`]).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LineCommand {
    /// Include the line in the next commit, or leave it out.
    Include,
    Squash,
}

/// A box for whether the commit includes a file or a line: empty, ticked,
/// or (for a file some of whose lines are in) with a dash, as a checkbox
/// shows a mixed state.
pub(super) fn inclusion_box(
    id: impl Into<gpui_kit::ElementId>,
    state: Inclusion,
    tooltip: impl Into<SharedString>,
    theme: &gpui_kit::component::Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let on = state != Inclusion::Nothing;
    let tooltip = tooltip.into();
    div()
        .id(id)
        .tooltip(move |window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(tooltip.clone()).build(window, cx)
        })
        // as a button's press: the keyboard stays where it was (D still
        // goes to the message), and no text selection starts
        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            gpui_kit::component::GlobalState::suppress_text_selection(cx);
        })
        .flex_none()
        .size_4()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme.radius / 2.)
        .border_1()
        .border_color(if on { theme.primary } else { theme.input })
        .when(on, |this| this.bg(theme.primary))
        .cursor_pointer()
        .when(!on, |this| {
            this.hover(|style| style.border_color(theme.ring))
        })
        .when(on, |this| {
            this.child(
                gpui_kit::component::Icon::new(if state == Inclusion::All {
                    IconName::Check
                } else {
                    IconName::Minus
                })
                .xsmall()
                .text_color(theme.primary_foreground),
            )
        })
}
