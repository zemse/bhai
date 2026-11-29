//! `update_plan`, for the main agent: progress on the goal, or a standalone checklist
//! for analysis. It touches nothing outside the session, so it needs no approval.

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{BoxFuture, Tool};
use crate::agent::AgentEvent;
use crate::hooks::Event;
use crate::permissions::Policy;
use crate::plan::{Plan, Shared, Status};

pub const NAME: &str = "update_plan";

pub struct UpdatePlan {
    pub plan: Shared,
    /// Told as the call runs, so the panel moves with the work rather than at turn end.
    pub tx: mpsc::UnboundedSender<AgentEvent>,
    /// Where TaskCreated and TaskCompleted handlers come from; `None` runs none.
    pub policy: Option<Arc<Policy>>,
}

impl UpdatePlan {
    /// TaskCreated for each step `args` adds and TaskCompleted for each it completes, plan
    /// steps standing in for Claude Code's tasks; why a handler refused, if one did.
    async fn task_hooks(&self, policy: &Policy, args: &Value) -> Result<(), String> {
        let (hooks, notices) = crate::hooks::Hooks::of(policy).await;
        for notice in notices {
            let _ = self.tx.send(AgentEvent::Info(notice));
        }
        if !hooks.any(Event::TaskCreated) && !hooks.any(Event::TaskCompleted) {
            return Ok(());
        }
        let previous = self.plan.get();
        // An edit the plan refuses is refused before any handler hears of it.
        let Ok(Some(next)) = Plan::edited(args, previous.as_ref()) else {
            return Ok(());
        };
        for step in &next.steps {
            let before = previous
                .as_ref()
                .and_then(|p| p.steps.iter().find(|s| s.step == step.step));
            let completed = step.status == Status::Completed
                && before.is_none_or(|b| b.status != Status::Completed);
            let events = [
                before.is_none().then_some(Event::TaskCreated),
                completed.then_some(Event::TaskCompleted),
            ];
            for event in events.into_iter().flatten() {
                let input = json!({"task_id": step.step, "task_subject": step.step});
                let outcome = hooks.fire(event, "", input).await;
                for notice in outcome.notices {
                    let _ = self.tx.send(AgentEvent::Info(notice));
                }
                if let Some(why) = outcome.blocked {
                    return Err(format!(
                        "A {event:?} hook refused step {:?}: {why}. The plan is unchanged.",
                        step.step
                    ));
                }
            }
        }
        Ok(())
    }
}

impl Tool for UpdatePlan {
    fn name(&self) -> &str {
        NAME
    }

    fn schema(&self) -> Value {
        let step = json!({
            "type": "object",
            "properties": {
                "step": { "type": "string", "description": "Unique step name; use its exact existing name for changes." },
                "status": { "type": "string", "enum": ["pending", "in_progress", "completed", "skipped"] },
                "reason": { "type": "string", "description": "Required when completing a goal step: observed result or retrievable check when applicable, an auditable claim not automatic truth. Required when skipped: why the work is no longer necessary." }
            },
            "required": ["step", "status"],
            "additionalProperties": false
        });
        json!({
            "type": "function",
            "name": NAME,
            "description": "Update live progress on the current goal, or a standalone plan for \
        analysis (never creates a goal). Use `changes` to update existing steps by name and \
        `append` to add discovered work; neither resends the whole list. Alternatively `plan` \
        replaces the list. Keep completed work and existing steps on a goal; mark unnecessary \
        steps `skipped` with a reason instead of dropping them. Up to 500 steps, one in_progress. \
        Adapt affected steps when goal requirements change. Completing the plan does not \
        complete the goal or replace verification. With no edits, read steps using offset \
        (zero-based) and limit (default 20, maximum 50). Empty plan clears standalone lists only. \
        It can run in the same step as the next action; calls in one step run in order.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "explanation": { "type": "string" },
                    "plan": { "type": "array", "items": step },
                    "changes": { "type": "array", "items": step },
                    "append": { "type": "array", "items": step },
                    "offset": { "type": "integer", "minimum": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                },
                "additionalProperties": false
            }
        })
    }

    fn needs_approval(&self) -> bool {
        false
    }

    fn describe(&self, args: &Value) -> Result<String, String> {
        if args.get("plan").is_some() {
            return Ok(Plan::parse(args)?.map_or("plan cleared".to_string(), |p| p.line()));
        }
        Ok(if editing(args) {
            "plan updated"
        } else {
            "read plan"
        }
        .to_string())
    }

    fn execute<'a>(&'a self, args: &'a Value) -> BoxFuture<'a, (String, bool)> {
        Box::pin(async move {
            if !editing(args) {
                let Some(plan) = self.plan.get() else {
                    return ("There is no plan.".to_string(), true);
                };
                let offset = match args.get("offset") {
                    None => 0,
                    Some(value) => match value.as_u64().and_then(|n| usize::try_from(n).ok()) {
                        Some(n) => n,
                        None => {
                            return ("offset must be a nonnegative integer.".to_string(), false);
                        }
                    },
                };
                let limit = match args.get("limit") {
                    None => 20,
                    Some(value) => match value.as_u64() {
                        Some(n @ 1..=50) => n as usize,
                        _ => return ("limit must be 1..50.".to_string(), false),
                    },
                };
                let text = plan
                    .steps
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(limit)
                    .map(|(i, s)| format!("{}: {}", i + 1, s.text()))
                    .collect::<Vec<_>>()
                    .join("\n");
                return (format!("{}\n{text}", plan.line()), true);
            }
            if let Some(policy) = &self.policy
                && let Err(why) = self.task_hooks(policy, args).await
            {
                return (why, false);
            }
            let plan = match self.plan.request(args).await {
                Ok(plan) => plan,
                Err(e) => return (e, false),
            };
            let _ = self.tx.send(AgentEvent::Plan(plan));
            ("Plan updated".to_string(), true)
        })
    }
}

