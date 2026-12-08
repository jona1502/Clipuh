//! App updates: background checks, the download, and the restart into the new
//! version. The check runs on its own (and can be turned off), and the download
//! only follows it when the user turned that on, see [`should_auto_download`].
//! The restart is always the user's click. It is refused while it would
//! interrupt work, see [`restart_blocker`]. Alternatively the update is
//! installed when clipuh quits, without a restart.

use std::time::{Duration, Instant};

use clipper_diagnostics::log;
use clipper_update::{AvailableUpdate, InstallOnExit, ReadyUpdate, Updater};
use gpui::prelude::*;
use gpui::{Context, SharedString, Task, Window};

use super::{ClipperWindow, Page, settings};
use crate::notification_center::{Category, Notice, Severity, ToastAction};
use crate::state::{Phase, ReplayPhase};

/// Leaves startup (and the replay autostart) alone before the first check.
const FIRST_CHECK: Duration = Duration::from_secs(20);
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// How often the "checked N min ago" text is looked at again.
const AGE_REFRESH: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
pub(super) enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(AvailableUpdate),
    Downloading {
        version: String,
        percent: u8,
    },
    Ready(ReadyUpdate),
    Failed(String),
}

impl UpdateState {
    /// The plain data the Settings texts and buttons are derived from.
    /// `download_failed`: the offer could not be downloaded, so it may be stale.
    fn view(&self, last: Option<CheckAge>, download_failed: bool) -> UpdateView {
        match self {
            Self::Idle => UpdateView::Idle {
                last_failed: last.is_some_and(|last| last.failed),
            },
            Self::Checking => UpdateView::Checking,
            Self::UpToDate => UpdateView::UpToDate {
                checked: last.map(|last| last.ago),
            },
            Self::Available(update) => UpdateView::Available {
                version: update.version().to_owned(),
                download_failed,
            },
            Self::Downloading { version, percent } => UpdateView::Downloading {
                version: version.clone(),
                percent: *percent,
            },
            Self::Ready(update) => UpdateView::Ready {
                version: update.version().to_owned(),
                on_quit: false,
            },
            Self::Failed(message) => UpdateView::Failed(message.clone()),
        }
    }

    /// A downloaded update found on disk may become [`Self::Ready`] unless that
    /// already is the case or a download of it runs. A check or an offer must
    /// not hide it, or the user would download it again.
    fn takes_restored(&self) -> bool {
        !matches!(self, Self::Ready(_) | Self::Downloading { .. })
    }

    /// The version waiting for the user, for the hint in the sidebar.
    pub(super) fn offered_version(&self) -> Option<&str> {
        match self {
            Self::Available(update) => Some(update.version()),
            Self::Ready(update) => Some(update.version()),
            _ => None,
        }
    }
}

/// [`UpdateState`] without the update handles, so what the user sees can be
/// decided and tested without an updater.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum UpdateView {
    /// This installation cannot update itself.
    Unsupported,
    /// `last_failed`: a background check ran and could not reach the server.
    Idle {
        last_failed: bool,
    },
    Checking,
    /// `checked`: how long ago the last check finished.
    UpToDate {
        checked: Option<Duration>,
    },
    /// `download_failed`: the last download of it failed. The release may be
    /// gone, so only a fresh check is offered until it is found again.
    Available {
        version: String,
        download_failed: bool,
    },
    Downloading {
        version: String,
        percent: u8,
    },
    /// `on_quit`: the user chose to install it when clipuh quits.
    Ready {
        version: String,
        on_quit: bool,
    },
    Failed(String),
}

/// How long ago a check finished, in a few coarse words.
fn ago(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        "just now".into()
    } else if seconds < 3600 {
        format!("{} min ago", seconds / 60)
    } else {
        format!("{} h ago", seconds / 3600)
    }
}

impl UpdateView {
    /// The version being offered, downloaded or waiting for the restart.
    fn target_version(&self) -> Option<&str> {
        match self {
            Self::Available { version, .. }
            | Self::Downloading { version, .. }
            | Self::Ready { version, .. } => Some(version),
            _ => None,
        }
    }

    /// Download progress in percent, only while downloading.
    fn progress(&self) -> Option<u8> {
        match self {
            Self::Downloading { percent, .. } => Some((*percent).min(100)),
            _ => None,
        }
    }
}

/// When the last check finished and whether it failed.
#[derive(Clone, Copy, Debug)]
struct LastCheck {
    at: Instant,
    failed: bool,
}

/// [`LastCheck`] as data, relative to now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CheckAge {
    ago: Duration,
    failed: bool,
}

impl LastCheck {
    fn age(self, now: Instant) -> CheckAge {
        CheckAge {
            ago: now.saturating_duration_since(self.at),
            failed: self.failed,
        }
    }
}

/// Shown instead of the update controls when this copy cannot update itself.
const UNSUPPORTED: &str = "Updates need the clipuh installer. This is a portable or development copy; get the setup from GitHub Releases.";

/// Whether the status text of `view` changes with time alone.
fn shows_age(view: &UpdateView) -> bool {
    matches!(view, UpdateView::UpToDate { checked: Some(_) })
}

