use super::{mkid, mkrepo, revs};
use crate::messages::{
    RevSet, StoreRef, TreePath,
    queries::{LogCoordinates, LogLine, RevsResult},
};
use crate::worker::{WorkerSession, WorkspaceSession, queries};
use anyhow::Result;
use assert_matches::assert_matches;
use std::collections::HashSet;

#[tokio::test]
async fn log_all() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let all_rows = queries::query_log(&ws, "all()", 100)?;

    // the 24 commits of the fixture, less jj's root, which the log leaves out
    assert_eq!(23, all_rows.rows.len());
    assert!(!all_rows.has_more);

    Ok(())
}

#[tokio::test]
async fn log_paged() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let page_rows = queries::query_log(&ws, "all()", 6)?;

    assert_eq!(6, page_rows.rows.len());
    assert!(page_rows.has_more);

    Ok(())
}

#[tokio::test]
async fn log_subset() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let several_rows = queries::query_log(&ws, "bookmarks()", 100)?;

    assert_eq!(4, several_rows.rows.len());

    Ok(())
}

#[tokio::test]
async fn log_missing_edge() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    // small_child's parent is elided, and the stub for it must not take up a row
    let page = queries::query_log(&ws, "vnstymnv | wnpusytq | ywknyuol", 100)?;

    let ids: Vec<_> = page
        .rows
        .iter()
        .map(|row| row.revision.id.commit.hex.as_str())
        .collect();
    assert_eq!(
        vec![
            revs::small_child().commit.hex,
            revs::main_bookmark().commit.hex,
            revs::immutable_bookmark().commit.hex,
        ],
        ids
    );
    for (index, row) in page.rows.iter().enumerate() {
        assert_eq!(index, row.location.1);
    }
    assert_matches!(
        &page.rows[0].lines[..],
        [LogLine::ToMissing {
            target: LogCoordinates(_, 1),
            ..
        }]
    );

    Ok(())
}

#[tokio::test]
async fn log_mutable() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let single_row = queries::query_log(&ws, "wnpusytq", 100)?
        .rows
        .pop()
        .unwrap();

    assert!(!single_row.revision.is_immutable);

    Ok(())
}

#[tokio::test]
async fn log_immutable() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let single_row = queries::query_log(&ws, "ywknyuol", 100)?
        .rows
        .pop()
        .unwrap();

    assert!(single_row.revision.is_immutable);

    Ok(())
}

#[tokio::test]
async fn revision() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let header = queries::query_revision(&ws, &revs::main_bookmark())?.expect("revision exists");

    assert_matches!(
        header.refs.as_slice(),
        [StoreRef::LocalBookmark { bookmark_name, .. }] if bookmark_name == "main"
    );

    Ok(())
}

/// Test that querying a conflicted revision includes conflict markers in the hunks.
/// The conflict labels from the trees should be passed through to materialize_tree_value().
#[tokio::test]
async fn revision_with_conflict() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let id = revs::conflict_bookmark();
    let result = queries::query_revisions(
        &ws,
        RevSet {
            from: id.clone(),
            to: id,
        },
    )
    .await?;

    let RevsResult::Detail {
        headers, conflicts, ..
    } = result
    else {
        panic!("Expected RevsResult::Detail");
    };

    let header = headers.last().expect("at least one header");

    // The conflict_bookmark commit should be marked as having conflicts
    assert!(
        header.has_conflict,
        "Expected header.has_conflict to be true"
    );

    // The conflicts field should contain the conflict info from the final tree
    assert!(!conflicts.is_empty(), "Expected conflicts to be non-empty");

    // The conflict hunks should contain conflict markers (<<<<<<< and >>>>>>>)
    let conflict_lines: String = conflicts
        .iter()
        .flat_map(|c| &c.hunk.lines.lines)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        conflict_lines.contains("<<<<<<<") && conflict_lines.contains(">>>>>>>"),
        "Expected conflict markers in conflict hunks, got: {conflict_lines}"
    );

    Ok(())
}

