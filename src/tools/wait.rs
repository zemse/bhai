//! `wait`, for the main agent: block until background work changes, instead of polling
//! `status`, `monitor list` or `write_stdin` for it.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::Notify;

use super::{BoxFuture, Live, Tool, bash};
use crate::agent::Cancel;
use crate::monitor::Monitors;

pub const NAME: &str = "wait";

const DEFAULT: Duration = Duration::from_secs(120);
const MAX: Duration = Duration::from_secs(1800);
/// Changes kept for the next `wait`; past this the oldest go.
const KEPT: usize = 32;
/// How soon an interrupt, a queued prompt or work ending without a change is noticed.
const TICK: Duration = Duration::from_millis(100);

/// The one wake-up every source of background change signals: a child's report, a
/// background command's exit, a monitor's state or hook. Each says what changed.
#[derive(Default)]
pub struct Signal {
    notify: Notify,
    changes: Mutex<VecDeque<Change>>,
}

struct Change {
    text: String,
    at: Instant,
    /// Its content also reaches the conversation as a message of its own.
    delivered: bool,
}

impl Signal {
    pub fn post(&self, text: impl Into<String>, delivered: bool) {
        {
            let mut changes = self.lock();
            if changes.len() >= KEPT {
                changes.pop_front();
            }
            changes.push_back(Change {
                text: text.into(),
                at: Instant::now(),
                delivered,
            });
        }
        self.notify.notify_one();
    }

    /// Drop the changes whose messages have just joined the history: the model reads
    /// them there, so a later `wait` has nothing to say about them.
    pub fn settle(&self) {
        self.lock().retain(|change| !change.delivered);
    }

    fn take(&self) -> Vec<Change> {
        self.lock().drain(..).collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Change>> {
        self.changes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Wait {
    pub signal: Arc<Signal>,
    pub children: Arc<Cancel>,
    pub exits: Arc<bash::Exits>,
    /// Also the way to the session's queue, which a prompt or a hook's wake joins.
    pub monitors: Option<Arc<Monitors>>,
}

fn parse(args: &Value) -> Result<Duration, String> {
    match args.get("timeout_secs") {
        None | Some(Value::Null) => Ok(DEFAULT),
        Some(value) => match value.as_u64() {
            Some(secs @ 1..) => Ok(Duration::from_secs(secs).min(MAX)),
            _ => Err(format!(
                "timeout_secs must be a whole number of seconds, 1 to {}",
                MAX.as_secs()
            )),
        },
    }
}

impl Wait {
    /// What is still running that could change, as one line; empty when nothing is.
    fn running(&self) -> String {
        let mut parts = Vec::new();
        match self.children.running_children() {
            0 => {}
            1 => parts.push("1 child".to_string()),
            n => parts.push(format!("{n} children")),
        }
        let sessions = bash::owned(&self.exits);
        if !sessions.is_empty() {
            let ids: Vec<String> = sessions.iter().map(u32::to_string).collect();
            let s = if ids.len() == 1 { "" } else { "s" };
            parts.push(format!("bash session{s} {}", ids.join(", ")));
        }
        let monitors: Vec<String> = self
            .monitors
            .as_ref()
            .map(|m| m.views())
            .unwrap_or_default()
            .into_iter()
            .filter(|view| matches!(view.state.as_str(), "running" | "stale"))
            .map(|view| view.id)
            .collect();
        if !monitors.is_empty() {
            let s = if monitors.len() == 1 { "" } else { "s" };
            parts.push(format!("monitor{s} {}", monitors.join(", ")));
        }
        parts.join("; ")
    }

    fn queued(&self) -> bool {
        self.monitors.as_ref().is_some_and(|m| m.queued())
    }

    async fn wait(&self, timeout: Duration, live: Live<'_>) -> String {
        let started = Instant::now();
        let mut first = true;
        loop {
            let notified = self.signal.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let changes = self.signal.take();
            if !changes.is_empty() {
                return changed(&changes, self.running());
            }
            if self.queued() {
                return "A message is waiting for you; it follows.".to_string();
            }
            if live.cancel.load(Ordering::Relaxed) {
                return "Interrupted while waiting.".to_string();
            }
            let running = self.running();
            if running.is_empty() {
                return match first {
                    true => "Nothing is running to wait for: no children, background commands \
or monitors."
                        .to_string(),
                    false => "Everything running has ended without reporting a change.".to_string(),
                };
            }
            first = false;
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero() {
                return format!(
                    "Nothing changed in {}s. Still running: {running}.",
                    timeout.as_secs()
                );
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep(left.min(TICK)) => {}
            }
        }
    }
}

fn changed(changes: &[Change], running: String) -> String {
    let mut out = String::from("Changed:");
    for change in changes {
        out.push_str("\n- ");
        out.push_str(&change.text);
        let ago = change.at.elapsed().as_secs();
        if ago > 0 {
            out.push_str(&format!(" ({ago}s ago)"));
        }
    }
    match running.is_empty() {
        true => out.push_str("\nNothing else is running."),
        false => out.push_str(&format!("\nStill running: {running}.")),
    }
    out
}

impl Tool for Wait {
    fn name(&self) -> &str {
        NAME
    }

    fn schema(&self) -> Value {
        json!({
            "type": "function",
            "name": NAME,
            "description": "Block until background work changes, then say what changed: a \
        child finished (its report follows as a message), a command `bash` left running exited (its \
        result follows as a message), or a monitor changed state or fired a hook. Also returns when a \
        message from the user arrives, on an interrupt, and when nothing is left running. Use it \
        instead of polling `status`, `monitor list` or `write_stdin` when the next step needs that \
        work; reports and exits arrive on their own anyway, so do not wait when there is other work \
        to do.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Longest to wait, 1 to 1800 seconds. Defaults to 120."
                    }
                },
                "additionalProperties": false
            }
        })
    }

