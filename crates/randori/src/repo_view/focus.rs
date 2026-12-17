//! The full view of one file, GitKraken style: it takes the place of the
//! revision list and the diff. Diff (with discard and squash on every hunk),
//! the whole file, blame, the file's history beside them, and for a
//! conflicted file its conflicts to resolve.

use gg_lib::messages::mutations::{FileResolution, ResolveFile};
use gg_lib::messages::queries::{FileAnnotation, FileContent};
use gpui_kit::component::diff::{
    DiffAnnotation, DiffConflict, DiffConflictResolution, DiffLinePosition, DiffSide,
};

use super::lines::ShownFile;
use super::*;

/// Revisions the history lists at most.
const HISTORY_LIMIT: usize = 500;
/// Key context of the full view; Esc closes it.
pub(super) const FOCUS_CONTEXT: &str = "RandoriFocus";

#[derive(Clone, Copy, PartialEq)]
pub(super) enum FocusTab {
    Diff,
    File,
    Blame,
    /// A conflicted file's conflicts, a side chosen for each (two-sided
    /// conflicts only), written into the revision as `jj resolve -r` does.
    Resolve,
}

/// Loading state of one part of the view.
struct BlameBlock {
    rev: RevHeader,
    change: SharedString,
    summary: SharedString,
    author: SharedString,
    email: SharedString,
    time: SharedString,
}

struct BlameLine {
    text: SharedString,
    block: usize,
    /// First line of its block, where the block's revision is shown.
    first: bool,
}

pub(super) struct FileFocus {
    pub(super) tab: FocusTab,
    pub(super) path: TreePath,
    name: SharedString,
    dir: SharedString,
    /// The revision shown; picking one in the history changes it.
    pub(super) rev: RevHeader,
    /// First parent of `rev`, the other side of a hunk action.
    parent: Option<RevId>,
    /// The revision the view opened on; the history is its ancestors'.
    base: RevId,
    pub(super) show_history: bool,
    pub(super) diff: Entity<DiffState>,
    /// `path`'s hunks in `rev`, for discard and squash.
    hunks: Vec<ChangeHunk>,
    /// Lines selected in the diff, for Squash into parent and Split off.
    pub(super) selection: Option<gpui_kit::component::diff::DiffLineRange>,
    diff_load: Load,
    file: Entity<DiffState>,
    file_load: Option<Load>,
    blame: Rc<(Vec<BlameBlock>, Vec<BlameLine>)>,
    blame_load: Option<Load>,
    blame_scroll: UniformListScrollHandle,
    history: Rc<Vec<(RevHeader, RowData)>>,
    history_load: Option<Load>,
    /// Whether `path` is in conflict in `rev`, and whether `rev` keeps that
    /// conflict from its parent, unchanged (`FileItem::is_change`).
    conflicted: bool,
    kept: bool,
    /// `path`'s conflicts in `rev` to choose from (Resolve).
    pub(super) resolve: Entity<DiffState>,
    resolve_load: Option<Load>,
    /// Why the conflicts cannot be saved as text (`FileContent::unwritable`):
    /// only a side's whole file is taken.
    resolve_unwritable: Option<SharedString>,
    /// What `resolve` was read from (change id, path, text): read again the
    /// same (the working copy snapshotted, another file changed), the sides
    /// chosen stay.
    resolve_read: Option<(String, String, String)>,
    /// Where a kept conflict began: the nearest revision before `rev` that
    /// changed the file, in conflict.
    origin: Option<RevHeader>,
    pub(super) handle: FocusHandle,
    _tasks: Vec<Task<()>>,
    _diff_events: gpui_kit::Subscription,
    _resolve_events: gpui_kit::Subscription,
}

impl RepoView {
    /// Opens the full view of the selected file in the selected revision.
    pub(super) fn open_focus(
        &mut self,
        tab: FocusTab,
        history: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.inspected.detail.as_ref() else {
            return;
        };
        let Some(file) = self.inspected.file.and_then(|ix| detail.files.get(ix)) else {
            return;
        };
        let rev = detail.header.clone();
        let mode = self.diff_mode;
        let diff = cx.new(|cx| DiffState::new([], cx).with_mode(mode));
        // its line selection, as the inspector's diff keeps its own
        let diff_events = cx.subscribe(&diff, |view: &mut Self, _, event: &DiffEvent, cx| {
            let Some(focus) = view.center.file_mut() else {
                return;
            };
            match event {
                DiffEvent::SelectionEnded(range) => focus.selection = Some(range.clone()),
                DiffEvent::SelectionChanged(None) => focus.selection = None,
                _ => return,
            }
            cx.notify();
        });
        let file_state = cx.new(|cx| DiffState::new([], cx).with_context_lines(None));
        let resolve = cx.new(|cx| DiffState::new([], cx).with_context_lines(None));
        // a side chosen: the count and Save in the header follow
        let resolve_events = cx.subscribe(&resolve, |_: &mut Self, _, event: &DiffEvent, cx| {
            if matches!(event, DiffEvent::ConflictResolved(..)) {
                cx.notify();
            }
        });
        let handle = cx.focus_handle();
        let mut focus = FileFocus {
            tab,
            path: file.tree_path.clone(),
            name: file.name.clone(),
            dir: file.dir.clone(),
            parent: detail
                .parent_ids
                .first()
                .cloned()
                .filter(|_| detail.parent_ids.len() == 1),
            base: rev.id.clone(),
            rev,
            show_history: history,
            diff,
            hunks: Vec::new(),
            selection: None,
            diff_load: Load::Loading,
            file: file_state,
            file_load: None,
            blame: Rc::default(),
            blame_load: None,
            blame_scroll: UniformListScrollHandle::new(),
            history: Rc::default(),
            history_load: None,
            conflicted: false,
            kept: false,
            resolve,
            resolve_load: None,
            resolve_unwritable: None,
            resolve_read: None,
            origin: None,
            handle: handle.clone(),
            _tasks: Vec::new(),
            _diff_events: diff_events,
            _resolve_events: resolve_events,
        };
        // the selected revision's detail is loaded already
        show_diff_of(&mut focus, detail, cx);
        self.center = Center::File(Box::new(focus));
        self.load_focus_tab(cx);
        if history {
            self.load_focus_history(cx);
        }
        handle.focus(window, cx);
        cx.notify();
    }

    /// Shows the file selected in the inspector, in the selected revision,
    /// keeping the tab and whether the history is open.
    pub(super) fn retarget_focus(&mut self, cx: &mut Context<Self>) {
        let (Some(focus), Some(detail)) = (self.center.file_mut(), self.inspected.detail.as_ref())
        else {
            return;
        };
        let Some(file) = self.inspected.file.and_then(|ix| detail.files.get(ix)) else {
            return;
        };
        if focus.path.repo_path == file.tree_path.repo_path
            && focus.rev.id.commit.hex == detail.header.id.commit.hex
        {
            return;
        }
        focus.path = file.tree_path.clone();
        focus.name = file.name.clone();
        focus.dir = file.dir.clone();
        focus.base = detail.header.id.clone();
        focus.file_load = None;
        focus.blame_load = None;
        focus.history_load = None;
        focus.resolve_load = None;
        focus.origin = None;
        show_diff_of(focus, detail, cx);
        let history = focus.show_history;
        self.load_focus_tab(cx);
        if history {
            self.load_focus_history(cx);
        }
        cx.notify();
    }

