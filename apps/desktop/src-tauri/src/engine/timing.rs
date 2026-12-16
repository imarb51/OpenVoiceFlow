//! Per-request stage clocks (docs/SPEED_ARCHITECTURE.md §3.8).
//!
//! Every voice request gets one `Timing`. Stages are milliseconds measured
//! from the request's origin: the moment the push-to-talk key was released
//! (end of speech) or, for typed tasks, the moment the task was submitted.
//! The finished record is appended to `engine-events.jsonl`, kept in memory
//! for Settings › Setup, and included in "Copy diagnostics".
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Instant,
};

/// Request stages in pipeline order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Transcript available to the engine.
    Transcript,
    /// Local router decided how to handle the request.
    Route,
    /// First streamed token (or full reply, for non-streaming calls) from the planner.
    FirstToken,
    /// First complete plan line parsed.
    FirstLine,
    /// First desktop action started.
    FirstAction,
    /// Task finished (successfully or not).
    Done,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct TimingRecord {
    pub task_id: u64,
    /// How the request was handled: dictation, instant, launch, planner, classic.
    pub path: String,
    pub outcome: String,
    pub transcript_ms: Option<u64>,
    pub route_ms: Option<u64>,
    pub first_token_ms: Option<u64>,
    pub first_line_ms: Option<u64>,
    pub first_action_ms: Option<u64>,
    pub done_ms: Option<u64>,
    pub ai_calls: u64,
    pub observe_count: u64,
    pub elements_read_ms: u64,
}

pub struct Timing {
    origin: Instant,
    record: Mutex<TimingRecord>,
    ai_calls: AtomicU64,
    observe_count: AtomicU64,
    elements_read_ms: AtomicU64,
}

impl Timing {
    pub fn new(task_id: u64, origin: Instant) -> Self {
        Self {
            origin,
            record: Mutex::new(TimingRecord {
                task_id,
                ..TimingRecord::default()
            }),
            ai_calls: AtomicU64::new(0),
            observe_count: AtomicU64::new(0),
            elements_read_ms: AtomicU64::new(0),
        }
    }
    pub fn elapsed_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }
    /// Records the first time a stage is reached; later marks are ignored.
    pub fn mark(&self, stage: Stage) {
        let now = Some(self.elapsed_ms());
        let mut r = self.record.lock().unwrap();
        let slot = match stage {
            Stage::Transcript => &mut r.transcript_ms,
            Stage::Route => &mut r.route_ms,
            Stage::FirstToken => &mut r.first_token_ms,
            Stage::FirstLine => &mut r.first_line_ms,
            Stage::FirstAction => &mut r.first_action_ms,
            Stage::Done => &mut r.done_ms,
        };
        if slot.is_none() {
            *slot = now;
        }
    }
    pub fn set_path(&self, path: &str) {
        self.record.lock().unwrap().path = path.into();
    }
    pub fn ai_call(&self) {
        self.ai_calls.fetch_add(1, Ordering::Relaxed);
    }
    pub fn observed(&self, ms: u64) {
        self.observe_count.fetch_add(1, Ordering::Relaxed);
        self.elements_read_ms.fetch_add(ms, Ordering::Relaxed);
    }
    /// Closes the record (marks Done if not yet marked) and returns it.
    pub fn finish(&self, outcome: &str) -> TimingRecord {
        self.mark(Stage::Done);
        let mut r = self.record.lock().unwrap().clone();
        r.outcome = outcome.into();
        r.ai_calls = self.ai_calls.load(Ordering::Relaxed);
        r.observe_count = self.observe_count.load(Ordering::Relaxed);
        r.elements_read_ms = self.elements_read_ms.load(Ordering::Relaxed);
        r
    }
    pub fn snapshot(&self) -> TimingRecord {
        let mut r = self.record.lock().unwrap().clone();
        r.ai_calls = self.ai_calls.load(Ordering::Relaxed);
        r.observe_count = self.observe_count.load(Ordering::Relaxed);
        r.elements_read_ms = self.elements_read_ms.load(Ordering::Relaxed);
        r
    }
}