/// The status text next to the update button.
fn status_line(view: &UpdateView) -> String {
    match view {
        UpdateView::Unsupported => UNSUPPORTED.into(),
        UpdateView::Idle { last_failed: true } => "Last check failed. Try again.".into(),
        UpdateView::Idle { last_failed: false } => "Not checked yet".into(),
        UpdateView::Checking => "Checking…".into(),
        UpdateView::UpToDate {
            checked: Some(elapsed),
        } => {
            format!("clipuh is up to date (checked {})", ago(*elapsed))
        }
        UpdateView::UpToDate { checked: None } => "clipuh is up to date".into(),
        UpdateView::Available { version, .. } => format!("Version {version} is available"),
        UpdateView::Downloading { version, percent } => {
            format!("Downloading version {version}… {percent}%")
        }
        UpdateView::Ready {
            version,
            on_quit: false,
        } => format!("Version {version} is ready to install"),
        UpdateView::Ready {
            version,
            on_quit: true,
        } => format!("Version {version} will be installed when you quit clipuh."),
        UpdateView::Failed(message) => message.clone(),
    }
}

/// The step offered for `view`, `None` while one is running or impossible.
/// After a failed download the offer may be stale (a pulled release), so a
/// check is offered instead; it brings the download back if the offer holds.
fn action_for(view: &UpdateView) -> Option<UpdateAction> {
    match view {
        UpdateView::Available {
            download_failed: true,
            ..
        } => Some(UpdateAction::Check),
        UpdateView::Available { .. } => Some(UpdateAction::Download),
        UpdateView::Ready { .. } => Some(UpdateAction::Restart),
        UpdateView::Idle { .. } | UpdateView::UpToDate { .. } | UpdateView::Failed(_) => {
            Some(UpdateAction::Check)
        }
        UpdateView::Unsupported | UpdateView::Checking | UpdateView::Downloading { .. } => None,
    }
}

/// Whether "install when I quit" is still on offer: once chosen it is done,
/// and only a downloaded update can be installed at all.
fn quit_install_offered(view: &UpdateView) -> bool {
    matches!(view, UpdateView::Ready { on_quit: false, .. })
}

/// Whether a finished check should start the download by itself: only a
/// background check (the user did not ask), with the setting on, that found an
/// update on an installation that can update itself. The restart is never
/// part of this.
fn should_auto_download(manual: bool, setting: bool, view: &UpdateView) -> bool {
    !manual && setting && matches!(view, UpdateView::Available { .. })
}

/// What a finished check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckOutcome {
    UpToDate,
    Found,
    Failed,
}

/// What a finished check does to the state. `still_checking`: nothing else
/// replaced the checking state meanwhile. `had_offer`: the check started from
/// an offer whose download failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterCheck {
    /// The state moved on while the check ran, so its result is dropped.
    Keep,
    UpToDate,
    /// Take the newly found update as the offer.
    Offer,
    /// The check failed, so the earlier offer stays and may be tried again.
    KeepOffer,
    /// A background check failed (often just no connection).
    Idle,
    /// The user asked for the check and it failed.
    Failed,
}

fn after_check(
    still_checking: bool,
    manual: bool,
    outcome: CheckOutcome,
    had_offer: bool,
) -> AfterCheck {
    if !still_checking {
        return AfterCheck::Keep;
    }
    match outcome {
        CheckOutcome::UpToDate => AfterCheck::UpToDate,
        CheckOutcome::Found => AfterCheck::Offer,
        CheckOutcome::Failed if had_offer => AfterCheck::KeepOffer,
        CheckOutcome::Failed if manual => AfterCheck::Failed,
        CheckOutcome::Failed => AfterCheck::Idle,
    }
}

/// Whether the offer may be gone: only its failed download says so. A failed
/// check says nothing about the offer, so the download stays on offer.
fn offer_is_stale(notice: Option<&UpdateNotice>) -> bool {
    matches!(notice, Some(UpdateNotice::DownloadFailed(_)))
}

/// The notice after a check from an offer failed. A failed download stays
/// shown: the check could not clear its doubt, so a check stays on offer.
/// Otherwise the user's own check reports its error, and a background check
/// leaves the notice as it was.
fn notice_after_failed_check(
    previous: Option<UpdateNotice>,
    manual: bool,
    error: String,
) -> Option<UpdateNotice> {
    match previous {
        Some(UpdateNotice::DownloadFailed(_)) => previous,
        _ if manual => Some(UpdateNotice::CheckFailed(error)),
        previous => previous,
    }
}

/// What a newly found update leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FollowUp {
    Nothing,
    /// Tell the user it can be downloaded in Settings.
    Announce,
    /// The download starts on its own; saying "can be downloaded" would be
    /// wrong, and the offer is already shown in Settings.
    Download,
}

/// Only a background check follows up, and not when the user turned the
/// checks off while it ran. A manual check shows its result in Settings.
fn follow_up(manual: bool, checks_on: bool, auto_download: bool) -> FollowUp {
    match (!manual && checks_on, auto_download) {
        (false, _) => FollowUp::Nothing,
        (true, true) => FollowUp::Download,
        (true, false) => FollowUp::Announce,
    }
}

/// The next step the user can start, shown as the button in Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UpdateAction {
    Check,
    Download,
    Restart,
}

impl UpdateAction {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Check => "Check for Updates",
            Self::Download => "Download Update",
            Self::Restart => "Restart and Update",
        }
    }
}

/// Why an update step did not go through, shown under the update controls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum UpdateNotice {
    /// The download failed; the offer may be stale.
    DownloadFailed(String),
    /// A check the user asked for could not reach the server.
    CheckFailed(String),
    /// The restart was stopped because the settings could not be saved.
    SaveFailed(String),
    /// The restart was refused because it would interrupt work.
    RestartBlocked(&'static str),
}

