use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "tether-lifecycle-test-{label}-{}-{}",
            std::process::id(),
            Uuid::new_v4().as_simple()
        ));
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn id(&self) -> u32 {
        self.0.as_ref().expect("child present").id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.0.as_mut().expect("child present").try_wait()
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

fn spawn_holding_relay_stub(
    http_status_response: Option<&'static str>,
) -> (u16, Arc<AtomicUsize>, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener
        .set_nonblocking(true)
        .expect("set nonblocking listener");
    let port = listener.local_addr().expect("local addr").port();
    let connections = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let connections_bg = Arc::clone(&connections);
    let stop_bg = Arc::clone(&stop);

    thread::spawn(move || {
        let mut held_streams = Vec::new();
        while !stop_bg.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    connections_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut buf = [0_u8; 4096];
                    let _ = stream.read(&mut buf);
                    if let Some(response) = http_status_response {
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    } else {
                        // Hold the TCP socket open before WS upgrade response so the
                        // agent stays alive in connect_async_tls_with_config / loop.
                        held_streams.push(stream);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    });

    (port, connections, stop)
}

fn write_credential(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, "synthetic-test-device-credential-secret-0123456789").unwrap();
    path
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    pred()
}

fn relay_fixture_command(
    relay_url: &str,
    device_id: &str,
    credential: &Path,
    state: &Path,
    allowed: &Path,
) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tetherd"));
    command
        .args(["--relay-url", relay_url, "--relay-allow-insecure-localhost"])
        .args(["--device-id", device_id])
        .arg("--device-credential-file")
        .arg(credential)
        .arg("--state-dir")
        .arg(state)
        .arg("--allow")
        .arg(allowed)
        .stdin(Stdio::null());
    command
}

#[test]
fn relay_agent_starts_and_restarts_while_authenticated_browser_backends_are_unavailable() {
    let tmp = TempDir::new("browser-dependency");
    let state_dir = tmp.path().join("state");
    let allow_dir = tmp.path().join("allowed");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&allow_dir).unwrap();
    let cred = write_credential(tmp.path(), "device.cred");
    let token = tmp.path().join("browser.token");
    std::fs::write(&token, "synthetic-bridge-token").unwrap();

    let browser = TcpListener::bind("127.0.0.1:0").unwrap();
    browser.set_nonblocking(true).unwrap();
    let address = browser.local_addr().unwrap().to_string();
    let stop_browser = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop_browser);
    let unavailable_handshakes = Arc::new(AtomicUsize::new(0));
    let handshakes_worker = Arc::clone(&unavailable_handshakes);
    let bridge = thread::spawn(move || {
        use std::io::BufRead;
        while !stop_worker.load(Ordering::SeqCst) {
            match browser.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let mut line = String::new();
                    if std::io::BufReader::new(&mut stream)
                        .read_line(&mut line)
                        .is_err()
                    {
                        continue;
                    }
                    let Ok(request) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    assert_eq!(request["token"], "synthetic-bridge-token");
                    if request["type"] == "handshake" {
                        handshakes_worker.fetch_add(1, Ordering::SeqCst);
                    } else {
                        assert_eq!(request["capability"], "browser.status");
                    }
                    let reply = json!({
                        "request_id": request["request_id"],
                        "status": "error",
                        "error": {"code": "capability_unavailable", "message": "authenticated browser backends unavailable"}
                    });
                    let _ = writeln!(stream, "{reply}");
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("bridge accept failed: {error}"),
            }
        }
    });
    let (port, connections, stop_relay) = spawn_holding_relay_stub(None);
    let url = format!("ws://127.0.0.1:{port}/device");

    // Real binary startup, then crash/restart against the same state and
    // unchanged credentials, while the authenticated browser router refuses
    // readiness. No substitute browser provider or authorization bypass.
    for _ in 0..2 {
        let initial = connections.load(Ordering::SeqCst);
        let mut child = ChildGuard::new(
            relay_fixture_command(&url, "fixture-device", &cred, &state_dir, &allow_dir)
                .args(["--browser-bridge", &address])
                .arg("--browser-bridge-token-file")
                .arg(&token)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        assert!(
            wait_until(Duration::from_secs(8), || connections
                .load(Ordering::SeqCst)
                > initial),
            "browser readiness failure must not prevent relay connection"
        );
        assert!(child.try_wait().unwrap().is_none());
        child.kill_and_wait();
    }
    assert_eq!(unavailable_handshakes.load(Ordering::SeqCst), 2);
    stop_relay.store(true, Ordering::SeqCst);
    stop_browser.store(true, Ordering::SeqCst);
    bridge.join().unwrap();
}