/// conflicts are materialized in the user's `ui.conflict-marker-style`
#[tokio::test]
async fn revision_with_conflict_uses_configured_marker_style() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let mut ws = session.load_workspace(repo.path()).await?;

    async fn conflict_lines(ws: &WorkspaceSession<'_>) -> Result<String> {
        let id = revs::conflict_bookmark();
        let RevsResult::Detail { conflicts, .. } = queries::query_revisions(
            ws,
            RevSet {
                from: id.clone(),
                to: id,
            },
        )
        .await?
        else {
            panic!("Expected RevsResult::Detail");
        };
        Ok(conflicts
            .iter()
            .flat_map(|c| &c.hunk.lines.lines)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n"))
    }

    ws.override_config(r#"ui.conflict-marker-style = "git""#)
        .await?;
    let git_lines = conflict_lines(&ws).await?;
    assert!(
        git_lines.contains("|||||||") && !git_lines.contains("%%%%%%%"),
        "Expected git-style markers, got: {git_lines}"
    );

    ws.override_config(r#"ui.conflict-marker-style = "diff""#)
        .await?;
    let diff_lines = conflict_lines(&ws).await?;
    assert!(
        diff_lines.contains("%%%%%%%") && !diff_lines.contains("|||||||"),
        "Expected diff-style markers, got: {diff_lines}"
    );

    Ok(())
}

/// the Resolve tab reads a conflicted file's sides from git's markers, so the
/// file is read with them whatever `ui.conflict-marker-style` the diffs use
#[tokio::test]
async fn file_with_conflict_keeps_git_markers() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let mut ws = session.load_workspace(repo.path()).await?;
    ws.override_config(r#"ui.conflict-marker-style = "diff""#)
        .await?;

    let conflicted =
        queries::query_file(&ws, &revs::conflict_bookmark(), &tree_path("b.txt")).await?;
    assert!(
        conflicted.text.contains("=======") && !conflicted.text.contains("%%%%%%%"),
        "Expected git-style markers, got: {}",
        conflicted.text
    );

    Ok(())
}

/// A path is once in the changes, and a conflicted one there is marked as
/// conflicted (it is in the conflicts as well).
#[tokio::test]
async fn conflicted_paths_are_not_duplicated() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    for (from, to) in [
        (revs::hunk_source(), revs::inherited_conflict()),
        (revs::conflict_bookmark(), revs::inherited_conflict()),
        (revs::conflict_bookmark(), revs::conflict_bookmark()),
        (revs::chain_conflict(), revs::chain_conflict()),
    ] {
        let RevsResult::Detail {
            changes, conflicts, ..
        } = queries::query_revisions(&ws, RevSet { from, to }).await?
        else {
            panic!("Expected RevsResult::Detail");
        };

        assert!(!conflicts.is_empty(), "Expected conflicts");
        let conflict_paths: HashSet<String> = conflicts
            .into_iter()
            .map(|conflict| conflict.path.repo_path)
            .collect();
        let paths: HashSet<&str> = changes
            .iter()
            .map(|change| change.path.repo_path.as_str())
            .collect();
        assert_eq!(paths.len(), changes.len(), "a path twice: {paths:?}");
        for change in &changes {
            assert_eq!(
                change.has_conflict,
                conflict_paths.contains(&change.path.repo_path),
                "{} marked as conflicted or not",
                change.path.repo_path
            );
        }
    }

    Ok(())
}

/// A conflict a revision keeps from its parent, unchanged, is in its
/// conflicts and not in its changes.
#[tokio::test]
async fn an_inherited_conflict_is_no_change() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let id = revs::inherited_conflict();
    let RevsResult::Detail {
        changes, conflicts, ..
    } = queries::query_revisions(
        &ws,
        RevSet {
            from: id.clone(),
            to: id,
        },
    )
    .await?
    else {
        panic!("Expected RevsResult::Detail");
    };

    assert!(
        conflicts
            .iter()
            .any(|conflict| conflict.path.repo_path == "b.txt")
    );
    assert!(
        changes
            .iter()
            .all(|change| change.path.repo_path != "b.txt"),
        "b.txt is not changed"
    );

    Ok(())
}

/// Test that querying a revision without conflicts returns an empty conflicts list.
#[tokio::test]
async fn revision_without_conflict() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let id = revs::main_bookmark();
    let result = queries::query_revisions(
        &ws,
        RevSet {
            from: id.clone(),
            to: id,
        },
    )
    .await?;

    let RevsResult::Detail {
        headers, conflicts, ..
    } = result
    else {
        panic!("Expected RevsResult::Detail");
    };

    let header = headers.last().expect("at least one header");

    assert!(
        !header.has_conflict,
        "Expected header.has_conflict to be false"
    );

    assert!(
        conflicts.is_empty(),
        "Expected conflicts to be empty for non-conflicted revision"
    );

    Ok(())
}

/// Test that resolving a conflict results in no conflicts in the final tree.
/// The diff shows removal of labeled conflict markers from the parent tree.
#[tokio::test]
async fn revision_resolves_conflict() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    // resolve_conflict is a child of conflict_bookmark that resolves the conflict
    let id = revs::resolve_conflict();
    let result = queries::query_revisions(
        &ws,
        RevSet {
            from: id.clone(),
            to: id,
        },
    )
    .await?;

    let RevsResult::Detail {
        headers,
        changes,
        conflicts,
        ..
    } = result
    else {
        panic!("Expected RevsResult::Detail");
    };

    let header = headers.last().expect("at least one header");

    // This commit resolved the conflict, so it should not be conflicted
    assert!(
        !header.has_conflict,
        "Expected header.has_conflict to be false for resolved commit"
    );

    // The conflicts field should be empty since the final tree has no conflicts
    assert!(
        conflicts.is_empty(),
        "Expected conflicts to be empty for resolved commit, got {} conflicts",
        conflicts.len()
    );

    // There should be at least one change (the conflict resolution)
    assert!(!changes.is_empty(), "Expected at least one change");

    // Find the change for the file that had the conflict
    // The diff shows going FROM conflicted parent TO resolved commit
    // So the "before" side (parent tree) had conflict markers
    let all_lines: String = changes
        .iter()
        .flat_map(|c| &c.hunks)
        .flat_map(|h| &h.lines.lines)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");

    // The diff should show removal of conflict markers (as deleted lines with -)
    // This verifies that format_tree_changes properly materialized the conflicted
    // "before" tree with its labels
    assert!(
        all_lines.contains("-<<<<<<<") || all_lines.contains("->>>>>>>"),
        "Expected removed conflict markers in diff (showing resolution), got:\n{all_lines}"
    );

    Ok(())
}

