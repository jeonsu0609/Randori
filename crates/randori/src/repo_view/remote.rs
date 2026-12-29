//! Git remotes: pushing bookmarks, fetching (on demand and automatically),
//! and the credentials GG asks for on the way.

use std::collections::HashMap;
use std::rc::Rc;

use gg_lib::messages::mutations::{GitFetch, GitPush, GitRefspec, MutationResult};
use gg_lib::messages::{InputRequest, InputResponse, StoreRef};
use gpui_kit::component::{
    WindowExt as _,
    button::Button,
    dialog::{DialogAction, DialogClose, DialogFooter},
    input::{Input, InputState},
    notification::Notification,
    v_flex,
};
use gpui_kit::{Context, Entity, SharedString, Window, div};

use super::RepoView;
use super::ops::{BoxedMutation, Retry};
use crate::harness_mark::HarnessMark as _;

use super::*;

impl RepoView {
    /// Pushes one local bookmark to every remote it tracks (or the default remote).
    pub(super) fn push_ref_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(r#ref @ StoreRef::LocalBookmark { .. }) = self.ref_target.clone() {
            self.push_bookmarks(vec![r#ref], window, cx);
        }
    }

    /// Pushes the local bookmarks that point at the selected revision.
    pub(super) fn push_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(header) = self.selected_header() else {
            return;
        };
        let bookmarks: Vec<StoreRef> = header
            .refs
            .iter()
            .filter(|r| matches!(r, StoreRef::LocalBookmark { .. }))
            .cloned()
            .collect();
        if bookmarks.is_empty() {
            window.push_notification(
                Notification::info("Create a bookmark on this revision to push it.")
                    .title("Nothing to push"),
                cx,
            );
            return;
        }
        self.push_bookmarks(bookmarks, window, cx);
    }

