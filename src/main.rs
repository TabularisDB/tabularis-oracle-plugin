//! JSON-RPC over stdio. Keep the reader available for cancellation and
//! debugger control while ordinary requests run on the bounded worker pool.

// GUI subsystem on Windows: the host spawns us with piped stdio (which still
// works), and without this a console window pops up next to the app.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod dispatch;

use dispatch::Dispatcher;
use oracle_plugin::{debugger, rpc};
use serde_json::Value;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const WORKERS: usize = 4;
static OUTPUT_FAILED: AtomicBool = AtomicBool::new(false);

fn write_response(out: &Arc<Mutex<io::Stdout>>, response: Value) -> bool {
    let success = {
        let mut out = out.lock().unwrap();
        writeln!(out, "{response}")
            .and_then(|_| out.flush())
            .is_ok()
    };
    if !success {
        OUTPUT_FAILED.store(true, Ordering::Release);
        debugger::shutdown();
    }
    success
}

fn main() {
    let stdin = io::stdin();
    let out = Arc::new(Mutex::new(io::stdout()));
    let dispatcher = Arc::new(Dispatcher::default());
    let workers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let dispatcher = dispatcher.clone();
            let out = out.clone();
            std::thread::spawn(move || dispatcher.work(|response| write_response(&out, response)))
        })
        .collect();
    let monitor = {
        let dispatcher = dispatcher.clone();
        std::thread::spawn(move || dispatcher.monitor())
    };

    for line in stdin.lock().lines() {
        if OUTPUT_FAILED.load(Ordering::Acquire) {
            break;
        }
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let request = match serde_json::from_str::<Value>(trimmed) {
            Ok(request) => request,
            Err(error) => {
                if !write_response(
                    &out,
                    rpc::error_response(Value::Null, -32700, &format!("parse error: {error}")),
                ) {
                    break;
                }
                continue;
            }
        };
        let method = request["method"].as_str();
        // Host timeout/abort sends a JSON-RPC notification `cancel` (no top-level
        // id). `$/cancelRequest` is accepted as an alias. Do not reply.
        if matches!(method, Some("cancel") | Some("$/cancelRequest")) {
            let id = &request["params"]["id"];
            debugger::cancel_request(id);
            if let Some(response) = dispatcher.cancel(id) {
                if !write_response(&out, response) {
                    break;
                }
            }
        } else if method == Some("initialize") {
            if !write_response(&out, rpc::handle_request(&request, &Default::default())) {
                break;
            }
        } else if method == Some("routine_debug") {
            let id = request["id"].clone();
            match debugger::begin_request(&id, &request["params"]) {
                Ok(ticket) => {
                    let out = out.clone();
                    std::thread::spawn(move || {
                        let _ticket = ticket;
                        write_response(&out, rpc::handle_request(&request, &Default::default()));
                    });
                }
                Err(error) => {
                    if !write_response(&out, rpc::error_response(id, error.code, &error.message)) {
                        break;
                    }
                }
            }
        } else if let Err(response) = dispatcher.submit(request) {
            if !write_response(&out, response) {
                break;
            }
        }
    }
    dispatcher.close();
    debugger::shutdown();
    for worker in workers {
        let _ = worker.join();
    }
    let _ = monitor.join();
}
