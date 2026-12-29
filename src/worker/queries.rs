use std::{
    borrow::Borrow, cmp::Reverse, collections::HashMap, io::Write, mem, ops::Range, pin::Pin,
};

use anyhow::{Result, anyhow};
use futures_util::{AsyncReadExt, Stream, StreamExt, TryStreamExt as _, try_join};
use gix::bstr::ByteVec;
use itertools::Itertools;
use jj_cli::diff_util::LineDiffOptions;
use jj_lib::{
    annotate::FileAnnotator,
    backend::{CommitId, MergedTreeValueExt as _},
    conflict_labels::ConflictLabels,
    conflicts::{
        self, ConflictMarkerStyle, ConflictMaterializeOptions, MaterializedFileConflictValue,
        MaterializedFileValue, MaterializedTreeValue,
    },
    diff::{
        CompareBytesExactly, CompareBytesIgnoreAllWhitespace, CompareBytesIgnoreWhitespaceAmount,
        ContentDiff, DiffHunk, DiffHunkKind, find_line_ranges,
    },
    diff_presentation::LineCompareMode,
    graph::{GraphEdgeType, GraphNode, TopoGroupedGraph},
    matchers::EverythingMatcher,
    merge::Diff,
    merged_tree::{TreeDiffEntry, TreeDiffStream},
    ref_name::{RefNameBuf, RemoteNameBuf, RemoteRefSymbol},
    repo::Repo,
    repo_path::RepoPath,
    revset::{
        Revset, RevsetContainingFn, RevsetEvaluationError, RevsetExpression, RevsetStreamExt as _,
    },
    rewrite,
};
use pollster::FutureExt as _;

use crate::messages::{
    ChangeHunk, ChangeLocation, ChangeRange, MultilineString, RevHeader, RevId, RevSet, TreePath,
    queries::*,
};

use super::{WorkspaceSession, git_util::get_git_remote_names};

struct LogStem {
    source: LogCoordinates,
    target: CommitId,
    indirect: bool,
    was_inserted: bool,
    known_immutable: bool,
}

/// state used for init or restart of a query
pub struct QueryState {
    /// max number of rows per page
    page_size: usize,
    /// number of rows already yielded
    next_row: usize,
    /// ongoing vertical lines; nodes will be placed on or around these
    stems: Vec<Option<LogStem>>,
    /// stem of a missing edge, kept until the next row so that nothing is drawn under its stub
    missing_stem: Option<usize>,
    /// newest first across branches instead of one branch at a time
    by_date: bool,
    /// the revset's rows by date, once ordered: the pages after the first
    /// take them from here instead of ordering the whole revset again
    date_order: Option<std::rc::Rc<Vec<GraphNode<CommitId>>>>,
}

impl QueryState {
    pub fn new(page_size: usize) -> QueryState {
        QueryState {
            page_size,
            next_row: 0,
            stems: Vec::new(),
            missing_stem: None,
            by_date: false,
            date_order: None,
        }
    }

    /// Orders rows by commit time, newest first, interleaving branches like
    /// `git log --date-order`; parents still follow children.
    pub fn by_date(mut self, by_date: bool) -> QueryState {
        self.by_date = by_date;
        self
    }
}

/// The revset's graph newest first by committer time, as `git log
/// --date-order`: a commit comes after every commit of the set with an edge
/// to it, and of those ready, the latest goes first (the newer in jj's index
/// on a tie). jj's index order is when jj learned of a commit, which for one
/// imported from git is the import order: tags fetched later came first.
/// The root commit (`root`) is left out, as the log leaves it out.
fn date_ordered(
    ws: &WorkspaceSession,
    revset: &dyn Revset,
    root: &CommitId,
) -> Result<Vec<GraphNode<CommitId>>> {
    let nodes: Vec<GraphNode<CommitId>> = revset
        .stream_graph()
        .try_filter(|(id, _)| std::future::ready(id != root))
        .try_collect()
        .block_on()?;
    let index: HashMap<CommitId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(ix, (id, _))| (id.clone(), ix))
        .collect();
    // how many commits of the set still have to come before each one
    let mut waiting = vec![0usize; nodes.len()];
    for (_, edges) in &nodes {
        for edge in edges {
            if let Some(&target) = index.get(&edge.target) {
                waiting[target] += 1;
            }
        }
    }
    let mut known = ws.commit_times.borrow_mut();
    let times: Vec<i64> = nodes
        .iter()
        .map(|(id, _)| match known.get(id) {
            Some(&time) => Ok(time),
            None => {
                let time = ws.get_commit(id)?.committer().timestamp.timestamp.0;
                known.insert(id.clone(), time);
                Ok(time)
            }
        })
        .collect::<Result<_>>()?;
    drop(known);
    // the stream is newest first in the index, so on a tie the lower index
    let mut ready: std::collections::BinaryHeap<(i64, Reverse<usize>)> = waiting
        .iter()
        .enumerate()
        .filter(|(_, count)| **count == 0)
        .map(|(ix, _)| (times[ix], Reverse(ix)))
        .collect();
    let mut order = Vec::with_capacity(nodes.len());
    while let Some((_, Reverse(ix))) = ready.pop() {
        order.push(ix);
        for edge in &nodes[ix].1 {
            if let Some(&target) = index.get(&edge.target) {
                waiting[target] -= 1;
                if waiting[target] == 0 {
                    ready.push((times[target], Reverse(target)));
                }
            }
        }
    }
    let mut slots: Vec<Option<GraphNode<CommitId>>> = nodes.into_iter().map(Some).collect();
    Ok(order
        .into_iter()
        .filter_map(|ix| slots[ix].take())
        .collect())
}