    fn push_bookmarks(
        &mut self,
        bookmarks: Vec<StoreRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // a push already being looked at: it runs or asks once that is done
        if self.push_check.is_some() {
            return;
        }
        let remotes = self
            .workspace
            .as_ref()
            .map(|ws| ws.remotes.clone())
            .unwrap_or_default();
        let mut pushes = Vec::new();
        for bookmark_ref in bookmarks {
            let name = bookmark_ref.as_bookmark().unwrap_or_default().to_owned();
            // A tracked bookmark goes to the remotes it tracks. An untracked one goes
            // to `origin` (or the only remote), which also starts tracking it.
            let tracking = match &bookmark_ref {
                StoreRef::LocalBookmark {
                    tracking_remotes, ..
                } => tracking_remotes.clone(),
                _ => Vec::new(),
            };
            let target = if tracking.is_empty() {
                default_remote(&remotes)
            } else {
                None
            };
            if tracking.is_empty() && target.is_none() {
                window.push_notification(
                    Notification::info("Add a git remote to push this bookmark.")
                        .title(format!("Push {name}")),
                    cx,
                );
                continue;
            }
            let to = target.clone().map_or(tracking, |remote| vec![remote]);
            let refspec = move |bookmark_ref: StoreRef| match &target {
                Some(remote_name) => GitRefspec::RemoteBookmark {
                    remote_name: remote_name.clone(),
                    bookmark_ref,
                },
                None => GitRefspec::AllRemotes { bookmark_ref },
            };
            let label = match refspec(bookmark_ref.clone()) {
                GitRefspec::RemoteBookmark { remote_name, .. } => {
                    format!("Push {name} to {remote_name}")
                }
                _ => format!("Push {name}"),
            };
            let refspec = Rc::new(refspec);
            let retry_ref = bookmark_ref.clone();
            let retry_spec = refspec.clone();
            let retry: Retry = Rc::new(move |input| {
                Box::new(GitPush {
                    refspec: retry_spec(retry_ref.clone()),
                    input: Some(input),
                })
            });
            pushes.push(PlannedPush {
                name,
                remotes: to,
                label,
                mutation: Box::new(GitPush {
                    refspec: refspec(bookmark_ref),
                    input: None,
                }),
                retry,
            });
        }
        if pushes.is_empty() {
            return;
        }
        if !crate::settings::get(cx).display.confirm_push_rewrite {
            self.run_pushes(pushes, window, cx);
            return;
        }
        // as `jj git push` reports a bookmark moved sideways or backwards:
        // what the remote's bookmark has that the local one does not
        let worker = self.worker.clone();
        let checks: Vec<(String, String)> = pushes
            .iter()
            .flat_map(|push| {
                push.remotes
                    .iter()
                    .map(|remote| (push.name.clone(), remote.clone()))
            })
            .collect();
        self.push_check = Some(cx.spawn_in(window, async move |this, cx| {
            let rewrites = cx
                .background_spawn(async move {
                    checks
                        .into_iter()
                        .filter_map(|(name, remote)| {
                            let revset = rewrite_revset(&name, &remote);
                            match worker.query_headers(revset, REWRITE_LIMIT + 1) {
                                Ok(revs) if revs.is_empty() => None,
                                Ok(revs) => Some(Rewrite {
                                    name,
                                    remote,
                                    revs: Some(revs),
                                }),
                                Err(err) => {
                                    log::warn!("push direction query failed: {err:#}");
                                    Some(Rewrite {
                                        name,
                                        remote,
                                        revs: None,
                                    })
                                }
                            }
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.push_check = None;
                if rewrites.is_empty() {
                    view.run_pushes(pushes, window, cx);
                } else {
                    view.ask_push_rewrite(pushes, rewrites, window, cx);
                }
                cx.notify();
            });
        }));
    }

    fn run_pushes(
        &mut self,
        pushes: Vec<PlannedPush>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for push in pushes {
            self.run_mutation(push.label, push.mutation, Some(push.retry), window, cx);
        }
    }

    /// A push that would take revisions off a remote's bookmark: which, and
    /// whether to push anyway.
    fn ask_push_rewrite(
        &mut self,
        pushes: Vec<PlannedPush>,
        rewrites: Vec<Rewrite>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = match rewrites.as_slice() {
            [one] => format!("Rewrite {} on {}?", one.name, one.remote),
            _ => format!("Rewrite {} remote bookmarks?", rewrites.len()),
        };
        // the other bookmarks pushed with them, forward: Cancel stops them too
        let along: Vec<String> = pushes
            .iter()
            .map(|push| push.name.clone())
            .filter(|name| !rewrites.iter().any(|rewrite| &rewrite.name == name))
            .collect();
        let along = (!along.is_empty()).then(|| {
            format!(
                "Push also pushes {}, which {} forward.",
                along.join(", "),
                if along.len() == 1 { "moves" } else { "move" }
            )
        });
        let muted = cx.theme().muted_foreground;
        let pushes = Rc::new(std::cell::RefCell::new(Some(pushes)));
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let (view, pushes) = (view.clone(), pushes.clone());
            dialog
                .title(title.clone())
                .child(
                    v_flex()
                        .gap_3()
                        .text_sm()
                        .children(rewrites.iter().map(|rewrite| rewrite.render(muted)))
                        .children(along.clone())
                        .child(div().text_xs().text_color(muted).child(
                            "As jj git push does, a push is refused if the remote moved since \
                             the last fetch. Settings → General turns this question off.",
                        )),
                )
                .footer(
                    DialogFooter::new()
                        .gap_2()
                        .child(
                            DialogClose::new()
                                .child(Button::new("cancel").label("Cancel").outline()),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("push-rewrite")
                                    .harness_mark(|| "push-rewrite")
                                    .label("Push")
                                    .primary(),
                            ),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    if let Some(pushes) = pushes.borrow_mut().take() {
                        let _ = view.update(cx, |view, cx| view.run_pushes(pushes, window, cx));
                    }
                    true
                })
        });
    }

    /// Settings' "Fetch automatically": while it is on, a look every minute
    /// whether the interval has passed since the last automatic fetch; while
    /// it is off, nothing runs.
    pub(super) fn follow_auto_fetch(&mut self, cx: &mut Context<Self>) {
        let on = crate::settings::get(cx).display.auto_fetch_mins > 0;
        if on == self.auto_fetch.is_some() {
            return;
        }
        if !on {
            self.auto_fetch = None;
            return;
        }
        self.auto_fetch = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(60))
                    .await;
                if this
                    .update(cx, |view, cx| view.auto_fetch_if_due(cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    /// Fetches every remote quietly when due: no progress, no password
    /// prompt, and a failure only logged, since nobody asked for it. Skipped
    /// while the tab's own commands run.
    fn auto_fetch_if_due(&mut self, cx: &mut Context<Self>) {
        let mins = crate::settings::get(cx).display.auto_fetch_mins;
        let due = std::time::Duration::from_secs(u64::from(mins) * 60);
        if mins == 0 || !self.busy.is_empty() || self.last_auto_fetch.elapsed() < due {
            return;
        }
        let remotes = self
            .workspace
            .as_ref()
            .map(|ws| ws.remotes.clone())
            .unwrap_or_default();
        if remotes.is_empty() {
            return;
        }
        self.last_auto_fetch = std::time::Instant::now();
        let worker = self.worker.clone();
        cx.spawn(async move |this, cx| {
            let status = cx
                .background_spawn(async move {
                    let mut status = None;
                    for remote_name in remotes {
                        let fetch = GitFetch {
                            refspec: GitRefspec::AllBookmarks {
                                remote_name: remote_name.clone(),
                            },
                            input: None,
                        };
                        match worker.mutate(Box::new(fetch)) {
                            Ok(MutationResult::Updated { new_status, .. }) => {
                                status = Some(new_status)
                            }
                            Ok(MutationResult::Unchanged) => {}
                            Ok(_) => log::info!("automatic fetch of {remote_name}: skipped"),
                            Err(err) => log::info!("automatic fetch of {remote_name}: {err:#}"),
                        }
                    }
                    status
                })
                .await;
            if let Some(status) = status {
                let _ = this.update(cx, |view, cx| {
                    view.apply_status(&status, cx);
                    view.reload(cx);
                });
            }
        })
        .detach();
    }

    /// Fetches every bookmark from every git remote of the workspace.
    pub(super) fn fetch_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let remotes = self
            .workspace
            .as_ref()
            .map(|ws| ws.remotes.clone())
            .unwrap_or_default();
        if remotes.is_empty() {
            window.push_notification(
                Notification::info("This workspace has no git remotes.").title("Nothing to fetch"),
                cx,
            );
            return;
        }
        for remote_name in remotes {
            let retry_remote = remote_name.clone();
            let retry: Retry = Rc::new(move |input| {
                Box::new(GitFetch {
                    refspec: GitRefspec::AllBookmarks {
                        remote_name: retry_remote.clone(),
                    },
                    input: Some(input),
                })
            });
            self.run_mutation(
                format!("Fetch {remote_name}"),
                Box::new(GitFetch {
                    refspec: GitRefspec::AllBookmarks { remote_name },
                    input: None,
                }),
                Some(retry),
                window,
                cx,
            );
        }
    }

    /// Asks for the fields GG reports for a git operation, then retries it.
    pub(super) fn prompt_credentials(
        &mut self,
        label: SharedString,
        request: InputRequest,
        retry: Retry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // each answer goes back under its field's key, which names the remote
        // that asked: one remote's password is never offered to another
        let fields: Vec<(String, String, Entity<InputState>)> = request
            .fields
            .iter()
            .map(|field| {
                let secret = field.label.to_lowercase().contains("pass")
                    || field.label.to_lowercase().contains("token");
                let state = cx.new(|cx| InputState::new(window, cx).masked(secret));
                (field.key.clone(), field.label.clone(), state)
            })
            .collect();
        if let Some((_, _, first)) = fields.first() {
            let first = first.clone();
            window.defer(cx, move |window, cx| {
                first.update(cx, |state, cx| state.focus(window, cx));
            });
        }
        let view = cx.entity().downgrade();
        let title = request.title.clone();
        let detail = request.detail.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let retry = retry.clone();
            let label = label.clone();
            let fields_for_ok = fields.clone();
            dialog
                .title(title.clone())
                .child(
                    v_flex()
                        .gap_3()
                        .child(div().text_sm().child(detail.clone()))
                        .children(fields.iter().map(|(_, label, state)| {
                            // an SSH host key prompt runs over several lines,
                            // its fingerprint among them
                            v_flex()
                                .gap_1()
                                .child(div().text_sm().child(label.clone()))
                                .child(Input::new(state))
                        })),
                )
                .footer(
                    DialogFooter::new()
                        .gap_2()
                        .child(
                            DialogClose::new()
                                .child(Button::new("cancel").label("Cancel").outline()),
                        )
                        .child(
                            DialogAction::new()
                                .child(Button::new("ok").label("Continue").primary()),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    let values: HashMap<String, String> = fields_for_ok
                        .iter()
                        .map(|(key, _, state)| (key.clone(), state.read(cx).value().to_string()))
                        .collect();
                    let mutation = retry(InputResponse {
                        fields: values.clone(),
                    });
                    // a later remote (or a later prompt) may ask again: the
                    // retry sends what was answered here along with it
                    let previous = retry.clone();
                    let next: Retry = Rc::new(move |response: InputResponse| {
                        let mut fields = values.clone();
                        fields.extend(response.fields);
                        previous(InputResponse { fields })
                    });
                    let label = label.clone();
                    let _ = view.update(cx, |view, cx| {
                        view.run_mutation(label, mutation, Some(next), window, cx)
                    });
                    true
                })
        });
    }
}

