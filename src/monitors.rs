//! Monitors: a collection run on an interval, with a notification on failure.
//!
//! Each enabled monitor gets one task. A task waits a full interval before its
//! first run, then repeats until its cancellation token fires.

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::http::Engine;
use crate::model::{new_id, Collection};
use crate::notify;
use crate::runner::{self, LastRun};

/// One monitor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Monitor {
    pub id: String,
    pub name: String,
    /// The `Collection::id` this monitor runs.
    pub collection_id: String,
    pub interval_minutes: u64,
    pub enabled: bool,
}

impl Default for Monitor {
    fn default() -> Self {
        Self {
            id: new_id("mon"),
            name: "New monitor".to_string(),
            collection_id: String::new(),
            interval_minutes: 5,
            enabled: false,
        }
    }
}

impl Monitor {
    /// The interval as a duration, never zero seconds.
    pub fn period(&self) -> Duration {
        Duration::from_secs(self.interval_minutes.max(1) * 60)
    }
}

/// The document persisted to `~/.tongs/monitors.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorDocument {
    pub monitors: Vec<Monitor>,
}

/// A finished monitor run, for the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorRun {
    pub monitor_id: String,
    pub name: String,
    pub run: LastRun,
}

/// What the monitor tasks report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MonitorEvent {
    Fired(Box<MonitorRun>),
    Failed {
        monitor_id: String,
        error: String,
    },
}

/// Starts one task per enabled monitor, each with its resolved collection.
pub fn start_all(
    engine: &Engine,
    pairs: Vec<(Monitor, Collection)>,
    vars: HashMap<String, String>,
    events: Sender<MonitorEvent>,
    token: CancellationToken,
) {
    for (monitor, collection) in pairs {
        if !monitor.enabled {
            continue;
        }

        let engine = engine.clone();
        let events = events.clone();
        let token = token.clone();
        let vars = vars.clone();

        engine.clone().handle().spawn(async move {
            let mut ticker = tokio::time::interval(monitor.period());
            // The first tick of a tokio interval is immediate; wait a period.
            ticker.tick().await;

            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = ticker.tick() => {
                        run_once(&engine, &monitor, &collection, &vars, &events).await;
                    }
                }
            }
        });
    }
}

/// Runs one monitor immediately on the engine runtime.
pub fn run_now(
    engine: &Engine,
    monitor: Monitor,
    collection: Collection,
    vars: HashMap<String, String>,
    events: Sender<MonitorEvent>,
) {
    let engine = engine.clone();
    engine.clone().handle().spawn(async move {
        run_once(&engine, &monitor, &collection, &vars, &events).await;
    });
}

/// Runs the collection, reports the result and notifies on failure.
pub async fn run_once(
    engine: &Engine,
    monitor: &Monitor,
    collection: &Collection,
    vars: &HashMap<String, String>,
    events: &Sender<MonitorEvent>,
) {
    if collection.requests.is_empty() {
        let _ = events.send(MonitorEvent::Failed {
            monitor_id: monitor.id.clone(),
            error: format!("collection `{}` has no requests", collection.name),
        });
        return;
    }

    let run = runner::run_collection(
        engine,
        &collection.name,
        &runner::flatten(&collection.requests),
        vars,
    )
    .await;

    if run.failed() > 0 {
        let title = format!("Monitor failed: {}", monitor.name);
        let body = format!(
            "{} of {} requests failed in `{}`",
            run.failed(),
            run.rows.len(),
            collection.name
        );
        let _ = tokio::task::spawn_blocking(move || notify::show(&title, &body)).await;
    }

    let _ = events.send(MonitorEvent::Fired(Box::new(MonitorRun {
        monitor_id: monitor.id.clone(),
        name: monitor.name.clone(),
        run,
    })));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_period_is_never_zero() {
        let mut monitor = Monitor::default();
        monitor.interval_minutes = 0;
        assert_eq!(monitor.period(), Duration::from_secs(60));

        monitor.interval_minutes = 7;
        assert_eq!(monitor.period(), Duration::from_secs(7 * 60));
    }

    #[test]
    fn a_new_monitor_gets_an_id_and_starts_disabled() {
        let monitor = Monitor::default();
        assert!(monitor.id.starts_with("mon-"));
        assert!(!monitor.enabled);
    }

    #[test]
    fn documents_roundtrip_through_json() {
        let document = MonitorDocument {
            monitors: vec![Monitor {
                id: "mon-1".to_string(),
                name: "Nightly".to_string(),
                collection_id: "col-9".to_string(),
                interval_minutes: 60,
                enabled: true,
            }],
        };

        let json = serde_json::to_string(&document).expect("serialize");
        let back: MonitorDocument = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, document);
    }

    #[tokio::test]
    async fn an_empty_collection_reports_a_failure() {
        let engine = crate::http::spawn_engine(std::sync::mpsc::channel().0).expect("engine");
        let (tx, rx) = std::sync::mpsc::channel();
        let monitor = Monitor {
            name: "empty".to_string(),
            collection_id: "col-1".to_string(),
            ..Monitor::default()
        };
        let collection = Collection {
            id: "col-1".to_string(),
            name: "Empty".to_string(),
            requests: Vec::new(),
        };

        run_once(&engine, &monitor, &collection, &HashMap::new(), &tx).await;

        match rx.recv_timeout(Duration::from_secs(5)).expect("event") {
            MonitorEvent::Failed { error, .. } => assert!(error.contains("no requests")),
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