#[tokio::test]
async fn revisions_nonexistent_range_returns_not_found() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    // use fake change IDs that don't exist in the repo
    let nonexistent_set = RevSet {
        from: mkid("aaaaaaaa", "0000000000000000000000000000000000000000"),
        to: mkid("bbbbbbbb", "1111111111111111111111111111111111111111"),
    };

    let result = queries::query_revisions(&ws, nonexistent_set).await?;
    assert_matches!(
        result,
        RevsResult::NotFound { .. },
        "Querying non-existent range should return NotFound"
    );

    Ok(())
}

/// Test that a merge commit introduces a new conflict where neither parent was conflicted.
/// This verifies the "before" side of the diff (parent trees) has no conflict markers.
#[tokio::test]
async fn merge_introduces_conflict() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    // First verify that a parent of the conflict commit has no conflict
    let parent_id = revs::hunk_source(); // xoooutru - one parent of conflict_bookmark
    let parent_result = queries::query_revisions(
        &ws,
        RevSet {
            from: parent_id.clone(),
            to: parent_id,
        },
    )
    .await?;

    let RevsResult::Detail {
        headers: parent_headers,
        conflicts: parent_conflicts,
        ..
    } = parent_result
    else {
        panic!("Expected RevsResult::Detail for parent");
    };

    let parent_header = parent_headers.last().expect("at least one header");
    assert!(
        !parent_header.has_conflict,
        "Parent commit should not have conflict"
    );
    assert!(
        parent_conflicts.is_empty(),
        "Parent commit should have empty conflicts list"
    );

    // Now query the merge commit that introduces the conflict
    let merge_id = revs::conflict_bookmark();
    let merge_result = queries::query_revisions(
        &ws,
        RevSet {
            from: merge_id.clone(),
            to: merge_id,
        },
    )
    .await?;

    let RevsResult::Detail {
        headers: merge_headers,
        changes,
        conflicts,
        ..
    } = merge_result
    else {
        panic!("Expected RevsResult::Detail for merge");
    };

    let merge_header = merge_headers.last().expect("at least one header");
    assert!(
        merge_header.has_conflict,
        "Merge commit should have conflict"
    );
    assert!(
        !conflicts.is_empty(),
        "Merge commit should have non-empty conflicts"
    );

    // The diff shows changes FROM parent TO merge commit
    // Since the parent wasn't conflicted, the "before" side should NOT have conflict markers
    // Only the "after" side (merge tree) has conflicts, which appear in the `conflicts` field
    let all_change_lines: String = changes
        .iter()
        .flat_map(|c| &c.hunks)
        .flat_map(|h| &h.lines.lines)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");

    // The changes diff should NOT contain conflict markers in the "before" (deleted) lines
    // because the parent trees weren't conflicted
    let has_conflict_in_before = all_change_lines.contains("-<<<<<<<")
        || all_change_lines.contains("->>>>>>>")
        || all_change_lines.contains("-+++++++")
        || all_change_lines.contains("--------");

    assert!(
        !has_conflict_in_before,
        "Parent trees should not have conflict markers in diff:\n{all_change_lines}"
    );

    Ok(())
}

/// Test that conflicts are inherited through a range when not resolved.
/// A child commit that doesn't resolve a conflict should still show the conflict.
#[tokio::test]
async fn inherited_conflict_persists() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    // Query the child that inherits but doesn't resolve the conflict
    let child_id = revs::inherited_conflict();
    let result = queries::query_revisions(
        &ws,
        RevSet {
            from: child_id.clone(),
            to: child_id,
        },
    )
    .await?;

    let RevsResult::Detail {
        headers,
        changes,
        conflicts,
        ..
    } = result
    else {
        panic!("Expected RevsResult::Detail");
    };

    let header = headers.last().expect("at least one header");

    // The inherited conflict commit should still be marked as conflicted
    assert!(
        header.has_conflict,
        "Expected header.has_conflict to be true for inherited conflict"
    );

    // Conflicts should be non-empty since b.txt is still conflicted
    assert!(
        !conflicts.is_empty(),
        "Expected conflicts to be non-empty for inherited conflict"
    );

    // The conflict markers should still be present
    let conflict_lines: String = conflicts
        .iter()
        .flat_map(|c| &c.hunk.lines.lines)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        conflict_lines.contains("<<<<<<<") && conflict_lines.contains(">>>>>>>"),
        "Expected conflict markers in inherited conflict, got: {conflict_lines}"
    );

    // There should be a change for the unrelated.txt file that was added
    let has_unrelated_change = changes
        .iter()
        .any(|c| c.path.repo_path.ends_with("unrelated.txt"));
    assert!(
        has_unrelated_change,
        "Expected change for unrelated.txt in inherited conflict commit"
    );

    Ok(())
}

