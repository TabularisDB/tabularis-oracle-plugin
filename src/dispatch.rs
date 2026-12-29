//! A bounded worker pool. Only the first pending request for a given tab
//! or background connection can run, even when other workers are free.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use oracle_plugin::handlers::{
    opt_str,
    query::{self, Execution},
};
use oracle_plugin::models::{inner_params, ConnectionParams};
use oracle_plugin::{client, rpc};
use serde_json::Value;

const MAX_PENDING: usize = 256;
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, PartialEq, Eq, Hash)]
enum Lane {
    Tab(String),
    Connection(Arc<ConnectionParams>),
}

struct Job {
    lane: Lane,
    request: Value,
    timeout: Option<Duration>,
}

struct Running {
    id: Value,
    execution: Arc<Execution>,
    deadline: Option<Instant>,
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<Job>,
    running: HashMap<Lane, Running>,
    closed: bool,
}

#[derive(Default)]
pub struct Dispatcher {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Dispatcher {
    pub fn submit(&self, request: Value) -> Result<(), Value> {
        let params = &request["params"];
        let method = request["method"].as_str().unwrap_or_default();
        let runs_sql = matches!(method, "execute_query" | "execute_query_batch");
        let session = match method {
            "execute_query"
            | "execute_query_batch"
            | "get_session_state"
            | "commit_session"
            | "rollback_session"
            | "release_session" => opt_str(params, "session_id"),
            _ => None,
        };
        let lane = match session {
            Some(id) => Lane::Tab(id),
            None => Lane::Connection(Arc::new(ConnectionParams::from_value(inner_params(params)))),
        };
        let timeout = if runs_sql {
            query::timeout(params).map_err(|error| {
                rpc::error_response(request["id"].clone(), error.code, &error.message)
            })?
        } else {
            None
        };
        let mut queue = self.queue.lock().unwrap();
        let id = &request["id"];
        if queue.closed || queue.pending.len() >= MAX_PENDING {
            return Err(rpc::error_response(
                id.clone(),
                -32603,
                "Oracle request queue is full",
            ));
        }
        if !id.is_null()
            && (queue.pending.iter().any(|job| job.request["id"] == *id)
                || queue.running.values().any(|job| job.id == *id))
        {
            return Err(rpc::error_response(
                id.clone(),
                -32600,
                "Duplicate request ID",
            ));
        }
        queue.pending.push_back(Job {
            lane,
            request,
            timeout,
        });
        self.changed.notify_all();
        Ok(())
    }

    pub fn cancel(&self, id: &Value) -> Option<Value> {
        if id.is_null() {
            return None;
        }
        let mut queue = self.queue.lock().unwrap();
        if let Some(index) = queue.pending.iter().position(|job| {
            job.request["id"] == *id
                && matches!(
                    job.request["method"].as_str(),
                    Some("execute_query" | "execute_query_batch")
                )
        }) {
            queue.pending.remove(index);
            return Some(rpc::error_response(
                id.clone(),
                -32603,
                "Query cancelled before execution",
            ));
        }
        let running = queue
            .running
            .values()
            .find(|job| job.id == *id)
            .map(|job| job.execution.clone());
        drop(queue);
        if let Some(execution) = running {
            execution.cancel("Query cancelled");
        }
        None
    }

    pub fn work(&self, respond: impl Fn(Value) -> bool) {
        loop {
            let (job, execution) = {
                let mut queue = self.queue.lock().unwrap();
                loop {
                    if queue.closed {
                        return;
                    }
                    if let Some(index) = queue
                        .pending
                        .iter()
                        .position(|job| !queue.running.contains_key(&job.lane))
                    {
                        let job = queue.pending.remove(index).unwrap();
                        let execution = Arc::new(Execution::new(job.timeout));
                        let running = Running {
                            id: job.request["id"].clone(),
                            execution: execution.clone(),
                            deadline: execution.deadline(),
                        };
                        queue.running.insert(job.lane.clone(), running);
                        self.changed.notify_all();
                        break (job, execution);
                    }
                    queue = self.changed.wait(queue).unwrap();
                }
            };
            let response = rpc::handle_request(&job.request, &execution);
            let mut queue = self.queue.lock().unwrap();
            queue.running.remove(&job.lane);
            self.changed.notify_all();
            drop(queue);
            if !respond(response) {
                self.close();
                return;
            }
        }
    }

    // One timer for the entire pool. Recalculate the earliest deadline after
    // every wakeup, so a newly started short query can preempt a longer timer.
    pub fn monitor(&self) {
        let mut sweep = Instant::now() + SWEEP_INTERVAL;
        let mut queue = self.queue.lock().unwrap();
        while !queue.closed {
            let now = Instant::now();
            if now >= sweep {
                drop(queue);
                client::reap_idle();
                sweep = Instant::now() + SWEEP_INTERVAL;
                queue = self.queue.lock().unwrap();
                continue;
            }
            let mut wake = sweep;
            let mut expired = Vec::new();
            for running in queue.running.values_mut() {
                if running.deadline.is_some_and(|deadline| deadline <= now) {
                    // A batch may have started its next statement since the last wakeup.
                    running.deadline = running.execution.deadline();
                }
                if let Some(deadline) = running.deadline {
                    if deadline <= now {
                        running.deadline = None;
                        expired.push(running.execution.clone());
                    } else {
                        wake = wake.min(deadline);
                    }
                }
            }
            if !expired.is_empty() {
                drop(queue);
                for execution in expired {
                    execution.cancel("Query timed out");
                }
                queue = self.queue.lock().unwrap();
                continue;
            }
            queue = self
                .changed
                .wait_timeout(queue, wake.saturating_duration_since(Instant::now()))
                .unwrap()
                .0;
        }
    }

    pub fn close(&self) {
        let mut queue = self.queue.lock().unwrap();
        queue.closed = true;
        queue.pending.clear();
        self.changed.notify_all();
        let running = queue
            .running
            .values()
            .map(|job| job.execution.clone())
            .collect::<Vec<_>>();
        drop(queue);
        for execution in running {
            execution.cancel("Plugin shutting down");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_invalid_timeouts_before_dispatch() {
        let dispatcher = Dispatcher::default();
        for value in [json!(-1), json!(1.5), json!(u64::MAX)] {
            let error = dispatcher.submit(json!({
                "id": 1, "method": "execute_query", "params": {"params": {"query_timeout_secs": value}}
            })).unwrap_err();
            assert_eq!(error["error"]["code"], -32602);
        }
        for value in [Value::Null, json!(0)] {
            let params = json!({"params": {"query_timeout_secs": value}});
            assert_eq!(query::timeout(&params).unwrap(), None);
        }
    }

    #[test]
    fn queued_cancel_removes_only_the_target_and_keeps_release_order() {
        let dispatcher = Dispatcher::default();
        for (id, method) in [
            (1, "execute_query"),
            (2, "execute_query"),
            (3, "release_session"),
        ] {
            dispatcher
                .submit(json!({
                    "id": id, "method": method, "params": {"session_id": "tab"}
                }))
                .unwrap();
        }
        assert_eq!(dispatcher.cancel(&json!(2)).unwrap()["id"], 2);
        assert!(dispatcher.cancel(&json!(2)).is_none());
        let queue = dispatcher.queue.lock().unwrap();
        assert_eq!(queue.pending.len(), 2);
        assert_eq!(queue.pending[0].request["id"], 1);
        assert_eq!(queue.pending[1].request["id"], 3);
        assert!(queue.pending[0].lane == queue.pending[1].lane);
    }
}
