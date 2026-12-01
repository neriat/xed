//! Checks xed's GitHub releases and offers to open the release page when a newer
//! build is published. It never downloads or installs anything.

use std::{cmp::Ordering, sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use auto_update::AutoUpdateSetting;
use futures::AsyncReadExt as _;
use gpui::{App, AppContext as _, DismissEvent};
use http_client::{AsyncBody, HttpClient, HttpClientWithUrl};
use semver::Version;
use serde::Deserialize;
use settings::Settings as _;
use ui::IconName;
use workspace::{
    Workspace,
    notifications::{
        NotificationId, show_app_notification, simple_message_notification::MessageNotification,
    },
};

const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/neriat/xed/releases/latest";
const RELEASES_PAGE_URL: &str = "https://github.com/neriat/xed/releases";
const STARTUP_DELAY: Duration = Duration::from_secs(15);
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const TAG_SEPARATOR: &str = "-xed.";

/// The upstream Zed version plus the number of xed commits on top of it, tagged
/// on GitHub as `v{upstream}-xed.{build}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XedVersion {
    upstream: Version,
    build: u32,
}

impl XedVersion {
    pub fn current() -> Option<Self> {
        Some(Self {
            upstream: env!("CARGO_PKG_VERSION").parse().ok()?,
            build: option_env!("XED_BUILD_NUMBER")?.parse().ok()?,
        })
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        let (upstream, build) = tag.strip_prefix('v')?.split_once(TAG_SEPARATOR)?;
        Some(Self {
            upstream: upstream.parse().ok()?,
            build: build.parse().ok()?,
        })
    }
}

impl std::fmt::Display for XedVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{TAG_SEPARATOR}{}", self.upstream, self.build)
    }
}

impl PartialOrd for XedVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for XedVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        self.upstream
            .cmp(&other.upstream)
            .then(self.build.cmp(&other.build))
    }
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
}

struct Release {
    version: XedVersion,
    url: String,
}

struct XedUpdateNotification;

pub fn init(http_client: Arc<HttpClientWithUrl>, cx: &mut App) {
    cx.observe_new({
        let http_client = http_client.clone();
        move |workspace: &mut Workspace, _, _| {
            let http_client = http_client.clone();
            workspace.register_action(move |_, _: &auto_update::Check, _, cx| {
                check(http_client.clone(), CheckKind::Manual, cx);
            });
        }
    })
    .detach();

    cx.spawn(async move |cx| {
        cx.background_executor().timer(STARTUP_DELAY).await;
        loop {
            let enabled = cx.update(|cx| AutoUpdateSetting::get_global(cx).0);
            if enabled {
                cx.update(|cx| check(http_client.clone(), CheckKind::Automatic, cx));
            }
            cx.background_executor().timer(CHECK_INTERVAL).await;
        }
    })
    .detach();
}

#[derive(Clone, Copy, PartialEq)]
enum CheckKind {
    Automatic,
    Manual,
}

fn check(http_client: Arc<HttpClientWithUrl>, kind: CheckKind, cx: &mut App) {
    let Some(current) = XedVersion::current() else {
        if kind == CheckKind::Manual {
            notify(
                "This Xed build has no release version, so it cannot check for updates.".into(),
                None,
                cx,
            );
        }
        return;
    };
    cx.spawn(async move |cx| {
        let result = cx
            .background_spawn(async move { fetch_latest_release(&http_client).await })
            .await;
        cx.update(|cx| match result {
            Ok(release) if release.version > current => notify(
                format!(
                    "Xed {} is available (you have {current}).",
                    release.version
                ),
                Some(release.url),
                cx,
            ),
            Ok(_) => {
                if kind == CheckKind::Manual {
                    notify(format!("Xed {current} is up to date."), None, cx);
                }
            }
            Err(error) => {
                log::warn!("checking for Xed updates failed: {error:#}");
                if kind == CheckKind::Manual {
                    notify(
                        format!("Could not check for Xed updates: {error:#}"),
                        Some(RELEASES_PAGE_URL.to_owned()),
                        cx,
                    );
                }
            }
        });
    })
    .detach();
}

async fn fetch_latest_release(http_client: &HttpClientWithUrl) -> Result<Release> {
    let mut response = http_client
        .get(LATEST_RELEASE_URL, AsyncBody::default(), true)
        .await
        .context("requesting the latest GitHub release")?;
    let mut body = Vec::new();
    response
        .body_mut()
        .read_to_end(&mut body)
        .await
        .context("reading the GitHub response")?;
    anyhow::ensure!(
        response.status().is_success(),
        "GitHub returned {}: {}",
        response.status(),
        String::from_utf8_lossy(&body)
    );
    let release: GithubRelease =
        serde_json::from_slice(&body).context("parsing the GitHub release")?;
    let version = XedVersion::from_tag(&release.tag_name)
        .with_context(|| format!("unrecognized release tag {:?}", release.tag_name))?;
    Ok(Release {
        version,
        url: release.html_url,
    })
}

fn notify(message: String, url: Option<String>, cx: &mut App) {
    show_app_notification(
        NotificationId::unique::<XedUpdateNotification>(),
        cx,
        move |cx| {
            let message = message.clone();
            let url = url.clone();
            cx.new(move |cx| {
                let notification = MessageNotification::new(message, cx);
                match url {
                    Some(url) => notification
                        .primary_message("View Release")
                        .primary_icon(IconName::ArrowUpRight)
                        .primary_on_click(move |_, cx| {
                            cx.open_url(&url);
                            cx.emit(DismissEvent);
                        }),
                    None => notification,
                }
            })
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_tags() {
        let version = XedVersion::from_tag("v1.30.2-xed.68").expect("valid tag");
        assert_eq!(version.to_string(), "1.30.2-xed.68");
        assert_eq!(XedVersion::from_tag("1.30.2-xed.68"), None);
        assert_eq!(XedVersion::from_tag("v1.30.2"), None);
        assert_eq!(XedVersion::from_tag("v1.30.2-xed.abc"), None);
    }

    #[test]
    fn orders_by_upstream_then_build() {
        let tag = |tag| XedVersion::from_tag(tag).expect("valid tag");
        assert!(tag("v1.30.2-xed.68") > tag("v1.30.2-xed.9"));
        // A rebase onto a newer Zed release resets the build number but is still newer.
        assert!(tag("v1.31.0-xed.3") > tag("v1.30.2-xed.68"));
        assert_eq!(tag("v1.30.2-xed.68").cmp(&tag("v1.30.2-xed.68")), Ordering::Equal);
    }
}