/// Test that a range through inherited conflicts shows the final tree's conflict state.
#[tokio::test]
async fn range_through_inherited_conflict() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    // Query range from parent (conflict_bookmark) to child (inherited_conflict)
    let result = queries::query_revisions(
        &ws,
        RevSet {
            from: revs::conflict_bookmark(),
            to: revs::inherited_conflict(),
        },
    )
    .await?;

    let RevsResult::Detail {
        headers, conflicts, ..
    } = result
    else {
        panic!("Expected RevsResult::Detail");
    };

    // Should have 2 commits in range
    assert_eq!(headers.len(), 2, "Expected 2 headers in range");

    // Both commits should be marked as conflicted
    assert!(
        headers.iter().all(|h| h.has_conflict),
        "All commits in range should have conflicts"
    );

    // The conflicts list reflects the final tree (inherited_conflict)
    // which still has the conflict in b.txt
    assert!(
        !conflicts.is_empty(),
        "Range ending in conflicted commit should have conflicts"
    );

    Ok(())
}

/// Test multi-revision ranges where conflicts are introduced and resolved.
/// The chain is: resolve_conflict (no conflict) -> chain_conflict (conflict) -> chain_resolved (no conflict)
mod conflict_chain_ranges {
    use super::*;

    /// Range ending in a conflicted commit should show conflicts
    #[tokio::test]
    async fn range_ends_in_conflict() -> Result<()> {
        let repo = mkrepo();
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;

        // Range from resolve_conflict to chain_conflict
        // resolve_conflict has no conflicts, chain_conflict does
        let result = queries::query_revisions(
            &ws,
            RevSet {
                from: revs::resolve_conflict(),
                to: revs::chain_conflict(),
            },
        )
        .await?;

        let RevsResult::Detail {
            headers, conflicts, ..
        } = result
        else {
            panic!("Expected RevsResult::Detail");
        };

        // Final commit (chain_conflict) has conflict
        let final_header = headers.first().expect("at least one header");
        assert!(
            final_header.has_conflict,
            "Final commit in range should have conflict"
        );

        // Conflicts field reflects final tree state
        assert!(
            !conflicts.is_empty(),
            "Range ending in conflicted commit should have non-empty conflicts"
        );

        // Verify it's the conflict_chain.txt conflict
        let conflict_paths: Vec<_> = conflicts.iter().map(|c| &c.path.repo_path).collect();
        assert!(
            conflict_paths.iter().any(|p| p.contains("conflict_chain")),
            "Expected conflict in conflict_chain.txt, got: {:?}",
            conflict_paths
        );

        Ok(())
    }

    /// Range starting with conflict, ending with resolution should show no conflicts
    #[tokio::test]
    async fn range_conflict_to_resolved() -> Result<()> {
        let repo = mkrepo();
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;

        // Range from chain_conflict to chain_resolved
        let result = queries::query_revisions(
            &ws,
            RevSet {
                from: revs::chain_conflict(),
                to: revs::chain_resolved(),
            },
        )
        .await?;

        let RevsResult::Detail {
            headers, conflicts, ..
        } = result
        else {
            panic!("Expected RevsResult::Detail");
        };

        assert_eq!(headers.len(), 2, "Should have 2 headers in range");

        // Oldest commit (chain_conflict) has conflict
        let oldest = headers.last().expect("at least one header");
        assert!(oldest.has_conflict, "Oldest commit should have conflict");

        // Newest commit (chain_resolved) has no conflict
        let newest = headers.first().expect("at least one header");
        assert!(
            !newest.has_conflict,
            "Newest commit should not have conflict"
        );

        // Conflicts field reflects final tree (chain_resolved) which has no conflicts
        assert!(
            conflicts.is_empty(),
            "Range ending in resolved commit should have empty conflicts"
        );

        Ok(())
    }

    /// Long range through multiple conflict states
    /// conflict_bookmark (conflict) -> resolve_conflict (no) -> chain_conflict (conflict) -> chain_resolved (no)
    #[tokio::test]
    async fn range_through_multiple_conflict_states() -> Result<()> {
        let repo = mkrepo();
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;

        // Range from original conflict through to final resolution
        let result = queries::query_revisions(
            &ws,
            RevSet {
                from: revs::conflict_bookmark(),
                to: revs::chain_resolved(),
            },
        )
        .await?;

        let RevsResult::Detail {
            headers, conflicts, ..
        } = result
        else {
            panic!("Expected RevsResult::Detail");
        };

        // Should have multiple commits in range
        assert!(
            headers.len() >= 4,
            "Expected at least 4 headers, got {}",
            headers.len()
        );

        // Final tree (chain_resolved) has no conflicts
        assert!(
            conflicts.is_empty(),
            "Range ending in fully resolved commit should have empty conflicts"
        );

        // Verify we have mixed conflict states in headers
        let conflict_states: Vec<bool> = headers.iter().map(|h| h.has_conflict).collect();
        let has_conflicted = conflict_states.iter().any(|&c| c);
        let has_resolved = conflict_states.iter().any(|&c| !c);
        assert!(
            has_conflicted && has_resolved,
            "Range should have both conflicted and resolved commits: {:?}",
            conflict_states
        );

        Ok(())
    }