    /// Esc in the full view, or its close button: back a step, to the changed
    /// files it was opened from (to the revisions when the selected one has
    /// none). `close_focus` goes to the revisions, for a jump elsewhere.
    pub(super) fn close_focus_to_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.center.file().is_none() {
            return;
        }
        self.close_focus(window, cx);
        if self
            .inspected
            .detail
            .as_ref()
            .is_some_and(|detail| !detail.files.is_empty())
        {
            self.files_focus.focus(window, cx);
        }
    }

    pub(super) fn close_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.center.file().is_some() {
            self.center = Center::Revisions;
            self.log_focus.focus(window, cx);
            cx.notify();
        }
    }

    fn set_focus_tab(&mut self, tab: FocusTab, cx: &mut Context<Self>) {
        if let Some(focus) = self.center.file_mut() {
            focus.tab = tab;
        }
        self.load_focus_tab(cx);
        cx.notify();
    }

    fn toggle_focus_history(&mut self, cx: &mut Context<Self>) {
        let Some(focus) = self.center.file_mut() else {
            return;
        };
        focus.show_history = !focus.show_history;
        if focus.show_history && focus.history_load.is_none() {
            self.load_focus_history(cx);
        }
        cx.notify();
    }

    /// Shows the file as it is in `rev` (a history or blame pick).
    fn show_focus_rev(&mut self, rev: RevHeader, cx: &mut Context<Self>) {
        let Some(focus) = self.center.file_mut() else {
            return;
        };
        focus.rev = rev;
        focus.parent = None;
        focus.hunks.clear();
        focus.diff_load = Load::Loading;
        focus.file_load = None;
        focus.blame_load = None;
        focus.resolve_load = None;
        focus.origin = None;
        self.load_focus_diff(cx);
        self.load_focus_tab(cx);
        cx.notify();
    }

    /// A click on history row `ix`, away from its ID (the tests').
    #[cfg(test)]
    pub(crate) fn click_history_row(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(header) = self
            .center
            .file()
            .and_then(|focus| focus.history_header(ix))
        else {
            return;
        };
        self.show_focus_rev(header, cx);
    }

    /// Closes the full view and selects `id` among the revisions (a click on
    /// a history or blame revision's ID), widening the log when it does not
    /// have it, as a click on one of the inspector's Parents does. The history
    /// is not read again when only another revision is rewritten, so a commit
    /// it lists may be gone: its change's row is taken then, rather than the
    /// log widened to the old commit.
    pub(super) fn show_in_revisions(
        &mut self,
        id: &RevId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_focus(window, cx);
        let row = self
            .log
            .row_of_commit
            .get(&id.commit.hex)
            .copied()
            .or_else(|| {
                self.log
                    .rows
                    .iter()
                    .position(|row| row.revision.id.change.hex == id.change.hex)
            });
        self.select_or_reveal(id, row, window, cx);
    }

    /// After a reload: follow the shown revision to its rewritten commit (a
    /// hunk was discarded or squashed), or keep it when it did not change.
    pub(super) fn refresh_focus(&mut self, cx: &mut Context<Self>) {
        let Some(focus) = self.center.file() else {
            return;
        };
        let change = focus.rev.id.change.hex.clone();
        let commit = focus.rev.id.commit.hex.clone();
        let Some(row) = self
            .log
            .rows
            .iter()
            .find(|row| row.revision.id.change.hex == change)
        else {
            return;
        };
        if row.revision.id.commit.hex != commit {
            let rev = row.revision.clone();
            if let Some(focus) = self.center.file_mut() {
                focus.history_load = None;
                if focus.base.change.hex == rev.id.change.hex {
                    focus.base = rev.id.clone();
                }
            }
            self.show_focus_rev(rev, cx);
            if self.center.file().is_some_and(|focus| focus.show_history) {
                self.load_focus_history(cx);
            }
        }
    }

    /// The full view's diff again when it shows an immutable merge, whose
    /// files are now counted the other way (`set_merge_own_changes`).
    pub(super) fn reload_merge_focus(&mut self, cx: &mut Context<Self>) {
        let Some(focus) = self.center.file_mut() else {
            return;
        };
        if !focus.rev.is_immutable || focus.rev.parent_ids.len() < 2 {
            return;
        }
        focus.hunks.clear();
        focus.diff_load = Load::Loading;
        self.load_focus_diff(cx);
    }

    /// Whether the full view's diff shows a change: `None` while it loads or
    /// with no full view open (the tests').
    #[cfg(test)]
    pub(crate) fn full_view_changes(&self) -> Option<bool> {
        match &self.center.file()?.diff_load {
            Load::Loading => None,
            Load::Ready(()) => Some(true),
            _ => Some(false),
        }
    }

    fn load_focus_diff(&mut self, cx: &mut Context<Self>) {
        let Some(focus) = self.center.file_mut() else {
            return;
        };
        let set = RevSet {
            from: focus.rev.id.clone(),
            to: focus.rev.id.clone(),
        };
        let asked = focus.key();
        let first_parent = super::merge_from_first_parent(&focus.rev, self.merge_own_changes);
        let worker = self.worker.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    worker
                        .query_revisions_from(set, first_parent)
                        .map(build_detail)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                // a later pick (another revision or file) owns the view now
                let Some(focus) = view.center.file_mut().filter(|focus| focus.key() == asked)
                else {
                    return;
                };
                match result {
                    Ok(Some(detail)) => show_diff_of(focus, &detail, cx),
                    Ok(None) => focus.diff_load = Load::Note("This revision is gone.".into()),
                    Err(err) => focus.diff_load = Load::Failed(format!("{err:#}").into()),
                }
                cx.notify();
            });
        });
        focus._tasks.push(task);
    }

    /// Loads what the current tab needs, once per revision.
    fn load_focus_tab(&mut self, cx: &mut Context<Self>) {
        let Some(focus) = self.center.file_mut() else {
            return;
        };
        let (id, path) = (focus.rev.id.clone(), focus.path.clone());
        let asked = focus.key();
        let worker = self.worker.clone();
        let workspace = self.wd.clone();
        match focus.tab {
            FocusTab::Diff => {}
            FocusTab::File if focus.file_load.is_none() => {
                focus.file_load = Some(Load::Loading);
                let display = path.repo_path.clone();
                focus._tasks.push(cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move { worker.query_file(id, path) })
                        .await;
                    let _ = this.update(cx, |view, cx| {
                        let Some(focus) =
                            view.center.file_mut().filter(|focus| focus.key() == asked)
                        else {
                            return;
                        };
                        focus.file_load = Some(match result {
                            Ok(FileContent { missing: true, .. }) => {
                                Load::Note("The file is not in this revision.".into())
                            }
                            Ok(FileContent { binary: true, .. }) => {
                                Load::Note("Binary file".into())
                            }
                            Ok(content) => {
                                let file = DiffFile::unchanged(display, &content.text);
                                focus
                                    .file
                                    .update(cx, |state, cx| state.set_files([file], cx));
                                Load::Ready(())
                            }
                            Err(err) => Load::Failed(format!("{err:#}").into()),
                        });
                        cx.notify();
                    });
                }));
            }
            FocusTab::Resolve if focus.resolve_load.is_none() => {
                focus.resolve_load = Some(Load::Loading);
                let display = path.repo_path.clone();
                let (history_id, history_path) = (id.clone(), path.clone());
                focus._tasks.push(cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move {
                            let content = worker.query_file(id, path)?;
                            // newest first: the revision itself when it
                            // changes the file, else where its conflict began
                            let history = worker.query_file_history(history_id, history_path, 2)?;
                            anyhow::Ok((content, history))
                        })
                        .await;
                    let _ = this.update(cx, |view, cx| {
                        let Some(focus) =
                            view.center.file_mut().filter(|focus| focus.key() == asked)
                        else {
                            return;
                        };
                        focus.resolve_load = Some(match result {
                            Ok((FileContent { missing: true, .. }, _)) => {
                                Load::Note("The file is not in this revision.".into())
                            }
                            Ok((FileContent { binary: true, .. }, _)) => {
                                Load::Note("A binary file: resolve it in a merge tool.".into())
                            }
                            Ok((content, history)) => {
                                focus.origin = conflict_origin(history, &asked.0);
                                focus.resolve_unwritable =
                                    content.unwritable.clone().map(SharedString::from);
                                let read = (
                                    focus.rev.id.change.hex.clone(),
                                    display.clone(),
                                    content.text.clone(),
                                );
                                if focus.resolve_read.as_ref() == Some(&read) {
                                    Load::Ready(())
                                } else {
                                    match two_sided_conflicts(display, &content.text) {
                                        Some(file) => {
                                            focus.resolve.update(cx, |state, cx| {
                                                state.set_files([file], cx)
                                            });
                                            focus.resolve_read = Some(read);
                                            Load::Ready(())
                                        }
                                        None if content.text.contains("<<<<<<<") => Load::Note(
                                            "This conflict cannot be chosen here (it has more \
                                             than two sides, or jj's longer markers): edit the \
                                             file in the working copy, or use a merge tool."
                                                .into(),
                                        ),
                                        // a side that is not a file: no
                                        // markers, the reason instead
                                        None => Load::Note(
                                            focus.resolve_unwritable.clone().unwrap_or_else(|| {
                                                "The file has no conflict in this revision.".into()
                                            }),
                                        ),
                                    }
                                }
                            }
                            Err(err) => Load::Failed(format!("{err:#}").into()),
                        });
                        cx.notify();
                    });
                }));
            }
            FocusTab::Blame if focus.blame_load.is_none() => {
                focus.blame_load = Some(Load::Loading);
                focus._tasks.push(cx.spawn(async move |this, cx| {
                    // a long history takes a while; a load of its own keeps the
                    // tab's worker (log, diff, mutations) free meanwhile
                    let result = match workspace {
                        Some(wd) => {
                            crate::worker::on_own_thread("randori-blame", move || {
                                gg_lib::worker::annotate_apart(&wd, &id, &path)
                            })
                            .await
                        }
                        None => {
                            cx.background_spawn(async move { worker.query_annotation(id, path) })
                                .await
                        }
                    };
                    let _ = this.update(cx, |view, cx| {
                        let Some(focus) =
                            view.center.file_mut().filter(|focus| focus.key() == asked)
                        else {
                            return;
                        };
                        focus.blame_load = Some(match result {
                            Ok(FileAnnotation { binary: true, .. }) => {
                                Load::Note("Binary file".into())
                            }
                            Ok(annotation) if annotation.lines.is_empty() => {
                                Load::Note("The file is empty or not in this revision.".into())
                            }
                            Ok(annotation) => {
                                focus.blame = Rc::new(blame_rows(annotation, Local::now()));
                                Load::Ready(())
                            }
                            Err(err) => Load::Failed(format!("{err:#}").into()),
                        });
                        cx.notify();
                    });
                }));
            }
            _ => {}
        }
    }

    fn load_focus_history(&mut self, cx: &mut Context<Self>) {
        let Some(focus) = self.center.file_mut() else {
            return;
        };
        focus.history_load = Some(Load::Loading);
        let (id, path) = (focus.base.clone(), focus.path.clone());
        let asked = (id.commit.hex.clone(), path.repo_path.clone());
        let worker = self.worker.clone();
        focus._tasks.push(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { worker.query_file_history(id, path, HISTORY_LIMIT) })
                .await;
            let _ = this.update(cx, |view, cx| {
                let Some(focus) = view.center.file_mut().filter(|focus| {
                    (focus.base.commit.hex.clone(), focus.path.repo_path.clone()) == asked
                }) else {
                    return;
                };
                focus.history_load = Some(match result {
                    Ok(headers) if headers.is_empty() => {
                        Load::Note("No revision changed this file.".into())
                    }
                    Ok(headers) => {
                        let now = Local::now();
                        focus.history = Rc::new(
                            headers
                                .into_iter()
                                .map(|header| {
                                    let row = RowData::from_header(&header, now);
                                    (header, row)
                                })
                                .collect(),
                        );
                        Load::Ready(())
                    }
                    Err(err) => Load::Failed(format!("{err:#}").into()),
                });
                cx.notify();
            });
        }));
    }

    /// Discards hunk `ix` from the shown revision: copies the parent's side back.
    fn discard_focus_hunk(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((rev, parent, path, hunk)) = self.focus_hunk(ix) else {
            return;
        };
        self.run_mutation(
            format!("Discard a hunk of {}", path.repo_path),
            Box::new(gg_lib::messages::mutations::CopyHunk {
                from_id: parent.commit,
                to_id: rev,
                path,
                hunk,
            }),
            None,
            window,
            cx,
        );
    }

    /// Includes hunk `ix` of the working copy's file shown in the next
    /// commit, or leaves it out when every line of it is in.
    fn toggle_focus_hunk(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(focus) = self.center.file() else {
            return;
        };
        let Some(hunk) = focus.hunks.get(ix) else {
            return;
        };
        let keys = super::lines::changed_line_positions(std::slice::from_ref(hunk));
        let (path, hunks) = (focus.path.repo_path.clone(), focus.hunks.clone());
        let included = &mut self.next_commit.included;
        let every = keys.iter().all(|&key| included.line(&path, key));
        included.set_lines(&path, &hunks, &keys, !every);
        self.next_commit.lines_left_out = false;
        cx.notify();
    }

    /// Moves hunk `ix` of the shown revision into its parent.
    fn squash_focus_hunk(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((rev, parent, path, hunk)) = self.focus_hunk(ix) else {
            return;
        };
        self.run_mutation(
            format!("Squash a hunk of {} into parent", path.repo_path),
            Box::new(gg_lib::messages::mutations::MoveHunk {
                from_id: rev,
                to_id: parent.commit,
                path,
                hunk,
            }),
            None,
            window,
            cx,
        );
    }

    /// The full view's file (see [`RepoView::shown_diff_file`]).
    pub(super) fn focus_shown_file(&self) -> Option<ShownFile<'_>> {
        let focus = self.center.file()?;
        Some(ShownFile {
            id: focus.rev.id.clone(),
            parent: focus.parent.clone(),
            immutable: focus.rev.is_immutable,
            path: focus.path.clone(),
            diff_path: focus.path.repo_path.clone().into(),
            hunks: &focus.hunks,
        })
    }

    fn focus_hunk(&self, ix: usize) -> Option<(RevId, RevId, TreePath, ChangeHunk)> {
        let focus = self.center.file()?;
        if focus.rev.is_immutable {
            return None;
        }
        Some((
            focus.rev.id.clone(),
            focus.parent.clone()?,
            focus.path.clone(),
            focus.hunks.get(ix)?.clone(),
        ))
    }

    /// The shown revision's conflicts in `path`: how many have a side chosen,
    /// of how many.
    pub(super) fn focus_resolve_progress(&self, cx: &App) -> Option<(usize, usize)> {
        let focus = self.center.file()?;
        if focus.tab != FocusTab::Resolve || !matches!(focus.resolve_load, Some(Load::Ready(()))) {
            return None;
        }
        let state = focus.resolve.read(cx);
        let file = state.files().first()?;
        let path = file.path().as_ref();
        let total = file.conflicts().len();
        let chosen = (0..total)
            .filter(|&ix| state.conflict_resolution(path, ix).is_some())
            .count();
        Some((chosen, total))
    }

    /// Writes the conflicts chosen into the shown revision (`jj resolve -r`):
    /// every conflict chosen, the file writable as text.
    pub(super) fn save_focus_resolution(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(focus) = self.center.file() else {
            return;
        };
        let (Some((_, _, read)), None) = (&focus.resolve_read, &focus.resolve_unwritable) else {
            return;
        };
        let state = focus.resolve.read(cx);
        let Some(file) = state.files().first() else {
            return;
        };
        let chosen: Option<Vec<_>> = (0..file.conflicts().len())
            .map(|ix| state.conflict_resolution(file.path(), ix))
            .collect();
        let Some(text) = chosen.and_then(|chosen| resolved_text(read, file.conflicts(), &chosen))
        else {
            return;
        };
        self.resolve_focus_file(FileResolution::Text(text), window, cx);
    }

    /// Resolves the shown file with one side's whole file (0 or 1), as jj's
    /// `:ours` and `:theirs` do.
    pub(super) fn take_focus_side(
        &mut self,
        side: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.resolve_focus_file(FileResolution::Side(side), window, cx);
    }

    fn resolve_focus_file(
        &mut self,
        resolution: FileResolution,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(focus) = self.center.file() else {
            return;
        };
        let (rev, path) = (focus.rev.clone(), focus.path.clone());
        if self.refuse_rewrite("Resolve", rev.is_immutable, &rev.id, window, cx) {
            return;
        }
        self.run_mutation(
            format!("Resolve {}", path.repo_path),
            Box::new(ResolveFile {
                id: rev.id,
                path,
                resolution,
            }),
            None,
            window,
            cx,
        );
    }

    /// Shows the revision where the shown conflict began, to resolve it there.
    pub(super) fn go_to_conflict_origin(&mut self, cx: &mut Context<Self>) {
        let Some(origin) = self.center.file().and_then(|focus| focus.origin.clone()) else {
            return;
        };
        self.show_focus_rev(origin, cx);
    }

    /// Whether revisions on the shown one are in the log: a resolution there
    /// rebases them, as jj does.
    fn focus_has_children(&self, focus: &FileFocus) -> bool {
        let commit = &focus.rev.id.commit.hex;
        self.log.rows.iter().any(|row| {
            row.revision
                .parent_ids
                .iter()
                .any(|parent| &parent.hex == commit)
        })
    }

    // ----- drawing ------------------------------------------------------------------------------

    pub(super) fn render_focus(&self, focus: &FileFocus, cx: &mut Context<Self>) -> AnyElement {
        // line by line, as in the inspector's diff
        let line_actions = (focus.tab == FocusTab::Diff
            && matches!(focus.diff_load, Load::Ready(()))
            && !focus.rev.is_immutable)
            .then(|| self.render_line_actions(cx));
        let resolve_tools = if focus.tab == FocusTab::Resolve {
            self.render_resolve_tools(focus, cx)
        } else {
            Vec::new()
        };
        let theme = cx.theme();
        let tab_ix = match focus.tab {
            FocusTab::Diff => 0,
            FocusTab::File => 1,
            FocusTab::Blame => 2,
            FocusTab::Resolve => 3,
        };
        // two rows, as GitKraken's: the file and the way back, then the
        // view's controls; the close button never gives way
        let title = h_flex()
            .h_10()
            .flex_none()
            .px_3()
            .gap_2()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .gap_2()
                    .text_sm()
                    // the name stays whole; the summary gives way first (it has
                    // only the room left), then the directory, cut at its
                    // start so the folders nearest the file stay
                    .child(
                        h_flex()
                            .max_w(gpui_kit::rems(28.))
                            .min_w_0()
                            .overflow_hidden()
                            .when(!focus.dir.is_empty(), |this| {
                                this.child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_ellipsis_start()
                                        // against the name: a cut leaves
                                        // the box a little wider than its text
                                        .text_right()
                                        .text_color(theme.muted_foreground)
                                        .child(format!("{}/", focus.dir)),
                                )
                            })
                            .child(div().flex_none().font_medium().child(focus.name.clone())),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .gap_1p5()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("in")
                            .child(
                                div()
                                    .flex_none()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(theme.primary)
                                    .child(focus.rev.id.change.prefix.clone()),
                            )
                            .child(
                                div().min_w_0().truncate().child(
                                    focus
                                        .rev
                                        .description
                                        .lines
                                        .first()
                                        .cloned()
                                        .unwrap_or_default(),
                                ),
                            ),
                    ),
            )
            .child(
                Button::new("focus-close")
                    .ghost()
                    .small()
                    .icon(IconName::X)
                    .tooltip("Back to the changed files (Esc)")
                    .on_click(
                        cx.listener(|view, _, window, cx| view.close_focus_to_files(window, cx)),
                    ),
            );
        // wraps where the window is narrow: the line actions go under the
        // controls rather than over them
        let tools = h_flex()
            .min_h_10()
            .flex_none()
            .flex_wrap()
            .px_3()
            .py_1()
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            .child(
                Button::new("focus-history")
                    .ghost()
                    .xsmall()
                    .icon(IconName::GitGraph)
                    .label("History")
                    .selected(focus.show_history)
                    .tooltip("Revisions that changed this file")
                    .on_click(cx.listener(|view, _, _, cx| view.toggle_focus_history(cx))),
            )
            .child(
                TabBar::new("focus-tab")
                    .segmented()
                    .xsmall()
                    .selected_index(tab_ix)
                    .on_click(cx.listener(|view, ix: &usize, _, cx| {
                        let tab = match ix {
                            1 => FocusTab::File,
                            2 => FocusTab::Blame,
                            3 => FocusTab::Resolve,
                            _ => FocusTab::Diff,
                        };
                        view.set_focus_tab(tab, cx)
                    }))
                    .child("Diff")
                    .child("File")
                    .child("Blame")
                    .when(focus.conflicted, |tabs| tabs.child("Resolve")),
            )
            .children(resolve_tools)
            .when(focus.tab == FocusTab::Diff, |this| {
                this.child(
                    Button::new("focus-previous")
                        .ghost()
                        .xsmall()
                        .icon(IconName::ChevronUp)
                        .tooltip("Previous change")
                        .on_click(cx.listener(|view, _, _, cx| view.focus_change(false, cx))),
                )
                .child(
                    Button::new("focus-next")
                        .ghost()
                        .xsmall()
                        .icon(IconName::ChevronDown)
                        .tooltip("Next change")
                        .on_click(cx.listener(|view, _, _, cx| view.focus_change(true, cx))),
                )
                .child(
                    TabBar::new("focus-diff-mode")
                        .segmented()
                        .xsmall()
                        .selected_index(usize::from(self.diff_mode == DiffMode::Split))
                        .on_click(cx.listener(|view, ix: &usize, _, cx| {
                            let mode = if *ix == 1 {
                                DiffMode::Split
                            } else {
                                DiffMode::Unified
                            };
                            view.set_diff_mode(mode, cx)
                        }))
                        .child("Unified")
                        .child("Split"),
                )
            })
            .child(h_flex().flex_grow(1.).justify_end().children(line_actions));
        let header = v_flex()
            .flex_none()
            .bg(theme.list_head)
            .border_b_1()
            .border_color(theme.border)
            .child(title)
            .child(tools);

        let content = match focus.tab {
            FocusTab::Diff => self.render_focus_diff(focus, cx),
            FocusTab::File => match &focus.file_load {
                Some(Load::Ready(())) => split_diff::styled_diff(&focus.file, cx)
                    .line_number(true)
                    .header_visible(false)
                    .size_full()
                    .into_any_element(),
                other => load_note(other.as_ref(), cx),
            },
            FocusTab::Blame => match &focus.blame_load {
                Some(Load::Ready(())) => self.render_blame(focus, cx),
                other => load_note(other.as_ref(), cx),
            },
            FocusTab::Resolve => match &focus.resolve_load {
                Some(Load::Ready(())) => self.render_resolve(focus, cx),
                other => load_note(other.as_ref(), cx),
            },
        };

        v_flex()
            .id("file-focus")
            .key_context(FOCUS_CONTEXT)
            .track_focus(&focus.handle)
            .size_full()
            .min_h_0()
            .on_action(
                cx.listener(|view, _: &actions::CloseFileFocus, window, cx| {
                    view.close_focus_to_files(window, cx)
                }),
            )
            .on_action(
                cx.listener(|view, _: &actions::NextChange, _, cx| view.focus_change(true, cx)),
            )
            .on_action(
                cx.listener(|view, _: &actions::PreviousChange, _, cx| {
                    view.focus_change(false, cx)
                }),
            )
            .on_action(cx.listener(|view, _: &actions::NextFile, _, cx| view.focus_file(1, cx)))
            .on_action(
                cx.listener(|view, _: &actions::PreviousFile, _, cx| view.focus_file(-1, cx)),
            )
            .child(header)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    // with the side panel hidden, the history sits in the view itself
                    .when(focus.show_history && !self.sidebar_visible, |this| {
                        this.child(
                            div()
                                .w(gpui_kit::rems(24.))
                                .flex_none()
                                .h_full()
                                .border_r_1()
                                .border_color(cx.theme().border)
                                .child(self.render_history(focus, cx)),
                        )
                    })
                    .child(div().flex_1().min_w_0().h_full().child(content)),
            )
            .into_any_element()
    }

    /// The Resolve tab's header controls: the conflicts chosen, a side's
    /// whole file, and Save.
    fn render_resolve_tools(&self, focus: &FileFocus, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some((chosen, total)) = self.focus_resolve_progress(cx) else {
            return Vec::new();
        };
        let state = focus.resolve.read(cx);
        let Some(first) = state
            .files()
            .first()
            .and_then(|file| file.conflicts().first())
        else {
            return Vec::new();
        };
        let labels: [(SharedString, SharedString); 2] = [
            (
                side_name(first.current_label(), "the first side"),
                first.current_label().clone(),
            ),
            (
                side_name(first.incoming_label(), "the second side"),
                first.incoming_label().clone(),
            ),
        ];
        let editable = !focus.rev.is_immutable && self.busy.is_empty();
        let theme = cx.theme();
        let mut tools = vec![
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!("{chosen} of {total} chosen"))
                .into_any_element(),
        ];
        for (side, (name, label)) in labels.into_iter().enumerate() {
            tools.push(
                Button::new(("resolve-side", side))
                    .ghost()
                    .xsmall()
                    .label(format!("Take {name}"))
                    .tooltip(format!(
                        "Resolve the file with this side's whole file: {label}"
                    ))
                    .disabled(!editable)
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.take_focus_side(side, window, cx)
                    }))
                    .into_any_element(),
            );
        }
        let unwritable = focus.resolve_unwritable.clone();
        tools.push(
            Button::new("resolve-save")
                .small()
                .primary()
                .label("Save resolution")
                .tooltip(match &unwritable {
                    Some(reason) => reason.clone(),
                    None if chosen < total => "Choose a side for every conflict first".into(),
                    None => "Write the file into this revision (jj resolve)".into(),
                })
                .disabled(!editable || chosen < total || unwritable.is_some())
                .on_click(cx.listener(|view, _, window, cx| view.save_focus_resolution(window, cx)))
                .into_any_element(),
        );
        tools
    }

    /// The Resolve tab: what resolving here does, then the conflicts.
    fn render_resolve(&self, focus: &FileFocus, cx: &mut Context<Self>) -> AnyElement {
        let (muted, border) = (cx.theme().muted_foreground, cx.theme().border);
        let note = |text: String| {
            div()
                .px_3()
                .py_1()
                .text_xs()
                .text_color(muted)
                .border_b_1()
                .border_color(border)
                .child(text)
        };
        let kept = focus.kept.then(|| {
            let origin = focus.origin.clone();
            // one row, its rule under the button too
            h_flex()
                .px_3()
                .py_1()
                .gap_2()
                .border_b_1()
                .border_color(border)
                .child(div().text_xs().text_color(muted).child(
                    "The parent has this conflict too: resolving it here leaves the parent's.",
                ))
                .children(origin.map(|origin| {
                    Button::new("resolve-origin")
                        .ghost()
                        .xsmall()
                        .label(format!("Go to {}", origin.id.change.prefix))
                        .tooltip("Resolve it where it began, and the revisions on it follow")
                        .on_click(cx.listener(|view, _, _, cx| view.go_to_conflict_origin(cx)))
                }))
        });
        // only a side's whole file is taken: why
        let unwritable = focus
            .resolve_unwritable
            .as_ref()
            .map(|reason| note(reason.to_string()));
        let rebased = (!focus.rev.is_immutable && self.focus_has_children(focus)).then(|| {
            note("Saving rebases the revisions on this one onto the resolution.".to_owned())
        });
        v_flex()
            .size_full()
            .min_h_0()
            .children(kept)
            .children(unwritable)
            .children(rebased)
            .child(
                div().flex_1().min_h_0().child(
                    split_diff::styled_diff(&focus.resolve, cx)
                        .line_number(true)
                        .header_visible(false)
                        .size_full(),
                ),
            )
            .into_any_element()
    }

    /// The full view's next and previous file, as the inspector lists them.
    pub(super) fn focus_file(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.step_through_files(delta, cx);
    }

    fn focus_change(&mut self, next: bool, cx: &mut Context<Self>) {
        if let Some(focus) = self.center.file() {
            focus.diff.update(cx, |state, cx| {
                if next {
                    state.next_change(cx)
                } else {
                    state.previous_change(cx)
                }
            });
        }
    }

    fn render_focus_diff(&self, focus: &FileFocus, cx: &mut Context<Self>) -> AnyElement {
        if !matches!(focus.diff_load, Load::Ready(())) {
            return load_note(Some(&focus.diff_load), cx);
        }
        // Discard and squash below every hunk, for a mutable revision with one parent.
        let editable = !focus.rev.is_immutable && focus.parent.is_some();
        let path: SharedString = focus.path.repo_path.clone().into();
        let annotations: Vec<DiffAnnotation> = if editable {
            focus
                .hunks
                .iter()
                .enumerate()
                .map(|(ix, hunk)| {
                    let (side, range) = if hunk.location.to_file.len > 0 {
                        (DiffSide::Modified, &hunk.location.to_file)
                    } else {
                        (DiffSide::Original, &hunk.location.from_file)
                    };
                    let last = range.start + range.len.saturating_sub(1);
                    DiffAnnotation::line(
                        ("hunk", ix),
                        DiffLinePosition::new(path.clone(), side, last),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let view = cx.entity().downgrade();
        let mut styled = split_diff::styled_diff(&focus.diff, cx)
            .line_number(true)
            .header_visible(false);
        // in the working copy a hunk is included in the next commit, as
        // its lines are: each hunk's whether it is all in
        let mut hunk_in: Option<Vec<bool>> = None;
        if let Some(file) = self.focus_shown_file() {
            if self.includes_lines(&file) {
                let included = &self.next_commit.included;
                hunk_in = Some(
                    focus
                        .hunks
                        .iter()
                        .map(|hunk| {
                            super::lines::changed_line_positions(std::slice::from_ref(hunk))
                                .iter()
                                .all(|&key| included.line(&focus.path.repo_path, key))
                        })
                        .collect(),
                );
            }
            styled = self.with_line_buttons(styled, &file, cx);
        }
        let diff = styled
            .annotations(annotations)
            .render_annotation(move |annotation, _, cx| {
                let gpui_kit::ElementId::NamedInteger(_, ix) = annotation.id() else {
                    return div().into_any_element();
                };
                let ix = *ix as usize;
                let (discard, squash) = (view.clone(), view.clone());
                // at the start: with long lines the row is wider than the
                // view, and its end is off screen until scrolled to
                h_flex()
                    .px_3()
                    .py_1()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(if let Some(hunk_in) = &hunk_in {
                        let all_in = hunk_in.get(ix).copied().unwrap_or(false);
                        Button::new(("hunk-include", ix))
                            .ghost()
                            .xsmall()
                            .icon(if all_in {
                                IconName::Minus
                            } else {
                                IconName::Plus
                            })
                            .label(if all_in {
                                "Leave hunk out"
                            } else {
                                "Include hunk"
                            })
                            .tooltip("In the next commit, or out of it")
                            .on_click(move |_, _, cx| {
                                let _ =
                                    squash.update(cx, |view, cx| view.toggle_focus_hunk(ix, cx));
                            })
                    } else {
                        Button::new(("hunk-squash", ix))
                            .ghost()
                            .xsmall()
                            .icon(IconName::ArrowDownToLine)
                            .label("Squash into parent")
                            .on_click(move |_, window, cx| {
                                let _ = squash
                                    .update(cx, |view, cx| view.squash_focus_hunk(ix, window, cx));
                            })
                    })
                    .child(
                        Button::new(("hunk-discard", ix))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Undo2)
                            .label("Discard hunk")
                            .tooltip("Restore the parent's lines")
                            .on_click(move |_, window, cx| {
                                let _ = discard
                                    .update(cx, |view, cx| view.discard_focus_hunk(ix, window, cx));
                            }),
                    )
                    .into_any_element()
            });
        self.split_diff("focus-split", diff, &focus.diff, cx)
    }

    pub(super) fn render_history(&self, focus: &FileFocus, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let body = match &focus.history_load {
            Some(Load::Ready(())) => {
                let rows = focus.history.clone();
                let shown = focus.rev.id.commit.hex.clone();
                let avatars = self.avatars.clone();
                let owner = cx.entity().downgrade();
                uniform_list("file-history", rows.len(), move |range, window, cx| {
                    let rem = window.rem_size();
                    range
                        .map(|ix| {
                            let (header, row) = &rows[ix];
                            let selected = header.id.commit.hex == shown;
                            let owner = owner.clone();
                            let header = header.clone();
                            let theme = cx.theme();
                            let avatar = avatars.get(row.author_email.as_ref()).cloned();
                            ListItem::new(("history", ix))
                                .w_full()
                                .px_3()
                                .py_1()
                                .selected(selected)
                                .child(
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .gap_2()
                                        .child(crate::graph::avatar(
                                            &row.author,
                                            avatar,
                                            rem * 1.4,
                                            theme.border,
                                            false,
                                            cx,
                                        ))
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .child(div().text_sm().truncate().child(
                                                    row.summary.clone().unwrap_or_else(|| {
                                                        "(no description set)".into()
                                                    }),
                                                ))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .truncate()
                                                        .text_color(theme.muted_foreground)
                                                        .child(format!(
                                                            "{} by {}",
                                                            row.time, row.author
                                                        )),
                                                ),
                                        )
                                        .child(rev_link(
                                            ("history-rev", ix),
                                            row.change_prefix.clone(),
                                            theme.primary,
                                            theme.foreground,
                                            owner.clone(),
                                            header.id.clone(),
                                            theme.mono_font_family.clone(),
                                        )),
                                )
                                .on_click({
                                    let owner = owner.clone();
                                    let header = header.clone();
                                    move |_, _, cx| {
                                        let header = header.clone();
                                        let _ = owner
                                            .update(cx, |view, cx| view.show_focus_rev(header, cx));
                                    }
                                })
                                .context_menu(move |menu, _, _| {
                                    focus_rev_menu(menu, owner.clone(), header.id.clone())
                                })
                                .into_any_element()
                        })
                        .collect()
                })
                .size_full()
                .into_any_element()
            }
            other => load_note(other.as_ref(), cx),
        };
        v_flex()
            .size_full()
            .overflow_hidden()
            .bg(theme.sidebar)
            .child(
                div()
                    .px_3()
                    .py_2()
                    .flex_none()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if focus.history.len() >= HISTORY_LIMIT {
                        format!(
                            "The latest {HISTORY_LIMIT} revisions that changed {} from {}",
                            focus.name, focus.base.change.prefix
                        )
                    } else {
                        format!(
                            "History of {} from {}",
                            focus.name, focus.base.change.prefix
                        )
                    }),
            )
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn render_blame(&self, focus: &FileFocus, cx: &mut Context<Self>) -> AnyElement {
        let data = focus.blame.clone();
        let avatars = self.avatars.clone();
        let owner = cx.entity().downgrade();
        let shown = focus.rev.id.commit.hex.clone();
        div()
            .size_full()
            .relative()
            .child(
                uniform_list("blame", data.1.len(), move |range, window, cx| {
                    let rem = window.rem_size();
                    let theme = cx.theme();
                    range
                        .map(|ix| {
                            let line = &data.1[ix];
                            let block = &data.0[line.block];
                            // alternate blocks, so where one ends is visible
                            let band = if line.block.is_multiple_of(2) {
                                theme.background
                            } else {
                                theme.muted.opacity(0.35)
                            };
                            let gutter = if line.first {
                                let owner = owner.clone();
                                let rev = block.rev.clone();
                                let avatar = avatars.get(block.email.as_ref()).cloned();
                                h_flex()
                                    .id(("blame-rev", ix))
                                    .w_full()
                                    .min_w_0()
                                    .gap_1p5()
                                    .cursor_pointer()
                                    .child(crate::graph::avatar(
                                        &block.author,
                                        avatar,
                                        rem,
                                        theme.border,
                                        false,
                                        cx,
                                    ))
                                    .child(rev_link(
                                        ("blame-id", ix),
                                        block.change.clone(),
                                        if block.rev.id.commit.hex == shown {
                                            theme.foreground
                                        } else {
                                            theme.primary
                                        },
                                        theme.foreground,
                                        owner.clone(),
                                        block.rev.id.clone(),
                                        theme.mono_font_family.clone(),
                                    ))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .child(block.summary.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_color(theme.muted_foreground)
                                            .child(block.time.clone()),
                                    )
                                    .on_click({
                                        let owner = owner.clone();
                                        let rev = rev.clone();
                                        move |_, _, cx| {
                                            let rev = rev.clone();
                                            let _ = owner.update(cx, |view, cx| {
                                                if let Some(focus) = view.center.file_mut() {
                                                    focus.tab = FocusTab::Diff;
                                                }
                                                view.show_focus_rev(rev, cx)
                                            });
                                        }
                                    })
                                    .context_menu(move |menu, _, _| {
                                        focus_rev_menu(menu, owner.clone(), rev.id.clone())
                                    })
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            };
                            h_flex()
                                .h(rem * 1.5)
                                .w_full()
                                .bg(band)
                                .text_xs()
                                .child(
                                    div()
                                        .w(gpui_kit::rems(20.))
                                        .flex_none()
                                        .px_2()
                                        .overflow_hidden()
                                        .border_r_1()
                                        .border_color(theme.border)
                                        .child(gutter),
                                )
                                .child(
                                    div()
                                        .w(gpui_kit::rems(3.5))
                                        .flex_none()
                                        .pr_2()
                                        .flex()
                                        .justify_end()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme.muted_foreground)
                                        .child((ix + 1).to_string()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .font_family(theme.mono_font_family.clone())
                                        .child(line.text.clone()),
                                )
                                .into_any_element()
                        })
                        .collect()
                })
                .track_scroll(&focus.blame_scroll)
                .size_full(),
            )
            .child(Scrollbar::vertical(&focus.blame_scroll))
            .into_any_element()
    }
}

