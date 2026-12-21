use std::{
    collections::HashMap,
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::mpsc::{Receiver, Sender},
};

use anyhow::{Context, Result, anyhow};
use futures_util::FutureExt;
use jj_cli::config::ConfigEnv;
use jj_cli::ui::Ui;
use jj_lib::config::{ConfigNamePathBuf, ConfigSource};

use super::{
    Mutation, WorkerSession,
    gui_util::WorkspaceSession,
    queries::{self, QuerySession, QueryState},
};

use crate::{
    config::{GGSettings, read_config},
    messages,
};

/// A state in the worker thread's event loop.
///
/// Each state consumes [`SessionEvent`] messages from `rx` until it either
/// transitions to another state (returned as `Transition`) or the channel
/// closes.
pub trait Session {
    /// The value produced when this state exits — either the next state's
    /// input or `()` for the outermost loop.
    type Transition;
    #[allow(async_fn_in_trait)]
    async fn handle_events(self, rx: &Receiver<SessionEvent>) -> Result<Self::Transition>;
}

/// Messages sent from the frontend (or test harness) to a worker thread.
///
/// Most variants carry a [`Sender`] so the caller can block on the response.
/// Randori's `crates/randori/src/worker.rs` does the wiring: it spawns the
/// worker thread, creates the channel and sends these events from the views.
///
/// To drive a [`WorkerSession`] yourself, create an
/// `mpsc::channel::<SessionEvent>()`, send events on the `Sender` half, and
/// pass the `Receiver` half to [`Session::handle_events`].
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum SessionEvent {
    /// Shut down the worker thread gracefully.
    #[allow(dead_code)] // used by tests
    EndSession,
    /// Load (or reload) a workspace at the given path. When `wd` is `None`,
    /// the worker falls back to its default working directory.
    OpenWorkspace {
        tx: Sender<Result<messages::RepoConfig>>,
        wd: Option<PathBuf>,
    },
    /// Initialize a new Jujutsu repository at `wd`.
    InitWorkspace {
        tx: Sender<Result<PathBuf>>,
        wd: PathBuf,
        colocated: bool,
    },
    /// Clone a remote repository into `wd`.
    CloneWorkspace {
        tx: Sender<Result<PathBuf>>,
        source_url: String,
        wd: PathBuf,
        colocated: bool,
    },
    /// Look up the working-copy directory of a workspace in the loaded repo.
    QueryWorkspaceRoot {
        tx: Sender<Result<PathBuf>>,
        name: String,
    },
    /// Look up one or more revisions by change/commit ID.
    QueryRevisions {
        tx: Sender<Result<messages::queries::RevsResult>>,
        set: messages::RevSet,
        /// A single merge's changes from its first parent
        /// (`queries::query_revisions_from`).
        merge_from_first_parent: bool,
    },
    /// What changes from one revision's tree to another's.
    QueryComparison {
        tx: Sender<Result<messages::queries::RevsResult>>,
        from: messages::RevId,
        to: messages::RevId,
    },
    /// Every file in a revision's tree.
    QueryTreeFiles {
        tx: Sender<Result<Vec<String>>>,
        id: messages::RevId,
    },
    /// Read one file as it is in a revision.
    QueryFile {
        tx: Sender<Result<messages::queries::FileContent>>,
        id: messages::RevId,
        path: messages::TreePath,
    },
    /// The revision that last changed each line of a file (blame).
    QueryAnnotation {
        tx: Sender<Result<messages::queries::FileAnnotation>>,
        id: messages::RevId,
        path: messages::TreePath,
    },
    /// Revisions that changed a file, among a revision's ancestors.
    QueryFileHistory {
        tx: Sender<Result<Vec<messages::RevHeader>>>,
        id: messages::RevId,
        path: messages::TreePath,
        limit: usize,
    },
    /// Headers of the revisions in a revset, without touching the log's paging.
    QueryHeaders {
        tx: Sender<Result<Vec<messages::RevHeader>>>,
        revset: String,
        limit: usize,
    },
    /// List Git remotes, optionally filtered to those tracking a bookmark.
    QueryRemotes {
        tx: Sender<Result<Vec<String>>>,
        tracking_bookmark: Option<String>,
    },
    /// Start a new log query with the given revset string.
    QueryLog {
        tx: Sender<Result<messages::queries::LogPage>>,
        query: String,
        /// Newest first across branches instead of grouped by branch.
        by_date: bool,
    },
    /// Fetch the next page of results from an in-progress log query.
    QueryLogNextPage {
        tx: Sender<Result<messages::queries::LogPage>>,
    },
    /// Snapshot the working copy if it has changed since the last check.
    /// Returns `Some` when the working-copy commit was updated.
    ExecuteSnapshot {
        /// Snapshot even when `gg.queries.auto-snapshot` (as loaded) says not to.
        force: bool,
        tx: Sender<Option<messages::RepoStatus>>,
    },
    /// Load the repository at its latest operation, without snapshotting:
    /// what jj recorded outside this session (the CLI, a terminal). Returns
    /// `Some` when the head moved.
    LoadHead {
        tx: Sender<Option<messages::RepoStatus>>,
    },
    /// Run a mutation (e.g. abandon, rebase, bookmark create) against the
    /// loaded workspace.
    ExecuteMutation {
        tx: Sender<messages::mutations::MutationResult>,
        mutation: Box<dyn Mutation + Send + Sync>,
        options: messages::mutations::MutationOptions,
    },
    /// Read an array-valued key from jj config.
    ReadConfigArray {
        tx: Sender<Result<Vec<String>>>,
        key: Vec<String>,
    },
    /// Write an array-valued key to jj config at the given scope.
    WriteConfigArray {
        scope: ConfigSource,
        key: Vec<String>,
        values: Vec<String>,
    },
    /// Write a table-valued key to jj config at the given scope.
    WriteConfigTable {
        scope: ConfigSource,
        key: Vec<String>,
        values: HashMap<String, String>,
    },
}