fn editing(args: &Value) -> bool {
    ["plan", "changes", "append"]
        .iter()
        .any(|key| args.get(key).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn execute(tool: &UpdatePlan, args: &Value) -> (String, bool) {
        let run = tool.execute(args);
        if !editing(args) {
            return run.await;
        }
        let mut requests = tool.plan.listen();
        let accept = async {
            let request = requests.receive().await.unwrap();
            let result = tool.plan.update(&request.args);
            let _ = request.reply.send(result);
        };
        tokio::join!(run, accept).0
    }

    #[tokio::test]
    async fn incremental_updates_and_paged_reads_keep_the_full_list() {
        let shared = Shared::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let tool = UpdatePlan {
            plan: shared.clone(),
            tx,
            policy: None,
        };
        assert!(execute(&tool, &json!({"append": [
            {"step": "inspect", "status": "in_progress"}, {"step": "verify", "status": "pending"}
        ]})).await.1);
        assert!(execute(&tool, &json!({"changes": [
            {"step": "inspect", "status": "completed"}, {"step": "verify", "status": "in_progress"}
        ]})).await.1);
        let before = shared.get();
        let (out, ok) = tool.execute(&json!({"offset": 1, "limit": 1})).await;
        assert!(
            ok && out.contains("2: [>] verify") && !out.contains("[x] inspect"),
            "{out}"
        );
        assert_eq!(shared.get(), before);
        assert!(!tool.execute(&json!({"limit": 51})).await.1);
        assert!(!tool.execute(&json!({"offset": -1})).await.1);
    }

    #[tokio::test]
    async fn a_call_replaces_the_plan_and_says_so_and_a_bad_one_changes_nothing() {
        let shared = Shared::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let tool = UpdatePlan {
            plan: shared.clone(),
            tx,
            policy: None,
        };
        assert!(!tool.needs_approval());
        let args = json!({"plan": [
            {"step": "a", "status": "completed"},
            {"step": "b", "status": "in_progress"}
        ]});
        assert_eq!(tool.describe(&args).unwrap(), "plan 1/2 done: b");
        assert!(execute(&tool, &args).await.1);
        let set = shared.get().unwrap();
        assert_eq!(set.steps.len(), 2);
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Plan(Some(p))) if p == set));
        assert!(
            !execute(
                &tool,
                &json!({"plan": [
                    {"step": "a", "status": "in_progress"},
                    {"step": "b", "status": "in_progress"}
                ]})
            )
            .await
            .1
        );
        assert_eq!(shared.get(), Some(set));
        assert!(rx.try_recv().is_err());
        assert!(execute(&tool, &json!({"plan": []})).await.1);
        assert!(shared.get().is_none());
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Plan(None))));
    }

    #[tokio::test]
    async fn task_hooks_hear_new_and_completed_steps_and_can_refuse_them() {
        let dir = crate::tools::temp_dir();
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".config/bhai")).unwrap();
        let log = dir.join("log");
        let created = format!(
            "i=$(cat); printf '%s\\n' \"$i\" >> {log:?}; case \"$i\" in *deploy*) echo needs a ticket >&2; exit 2;; esac"
        );
        let completed = format!("cat >> {log:?}; echo >> {log:?}");
        let hooks = json!({"hooks": {
            "TaskCreated": [{"hooks": [{"type": "command", "command": created}]}],
            "TaskCompleted": [{"hooks": [{"type": "command", "command": completed}]}],
        }});
        std::fs::write(
            home.join(".config/bhai/hooks.json"),
            serde_json::to_vec(&hooks).unwrap(),
        )
        .unwrap();
        let policy = Policy::new(
            crate::permissions::Mode::Ask,
            Default::default(),
            Some(home),
            dir.clone(),
        );
        let shared = Shared::default();
        let tool = UpdatePlan {
            plan: shared.clone(),
            tx: mpsc::unbounded_channel().0,
            policy: Some(Arc::new(policy)),
        };
        let append = json!({"append": [{"step": "inspect", "status": "in_progress"}]});
        assert!(execute(&tool, &append).await.1);
        // Refused before the plan writer is asked, so nothing is there to accept it.
        let (why, ok) = tool
            .execute(&json!({"append": [{"step": "deploy", "status": "pending"}]}))
            .await;
        assert!(!ok && why.contains("needs a ticket"), "{why}");
        assert_eq!(shared.get().unwrap().steps.len(), 1);
        let done = json!({"changes": [{"step": "inspect", "status": "completed"}]});
        assert!(execute(&tool, &done).await.1);
        // Done already, so a second edit leaves the step as it is and fires nothing.
        assert!(execute(&tool, &done).await.1);
        let fired: Vec<Value> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let seen: Vec<(&str, &str)> = fired
            .iter()
            .map(|input| {
                (
                    input["hook_event_name"].as_str().unwrap(),
                    input["task_subject"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("TaskCreated", "inspect"),
                ("TaskCreated", "deploy"),
                ("TaskCompleted", "inspect"),
            ]
        );
        assert_eq!(fired[2]["task_id"], "inspect");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