    fn needs_approval(&self) -> bool {
        false
    }

    fn describe(&self, args: &Value) -> Result<String, String> {
        Ok(format!("wait up to {}s", parse(args)?.as_secs()))
    }

    fn execute<'a>(&'a self, args: &'a Value) -> BoxFuture<'a, (String, bool)> {
        static NEVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let live = Live {
            progress: &|_| {},
            cancel: &NEVER,
            conversation: None,
        };
        self.execute_live(args, live)
    }

    fn execute_live<'a>(
        &'a self,
        args: &'a Value,
        live: Live<'a>,
    ) -> BoxFuture<'a, (String, bool)> {
        Box::pin(async move {
            match parse(args) {
                Ok(timeout) => (self.wait(timeout, live).await, true),
                Err(e) => (e, false),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{ChildResult, Results};
    use std::sync::atomic::AtomicBool;

    fn wait(signal: &Arc<Signal>) -> (Wait, Arc<bash::Exits>) {
        let exits = bash::Exits::new(Arc::clone(signal));
        let wait = Wait {
            signal: Arc::clone(signal),
            children: Arc::default(),
            exits: Arc::clone(&exits),
            monitors: None,
        };
        (wait, exits)
    }

    #[test]
    fn the_timeout_is_bounded_and_defaults() {
        assert_eq!(parse(&json!({})).unwrap(), DEFAULT);
        assert_eq!(parse(&json!({"timeout_secs": 5})).unwrap().as_secs(), 5);
        assert_eq!(parse(&json!({"timeout_secs": 99_999})).unwrap(), MAX);
        assert!(parse(&json!({"timeout_secs": 0})).is_err());
        assert!(parse(&json!({"timeout_secs": "5"})).is_err());
    }

    #[test]
    fn settling_drops_what_reached_the_history_and_keeps_the_rest() {
        let signal = Signal::default();
        signal.post("child a finished", true);
        signal.post("monitor m1 (build) is now done", false);
        signal.settle();
        let left: Vec<String> = signal.take().into_iter().map(|c| c.text).collect();
        assert_eq!(left, ["monitor m1 (build) is now done"]);
        for n in 0..KEPT + 5 {
            signal.post(format!("change {n}"), false);
        }
        let kept = signal.take();
        assert_eq!(kept.len(), KEPT);
        assert_eq!(kept[0].text, "change 5");
    }

    #[tokio::test]
    async fn with_nothing_running_it_returns_at_once() {
        let signal = Arc::new(Signal::default());
        let (wait, _exits) = wait(&signal);
        let (out, ok) = wait.execute(&json!({"timeout_secs": 600})).await;
        assert!(ok);
        assert!(out.starts_with("Nothing is running to wait for"), "{out}");
    }

    #[tokio::test]
    async fn it_times_out_saying_what_is_still_running() {
        let signal = Arc::new(Signal::default());
        let (wait, _exits) = wait(&signal);
        let _running = wait.children.child("abc123");
        let started = Instant::now();
        let (out, ok) = wait.execute(&json!({"timeout_secs": 1})).await;
        assert!(ok);
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!(out, "Nothing changed in 1s. Still running: 1 child.");
    }

    #[tokio::test]
    async fn an_interrupt_ends_the_wait() {
        let signal = Arc::new(Signal::default());
        let (wait, _exits) = wait(&signal);
        let _running = wait.children.child("abc123");
        let cancel = AtomicBool::new(true);
        let live = Live {
            progress: &|_| {},
            cancel: &cancel,
            conversation: None,
        };
        let (out, _) = wait.execute_live(&json!({}), live).await;
        assert_eq!(out, "Interrupted while waiting.");
    }

    #[tokio::test]
    async fn a_child_report_wakes_it() {
        let signal = Arc::new(Signal::default());
        let (wait, _exits) = wait(&signal);
        let running = wait.children.child("abc123");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let results = Results::new(tx, Arc::clone(&signal));
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(running);
            results.send(ChildResult {
                report_id: "r1".into(),
                id: "abc123".into(),
                identity: "worker".into(),
                description: "look around".into(),
                text: "child abc123 (worker) finished".into(),
            });
        });
        let started = Instant::now();
        let (out, _) = wait.execute(&json!({"timeout_secs": 30})).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            out,
            "Changed:\n- child abc123 (worker) finished: look around\nNothing else is running."
        );
        // The report itself is still on its way into the history.
        assert_eq!(rx.try_recv().unwrap().id, "abc123");
    }

    #[tokio::test]
    async fn a_command_left_running_wakes_it_and_is_collected_as_its_poll_would_be() {
        let signal = Arc::new(Signal::default());
        let (wait, exits) = wait(&signal);
        let args = json!({"command": "sleep 0.6; echo finished", "yield_time_ms": 250});
        let (started, _) = bash::OWNER
            .scope(Some(Arc::clone(&exits)), bash::Bash.execute(&args))
            .await;
        let Some(bash::Outcome::Running(id)) = bash::outcome(&started) else {
            panic!("{started}");
        };
        assert_eq!(bash::owned(&exits), [id]);
        // One started where no agent owns the task is nobody's to report.
        let (other, _) = bash::Bash.execute(&args).await;
        let Some(bash::Outcome::Running(other)) = bash::outcome(&other) else {
            panic!("{other}");
        };
        assert_eq!(bash::owned(&exits), [id]);

        let (out, _) = wait.execute(&json!({"timeout_secs": 30})).await;
        assert!(
            out.starts_with(&format!(
                "Changed:\n- bash session {id} exited: sleep 0.6; echo finished"
            )),
            "{out}"
        );
        tokio::time::timeout(Duration::from_secs(1), exits.exited())
            .await
            .unwrap();
        assert_eq!(exits.take(), [id]);
        let exit = bash::reap(id).await.unwrap();
        assert_eq!(exit.command, "sleep 0.6; echo finished");
        assert!(
            exit.result.starts_with("exit code: 0\nfinished"),
            "{}",
            exit.result
        );
        assert!(bash::session(id).is_none());
        assert!(bash::reap(id).await.is_none());
        assert!(bash::stop(other));
    }

    #[tokio::test]
    async fn a_monitor_changing_state_wakes_it() {
        let (tx_user, _rx_user) = tokio::sync::mpsc::channel(16);
        let (tx_control, _rx_control) = tokio::sync::mpsc::channel(16);
        let session = crate::session::Session::new(
            "fake".into(),
            "low".into(),
            "general".into(),
            tx_user,
            tx_control,
            Arc::default(),
            Arc::default(),
            None,
        );
        let monitors = session.monitors();
        let signal = Arc::new(Signal::default());
        monitors.signal(&signal);
        let (mut wait, _exits) = wait(&signal);
        wait.monitors = Some(Arc::clone(&monitors));
        let id = monitors
            .add(crate::monitor::Spec {
                name: "build".into(),
                command: "sleep 0.3; printf '%s' '{\"status\":\"done\"}'".into(),
                workdir: std::env::temp_dir(),
                interval_secs: 1,
                timeout_secs: 5,
                hooks: vec![],
            })
            .unwrap();
        let (out, _) = wait.execute(&json!({"timeout_secs": 30})).await;
        assert_eq!(
            out,
            format!("Changed:\n- monitor {id} (build) is now done\nNothing else is running.")
        );
        monitors.shutdown();
    }
}
