//! Queue Scheduler - handles timed start/stop of queues
//!
//! Runs a background task that periodically checks queue schedules
//! and starts/stops queues at the configured times.

use chrono::{Datelike, Local, NaiveDateTime, NaiveTime, Weekday};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tokio::time::interval;
use tracing::{info, warn};
use crate::queue::QueueManager;
use crate::DlmanCore;
use dlman_types::{Queue, Schedule};

/// How late a queue without a stop time may still start, after the computer
/// was asleep or the application closed at its start time.
const LATE_START: chrono::Duration = chrono::Duration::hours(4);

/// Scheduler that manages automatic queue start/stop based on time schedules
pub struct QueueScheduler {
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Reference to queue manager
    queue_manager: Arc<QueueManager>,
    /// Cancellation flag
    running: Arc<RwLock<bool>>,
}

impl QueueScheduler {
    pub fn new(queue_manager: Arc<QueueManager>) -> Self {
        Self {
            task: Mutex::new(None),
            queue_manager,
            running: Arc::new(RwLock::new(false)),
        }
    }
    
    /// Start the scheduler background task
    pub async fn start(&self, core: DlmanCore) {
        let mut task = self.task.lock().await;
        let mut is_running = self.running.write().await;
        if *is_running {
            info!("Scheduler already running");
            return;
        }
        *is_running = true;
        drop(is_running);
        
        let running = self.running.clone();
        let queue_manager = self.queue_manager.clone();
        
        info!("Starting queue scheduler");
        
        *task = Some(tokio::spawn(async move {
            let mut interval = interval(Duration::from_secs(30)); // Check every 30 seconds
            // After sleep one check is enough, not one for each that was missed.
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            
            loop {
                interval.tick().await;
                
                // Check if we should stop
                if !*running.read().await {
                    info!("Scheduler stopped");
                    break;
                }
                
                check_schedules(&queue_manager, &core, Local::now().naive_local()).await;
            }
        }));
    }
    
    /// Stop the scheduler
    pub async fn stop(&self) {
        let mut task = self.task.lock().await;
        let mut running = self.running.write().await;
        *running = false;
        drop(running);
        if let Some(task) = task.take() {
            task.abort();
            let _ = task.await;
        }
        info!("Stopping queue scheduler");
    }
}

