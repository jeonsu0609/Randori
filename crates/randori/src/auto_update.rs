//! Keeps Randori up to date, as Zed keeps itself: every hour it asks GitHub
//! for the latest release, downloads the package for this platform, checks
//! it against the digest GitHub publishes, and puts it where the running app
//! is. The new version starts on the next launch, or now from the title
//! bar's "Restart to Update".
//!
//! Where the app cannot be replaced (a folder it may not write), the title
//! bar offers the release page instead. A packaged build (`brew`, a distro)
//! is built with `RANDORI_UPDATE_EXPLANATION` set, which turns this off and is
//! what "Check for Updates" says.

mod install;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::AsyncReadExt as _;
use gpui_kit::{AppContext as _, Context, Entity, Global, SharedString, Task};
use http_client::{AsyncBody, HttpClient, Method, Request};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::settings;

/// The releases' repository and their tag, `randori-v<version>`.
const LATEST_RELEASE: &str = "https://api.github.com/repos/jeonsu0609/Randori/releases/latest";
const TAG_PREFIX: &str = "randori-v";

/// The first check waits until the app has settled; then one an hour.
const FIRST_CHECK: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Set when building a package another updater owns; the text is shown
/// instead of updating.
const UPDATE_EXPLANATION: Option<&str> = option_env!("RANDORI_UPDATE_EXPLANATION");

/// Overrides the release asked for (`LATEST_RELEASE`), to try an update
/// from a test release; it also lets a debug build check.
const RELEASE_URL_VAR: &str = "RANDORI_UPDATE_URL";

/// The release package for this platform, after `Randori-<version>-`, as
/// `release.yml` names them. Renaming one there breaks updating to it.
const PACKAGE_SUFFIX: Option<&str> = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("macos-arm64.dmg")
} else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
    Some("windows-x64.zip")
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("linux-x64.tar.gz")
} else {
    None
};

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Idle,
    Checking,
    Downloading {
        version: Version,
    },
    Installing {
        version: Version,
    },
    /// Installed; it runs from the next launch.
    Updated {
        version: Version,
    },
    /// Newer, but this copy cannot be replaced: `url` is the release page.
    Available {
        version: Version,
        url: SharedString,
    },
    Errored,
}

/// What a check found, for "Check for Updates".
pub enum Outcome {
    UpToDate,
    /// Another check is asking GitHub.
    Checking,
    /// Being installed, or installed already.
    Updating(Version),
    Available(Version),
    Disabled(&'static str),
}

pub struct AutoUpdater {
    status: Status,
    current: Version,
    release_url: String,
    busy: bool,
    polling: Option<Task<()>>,
}

struct GlobalUpdater(Entity<AutoUpdater>);

impl Global for GlobalUpdater {}

/// Starts checking, unless this build should not update. Call once, after
/// the settings are loaded.
pub fn init(cx: &mut gpui_kit::App) {
    install::clean_up_previous();
    let override_url = std::env::var(RELEASE_URL_VAR).ok();
    // a build from source is no release; it checks only when told where
    if cfg!(debug_assertions) && override_url.is_none() {
        return;
    }
    let updater = cx.new(|cx| {
        let mut updater = AutoUpdater {
            status: Status::Idle,
            current: env!("CARGO_PKG_VERSION")
                .parse()
                .expect("the crate's version"),
            release_url: override_url.unwrap_or_else(|| LATEST_RELEASE.to_owned()),
            busy: false,
            polling: None,
        };
        updater.follow_setting(cx);
        updater
    });
    cx.observe_global::<settings::Settings>({
        let updater = updater.downgrade();
        move |cx| {
            let _ = updater.update(cx, |updater, cx| updater.follow_setting(cx));
        }
    })
    .detach();
    cx.set_global(GlobalUpdater(updater));
}

/// The updater, unless this build does not update.
pub fn updater(cx: &gpui_kit::App) -> Option<Entity<AutoUpdater>> {
    cx.try_global::<GlobalUpdater>()
        .map(|global| global.0.clone())
}

impl AutoUpdater {
    pub fn status(&self) -> &Status {
        &self.status
    }

    fn enabled(cx: &gpui_kit::App) -> bool {
        UPDATE_EXPLANATION.is_none()
            && PACKAGE_SUFFIX.is_some()
            && settings::get(cx).display.auto_update
    }

    /// Polls while the setting is on.
    fn follow_setting(&mut self, cx: &mut Context<Self>) {
        match (Self::enabled(cx), self.polling.is_some()) {
            (true, false) => {
                self.polling = Some(cx.spawn(async move |this, cx| {
                    let mut wait = FIRST_CHECK;
                    loop {
                        cx.background_executor().timer(wait).await;
                        wait = POLL_INTERVAL;
                        let Ok(task) = this.update(cx, |this, cx| this.check(cx)) else {
                            return;
                        };
                        if let Err(err) = task.await {
                            log::warn!("update check failed: {err:#}");
                        }
                    }
                }))
            }
            (false, true) => self.polling = None,
            _ => {}
        }
    }

