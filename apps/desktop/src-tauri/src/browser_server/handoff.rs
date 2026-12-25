//! Downloads offered by the browser extension.
//!
//! The browser keeps its own copy of a download until the app has really taken
//! it over. An offer the window never received, that the user dismissed, or that
//! could not start is reported as rejected, so the browser continues with it.

use dlman_types::{Download, DownloadStatus};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};
use tauri::{AppHandle, Listener};
use tokio::sync::Notify;
use uuid::Uuid;

/// Sent by the window to report what became of an offer.
pub const REPORT_EVENT: &str = "browser-handoff";
/// Sent to the window when an offer no longer needs an answer.
pub const WITHDRAW_EVENT: &str = "browser-handoff-withdraw";

/// A window that is still loading, reloading or stuck does not answer in time.
pub const DELIVERY_PATIENCE: Duration = Duration::from_secs(3);
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Pending,
    Accepted,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Sent,
    Received,
    /// Added as this download, which must still prove that it can start.
    Added(Uuid),
    Accepted,
    Rejected,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Report {
    /// The window started again and knows nothing about earlier offers.
    Reset,
    Received { id: Uuid },
    Rejected { id: Uuid },
    /// `queued` when the user chose to start the download later.
    Added { id: Uuid, download_id: Uuid, #[serde(default)] queued: bool },
}

struct Offer {
    stage: Stage,
    created: Instant,
    /// The address an existing download must use to count as this one.
    replacement: Option<String>,
}

#[derive(Default)]
pub struct Handoffs {
    offers: Mutex<HashMap<Uuid, Offer>>,
    changed: Notify,
}

impl Handoffs {
    /// Offers outlive a restart of the server (for example on another port).
    pub fn shared(app: &AppHandle) -> Arc<Self> {
        static SHARED: OnceLock<Arc<Handoffs>> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                let handoffs = Arc::new(Handoffs::default());
                let reports = handoffs.clone();
                app.listen(REPORT_EVENT, move |event| reports.report(event.payload()));
                handoffs
            })
            .clone()
    }

    fn offers(&self) -> MutexGuard<'_, HashMap<Uuid, Offer>> {
        self.offers.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn offer(&self) -> Uuid {
        let id = Uuid::new_v4();
        let mut offers = self.offers();
        offers.retain(|_, offer| offer.created.elapsed() < KEEP);
        offers.insert(id, Offer { stage: Stage::Sent, created: Instant::now(), replacement: None });
        id
    }

    pub fn stage(&self, id: Uuid) -> Option<Stage> {
        self.offers().get(&id).map(|offer| offer.stage)
    }

    /// This offer may continue an existing download at a new address. Closing
    /// that dialog without using the address must not count as taking it over.
    pub fn replaces_address(&self, id: Uuid, address: String) {
        if let Some(offer) = self.offers().get_mut(&id) {
            offer.replacement = Some(address);
        }
    }

    pub fn settle(&self, id: Uuid, accepted: bool) {
        self.advance(id, if accepted { Stage::Accepted } else { Stage::Rejected });
    }

    fn advance(&self, id: Uuid, next: Stage) -> bool {
        let mut offers = self.offers();
        let Some(offer) = offers.get_mut(&id) else { return false };
        let allowed = match next {
            Stage::Received => offer.stage == Stage::Sent,
            // A withdrawn offer stays withdrawn: the browser already has the file.
            _ => !matches!(offer.stage, Stage::Accepted | Stage::Rejected),
        };
        if allowed {
            offer.stage = next;
            drop(offers);
            self.changed.notify_waiters();
        }
        allowed
    }

    fn report(&self, payload: &str) {
        match serde_json::from_str(payload) {
            Ok(Report::Reset) => {
                for offer in self.offers().values_mut() {
                    if matches!(offer.stage, Stage::Sent | Stage::Received) {
                        offer.stage = Stage::Rejected;
                    }
                }
                self.changed.notify_waiters();
            }
            Ok(Report::Received { id }) => {
                self.advance(id, Stage::Received);
            }
            Ok(Report::Rejected { id }) => self.settle(id, false),
            Ok(Report::Added { id, queued: true, .. }) => self.settle(id, true),
            Ok(Report::Added { id, download_id, .. }) => {
                self.advance(id, Stage::Added(download_id));
            }
            Err(error) => tracing::warn!("Ignored an invalid handoff report: {error}"),
        }
    }

    /// Wait until the window has the offer. One that does not arrive in time is
    /// rejected, so that a late answer cannot take over the browser's download.
    pub async fn delivered(&self, id: Uuid, patience: Duration) -> bool {
        let answered = async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.stage(id) != Some(Stage::Sent) {
                    break;
                }
                changed.await;
            }
        };
        let _ = tokio::time::timeout(patience, answered).await;
        if self.stage(id) == Some(Stage::Sent) {
            self.settle(id, false);
        }
        self.stage(id).is_some_and(|stage| stage != Stage::Rejected)
    }

    /// Take an offer back unless the user already added it.
    pub fn withdraw(&self, id: Uuid) -> bool {
        match self.offers().get_mut(&id) {
            Some(offer) if matches!(offer.stage, Stage::Sent | Stage::Received) => {
                offer.stage = Stage::Rejected;
                true
            }
            _ => false,
        }
    }

    /// Whether the download added for an offer has taken it over by now.
    /// `running` tells that its transfer has been started and not ended.
    pub fn judge(&self, id: Uuid, download: Option<&Download>, running: bool) -> Outcome {
        let replacement = self.offers().get(&id).and_then(|offer| offer.replacement.clone());
        let used = |download: &&Download| replacement.as_ref().is_none_or(|address| download.url == *address);
        let outcome = outcome_of(download.filter(used), running);
        if outcome != Outcome::Pending {
            self.settle(id, outcome == Outcome::Accepted);
        }
        outcome
    }
}