/// live instance of a query
pub struct QuerySession<'q, 'w: 'q> {
    pub ws: &'q WorkspaceSession<'w>,
    pub state: QueryState,
    #[allow(clippy::type_complexity)]
    stream: Pin<Box<dyn Stream<Item = Result<GraphNode<CommitId>, RevsetEvaluationError>> + 'q>>,
    /// pre-fetched node used for has_more peek semantics
    lookahead: Option<Result<GraphNode<CommitId>, RevsetEvaluationError>>,
    /// once the underlying stream returns None we must not poll it again
    stream_done: bool,
    is_immutable: Box<RevsetContainingFn<'q>>,
}

impl<'q, 'w> QuerySession<'q, 'w> {
    pub fn new(
        ws: &'q WorkspaceSession<'w>,
        revset: &'q dyn Revset,
        mut state: QueryState,
    ) -> Result<QuerySession<'q, 'w>> {
        let as_id: for<'a> fn(&'a CommitId) -> &'a CommitId = commit_id_identity;
        // the root commit is jj's, empty and dated 1970: no row of its own,
        // as GitKraken has nothing under the first commit (its edges go too)
        let root = ws.repo().store().root_commit_id().clone();
        let mut stream_done = false;
        let stream: Pin<Box<dyn Stream<Item = _> + 'q>> = if state.by_date {
            let ordered = match state.date_order.clone() {
                Some(ordered) => ordered,
                None => std::rc::Rc::new(date_ordered(ws, revset, &root)?),
            };
            state.date_order = Some(ordered.clone());
            // already-yielded rows: the order is kept, so they are skipped by position
            Box::pin(futures_util::stream::iter(
                (state.next_row..ordered.len()).map(move |ix| Ok(ordered[ix].clone())),
            ))
        } else {
            let mut stream: Pin<Box<dyn Stream<Item = _> + 'q>> = Box::pin(
                TopoGroupedGraph::new(revset.stream_graph(), as_id)
                    .stream()
                    .filter(move |node| {
                        std::future::ready(!matches!(node, Ok((id, _)) if *id == root))
                    }),
            );
            // skip already-yielded rows
            for _ in 0..state.next_row {
                if stream.next().block_on().is_none() {
                    stream_done = true;
                    break;
                }
            }
            stream
        };

        let immutable_revset = ws.evaluate_immutable()?;
        let is_immutable = immutable_revset.containing_fn();

        Ok(QuerySession {
            ws,
            stream,
            lookahead: None,
            stream_done,
            state,
            is_immutable,
        })
    }

    fn next_node(&mut self) -> Option<Result<GraphNode<CommitId>, RevsetEvaluationError>> {
        if let Some(item) = self.lookahead.take() {
            return Some(item);
        }
        if self.stream_done {
            return None;
        }
        match self.stream.next().block_on() {
            Some(item) => Some(item),
            None => {
                self.stream_done = true;
                None
            }
        }
    }

    fn has_more(&mut self) -> bool {
        if self.lookahead.is_some() {
            return true;
        }
        if self.stream_done {
            return false;
        }
        match self.stream.next().block_on() {
            Some(item) => {
                self.lookahead = Some(item);
                true
            }
            None => {
                self.stream_done = true;
                false
            }
        }
    }

    pub fn get_page(&mut self) -> Result<LogPage> {
        let mut rows: Vec<LogRow> = Vec::with_capacity(self.state.page_size); // output rows to draw
        let mut row = self.state.next_row;
        let max = row + self.state.page_size;

        let root_id = self.ws.repo().store().root_commit_id().clone();

        while let Some(Ok((commit_id, commit_edges))) = self.next_node() {
            // output lines to draw for the current row
            let mut lines: Vec<LogLine> = Vec::new();

            // find an existing stem targeting the current node
            let mut column = self.state.stems.len();
            let mut stem_known_immutable = false;
            let mut padding = 0; // used to offset the commit summary past some edges

            if let Some(slot) = self.find_stem_for_commit(&commit_id) {
                column = slot;
                padding = self.state.stems.len() - column - 1;
            }

            // terminate any existing stem, removing it from the end or leaving a gap
            if column < self.state.stems.len() {
                if let Some(terminated_stem) = &self.state.stems[column] {
                    stem_known_immutable = terminated_stem.known_immutable;
                    lines.push(if terminated_stem.was_inserted {
                        LogLine::FromNode {
                            indirect: terminated_stem.indirect,
                            source: terminated_stem.source,
                            target: LogCoordinates(column, row),
                        }
                    } else {
                        LogLine::ToNode {
                            indirect: terminated_stem.indirect,
                            source: terminated_stem.source,
                            target: LogCoordinates(column, row),
                        }
                    });
                }
                self.state.stems[column] = None;
            }
            // otherwise, slot into any gaps that might exist
            else {
                for (slot, stem) in self.state.stems.iter().enumerate() {
                    if stem.is_none() {
                        column = slot;
                        padding = self.state.stems.len() - slot - 1;
                        break;
                    }
                }
            }

            let known_immutable = if stem_known_immutable {
                Some(true)
            } else {
                Some((self.is_immutable)(&commit_id).block_on()?)
            };

            let header = self
                .ws
                .format_header(&self.ws.get_commit(&commit_id)?, known_immutable)?;

            // remove empty stems on the right edge
            let empty_stems = self
                .state
                .stems
                .iter()
                .rev()
                .take_while(|stem| stem.is_none())
                .count();
            self.state
                .stems
                .truncate(self.state.stems.len() - empty_stems);

            // merge edges into existing stems or add new ones to the right
            let mut next_missing: Option<CommitId> = None;
            'edges: for edge in commit_edges.iter() {
                if edge.target == root_id {
                    continue;
                }
                if edge.edge_type == GraphEdgeType::Missing {
                    next_missing = Some(edge.target.clone());
                }

                let indirect = edge.edge_type != GraphEdgeType::Direct;

                for (slot, stem) in self.state.stems.iter().enumerate() {
                    if let Some(stem) = stem
                        && stem.target == edge.target
                        && self.state.missing_stem != Some(slot)
                    {
                        lines.push(LogLine::ToIntersection {
                            indirect,
                            source: LogCoordinates(column, row),
                            target: LogCoordinates(slot, row + 1),
                        });
                        continue 'edges;
                    }
                }

                for stem in self.state.stems.iter_mut() {
                    if stem.is_none() {
                        *stem = Some(LogStem {
                            source: LogCoordinates(column, row),
                            target: edge.target.clone(),
                            indirect,
                            was_inserted: true,
                            known_immutable: header.is_immutable,
                        });
                        continue 'edges;
                    }
                }

                self.state.stems.push(Some(LogStem {
                    source: LogCoordinates(column, row),
                    target: edge.target.clone(),
                    indirect,
                    was_inserted: false,
                    known_immutable: header.is_immutable,
                }));
            }

            rows.push(LogRow {
                revision: header,
                location: LogCoordinates(column, row),
                padding,
                lines,
            });
            row += 1;

            if let Some(slot) = self.state.missing_stem.take() {
                self.state.stems[slot] = None;
            }

            // stub out missing edges into the next row, reserving the slot so nothing lands under the stub.
            // the stub can't have a row of its own, because the frontend treats locations as row indices
            if let Some(slot) = next_missing
                .take()
                .and_then(|id| self.find_stem_for_commit(&id))
            {
                if let Some(terminated_stem) = &self.state.stems[slot] {
                    rows.last_mut().unwrap().lines.push(LogLine::ToMissing {
                        indirect: terminated_stem.indirect,
                        source: LogCoordinates(column, row - 1),
                        target: LogCoordinates(slot, row),
                    });
                }
                self.state.missing_stem = Some(slot);
            };

            if row == max {
                break;
            }
        }

        self.state.next_row = row;
        let has_more = self.has_more();
        Ok(LogPage { rows, has_more })
    }

    fn find_stem_for_commit(&self, id: &CommitId) -> Option<usize> {
        for (slot, stem) in self.state.stems.iter().enumerate() {
            if let Some(LogStem { target, .. }) = stem
                && target == id
            {
                return Some(slot);
            }
        }

        None
    }
}

