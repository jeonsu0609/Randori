//! conceptually similar to jj_cli::git_util, except non-blocking
//!
//! gg acts as server (started by a user) and client (started by git) to implement the askpass
//! protocol. its own ipc protocol is trivial, yet underspecified: the client sends newline-delimited
//! prompts to the server, which responds with either OK:(existing InputResponse) or NO if it needs
//! to provision an InputRequest first.

use std::{
    collections::HashMap,
    ffi::OsString,
    io,
    sync::{Arc, Mutex},
};

use jj_lib::{
    git::{GitProgress, GitSidebandLineTerminator, GitSubprocessCallback},
    ref_name::RemoteName,
};

use crate::{
    askpass::{credential_key, serve_askpass},
    messages::{
        InputField, InputRequest, InputResponse, MultilineString, mutations::MutationResult,
    },
    worker::EventSinkExt,
};

pub struct AuthContext {
    input: Option<InputResponse>,
    current_remote_name: String,
    prompts: Arc<Mutex<Vec<String>>>,
}

pub struct SinkSubprogressCallback(Option<Arc<dyn crate::worker::EventSink>>);

impl GitSubprocessCallback for SinkSubprogressCallback {
    fn needs_progress(&self) -> bool {
        self.0.is_some()
    }

    fn progress(&mut self, progress: &GitProgress) -> io::Result<()> {
        if let Some(sink) = &self.0 {
            sink.send_typed(
                "gg://progress",
                &crate::messages::ProgressEvent::Progress {
                    overall_percent: (progress.overall() * 100.0) as u32,
                },
            );
        }
        Ok(())
    }

    fn local_sideband(
        &mut self,
        message: &[u8],
        _term: Option<GitSidebandLineTerminator>,
    ) -> io::Result<()> {
        if let Some(sink) = &self.0
            && let Ok(text) = std::str::from_utf8(message)
        {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                sink.send_typed(
                    "gg://progress",
                    &crate::messages::ProgressEvent::Message {
                        text: trimmed.to_string(),
                    },
                );
            }
        }
        Ok(())
    }

    fn remote_sideband(
        &mut self,
        message: &[u8],
        _term: Option<GitSidebandLineTerminator>,
    ) -> io::Result<()> {
        if let Some(sink) = &self.0
            && let Ok(text) = std::str::from_utf8(message)
        {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                sink.send_typed(
                    "gg://progress",
                    &crate::messages::ProgressEvent::Message {
                        text: format!("remote: {trimmed}"),
                    },
                );
            }
        }
        Ok(())
    }
}

impl AuthContext {
    pub fn new(input: Option<InputResponse>) -> Self {
        Self {
            input,
            current_remote_name: String::new(),
            prompts: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Run a callback with git authentication and optional progress reporting.
    ///
    /// Answers are matched to `remote_name` and the prompt together: one
    /// entered for one remote is never sent to another.
    ///
    /// When `enable_askpass` is `false`, the askpass IPC server is skipped and
    /// the callback receives an empty environment map. Progress reporting via
    /// `SinkSubprogressCallback` still works regardless.
    pub fn with_callbacks<T>(
        &mut self,
        remote_name: &RemoteName,
        sink: Option<Arc<dyn crate::worker::EventSink>>,
        enable_askpass: bool,
        f: impl FnOnce(&mut SinkSubprogressCallback, HashMap<OsString, OsString>) -> T,
    ) -> T {
        // anything left over is from a remote that managed without an answer
        self.prompts.lock().unwrap().clear();

        let mut callback = SinkSubprogressCallback(sink);
        self.current_remote_name = remote_name.as_str().to_owned();

        if enable_askpass {
            let askpass_handle = serve_askpass(
                &self.current_remote_name,
                self.input.clone(),
                Arc::clone(&self.prompts),
            );
            f(&mut callback, askpass_handle.environment.clone())
        } else {
            f(&mut callback, HashMap::new())
        }
    }

    pub fn into_result(self, err: anyhow::Error) -> MutationResult {
        let prompts = self.prompts.lock().unwrap();
        match prompts.len() {
            0 => MutationResult::InternalError {
                message: MultilineString::from(err.to_string().as_str()),
            },
            _ => MutationResult::InputRequired {
                request: InputRequest {
                    title: format!("Git Authentication: {}", self.current_remote_name),
                    detail: String::new(),
                    fields: prompts
                        .iter()
                        .map(|prompt| InputField {
                            key: credential_key(&self.current_remote_name, prompt),
                            label: prompt.clone(),
                            choices: vec![],
                        })
                        .collect(),
                },
            },
        }
    }
}

/// Lists only fetchable remotes
pub fn get_git_remote_names(git_repo: &gix::Repository) -> Vec<String> {
    git_repo
        .remote_names()
        .into_iter()
        .filter(|name| {
            matches!(
                git_repo.try_find_remote(name.as_slice()),
                Some(Ok(remote)) if remote.url(gix::remote::Direction::Fetch).is_some()
            )
        })
        .map(|remote| remote.to_string())
        .collect()
}

/// Fetch URL of every remote that has one, in [`get_git_remote_names`] order.
pub fn get_git_remote_urls(git_repo: &gix::Repository) -> Vec<(String, String)> {
    get_git_remote_names(git_repo)
        .into_iter()
        .filter_map(|name| {
            let remote = git_repo.try_find_remote(name.as_str())?.ok()?;
            let url = remote.url(gix::remote::Direction::Fetch)?;
            Some((name, url.to_bstring().to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;

    /// as if the server had been asked something it couldn't answer
    fn record_prompt(ctx: &mut AuthContext, remote_name: &str, prompt: &str) {
        let prompts = Arc::clone(&ctx.prompts);
        ctx.with_callbacks(
            RemoteName::new(remote_name),
            None,
            true,
            |_cb, _environment| {
                prompts.lock().unwrap().push(prompt.to_owned());
            },
        );
    }

    #[test]
    fn test_into_result_without_auth_required() {
        let ctx = AuthContext::new(None);

        let result = ctx.into_result(anyhow::anyhow!("network error"));

        assert_matches!(result, MutationResult::InternalError { .. });
    }

    #[test]
    fn test_into_result_with_auth_required() {
        let mut ctx = AuthContext::new(None);
        record_prompt(&mut ctx, "origin", "Password:");

        let result = ctx.into_result(anyhow::anyhow!("auth failed"));

        // what's displayed is just the prompt, since the dialog's title names the remote
        assert_matches!(result, MutationResult::InputRequired { request } => {
            assert_eq!(request.title, "Git Authentication: origin");
            assert_eq!(request.fields.len(), 1);
            assert_eq!(request.fields[0].key, "origin: Password:");
            assert_eq!(request.fields[0].label, "Password:");
        });
    }

    #[test]
    fn test_into_result_only_requests_input_for_failed_remote() {
        let mut ctx = AuthContext::new(None);
        record_prompt(&mut ctx, "origin", "Enter passphrase for key 'unused':");
        ctx.with_callbacks(RemoteName::new("other"), None, true, |_cb, _environment| ());

        let result = ctx.into_result(anyhow::anyhow!("network error"));

        assert_matches!(result, MutationResult::InternalError { .. });
    }
}