impl FileFocus {
    #[cfg(test)]
    pub(super) fn kept_conflict(&self) -> bool {
        self.kept
    }

    #[cfg(test)]
    pub(super) fn unwritable(&self) -> Option<String> {
        self.resolve_unwritable.as_ref().map(ToString::to_string)
    }

    #[cfg(test)]
    pub(super) fn resolve_note(&self) -> Option<String> {
        match &self.resolve_load {
            Some(Load::Note(note)) => Some(note.to_string()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn history_changes(&self) -> Option<Vec<String>> {
        matches!(self.history_load, Some(Load::Ready(()))).then(|| {
            self.history
                .iter()
                .map(|(header, _)| header.id.change.hex.clone())
                .collect()
        })
    }

    #[cfg(test)]
    pub(super) fn history_header(&self, ix: usize) -> Option<RevHeader> {
        self.history.get(ix).map(|(header, _)| header.clone())
    }

    #[cfg(test)]
    pub(super) fn history_id(&self, ix: usize) -> Option<RevId> {
        self.history.get(ix).map(|(header, _)| header.id.clone())
    }

    #[cfg(test)]
    pub(super) fn origin_change(&self) -> Option<String> {
        self.origin
            .as_ref()
            .map(|origin| origin.id.change.hex.clone())
    }

    /// What a load was asked for: a result for another revision or file is dropped.
    fn key(&self) -> (String, String) {
        (self.rev.id.commit.hex.clone(), self.path.repo_path.clone())
    }
}

/// `text` (with jj's git-style markers) as conflicts to choose from, when
/// every one is two-sided: jj writes the base of each (`|||||||`), and a
/// conflict of more sides comes in jj's own markers, which only an editor
/// resolves.
fn two_sided_conflicts(path: String, text: &str) -> Option<DiffFile> {
    let file = DiffFile::parse_conflicts(path, text).ok()?;
    let conflicts = file.conflicts();
    (!conflicts.is_empty()
        && conflicts
            .iter()
            .all(|conflict| conflict.base_lines().is_some()))
    .then_some(file)
}

/// `text` (as `two_sided_conflicts` read it) with each of `conflicts`
/// replaced by the part `chosen` for it, as jj reads a resolved file back. A
/// conflict whose end marker ends the file with no line ending had one added
/// to each of its parts by jj (a side has no newline at its end): each part
/// kept gives it back, so the side is its own bytes. The line ending is jj's
/// for the file, which it writes after the opening marker too.
fn resolved_text(
    text: &str,
    conflicts: &[DiffConflict],
    chosen: &[DiffConflictResolution],
) -> Option<String> {
    if conflicts.len() != chosen.len() {
        return None;
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    // one-based lines, the end exclusive, as `DiffConflict` gives them
    let span = |range: std::ops::Range<usize>| {
        lines
            .get(range.start.checked_sub(1)?..range.end.checked_sub(1)?)
            .map(|lines| lines.concat())
    };
    let mut resolved = String::with_capacity(text.len());
    let mut next = 1;
    for (conflict, resolution) in conflicts.iter().zip(chosen) {
        let region = conflict.lines();
        resolved.push_str(&span(next..region.start)?);
        let opening = lines.get(region.start.checked_sub(1)?)?;
        let closing = lines.get(region.end.checked_sub(2)?)?;
        let eol = if opening.ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let added_eol = !closing.ends_with('\n');
        let parts = match resolution {
            DiffConflictResolution::Current => vec![conflict.current_lines()],
            DiffConflictResolution::Incoming => vec![conflict.incoming_lines()],
            DiffConflictResolution::Both => {
                vec![conflict.current_lines(), conflict.incoming_lines()]
            }
            _ => return None,
        };
        let last = parts.len() - 1;
        for (ix, part) in parts.into_iter().enumerate() {
            let part = span(part)?;
            let part = if added_eol {
                part.strip_suffix(eol).unwrap_or(&part)
            } else {
                &part
            };
            resolved.push_str(part);
            // a part followed by another ends its last line, though its side
            // has no newline at its end: the lines stay apart
            if ix < last && !part.is_empty() && !part.ends_with('\n') {
                resolved.push_str(eol);
            }
        }
        next = region.end;
    }
    resolved.push_str(&span(next..lines.len() + 1)?);
    Some(resolved)
}

/// Where a conflict that `commit` keeps from its parent began, from the
/// file's history (newest first): the last revision before it that changed
/// the file, when it is in conflict there. A merge that makes a conflict
/// changes no file of its own, so the revision before it is not taken.
fn conflict_origin(history: Vec<RevHeader>, commit: &str) -> Option<RevHeader> {
    history
        .into_iter()
        .find(|header| header.id.commit.hex != commit)
        .filter(|header| header.has_conflict)
}

/// A side's name for a button: the change id jj puts first in its marker
/// label, else which side it is.
fn side_name(label: &str, fallback: &'static str) -> SharedString {
    label
        .split_whitespace()
        .next()
        .map_or_else(|| fallback.into(), |id| id.to_owned().into())
}

/// Puts `focus.path`'s diff from `detail` into the view.
fn show_diff_of(focus: &mut FileFocus, detail: &Detail, cx: &mut Context<RepoView>) {
    focus.parent = detail
        .parent_ids
        .first()
        .cloned()
        .filter(|_| detail.parent_ids.len() == 1);
    focus.rev = detail.header.clone();
    let path = focus.path.repo_path.as_str();
    let file = detail
        .files
        .iter()
        .find(|file| file.tree_path.repo_path == path);
    // matched by path: a patch that does not parse leaves `patches` shorter than `files`
    let patch = detail
        .patches
        .iter()
        .find(|patch| patch.path().as_ref() == path)
        .cloned();
    // the lines selected were another revision's or file's
    focus.selection = None;
    focus.conflicted = file.is_some_and(|file| file.has_conflict);
    focus.kept = file.is_some_and(|file| !file.is_change());
    // resolved (or another revision picked): nothing left to resolve
    if focus.tab == FocusTab::Resolve && !focus.conflicted {
        focus.tab = FocusTab::Diff;
    }
    match (file, patch) {
        (Some(file), Some(patch)) => {
            focus.hunks = file.hunks.clone();
            focus
                .diff
                .update(cx, |state, cx| state.set_files([patch], cx));
            focus.diff_load = Load::Ready(());
        }
        _ => {
            focus.hunks.clear();
            focus.diff_load = Load::Note("This revision does not change the file.".into());
        }
    }
}

/// Blame blocks and lines ready to draw.
fn blame_rows(
    annotation: FileAnnotation,
    now: DateTime<Local>,
) -> (Vec<BlameBlock>, Vec<BlameLine>) {
    let mut lines: Vec<BlameLine> = annotation
        .lines
        .into_iter()
        .map(|text| BlameLine {
            // tabs would otherwise collapse to nothing in a single-line text run
            text: text.replace('\t', "    ").into(),
            block: 0,
            first: false,
        })
        .collect();
    let blocks = annotation
        .blocks
        .into_iter()
        .enumerate()
        .map(|(ix, block)| {
            for line in lines.iter_mut().skip(block.start).take(block.len) {
                line.block = ix;
            }
            if let Some(line) = lines.get_mut(block.start) {
                line.first = true;
            }
            let rev = block.header;
            BlameBlock {
                change: rev.id.change.prefix.clone().into(),
                summary: rev
                    .description
                    .lines
                    .first()
                    .cloned()
                    .unwrap_or_default()
                    .into(),
                author: rev.author.name.clone().into(),
                email: rev.author.email.to_ascii_lowercase().into(),
                time: relative_time(rev.author.timestamp, now).into(),
                rev,
            }
        })
        .collect();
    (blocks, lines)
}

fn load_note(load: Option<&Load>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (text, color) = match load {
        None | Some(Load::Loading) | Some(Load::Ready(())) => {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(Spinner::new())
                .into_any_element();
        }
        Some(Load::Note(text)) => (text.clone(), theme.muted_foreground),
        Some(Load::Failed(text)) => (text.clone(), theme.danger),
    };
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .px_6()
        .text_sm()
        .text_color(color)
        .child(text)
        .into_any_element()
}

/// A history or blame revision's ID: a click shows the revision among the
/// revisions, as a click on one of the inspector's Parents goes to it; the
/// row around it keeps its own click, showing the file there.
fn rev_link(
    id: impl Into<gpui_kit::ElementId>,
    label: SharedString,
    color: gpui_kit::Hsla,
    hover: gpui_kit::Hsla,
    owner: gpui_kit::WeakEntity<RepoView>,
    rev: RevId,
    font: SharedString,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_none()
        .text_xs()
        .font_family(font)
        .text_color(color)
        .cursor_pointer()
        .hover(move |style| style.text_color(hover).underline())
        .child(label)
        .tooltip(|window, cx| {
            gpui_kit::component::tooltip::Tooltip::new("Show in Revisions").build(window, cx)
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let _ = owner.update(cx, |view, cx| view.show_in_revisions(&rev, window, cx));
        })
}

#[cfg(test)]
mod tests {
    use super::{conflict_origin, resolved_text, side_name, two_sided_conflicts};
    use gg_lib::messages::RevHeader;
    use gpui_kit::component::diff::DiffConflictResolution::{self, Both, Current, Incoming};

    fn header(commit: &str, has_conflict: bool) -> RevHeader {
        serde_json::from_value(serde_json::json!({
            "id": {
                "change": {"type": "ChangeId", "hex": commit, "prefix": commit, "rest": "", "offset": null, "is_divergent": false},
                "commit": {"type": "CommitId", "hex": commit, "prefix": commit, "rest": ""}
            },
            "description": {"lines": [commit]},
            "author": {"name": "Van", "email": "van@example.com", "timestamp": "2026-11-12T01:00:00+09:00"},
            "committed_at": "2026-11-12T01:00:00+09:00",
            "has_conflict": has_conflict,
            "is_working_copy": false,
            "working_copy_of": null,
            "is_immutable": false,
            "refs": [],
            "parent_ids": []
        }))
        .expect("a header")
    }

    #[test]
    fn a_kept_conflict_began_in_the_last_revision_that_changed_the_file() {
        let origin = |history: Vec<RevHeader>| {
            conflict_origin(history, "self").map(|header| header.id.commit.hex)
        };
        // the revision itself changes the file: the one before is not taken
        // unless in conflict
        assert_eq!(
            origin(vec![header("self", true), header("made", true)]),
            Some("made".to_owned())
        );
        assert_eq!(origin(vec![header("made", true)]), Some("made".to_owned()));
        // the last one before has no conflict (a merge made it): none, not
        // an older one in conflict
        assert_eq!(
            origin(vec![header("clean", false), header("older", true)]),
            None
        );
        assert_eq!(origin(Vec::new()), None);
    }

    /// jj's git-style markers for a two-sided conflict: the base between.
    const TWO_SIDED: &str = "a\n<<<<<<< xyz 1234 (rebase destination)\none\n||||||| base\nx\n=======\ntwo\n>>>>>>> qrs 5678 (rebased revision)\nb\n";

    /// A conflict of three sides comes in jj's own markers, which only an
    /// editor resolves.
    const THREE_SIDED: &str = "<<<<<<< conflict 1 of 1\n%%%%%%% diff from base to side #1\n-x\n+one\n+++++++ side #2\ntwo\n%%%%%%% diff from base to side #3\n-x\n+three\n>>>>>>> conflict 1 of 1 ends\n";

    #[test]
    fn only_two_sided_conflicts_are_chosen_from() {
        let file = two_sided_conflicts("f.txt".into(), TWO_SIDED).expect("two-sided");
        let conflicts = file.conflicts();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(
            conflicts[0].current_label().as_ref(),
            "xyz 1234 (rebase destination)"
        );
        assert_eq!(
            conflicts[0].incoming_label().as_ref(),
            "qrs 5678 (rebased revision)"
        );
        assert!(two_sided_conflicts("f.txt".into(), THREE_SIDED).is_none());
        // git's two-way markers, no base: not jj's
        let no_base = "<<<<<<< a\none\n=======\ntwo\n>>>>>>> b\n";
        assert!(two_sided_conflicts("f.txt".into(), no_base).is_none());
        assert!(two_sided_conflicts("f.txt".into(), "no conflict\n").is_none());
    }

    /// `text` resolved with `chosen`, read as the Resolve tab reads it.
    fn resolve(text: &str, chosen: &[DiffConflictResolution]) -> Option<String> {
        let file = two_sided_conflicts("f.txt".into(), text).expect("two-sided");
        resolved_text(text, file.conflicts(), chosen)
    }

    #[test]
    fn the_parts_chosen_replace_each_conflict() {
        assert_eq!(
            resolve(TWO_SIDED, &[Current]).as_deref(),
            Some("a\none\nb\n")
        );
        assert_eq!(
            resolve(TWO_SIDED, &[Incoming]).as_deref(),
            Some("a\ntwo\nb\n")
        );
        assert_eq!(
            resolve(TWO_SIDED, &[Both]).as_deref(),
            Some("a\none\ntwo\nb\n")
        );
        // every conflict is chosen
        assert_eq!(resolve(TWO_SIDED, &[]), None);
    }

    /// jj's markers when a side ("bb") has no newline at its end: one added
    /// to every part, none after the end marker.
    const NO_ENDING_EOL: &str = "<<<<<<< xyz 1234 (rebase destination)\ncc\n\n||||||| base\naa\n\n=======\nbb\n>>>>>>> qrs 5678 (rebased revision) (no terminating newline)";

    #[test]
    fn a_side_with_no_newline_at_its_end_is_its_own_bytes() {
        assert_eq!(resolve(NO_ENDING_EOL, &[Current]).as_deref(), Some("cc\n"));
        assert_eq!(resolve(NO_ENDING_EOL, &[Incoming]).as_deref(), Some("bb"));
        assert_eq!(resolve(NO_ENDING_EOL, &[Both]).as_deref(), Some("cc\nbb"));
        // the first part with no newline at its end: the second on a line
        // of its own
        let first_has_none = "<<<<<<< xyz (no terminating newline)\ncc\n||||||| base\naa\n\n=======\nbb\n\n>>>>>>> qrs";
        assert_eq!(
            resolve(first_has_none, &[Both]).as_deref(),
            Some("cc\nbb\n")
        );
        assert_eq!(resolve(first_has_none, &[Current]).as_deref(), Some("cc"));
    }

    /// jj's own round trip of a side ending in a CR (its
    /// `test_materialize_conflict_trailing_cr`): only the line ending jj
    /// added goes, in the file's line ending (CRLF here).
    #[test]
    fn only_the_line_ending_jj_added_goes() {
        let lf = "<<<<<<< l (no terminating newline)\nleft\r\n||||||| base (no terminating newline)\nbase\n=======\nright\n>>>>>>> r (no terminating newline)";
        assert_eq!(resolve(lf, &[Current]).as_deref(), Some("left\r"));
        assert_eq!(resolve(lf, &[Incoming]).as_deref(), Some("right"));
        let crlf = "<<<<<<< l (no terminating newline)\r\nleft\r\nmore\r\r\n||||||| base\r\nbase\r\n\r\n=======\r\nright\r\n\r\n>>>>>>> r";
        assert_eq!(resolve(crlf, &[Current]).as_deref(), Some("left\r\nmore\r"));
        assert_eq!(resolve(crlf, &[Incoming]).as_deref(), Some("right\r\n"));
    }

    #[test]
    fn a_side_is_named_by_its_change_id() {
        assert_eq!(
            side_name("xyz 1234 (rebase destination)", "first").as_ref(),
            "xyz"
        );
        assert_eq!(side_name("", "the first side").as_ref(), "the first side");
    }
}