    /// Verify single conflicted commit in chain
    #[tokio::test]
    async fn single_chain_conflict() -> Result<()> {
        let repo = mkrepo();
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;

        let id = revs::chain_conflict();
        let result = queries::query_revisions(
            &ws,
            RevSet {
                from: id.clone(),
                to: id,
            },
        )
        .await?;

        let RevsResult::Detail {
            headers, conflicts, ..
        } = result
        else {
            panic!("Expected RevsResult::Detail");
        };

        let header = headers.last().expect("at least one header");
        assert!(header.has_conflict, "chain_conflict should have conflict");
        assert!(
            !conflicts.is_empty(),
            "chain_conflict should have non-empty conflicts"
        );

        Ok(())
    }

    /// Verify single resolved commit in chain
    #[tokio::test]
    async fn single_chain_resolved() -> Result<()> {
        let repo = mkrepo();
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;

        let id = revs::chain_resolved();
        let result = queries::query_revisions(
            &ws,
            RevSet {
                from: id.clone(),
                to: id,
            },
        )
        .await?;

        let RevsResult::Detail {
            headers, conflicts, ..
        } = result
        else {
            panic!("Expected RevsResult::Detail");
        };

        let header = headers.last().expect("at least one header");
        assert!(
            !header.has_conflict,
            "chain_resolved should not have conflict"
        );
        assert!(
            conflicts.is_empty(),
            "chain_resolved should have empty conflicts"
        );

        Ok(())
    }
}

#[tokio::test]
async fn remotes_all() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let remotes = queries::query_remotes(&ws, None)?;

    assert_eq!(2, remotes.len());
    assert!(remotes.contains(&String::from("origin")));
    assert!(remotes.contains(&String::from("second")));

    Ok(())
}

#[tokio::test]
async fn remotes_tracking_bookmark() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let remotes = queries::query_remotes(&ws, Some(String::from("main")))?;

    assert_eq!(1, remotes.len());
    assert!(remotes.contains(&String::from("origin")));

    Ok(())
}

mod revisions_immutability {
    //! Tests for query_revisions immutability checking.
    //!
    //! The test repository has a linear chain: root -> ... -> immutable_grandparent ->
    //! immutable_parent -> immutable_bookmark -> main_bookmark -> working_copy
    //!
    //! immutable_bookmark and its ancestors are immutable; main_bookmark and working_copy are mutable.

    use super::*;
    use crate::messages::{RevSet, queries::RevsResult};

    /// Helper to create a RevSet from two RevIds
    fn mkset(from: crate::messages::RevId, to: crate::messages::RevId) -> RevSet {
        RevSet { from, to }
    }

    /// Helper to extract immutability flags from query result
    fn get_immutability(result: &RevsResult) -> Vec<bool> {
        match result {
            RevsResult::Detail { headers, .. } => headers.iter().map(|h| h.is_immutable).collect(),
            RevsResult::NotFound { .. } => panic!("Expected Detail, got NotFound"),
        }
    }

    #[tokio::test]
    async fn single_revision_immutable() -> Result<()> {
        let repo = mkrepo();
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;

        let set = mkset(revs::immutable_bookmark(), revs::immutable_bookmark());
        let result = queries::query_revisions(&ws, set).await?;

        let flags = get_immutability(&result);
        assert_eq!(
            flags,
            vec![true],
            "Single immutable revision should be marked immutable"
        );

        Ok(())
    }

    #[tokio::test]
    async fn single_revision_mutable() -> Result<()> {
        let repo = mkrepo();
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;

        let set = mkset(revs::main_bookmark(), revs::main_bookmark());
        let result = queries::query_revisions(&ws, set).await?;

        let flags = get_immutability(&result);
        assert_eq!(
            flags,
            vec![false],
            "Single mutable revision should be marked mutable"
        );

        Ok(())
    }

    #[tokio::test]
    async fn sequence_all_immutable() -> Result<()> {
        let repo = mkrepo();
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;

        // immutable_grandparent -> immutable_parent -> immutable_bookmark (all immutable)
        let set = mkset(revs::immutable_grandparent(), revs::immutable_bookmark());
        let result = queries::query_revisions(&ws, set).await?;

        let flags = get_immutability(&result);
        assert_eq!(flags.len(), 3, "Should have 3 revisions in range");
        assert!(
            flags.iter().all(|&f| f),
            "All revisions in immutable range should be immutable: {:?}",
            flags
        );

        Ok(())
    }

    #[tokio::test]
    async fn sequence_all_mutable() -> Result<()> {
        let repo = mkrepo();
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;

        // main_bookmark -> working_copy (both mutable)
        let set = mkset(revs::main_bookmark(), revs::working_copy());
        let result = queries::query_revisions(&ws, set).await?;

        let flags = get_immutability(&result);
        assert_eq!(flags.len(), 2, "Should have 2 revisions in range");
        assert!(
            flags.iter().all(|&f| !f),
            "All revisions in mutable range should be mutable: {:?}",
            flags
        );

        Ok(())
    }