/// Whether an added download can replace the browser's copy: the server has
/// delivered data, or the download waits because the user or a queue wants so.
fn outcome_of(download: Option<&Download>, running: bool) -> Outcome {
    let Some(download) = download else { return Outcome::Rejected };
    // Providers report their progress outside the saved byte count.
    let media = download.web_media.is_some() || download.youtube.is_some();
    match download.status {
        // A transfer that has just been started is still listed as waiting.
        DownloadStatus::Queued | DownloadStatus::Paused if running && !media => Outcome::Pending,
        DownloadStatus::Queued | DownloadStatus::Paused | DownloadStatus::Completed => Outcome::Accepted,
        DownloadStatus::Failed | DownloadStatus::Cancelled | DownloadStatus::Deleted => Outcome::Rejected,
        DownloadStatus::Downloading | DownloadStatus::Pending if media || download.downloaded > 0 => Outcome::Accepted,
        DownloadStatus::Downloading | DownloadStatus::Pending => Outcome::Pending,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROMPT: Duration = Duration::from_millis(50);

    fn report(handoffs: &Handoffs, status: &str, id: Uuid) {
        handoffs.report(&serde_json::json!({ "status": status, "id": id }).to_string());
    }

    #[tokio::test]
    async fn only_an_answered_offer_counts_as_delivered() {
        let handoffs = Arc::new(Handoffs::default());
        let silent = handoffs.offer();
        assert!(!handoffs.delivered(silent, PROMPT).await);
        // The browser was told to keep the file, so a late answer changes nothing.
        report(&handoffs, "received", silent);
        assert_eq!(handoffs.stage(silent), Some(Stage::Rejected));

        let id = handoffs.offer();
        let answer = handoffs.clone();
        let window = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            report(&answer, "received", id);
        });
        let asked = Instant::now();
        assert!(handoffs.delivered(id, Duration::from_secs(30)).await);
        assert!(asked.elapsed() < Duration::from_secs(5));
        assert_eq!(handoffs.stage(id), Some(Stage::Received));
        window.await.unwrap();
    }

    #[tokio::test]
    async fn a_restarted_window_rejects_offers_it_no_longer_shows() {
        let handoffs = Handoffs::default();
        let shown = handoffs.offer();
        report(&handoffs, "received", shown);
        let started = handoffs.offer();
        let download_id = Uuid::new_v4();
        handoffs.report(&serde_json::json!({ "status": "added", "id": started, "download_id": download_id }).to_string());
        handoffs.report(r#"{"status":"reset"}"#);
        assert_eq!(handoffs.stage(shown), Some(Stage::Rejected));
        assert_eq!(handoffs.stage(started), Some(Stage::Added(download_id)));
    }

    #[test]
    fn dismissed_queued_and_withdrawn_offers_are_final() {
        let handoffs = Handoffs::default();
        let dismissed = handoffs.offer();
        report(&handoffs, "received", dismissed);
        report(&handoffs, "rejected", dismissed);
        assert_eq!(handoffs.stage(dismissed), Some(Stage::Rejected));

        let later = handoffs.offer();
        handoffs.report(&serde_json::json!({
            "status": "added", "id": later, "download_id": Uuid::new_v4(), "queued": true
        }).to_string());
        assert_eq!(handoffs.stage(later), Some(Stage::Accepted));
        assert!(!handoffs.withdraw(later));

        let finished = handoffs.offer();
        report(&handoffs, "received", finished);
        assert!(handoffs.withdraw(finished));
        assert!(!handoffs.withdraw(finished));
        assert_eq!(handoffs.stage(finished), Some(Stage::Rejected));

        handoffs.report("not json");
        assert_eq!(handoffs.stage(Uuid::new_v4()), None);
    }

    #[test]
    fn a_new_address_must_have_reached_the_existing_download() {
        let address = "https://files.test/a.zip?token=new";
        let mut download = Download::new("https://files.test/a.zip?token=old".into(), "downloads".into(), Uuid::nil());
        download.status = DownloadStatus::Paused;
        download.downloaded = 10;
        let handoffs = Handoffs::default();
        let abandoned = handoffs.offer();
        handoffs.replaces_address(abandoned, address.into());
        assert_eq!(handoffs.judge(abandoned, Some(&download), false), Outcome::Rejected);
        assert_eq!(handoffs.stage(abandoned), Some(Stage::Rejected));

        let used = handoffs.offer();
        handoffs.replaces_address(used, address.into());
        download.url = address.into();
        assert_eq!(handoffs.judge(used, Some(&download), false), Outcome::Accepted);
        // Later changes to the download no longer matter to the browser.
        assert_eq!(handoffs.stage(used), Some(Stage::Accepted));
    }

    #[test]
    fn a_download_replaces_the_browser_copy_only_once_it_works() {
        let mut download = Download::new("https://files.test/a.zip".into(), "downloads".into(), Uuid::nil());
        let mut outcome = |status: DownloadStatus, downloaded: u64| {
            download.status = status;
            download.downloaded = downloaded;
            outcome_of(Some(&download), false)
        };
        assert_eq!(outcome(DownloadStatus::Downloading, 0), Outcome::Pending);
        assert_eq!(outcome(DownloadStatus::Downloading, 1), Outcome::Accepted);
        assert_eq!(outcome(DownloadStatus::Queued, 0), Outcome::Accepted);
        assert_eq!(outcome(DownloadStatus::Completed, 0), Outcome::Accepted);
        assert_eq!(outcome(DownloadStatus::Failed, 10), Outcome::Rejected);
        assert_eq!(outcome(DownloadStatus::Cancelled, 0), Outcome::Rejected);
        assert_eq!(outcome_of(None, false), Outcome::Rejected);
    }

    #[test]
    fn a_transfer_that_is_only_starting_does_not_count_as_waiting() {
        let mut download = Download::new("https://files.test/a.zip".into(), "downloads".into(), Uuid::nil());
        let handoffs = Handoffs::default();
        let id = handoffs.offer();
        for status in [DownloadStatus::Queued, DownloadStatus::Paused, DownloadStatus::Downloading] {
            download.status = status;
            assert_eq!(handoffs.judge(id, Some(&download), true), Outcome::Pending, "{status:?}");
        }
        // Its first request was refused, so the browser must still have its copy.
        download.status = DownloadStatus::Failed;
        assert_eq!(handoffs.judge(id, Some(&download), true), Outcome::Rejected);
        assert_eq!(handoffs.stage(id), Some(Stage::Rejected));
    }
}