#[cfg(test)]
pub fn query_log(ws: &WorkspaceSession, revset_str: &str, max_results: usize) -> Result<LogPage> {
    query_log_ordered(ws, revset_str, max_results, false)
}

#[cfg(test)]
/// [`query_log`] with the row order chosen: `by_date` is newest first across
/// branches, otherwise one branch at a time.
pub fn query_log_ordered(
    ws: &WorkspaceSession,
    revset_str: &str,
    max_results: usize,
    by_date: bool,
) -> Result<LogPage> {
    let state = QueryState::new(max_results).by_date(by_date);
    let revset = ws.evaluate_revset_str(revset_str)?;
    let mut session = QuerySession::new(ws, &*revset, state)?;
    session.get_page()
}

#[cfg(test)]
pub fn query_revision(ws: &WorkspaceSession<'_>, id: &RevId) -> Result<Option<RevHeader>> {
    ws.resolve_optional_id(id)?
        .map(|c| ws.format_header(&c, None))
        .transpose()
}

/// Read display details for a revset (limited to sequences). Returns headers in topological order (children first).
#[cfg(test)]
pub async fn query_revisions(ws: &WorkspaceSession<'_>, set: RevSet) -> Result<RevsResult> {
    query_revisions_from(ws, set, false).await
}

/// [`query_revisions`], a single merge's changes counted from its first parent
/// when `merge_from_first_parent`: what the merge brought into that line, as
/// `git show --first-parent` lists it. Otherwise (and for any other set) they
/// are counted from its parents merged, as `jj diff` does, which leaves a
/// merge that resolved nothing with no changes.
pub async fn query_revisions_from(
    ws: &WorkspaceSession<'_>,
    set: RevSet,
    merge_from_first_parent: bool,
) -> Result<RevsResult> {
    // resolve singleton or arbitrary revset
    let commits = if set.from.change.hex == set.to.change.hex {
        match ws.resolve_optional_id(&set.from)? {
            Some(commit) => vec![commit],
            None => return Ok(RevsResult::NotFound { set }),
        }
    } else {
        match ws.resolve_optional_set(&set)? {
            Some(commits) => commits,
            None => return Ok(RevsResult::NotFound { set }),
        }
    };

    // trees before and after the revset
    let oldest_commit = commits.last().ok_or(anyhow!("slice is_empty()"))?;
    let oldest_parents = oldest_commit.parents().await?;
    let parent_tree = match oldest_parents.as_slice() {
        [first, _, ..] if merge_from_first_parent && commits.len() == 1 => first.tree(),
        _ => rewrite::merge_commit_trees(ws.repo(), &oldest_parents).await?,
    };

    let newest_commit = commits.first().ok_or(anyhow!("slice is_empty()"))?;
    let final_tree = newest_commit.tree();

    // compute combined changes: diff from parents to final
    let mut changes = Vec::new();
    let tree_diff = parent_tree.diff(&final_tree, &EverythingMatcher);
    let conflict_labels = Diff::new(parent_tree.labels(), final_tree.labels());
    format_tree_changes(ws, &mut changes, tree_diff, conflict_labels).await?;

    let mut conflicts = Vec::new();
    let mut entries = final_tree.entries();
    while let Some((path, entry)) = futures_util::StreamExt::next(&mut entries).await {
        if let Ok(entry) = entry
            && !entry.is_resolved()
        {
            match conflicts::materialize_tree_value(
                ws.repo().store(),
                &path,
                entry,
                final_tree.labels(),
            )
            .await?
            {
                MaterializedTreeValue::FileConflict(file) => {
                    let mut hunk_content = vec![];
                    conflicts::materialize_merge_result(
                        &file.contents,
                        &file.labels,
                        &mut hunk_content,
                        &ws.conflict_materialize_options(),
                    )?;
                    let mut hunks = get_unified_hunks(3, &hunk_content, &[])?;
                    if let Some(hunk) = hunks.pop() {
                        conflicts.push(RevConflict {
                            path: ws.format_path(path)?,
                            hunk,
                        });
                    }
                }
                _ => {
                    log::warn!("nonresolved tree entry did not materialise as conflict");
                }
            }
        }
    }

    // details for each revision in the set
    let mut headers = Vec::new();
    let mut known_immutable: Option<bool> = None;
    for commit in &commits {
        // optimization: once we find an immutable revision, its ancestors must be immutable too
        let header = ws.format_header(commit, known_immutable)?;
        if known_immutable.is_none() && header.is_immutable {
            known_immutable = Some(true);
        }
        headers.push(header);
    }

    // optimization: if anything was immutable, the oldest revision's parents must also be immutable
    let parents = oldest_commit
        .parents()
        .await?
        .iter()
        .map(|p| ws.format_header(p, known_immutable))
        .collect::<Result<Vec<_>, _>>()?;

    Ok(RevsResult::Detail {
        set,
        headers,
        parents,
        changes,
        conflicts,
    })
}