/// transitions for a workspace session
pub enum WorkspaceResult {
    Reopen(Sender<Result<messages::RepoConfig>>, Option<PathBuf>), // workspace -> workspace
    SessionComplete,                                               // workspace -> worker
}

/// transition for a query session
pub struct QueryResult(SessionEvent, QueryState); // query -> workspace

/// event loop state for a workspace session
#[derive(Default)]
struct WorkspaceState {
    pub unhandled_event: Option<SessionEvent>,
    pub unpaged_query: Option<QueryState>,
}

impl Session for WorkerSession {
    type Transition = ();

    async fn handle_events(mut self, rx: &Receiver<SessionEvent>) -> Result<()> {
        let mut latest_wd: Option<PathBuf> = None;

        loop {
            let evt = rx.recv();
            log::debug!("WorkerSession handling {evt:?}");
            match evt {
                Ok(SessionEvent::EndSession) => return Ok(()),
                Ok(SessionEvent::ExecuteSnapshot { tx, .. } | SessionEvent::LoadHead { tx }) => {
                    tx.send(None)?;
                }
                Ok(SessionEvent::ReadConfigArray { key, tx }) => {
                    let name: ConfigNamePathBuf = key.iter().collect();
                    tx.send(
                        self.user_settings
                            .config()
                            .get_value_with(&name, |value| {
                                value
                                    .as_array()
                                    .map(|values| {
                                        values
                                            .into_iter()
                                            .flat_map(|v| v.as_str().map(|s| s.to_string()))
                                            .collect::<Vec<String>>()
                                    })
                                    .ok_or(anyhow!("config value is not an array"))
                            })
                            .context("read config"),
                    )?;
                }
                Ok(SessionEvent::InitWorkspace { tx, wd, colocated }) => {
                    tx.send(self.init_repository(&wd, colocated).await)?;
                }
                Ok(SessionEvent::CloneWorkspace {
                    tx,
                    source_url,
                    wd,
                    colocated,
                }) => {
                    tx.send(self.clone_repository(&source_url, &wd, colocated).await)?;
                }
                Ok(SessionEvent::OpenWorkspace { mut tx, mut wd }) => loop {
                    let resolved_wd = match wd.clone().or(latest_wd) {
                        Some(wd) => wd,
                        None => match self.get_cwd() {
                            Ok(wd) => wd,
                            Err(err) => {
                                latest_wd = None;
                                tx.send(Ok(messages::RepoConfig::LoadError {
                                    absolute_path: PathBuf::new().into(),
                                    message: format!("{err:#}"),
                                }))?;
                                break;
                            }
                        },
                    };

                    let mut ws = match self.load_workspace(&resolved_wd).await {
                        Ok(ws) => ws,
                        Err(err) => {
                            latest_wd = None;
                            tx.send(Ok(messages::RepoConfig::LoadError {
                                absolute_path: resolved_wd.into(),
                                message: format!("{err:#}"),
                            }))?;
                            break;
                        }
                    };

                    latest_wd = Some(resolved_wd);

                    ws.import_and_snapshot(false, true).await?;

                    ws.mark_status_reported();
                    tx.send(ws.format_config())?;

                    match ws.handle_events(rx).await.context("WorkspaceSession")? {
                        WorkspaceResult::Reopen(new_tx, new_cwd) => (tx, wd) = (new_tx, new_cwd),
                        WorkspaceResult::SessionComplete => return Ok(()),
                    }
                },
                Ok(evt) => {
                    log::error!(
                        "WorkerSession::handle_events(): repo not loaded when receiving {evt:?}"
                    );
                    return Err(anyhow::anyhow!(
                        "A repo must be loaded before any other operations"
                    ));
                }
                Err(_) => {
                    log::debug!("WorkerSession channel closed");
                    return Ok(());
                }
            };
        }
    }
}

