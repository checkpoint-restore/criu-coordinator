use criu_coordinator::constants::{
    ACTION_PRE_DUMP, ACTION_PRE_RESTORE, CONFIG_FILE, ENV_ACTION, ENV_IMAGE_DIR,
};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    process::Command,
    thread,
    time::Duration,
};
use tempfile::tempdir;

fn hook(images: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_criu-coordinator"));
    command
        .env(ENV_ACTION, ACTION_PRE_DUMP)
        .env(ENV_IMAGE_DIR, images);
    command
}

fn configure(images: &Path, port: u16) {
    fs::write(
        images.join(CONFIG_FILE),
        format!(r#"{{"id":"worker","port":"{port}"}}"#),
    )
    .unwrap();
}

#[test]
fn connection_refusal_fails_hook_and_cli() {
    let images = tempdir().unwrap();
    configure(images.path(), 0);
    assert!(!hook(images.path()).output().unwrap().status.success());
    let output = Command::new(env!("CARGO_BIN_EXE_criu-coordinator"))
        .args(["client", "--port", "0", "--id", "worker", "--deps", ""])
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[test]
fn unconfigured_restore_succeeds() {
    let images = tempdir().unwrap();
    assert!(hook(images.path())
        .env(ENV_ACTION, ACTION_PRE_RESTORE)
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn hook_requires_a_complete_ack() {
    for (reply, success) in [
        (&b"ACK"[..], true),
        (b"AC", false),
        (b"\xff", false),
        (b"", false),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let images = tempdir().unwrap();
        configure(images.path(), listener.local_addr().unwrap().port());
        let peer = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 512];
            assert!(stream.read(&mut request).unwrap() > 0);
            for byte in reply {
                stream.write_all(&[*byte]).unwrap();
                thread::sleep(Duration::from_millis(10));
            }
        });
        let output = hook(images.path()).output().unwrap();
        peer.join().unwrap();
        assert_eq!(output.status.success(), success, "reply {reply:?}");
    }
}

#[test]
fn silent_peer_cannot_hold_a_configured_hook() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let images = tempdir().unwrap();
    configure(images.path(), listener.local_addr().unwrap().port());
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // The client closes the connection at its deadline while the server is silent.
        let mut request = Vec::new();
        stream.read_to_end(&mut request).unwrap();
        assert!(!request.is_empty());
    });
    let output = hook(images.path())
        .env("CRIU_COORDINATOR_TIMEOUT", "1")
        .output()
        .unwrap();
    peer.join().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("timed out"));
}