/// Carry out what the queues' schedules ask for at `now`, including what was
/// missed while the computer was asleep or the application closed.
pub(crate) async fn check_schedules(queue_manager: &QueueManager, core: &DlmanCore, now: NaiveDateTime) {
    for queue in queue_manager.get_all_queues().await {
        let Some(schedule) = queue.schedule.as_ref().filter(|schedule| schedule.enabled) else { continue };
        let handled = queue_manager.state.read().await.schedules.get(&queue.id).copied();
        let Some(change) = latest_change(schedule, handled, now) else {
            if handled.is_none() {
                queue_manager.state.update(|state| state.schedules.insert(queue.id, now)).await;
            }
            continue;
        };
        let result = match change.action {
            Action::Stop if queue_manager.is_running(queue.id).await => {
                info!("Scheduler: Stopping queue '{}', scheduled for {}", queue.name, change.at);
                queue_manager.stop_queue_and_downloads(core, queue.id).await
            }
            // It ran when the application closed, and should not go on now.
            Action::Stop => queue_manager.forget_interrupted_queue(core, queue.id).await,
            // Without work the queue would only end again, and run its post-action.
            Action::Start if !change.too_late
                && !queue_manager.is_transferring(core, queue.id).await
                && queue_manager.has_startable_work(core, queue.id).await =>
            {
                info!("Scheduler: Starting queue '{}', scheduled for {}", queue.name, change.at);
                queue_manager.start_queue(core.clone(), queue.id).await
            }
            Action::Start => Ok(()),
        };
        match result {
            Ok(()) => {
                queue_manager.state.update(|state| state.schedules.insert(queue.id, change.at)).await;
            }
            Err(error) => warn!("Failed to follow the schedule of queue '{}': {}", queue.name, error),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Action {
    Start,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Change {
    at: NaiveDateTime,
    action: Action,
    /// A start that was missed for too long to still make up for it.
    too_late: bool,
}

/// The last start or stop up to `now` that has not been `handled` yet.
///
/// A schedule's days are those on which it starts. A stop time that is not
/// after the start time belongs to the following day.
fn latest_change(schedule: &Schedule, handled: Option<NaiveDateTime>, now: NaiveDateTime) -> Option<Change> {
    // Ignore a record from the future, left by a clock that was wrong.
    let handled = handled.filter(|handled| *handled <= now + chrono::Duration::days(1));
    let mut latest: Option<Change> = None;
    for days_ago in 0..=8 {
        let day = now.date() - chrono::Duration::days(days_ago);
        if !schedule.days.contains(&day.weekday()) {
            continue;
        }
        let start = schedule.start_time.map(|time| day.and_time(time));
        let stop = schedule.stop_time.map(|time| {
            let overnight = schedule.start_time.is_some_and(|start| time <= start);
            day.and_time(time) + chrono::Duration::days(overnight as i64)
        });
        for (at, action) in [(start, Action::Start), (stop, Action::Stop)] {
            let Some(at) = at.filter(|at| *at <= now) else { continue };
            // When one window ends as the next begins, the queue goes on.
            let newer = latest.map_or(true, |known| at > known.at || (at == known.at && action == Action::Start));
            if newer {
                let too_late = action == Action::Start && stop.is_none() && now - at > LATE_START;
                latest = Some(Change { at, action, too_late });
            }
        }
    }
    latest.filter(|change| match handled {
        Some(handled) => change.at > handled,
        // Nothing is known about earlier runs: a queue that runs now was
        // started by hand, perhaps after this stop.
        None => change.action == Action::Start,
    })
}

/// Calculate time until next scheduled start for a queue
pub fn time_until_next_start(queue: &Queue) -> Option<Duration> {
    let schedule = queue.schedule.as_ref()?;
    
    if !schedule.enabled {
        return None;
    }
    
    let start_time = schedule.start_time?;
    
    let now = Local::now();
    let current_time = now.time();
    let current_day = now.weekday();
    
    // Check each day starting from today
    for day_offset in 0u32..7 {
        let check_day = match (current_day.num_days_from_monday() + day_offset) % 7 {
            0 => Weekday::Mon,
            1 => Weekday::Tue,
            2 => Weekday::Wed,
            3 => Weekday::Thu,
            4 => Weekday::Fri,
            5 => Weekday::Sat,
            6 => Weekday::Sun,
            _ => unreachable!(),
        };
        
        if !schedule.days.contains(&check_day) {
            continue;
        }
        
        // If today and start_time is in the future
        if day_offset == 0 && start_time > current_time {
            let diff = start_time - current_time;
            return Some(Duration::from_secs(diff.num_seconds() as u64));
        }
        
        // For future days
        if day_offset > 0 {
            // Calculate seconds until midnight, then add time for remaining days and start_time
            let seconds_until_midnight = (NaiveTime::from_hms_opt(23, 59, 59).unwrap() - current_time).num_seconds() + 1;
            let seconds_for_full_days = (day_offset - 1) as i64 * 24 * 60 * 60;
            let seconds_until_start = start_time.signed_duration_since(NaiveTime::from_hms_opt(0, 0, 0).unwrap()).num_seconds();
            
            let total_seconds = seconds_until_midnight + seconds_for_full_days + seconds_until_start;
            return Some(Duration::from_secs(total_seconds as u64));
        }
    }
    
    None
}

/// Format duration as human-readable string
pub fn format_duration_until(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    
    if total_secs < 60 {
        return format!("{}s", total_secs);
    }
    
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    
    if hours == 0 {
        format!("{}m", minutes)
    } else if hours < 24 {
        format!("{}h {}m", hours, minutes)
    } else {
        let days = hours / 24;
        let remaining_hours = hours % 24;
        format!("{}d {}h", days, remaining_hours)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WEEKDAYS: [Weekday; 5] = [Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri];

    fn time(value: &str) -> NaiveTime {
        NaiveTime::parse_from_str(value, "%H:%M").unwrap()
    }

    /// A time in the week from Monday 2 March 2026.
    fn on(day: Weekday, value: &str) -> NaiveDateTime {
        let monday = chrono::NaiveDate::from_ymd_opt(2026, 3, 2).unwrap();
        (monday + chrono::Duration::days(day.num_days_from_monday() as i64)).and_time(time(value))
    }

    fn schedule(start: Option<&str>, stop: Option<&str>, days: &[Weekday]) -> Schedule {
        Schedule { enabled: true, start_time: start.map(time), stop_time: stop.map(time), days: days.to_vec() }
    }

    fn action(schedule: &Schedule, handled: Option<NaiveDateTime>, now: NaiveDateTime) -> Option<Action> {
        latest_change(schedule, handled, now).filter(|change| !change.too_late).map(|change| change.action)
    }

    #[test]
    fn an_overnight_window_ends_on_the_day_after_it_began() {
        let nights = schedule(Some("22:00"), Some("06:00"), &WEEKDAYS);
        let started = Some(on(Weekday::Fri, "22:00"));
        assert_eq!(action(&nights, started, on(Weekday::Sat, "05:59")), None);
        assert_eq!(action(&nights, started, on(Weekday::Sat, "06:00")), Some(Action::Stop));
        // Sunday's night is not selected, so nothing ends on Monday morning.
        let sunday = Some(on(Weekday::Sun, "12:00"));
        let next_monday = on(Weekday::Mon, "06:01") + chrono::Duration::days(7);
        assert_eq!(action(&nights, sunday, next_monday), None);

        // Within one day the stop follows the selected day itself.
        let days = schedule(Some("09:00"), Some("17:00"), &[Weekday::Sat]);
        assert_eq!(action(&days, Some(on(Weekday::Sat, "09:00")), on(Weekday::Sat, "17:00")), Some(Action::Stop));
        // Without a start time, the days are those of the stop.
        let only_stop = schedule(None, Some("06:00"), &[Weekday::Sat]);
        assert_eq!(action(&only_stop, started, on(Weekday::Sat, "06:00")), Some(Action::Stop));
        assert_eq!(action(&only_stop, Some(on(Weekday::Sat, "12:00")), on(Weekday::Sun, "06:00")), None);
    }

    #[test]
    fn a_missed_start_is_made_up_for_within_its_window() {
        let nights = schedule(Some("02:00"), Some("06:00"), &WEEKDAYS);
        let handled = Some(on(Weekday::Mon, "06:00"));
        assert_eq!(action(&nights, handled, on(Weekday::Tue, "01:59")), None);
        assert_eq!(action(&nights, handled, on(Weekday::Tue, "02:05")), Some(Action::Start));
        assert_eq!(action(&nights, handled, on(Weekday::Tue, "05:59")), Some(Action::Start));
        assert_eq!(action(&nights, handled, on(Weekday::Tue, "06:30")), Some(Action::Stop));
        // Also when nothing is known about earlier runs.
        assert_eq!(action(&nights, None, on(Weekday::Tue, "03:00")), Some(Action::Start));
        assert_eq!(action(&nights, None, on(Weekday::Tue, "07:00")), None);
        // Once it was followed, stopping the queue by hand is final.
        assert_eq!(action(&nights, Some(on(Weekday::Tue, "02:00")), on(Weekday::Tue, "03:00")), None);
        // A clock that was a year ahead does not disable the schedule.
        let wrong = Some(on(Weekday::Mon, "06:00") + chrono::Duration::days(365));
        assert_eq!(action(&nights, wrong, on(Weekday::Tue, "02:05")), Some(Action::Start));
    }

    #[test]
    fn without_a_stop_time_a_start_is_only_made_up_for_soon() {
        let start = schedule(Some("02:00"), None, &WEEKDAYS);
        let handled = Some(on(Weekday::Mon, "02:00"));
        assert_eq!(action(&start, handled, on(Weekday::Tue, "03:30")), Some(Action::Start));
        assert_eq!(action(&start, handled, on(Weekday::Tue, "12:00")), None);
        // Neither day selected, nor the stop of a day long ago.
        assert_eq!(action(&schedule(Some("02:00"), None, &[]), None, on(Weekday::Tue, "02:00")), None);
    }

    #[test]
    fn windows_that_follow_each_other_do_not_stop_the_queue() {
        let always = schedule(Some("00:00"), Some("00:00"), &[Weekday::Mon, Weekday::Tue]);
        let handled = Some(on(Weekday::Mon, "00:00"));
        assert_eq!(action(&always, handled, on(Weekday::Tue, "00:00")), Some(Action::Start));
        assert_eq!(action(&always, Some(on(Weekday::Tue, "00:00")), on(Weekday::Wed, "00:00")), Some(Action::Stop));
    }
}