impl Session for WorkspaceSession<'_> {
    type Transition = WorkspaceResult;

    async fn handle_events(mut self, rx: &Receiver<SessionEvent>) -> Result<WorkspaceResult> {
        let mut state = WorkspaceState::default();

        loop {
            let next_event = if state.unhandled_event.is_some() {
                state.unhandled_event.take().unwrap()
            } else {
                let evt = rx.recv();
                log::debug!("WorkspaceSession handling {evt:?}");
                evt?
            };

            match next_event {
                SessionEvent::EndSession => return Ok(WorkspaceResult::SessionComplete),
                SessionEvent::OpenWorkspace { tx, wd: cwd } => {
                    return Ok(WorkspaceResult::Reopen(tx, cwd));
                }
                SessionEvent::InitWorkspace { tx, wd, colocated } => {
                    tx.send(self.session.init_repository(&wd, colocated).await)?;
                }
                SessionEvent::CloneWorkspace {
                    tx,
                    source_url,
                    wd,
                    colocated,
                } => {
                    tx.send(
                        self.session
                            .clone_repository(&source_url, &wd, colocated)
                            .await,
                    )?;
                }
                SessionEvent::QueryWorkspaceRoot { tx, name } => {
                    tx.send(self.workspace_root(name))?
                }
                SessionEvent::QueryRevisions {
                    tx,
                    set,
                    merge_from_first_parent,
                } => tx.send(
                    queries::query_revisions_from(&self, set, merge_from_first_parent).await,
                )?,
                SessionEvent::QueryComparison { tx, from, to } => {
                    tx.send(queries::query_comparison(&self, from, to).await)?
                }
                SessionEvent::QueryRemotes {
                    tx,
                    tracking_bookmark,
                } => tx.send(queries::query_remotes(&self, tracking_bookmark))?,
                SessionEvent::QueryHeaders { tx, revset, limit } => {
                    tx.send(queries::query_headers(&self, &revset, limit))?
                }
                SessionEvent::QueryFile { tx, id, path } => {
                    tx.send(queries::query_file(&self, &id, &path).await)?
                }
                SessionEvent::QueryTreeFiles { tx, id } => {
                    tx.send(queries::query_tree_files(&self, &id).await)?
                }
                SessionEvent::QueryAnnotation { tx, id, path } => {
                    tx.send(queries::query_annotation(&self, &id, &path).await)?
                }
                SessionEvent::QueryFileHistory {
                    tx,
                    id,
                    path,
                    limit,
                } => tx.send(queries::query_file_history(&self, &id, &path, limit))?,
                SessionEvent::QueryLog {
                    tx,
                    query: revset_string,
                    by_date,
                } => {
                    let log_page_size = self
                        .session
                        .force_log_page_size
                        .unwrap_or(self.data.workspace_settings.query_log_page_size());
                    let started = handle_query(
                        &mut state,
                        &self,
                        tx,
                        rx,
                        Some(&revset_string),
                        Some(QueryState::new(log_page_size).by_date(by_date)),
                    )
                    .await?;
                    // a revset that failed leaves the log being paged as it was
                    if started {
                        self.session.latest_query = Some(revset_string);
                    }
                }
                SessionEvent::QueryLogNextPage { tx } => {
                    let revset_string = self.session.latest_query.as_deref();
                    handle_query(&mut state, &self, tx, rx, revset_string, None).await?;
                }
                SessionEvent::ExecuteSnapshot { force, tx } => {
                    // `import_and_snapshot` loads the head too, but not when
                    // snapshots are off: another process's operation is still
                    // picked up
                    self.load_at_head().await?;
                    let auto_update_stale = self
                        .data
                        .workspace_settings
                        .get_bool("snapshot.auto-update-stale")
                        .unwrap_or(false);
                    let updated_wc = self.import_and_snapshot(force, auto_update_stale).await?;
                    // any operation the client has had no status for: another
                    // process's, an import of Git's HEAD or refs (a `git commit`
                    // in a colocated repository), or one a command loaded and
                    // returned no status for (refused, or nothing to do)
                    if updated_wc || self.status_unreported() {
                        self.mark_status_reported();
                        tx.send(Some(self.format_status()))?;
                    } else {
                        tx.send(None)?;
                    }
                }
                SessionEvent::LoadHead { tx } => {
                    self.load_at_head().await?;
                    if self.status_unreported() {
                        self.mark_status_reported();
                        tx.send(Some(self.format_status()))?;
                    } else {
                        tx.send(None)?;
                    }
                }
                SessionEvent::ExecuteMutation {
                    tx,
                    mutation,
                    options,
                } => {
                    // the command checks its revisions against the repository as
                    // it is now: one another process (the jj CLI) has rewritten
                    // since is refused, not rewritten again as a divergent copy
                    self.load_at_head().await?;
                    let mut error_message = mutation.as_ref().describe();
                    match AssertUnwindSafe(mutation.execute(&mut self, &options))
                        .catch_unwind()
                        .await
                    {
                        Ok(result) => {
                            tx.send(match result {
                                Ok(result) => {
                                    if matches!(
                                        result,
                                        messages::mutations::MutationResult::Updated { .. }
                                    ) {
                                        self.mark_status_reported();
                                    }
                                    result
                                }
                                Err(err) => {
                                    let err = err.context(error_message);
                                    log::error!("{err:?}");
                                    messages::mutations::MutationResult::InternalError {
                                        message: (&*format!("{err:?}")).into(),
                                    }
                                }
                            })?;
                        }
                        Err(panic) => {
                            error_message += ": ";
                            error_message += match panic.downcast::<&str>() {
                                Ok(v) => *v,
                                _ => "panic!()",
                            };

                            log::error!("{error_message}");
                            tx.send(messages::mutations::MutationResult::InternalError {
                                message: (&*error_message).into(),
                            })?;
                        }
                    }
                }
                SessionEvent::ReadConfigArray { key, tx } => {
                    let name: ConfigNamePathBuf = key.iter().collect();

                    tx.send(
                        self.data
                            .workspace_settings
                            .config()
                            .get_value_with(&name, |value| {
                                value
                                    .as_array()
                                    .map(|values| {
                                        values
                                            .into_iter()
                                            .flat_map(|v| v.as_str().map(|s| s.to_string()))
                                            .collect::<Vec<String>>()
                                    })
                                    .ok_or(anyhow!("config value is not an array"))
                            })
                            .context("read config"),
                    )?;
                }
                SessionEvent::WriteConfigArray { scope, key, values } => {
                    let name: ConfigNamePathBuf = key.iter().collect();
                    let mut config_env = ConfigEnv::from_environment();
                    let result: Result<()> = (|| {
                        let path = match scope {
                            ConfigSource::User => config_env
                                .user_config_paths()
                                // TODO: If there are multiple config paths, is there
                                // a more intelligent way to pick one?
                                .next()
                                .map(|p| p.to_path_buf())
                                .ok_or_else(|| anyhow!("No user config path found to edit")),
                            ConfigSource::Repo => {
                                config_env.reset_repo_path(self.workspace.repo_path());
                                config_env
                                    .repo_config_path(&Ui::null())
                                    .map_err(|e| anyhow!("{e:?}"))?
                                    .ok_or_else(|| anyhow!("No repo config path available"))
                            }
                            _ => Err(anyhow!("Can't get path for config source {scope:?}")),
                        }?;
                        let toml_array: toml_edit::Value =
                            toml_edit::Value::Array(values.iter().collect());
                        let mut file = jj_lib::config::ConfigFile::load_or_empty(scope, &path)?;
                        file.set_value(&name, toml_array)?;
                        file.save()?;
                        Ok(())
                    })();

                    if let Err(err) = result {
                        log::warn!("Failed to write config array: {err:#}");
                    }

                    (
                        self.data.workspace_settings,
                        self.data.aliases_map,
                        self.data.fileset_aliases_map,
                        self.data.query_choices,
                    ) = read_config(Some(self.workspace.repo_path()))?;
                }
                SessionEvent::WriteConfigTable { scope, key, values } => {
                    let name: ConfigNamePathBuf = key.iter().collect();
                    let mut config_env = ConfigEnv::from_environment();
                    let result: Result<()> = (|| {
                        let path = match scope {
                            ConfigSource::User => config_env
                                .user_config_paths()
                                .next()
                                .map(|p| p.to_path_buf())
                                .ok_or_else(|| anyhow!("No user config path found to edit")),
                            ConfigSource::Repo => {
                                config_env.reset_repo_path(self.workspace.repo_path());
                                config_env
                                    .repo_config_path(&Ui::null())
                                    .map_err(|e| anyhow!("{e:?}"))?
                                    .ok_or_else(|| anyhow!("No repo config path available"))
                            }
                            _ => Err(anyhow!("Can't get path for config source {scope:?}")),
                        }?;
                        let mut table = toml_edit::InlineTable::new();
                        for (k, v) in &values {
                            table.insert(k, v.as_str().into());
                        }
                        let mut file = jj_lib::config::ConfigFile::load_or_empty(scope, &path)?;
                        file.set_value(&name, toml_edit::Value::InlineTable(table))?;
                        file.save()?;
                        Ok(())
                    })();

                    if let Err(err) = result {
                        log::warn!("Failed to write config table: {err:#}");
                    }

                    (
                        self.data.workspace_settings,
                        self.data.aliases_map,
                        self.data.fileset_aliases_map,
                        self.data.query_choices,
                    ) = read_config(Some(self.workspace.repo_path()))?;
                }
            };
        }
    }
}