    #[tokio::test]
    async fn sequence_oldest_immutable_newest_mutable() -> Result<()> {
        let repo = mkrepo();
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;

        // immutable_bookmark -> main_bookmark (oldest immutable, newest mutable)
        let set = mkset(revs::immutable_bookmark(), revs::main_bookmark());
        let result = queries::query_revisions(&ws, set).await?;

        let flags = get_immutability(&result);
        assert_eq!(flags.len(), 2, "Should have 2 revisions in range");
        assert_eq!(
            flags,
            vec![false, true],
            "Oldest should be immutable, newest should be mutable"
        );

        Ok(())
    }

    #[tokio::test]
    async fn sequence_mixed_immutability_longer() -> Result<()> {
        let repo = mkrepo();
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;

        // immutable_parent -> immutable_bookmark -> main_bookmark -> working_copy
        // First two immutable, last two mutable
        let set = mkset(revs::immutable_parent(), revs::working_copy());
        let result = queries::query_revisions(&ws, set).await?;

        let flags = get_immutability(&result);
        assert_eq!(flags.len(), 4, "Should have 4 revisions in range");
        assert_eq!(
            flags,
            vec![false, false, true, true],
            "First two should be immutable, last two should be mutable"
        );

        Ok(())
    }
}

fn tree_path(path: &str) -> TreePath {
    TreePath {
        repo_path: path.to_owned(),
        relative_path: "".into(),
    }
}

#[tokio::test]
async fn file_at_revision() -> Result<()> {
    let repo = mkrepo();
    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    // main renamed c.txt to d.txt
    let renamed = queries::query_file(&ws, &revs::main_bookmark(), &tree_path("d.txt")).await?;
    assert!(!renamed.missing && !renamed.binary);
    assert!(!renamed.text.is_empty());

    let absent =
        queries::query_file(&ws, &revs::main_bookmark(), &tree_path("no-such.txt")).await?;
    assert!(absent.missing);

    // a conflicted file reads with markers, as the diff shows it
    let conflicted =
        queries::query_file(&ws, &revs::conflict_bookmark(), &tree_path("b.txt")).await?;
    assert!(conflicted.text.contains("<<<<<<<"), "{}", conflicted.text);
    Ok(())
}

#[tokio::test]
async fn annotation_covers_every_line() -> Result<()> {
    let repo = mkrepo();
    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let path = tree_path("b.txt");
    let file = queries::query_file(&ws, &revs::resolve_conflict(), &path).await?;
    let blame = queries::query_annotation(&ws, &revs::resolve_conflict(), &path).await?;

    assert_eq!(blame.lines.len(), file.text.lines().count());
    assert_eq!(blame.lines.join("\n"), file.text.trim_end_matches('\n'));
    let mut next = 0;
    for block in &blame.blocks {
        assert_eq!(block.start, next, "blocks are contiguous");
        assert!(block.len > 0);
        next += block.len;
    }
    assert_eq!(next, blame.lines.len());
    // every line comes from a revision that changed the file
    let history = queries::query_file_history(&ws, &revs::resolve_conflict(), &path, 100)?;
    for block in &blame.blocks {
        assert!(
            history
                .iter()
                .any(|header| header.id.commit.hex == block.header.id.commit.hex),
            "{} is not in the file's history",
            block.header.id.commit.hex
        );
    }
    Ok(())
}

#[tokio::test]
async fn file_history_is_newest_first_and_only_touches_the_file() -> Result<()> {
    let repo = mkrepo();
    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let path = tree_path("b.txt");
    let history = queries::query_file_history(&ws, &revs::resolve_conflict(), &path, 50)?;
    assert!(!history.is_empty());
    assert_eq!(
        history[0].id.commit.hex,
        revs::resolve_conflict().commit.hex
    );
    let unrelated = queries::query_file_history(
        &ws,
        &revs::resolve_conflict(),
        &tree_path("no-such.txt"),
        50,
    )?;
    assert!(unrelated.is_empty());
    // a path that needs escaping still parses
    let odd = queries::query_file_history(
        &ws,
        &revs::resolve_conflict(),
        &tree_path("a \"quoted\\ name.txt"),
        50,
    )?;
    assert!(odd.is_empty());
    Ok(())
}

#[tokio::test]
async fn annotation_apart_matches_the_worker_and_does_not_snapshot() -> Result<()> {
    let repo = mkrepo();
    let path = tree_path("b.txt");
    let expected = {
        let mut session = WorkerSession::default();
        let ws = session.load_workspace(repo.path()).await?;
        queries::query_annotation(&ws, &revs::resolve_conflict(), &path).await?
    };
    // a file the working copy has not recorded yet: a snapshot would take it in
    std::fs::write(repo.path().join("untracked-new.txt"), "x")?;
    let op_heads = || -> Result<Vec<std::ffi::OsString>> {
        let mut names: Vec<_> = std::fs::read_dir(repo.path().join(".jj/repo/op_heads/heads"))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<_>>()?;
        names.sort();
        Ok(names)
    };
    let before = op_heads()?;

    let apart = crate::worker::annotate_apart(repo.path(), &revs::resolve_conflict(), &path)?;

    assert_eq!(apart.lines, expected.lines);
    assert_eq!(apart.blocks.len(), expected.blocks.len());
    for (a, b) in apart.blocks.iter().zip(&expected.blocks) {
        assert_eq!((a.start, a.len), (b.start, b.len));
        assert_eq!(a.header.id.commit.hex, b.header.id.commit.hex);
    }
    // the same head operation: nothing was snapshotted
    assert_eq!(op_heads()?, before);
    Ok(())
}