/// What changes between two revisions' trees, as `jj diff --from --to`: `to`
/// is the header and `from` the one parent, so the answer reads as a revision
/// on `from`. Unlike a set, the two need not be related, and `from`'s own
/// changes are not counted.
pub async fn query_comparison(
    ws: &WorkspaceSession<'_>,
    from: RevId,
    to: RevId,
) -> Result<RevsResult> {
    let set = RevSet {
        from: from.clone(),
        to: to.clone(),
    };
    let (Some(from_commit), Some(to_commit)) =
        (ws.resolve_optional_id(&from)?, ws.resolve_optional_id(&to)?)
    else {
        return Ok(RevsResult::NotFound { set });
    };

    let from_tree = from_commit.tree();
    let to_tree = to_commit.tree();
    let mut changes = Vec::new();
    let tree_diff = from_tree.diff(&to_tree, &EverythingMatcher);
    let conflict_labels = Diff::new(from_tree.labels(), to_tree.labels());
    format_tree_changes(ws, &mut changes, tree_diff, conflict_labels).await?;

    Ok(RevsResult::Detail {
        set,
        headers: vec![ws.format_header(&to_commit, None)?],
        parents: vec![ws.format_header(&from_commit, None)?],
        changes,
        conflicts: Vec::new(),
    })
}

pub fn query_remotes(
    ws: &WorkspaceSession,
    tracking_bookmark: Option<String>,
) -> Result<Vec<String>> {
    let git_repo = match ws.git_repo() {
        Some(git_repo) => git_repo,
        None => return Err(anyhow!("No git backend")),
    };

    let all_remotes = get_git_remote_names(&git_repo);

    let matching_remotes = match tracking_bookmark {
        Some(bookmark_name) => all_remotes
            .into_iter()
            .filter(|remote_name| {
                let remote_name_ref = RemoteNameBuf::from(remote_name);
                let bookmark_name_ref = RefNameBuf::from(bookmark_name.clone());
                let remote_ref_symbol = RemoteRefSymbol {
                    name: &bookmark_name_ref,
                    remote: &remote_name_ref,
                };
                let remote_ref = ws.view().get_remote_bookmark(remote_ref_symbol);
                !remote_ref.is_absent() && remote_ref.is_tracked()
            })
            .collect(),
        None => all_remotes,
    };

    Ok(matching_remotes)
}

async fn format_tree_changes(
    ws: &WorkspaceSession<'_>,
    changes: &mut Vec<RevChange>,
    mut tree_diff: TreeDiffStream<'_>,
    conflict_labels: Diff<&ConflictLabels>,
) -> Result<()> {
    let store = ws.repo().store();
    let materialize_options = ws.conflict_materialize_options();

    while let Some(TreeDiffEntry { path, values }) = tree_diff.next().await {
        let diff = values?;
        let before = &diff.before;
        let after = &diff.after;

        let kind = if before.is_present() && after.is_present() {
            ChangeKind::Modified
        } else if before.is_absent() {
            ChangeKind::Added
        } else {
            ChangeKind::Deleted
        };

        let has_conflict = !after.is_resolved();

        let before_future =
            conflicts::materialize_tree_value(store, &path, before.clone(), conflict_labels.before);
        let after_future =
            conflicts::materialize_tree_value(store, &path, after.clone(), conflict_labels.after);
        let (before_value, after_value) = try_join!(before_future, after_future)?;

        let hunks =
            get_value_hunks(3, &path, before_value, after_value, &materialize_options).await?;

        changes.push(RevChange {
            path: ws.format_path(path)?,
            kind,
            has_conflict,
            hunks,
        });
    }
    Ok(())
}

