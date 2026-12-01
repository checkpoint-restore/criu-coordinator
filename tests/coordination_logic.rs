use std::{
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
    sync::{Arc, Barrier},
};

use criu_coordinator::constants::*;
mod common;
use common::*;


#[derive(Clone, Copy)]
struct Step {
    id:     &'static str,
    deps:   &'static str,
    action: &'static str,
    expect: &'static str, // Expected keyword in server output
}

// Represents a scenario with a name and the sequence of client requests steps to execute.
struct Scenario {
    name:  &'static str,
    stages: Vec<Vec<Step>>,
}

fn client_command(step: Step, port: u16) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_criu-coordinator"));
    command.env_remove(ENV_ATTEMPT_ID)
        .args([
            "client",
            "--id", step.id,
            "--deps", step.deps,
            "--action", step.action,
            "--images-dir", ".",
            "--port", &port.to_string(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn assert_step(child: Child, step: Step, scenario: &str) {
    let out = child.wait_with_output().expect("wait client");
    let combined = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.success(), step.expect == MESSAGE_ACK, "{scenario}: {combined}");
    assert!(
        combined.contains(step.expect),
        "Scenario '{scenario}': step {{id: {}, action: {}}} expected '{}' but output was:\n{}",
        step.id,
        step.action,
        step.expect,
        combined
    );
}


fn run_test(s: Scenario) {
    println!("\n================  {}  =================\n", s.name);

    let port = pick_port();
    let addr = format!("127.0.0.1:{port}");
    let mut server = spawn_server(port);
    assert!(server_ready(&addr, 20), "server failed to start");

    thread::scope(|scope| {
        for (i, stage) in s.stages.iter().enumerate() {
            if stage.is_empty() {
                continue;
            }

            println!("\n--- Running Stage {}: Action '{}' ---\n", i + 1, stage[0].action);
            let num_clients = stage.len();
            let barrier = Arc::new(Barrier::new(num_clients));
            let mut handles = vec![];


            for step in stage {
                let barrier = Arc::clone(&barrier);
                let scenario_name = s.name;
                handles.push(scope.spawn(move || {
                    barrier.wait(); // Synchronize start of all clients for this action
                    let child = client_command(*step, port).spawn().expect("spawn client");
                    assert_step(child, *step, scenario_name);
                }));
            }

            for h in handles {
                h.join().expect("client thread join failed");
            }

            // Give the server a moment to process before the next action
            thread::sleep(Duration::from_millis(100));
        }
    });

    let _ = server.kill();
    let _ = server.wait();
    thread::sleep(Duration::from_millis(100));
}

#[test]
fn dump_single_client() {
    run_test(Scenario {
        name: "Checkpoint single client",
        stages: vec![
            vec![Step { id: "A", deps: "", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK }],
            vec![Step { id: "A", deps: "", action: ACTION_POST_DUMP, expect: MESSAGE_ACK }],
        ],
    });
}

#[test]
fn restore_single_client() {
    run_test(Scenario {
        name: "Restore single client",
        stages: vec![
            vec![Step { id: "A", deps: "", action: ACTION_PRE_RESTORE,  expect: MESSAGE_ACK }],
        ],
    });
}


#[test]
fn dump_single_client_with_nonexistent_dep() {
    run_test(Scenario {
        name: "Checkpoint single client with nonexistent dep",
        stages: vec![
            vec![Step { id: "A", deps: "B", action: ACTION_PRE_DUMP,  expect: MESSAGE_TIMEOUT }],
        ],
    });
}

#[test]
fn restore_single_client_with_nonexistent_dep() {
    run_test(Scenario {
        name: "Restore single client with nonexistent dep",
        stages: vec![
            vec![Step { id: "A", deps: "B", action: ACTION_PRE_RESTORE,  expect: MESSAGE_TIMEOUT }],
        ],
    });
}

#[test]
fn dump_two_interdependent_clients() {
    run_test(Scenario {
        name: "Checkpoint two interdependent clients",
        stages: vec![
            vec![
                Step { id: "A", deps: "B", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK },
                Step { id: "B", deps: "A", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK },
            ],
            vec![
                Step { id: "A", deps: "B", action: ACTION_POST_DUMP, expect: MESSAGE_ACK },
                Step { id: "B", deps: "A", action: ACTION_POST_DUMP, expect: MESSAGE_ACK },
            ],
        ],
    });
}

#[test]
fn restore_two_interdependent_clients() {
    run_test(Scenario {
        name: "Restore two interdependent clients",
        stages: vec![
            vec![
                Step { id: "A", deps: "B", action: ACTION_PRE_RESTORE, expect: MESSAGE_ACK },
                Step { id: "B", deps: "A", action: ACTION_PRE_RESTORE, expect: MESSAGE_ACK },
            ],
        ],
    });
}


#[test]
fn dump_three_interdependent_clients() {
    run_test(Scenario {
        name: "Checkpoint three interdependent clients",
        stages: vec![
            vec![
                Step { id: "A", deps: "B:C", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK },
                Step { id: "B", deps: "A:C", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK },
                Step { id: "C", deps: "A:B", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK },
            ],
            vec![
                Step { id: "A", deps: "B:C", action: ACTION_POST_DUMP, expect: MESSAGE_ACK },
                Step { id: "B", deps: "A:C", action: ACTION_POST_DUMP, expect: MESSAGE_ACK },
                Step { id: "C", deps: "A:B", action: ACTION_POST_DUMP, expect: MESSAGE_ACK },
            ],
        ],
    });
}

#[test]
fn restore_three_interdependent_clients() {
    run_test(Scenario {
        name: "Restore three interdependent clients",
        stages: vec![
            vec![
                Step { id: "A", deps: "B:C", action: ACTION_PRE_RESTORE, expect: MESSAGE_ACK },
                Step { id: "B", deps: "A:C", action: ACTION_PRE_RESTORE, expect: MESSAGE_ACK },
                Step { id: "C", deps: "A:B", action: ACTION_PRE_RESTORE, expect: MESSAGE_ACK },
            ],
        ],
    });
}

#[test]
fn dump_and_restore_three_interdependent_clients() {
    run_test(Scenario {
        name: "Checkpoint and restore three interdependent clients",
        stages: vec![
            vec![
                Step { id: "A", deps: "B:C", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK },
                Step { id: "B", deps: "A:C", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK },
                Step { id: "C", deps: "A:B", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK },
            ],
            vec![
                Step { id: "A", deps: "B:C", action: ACTION_POST_DUMP, expect: MESSAGE_ACK },
                Step { id: "B", deps: "A:C", action: ACTION_POST_DUMP, expect: MESSAGE_ACK },
                Step { id: "C", deps: "A:B", action: ACTION_POST_DUMP, expect: MESSAGE_ACK },
            ],
            vec![
                Step { id: "A", deps: "B:C", action: ACTION_PRE_RESTORE, expect: MESSAGE_ACK },
                Step { id: "B", deps: "A:C", action: ACTION_PRE_RESTORE, expect: MESSAGE_ACK },
                Step { id: "C", deps: "A:B", action: ACTION_PRE_RESTORE, expect: MESSAGE_ACK },
            ],
        ],
    });
}

#[test]
fn dump_and_restore_client_server_with_network_hooks() {
    run_test(Scenario {
        name: "Checkpoint and restore a client-server with network hooks",
        stages: vec![
            // Checkpointing phase
            vec![
                Step { id: "B", deps: "", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK },
                Step { id: "A", deps: "B", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK },
            ],
            vec![
                Step { id: "B", deps: "", action: ACTION_NETWORK_LOCK, expect: MESSAGE_ACK },
                Step { id: "A", deps: "B", action: ACTION_NETWORK_LOCK, expect: MESSAGE_ACK },
            ],
            vec![
                Step { id: "B", deps: "", action: ACTION_POST_DUMP, expect: MESSAGE_ACK },
                Step { id: "A", deps: "B", action: ACTION_POST_DUMP, expect: MESSAGE_ACK },
            ],

            // Restore phase
            vec![
                Step { id: "B", deps: "", action: ACTION_PRE_RESTORE, expect: MESSAGE_ACK },
                Step { id: "A", deps: "B", action: ACTION_PRE_RESTORE, expect: MESSAGE_ACK },
            ],
            vec![
                Step { id: "B", deps: "", action: ACTION_POST_RESTORE, expect: MESSAGE_ACK },
                Step { id: "A", deps: "B", action: ACTION_POST_RESTORE, expect: MESSAGE_ACK },
            ],
            vec![
                Step { id: "B", deps: "", action: ACTION_NETWORK_UNLOCK, expect: MESSAGE_ACK },
                Step { id: "A", deps: "B", action: ACTION_NETWORK_UNLOCK, expect: MESSAGE_ACK },
            ],
            vec![
                Step { id: "B", deps: "", action: ACTION_POST_RESUME, expect: MESSAGE_ACK },
                Step { id: "A", deps: "B", action: ACTION_POST_RESUME, expect: MESSAGE_ACK },
            ],
        ],
    });
}

#[test]
fn one_follower_cannot_release_two_groups() {
    let port = pick_port();
    let mut server = spawn_server(port);
    assert!(server_ready(&format!("127.0.0.1:{port}"), 20));

    let leader = Step { id: "leader", deps: "follower", action: ACTION_PRE_DUMP, expect: MESSAGE_ACK };
    let follower = Step { id: "follower", deps: "leader", ..leader };
    let start = |step, attempt| client_command(step, port)
        .env(ENV_ATTEMPT_ID, attempt).spawn().unwrap();

    let a = start(leader, "A");
    let b = start(leader, "B");
    let peer = start(follower, "B");
    let results = [a, b, peer].map(|client| client.wait_with_output().unwrap());
    server.kill().unwrap();
    server.wait().unwrap();

    for (result, expected) in results.iter().zip([MESSAGE_TIMEOUT, MESSAGE_ACK, MESSAGE_ACK]) {
        let log = String::from_utf8_lossy(&result.stdout);
        assert_eq!(result.status.success(), expected == MESSAGE_ACK, "{log}");
        assert!(log.contains(expected), "expected {}: {}", expected, log);
    }
}