#[tokio::test]
async fn headers_know_which_revisions_are_immutable() -> Result<()> {
    let repo = mkrepo();
    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;
    let headers = queries::query_headers(&ws, "all()", 100)?;
    for header in &headers {
        let one = queries::query_revision(&ws, &header.id)?.expect("revision");
        assert_eq!(
            header.is_immutable, one.is_immutable,
            "{}",
            header.id.change.hex
        );
    }
    assert!(headers.iter().any(|h| h.is_immutable) && headers.iter().any(|h| !h.is_immutable));
    Ok(())
}

#[tokio::test]
async fn log_by_date_has_the_same_rows_in_topological_order() -> Result<()> {
    let repo = mkrepo();
    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let grouped = queries::query_log_ordered(&ws, "all()", 100, false)?;
    let by_date = queries::query_log_ordered(&ws, "all()", 100, true)?;

    let ids = |page: &crate::messages::queries::LogPage| -> Vec<String> {
        page.rows
            .iter()
            .map(|row| row.revision.id.commit.hex.clone())
            .collect()
    };
    let (mut a, mut b) = (ids(&grouped), ids(&by_date));
    a.sort();
    b.sort();
    assert_eq!(a, b, "the same revisions");

    // every parent that is listed comes after its child
    let order = ids(&by_date);
    for (ix, row) in by_date.rows.iter().enumerate() {
        for parent in &row.revision.parent_ids {
            if let Some(at) = order.iter().position(|id| *id == parent.hex) {
                assert!(at > ix, "{} listed before its child", parent.hex);
            }
        }
    }
    // rows keep their graph coordinates in list order
    for (ix, row) in by_date.rows.iter().enumerate() {
        assert_eq!(row.location.1, ix);
    }
    Ok(())
}

#[tokio::test]
async fn log_by_date_pages_continue_where_the_last_one_ended() -> Result<()> {
    let repo = mkrepo();
    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;
    let ids = |page: &crate::messages::queries::LogPage| -> Vec<String> {
        page.rows
            .iter()
            .map(|row| row.revision.id.commit.hex.clone())
            .collect()
    };
    let whole = ids(&queries::query_log_ordered(&ws, "all()", 100, true)?);

    // pages of 5, each from a new session as after another request came
    // between them: the order worked out for the first is kept
    let revset = ws.evaluate_revset_str("all()")?;
    let mut state = queries::QueryState::new(5).by_date(true);
    let mut paged = Vec::new();
    loop {
        let mut query = queries::QuerySession::new(&ws, &*revset, state)?;
        let page = query.get_page()?;
        paged.extend(ids(&page));
        state = query.state;
        if !page.has_more {
            break;
        }
    }
    assert_eq!(paged, whole);
    Ok(())
}