impl UpdateNotice {
    pub(super) fn text(&self) -> String {
        match self {
            Self::DownloadFailed(error) => format!("Could not download the update: {error}"),
            Self::CheckFailed(error) => format!("Could not check for updates: {error}"),
            Self::SaveFailed(error) => {
                format!("Not updated: the settings could not be saved: {error}")
            }
            Self::RestartBlocked(reason) => (*reason).to_owned(),
        }
    }

    /// Whether the notice is still worth showing. A block reason is read when
    /// the restart is clicked and never cleared when the block ends, so it is
    /// old once a restart is offered again. The other kinds stay true.
    pub(super) fn visible(&self, restart_offered: bool) -> bool {
        !(restart_offered && matches!(self, Self::RestartBlocked(_)))
    }
}

#[derive(Default)]
pub(super) struct Updates {
    /// `None` if this installation cannot update itself.
    updater: Option<Updater>,
    install: InstallOnExit,
    pub(super) state: UpdateState,
    /// Set whenever a check finishes, for the status text.
    last_check: Option<LastCheck>,
    /// The downloaded update was set to install when clipuh quits.
    scheduled_on_quit: bool,
    /// Why the last "Restart and Update" was refused, or a step failed.
    pub(super) notice: Option<UpdateNotice>,
    _background: Option<Task<()>>,
}

impl Updates {
    pub(super) fn supported(&self) -> bool {
        self.updater.is_some()
    }

    fn view(&self) -> UpdateView {
        if self.updater.is_none() {
            return UpdateView::Unsupported;
        }
        let mut view = self.state.view(
            self.last_check.map(|last| last.age(Instant::now())),
            offer_is_stale(self.notice.as_ref()),
        );
        if let UpdateView::Ready { on_quit, .. } = &mut view {
            *on_quit = self.scheduled_on_quit;
        }
        view
    }

    /// Whether the Settings page may offer "install when I quit".
    pub(super) fn quit_install_offered(&self) -> bool {
        quit_install_offered(&self.view())
    }

    /// A check would not interrupt a running step. An offer is only checked
    /// again after its download failed, see [`action_for`].
    fn can_check(&self) -> bool {
        self.action() == Some(UpdateAction::Check)
    }

    /// The newer version, from the offer until the restart.
    pub(super) fn target_version(&self) -> Option<String> {
        self.view().target_version().map(str::to_owned)
    }

    /// Download progress in percent while a download runs.
    pub(super) fn progress(&self) -> Option<u8> {
        self.view().progress()
    }

    pub(super) fn action(&self) -> Option<UpdateAction> {
        action_for(&self.view())
    }

    pub(super) fn status(&self) -> SharedString {
        status_line(&self.view()).into()
    }
}

/// What a restart would interrupt.
#[derive(Clone, Copy, Debug, Default)]
struct Activity {
    recording: bool,
    replay_changing: bool,
    saving_clips: bool,
    exporting_clip: bool,
    changing_library: bool,
    audio_test: bool,
    other_file: bool,
}

/// Why clipuh must not restart now, in plain words; `None` when it may.
/// A running Instant Replay does not count: it is usually always on. The
/// Settings page says that its buffer is cleared.
fn restart_blocker(activity: &Activity) -> Option<&'static str> {
    let reasons = [
        (
            activity.recording,
            "A recording is running. Stop it first, then update.",
        ),
        (
            activity.saving_clips,
            "A clip is being saved. Try again when it is done.",
        ),
        (
            activity.exporting_clip,
            "The editor is exporting a clip. Try again when it is done.",
        ),
        (
            activity.replay_changing,
            "Instant Replay is starting or stopping. Try again in a moment.",
        ),
        (
            activity.changing_library,
            "Clips are being renamed or deleted. Try again when it is done.",
        ),
        (
            activity.audio_test,
            "The audio test is running. Stop it first, then update.",
        ),
        (
            activity.other_file,
            "A file is still being written. Try again when it is done.",
        ),
    ];
    reasons
        .into_iter()
        .find_map(|(active, reason)| active.then_some(reason))
}

