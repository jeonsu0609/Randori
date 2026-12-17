//! Request types that modify the repository. Each mutation struct implements
//! the [`Mutation`](crate::worker::Mutation) trait, which defines how the
//! change is executed on the worker thread.

use super::*;

/// Common options for all mutations
#[derive(Deserialize, Debug, Default)]
pub struct MutationOptions {
    pub ignore_immutable: bool,
}

/// Common result type for mutating commands
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "type")]
#[allow(clippy::large_enum_variant)]
pub enum MutationResult {
    Unchanged,
    Updated {
        new_status: RepoStatus,
        new_selection: Option<RevHeader>,
    },
    Reconfigured {
        new_config: RepoConfig,
    },
    InputRequired {
        request: InputRequest,
    },
    PreconditionError {
        message: String,
    },
    InternalError {
        message: MultilineString,
    },
}

/// Specifies which bookmarks/remotes to push or fetch
#[derive(Deserialize, Debug)]
#[serde(tag = "type")]
pub enum GitRefspec {
    AllBookmarks {
        remote_name: String,
    },
    AllRemotes {
        bookmark_ref: StoreRef,
    },
    RemoteBookmark {
        remote_name: String,
        bookmark_ref: StoreRef,
    },
}

/// Global pseudomutation: creates a repository from a URL
#[derive(Deserialize)]
pub struct CloneRepository {
    pub url: String,
    pub path: String,
    pub colocated: bool,
}

/// Global pseudomutation: creates a repository
#[derive(Deserialize)]
pub struct InitRepository {
    pub path: String,
    pub colocated: bool,
}

/// Makes a revision the working copy
#[derive(Deserialize, Debug)]
pub struct CheckoutRevision {
    pub id: RevId,
}

/// Creates a new revision and makes it the working copy
#[derive(Deserialize, Debug)]
pub struct CreateRevision {
    pub set: RevSet,
}

/// Creates a new revision between two changes and makes it the working copy
#[derive(Deserialize, Debug)]
pub struct CreateRevisionBetween {
    pub after_id: CommitId,
    pub before_id: RevId,
}

/// Inserts revisions between two points in the graph.
#[derive(Deserialize, Debug)]
pub struct InsertRevisions {
    pub set: RevSet,
    pub after_id: RevId,
    pub before_id: RevId,
}

/// Rebases revisions onto new parents.
#[derive(Deserialize, Debug)]
pub struct MoveRevisions {
    pub set: RevSet,
    pub parent_ids: Vec<RevId>,
}

/// Rebases a bookmark's branch onto a revision, as `jj rebase -b`: every
/// revision the bookmark leads to that the new parent does not have, with
/// their descendants. The bookmark follows its revision.
#[derive(Deserialize, Debug)]
pub struct RebaseBranch {
    pub bookmark_name: String,
    pub parent_id: RevId,
}

/// Sets a revision's parents (used to add/remove parents from merge commits)
#[derive(Deserialize, Debug)]
pub struct AdoptRevision {
    pub id: RevId,
    pub parent_ids: Vec<CommitId>,
}

/// Moves a single diff hunk from one revision to another.
#[derive(Deserialize, Debug)]
pub struct MoveHunk {
    pub from_id: RevId,
    pub to_id: CommitId,
    pub path: TreePath,
    pub hunk: ChangeHunk,
}

/// Stops tracking files the working copy picked up although another commit
/// ignores them: adds them to the git repository's `info/exclude` (never
/// committed) and untracks them, leaving the files on disk.
#[derive(Deserialize, Debug)]
pub struct IgnoreNewFiles {
    pub paths: Vec<TreePath>,
}

/// Copies a single diff hunk from one revision into another.
#[derive(Deserialize, Debug)]
pub struct CopyHunk {
    pub from_id: CommitId, // limitation: we don't know parent chids because they are more expensive to look up
    pub to_id: RevId,
    pub path: TreePath,
    pub hunk: ChangeHunk,
}

/// Updates a revision's description
#[derive(Deserialize, Debug)]
pub struct DescribeRevision {
    pub id: RevId,
    pub new_description: String,
    pub reset_author: bool,
}

/// Creates a copy of the selected revisions with the same parents and content
#[derive(Deserialize, Debug)]
pub struct DuplicateRevisions {
    pub set: RevSet,
}

/// Abandons revisions, rebasing their children onto their parents.
#[derive(Deserialize, Debug)]
pub struct AbandonRevisions {
    pub set: RevSet,
}

/// Adds changes to the working copy which reverse the effect of the selected revisions
#[derive(Deserialize, Debug)]
pub struct BackoutRevisions {
    pub set: RevSet,
}

/// Moves file-level changes from one revision to another.
#[derive(Deserialize, Debug)]
pub struct MoveChanges {
    pub from: RevSet,
    pub to_id: CommitId, // limitation: we don't know parent change ids because they are more expensive to look up
    pub paths: Vec<TreePath>,
}

/// Splits a revision in two, as `jj split` does: the revision keeps its
/// change id and only the changes to `paths` and the lines in `hunks`,
/// described with `description`; a new revision on it has the rest, with the
/// old description, and the revision's bookmarks, children and working copy
/// move to it. A working copy split stays the working copy, as a new change.
#[derive(Deserialize, Debug)]
pub struct SplitRevision {
    pub id: RevId,
    /// Files whose changes all go.
    pub paths: Vec<TreePath>,
    /// Files of which some lines go: their hunks, each with only the lines
    /// that go changed (the rest of it as context, see [`FileHunks`]).
    #[serde(default)]
    pub hunks: Vec<FileHunks>,
    pub description: String,
}