    /// Asks for the latest release and, when it is newer, installs it.
    pub fn check(&mut self, cx: &mut Context<Self>) -> Task<Result<Outcome>> {
        if let Some(explanation) = UPDATE_EXPLANATION {
            return Task::ready(Ok(Outcome::Disabled(explanation)));
        }
        let Some(suffix) = PACKAGE_SUFFIX else {
            return Task::ready(Ok(Outcome::Disabled(
                "Randori does not update itself on this platform.",
            )));
        };
        if self.busy {
            return Task::ready(Ok(match &self.status {
                Status::Downloading { version } | Status::Installing { version } => {
                    Outcome::Updating(version.clone())
                }
                _ => Outcome::Checking,
            }));
        }
        self.busy = true;
        let previous = std::mem::replace(&mut self.status, Status::Checking);
        cx.notify();
        let client = cx.http_client();
        let url = self.release_url.clone();
        let current = self.current.clone();
        let target = install::target(cx);
        // detached: dropping the caller's task (the setting turned off) must
        // not stop a download half way and leave `busy` set
        let (done, answer) = futures::channel::oneshot::channel();
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = async {
                let release = within(&executor, CHECK_TIMEOUT, fetch_release(&client, &url))
                    .await
                    .context("asking GitHub for the latest release")?;
                let version = release.version()?;
                // newer than this copy and than what is already installed
                let installed = match &previous {
                    Status::Updated { version } => Some(version.clone()),
                    _ => None,
                };
                if version <= current || installed.as_ref().is_some_and(|v| &version <= v) {
                    return Ok(match installed {
                        Some(version) => (Outcome::Updating(version.clone()), previous.clone()),
                        None => (Outcome::UpToDate, Status::Idle),
                    });
                }
                let target = target?;
                if !install::can_replace(&target) {
                    let url = SharedString::from(release.html_url.clone());
                    log::info!(
                        "Randori {version} is out; {} cannot be replaced",
                        target.display()
                    );
                    return Ok((
                        Outcome::Available(version.clone()),
                        Status::Available { version, url },
                    ));
                }
                let asset = release.package(&version, suffix)?;
                this.update(cx, |this, cx| {
                    this.status = Status::Downloading {
                        version: version.clone(),
                    };
                    cx.notify();
                })?;
                let work = install::WorkDir::new()?;
                let package = work.path().join(&asset.name);
                within(
                    &executor,
                    DOWNLOAD_TIMEOUT,
                    download(&client, &asset, &package),
                )
                .await
                .with_context(|| format!("downloading {}", asset.name))?;
                this.update(cx, |this, cx| {
                    this.status = Status::Installing {
                        version: version.clone(),
                    };
                    cx.notify();
                })?;
                let restart = executor
                    .spawn({
                        let target = target.clone();
                        async move { install::install(&package, &work, &target) }
                    })
                    .await
                    .with_context(|| format!("installing over {}", target.display()))?;
                cx.update(|cx| cx.set_restart_path(restart));
                log::info!("Randori {version} installed; it runs from the next launch");
                Ok((
                    Outcome::Updating(version.clone()),
                    Status::Updated { version },
                ))
            }
            .await;
            let outcome = this.update(cx, |this, cx| {
                this.busy = false;
                let outcome = match result {
                    Ok((outcome, status)) => {
                        this.status = status;
                        Ok(outcome)
                    }
                    Err(err) => {
                        // an update already installed still runs next launch
                        this.status = match previous {
                            Status::Updated { .. } => previous,
                            _ => Status::Errored,
                        };
                        Err(err)
                    }
                };
                cx.notify();
                outcome
            });
            let _ = done.send(outcome.unwrap_or_else(Err));
        })
        .detach();
        cx.background_spawn(async move {
            answer
                .await
                .unwrap_or_else(|_| Err(anyhow!("the update check stopped")))
        })
    }
}

/// `request`, or an error once `timeout` passes (GPUI's executors cannot
/// drive the HTTP client's own timeout; see `main`).
async fn within<T>(
    executor: &gpui_kit::BackgroundExecutor,
    timeout: Duration,
    request: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    use futures::future::{Either, select};
    let timer = executor.timer(timeout);
    let request = std::pin::pin!(request);
    match select(request, timer).await {
        Either::Left((answer, _)) => answer,
        Either::Right(_) => Err(anyhow!("no answer within {} seconds", timeout.as_secs())),
    }
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    assets: Vec<Asset>,
}

#[derive(Clone, Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    /// `sha256:<hex>`, which GitHub computes for every upload.
    digest: Option<String>,
}