async fn get_value_hunks(
    num_context_lines: usize,
    path: &RepoPath,
    left_value: MaterializedTreeValue,
    right_value: MaterializedTreeValue,
    materialize_options: &ConflictMaterializeOptions,
) -> Result<Vec<ChangeHunk>> {
    if left_value.is_absent() {
        let right_part = get_value_contents(path, right_value, materialize_options).await?;
        get_unified_hunks(num_context_lines, &[], &right_part)
    } else if right_value.is_present() {
        let left_part = get_value_contents(path, left_value, materialize_options).await?;
        let right_part = get_value_contents(path, right_value, materialize_options).await?;
        get_unified_hunks(num_context_lines, &left_part, &right_part)
    } else {
        let left_part = get_value_contents(path, left_value, materialize_options).await?;
        get_unified_hunks(num_context_lines, &left_part, &[])
    }
}

async fn get_value_contents(
    path: &RepoPath,
    value: MaterializedTreeValue,
    materialize_options: &ConflictMaterializeOptions,
) -> Result<Vec<u8>> {
    match value {
        MaterializedTreeValue::Absent => Err(anyhow!(
            "Absent path {path:?} in diff should have been handled by caller"
        )),
        MaterializedTreeValue::File(MaterializedFileValue { mut reader, .. }) => {
            let mut contents = vec![];
            reader.read_to_end(&mut contents).await?;

            let start = &contents[..8000.min(contents.len())]; // same heuristic git uses
            let is_binary = start.contains(&b'\0');
            if is_binary {
                contents.clear();
                contents.push_str("(binary)");
            }
            Ok(contents)
        }
        MaterializedTreeValue::Symlink { target, .. } => Ok(target.into_bytes()),
        MaterializedTreeValue::GitSubmodule(_) => Ok("(submodule)".to_owned().into_bytes()),
        MaterializedTreeValue::FileConflict(file) => {
            let mut hunk_content = vec![];
            conflicts::materialize_merge_result(
                &file.contents,
                &file.labels,
                &mut hunk_content,
                materialize_options,
            )?;
            Ok(hunk_content)
        }
        MaterializedTreeValue::OtherConflict { id, labels } => {
            Ok(id.describe(&labels).into_bytes())
        }
        MaterializedTreeValue::Tree(_) => Err(anyhow!("Unexpected tree in diff at path {path:?}")),
        MaterializedTreeValue::AccessDenied(error) => Err(anyhow!(error)),
    }
}

fn get_unified_hunks(
    num_context_lines: usize,
    left_content: &[u8],
    right_content: &[u8],
) -> Result<Vec<ChangeHunk>> {
    let mut hunks = Vec::new();

    for hunk in unified_diff_hunks(
        left_content,
        right_content,
        &UnifiedDiffOptions {
            context: num_context_lines,
            line_diff: LineDiffOptions {
                compare_mode: LineCompareMode::Exact,
            },
        },
    ) {
        let location = ChangeLocation {
            from_file: ChangeRange {
                start: hunk.left_line_range.start,
                len: hunk.left_line_range.len(),
            },
            to_file: ChangeRange {
                start: hunk.right_line_range.start,
                len: hunk.right_line_range.len(),
            },
        };

        let mut lines = Vec::new();
        for (line_type, tokens) in hunk.lines {
            let mut formatter: Vec<u8> = vec![];
            match line_type {
                DiffLineType::Context => {
                    write!(formatter, " ")?;
                }
                DiffLineType::Removed => {
                    write!(formatter, "-")?;
                }
                DiffLineType::Added => {
                    write!(formatter, "+")?;
                }
            }

            for (token_type, content) in tokens {
                match token_type {
                    DiffTokenType::Matching => formatter.write_all(content)?,
                    DiffTokenType::Different => formatter.write_all(content)?, // XXX mark this for GUI display
                }
            }

            lines.push(String::from_utf8_lossy(&formatter).into_owned());
        }

        hunks.push(ChangeHunk {
            location,
            lines: MultilineString { lines },
        });
    }

    Ok(hunks)
}