/// Commits the working copy `id` with `description`, as `jj commit` does:
/// it is described, and a new empty working copy starts on it. With `paths`
/// or `hunks`, as `jj commit -i` does: the described revision keeps only those
/// changes, and the new working copy has the rest.
#[derive(Deserialize, Debug)]
pub struct CommitChanges {
    pub id: RevId,
    pub description: String,
    /// Files whose changes all go into the commit.
    #[serde(default)]
    pub paths: Vec<TreePath>,
    /// Files of which some lines go: their hunks, each with only the lines
    /// that go changed (see [`FileHunks`]).
    #[serde(default)]
    pub hunks: Vec<FileHunks>,
}

/// Hunks of one file against the revision's parent. A hunk may hold only
/// some of its changes, as `git add -p` edits one: a deletion left behind is
/// a context line there, an addition left behind is not in it.
#[derive(Deserialize, Debug, Clone)]
pub struct FileHunks {
    pub path: TreePath,
    pub hunks: Vec<ChangeHunk>,
}

/// Copies file-level changes from one revision into another.
#[derive(Deserialize, Debug)]
pub struct CopyChanges {
    pub from_id: CommitId, // limitation: we don't know parent change ids because they are more expensive to look up
    pub to_set: RevSet,
    pub paths: Vec<TreePath>,
}

/// Starts tracking a remote bookmark locally.
#[derive(Deserialize, Debug)]
pub struct TrackBookmark {
    pub r#ref: StoreRef,
}

/// Stops tracking a remote bookmark locally.
#[derive(Deserialize, Debug)]
pub struct UntrackBookmark {
    pub r#ref: StoreRef,
}

/// Renames a local bookmark.
#[derive(Deserialize, Debug)]
pub struct RenameBookmark {
    pub r#ref: StoreRef,
    pub new_name: String,
}

/// Creates a new bookmark or tag on a revision.
#[derive(Deserialize, Debug)]
pub struct CreateRef {
    pub id: RevId,
    pub r#ref: StoreRef,
}

/// Deletes a bookmark or tag.
#[derive(Deserialize, Debug)]
pub struct DeleteRef {
    pub r#ref: StoreRef,
}

/// Moves a bookmark or tag to a different revision.
#[derive(Deserialize, Debug)]
pub struct MoveRef {
    pub r#ref: StoreRef,
    pub to_id: RevId,
}

/// Pushes bookmarks to a git remote.
#[derive(Deserialize, Debug)]
pub struct GitPush {
    pub refspec: GitRefspec,
    #[serde(default)]
    pub input: Option<InputResponse>,
}

/// Fetches bookmarks from a git remote.
#[derive(Deserialize, Debug)]
pub struct GitFetch {
    pub refspec: GitRefspec,
    /// Response from a previous InputRequired.
    /// If None and credentials are needed, the mutation returns InputRequired.
    #[serde(default)]
    pub input: Option<InputResponse>,
}

/// Restores the repo to before the most recent jj operation. Repeated undos step further back.
#[derive(Deserialize, Debug)]
pub struct UndoOperation;

/// Restores the repo to before the most recent undo, if nothing else has happened since.
#[derive(Deserialize, Debug)]
pub struct RedoOperation;

/// Forgets a workspace, removing it from the repository.
/// If the workspace's working copy commit is empty, it is abandoned.
#[derive(Deserialize, Debug)]
pub struct ForgetWorkspace {
    pub name: String,
}

/// Global pseudomutation: opens another workspace of this repo, in a new window
/// if the platform has them.
#[derive(Deserialize, Debug)]
pub struct OpenWorkspace {
    pub name: String,
}

/// Renames a workspace.
#[derive(Deserialize, Debug)]
pub struct RenameWorkspace {
    pub name: String,
    pub new_name: String,
}

/// Opens a file's diff in the user's configured external diff tool
#[derive(Deserialize, Debug)]
pub struct ExternalDiff {
    pub id: RevId,
    pub path: TreePath,
    /// A program and its arguments to open instead of `ui.diff-formatter`,
    /// `$left` and `$right` standing for the two files (Randori's own
    /// choice of a diff application).
    #[serde(default)]
    pub tool: Option<Vec<String>>,
    /// A merge's file from its first parent, as the inspector lists an
    /// immutable merge's files, not from its parents merged.
    #[serde(default)]
    pub from_first_parent: bool,
}

/// Resolves a file's conflict in the user's configured external merge tool
#[derive(Deserialize, Debug)]
pub struct ExternalResolve {
    pub id: RevId,
    pub path: TreePath,
}

/// Resolves a file's conflict in a revision without a tool: the revision is
/// rewritten with the file resolved, as `jj resolve -r` does, and jj rebases
/// the revisions on it.
#[derive(Deserialize, Debug)]
pub struct ResolveFile {
    pub id: RevId,
    pub path: TreePath,
    pub resolution: FileResolution,
}

/// What a conflicted file becomes.
#[derive(Deserialize, Debug)]
pub enum FileResolution {
    /// This text, the conflicts chosen in it.
    Text(String),
    /// One side's whole file (0: the first, 1: the second), as
    /// `jj resolve --tool :ours` or `:theirs`; two-sided conflicts only.
    Side(usize),
}