/// Revisions a rewrite lists before "and more".
const REWRITE_LIMIT: usize = 10;

/// One bookmark's push, ready to run: `push_bookmarks` looks first at what
/// it would take off its remotes.
struct PlannedPush {
    name: String,
    /// The remotes whose bookmark it moves.
    remotes: Vec<String>,
    label: String,
    mutation: BoxedMutation,
    retry: Retry,
}

/// A push that moves `name` on `remote` sideways or backwards: the
/// revisions the remote's bookmark leaves, newest first, `None` when they
/// could not be read.
struct Rewrite {
    name: String,
    remote: String,
    revs: Option<Vec<RevHeader>>,
}

impl Rewrite {
    fn render(&self, muted: gpui_kit::Hsla) -> impl IntoElement {
        let what = match &self.revs {
            Some(revs) if revs.len() > REWRITE_LIMIT => format!(
                "{} on {} moves to a revision that is not after it. It leaves more than \
                 {REWRITE_LIMIT} revisions, the newest:",
                self.name, self.remote
            ),
            Some(revs) => format!(
                "{} on {} moves to a revision that is not after it. It leaves {}:",
                self.name,
                self.remote,
                match revs.len() {
                    1 => "this revision".to_owned(),
                    n => format!("these {n} revisions"),
                }
            ),
            None => format!(
                "Randori could not tell whether {} on {} moves forward.",
                self.name, self.remote
            ),
        };
        let rows = self
            .revs
            .iter()
            .flatten()
            .take(REWRITE_LIMIT)
            .map(move |rev| {
                let id = super::short_id(&rev.id.change.prefix, &rev.id.change.rest, 8);
                let subject = rev
                    .description
                    .lines
                    .first()
                    .filter(|line| !line.is_empty())
                    .cloned()
                    .unwrap_or_else(|| "(no description)".to_owned());
                h_flex()
                    .gap_2()
                    .child(div().font_family("monospace").text_color(muted).child(id))
                    .child(div().truncate().child(subject))
            });
        v_flex().gap_1().child(what).children(rows)
    }
}

/// What the remote's `name` has that the local `name` does not: empty when
/// the push moves it forward, or when the remote has none yet.
fn rewrite_revset(name: &str, remote: &str) -> String {
    format!("::remote_bookmarks(exact:{name:?}, exact:{remote:?}) ~ ::bookmarks(exact:{name:?})")
}

/// `origin` if the workspace has it, otherwise the first remote.
fn default_remote(remotes: &[String]) -> Option<String> {
    remotes
        .iter()
        .find(|remote| remote.as_str() == "origin")
        .or_else(|| remotes.first())
        .cloned()
}