/**************************/
/* from jj_cli::diff_util */
/**************************/

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnifiedDiffOptions {
    /// Number of context lines to show.
    pub context: usize,
    /// How lines are tokenized and compared.
    pub line_diff: LineDiffOptions,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DiffLineType {
    Context,
    Removed,
    Added,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DiffTokenType {
    Matching,
    Different,
}

type DiffTokenVec<'content> = Vec<(DiffTokenType, &'content [u8])>;

struct UnifiedDiffHunk<'content> {
    left_line_range: Range<usize>,
    right_line_range: Range<usize>,
    lines: Vec<(DiffLineType, DiffTokenVec<'content>)>,
}

impl<'content> UnifiedDiffHunk<'content> {
    fn extend_context_lines(&mut self, lines: impl IntoIterator<Item = &'content [u8]>) {
        let old_len = self.lines.len();
        self.lines.extend(lines.into_iter().map(|line| {
            let tokens = vec![(DiffTokenType::Matching, line)];
            (DiffLineType::Context, tokens)
        }));
        self.left_line_range.end += self.lines.len() - old_len;
        self.right_line_range.end += self.lines.len() - old_len;
    }

    fn extend_removed_lines(&mut self, lines: impl IntoIterator<Item = DiffTokenVec<'content>>) {
        let old_len = self.lines.len();
        self.lines
            .extend(lines.into_iter().map(|line| (DiffLineType::Removed, line)));
        self.left_line_range.end += self.lines.len() - old_len;
    }

    fn extend_added_lines(&mut self, lines: impl IntoIterator<Item = DiffTokenVec<'content>>) {
        let old_len = self.lines.len();
        self.lines
            .extend(lines.into_iter().map(|line| (DiffLineType::Added, line)));
        self.right_line_range.end += self.lines.len() - old_len;
    }
}

fn unified_diff_hunks<'content>(
    left_content: &'content [u8],
    right_content: &'content [u8],
    options: &UnifiedDiffOptions,
) -> Vec<UnifiedDiffHunk<'content>> {
    let mut hunks = vec![];
    let mut current_hunk = UnifiedDiffHunk {
        left_line_range: 1..1,
        right_line_range: 1..1,
        lines: vec![],
    };
    let diff = diff_by_line([left_content, right_content], &options.line_diff);
    let mut diff_hunks = diff.hunks().peekable();
    while let Some(hunk) = diff_hunks.next() {
        match hunk.kind {
            DiffHunkKind::Matching => {
                // Just use the right (i.e. new) content. We could count the
                // number of skipped lines separately, but the number of the
                // context lines should match the displayed content.
                let [_, right] = hunk.contents[..].try_into().unwrap();
                let mut lines = right.split_inclusive(|b| *b == b'\n').fuse();
                if !current_hunk.lines.is_empty() {
                    // The previous hunk line should be either removed/added.
                    current_hunk.extend_context_lines(lines.by_ref().take(options.context));
                }
                let before_lines = if diff_hunks.peek().is_some() {
                    lines.by_ref().rev().take(options.context).collect()
                } else {
                    vec![] // No more hunks
                };
                let num_skip_lines = lines.count();
                if num_skip_lines > 0 {
                    let left_start = current_hunk.left_line_range.end + num_skip_lines;
                    let right_start = current_hunk.right_line_range.end + num_skip_lines;
                    if !current_hunk.lines.is_empty() {
                        hunks.push(current_hunk);
                    }
                    current_hunk = UnifiedDiffHunk {
                        left_line_range: left_start..left_start,
                        right_line_range: right_start..right_start,
                        lines: vec![],
                    };
                }
                // The next hunk should be of DiffHunk::Different type if any.
                current_hunk.extend_context_lines(before_lines.into_iter().rev());
            }
            DiffHunkKind::Different => {
                let (left_lines, right_lines) =
                    unzip_diff_hunks_to_lines(ContentDiff::by_word(hunk.contents).hunks());
                current_hunk.extend_removed_lines(left_lines);
                current_hunk.extend_added_lines(right_lines);
            }
        }
    }
    if !current_hunk.lines.is_empty() {
        hunks.push(current_hunk);
    }
    hunks
}

/// Splits `(left, right)` hunk pairs into `(left_lines, right_lines)`.
#[allow(dead_code)]
fn unzip_diff_hunks_to_lines<'content, I>(
    diff_hunks: I,
) -> (Vec<DiffTokenVec<'content>>, Vec<DiffTokenVec<'content>>)
where
    I: IntoIterator,
    I::Item: Borrow<DiffHunk<'content>>,
{
    let mut left_lines: Vec<DiffTokenVec<'content>> = vec![];
    let mut right_lines: Vec<DiffTokenVec<'content>> = vec![];
    let mut left_tokens: DiffTokenVec<'content> = vec![];
    let mut right_tokens: DiffTokenVec<'content> = vec![];

    for hunk in diff_hunks {
        let hunk = hunk.borrow();
        match hunk.kind {
            DiffHunkKind::Matching => {
                // TODO: add support for unmatched contexts
                debug_assert!(hunk.contents.iter().all_equal());
                for token in hunk.contents[0].split_inclusive(|b| *b == b'\n') {
                    left_tokens.push((DiffTokenType::Matching, token));
                    right_tokens.push((DiffTokenType::Matching, token));
                    if token.ends_with(b"\n") {
                        left_lines.push(mem::take(&mut left_tokens));
                        right_lines.push(mem::take(&mut right_tokens));
                    }
                }
            }
            DiffHunkKind::Different => {
                let [left, right] = hunk.contents[..]
                    .try_into()
                    .expect("hunk should have exactly two inputs");
                for token in left.split_inclusive(|b| *b == b'\n') {
                    left_tokens.push((DiffTokenType::Different, token));
                    if token.ends_with(b"\n") {
                        left_lines.push(mem::take(&mut left_tokens));
                    }
                }
                for token in right.split_inclusive(|b| *b == b'\n') {
                    right_tokens.push((DiffTokenType::Different, token));
                    if token.ends_with(b"\n") {
                        right_lines.push(mem::take(&mut right_tokens));
                    }
                }
            }
        }
    }

    if !left_tokens.is_empty() {
        left_lines.push(left_tokens);
    }
    if !right_tokens.is_empty() {
        right_lines.push(right_tokens);
    }
    (left_lines, right_lines)
}