/// Median stage times over recent requests, per handling path.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct TimingSummary {
    pub path: String,
    pub requests: usize,
    pub median_first_action_ms: Option<u64>,
    pub median_done_ms: Option<u64>,
    pub median_transcript_ms: Option<u64>,
    pub median_ai_calls: Option<u64>,
}

pub const RECENT_LIMIT: usize = 20;

#[derive(Default)]
pub struct RecentTimings {
    records: Mutex<VecDeque<TimingRecord>>,
}

impl RecentTimings {
    pub fn push(&self, record: TimingRecord) {
        let mut records = self.records.lock().unwrap();
        if records.len() == RECENT_LIMIT {
            records.pop_front();
        }
        records.push_back(record);
    }
    pub fn all(&self) -> Vec<TimingRecord> {
        self.records.lock().unwrap().iter().cloned().collect()
    }
    pub fn summary(&self) -> Vec<TimingSummary> {
        summarize(&self.all())
    }
}

fn median(mut values: Vec<u64>) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    Some(if values.len() % 2 == 0 {
        (values[mid - 1] + values[mid]) / 2
    } else {
        values[mid]
    })
}

pub fn summarize(records: &[TimingRecord]) -> Vec<TimingSummary> {
    let mut paths: Vec<String> = Vec::new();
    for r in records {
        if !paths.contains(&r.path) {
            paths.push(r.path.clone());
        }
    }
    paths
        .into_iter()
        .map(|path| {
            let rs: Vec<&TimingRecord> = records.iter().filter(|r| r.path == path).collect();
            TimingSummary {
                requests: rs.len(),
                median_first_action_ms: median(rs.iter().filter_map(|r| r.first_action_ms).collect()),
                median_done_ms: median(rs.iter().filter_map(|r| r.done_ms).collect()),
                median_transcript_ms: median(rs.iter().filter_map(|r| r.transcript_ms).collect()),
                median_ai_calls: median(rs.iter().map(|r| r.ai_calls).collect()),
                path,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn stages_are_marked_once_and_counters_add_up() {
        let t = Timing::new(7, Instant::now());
        t.set_path("planner");
        t.mark(Stage::Transcript);
        std::thread::sleep(Duration::from_millis(5));
        t.mark(Stage::FirstAction);
        let first = t.snapshot().first_action_ms;
        std::thread::sleep(Duration::from_millis(5));
        t.mark(Stage::FirstAction);
        assert_eq!(t.snapshot().first_action_ms, first);
        t.ai_call();
        t.ai_call();
        t.observed(12);
        t.observed(3);
        let r = t.finish("completed");
        assert_eq!(r.task_id, 7);
        assert_eq!(r.ai_calls, 2);
        assert_eq!(r.observe_count, 2);
        assert_eq!(r.elements_read_ms, 15);
        assert!(r.done_ms.unwrap() >= r.first_action_ms.unwrap());
        assert_eq!(r.outcome, "completed");
    }

    #[test]
    fn summary_reports_medians_per_path_and_keeps_only_recent() {
        let recent = RecentTimings::default();
        for i in 0..(RECENT_LIMIT as u64 + 5) {
            recent.push(TimingRecord {
                task_id: i,
                path: if i % 2 == 0 { "dictation".into() } else { "planner".into() },
                done_ms: Some(i * 10),
                first_action_ms: Some(i),
                ai_calls: i % 3,
                ..TimingRecord::default()
            });
        }
        assert_eq!(recent.all().len(), RECENT_LIMIT);
        let summary = recent.summary();
        assert_eq!(summary.len(), 2);
        let dictation = summary.iter().find(|s| s.path == "dictation").unwrap();
        assert_eq!(dictation.requests, 10);
        assert!(dictation.median_done_ms.is_some());
        assert_eq!(median(vec![3, 1, 2]), Some(2));
        assert_eq!(median(vec![4, 1, 2, 3]), Some(2));
        assert_eq!(median(vec![]), None);
    }
}