impl ClipperWindow {
    /// Connects the updater and starts the background checks. `install`
    /// carries the chosen update to the end of `main`.
    pub fn start_updates(
        &mut self,
        updater: Option<Updater>,
        install: InstallOnExit,
        cx: &mut Context<Self>,
    ) {
        self.updates.install = install;
        let Some(updater) = updater else {
            return;
        };
        self.updates.updater = Some(updater.clone());
        self.updates._background = Some(cx.spawn(async move |this, cx| {
            let downloaded = cx
                .background_spawn(async move { updater.downloaded() })
                .await;
            let restored = this.update(cx, |this, cx| {
                if let Some(update) = downloaded
                    && this.updates.state.takes_restored()
                {
                    this.updates.state = UpdateState::Ready(update);
                    cx.notify();
                }
            });
            if restored.is_err() {
                return;
            }
            let mut next_check = Instant::now() + FIRST_CHECK;
            let mut shown = String::new();
            loop {
                // Wakes once a minute so "checked N min ago" stays current.
                let wait = next_check
                    .saturating_duration_since(Instant::now())
                    .min(AGE_REFRESH);
                cx.background_executor().timer(wait).await;
                let alive = this.update(cx, |this, cx| {
                    let now = Instant::now();
                    if now >= next_check {
                        next_check = now + CHECK_INTERVAL;
                        if this.config.app.check_for_updates {
                            this.check_for_updates(false, cx);
                        }
                    }
                    let view = this.updates.view();
                    if shows_age(&view) {
                        let text = status_line(&view);
                        if text != shown {
                            shown = text;
                            cx.notify();
                        }
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        }));
    }

    /// Called after the setting changed. Turning checks on looks at once
    /// instead of waiting for the next interval; turning them off cancels
    /// nothing that is already running.
    pub(super) fn automatic_checks_changed(&mut self, on: bool, cx: &mut Context<Self>) {
        if on && self.updates.can_check() {
            self.check_for_updates(false, cx);
        }
    }

    /// Called after the download setting changed. An update that is already
    /// offered is downloaded at once; turning it off cancels nothing.
    pub(super) fn automatic_download_changed(&mut self, on: bool, cx: &mut Context<Self>) {
        if should_auto_download(false, on, &self.updates.view()) {
            self.download_update(cx);
        }
    }

    /// Runs the step the Settings button currently offers.
    pub(super) fn run_update_action(&mut self, cx: &mut Context<Self>) {
        match self.updates.action() {
            Some(UpdateAction::Check) => self.check_for_updates(true, cx),
            Some(UpdateAction::Download) => self.download_update(cx),
            Some(UpdateAction::Restart) => self.restart_into_update(cx),
            None => {}
        }
    }

    /// Installs the downloaded update when clipuh quits, without a restart.
    /// Nothing quits now, so nothing is refused or saved here: the install
    /// follows a quit the user makes, after the normal shutdown, and a later
    /// restart request replaces this one.
    #[expect(dead_code, reason = "the Settings button follows in the next commit")]
    pub(super) fn install_on_quit(&mut self, cx: &mut Context<Self>) {
        let UpdateState::Ready(update) = self.updates.state.clone() else {
            return;
        };
        if !self.updates.quit_install_offered() {
            return;
        }
        log::info!(
            "updates: version {} installs when clipuh quits",
            update.version()
        );
        self.updates.install.request_without_restart(update);
        self.updates.scheduled_on_quit = true;
        cx.notify();
    }

    /// `manual`: the user asked, so a failure is shown. A failed background
    /// check (often just no connection) is only logged.
    fn check_for_updates(&mut self, manual: bool, cx: &mut Context<Self>) {
        let Some(updater) = self.updates.updater.clone() else {
            return;
        };
        if !self.updates.can_check() {
            return;
        }
        // A check from an offer must not lose it when the check itself fails.
        let previous = self.updates.state.clone();
        let previous_notice = self.updates.notice.take();
        let had_offer = matches!(previous, UpdateState::Available(_));
        self.updates.state = UpdateState::Checking;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { updater.check() }).await;
            this.update(cx, |this, cx| {
                this.updates.last_check = Some(LastCheck {
                    at: Instant::now(),
                    failed: result.is_err(),
                });
                let outcome = match &result {
                    Ok(None) => CheckOutcome::UpToDate,
                    Ok(Some(_)) => CheckOutcome::Found,
                    Err(_) => CheckOutcome::Failed,
                };
                // Not `Checking` any more: the downloaded update was restored
                // meanwhile and stays.
                let still_checking = matches!(this.updates.state, UpdateState::Checking);
                let next = after_check(still_checking, manual, outcome, had_offer);
                // Read now: the user may have turned the checks off meanwhile.
                let follow_up = follow_up(
                    manual,
                    this.config.app.check_for_updates,
                    this.config.app.auto_download_updates,
                );
                let (found, error) = match result {
                    Ok(found) => (found, String::new()),
                    Err(error) => (None, error),
                };
                match next {
                    AfterCheck::Keep => {}
                    AfterCheck::UpToDate => this.updates.state = UpdateState::UpToDate,
                    AfterCheck::Offer => {
                        if let Some(update) = found {
                            log::info!("updates: version {} is available", update.version());
                            let version = update.version().to_owned();
                            this.updates.state = UpdateState::Available(update);
                            match follow_up {
                                FollowUp::Nothing => {}
                                FollowUp::Announce => this.announce_update(&version, cx),
                                FollowUp::Download => this.download_update(cx),
                            }
                        }
                    }
                    AfterCheck::KeepOffer => {
                        log::warn!("updates: check failed: {error}");
                        this.updates.state = previous;
                        this.updates.notice =
                            notice_after_failed_check(previous_notice, manual, error);
                    }
                    AfterCheck::Idle => {
                        log::warn!("updates: check failed: {error}");
                        this.updates.state = UpdateState::Idle;
                    }
                    AfterCheck::Failed => {
                        log::warn!("updates: check failed: {error}");
                        this.updates.state =
                            UpdateState::Failed(format!("Could not check for updates: {error}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn announce_update(&mut self, version: &str, cx: &mut Context<Self>) {
        let notice = Notice::new(
            "update-available",
            Category::Action,
            Severity::Info,
            "Update available",
            format!("clipuh {version} can be downloaded in Settings."),
        )
        .action(ToastAction::ViewUpdate)
        .silent();
        self.notify_user(notice, cx);
    }

    fn download_update(&mut self, cx: &mut Context<Self>) {
        let (Some(updater), UpdateState::Available(update)) =
            (self.updates.updater.clone(), self.updates.state.clone())
        else {
            return;
        };
        let version = update.version().to_owned();
        log::info!("updates: downloading version {version}");
        self.updates.state = UpdateState::Downloading {
            version,
            percent: 0,
        };
        self.updates.notice = None;
        cx.notify();
        let (progress, percentages) = async_channel::bounded(4);
        // The offer stays valid if the download fails, so keep it for a retry.
        let offered = update.clone();
        let download = cx.background_spawn(async move {
            updater.download(&update, move |percent| {
                // Dropped when the UI is behind; the next value catches up.
                let _ = progress.try_send(percent);
            })
        });
        cx.spawn(async move |this, cx| {
            // Ends when the download drops its sender.
            while let Ok(value) = percentages.recv().await {
                let shown = this.update(cx, |this, cx| {
                    if let UpdateState::Downloading { percent, .. } = &mut this.updates.state {
                        *percent = value;
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    return;
                }
            }
            let result = download.await;
            this.update(cx, |this, cx| {
                this.updates.state = match result {
                    Ok(update) => {
                        log::info!("updates: version {} is ready", update.version());
                        UpdateState::Ready(update)
                    }
                    Err(error) => {
                        log::error!("updates: download failed: {error}");
                        this.updates.notice = Some(UpdateNotice::DownloadFailed(error));
                        UpdateState::Available(offered)
                    }
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn activity(&self, cx: &Context<Self>) -> Activity {
        Activity {
            recording: self.recording.phase != Phase::Idle,
            replay_changing: matches!(
                self.recording.replay.phase,
                ReplayPhase::Starting | ReplayPhase::Stopping
            ),
            saving_clips: self.handle.saves_in_flight() > 0,
            exporting_clip: self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.read(cx).is_exporting()),
            changing_library: self.library.read(cx).is_busy(),
            audio_test: self.audio_testing,
            other_file: self.diagnostics_exporting || self.notification_sound_importing,
        }
    }

    /// Why a restart is not possible right now; `None` when it may start.
    pub(super) fn restart_blocked(&self, cx: &Context<Self>) -> Option<&'static str> {
        restart_blocker(&self.activity(cx))
    }

    /// Quits through the normal shutdown, which finishes everything before
    /// `main` starts the installation.
    fn restart_into_update(&mut self, cx: &mut Context<Self>) {
        let UpdateState::Ready(update) = self.updates.state.clone() else {
            return;
        };
        cx.notify();
        if let Some(reason) = self.restart_blocked(cx) {
            self.updates.notice = Some(UpdateNotice::RestartBlocked(reason));
            return;
        }
        // Settings are saved in the background, which quitting could cut off.
        if let Err(error) = self.save_config_now() {
            log::error!("updates: settings could not be saved: {error}");
            self.updates.notice = Some(UpdateNotice::SaveFailed(error.to_string()));
            return;
        }
        self.updates.notice = None;
        log::info!("updates: restarting into version {}", update.version());
        self.updates.install.request(update);
        self.updates.scheduled_on_quit = false;
        cx.quit();
    }

    /// Opens the Settings category with the update controls.
    pub(super) fn open_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Page::Settings, window, cx);
        self.select_section(settings::GENERAL_SECTION, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_notice_has_its_text() {
        let cases = [
            (
                UpdateNotice::DownloadFailed("offline".into()),
                "Could not download the update: offline",
            ),
            (
                UpdateNotice::CheckFailed("offline".into()),
                "Could not check for updates: offline",
            ),
            (
                UpdateNotice::SaveFailed("disk full".into()),
                "Not updated: the settings could not be saved: disk full",
            ),
            (
                UpdateNotice::RestartBlocked("A recording is running. Stop it first, then update."),
                "A recording is running. Stop it first, then update.",
            ),
        ];
        for (notice, text) in cases {
            assert_eq!(notice.text(), text);
        }
    }

    #[test]
    fn only_a_stale_block_reason_is_hidden_once_a_restart_is_offered() {
        let blocked = UpdateNotice::RestartBlocked("A clip is being saved.");
        assert!(blocked.visible(false));
        assert!(!blocked.visible(true));
        for notice in [
            UpdateNotice::DownloadFailed("offline".into()),
            UpdateNotice::CheckFailed("offline".into()),
            UpdateNotice::SaveFailed("disk full".into()),
        ] {
            assert!(notice.visible(false));
            assert!(notice.visible(true));
        }
    }

    #[test]
    fn an_idle_app_may_restart() {
        assert_eq!(restart_blocker(&Activity::default()), None);
    }

    #[test]
    fn every_activity_blocks_the_restart() {
        let set: [fn(&mut Activity); 7] = [
            |a| a.recording = true,
            |a| a.replay_changing = true,
            |a| a.saving_clips = true,
            |a| a.exporting_clip = true,
            |a| a.changing_library = true,
            |a| a.audio_test = true,
            |a| a.other_file = true,
        ];
        let mut reasons = std::collections::HashSet::new();
        for set in set {
            let mut activity = Activity::default();
            set(&mut activity);
            reasons.insert(restart_blocker(&activity).expect("must block"));
        }
        assert_eq!(reasons.len(), set.len());
    }

    #[test]
    fn a_check_never_interrupts_a_running_step() {
        let checks =
            |state: UpdateState| action_for(&state.view(None, false)) == Some(UpdateAction::Check);
        assert!(checks(UpdateState::Idle));
        assert!(checks(UpdateState::UpToDate));
        assert!(checks(UpdateState::Failed("offline".into())));
        assert!(!checks(UpdateState::Checking));
        let downloading = UpdateState::Downloading {
            version: "1.0.0".into(),
            percent: 10,
        };
        assert!(!checks(downloading.clone()));
        assert_eq!(downloading.offered_version(), None);
    }

    fn available() -> UpdateView {
        UpdateView::Available {
            version: "1.2.0".into(),
            download_failed: false,
        }
    }

    fn scheduled() -> UpdateView {
        UpdateView::Ready {
            version: "1.2.0".into(),
            on_quit: true,
        }
    }

    fn stale() -> UpdateView {
        UpdateView::Available {
            version: "1.2.0".into(),
            download_failed: true,
        }
    }

    #[test]
    fn only_a_ready_or_downloading_update_refuses_the_restored_one() {
        assert!(UpdateState::Idle.takes_restored());
        assert!(UpdateState::Checking.takes_restored());
        assert!(UpdateState::UpToDate.takes_restored());
        assert!(UpdateState::Failed("offline".into()).takes_restored());
        assert!(
            !UpdateState::Downloading {
                version: "1.2.0".into(),
                percent: 1
            }
            .takes_restored()
        );
    }

    #[test]
    fn a_failed_download_offers_a_fresh_check_instead() {
        assert_eq!(action_for(&available()), Some(UpdateAction::Download));
        assert_eq!(action_for(&stale()), Some(UpdateAction::Check));
        // The offer is still named while it is checked again.
        assert_eq!(status_line(&stale()), "Version 1.2.0 is available");
        assert_eq!(stale().target_version(), Some("1.2.0"));
    }

    /// The view of an offer under `notice`, as `Updates::view` builds it.
    fn offer_under(notice: Option<UpdateNotice>) -> UpdateView {
        UpdateView::Available {
            version: "1.2.0".into(),
            download_failed: offer_is_stale(notice.as_ref()),
        }
    }

    #[test]
    fn only_a_failed_download_makes_the_offer_stale() {
        assert!(offer_is_stale(Some(&UpdateNotice::DownloadFailed(
            "gone".into()
        ))));
        for notice in [
            None,
            Some(UpdateNotice::CheckFailed("offline".into())),
            Some(UpdateNotice::SaveFailed("disk full".into())),
            Some(UpdateNotice::RestartBlocked("A clip is being saved.")),
        ] {
            assert!(!offer_is_stale(notice.as_ref()), "{notice:?}");
        }
    }

    #[test]
    fn a_failed_check_keeps_the_download_on_offer() {
        // A manual check from a fine offer failed: the check error is shown,
        // the download stays.
        let next = notice_after_failed_check(None, true, "offline".into());
        assert_eq!(next, Some(UpdateNotice::CheckFailed("offline".into())));
        assert_eq!(action_for(&offer_under(next)), Some(UpdateAction::Download));
        // A background check leaves a shown check error alone, too.
        let shown = Some(UpdateNotice::CheckFailed("offline".into()));
        let next = notice_after_failed_check(shown.clone(), false, "later".into());
        assert_eq!(next, shown);
        assert_eq!(action_for(&offer_under(next)), Some(UpdateAction::Download));
    }

    #[test]
    fn a_failed_check_does_not_clear_the_doubt_of_a_failed_download() {
        let failed = Some(UpdateNotice::DownloadFailed("gone".into()));
        assert_eq!(
            action_for(&offer_under(failed.clone())),
            Some(UpdateAction::Check)
        );
        for manual in [false, true] {
            let next = notice_after_failed_check(failed.clone(), manual, "offline".into());
            assert_eq!(next, failed);
            assert_eq!(action_for(&offer_under(next)), Some(UpdateAction::Check));
        }
        // Found again: a new offer starts without notice, so it downloads.
        assert_eq!(action_for(&offer_under(None)), Some(UpdateAction::Download));
    }

    #[test]
    fn a_failed_check_keeps_the_offer_it_started_from() {
        use CheckOutcome::*;
        for manual in [false, true] {
            assert_eq!(
                after_check(true, manual, Failed, true),
                AfterCheck::KeepOffer
            );
            assert_eq!(after_check(true, manual, Found, true), AfterCheck::Offer);
            // A pulled release: the offer is gone.
            assert_eq!(
                after_check(true, manual, UpToDate, true),
                AfterCheck::UpToDate
            );
        }
        assert_eq!(after_check(true, false, Failed, false), AfterCheck::Idle);
        assert_eq!(after_check(true, true, Failed, false), AfterCheck::Failed);
    }

    #[test]
    fn every_view_has_its_status_text() {
        let downloading = UpdateView::Downloading {
            version: "1.2.0".into(),
            percent: 40,
        };
        let ready = UpdateView::Ready {
            version: "1.2.0".into(),
            on_quit: false,
        };
        let cases = [
            (
                UpdateView::Unsupported,
                "Updates need the clipuh installer. This is a portable or development copy; get the setup from GitHub Releases.",
            ),
            (UpdateView::Idle { last_failed: false }, "Not checked yet"),
            (
                UpdateView::Idle { last_failed: true },
                "Last check failed. Try again.",
            ),
            (UpdateView::Checking, "Checking…"),
            (
                UpdateView::UpToDate { checked: None },
                "clipuh is up to date",
            ),
            (
                UpdateView::UpToDate {
                    checked: Some(Duration::from_secs(5 * 60)),
                },
                "clipuh is up to date (checked 5 min ago)",
            ),
            (available(), "Version 1.2.0 is available"),
            (downloading, "Downloading version 1.2.0… 40%"),
            (ready, "Version 1.2.0 is ready to install"),
            (
                scheduled(),
                "Version 1.2.0 will be installed when you quit clipuh.",
            ),
            (UpdateView::Failed("offline".into()), "offline"),
        ];
        for (view, text) in cases {
            assert_eq!(status_line(&view), text);
        }
    }

    #[test]
    fn every_view_offers_the_right_action() {
        let downloading = UpdateView::Downloading {
            version: "1.2.0".into(),
            percent: 0,
        };
        let ready = UpdateView::Ready {
            version: "1.2.0".into(),
            on_quit: false,
        };
        assert_eq!(action_for(&available()), Some(UpdateAction::Download));
        assert_eq!(action_for(&ready), Some(UpdateAction::Restart));
        for view in [
            UpdateView::Idle { last_failed: false },
            UpdateView::Idle { last_failed: true },
            UpdateView::UpToDate { checked: None },
            UpdateView::Failed("offline".into()),
        ] {
            assert_eq!(action_for(&view), Some(UpdateAction::Check));
        }
        for view in [UpdateView::Checking, downloading, UpdateView::Unsupported] {
            assert_eq!(action_for(&view), None);
        }
    }

    #[test]
    fn install_on_quit_is_offered_once_for_a_ready_update() {
        let ready = UpdateView::Ready {
            version: "1.2.0".into(),
            on_quit: false,
        };
        assert!(quit_install_offered(&ready));
        assert!(!quit_install_offered(&scheduled()));
        for view in [
            UpdateView::Unsupported,
            UpdateView::Idle { last_failed: false },
            UpdateView::Checking,
            UpdateView::UpToDate { checked: None },
            available(),
            UpdateView::Downloading {
                version: "1.2.0".into(),
                percent: 5,
            },
            UpdateView::Failed("offline".into()),
        ] {
            assert!(!quit_install_offered(&view), "{view:?}");
        }
    }

    #[test]
    fn a_scheduled_update_can_still_restart() {
        assert_eq!(action_for(&scheduled()), Some(UpdateAction::Restart));
        assert_eq!(scheduled().target_version(), Some("1.2.0"));
    }

    #[test]
    fn the_scheduling_flag_shows_only_on_a_ready_update() {
        let mut updates = Updates::default();
        assert!(!updates.quit_install_offered());
        // Without an updater the view stays unsupported, flag or not.
        updates.scheduled_on_quit = true;
        assert_eq!(updates.view(), UpdateView::Unsupported);
    }

    #[test]
    fn the_state_maps_to_its_view() {
        assert_eq!(
            UpdateState::Idle.view(None, false),
            UpdateView::Idle { last_failed: false }
        );
        assert_eq!(
            UpdateState::UpToDate.view(None, false),
            UpdateView::UpToDate { checked: None }
        );
        assert_eq!(
            UpdateState::Downloading {
                version: "1.2.0".into(),
                percent: 7
            }
            .view(None, false),
            UpdateView::Downloading {
                version: "1.2.0".into(),
                percent: 7
            }
        );
        assert_eq!(
            UpdateState::Failed("offline".into()).view(None, false),
            UpdateView::Failed("offline".into())
        );
    }

    #[test]
    fn only_the_up_to_date_text_ages() {
        let age = |checked| UpdateView::UpToDate { checked };
        assert!(shows_age(&age(Some(Duration::from_secs(1)))));
        assert!(!shows_age(&age(None)));
        for view in [
            UpdateView::Idle { last_failed: true },
            UpdateView::Checking,
            available(),
            UpdateView::Failed("offline".into()),
            UpdateView::Unsupported,
        ] {
            assert!(!shows_age(&view));
        }
    }

    #[test]
    fn ago_rounds_down_to_minutes_and_hours() {
        let secs = Duration::from_secs;
        assert_eq!(ago(secs(0)), "just now");
        assert_eq!(ago(secs(59)), "just now");
        assert_eq!(ago(secs(60)), "1 min ago");
        assert_eq!(ago(secs(3599)), "59 min ago");
        assert_eq!(ago(secs(3600)), "1 h ago");
        assert_eq!(ago(secs(5 * 3600)), "5 h ago");
    }

    #[test]
    fn the_last_check_shapes_the_idle_and_up_to_date_views() {
        let ago = Duration::from_secs(90);
        let failed = Some(CheckAge { ago, failed: true });
        let fine = Some(CheckAge { ago, failed: false });
        assert_eq!(
            UpdateState::Idle.view(failed, false),
            UpdateView::Idle { last_failed: true }
        );
        assert_eq!(
            UpdateState::Idle.view(fine, false),
            UpdateView::Idle { last_failed: false }
        );
        assert_eq!(
            UpdateState::UpToDate.view(fine, false),
            UpdateView::UpToDate { checked: Some(ago) }
        );
    }

    #[test]
    fn a_check_ages_from_when_it_finished() {
        let at = Instant::now();
        let last = LastCheck { at, failed: true };
        let age = last.age(at + Duration::from_secs(125));
        assert_eq!(age.ago, Duration::from_secs(125));
        assert!(age.failed);
        assert_eq!(last.age(at).ago, Duration::ZERO);
    }

    #[test]
    fn the_target_version_is_known_from_the_offer_to_the_restart() {
        let version = |view: UpdateView| view.target_version().map(str::to_owned);
        assert_eq!(version(available()), Some("1.2.0".into()));
        assert_eq!(
            version(UpdateView::Downloading {
                version: "1.2.0".into(),
                percent: 3
            }),
            Some("1.2.0".into())
        );
        assert_eq!(
            version(UpdateView::Ready {
                version: "1.2.0".into(),
                on_quit: false,
            }),
            Some("1.2.0".into())
        );
        assert_eq!(version(UpdateView::Checking), None);
        assert_eq!(version(UpdateView::Failed("offline".into())), None);
    }

    #[test]
    fn progress_exists_only_while_downloading() {
        let downloading = |percent| UpdateView::Downloading {
            version: "1.2.0".into(),
            percent,
        };
        assert_eq!(downloading(0).progress(), Some(0));
        assert_eq!(downloading(42).progress(), Some(42));
        assert_eq!(downloading(250).progress(), Some(100));
        assert_eq!(available().progress(), None);
        assert_eq!(UpdateView::Checking.progress(), None);
        assert_eq!(Updates::default().progress(), None);
    }

    #[test]
    fn only_a_background_check_with_the_setting_on_downloads() {
        let ready = UpdateView::Ready {
            version: "1.2.0".into(),
            on_quit: false,
        };
        // Offered, setting on, background check: the only yes.
        assert!(should_auto_download(false, true, &available()));
        // The user asked for the check themselves.
        assert!(!should_auto_download(true, true, &available()));
        // Setting off.
        assert!(!should_auto_download(false, false, &available()));
        assert!(!should_auto_download(true, false, &available()));
        // Nothing to download, or this copy cannot update itself.
        for view in [
            UpdateView::Unsupported,
            UpdateView::Idle { last_failed: true },
            UpdateView::UpToDate { checked: None },
            UpdateView::Checking,
            ready,
            UpdateView::Failed("offline".into()),
        ] {
            assert!(!should_auto_download(false, true, &view));
        }
    }

    #[test]
    fn a_check_does_not_replace_a_restored_download() {
        use CheckOutcome::*;
        for manual in [false, true] {
            for outcome in [UpToDate, Found, Failed] {
                for had_offer in [false, true] {
                    assert_eq!(
                        after_check(false, manual, outcome, had_offer),
                        AfterCheck::Keep
                    );
                }
            }
        }
    }

    #[test]
    fn every_finished_check_has_one_outcome() {
        use AfterCheck::*;
        use CheckOutcome::{Failed as Unreachable, Found, UpToDate as Same};
        // (manual, outcome, had_offer, expected), while still checking.
        let table = [
            (false, Same, false, UpToDate),
            (true, Same, false, UpToDate),
            (false, Same, true, UpToDate),
            (true, Same, true, UpToDate),
            (false, Found, false, Offer),
            (true, Found, false, Offer),
            (false, Found, true, Offer),
            (true, Found, true, Offer),
            (false, Unreachable, false, Idle),
            (true, Unreachable, false, AfterCheck::Failed),
            (false, Unreachable, true, KeepOffer),
            (true, Unreachable, true, KeepOffer),
        ];
        for (manual, outcome, had_offer, expected) in table {
            assert_eq!(
                after_check(true, manual, outcome, had_offer),
                expected,
                "manual {manual}, {outcome:?}, offer {had_offer}"
            );
        }
    }

    #[test]
    fn a_failed_background_check_goes_idle_and_remembers_it() {
        let next = after_check(true, false, CheckOutcome::Failed, false);
        assert_eq!(next, AfterCheck::Idle);
        // What the state then shows, with the check recorded as failed.
        let last = Some(CheckAge {
            ago: Duration::from_secs(5),
            failed: true,
        });
        let view = UpdateState::Idle.view(last, false);
        assert_eq!(view, UpdateView::Idle { last_failed: true });
        assert_eq!(status_line(&view), "Last check failed. Try again.");
        assert_eq!(action_for(&view), Some(UpdateAction::Check));
    }

    #[test]
    fn a_failed_manual_check_shows_the_error_and_allows_another() {
        let next = after_check(true, true, CheckOutcome::Failed, false);
        assert_eq!(next, AfterCheck::Failed);
        let view = UpdateView::Failed("Could not check for updates: offline".into());
        assert_eq!(status_line(&view), "Could not check for updates: offline");
        assert_eq!(action_for(&view), Some(UpdateAction::Check));
    }

    #[test]
    fn a_check_never_replaces_a_running_or_finished_download() {
        // Ready (restored) and Downloading are not `Checking`, so whatever
        // the check found, the state stays.
        for manual in [false, true] {
            for outcome in [
                CheckOutcome::UpToDate,
                CheckOutcome::Found,
                CheckOutcome::Failed,
            ] {
                assert_eq!(after_check(false, manual, outcome, false), AfterCheck::Keep);
            }
        }
        // And neither of them offers a check meanwhile.
        let ready = UpdateView::Ready {
            version: "1.2.0".into(),
            on_quit: false,
        };
        assert_eq!(action_for(&ready), Some(UpdateAction::Restart));
        let downloading = UpdateView::Downloading {
            version: "1.2.0".into(),
            percent: 5,
        };
        assert_eq!(action_for(&downloading), None);
    }

    #[test]
    fn a_check_turned_off_meanwhile_stays_quiet() {
        for auto in [false, true] {
            assert_eq!(follow_up(false, false, auto), FollowUp::Nothing);
        }
    }

    #[test]
    fn a_manual_check_is_not_announced() {
        for checks_on in [false, true] {
            for auto in [false, true] {
                assert_eq!(follow_up(true, checks_on, auto), FollowUp::Nothing);
            }
        }
    }

    #[test]
    fn a_download_that_starts_on_its_own_is_not_announced() {
        assert_eq!(follow_up(false, true, false), FollowUp::Announce);
        assert_eq!(follow_up(false, true, true), FollowUp::Download);
    }

    #[test]
    fn unsupported_installs_offer_no_action() {
        let updates = Updates::default();
        assert!(!updates.supported());
        assert_eq!(updates.action(), None);
        assert!(updates.status().contains("installer"));
    }
}