#[test]
fn duplicate_relay_agent_on_same_state_dir_fails_fast_with_lock_exit_code() {
    let tmp = TempDir::new("same-state");
    let state_dir = tmp.path().join("state");
    let allow_dir = tmp.path().join("allowed");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&allow_dir).unwrap();
    let cred = write_credential(tmp.path(), "device.cred");

    let (port, connections, stop) = spawn_holding_relay_stub(None);
    let relay_url = format!("ws://127.0.0.1:{port}/device");

    let first_child =
        relay_fixture_command(&relay_url, "fixture-device", &cred, &state_dir, &allow_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn first tetherd");
    let mut first = ChildGuard::new(first_child);

    assert!(
        wait_until(Duration::from_secs(5), || connections
            .load(Ordering::SeqCst)
            >= 1),
        "first agent must attempt relay connection"
    );

    let meta_path = state_dir.join("tetherd.instance.json");
    assert!(
        wait_until(Duration::from_secs(3), || meta_path.exists()),
        "first agent must write instance metadata"
    );
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["pid"].as_u64(), Some(u64::from(first.id())));
    assert_eq!(meta["device_id"].as_str(), Some("fixture-device"));

    let initial_connections = connections.load(Ordering::SeqCst);

    let second = relay_fixture_command(&relay_url, "fixture-device", &cred, &state_dir, &allow_dir)
        .output()
        .expect("run second tetherd");

    assert_eq!(
        second.status.code(),
        Some(3),
        "competing instance must exit with lock code 3, stderr={}",
        String::from_utf8_lossy(&second.stderr)
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("TETHERPLANE_INSTANCE_LOCKED"),
        "expected structured lock error, got: {stderr}"
    );
    assert_eq!(
        connections.load(Ordering::SeqCst),
        initial_connections,
        "blocked second instance must fail BEFORE opening a relay connection"
    );
    assert!(
        first.try_wait().unwrap().is_none(),
        "first agent must remain running undisturbed"
    );

    // Crash recovery: killing the first agent must release the OS lock automatically.
    first.kill_and_wait();

    let third_child =
        relay_fixture_command(&relay_url, "fixture-device", &cred, &state_dir, &allow_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn replacement tetherd after crash");
    let mut third = ChildGuard::new(third_child);

    assert!(
        wait_until(Duration::from_secs(5), || {
            connections.load(Ordering::SeqCst) > initial_connections
        }),
        "replacement agent must acquire lock and connect after crash of previous holder"
    );
    assert!(third.try_wait().unwrap().is_none());

    third.kill_and_wait();
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn instance_lock_flag_prevents_competing_device_instances_across_distinct_state_dirs() {
    let tmp = TempDir::new("cross-state");
    let state_1 = tmp.path().join("state1");
    let state_2 = tmp.path().join("state2");
    let allow_dir = tmp.path().join("allowed");
    let shared_lock = tmp.path().join("device-leno.lock");
    std::fs::create_dir_all(&state_1).unwrap();
    std::fs::create_dir_all(&state_2).unwrap();
    std::fs::create_dir_all(&allow_dir).unwrap();
    let cred = write_credential(tmp.path(), "device.cred");

    let (port, connections, stop) = spawn_holding_relay_stub(None);
    let relay_url = format!("ws://127.0.0.1:{port}/device");

    let first_child = Command::new(env!("CARGO_BIN_EXE_tetherd"))
        .args([
            "--relay-url",
            &relay_url,
            "--relay-allow-insecure-localhost",
            "--device-id",
            "Leno",
            "--device-credential-file",
            cred.to_str().unwrap(),
            "--state-dir",
            state_1.to_str().unwrap(),
            "--allow",
            allow_dir.to_str().unwrap(),
            "--instance-lock",
            shared_lock.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn first tetherd");
    let mut first = ChildGuard::new(first_child);

    assert!(wait_until(Duration::from_secs(5), || {
        connections.load(Ordering::SeqCst) >= 1
    }));
    let initial_connections = connections.load(Ordering::SeqCst);

    let second = Command::new(env!("CARGO_BIN_EXE_tetherd"))
        .args([
            "--relay-url",
            &relay_url,
            "--relay-allow-insecure-localhost",
            "--device-id",
            "Leno",
            "--device-credential-file",
            cred.to_str().unwrap(),
            "--state-dir",
            state_2.to_str().unwrap(),
            "--allow",
            allow_dir.to_str().unwrap(),
            "--instance-lock",
            shared_lock.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run competing tetherd with shared instance lock");

    assert_eq!(second.status.code(), Some(3));
    assert_eq!(connections.load(Ordering::SeqCst), initial_connections);

    first.kill_and_wait();
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn validate_config_and_validate_arguments_file_verify_without_locking_or_connecting() {
    let tmp = TempDir::new("validate");
    let state_dir = tmp.path().join("state");
    let allow_dir = tmp.path().join("allowed");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&allow_dir).unwrap();
    let cred = write_credential(tmp.path(), "device.cred");

    let (port, connections, stop) = spawn_holding_relay_stub(None);
    let relay_url = format!("ws://127.0.0.1:{port}/device");

    // Start a live agent holding the state_dir lock.
    let live_child = Command::new(env!("CARGO_BIN_EXE_tetherd"))
        .args([
            "--relay-url",
            &relay_url,
            "--relay-allow-insecure-localhost",
            "--device-id",
            "Leno",
            "--device-credential-file",
            cred.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--allow",
            allow_dir.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut live = ChildGuard::new(live_child);

    assert!(wait_until(Duration::from_secs(5), || {
        connections.load(Ordering::SeqCst) >= 1
    }));
    let initial_connections = connections.load(Ordering::SeqCst);

    let args_file = tmp.path().join("agent-args.json");
    std::fs::write(
        &args_file,
        serde_json::to_vec_pretty(&json!([
            "--relay-url",
            &relay_url,
            "--relay-allow-insecure-localhost",
            "--device-id",
            "Leno",
            "--device-credential-file",
            cred.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--allow",
            allow_dir.to_str().unwrap(),
        ]))
        .unwrap(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_tetherd"))
        .args(["--validate-arguments-file", args_file.to_str().unwrap()])
        .output()
        .expect("run validate-arguments-file");
    assert_eq!(
        output.status.code(),
        Some(0),
        "validate-arguments-file must pass even while live agent holds lock, stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let summary: Value = serde_json::from_str(stdout.trim()).expect("JSON summary");
    assert_eq!(summary["valid"], true);
    assert_eq!(summary["mode"], "relay");
    assert_eq!(summary["device_id"], "Leno");
    assert!(!stdout.contains("synthetic-test-device-credential-secret"));
    assert_eq!(
        connections.load(Ordering::SeqCst),
        initial_connections,
        "validation must not open any relay connection"
    );

    // Corrupt credential must fail validation cleanly.
    let short_cred = tmp.path().join("short.cred");
    std::fs::write(&short_cred, "too-short").unwrap();
    let bad_output = Command::new(env!("CARGO_BIN_EXE_tetherd"))
        .args([
            "--validate-config",
            "--relay-url",
            &relay_url,
            "--relay-allow-insecure-localhost",
            "--device-id",
            "Leno",
            "--device-credential-file",
            short_cred.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_ne!(bad_output.status.code(), Some(0));

    live.kill_and_wait();
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn unauthorized_401_relay_response_exits_with_auth_fatal_exit_code_4() {
    let tmp = TempDir::new("auth-fatal");
    let state_dir = tmp.path().join("state");
    let allow_dir = tmp.path().join("allowed");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&allow_dir).unwrap();
    let cred = write_credential(tmp.path(), "device.cred");

    let (port, _connections, stop) = spawn_holding_relay_stub(Some(
        "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    ));
    let relay_url = format!("ws://127.0.0.1:{port}/device");

    let output = Command::new(env!("CARGO_BIN_EXE_tetherd"))
        .args([
            "--relay-url",
            &relay_url,
            "--relay-allow-insecure-localhost",
            "--device-id",
            "Leno",
            "--device-credential-file",
            cred.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--allow",
            allow_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run tetherd against 401 stub");

    stop.store(true, Ordering::SeqCst);
    assert_eq!(
        output.status.code(),
        Some(4),
        "HTTP 401 auth rejection must exit with fatal auth code 4, stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
}