fn diff_by_line<'input, T: AsRef<[u8]> + ?Sized + 'input>(
    inputs: impl IntoIterator<Item = &'input T>,
    options: &LineDiffOptions,
) -> jj_lib::diff::ContentDiff<'input> {
    // TODO: If we add --ignore-blank-lines, its tokenizer will have to attach
    // blank lines to the preceding range. Maybe it can also be implemented as a
    // post-process (similar to refine_changed_regions()) that expands unchanged
    // regions across blank lines.
    match options.compare_mode {
        LineCompareMode::Exact => {
            ContentDiff::for_tokenizer(inputs, find_line_ranges, CompareBytesExactly)
        }
        LineCompareMode::IgnoreAllSpace => {
            ContentDiff::for_tokenizer(inputs, find_line_ranges, CompareBytesIgnoreAllWhitespace)
        }
        LineCompareMode::IgnoreSpaceChange => {
            ContentDiff::for_tokenizer(inputs, find_line_ranges, CompareBytesIgnoreWhitespaceAmount)
        }
    }
}

fn commit_id_identity(commit_id: &CommitId) -> &CommitId {
    commit_id
}

/// Files larger than this are not read whole for the file view or blame.
const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;

/// Every file in revision `id`'s tree, by repository path in the tree's
/// order, as `jj file list` lists them (conflicted files included).
pub async fn query_tree_files(ws: &WorkspaceSession<'_>, id: &RevId) -> Result<Vec<String>> {
    let commit = ws.resolve_commit_id(&id.commit)?;
    let tree = commit.tree();
    let mut paths = Vec::new();
    let mut entries = tree.entries();
    while let Some((path, value)) = futures_util::StreamExt::next(&mut entries).await {
        value?;
        paths.push(path.as_internal_file_string().to_owned());
    }
    Ok(paths)
}

/// Reads `path` as it is in the revision `id`.
pub async fn query_file(
    ws: &WorkspaceSession<'_>,
    id: &RevId,
    path: &TreePath,
) -> Result<FileContent> {
    let commit = ws.resolve_commit_id(&id.commit)?;
    let repo_path = RepoPath::from_internal_string(&path.repo_path)?;
    let tree = commit.tree();
    let value = tree.path_value(repo_path).await?;
    if value.is_absent() {
        return Ok(FileContent {
            text: String::new(),
            binary: false,
            missing: true,
            unwritable: None,
        });
    }
    let value =
        conflicts::materialize_tree_value(ws.repo().store(), repo_path, value, tree.labels())
            .await?;
    let unwritable = match &value {
        MaterializedTreeValue::FileConflict(file) => conflict_text_refusal(file),
        MaterializedTreeValue::OtherConflict { .. } => Some(NOT_A_FILE),
        _ => None,
    };
    // the Resolve tab reads the conflict's sides from git's markers, whatever
    // ui.conflict-marker-style the diffs show
    let materialize_options = ConflictMaterializeOptions {
        marker_style: ConflictMarkerStyle::Git,
        ..ws.conflict_materialize_options()
    };
    let (bytes, binary) = read_whole(repo_path, value, &materialize_options).await?;
    // a side with a NUL byte: binary, as an unconflicted file is
    let binary = binary || unwritable == Some(BINARY_SIDE);
    Ok(FileContent {
        text: if binary {
            String::new()
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        },
        binary,
        missing: false,
        unwritable: unwritable.map(str::to_owned),
    })
}

const BINARY_SIDE: &str = "A side is binary: resolve it in a merge tool.";

/// A conflict with a side that is not a regular file (a symlink, a folder, a
/// submodule): jj's merge tools resolve only files.
pub(crate) const NOT_A_FILE: &str = "A side is not a regular file: resolve it in the working copy.";

/// Why a file conflict's resolution cannot be written as text, as the
/// Resolve tab writes it: a side that is binary or not UTF-8 (the text read
/// is lossy, and writing it back would change the bytes outside the
/// conflicts too), or a side that deletes the file (text would leave an
/// empty file where the side has none). A side's whole file is still taken.
/// Binary comes first: `query_file` reads the file as binary on it.
pub(crate) fn conflict_text_refusal(file: &MaterializedFileConflictValue) -> Option<&'static str> {
    // the same heuristic git uses, over each side
    if file
        .contents
        .iter()
        .any(|side| side[..8000.min(side.len())].contains(&b'\0'))
    {
        return Some(BINARY_SIDE);
    }
    if file.ids.adds().any(Option::is_none) {
        return Some("A side deletes the file: take a side, or use a merge tool.");
    }
    if file
        .contents
        .iter()
        .any(|side| std::str::from_utf8(side).is_err())
    {
        return Some("A side is not UTF-8 text: take a side, or use a merge tool.");
    }
    None
}