impl Session for QuerySession<'_, '_> {
    type Transition = QueryResult;

    async fn handle_events(mut self, rx: &Receiver<SessionEvent>) -> Result<Self::Transition> {
        loop {
            let evt = rx.recv();
            log::debug!("LogQuery handling {evt:?}");
            match evt {
                Ok(SessionEvent::QueryRevisions {
                    tx,
                    set,
                    merge_from_first_parent,
                }) => tx.send(
                    queries::query_revisions_from(self.ws, set, merge_from_first_parent).await,
                )?,
                Ok(SessionEvent::QueryComparison { tx, from, to }) => {
                    tx.send(queries::query_comparison(self.ws, from, to).await)?
                }
                Ok(SessionEvent::QueryRemotes {
                    tx,
                    tracking_bookmark,
                }) => tx.send(queries::query_remotes(self.ws, tracking_bookmark))?,
                Ok(SessionEvent::QueryLogNextPage { tx }) => tx.send(self.get_page())?,
                Ok(unhandled) => return Ok(QueryResult(unhandled, self.state)),
                Err(err) => return Err(anyhow!(err)),
            };
        }
    }
}

/// helper function for transitioning from workspace state to query state;
/// whether the query started (its first page was sent, not an error)
async fn handle_query(
    state: &mut WorkspaceState,
    ws: &WorkspaceSession<'_>,
    tx: Sender<Result<messages::queries::LogPage>>,
    rx: &Receiver<SessionEvent>,
    revset_str: Option<&str>,
    query_state: Option<QueryState>,
) -> Result<bool> {
    let query_state = match query_state.or_else(|| state.unpaged_query.take()) {
        Some(x) => x,
        None => {
            tx.send(Err(anyhow!(
                "page requested without query in progress or new query"
            )))?;

            state.unhandled_event = None;
            state.unpaged_query = None;
            return Ok(false);
        }
    };

    let revset_str = match revset_str {
        Some(x) => x,
        None => {
            tx.send(Err(anyhow!("page requested without query in progress")))?;

            state.unhandled_event = None;
            state.unpaged_query = None;
            return Ok(false);
        }
    };

    // past here a failure keeps `state.unpaged_query`: for a new query it
    // is the log still being paged, for a next page it was taken already
    let revset = match ws
        .evaluate_revset_str(revset_str)
        .context("evaluate revset")
    {
        Ok(x) => x,
        Err(err) => {
            tx.send(Err(err))?;
            state.unhandled_event = None;
            return Ok(false);
        }
    };

    let mut query = match queries::QuerySession::new(ws, &*revset, query_state) {
        Ok(query) => query,
        Err(err) => {
            tx.send(Err(err))?;
            state.unhandled_event = None;
            return Ok(false);
        }
    };
    let page = query.get_page();
    tx.send(page)?;

    let QueryResult(next_event, next_query) = query.handle_events(rx).await.context("LogQuery")?;

    state.unhandled_event = Some(next_event);
    state.unpaged_query = Some(next_query);
    Ok(true)
}