impl Release {
    fn version(&self) -> Result<Version> {
        let version = self
            .tag_name
            .strip_prefix(TAG_PREFIX)
            .with_context(|| format!("{} is not a Randori release tag", self.tag_name))?;
        version
            .parse()
            .with_context(|| format!("{} is not a version", self.tag_name))
    }

    /// This platform's package: `Randori-<version>-<suffix>`.
    fn package(&self, version: &Version, suffix: &str) -> Result<Asset> {
        let name = format!("Randori-{version}-{suffix}");
        self.assets
            .iter()
            .find(|asset| asset.name == name)
            .cloned()
            .with_context(|| format!("the release has no {name}"))
    }
}

impl Asset {
    fn sha256(&self) -> Result<&str> {
        self.digest
            .as_deref()
            .and_then(|digest| digest.strip_prefix("sha256:"))
            .with_context(|| format!("GitHub gave no SHA-256 for {}", self.name))
    }
}

async fn fetch_release(client: &Arc<dyn HttpClient>, url: &str) -> Result<Release> {
    let request = Request::builder()
        .method(Method::GET)
        .uri(url)
        .header("Accept", "application/vnd.github+json")
        .body(AsyncBody::empty())?;
    let mut response = client.send(request).await?;
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;
    if !response.status().is_success() {
        bail!(
            "GitHub answered {}: {}",
            response.status(),
            String::from_utf8_lossy(&body)
        );
    }
    serde_json::from_slice(&body).context("reading the release")
}

/// Writes `asset` to `path`, failing unless its SHA-256 is GitHub's.
async fn download(client: &Arc<dyn HttpClient>, asset: &Asset, path: &Path) -> Result<()> {
    let expected = asset.sha256()?.to_ascii_lowercase();
    let mut response = client
        .get(&asset.browser_download_url, AsyncBody::empty(), true)
        .await?;
    if !response.status().is_success() {
        bail!("GitHub answered {}", response.status());
    }
    let mut file =
        std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let body = response.body_mut();
    loop {
        let read = body.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        std::io::Write::write_all(&mut file, &buffer[..read])?;
    }
    std::io::Write::flush(&mut file)?;
    check_digest(&hex(&hasher.finalize()), &expected)
}

fn check_digest(actual: &str, expected: &str) -> Result<()> {
    if actual != expected {
        bail!("the download's SHA-256 is {actual}, not {expected}");
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, assets: &[(&str, Option<&str>)]) -> Release {
        Release {
            tag_name: tag.to_owned(),
            html_url: "https://example.com/release".to_owned(),
            assets: assets
                .iter()
                .map(|(name, digest)| Asset {
                    name: (*name).to_owned(),
                    browser_download_url: format!("https://example.com/{name}"),
                    digest: digest.map(str::to_owned),
                })
                .collect(),
        }
    }

    #[test]
    fn reads_the_version_from_the_tag() {
        let version = release("randori-v0.2.6", &[]).version().unwrap();
        assert_eq!(version, Version::new(0, 2, 6));
        assert!(version > Version::new(0, 2, 5));
        assert!(release("v0.2.6", &[]).version().is_err());
        assert!(release("randori-vnext", &[]).version().is_err());
    }

    #[test]
    fn picks_this_platform_s_package() {
        let release = release(
            "randori-v0.2.6",
            &[
                ("Randori-0.2.6-macos-arm64.dmg", Some("sha256:aa")),
                ("Randori-0.2.6-windows-x64.zip", Some("sha256:bb")),
                ("Randori-0.2.6-linux-x64.tar.gz", None),
            ],
        );
        let version = Version::new(0, 2, 6);
        let mac = release.package(&version, "macos-arm64.dmg").unwrap();
        assert_eq!(mac.sha256().unwrap(), "aa");
        // no digest: nothing to check the download against
        let linux = release.package(&version, "linux-x64.tar.gz").unwrap();
        assert!(linux.sha256().is_err());
        assert!(release.package(&version, "linux-arm64.tar.gz").is_err());
    }

    #[test]
    fn reads_github_s_release_json() {
        let release: Release = serde_json::from_str(
            r#"{"tag_name": "randori-v0.2.5", "html_url": "https://github.com/r",
                "draft": false, "assets": [{"name": "Randori-0.2.5-linux-x64.tar.gz",
                "browser_download_url": "https://github.com/d", "size": 1,
                "digest": "sha256:f4af"}]}"#,
        )
        .unwrap();
        assert_eq!(release.version().unwrap(), Version::new(0, 2, 5));
        assert_eq!(release.assets[0].sha256().unwrap(), "f4af");
    }

    #[test]
    fn refuses_a_download_with_another_digest() {
        let digest = hex(&Sha256::digest(b"randori"));
        assert!(check_digest(&digest, &digest).is_ok());
        assert!(check_digest(&digest, &hex(&Sha256::digest(b"other"))).is_err());
    }
}