/// The revision that last changed each line of `path` as it is in `id`, the
/// way `jj file annotate` finds it (every revision is in the domain).
pub async fn query_annotation(
    ws: &WorkspaceSession<'_>,
    id: &RevId,
    path: &TreePath,
) -> Result<FileAnnotation> {
    let commit = ws.resolve_commit_id(&id.commit)?;
    let repo_path = RepoPath::from_internal_string(&path.repo_path)?;
    let mut annotator = FileAnnotator::from_commit(&commit, repo_path).await?;
    let starting = annotator.to_annotation();
    let text_start: &[u8] = starting.text();
    if text_start[..8000.min(text_start.len())].contains(&b'\0') {
        return Ok(FileAnnotation {
            lines: Vec::new(),
            blocks: Vec::new(),
            binary: true,
        });
    }
    if text_start.len() > MAX_FILE_BYTES {
        return Err(anyhow!("{} is too large to annotate", path.repo_path));
    }
    annotator
        .compute(ws.repo(), &RevsetExpression::all())
        .await?;
    let annotation = annotator.to_annotation();

    let mut lines = Vec::new();
    // the annotation holds each line's commit: a block takes it as it is
    let mut runs: Vec<(&jj_lib::commit::Commit, usize, usize)> = Vec::new();
    for (origin, line) in annotation.lines() {
        // Err: the line comes from outside the domain; its commit is still the answer
        let commit = origin.unwrap_or_else(|commit| commit);
        let text = String::from_utf8_lossy(line);
        lines.push(text.trim_end_matches(['\n', '\r']).to_owned());
        match runs.last_mut() {
            Some((last, _, len)) if last.id() == commit.id() => *len += 1,
            _ => runs.push((commit, lines.len() - 1, 1)),
        }
    }
    // blame does not show immutability, so skip that check for every block
    let mut headers: HashMap<&CommitId, RevHeader> = HashMap::new();
    let mut blocks = Vec::with_capacity(runs.len());
    for (commit, start, len) in runs {
        let header = match headers.get(commit.id()) {
            Some(header) => header.clone(),
            None => {
                let header = ws.format_header(commit, Some(false))?;
                headers.insert(commit.id(), header.clone());
                header
            }
        };
        blocks.push(AnnotationBlock { start, len, header });
    }
    Ok(FileAnnotation {
        lines,
        blocks,
        binary: false,
    })
}

/// Revisions that changed `path`, newest first, among the ancestors of `id`
/// (the file's history as seen from that revision).
pub fn query_file_history(
    ws: &WorkspaceSession<'_>,
    id: &RevId,
    path: &TreePath,
    limit: usize,
) -> Result<Vec<RevHeader>> {
    let revset = format!(
        "::{} & files(root-file:{})",
        id.commit.hex,
        revset_string_literal(&path.repo_path)
    );
    query_headers(ws, &revset, limit)
}

/// The changes a pull request makes, as a code host shows them: from the best
/// common ancestor of `base` and `head` (both full commit ids) to `head`.
/// `None` when either commit is not in the repository (not fetched, or from a
/// fork), so the caller can ask the host instead.
pub async fn query_commit_range_diff(
    ws: &WorkspaceSession<'_>,
    base: &str,
    head: &str,
) -> Result<Option<Vec<RevChange>>> {
    let (Some(base), Some(head)) = (CommitId::try_from_hex(base), CommitId::try_from_hex(head))
    else {
        return Ok(None);
    };
    let repo = ws.repo();
    let index = repo.index();
    if !index.has_id(&base).await? || !index.has_id(&head).await? {
        return Ok(None);
    }
    let store = repo.store();
    let from = match index
        .common_ancestors(std::slice::from_ref(&base), std::slice::from_ref(&head))
        .await?
        .first()
    {
        Some(ancestor) => store.get_commit_async(ancestor).await?,
        // unrelated histories: what the base branch has
        None => store.get_commit_async(&base).await?,
    };
    let to = store.get_commit_async(&head).await?;
    let (from_tree, to_tree) = (from.tree(), to.tree());
    let mut changes = Vec::new();
    let tree_diff = from_tree.diff(&to_tree, &EverythingMatcher);
    let labels = Diff::new(from_tree.labels(), to_tree.labels());
    format_tree_changes(ws, &mut changes, tree_diff, labels).await?;
    Ok(Some(changes))
}

/// Headers of the first `limit` revisions of `revset`, newest first. Unlike
/// a log query it keeps no paging state, so it can run beside the log.
pub fn query_headers(
    ws: &WorkspaceSession<'_>,
    revset: &str,
    limit: usize,
) -> Result<Vec<RevHeader>> {
    let revset = ws.evaluate_revset_str(revset)?;
    // one evaluation of immutable_heads() for every header, as the log does
    let immutable = ws.evaluate_immutable()?;
    let is_immutable = immutable.containing_fn();
    let mut stream = revset.stream().commits(ws.repo().store());
    let mut headers = Vec::new();
    while headers.len() < limit {
        match stream.try_next().block_on()? {
            Some(commit) => {
                let known = is_immutable(commit.id()).block_on()?;
                headers.push(ws.format_header(&commit, Some(known))?)
            }
            None => break,
        }
    }
    Ok(headers)
}

/// A revset string literal for `text`, escaped the way jj's parser reads it.
fn revset_string_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// File bytes and whether they are binary; other values read as
/// `get_value_contents` shows them.
async fn read_whole(
    path: &RepoPath,
    value: MaterializedTreeValue,
    materialize_options: &ConflictMaterializeOptions,
) -> Result<(Vec<u8>, bool)> {
    match value {
        MaterializedTreeValue::File(MaterializedFileValue { mut reader, .. }) => {
            let mut contents = vec![];
            reader.read_to_end(&mut contents).await?;
            if contents.len() > MAX_FILE_BYTES {
                return Err(anyhow!(
                    "{} is too large to show",
                    path.as_internal_file_string()
                ));
            }
            // same heuristic git uses
            let binary = contents[..8000.min(contents.len())].contains(&b'\0');
            Ok((contents, binary))
        }
        other => Ok((
            get_value_contents(path, other, materialize_options).await?,
            false,
        )),
    }
}