#[tokio::test]
async fn a_commit_range_diff_starts_at_the_merge_base() -> Result<()> {
    let repo = mkrepo();
    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    // base is the head's parent: the range is the head's own changes
    let base = revs::hunk_base().commit.hex;
    let head = revs::hunk_child_single().commit.hex;
    let range = queries::query_commit_range_diff(&ws, &base, &head)
        .await?
        .expect("both commits are in the repository");
    let own = match queries::query_revisions(
        &ws,
        RevSet {
            from: revs::hunk_child_single(),
            to: revs::hunk_child_single(),
        },
    )
    .await?
    {
        RevsResult::Detail { changes, .. } => changes,
        RevsResult::NotFound { .. } => panic!("the head exists"),
    };
    let paths = |changes: &[crate::messages::queries::RevChange]| {
        changes
            .iter()
            .map(|change| change.path.repo_path.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(paths(&range), paths(&own));

    // the other way round, the merge base is the head itself: nothing
    let back = queries::query_commit_range_diff(&ws, &head, &base).await?;
    assert_eq!(back.map(|changes| changes.len()), Some(0));

    // a commit the repository does not have (all zeros is the root commit)
    let missing = queries::query_commit_range_diff(&ws, &"f".repeat(40), &head).await?;
    assert!(missing.is_none());
    Ok(())
}

#[tokio::test]
async fn comparison_is_between_the_two_trees() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let lines = |result: RevsResult| match result {
        RevsResult::Detail { changes, .. } => changes
            .into_iter()
            .map(|change| {
                let lines = change
                    .hunks
                    .into_iter()
                    .flat_map(|hunk| hunk.lines.lines)
                    .filter(|line| line.starts_with(['+', '-']))
                    .map(|line| line.trim_end().to_owned())
                    .collect::<Vec<_>>();
                (change.path.repo_path, lines)
            })
            .collect::<Vec<_>>(),
        RevsResult::NotFound { .. } => panic!("both revisions exist"),
    };

    // a revision against itself: nothing
    let same = queries::query_comparison(&ws, revs::hunk_base(), revs::hunk_base()).await?;
    assert!(lines(same).is_empty());

    // a parent against its child: the child's own changes
    let child =
        queries::query_comparison(&ws, revs::hunk_base(), revs::hunk_child_single()).await?;
    let own = queries::query_revisions(
        &ws,
        RevSet {
            from: revs::hunk_child_single(),
            to: revs::hunk_child_single(),
        },
    )
    .await?;
    assert_eq!(lines(child), lines(own));

    // siblings: what tells one from the other, neither's change from the
    // parent; the answer reads as `to` on `from`
    let siblings =
        queries::query_comparison(&ws, revs::hunk_child_single(), revs::hunk_child_multi()).await?;
    let RevsResult::Detail {
        ref headers,
        ref parents,
        ..
    } = siblings
    else {
        panic!("both revisions exist");
    };
    assert_eq!(headers.len(), 1);
    assert_eq!(
        headers[0].id.commit.hex,
        revs::hunk_child_multi().commit.hex
    );
    assert_eq!(parents.len(), 1);
    assert_eq!(
        parents[0].id.commit.hex,
        revs::hunk_child_single().commit.hex
    );
    let siblings = lines(siblings);
    assert_eq!(siblings.len(), 1);
    let (path, changed) = &siblings[0];
    assert_eq!(path, "hunk_test.txt");
    for line in ["-modified2", "+changed2", "-line4", "+changed4"] {
        assert!(changed.iter().any(|l| l == line), "{line} in {changed:?}");
    }

    // the other way round, each line the other way round
    let back =
        queries::query_comparison(&ws, revs::hunk_child_multi(), revs::hunk_child_single()).await?;
    let back = lines(back);
    for line in ["+modified2", "-changed2", "+line4", "-changed4"] {
        assert!(
            back[0].1.iter().any(|l| l == line),
            "{line} in {:?}",
            back[0].1
        );
    }

    // a revision the repository does not have
    let missing =
        queries::query_comparison(&ws, revs::hunk_base(), mkid("wwwwwwww", &"f".repeat(40)))
            .await?;
    assert_matches!(missing, RevsResult::NotFound { .. });
    Ok(())
}

#[tokio::test]
async fn tree_files_are_every_file_of_the_revision() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    // the hunk tests' base has hunk_test.txt, and a child that changes it
    // has the same files
    let base = queries::query_tree_files(&ws, &revs::hunk_base()).await?;
    assert!(base.contains(&"hunk_test.txt".to_owned()), "{base:?}");
    let child = queries::query_tree_files(&ws, &revs::hunk_child_single()).await?;
    assert_eq!(base, child);

    // the tree's order: sorted, as jj keeps it
    let all = queries::query_tree_files(&ws, &revs::main_bookmark()).await?;
    assert!(!all.is_empty());
    let mut sorted = all.clone();
    sorted.sort();
    assert_eq!(all, sorted);
    Ok(())
}

/// A merge counted from its first parent lists what `query_comparison` from
/// that parent lists (everything its other parent brought in), and keeps both
/// parents; counted from its parents merged it lists less.
#[tokio::test]
async fn merge_from_first_parent() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let ws = session.load_workspace(repo.path()).await?;

    let merge = revs::conflict_bookmark();
    let set = RevSet {
        from: merge.clone(),
        to: merge.clone(),
    };
    let paths = |result: RevsResult| match result {
        RevsResult::Detail {
            changes, parents, ..
        } => (
            changes
                .into_iter()
                .map(|change| change.path.repo_path)
                .collect::<Vec<_>>(),
            parents,
        ),
        _ => panic!("Expected RevsResult::Detail"),
    };

    let (from_first, parents) = paths(queries::query_revisions_from(&ws, set.clone(), true).await?);
    assert_eq!(parents.len(), 2, "both parents are still listed");
    let (compared, _) = paths(queries::query_comparison(&ws, parents[0].id.clone(), merge).await?);
    assert_eq!(from_first, compared);

    let (merged, _) = paths(queries::query_revisions_from(&ws, set, false).await?);
    assert!(
        merged.len() < from_first.len(),
        "{merged:?} from the parents merged, {from_first:?} from the first"
    );
    Ok(())
}

/// an unresolvable short-prefixes revset degrades to repo-wide disambiguation, as in jj-cli
#[tokio::test]
async fn unresolvable_short_prefixes() -> Result<()> {
    let repo = mkrepo();

    let mut session = WorkerSession::default();
    let mut ws = session.load_workspace(repo.path()).await?;
    ws.override_config(r#"revsets.short-prefixes = "no_such_bookmark""#)
        .await?;

    ws.format_config()?;

    let all_rows = queries::query_log(&ws, "all()", 100)?;
    assert_eq!(23, all_rows.rows.len());

    let id = revs::working_copy();
    let result = queries::query_revisions(
        &ws,
        RevSet {
            from: id.clone(),
            to: id,
        },
    )
    .await?;
    assert_matches!(result, RevsResult::Detail { .. });

    Ok(())
}
