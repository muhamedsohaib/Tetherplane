//! Relay websocket client: independent connection monitoring with an
//! ordered, bounded execution queue (S1) over the established device
//! contracts (TLS verification with custom CA support, authenticated
//! device identity, `device_hello`, synchronized owner/operator policy
//! sync with acknowledgments, and capability telemetry).
//!
//! The socket read path only enqueues (bounded 16 / 4 MiB) and answers
//! Ping/Pong; execution runs in one spawned worker so a long invoke can
//! never delay liveness. The agent advertises `heartbeatVersion=1`
//! because it genuinely implements both halves of the negotiated
//! heartbeat: prompt nonce echo on relay Pings, and agent-driven Ping
//! monitoring with suspect/dead reconnect.

use std::collections::VecDeque;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::{ClientConfig, RootCertStore};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tether_core::{
    CapabilityError, ErrorCode, InvocationEnvelope, ResultEnvelope, ResultStatus,
    SynchronizedDevicePolicy, Timing, VerificationStatus,
};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Error as WebSocketError, Message};
use tokio_tungstenite::{Connector, connect_async_tls_with_config};
use url::Url;
use uuid::Uuid;

use crate::audit::EvidenceContext;
use crate::runtime::AgentRuntime;

const DEVICE_ID_HEADER: HeaderName = HeaderName::from_static("x-tetherplane-device-id");

// S1 heartbeat bounds (normative in docs/CONNECTION_STATE_MACHINE.md):
// one missed/unechoed Pong -> Suspect <= 15s, deadline expiry -> Reconnect.
const RELAY_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const RELAY_SUSPECT_TIMEOUT: Duration = Duration::from_secs(15);
const RELAY_DEAD_TIMEOUT: Duration = Duration::from_secs(20);
// Every socket send (hello/result/Ping/Pong/ack/telemetry) is bounded so
// a stalled socket can never block the heartbeat or the ordered work queue.
const RELAY_SEND_TIMEOUT: Duration = Duration::from_secs(5);
// Connecting -> Connected bound.
const RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
// Renew idle capability evidence well inside the relay's 30-second window.
const READINESS_REFRESH_INTERVAL: Duration = Duration::from_secs(10);
// Ordered work queue bounds: 16 queued invokes, 4 MiB queued bytes,
// 5 s maximum wait before dispatch. Overfull/expired work is rejected
// per-route (ResourceConflict) so ordered delivery is never silently dropped.
const RELAY_PENDING_LIMIT: usize = 16;
const RELAY_PENDING_BYTES: usize = 4 * 1024 * 1024;
const RELAY_PENDING_WAIT: Duration = Duration::from_secs(5);
/// Negotiated heartbeat version: advertised in `device_hello` because
/// this agent implements independent heartbeat behavior (prompt nonce
/// echo plus agent-driven liveness monitoring with reconnect).
const HEARTBEAT_VERSION: u32 = 1;
// Reconnect backoff bounds. Transport retries stay fast (worst sleep
// 5 s, so worst restore after heal is detection 20 s + sleep 5 s +
// handshake, inside the 30 s contract) while jitter breaks lockstep
// retry storms. Supersede retries are deliberately slow: another live
// agent holds this device id, so reconnecting quickly only flaps.
const RECONNECT_BACKOFF_CAP: Duration = Duration::from_secs(5);
const SUPERSEDE_BASE_DELAY: Duration = Duration::from_secs(15);
const SUPERSEDE_DELAY_CAP: Duration = Duration::from_secs(60);
// A connection that survives this long resets both backoff counters:
// the next failure starts fast again instead of inheriting history.
const HEALTHY_UPTIME_RESET: Duration = Duration::from_secs(30);

pub(crate) struct RelayConfig {
    pub url: String,
    pub device_id: String,
    pub credential: String,
    pub allow_insecure_localhost: bool,
    pub tls_connector: Option<Connector>,
    pub reconnect_delay: Duration,
    pub probe_interval: Duration,
}

pub(crate) enum RelayServeError {
    AuthFatal(String),
    Runtime(String),
}

impl RelayServeError {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::AuthFatal(message) | Self::Runtime(message) => message,
        }
    }

    pub(crate) fn is_auth_fatal(&self) -> bool {
        matches!(self, Self::AuthFatal(_))
    }
}

#[derive(Debug)]
enum RelayFailure {
    Fatal(String),
    AuthFatal(String),
    Retryable(String),
    /// Relay closed with 4000: another live agent holds this device
    /// id. Retry with a long delay; never exit (owned sessions stay
    /// valid) and never hammer (the other agent is serving).
    Superseded(String),
}

/// Large-variant spread is inherent (invoke envelopes dwarf policy
/// pushes) and harmless: values are transient per-message parses.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum RelayInbound {
    #[serde(rename = "invoke")]
    Invoke {
        #[serde(rename = "routeId")]
        route_id: String,
        invocation: InvocationEnvelope,
    },
    #[serde(rename = "policy_sync")]
    PolicySync { policy: SynchronizedDevicePolicy },
}

#[derive(Serialize)]
struct RelayResultOutbound<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(rename = "routeId")]
    route_id: &'a str,
    result: &'a ResultEnvelope,
}

/// Tracks round-trip liveness independently of work execution.
/// Only a response to the current outstanding challenge refreshes liveness.
/// A fresh nonce replaces the previous challenge on each interval; late,
/// duplicate, unsolicited and mismatched Pongs cannot extend the deadline.
struct RelayHeartbeat {
    last_pong: Instant,
    outstanding: Option<Uuid>,
    suspect_timeout: Duration,
    dead_timeout: Duration,
}

impl RelayHeartbeat {
    fn new(suspect_timeout: Duration, dead_timeout: Duration) -> Self {
        Self {
            last_pong: Instant::now(),
            outstanding: None,
            suspect_timeout,
            dead_timeout,
        }
    }

    fn next_ping(&mut self) -> Message {
        let challenge = Uuid::new_v4();
        self.outstanding = Some(challenge);
        Message::Ping(challenge.as_bytes().to_vec().into())
    }

    fn observe_pong(&mut self, payload: &[u8]) -> bool {
        if self
            .outstanding
            .is_some_and(|challenge| challenge.as_bytes().as_slice() == payload)
        {
            self.outstanding = None;
            self.last_pong = Instant::now();
            true
        } else {
            false
        }
    }

    fn is_suspect(&self) -> bool {
        self.last_pong.elapsed() >= self.suspect_timeout
    }

    fn is_dead(&self) -> bool {
        self.last_pong.elapsed() >= self.dead_timeout
    }
}

// Local post-update observation, deliberately separate from synchronized policy
// and from operation evidence. Only a successful policy ACK on this socket,
// followed by a matching Pong, may publish it. This is not a claim that the
// relay recorded the ACK or that a user workflow succeeded.
struct RelayReadiness {
    state_dir: std::path::PathBuf,
    path: std::path::PathBuf,
    device_id: String,
    generation: String,
    instance: crate::instance_lock::InstanceMetadata,
    acknowledged_revision: Option<u64>,
}

impl RelayReadiness {
    fn new(state_dir: Option<&Path>, device_id: &str, generation: &str) -> Option<Self> {
        let state_dir = state_dir?.to_path_buf();
        let path = state_dir.join("relay-readiness.json");
        let _ = std::fs::remove_file(&path);
        let instance: crate::instance_lock::InstanceMetadata =
            serde_json::from_slice(&std::fs::read(state_dir.join("tetherd.instance.json")).ok()?)
                .ok()?;
        if instance.pid != std::process::id()
            || instance.device_id.as_deref() != Some(device_id)
            || instance.instance_id.is_empty()
        {
            return None;
        }
        Some(Self {
            state_dir,
            path,
            device_id: device_id.to_owned(),
            generation: generation.to_owned(),
            instance,
            acknowledged_revision: None,
        })
    }

    fn invalidate(&mut self) {
        self.acknowledged_revision = None;
        let _ = std::fs::remove_file(&self.path);
    }

    fn note_sent_policy_ack(&mut self, text: &str) {
        let ack = serde_json::from_str::<Value>(text).ok();
        self.acknowledged_revision = ack.as_ref().and_then(|ack| {
            if ack["type"] == "policy_ack"
                && ack["deviceId"].as_str() == Some(self.device_id.as_str())
                && ack["applied"] == true
            {
                ack["revision"].as_u64().filter(|revision| *revision > 0)
            } else {
                None
            }
        });
    }

    fn matched_pong(&self) {
        if let Some(revision) = self.acknowledged_revision
            && let Err(error) = self.publish(revision)
        {
            // Readiness is optional telemetry, not a reason to interrupt the
            // authenticated session. A failed observation must not stay ready.
            let _ = std::fs::remove_file(&self.path);
            eprintln!("relay readiness observation unavailable: {error}");
        }
    }

    fn publish(&self, revision: u64) -> std::io::Result<()> {
        use sha2::{Digest, Sha256};
        use std::io::{Error, ErrorKind};
        use std::time::{SystemTime, UNIX_EPOCH};
        let policy_bytes = std::fs::read(
            self.state_dir
                .join("policy")
                .join("synchronized-policy.json"),
        )?;
        let policy: SynchronizedDevicePolicy = serde_json::from_slice(&policy_bytes)
            .map_err(|err| Error::new(ErrorKind::InvalidData, err))?;
        if policy.device_id != self.device_id || policy.revision != revision {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "acknowledged policy binding mismatch",
            ));
        }
        let observed_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| Error::new(ErrorKind::InvalidData, err))?
            .as_millis();
        let observed_at_ms =
            u64::try_from(observed_at_ms).map_err(|err| Error::new(ErrorKind::InvalidData, err))?;
        let value = json!({
            "schema_version": 1,
            "observation": "authenticated_policy_ack_and_matched_pong",
            "device_id": self.device_id,
            "pid": self.instance.pid,
            "instance_id": self.instance.instance_id,
            "instance_started_at_ms": self.instance.started_at_unix_ms,
            "generation": self.generation,
            "policy_revision": revision,
            "policy_sha256": format!("{:x}", Sha256::digest(&policy_bytes)),
            "observed_at_ms": observed_at_ms,
        });
        let bytes =
            serde_json::to_vec(&value).map_err(|err| Error::new(ErrorKind::InvalidData, err))?;
        // This small replaceable observation is not a durability journal.
        // Atomic replacement avoids exposing partial JSON; no fsync on heartbeat.
        let temporary = self.state_dir.join(format!(
            ".relay-readiness-{}.tmp",
            Uuid::new_v4().as_simple()
        ));
        let result = std::fs::write(&temporary, bytes)
            .and_then(|()| std::fs::rename(&temporary, &self.path));
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }
}

impl Drop for RelayReadiness {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

struct QueuedInvoke {
    route_id: String,
    invocation: InvocationEnvelope,
    bytes: usize,
    received: Instant,
}

#[derive(Default)]
struct RelayQueue {
    messages: VecDeque<QueuedInvoke>,
    bytes: usize,
}

impl RelayQueue {
    /// Enqueue an invoke, or return true when the caller must reject it
    /// immediately per-route (queue full). Never silently drops.
    fn try_enqueue(&mut self, item: QueuedInvoke) -> bool {
        if self.messages.len() >= RELAY_PENDING_LIMIT
            || self.bytes.saturating_add(item.bytes) > RELAY_PENDING_BYTES
        {
            return true;
        }
        self.bytes += item.bytes;
        self.messages.push_back(item);
        false
    }

    fn pop(&mut self) -> Option<QueuedInvoke> {
        let item = self.messages.pop_front()?;
        self.bytes = self.bytes.saturating_sub(item.bytes);
        Some(item)
    }

    /// FIFO insertion order is also deadline order. Only the front item
    /// determines the next wakeup, and removing it releases its byte budget.
    fn expiry_deadline(&self, pending_wait: Duration) -> Option<Instant> {
        self.messages
            .front()
            .map(|item| item.received + pending_wait)
    }

    #[allow(dead_code)]
    fn len(&self) -> usize {
        self.messages.len()
    }
}

pub(crate) fn validate_relay_url(url: &str, allow_insecure_localhost: bool) -> Result<(), String> {
    let parsed = Url::parse(url).map_err(|error| format!("invalid relay URL: {error}"))?;
    match parsed.scheme() {
        "wss" => Ok(()),
        "ws" if allow_insecure_localhost && is_loopback_host(parsed.host_str()) => Ok(()),
        "ws" => Err(
            "relay URL must use wss://; ws:// is allowed only for explicit loopback test mode"
                .to_owned(),
        ),
        _ => Err("relay URL must use wss://".to_owned()),
    }
}

fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(host, Some("localhost" | "127.0.0.1" | "::1"))
}

pub(crate) fn load_tls_connector(ca_cert_path: Option<&Path>) -> Result<Option<Connector>, String> {
    let Some(path) = ca_cert_path else {
        return Ok(None);
    };

    let pem_bytes = std::fs::read(path).map_err(|error| {
        format!(
            "failed to read relay CA certificate file {}: {error}",
            path.display()
        )
    })?;

    let mut root_store = RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let mut added = 0usize;
    for item in CertificateDer::pem_slice_iter(&pem_bytes) {
        let cert = item
            .map_err(|error| format!("invalid PEM certificate in {}: {error}", path.display()))?;
        root_store
            .add(cert)
            .map_err(|error| format!("invalid CA certificate in {}: {error}", path.display()))?;
        added += 1;
    }

    if added == 0 {
        return Err(format!(
            "relay CA certificate file {} contains no PEM certificates",
            path.display()
        ));
    }

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let client_config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("failed to configure TLS protocol versions: {error}"))?
        .with_root_certificates(root_store)
        .with_no_client_auth();

    Ok(Some(Connector::Rustls(Arc::new(client_config))))
}

pub(crate) fn load_device_credential(path: &Path) -> Result<String, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|error| format!("failed to read device credential file: {error}"))?;
    let credential = content.trim();
    if credential.len() < 16 {
        return Err("device credential file is empty or too short".to_owned());
    }
    Ok(credential.to_owned())
}

pub(crate) async fn serve(
    runtime: Arc<AgentRuntime>,
    config: RelayConfig,
) -> Result<(), RelayServeError> {
    validate_relay_url(&config.url, config.allow_insecure_localhost)
        .map_err(RelayServeError::Runtime)?;

    let mut transport_failures: u32 = 0;
    let mut superseded: u32 = 0;
    loop {
        let started = Instant::now();
        let outcome = connect_and_run(Arc::clone(&runtime), &config).await;
        let healthy_history = started.elapsed() >= HEALTHY_UPTIME_RESET;
        match outcome {
            Ok(()) => {
                let delay =
                    apply_jitter(normal_backoff(config.reconnect_delay, transport_failures));
                transport_failures = next_counter(transport_failures, healthy_history);
                tokio::time::sleep(delay).await;
            }
            Err(RelayFailure::AuthFatal(message)) => {
                return Err(RelayServeError::AuthFatal(message));
            }
            Err(RelayFailure::Fatal(message)) => return Err(RelayServeError::Runtime(message)),
            Err(RelayFailure::Retryable(message)) => {
                eprintln!("relay connection lost: {message}");
                let delay =
                    apply_jitter(normal_backoff(config.reconnect_delay, transport_failures));
                transport_failures = next_counter(transport_failures, healthy_history);
                tokio::time::sleep(delay).await;
            }
            Err(RelayFailure::Superseded(message)) => {
                eprintln!("relay connection superseded: {message}");
                let delay = apply_jitter(supersede_backoff(superseded));
                superseded = next_counter(superseded, healthy_history);
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// Exponential transport backoff from the configured base, capped so
/// worst-case restore stays inside the 30 s contract.
fn normal_backoff(base: Duration, consecutive_failures: u32) -> Duration {
    let grown = base.saturating_mul(1 << consecutive_failures.min(3));
    grown.min(RECONNECT_BACKOFF_CAP.max(base))
}

/// Long supersede backoff: another agent is serving this device id,
/// so this instance yields instead of flapping the connection.
fn supersede_backoff(consecutive: u32) -> Duration {
    SUPERSEDE_BASE_DELAY
        .saturating_mul(1 << consecutive.min(2))
        .min(SUPERSEDE_DELAY_CAP)
}

fn next_counter(current: u32, healthy_history: bool) -> u32 {
    if healthy_history {
        0
    } else {
        current.saturating_add(1)
    }
}

/// Equal jitter: half the nominal delay plus a uniform half, so
/// duplicate agents and fleet-wide retries decorrelate.
fn apply_jitter(delay: Duration) -> Duration {
    let millis = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX).max(1);
    let half = millis / 2;
    Duration::from_millis(half + rand::random_range(0..=half))
}

async fn connect_and_run(
    runtime: Arc<AgentRuntime>,
    config: &RelayConfig,
) -> Result<(), RelayFailure> {
    connect_and_run_with_timing(
        runtime,
        config,
        RELAY_HEARTBEAT_INTERVAL,
        RELAY_SUSPECT_TIMEOUT,
        RELAY_DEAD_TIMEOUT,
        RELAY_PENDING_WAIT,
    )
    .await
}

#[allow(
    clippy::too_many_lines,
    reason = "Keep the authenticated connection setup and teardown in one auditable scope"
)]
async fn connect_and_run_with_timing(
    runtime: Arc<AgentRuntime>,
    config: &RelayConfig,
    heartbeat_interval: Duration,
    suspect_timeout: Duration,
    dead_timeout: Duration,
    pending_wait: Duration,
) -> Result<(), RelayFailure> {
    let mut request = config
        .url
        .as_str()
        .into_client_request()
        .map_err(|error| RelayFailure::Fatal(format!("invalid relay request: {error}")))?;
    let authorization =
        HeaderValue::from_str(&format!("Device {}", config.credential)).map_err(|_| {
            RelayFailure::Fatal("device credential contains invalid header bytes".into())
        })?;
    let device_id = HeaderValue::from_str(&config.device_id)
        .map_err(|_| RelayFailure::Fatal("device ID contains invalid header bytes".into()))?;
    request.headers_mut().insert(AUTHORIZATION, authorization);
    request.headers_mut().insert(DEVICE_ID_HEADER, device_id);

    let (mut socket, _) = tokio::time::timeout(
        RELAY_CONNECT_TIMEOUT,
        connect_async_tls_with_config(request, None, false, config.tls_connector.clone()),
    )
    .await
    .map_err(|_| RelayFailure::Retryable("relay connection handshake timed out".into()))?
    .map_err(|error| classify_connect_error(&error))?;

    let device_id = config.device_id.clone();
    // One generation per connection: queued and in-flight work belongs to
    // this socket only. A reconnect starts a fresh generation with an
    // empty queue, so obsolete work is never dispatched or delivered.
    let generation = format!("gen-{}-{}", device_id, Uuid::new_v4().as_simple());

    probe_browser_before_hello(&runtime, config.probe_interval).await;
    let hello_capabilities = runtime.device_capabilities(None, Some(&device_id));
    let hello_payload = json!({
        "type": "device_hello",
        "deviceId": device_id,
        "heartbeatVersion": HEARTBEAT_VERSION,
        "appliedPolicyRevision": runtime.applied_policy_revision(),
        "status": runtime.device_status(),
        "capabilities": hello_capabilities.clone(),
    });
    let hello_text = serde_json::to_string(&hello_payload)
        .map_err(|error| RelayFailure::Fatal(format!("failed to serialize hello: {error}")))?;
    send_frame(
        &mut socket,
        Message::Text(hello_text.into()),
        "websocket hello",
    )
    .await?;

    // Production executor: enforce local device binding, then run with
    // the connection's evidence context. Policy is enforced inside the
    // runtime (launch ceiling narrowed by the synchronized policy); the
    // relay is never trusted here.
    let execute_runtime = Arc::clone(&runtime);
    let execute_device = device_id.clone();
    let execute_generation = generation.clone();
    let execute = move |route_id: String, invocation: InvocationEnvelope| {
        let runtime = Arc::clone(&execute_runtime);
        let device_id = execute_device.clone();
        let generation = execute_generation.clone();
        async move {
            let result = if invocation.device_id.as_deref() == Some(device_id.as_str()) {
                let context = EvidenceContext {
                    transport: Some("relay-ws".to_owned()),
                    generation: Some(generation),
                    route_id: Some(route_id.clone()),
                };
                runtime.execute_with_context(invocation, &context).await
            } else {
                wrong_device_result(&invocation, &device_id)
            };
            (route_id, result)
        }
    };

    let policy_runtime = Arc::clone(&runtime);
    let policy_device = device_id.clone();
    let apply_policy = move |policy: SynchronizedDevicePolicy| {
        let runtime = Arc::clone(&policy_runtime);
        let device_id = policy_device.clone();
        async move { apply_policy_sync(&runtime, &device_id, policy) }
    };

    let telemetry_runtime = Arc::clone(&runtime);
    let telemetry_device = device_id.clone();
    let browser_probe_budget = config.probe_interval;
    let poll_telemetry = move || {
        let runtime = Arc::clone(&telemetry_runtime);
        let device_id = telemetry_device.clone();
        async move {
            // A missing or wedged browser must not suppress core telemetry.
            // An expired probe does not fabricate a new browser observation.
            if runtime.has_browser_provider() {
                let _ = tokio::time::timeout(
                    browser_probe_budget,
                    runtime.refresh_browser_availability(),
                )
                .await;
            }
            // Compare against what the relay actually received, including
            // evidence changed by a foreground RPC between probe ticks.
            Some((
                runtime.device_status(),
                runtime.device_capabilities(None, Some(&device_id)),
            ))
        }
    };

    let readiness = RelayReadiness::new(runtime.state_directory(), &device_id, &generation);
    run_loop_with_readiness(
        socket,
        &device_id,
        heartbeat_interval,
        suspect_timeout,
        dead_timeout,
        pending_wait,
        config.probe_interval,
        hello_capabilities,
        execute,
        apply_policy,
        poll_telemetry,
        readiness,
    )
    .await
}

/// Pre-hello freshness probe, bounded so a wedged bridge delays
/// reconnect by at most one probe cadence; the hello carries the
/// cached report and live telemetry refreshes after connect.
async fn probe_browser_before_hello(runtime: &AgentRuntime, probe_interval: Duration) {
    let _ = tokio::time::timeout(probe_interval, runtime.refresh_browser_availability()).await;
}

struct ActiveTaskGuard(Option<tokio::task::JoinHandle<(String, ResultEnvelope)>>);

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Ordered single-worker session loop with an independent heartbeat.
///
/// The socket read path only enqueues (bounded 16 / 4 MiB) and answers
/// Ping/Pong; execution runs in one spawned worker so a long invoke can
/// never block liveness. Policy pushes apply inline (fast local state
/// change, never provider work) and capability telemetry is polled on
/// its own tick. Results are sent only on the socket that received
/// them: if this socket dies, in-flight work settles as `disconnected`
/// (the caller reconnects and reconciles via idempotency keys; this
/// function never replays an old result on a new socket, and never
/// re-dispatches queued work after the connection is replaced).
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
#[cfg(test)]
async fn run_loop<S, E, F, P, G, Q, H>(
    socket: S,
    device_id: &str,
    heartbeat_interval: Duration,
    suspect_timeout: Duration,
    dead_timeout: Duration,
    pending_wait: Duration,
    probe_interval: Duration,
    initial_telemetry: Value,
    execute: E,
    apply_policy: P,
    poll_telemetry: Q,
) -> Result<(), RelayFailure>
where
    S: Sink<Message, Error = WebSocketError>
        + Stream<Item = Result<Message, WebSocketError>>
        + Unpin,
    E: FnMut(String, InvocationEnvelope) -> F,
    F: Future<Output = (String, ResultEnvelope)> + Send + 'static,
    P: FnMut(SynchronizedDevicePolicy) -> G,
    G: Future<Output = Result<(String, Option<Value>), RelayFailure>>,
    Q: FnMut() -> H,
    H: Future<Output = Option<(Value, Value)>>,
{
    run_loop_with_readiness(
        socket,
        device_id,
        heartbeat_interval,
        suspect_timeout,
        dead_timeout,
        pending_wait,
        probe_interval,
        initial_telemetry,
        execute,
        apply_policy,
        poll_telemetry,
        None,
    )
    .await
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Keep socket, policy ACK, queue, heartbeat and readiness ordering in a single event loop"
)]
async fn run_loop_with_readiness<S, E, F, P, G, Q, H>(
    mut socket: S,
    device_id: &str,
    heartbeat_interval: Duration,
    suspect_timeout: Duration,
    dead_timeout: Duration,
    pending_wait: Duration,
    probe_interval: Duration,
    initial_telemetry: Value,
    mut execute: E,
    mut apply_policy: P,
    mut poll_telemetry: Q,
    mut readiness: Option<RelayReadiness>,
) -> Result<(), RelayFailure>
where
    S: Sink<Message, Error = WebSocketError>
        + Stream<Item = Result<Message, WebSocketError>>
        + Unpin,
    E: FnMut(String, InvocationEnvelope) -> F,
    F: Future<Output = (String, ResultEnvelope)> + Send + 'static,
    P: FnMut(SynchronizedDevicePolicy) -> G,
    G: Future<Output = Result<(String, Option<Value>), RelayFailure>>,
    Q: FnMut() -> H,
    H: Future<Output = Option<(Value, Value)>>,
{
    let mut queue = RelayQueue::default();
    let mut active = ActiveTaskGuard(None);
    let mut active_route: Option<String> = None;
    let mut heartbeat = RelayHeartbeat::new(suspect_timeout, dead_timeout);
    let mut heartbeat_tick = tokio::time::interval(heartbeat_interval);
    heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Consume the immediate first tick so Pings start after one interval.
    heartbeat_tick.tick().await;
    let mut probe_tick = tokio::time::interval(probe_interval);
    probe_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let _ = probe_tick.tick().await;
    // Baseline for change-triggered telemetry: the hello snapshot first,
    // then whatever the relay last received (ack-published or polled).
    let mut last_telemetry = initial_telemetry;
    let mut last_telemetry_sent = Instant::now();
    let mut pending_telemetry = None;

    loop {
        dispatch_queued(
            &mut socket,
            device_id,
            pending_wait,
            &mut queue,
            &mut active.0,
            &mut active_route,
            &mut execute,
        )
        .await?;

        let expiry_deadline = queue.expiry_deadline(pending_wait);
        tokio::select! {
            () = await_queue_expiry(expiry_deadline) => {
                // The worker may be busy indefinitely. A queued request must
                // still settle before the relay's own response deadline.
                expire_queued(&mut socket, device_id, pending_wait, &mut queue).await?;
            }
            next = socket.next() => {
                let Some(next) = next else {
                    return Ok(());
                };
                let message = next.map_err(|error| {
                    RelayFailure::Retryable(format!("websocket receive failed: {error}"))
                })?;
                match message {
                    Message::Text(text) => {
                        let bytes = text.len();
                        let inbound = parse_inbound(text.as_str())?;
                        match inbound {
                            RelayInbound::PolicySync { policy } => {
                                if let Some(observation) = readiness.as_mut() { observation.invalidate(); }
                                let (ack_text, capabilities) =
                                    apply_policy(policy).await?;
                                send_frame(
                                    &mut socket,
                                    Message::Text(ack_text.clone().into()),
                                    "policy ack",
                                )
                                .await?;
                                if let Some(observation) = readiness.as_mut() { observation.note_sent_policy_ack(&ack_text); }
                                // Successful policy ACKs also publish capabilities. Remember the
                                // exact sent snapshot so a later provider change cannot be hidden
                                // by comparison against an older hello/telemetry message.
                                if let Some(caps) = capabilities {
                                    last_telemetry = caps;
                                    last_telemetry_sent = Instant::now();
                                }
                            }
                            RelayInbound::Invoke { route_id, invocation } => {
                                let item = QueuedInvoke {
                                    route_id: route_id.clone(),
                                    invocation: invocation.clone(),
                                    bytes,
                                    received: Instant::now(),
                                };
                                if queue.try_enqueue(item) {
                                    let rejection =
                                        queue_rejection_result(&invocation, device_id);
                                    let payload = encode_result(&route_id, &rejection)?;
                                    send_frame(
                                        &mut socket,
                                        Message::Text(payload.into()),
                                        "queue rejection",
                                    )
                                    .await?;
                                }
                            }
                        }
                    }
                    Message::Ping(payload) => {
                        // Prompt nonce echo: the payload carries the relay's
                        // heartbeat nonce, and this read path is never
                        // blocked by the worker, however long it runs.
                        send_frame(&mut socket, Message::Pong(payload), "pong").await?;
                    }
                    Message::Pong(payload) => {
                        if heartbeat.observe_pong(&payload)
                            && let Some(observation) = readiness.as_ref()
                        {
                            observation.matched_pong();
                        }
                    }
                    Message::Close(frame) => return close_outcome(frame),
                    Message::Binary(_) | Message::Frame(_) => {}
                }
            }
            completed = await_task(&mut active.0) => {
                let (route_id, result) = completed.map_err(|_| {
                    RelayFailure::Retryable("relay invocation worker failed".into())
                })?;
                let _ = active.0.take();
                active_route = None;
                let payload = encode_result(&route_id, &result)?;
                send_frame(&mut socket, Message::Text(payload.into()), "result").await?;
            }
            _ = heartbeat_tick.tick() => {
                if heartbeat.is_dead() {
                    // Drop per-generation queue; in-flight work (if any) is
                    // detached and its result never sent on the next socket.
                    if let Some(handle) = active.0.take() {
                        handle.abort();
                    }
                    let _ = active_route.take();
                    return Err(RelayFailure::Retryable(
                        "relay heartbeat timeout; reconnecting".into(),
                    ));
                }
                if heartbeat.is_suspect() {
                    eprintln!("relay heartbeat suspect: no matching Pong within suspect timeout");
                }
                send_frame(&mut socket, heartbeat.next_ping(), "heartbeat ping").await?;
            }
            _ = probe_tick.tick(), if pending_telemetry.is_none() => {
                // Keep one bounded poll in flight, independently of socket reads,
                // ACKs, heartbeat and invocation completion.
                pending_telemetry = Some(Box::pin(tokio::time::timeout(
                    probe_interval.saturating_add(Duration::from_millis(100)),
                    poll_telemetry(),
                )));
            }
            telemetry = await_telemetry_poll(&mut pending_telemetry) => {
                pending_telemetry = None;
                if let Some((status, capabilities)) = telemetry
                    && readiness_telemetry_due(
                        &last_telemetry,
                        &capabilities,
                        last_telemetry_sent.elapsed(),
                    )
                {
                    send_device_telemetry(&mut socket, device_id, &status, &capabilities).await?;
                    last_telemetry = capabilities;
                    last_telemetry_sent = Instant::now();
                }
            }
        }
    }
}

type TelemetryPoll<H> = Pin<Box<tokio::time::Timeout<H>>>;

async fn await_telemetry_poll<H>(poll: &mut Option<TelemetryPoll<H>>) -> Option<(Value, Value)>
where
    H: Future<Output = Option<(Value, Value)>>,
{
    match poll {
        Some(future) => future.as_mut().await.ok().flatten(),
        None => std::future::pending().await,
    }
}

// Ignore only observation timestamps for change-triggered publication.
// Permission, provider state, operation inventory, and all other changes
// remain immediate; the periodic refresh carries the genuine timestamps.
fn readiness_semantic_snapshot(mut capabilities: Value) -> Value {
    if let Some(providers) = capabilities
        .get_mut("providers")
        .and_then(Value::as_array_mut)
    {
        for provider in providers {
            if let Some(entry) = provider.as_object_mut() {
                entry.remove("observed_at");
            }
        }
    }
    capabilities
}

fn readiness_telemetry_due(previous: &Value, current: &Value, elapsed: Duration) -> bool {
    elapsed >= READINESS_REFRESH_INTERVAL
        || readiness_semantic_snapshot(previous.clone())
            != readiness_semantic_snapshot(current.clone())
}

async fn await_queue_expiry(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
        None => std::future::pending().await,
    }
}

/// Reject one expired queued request even while the ordered worker is occupied.
/// Returning to select between replies preserves socket and heartbeat scheduling.
/// Never start these invocations, and never cancel or replay an active invocation.
async fn expire_queued<S>(
    socket: &mut S,
    device_id: &str,
    pending_wait: Duration,
    queue: &mut RelayQueue,
) -> Result<(), RelayFailure>
where
    S: Sink<Message, Error = WebSocketError> + Unpin,
{
    if queue
        .expiry_deadline(pending_wait)
        .is_some_and(|deadline| deadline <= Instant::now())
    {
        let Some(item) = queue.pop() else {
            return Ok(());
        };
        let rejection = queue_rejection_result(&item.invocation, device_id);
        let payload = encode_result(&item.route_id, &rejection)?;
        send_frame(socket, Message::Text(payload.into()), "expired queue item").await?;
    }
    Ok(())
}

/// Dispatch next queued invoke while the single ordered worker is idle.
/// Expired waits (past `pending_wait`) are rejected per-route, never run stale.
#[allow(clippy::too_many_arguments)]
async fn dispatch_queued<S, E, F>(
    socket: &mut S,
    device_id: &str,
    pending_wait: Duration,
    queue: &mut RelayQueue,
    active: &mut Option<tokio::task::JoinHandle<(String, ResultEnvelope)>>,
    active_route: &mut Option<String>,
    execute: &mut E,
) -> Result<(), RelayFailure>
where
    S: Sink<Message, Error = WebSocketError> + Unpin,
    E: FnMut(String, InvocationEnvelope) -> F,
    F: Future<Output = (String, ResultEnvelope)> + Send + 'static,
{
    while active.is_none() {
        let Some(item) = queue.pop() else {
            break;
        };
        if item.received.elapsed() >= pending_wait {
            let rejection = queue_rejection_result(&item.invocation, device_id);
            let payload = encode_result(&item.route_id, &rejection)?;
            send_frame(socket, Message::Text(payload.into()), "expired queue item").await?;
            continue;
        }
        let route_id = item.route_id.clone();
        let invocation = item.invocation;
        *active_route = Some(route_id.clone());
        *active = Some(tokio::spawn(execute(route_id, invocation)));
    }
    Ok(())
}

async fn await_task<T>(
    task: &mut Option<tokio::task::JoinHandle<T>>,
) -> Result<T, tokio::task::JoinError> {
    match task {
        Some(task) => task.await,
        None => std::future::pending().await,
    }
}

/// Apply one pushed synchronized policy and encode its acknowledgment.
/// Returns the ack JSON plus the published capability snapshot when the
/// ack carries one (so the telemetry baseline tracks what the relay
/// actually received). Application is a fast local state change, safe
/// to run inline on the read path.
fn apply_policy_sync(
    runtime: &AgentRuntime,
    device_id: &str,
    policy: SynchronizedDevicePolicy,
) -> Result<(String, Option<Value>), RelayFailure> {
    let pushed_revision = policy.revision;
    let ack_payload = if policy.device_id == device_id {
        match runtime.apply_synchronized_policy(policy) {
            Ok(ack_data) => build_policy_ack(device_id, &ack_data, None),
            Err(error) => json!({
                "type": "policy_ack",
                "deviceId": device_id,
                "revision": pushed_revision,
                "currentRevision": runtime.applied_policy_revision(),
                "applied": false,
                "error": error.message,
            }),
        }
    } else {
        json!({
            "type": "policy_ack",
            "deviceId": device_id,
            "revision": pushed_revision,
            "currentRevision": runtime.applied_policy_revision(),
            "applied": false,
            "error": "policy_sync target device does not match local device_id",
        })
    };
    let capabilities = ack_payload
        .get("capabilities")
        .filter(|value| value.is_object())
        .cloned();
    serde_json::to_string(&ack_payload)
        .map_err(|error| RelayFailure::Fatal(format!("failed to serialize policy_ack: {error}")))
        .map(|text| (text, capabilities))
}

async fn send_frame<S>(socket: &mut S, message: Message, label: &str) -> Result<(), RelayFailure>
where
    S: Sink<Message, Error = WebSocketError> + Unpin,
{
    tokio::time::timeout(RELAY_SEND_TIMEOUT, socket.send(message))
        .await
        .map_err(|_| RelayFailure::Retryable(format!("relay {label} send timed out")))?
        .map_err(|error| RelayFailure::Retryable(format!("relay {label} send failed: {error}")))
}

fn parse_inbound(text: &str) -> Result<RelayInbound, RelayFailure> {
    serde_json::from_str(text)
        .map_err(|error| RelayFailure::Retryable(format!("relay sent invalid message: {error}")))
}

fn encode_result(route_id: &str, result: &ResultEnvelope) -> Result<String, RelayFailure> {
    serde_json::to_string(&RelayResultOutbound {
        kind: "result",
        route_id,
        result,
    })
    .map_err(|error| RelayFailure::Fatal(format!("failed to serialize relay result: {error}")))
}

async fn send_device_telemetry<S>(
    socket: &mut S,
    device_id: &str,
    status: &Value,
    capabilities: &Value,
) -> Result<(), RelayFailure>
where
    S: Sink<Message, Error = WebSocketError> + Unpin,
{
    let payload = json!({
        "type": "device_telemetry",
        "deviceId": device_id,
        "status": status,
        "capabilities": capabilities,
    });
    let text = serde_json::to_string(&payload)
        .map_err(|error| RelayFailure::Fatal(format!("failed to serialize telemetry: {error}")))?;
    send_frame(socket, Message::Text(text.into()), "telemetry").await
}

/// Per-route backpressure signal: the queue is bounded (16 / 4 MiB / 5 s)
/// and ordered delivery is preserved by rejecting, never silently dropping.
fn queue_rejection_result(
    invocation: &InvocationEnvelope,
    local_device_id: &str,
) -> ResultEnvelope {
    ResultEnvelope {
        protocol_version: "1.0".into(),
        request_id: invocation.request_id,
        status: ResultStatus::Error,
        data: None,
        delta: None,
        error: Some(CapabilityError {
            code: ErrorCode::ResourceConflict,
            message: "relay work queue saturated or expired; retry later".into(),
            recovery_hint: Some("retry with the same idempotency key".into()),
            details: json!({
                "requested_device": invocation.device_id,
                "local_device": local_device_id,
            }),
        }),
        verification: VerificationStatus::Failed,
        continuation: None,
        policy: None,
        timing: Timing { duration_ms: 0 },
    }
}

/// Relay close codes carry reconnect instructions: 4000 means another
/// live agent holds this device id (yield with a long delay), 4001
/// means the credential is revoked (fatal, no reconnect attempt), and
/// anything else reconnects on the normal transport backoff.
fn close_outcome(frame: Option<CloseFrame>) -> Result<(), RelayFailure> {
    match frame.map(|frame| u16::from(&frame.code)) {
        Some(4000) => Err(RelayFailure::Superseded(
            "device connection superseded by a newer agent connection".into(),
        )),
        Some(4001) => Err(RelayFailure::AuthFatal(
            "device credential was revoked by the relay".into(),
        )),
        _ => Ok(()),
    }
}

fn classify_connect_error(error: &WebSocketError) -> RelayFailure {
    if let WebSocketError::Http(response) = &error
        && matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        )
    {
        return RelayFailure::AuthFatal(format!(
            "relay rejected device authentication with HTTP {}",
            response.status()
        ));
    }
    RelayFailure::Retryable(format!("relay connection failed: {error}"))
}

fn build_policy_ack(device_id: &str, ack_data: &Value, error: Option<&str>) -> Value {
    json!({
        "type": "policy_ack",
        "deviceId": device_id,
        "revision": ack_data["revision"],
        "currentRevision": ack_data["revision"],
        "applied": ack_data["applied"],
        "appliedAtMs": ack_data["appliedAtMs"],
        "status": ack_data["status"],
        "capabilities": ack_data["capabilities"],
        "error": error,
    })
}

fn wrong_device_result(invocation: &InvocationEnvelope, local_device_id: &str) -> ResultEnvelope {
    ResultEnvelope {
        protocol_version: "1.0".into(),
        request_id: invocation.request_id,
        status: ResultStatus::Error,
        data: None,
        delta: None,
        error: Some(CapabilityError {
            code: ErrorCode::PermissionDenied,
            message: "remote invocation is addressed to a different device".into(),
            recovery_hint: None,
            details: json!({
                "requested_device": invocation.device_id,
                "local_device": local_device_id,
            }),
        }),
        verification: VerificationStatus::Failed,
        continuation: None,
        policy: None,
        timing: Timing { duration_ms: 0 },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tether_core::{Actor, ActorKind, ResponseMode};
    use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

    #[test]
    fn relay_url_requires_wss_except_explicit_loopback_test_mode() {
        assert!(validate_relay_url("wss://relay.example.test/device", false).is_ok());
        assert!(validate_relay_url("ws://127.0.0.1:8765/device", true).is_ok());
        assert!(validate_relay_url("ws://localhost:8765/device", true).is_ok());
        assert!(validate_relay_url("ws://relay.example.test/device", false).is_err());
        assert!(validate_relay_url("http://relay.example.test/device", true).is_err());
    }

    #[test]
    fn heartbeat_state_needs_unechoed_pong_to_go_dead() {
        let mut heartbeat =
            RelayHeartbeat::new(Duration::from_millis(50), Duration::from_millis(100));
        assert!(!heartbeat.is_suspect());
        assert!(!heartbeat.is_dead());
        std::thread::sleep(Duration::from_millis(60));
        assert!(heartbeat.is_suspect());
        assert!(!heartbeat.is_dead());
        let Message::Ping(challenge) = heartbeat.next_ping() else {
            panic!("heartbeat must issue a Ping");
        };
        assert!(heartbeat.observe_pong(&challenge));
        assert!(!heartbeat.is_suspect());
        assert!(!heartbeat.is_dead());
        std::thread::sleep(Duration::from_millis(110));
        assert!(heartbeat.is_dead());
    }

    #[test]
    fn heartbeat_rejects_unsolicited_wrong_stale_and_duplicate_pongs() {
        let mut heartbeat =
            RelayHeartbeat::new(Duration::from_millis(50), Duration::from_millis(100));
        let expired = Instant::now()
            .checked_sub(Duration::from_millis(200))
            .unwrap();
        heartbeat.last_pong = expired;
        assert!(!heartbeat.observe_pong(b"unsolicited"));
        assert_eq!(heartbeat.last_pong, expired);

        let Message::Ping(first) = heartbeat.next_ping() else {
            panic!("heartbeat must issue a Ping");
        };
        let Message::Ping(second) = heartbeat.next_ping() else {
            panic!("heartbeat must issue a Ping");
        };
        assert_eq!(first.len(), 16);
        assert_eq!(second.len(), 16);
        assert_ne!(first, second);
        assert!(!heartbeat.observe_pong(&first));
        let mut wrong = second.to_vec();
        wrong[0] ^= 1;
        assert!(!heartbeat.observe_pong(&wrong));
        assert!(!heartbeat.observe_pong(&[]));
        assert_eq!(heartbeat.last_pong, expired);
        assert!(heartbeat.is_dead());

        assert!(heartbeat.observe_pong(&second));
        assert!(!heartbeat.is_dead());
        let fresh = heartbeat.last_pong;
        assert!(!heartbeat.observe_pong(&second));
        assert_eq!(heartbeat.last_pong, fresh);

        let Message::Ping(third) = heartbeat.next_ping() else {
            panic!("heartbeat must issue a Ping");
        };
        assert_ne!(third, second);
        assert!(!heartbeat.observe_pong(&second));
        assert!(heartbeat.observe_pong(&third));
    }

    #[tokio::test]
    async fn wrong_and_stale_pongs_do_not_prevent_reconnect() {
        for stale in [false, true] {
            let (socket, mut server_rx, server_tx) = fake_pair();
            let responder = tokio::spawn(async move {
                let mut prior = None;
                while let Some(message) = server_rx.recv().await {
                    if let Message::Ping(payload) = message {
                        let mut wrong = payload.to_vec();
                        wrong[0] ^= 1;
                        let reply = if stale {
                            prior.replace(payload).unwrap_or_else(|| wrong.into())
                        } else {
                            wrong.into()
                        };
                        let _ = server_tx.send(Ok(Message::Pong(reply)));
                    }
                }
            });
            let outcome = tokio::time::timeout(
                Duration::from_secs(1),
                run_loop(
                    socket,
                    "device-a",
                    Duration::from_millis(20),
                    Duration::from_millis(80),
                    Duration::from_millis(140),
                    Duration::from_secs(5),
                    Duration::from_secs(3600),
                    json!({}),
                    |route_id: String, invocation: InvocationEnvelope| async move {
                        (route_id, success_envelope(&invocation))
                    },
                    stub_policy_applier(),
                    no_telemetry(),
                ),
            )
            .await;
            responder.abort();
            assert!(
                matches!(outcome, Ok(Err(RelayFailure::Retryable(ref message))) if message.contains("heartbeat timeout")),
                "wrong/stale Pong must not keep a dead connection alive"
            );
        }
    }

    #[test]
    fn queue_bounds_reject_overfull_without_dropping_order() {
        let mut queue = RelayQueue::default();
        let invocation = test_invocation("device-a");
        for _ in 0..RELAY_PENDING_LIMIT {
            assert!(!queue.try_enqueue(QueuedInvoke {
                route_id: "r".into(),
                invocation: invocation.clone(),
                bytes: 10,
                received: Instant::now(),
            }));
        }
        assert_eq!(queue.len(), RELAY_PENDING_LIMIT);
        assert!(queue.try_enqueue(QueuedInvoke {
            route_id: "overflow".into(),
            invocation,
            bytes: 10,
            received: Instant::now(),
        }));
        assert_eq!(queue.len(), RELAY_PENDING_LIMIT);
    }

    #[test]
    fn queue_rejects_single_frame_over_byte_cap() {
        let mut queue = RelayQueue::default();
        let invocation = test_invocation("device-a");
        assert!(queue.try_enqueue(QueuedInvoke {
            route_id: "huge".into(),
            invocation,
            bytes: RELAY_PENDING_BYTES + 1,
            received: Instant::now(),
        }));
        assert_eq!(queue.len(), 0);
    }

    /// In-memory socket pair: no TCP, no relay, no browser probe.
    struct FakeSocket {
        rx: UnboundedReceiver<Result<Message, WebSocketError>>,
        tx: UnboundedSender<Message>,
    }

    impl Stream for FakeSocket {
        type Item = Result<Message, WebSocketError>;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.rx.poll_recv(cx)
        }
    }

    impl Sink<Message> for FakeSocket {
        type Error = WebSocketError;
        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.tx
                .send(item)
                .map_err(|_| WebSocketError::ConnectionClosed)?;
            Ok(())
        }
        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    fn fake_pair() -> (
        FakeSocket,
        UnboundedReceiver<Message>,
        UnboundedSender<Result<Message, WebSocketError>>,
    ) {
        let (client_tx, server_rx) = mpsc::unbounded_channel();
        let (server_tx, client_rx) = mpsc::unbounded_channel();
        (
            FakeSocket {
                rx: client_rx,
                tx: client_tx,
            },
            server_rx,
            server_tx,
        )
    }

    fn test_invocation(device_id: &str) -> InvocationEnvelope {
        InvocationEnvelope {
            protocol_version: "1.0".into(),
            request_id: uuid::Uuid::new_v4(),
            device_id: Some(device_id.into()),
            principal_id: None,
            job_id: None,
            capability: "device.status".into(),
            arguments: json!({}),
            actor: Actor {
                id: "test".into(),
                kind: ActorKind::System,
            },
            session_id: None,
            response_mode: ResponseMode::Compact,
            idempotency_key: None,
            preconditions: vec![],
            expectations: vec![],
        }
    }

    fn invoke_text(route_id: &str, invocation: &InvocationEnvelope) -> String {
        serde_json::to_string(&json!({
            "type": "invoke",
            "routeId": route_id,
            "invocation": invocation,
        }))
        .expect("invoke serializes")
    }

    fn success_envelope(invocation: &InvocationEnvelope) -> ResultEnvelope {
        ResultEnvelope {
            protocol_version: "1.0".into(),
            request_id: invocation.request_id,
            status: ResultStatus::Success,
            data: Some(json!({"ok": true})),
            delta: None,
            error: None,
            verification: VerificationStatus::Verified,
            continuation: None,
            policy: None,
            timing: Timing { duration_ms: 0 },
        }
    }

    /// Policy applier stub for S1 tests: the loop paths it through
    /// without asserting on policy semantics (covered separately).
    fn stub_policy_applier() -> impl FnMut(
        SynchronizedDevicePolicy,
    ) -> std::future::Ready<
        Result<(String, Option<Value>), RelayFailure>,
    > {
        |_policy: SynchronizedDevicePolicy| {
            std::future::ready(Ok((String::from("{\"type\":\"policy_ack\"}"), None)))
        }
    }

    fn no_telemetry() -> impl FnMut() -> std::future::Ready<Option<(Value, Value)>> {
        || std::future::ready(None)
    }

    #[test]
    fn reconnect_backoff_grows_from_base_and_caps_within_restore_budget() {
        let base = Duration::from_secs(2);
        assert_eq!(normal_backoff(base, 0), Duration::from_secs(2));
        assert_eq!(normal_backoff(base, 1), Duration::from_secs(4));
        assert_eq!(normal_backoff(base, 2), Duration::from_secs(5));
        assert_eq!(normal_backoff(base, 100), Duration::from_secs(5));
        // Worst restore after heal: dead detection (20 s) + worst
        // sleep (5 s) + handshake stays inside the 30 s contract.
        assert!(RELAY_DEAD_TIMEOUT + RECONNECT_BACKOFF_CAP < Duration::from_secs(30));
    }

    #[test]
    fn supersede_backoff_starts_long_and_caps_at_one_minute() {
        assert_eq!(supersede_backoff(0), Duration::from_secs(15));
        assert_eq!(supersede_backoff(1), Duration::from_secs(30));
        assert_eq!(supersede_backoff(2), Duration::from_secs(60));
        assert_eq!(supersede_backoff(100), Duration::from_secs(60));
    }

    #[test]
    fn jitter_stays_within_half_to_full_delay() {
        for _ in 0..100 {
            let jittered = apply_jitter(Duration::from_secs(10));
            assert!(
                jittered >= Duration::from_secs(5) && jittered <= Duration::from_secs(10),
                "jitter out of range: {jittered:?}"
            );
        }
    }

    #[test]
    fn healthy_uptime_resets_backoff_counters() {
        assert_eq!(next_counter(7, true), 0);
        assert_eq!(next_counter(7, false), 8);
        assert_eq!(next_counter(u32::MAX, false), u32::MAX);
    }

    #[tokio::test]
    async fn silent_socket_detects_without_browser_probe() {
        let (socket, _server_rx, _server_tx) = fake_pair();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run_loop(
                socket,
                "device-a",
                Duration::from_millis(20),
                Duration::from_millis(60),
                Duration::from_millis(100),
                Duration::from_secs(5),
                Duration::from_secs(3600),
                json!({}),
                |_route_id: String, _invocation: InvocationEnvelope| async move {
                    panic!("silent-socket detection must not dispatch work or probe providers")
                },
                stub_policy_applier(),
                no_telemetry(),
            ),
        )
        .await
        .expect("detection completes within timeout");
        match result {
            Err(RelayFailure::Retryable(message)) => {
                assert!(
                    message.contains("heartbeat"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("silent socket must end Retryable, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn heartbeat_fires_during_genuinely_blocking_invoke() {
        let (socket, mut server_rx, server_tx) = fake_pair();
        let invocation = test_invocation("device-a");
        let loop_handle = tokio::spawn(run_loop(
            socket,
            "device-a",
            Duration::from_millis(20),
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_secs(5),
            Duration::from_secs(3600),
            json!({}),
            move |route_id: String, invocation: InvocationEnvelope| async move {
                // Genuinely long-running and non-cooperative: blocks the OS
                // thread without yielding, unlike `tokio::time::sleep`.
                std::thread::sleep(Duration::from_millis(400));
                (route_id, success_envelope(&invocation))
            },
            stub_policy_applier(),
            no_telemetry(),
        ));
        server_tx
            .send(Ok(Message::Text(
                invoke_text("route-long", &invocation).into(),
            )))
            .expect("server sends invoke");

        let mut pings_seen = 0_u32;
        let mut result_seen = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !(pings_seen >= 2 && result_seen) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, server_rx.recv()).await {
                Ok(Some(Message::Ping(_))) => pings_seen += 1,
                Ok(Some(Message::Text(_))) => result_seen = true,
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        loop_handle.abort();
        assert!(
            pings_seen >= 2,
            "heartbeat must send Pings while a blocking invoke runs, saw {pings_seen}"
        );
        assert!(
            result_seen,
            "ordered result must still arrive after blocking work"
        );
    }

    #[tokio::test]
    async fn healthy_pong_causes_no_reconnect() {
        let (socket, mut server_rx, server_tx) = fake_pair();
        let pings_seen = Arc::new(AtomicUsize::new(0));
        let pings_seen_server = Arc::clone(&pings_seen);
        let responder = tokio::spawn(async move {
            while let Some(message) = server_rx.recv().await {
                if let Message::Ping(payload) = message {
                    pings_seen_server.fetch_add(1, Ordering::SeqCst);
                    let _ = server_tx.send(Ok(Message::Pong(payload)));
                }
            }
        });
        let outcome = tokio::time::timeout(
            Duration::from_millis(250),
            run_loop(
                socket,
                "device-a",
                Duration::from_millis(20),
                Duration::from_millis(100),
                Duration::from_millis(300),
                Duration::from_secs(5),
                Duration::from_secs(3600),
                json!({}),
                |route_id: String, invocation: InvocationEnvelope| async move {
                    (route_id, success_envelope(&invocation))
                },
                stub_policy_applier(),
                no_telemetry(),
            ),
        )
        .await;
        responder.abort();
        assert!(
            outcome.is_err(),
            "healthy Pongs must not trigger reconnect; loop must still be running"
        );
        assert!(
            pings_seen.load(Ordering::SeqCst) >= 2,
            "expected steady Pings with Pong replies"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn queue_full_rejects_per_route_with_conflict() {
        let (socket, mut server_rx, server_tx) = fake_pair();
        let loop_handle = tokio::spawn(run_loop(
            socket,
            "device-a",
            Duration::from_millis(20),
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_secs(5),
            Duration::from_secs(3600),
            json!({}),
            |route_id: String, invocation: InvocationEnvelope| async move {
                std::thread::sleep(Duration::from_millis(500));
                (route_id, success_envelope(&invocation))
            },
            stub_policy_applier(),
            no_telemetry(),
        ));
        for index in 0..(RELAY_PENDING_LIMIT + 2) {
            let invocation = test_invocation("device-a");
            server_tx
                .send(Ok(Message::Text(
                    invoke_text(&format!("route-{index}"), &invocation).into(),
                )))
                .expect("server sends invoke");
        }
        let mut conflict_seen = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !conflict_seen {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, server_rx.recv()).await {
                Ok(Some(Message::Text(text))) => {
                    if text.contains("resource_conflict") {
                        conflict_seen = true;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        loop_handle.abort();
        assert!(
            conflict_seen,
            "overfull bounded queue must reject per-route with resource_conflict"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::similar_names, clippy::too_many_lines)]
    async fn old_generation_result_never_reaches_replacement_connection() {
        // Session 1 receives an invoke whose worker never finishes (held on
        // a future that never resolves). Heartbeat death must fence it: the
        // result is never produced and never delivered anywhere.
        let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let events_s1 = Arc::clone(&events);
        let (socket1, mut server_rx1, server_tx1) = fake_pair();
        let session1 = tokio::spawn(run_loop(
            socket1,
            "device-a",
            Duration::from_millis(20),
            Duration::from_millis(60),
            Duration::from_millis(100),
            Duration::from_secs(5),
            Duration::from_secs(3600),
            json!({}),
            move |route_id: String, _invocation: InvocationEnvelope| {
                let events_s1 = Arc::clone(&events_s1);
                async move {
                    events_s1
                        .lock()
                        .expect("event log")
                        .push(format!("s1-start:{route_id}"));
                    loop {
                        std::future::pending::<()>().await;
                    }
                }
            },
            stub_policy_applier(),
            no_telemetry(),
        ));
        let invocation = test_invocation("device-a");
        server_tx1
            .send(Ok(Message::Text(
                invoke_text("route-old", &invocation).into(),
            )))
            .expect("server sends invoke");
        let outcome = tokio::time::timeout(Duration::from_secs(2), session1)
            .await
            .expect("session 1 ends")
            .expect("session 1 joinable");
        match outcome {
            Err(RelayFailure::Retryable(_)) => {}
            other => panic!("session 1 must die Retryable, got {other:?}"),
        }
        // Drain session 1: Pings only, never a result for route-old.
        let mut s1_texts = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_millis(200), server_rx1.recv()).await {
                Ok(Some(Message::Text(text))) => s1_texts.push(text.to_string()),
                Ok(Some(_)) => {}
                // `None` (session ended, channel closed) or a quiet window
                // both end the drain: buffered frames were already collected
                // above, and no late frame can arrive after close. Looping on
                // `None` instead would spin forever without ever timing out.
                Ok(None) | Err(_) => break,
            }
        }
        assert!(
            s1_texts.is_empty(),
            "dead session must not deliver any result, saw {s1_texts:?}"
        );
        assert_eq!(
            *events.lock().expect("event log"),
            vec!["s1-start:route-old".to_string()],
            "in-flight work started but never completed"
        );

        // Session 2 is the replacement connection. It must only ever see
        // its own routes — nothing from session 1 crosses generations.
        let events_s2 = Arc::clone(&events);
        let (socket2, mut server_rx2, server_tx2) = fake_pair();
        let session2 = tokio::spawn(run_loop(
            socket2,
            "device-a",
            Duration::from_millis(20),
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_secs(5),
            Duration::from_secs(3600),
            json!({}),
            move |route_id: String, invocation: InvocationEnvelope| {
                let events_s2 = Arc::clone(&events_s2);
                async move {
                    events_s2
                        .lock()
                        .expect("event log")
                        .push(format!("s2-exec:{route_id}"));
                    (route_id, success_envelope(&invocation))
                }
            },
            stub_policy_applier(),
            no_telemetry(),
        ));
        let invocation2 = test_invocation("device-a");
        server_tx2
            .send(Ok(Message::Text(
                invoke_text("route-new", &invocation2).into(),
            )))
            .expect("server sends invoke");
        let mut s2_result: Option<String> = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && s2_result.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, server_rx2.recv()).await {
                Ok(Some(Message::Text(text))) => s2_result = Some(text.to_string()),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        session2.abort();
        let result = s2_result.expect("replacement session delivers its own result");
        assert!(
            result.contains("route-new"),
            "replacement session must deliver route-new, saw {result}"
        );
        assert!(
            !result.contains("route-old"),
            "old-generation route must never cross connections, saw {result}"
        );
        let log = events.lock().expect("event log").clone();
        assert!(
            !log.iter().any(|entry| entry == "s1-done"),
            "aborted work must never report completion, log: {log:?}"
        );
        assert!(
            log.iter().all(|entry| entry != "s2-exec:route-old"),
            "replacement session must never execute the old route, log: {log:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn disconnect_fences_result_but_does_not_roll_back_side_effect() {
        // abort() stops delivery of the result; it is NOT a rollback of an
        // already-performed side effect. The effect below fires before the
        // block, so after heartbeat death the effect exists exactly once
        // while no result is ever transmitted. Reconciling that uncertain
        // outcome via idempotency keys is S5 scope, not S1.
        let side_effects = Arc::new(AtomicUsize::new(0));
        let side_effects_worker = Arc::clone(&side_effects);
        let (socket, mut server_rx, server_tx) = fake_pair();
        let session = tokio::spawn(run_loop(
            socket,
            "device-a",
            Duration::from_millis(20),
            Duration::from_millis(60),
            Duration::from_millis(100),
            Duration::from_secs(5),
            Duration::from_secs(3600),
            json!({}),
            move |_route_id: String, _invocation: InvocationEnvelope| {
                let side_effects_worker = Arc::clone(&side_effects_worker);
                async move {
                    side_effects_worker.fetch_add(1, Ordering::SeqCst);
                    loop {
                        std::future::pending::<()>().await;
                    }
                }
            },
            stub_policy_applier(),
            no_telemetry(),
        ));
        let invocation = test_invocation("device-a");
        server_tx
            .send(Ok(Message::Text(
                invoke_text("route-effect", &invocation).into(),
            )))
            .expect("server sends invoke");
        let outcome = tokio::time::timeout(Duration::from_secs(2), session)
            .await
            .expect("session ends")
            .expect("session joinable");
        assert!(
            matches!(outcome, Err(RelayFailure::Retryable(_))),
            "silent session must die Retryable, got {outcome:?}"
        );
        // Grace window: any late delivery would appear here. None must.
        let mut texts = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_millis(300), server_rx.recv()).await {
                Ok(Some(Message::Text(text))) => texts.push(text.to_string()),
                Ok(Some(_)) => {}
                // `None` (session ended, channel closed) or a quiet window
                // both end the drain: buffered frames were already collected
                // above, and no late frame can arrive after close. Looping on
                // `None` instead would spin forever without ever timing out.
                Ok(None) | Err(_) => break,
            }
        }
        assert!(
            texts.is_empty(),
            "fenced result must never be transmitted, saw {texts:?}"
        );
        assert_eq!(
            side_effects.load(Ordering::SeqCst),
            1,
            "the side effect already happened exactly once and is not rolled back"
        );
    }

    #[test]
    fn auth_401_403_are_fatal_others_retryable() {
        for status in [401_u16, 403_u16] {
            let response = tokio_tungstenite::tungstenite::http::Response::builder()
                .status(status)
                .body(None::<Vec<u8>>)
                .expect("response builds");
            match classify_connect_error(&WebSocketError::Http(Box::new(response))) {
                RelayFailure::AuthFatal(message) => {
                    assert!(
                        message.contains(&status.to_string()),
                        "fatal message must name the status, saw {message}"
                    );
                }
                other => {
                    panic!("HTTP {status} must be AuthFatal, got {other:?}")
                }
            }
        }
        let response = tokio_tungstenite::tungstenite::http::Response::builder()
            .status(500_u16)
            .body(None::<Vec<u8>>)
            .expect("response builds");
        assert!(
            matches!(
                classify_connect_error(&WebSocketError::Http(Box::new(response))),
                RelayFailure::Retryable(_)
            ),
            "HTTP 500 must stay retryable"
        );
        assert!(
            matches!(
                classify_connect_error(&WebSocketError::ConnectionClosed),
                RelayFailure::Retryable(_)
            ),
            "transport errors must stay retryable"
        );
    }

    /// One-shot HTTP server on std net (no tokio net feature required):
    /// accepts a single connection, ignores the upgrade request, answers
    /// with the given status, then exits.
    fn http_status_server_once(status: u16) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback listener binds");
        let port = listener.local_addr().expect("port known").port();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buffer = [0_u8; 8192];
            let _ = stream.read(&mut buffer);
            let reason = match status {
                401 => "Unauthorized",
                403 => "Forbidden",
                _ => "Error",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        port
    }

    fn test_runtime() -> Arc<AgentRuntime> {
        Arc::new(AgentRuntime::new(Vec::new(), None, None, None).expect("test runtime builds"))
    }

    fn loopback_config(port: u16) -> RelayConfig {
        RelayConfig {
            url: format!("ws://127.0.0.1:{port}/device"),
            device_id: "device-a".into(),
            credential: "test-credential-0123456789".into(),
            allow_insecure_localhost: true,
            tls_connector: None,
            reconnect_delay: Duration::from_millis(50),
            probe_interval: Duration::from_secs(3600),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn http_401_reaches_fatal_without_retry() {
        let port = http_status_server_once(401);
        let runtime = test_runtime();
        let config = loopback_config(port);
        // Connect level: the handshake failure maps to Fatal.
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            connect_and_run_with_timing(
                Arc::clone(&runtime),
                &config,
                Duration::from_millis(20),
                Duration::from_millis(60),
                Duration::from_millis(100),
                Duration::from_secs(5),
            ),
        )
        .await
        .expect("connect attempt finishes");
        match outcome {
            Err(RelayFailure::AuthFatal(message)) => {
                assert!(
                    message.contains("401"),
                    "fatal must name 401, saw {message}"
                );
            }
            other => panic!("HTTP 401 must be AuthFatal, got {other:?}"),
        }
        // Serve level: AuthFatal terminates the loop — serve returns instead
        // of retrying forever. The timeout would elapse on a retry loop.
        let port = http_status_server_once(401);
        let config = loopback_config(port);
        let outcome = tokio::time::timeout(Duration::from_secs(10), serve(runtime, config)).await;
        match outcome {
            Ok(Err(error)) => {
                assert!(error.is_auth_fatal(), "401 serve error must be auth-fatal");
                assert!(
                    error.message().contains("401"),
                    "serve error must name 401, saw {}",
                    error.message()
                );
            }
            Ok(Ok(())) => panic!("serve must fail on 401, not succeed"),
            Err(elapsed) => panic!("serve retried on fatal 401 instead of terminating ({elapsed})"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn byte_cap_saturates_across_frames_with_truthful_rejection() {
        // Five ~900 KiB frames fit (one in the worker, four queued) under
        // the 4 MiB queued-bytes cap while the worker is held; the sixth
        // frame exceeds it and must be rejected per-route with its own
        // request_id — never silently dropped, never attributed to another
        // route.
        let (socket, mut server_rx, server_tx) = fake_pair();
        let loop_handle = tokio::spawn(run_loop(
            socket,
            "device-a",
            Duration::from_millis(20),
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_secs(5),
            Duration::from_secs(3600),
            json!({}),
            |_route_id: String, _invocation: InvocationEnvelope| async move {
                loop {
                    std::future::pending::<()>().await;
                }
            },
            stub_policy_applier(),
            no_telemetry(),
        ));
        let pad = "x".repeat(900 * 1024);
        let mut rejected_request_id: Option<String> = None;
        for index in 0..6 {
            let mut invocation = test_invocation("device-a");
            invocation.arguments = serde_json::json!({ "pad": pad.clone() });
            if index == 5 {
                rejected_request_id = Some(invocation.request_id.to_string());
            }
            server_tx
                .send(Ok(Message::Text(
                    invoke_text(&format!("route-b{index}"), &invocation).into(),
                )))
                .expect("server sends invoke");
        }
        let expected_request_id = rejected_request_id.expect("rejected request id recorded");
        let mut pings_seen = 0_u32;
        let mut conflicts: Vec<serde_json::Value> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, server_rx.recv()).await {
                Ok(Some(Message::Ping(_))) => pings_seen += 1,
                Ok(Some(Message::Text(text))) => {
                    let value: serde_json::Value =
                        serde_json::from_str(text.as_str()).expect("result parses");
                    if value
                        .pointer("/result/error/code")
                        .and_then(serde_json::Value::as_str)
                        == Some("resource_conflict")
                    {
                        conflicts.push(value);
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
            if pings_seen >= 2 && !conflicts.is_empty() {
                break;
            }
        }
        loop_handle.abort();
        assert!(
            pings_seen >= 2,
            "heartbeat must continue while the byte cap is saturated, saw {pings_seen} pings"
        );
        assert_eq!(
            conflicts.len(),
            1,
            "exactly one frame must be rejected, saw {}",
            conflicts.len()
        );
        let conflict = &conflicts[0];
        assert_eq!(
            conflict
                .pointer("/routeId")
                .and_then(serde_json::Value::as_str),
            Some("route-b5"),
            "rejection must name the over-cap route, saw {conflict}"
        );
        assert_eq!(
            conflict
                .pointer("/result/request_id")
                .and_then(serde_json::Value::as_str),
            Some(expected_request_id.as_str()),
            "rejection must carry the rejected invoke's own request_id"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(
        clippy::too_many_lines,
        reason = "One end-to-end fixture verifies expiry and non-execution together"
    )]
    async fn expired_queue_items_are_rejected_never_executed() {
        // route-first holds the single worker on a release gate.
        // route-expired must settle while the worker is still held, not
        // merely when dispatch eventually becomes possible. Only after
        // receiving the rejection do we allow route-first to complete.
        let executed = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let executed_worker = Arc::clone(&executed);
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(Some(release_rx)));
        let (socket, mut server_rx, server_tx) = fake_pair();
        let loop_handle = tokio::spawn(run_loop(
            socket,
            "device-a",
            Duration::from_millis(20),
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_millis(100),
            Duration::from_secs(3600),
            json!({}),
            move |route_id: String, invocation: InvocationEnvelope| {
                let executed_worker = Arc::clone(&executed_worker);
                let release_rx = Arc::clone(&release_rx);
                async move {
                    executed_worker.lock().expect("log").push(route_id.clone());
                    if route_id == "route-first" {
                        let receiver = release_rx
                            .lock()
                            .expect("gate")
                            .take()
                            .expect("release gate present");
                        let _ = receiver.await;
                    }
                    (route_id, success_envelope(&invocation))
                }
            },
            stub_policy_applier(),
            no_telemetry(),
        ));
        let first = test_invocation("device-a");
        server_tx
            .send(Ok(Message::Text(invoke_text("route-first", &first).into())))
            .expect("server sends first");
        // Let route-first reach the worker before queueing the second.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let expired = test_invocation("device-a");
        let expired_request_id = expired.request_id.to_string();
        server_tx
            .send(Ok(Message::Text(
                invoke_text("route-expired", &expired).into(),
            )))
            .expect("server sends expired");
        // The original test released the gate before reading the result,
        // masking head-of-line blocking. Require an actual result first.
        let first_response = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match server_rx.recv().await {
                    Some(Message::Text(text)) => break text.to_string(),
                    Some(Message::Ping(payload)) => {
                        server_tx.send(Ok(Message::Pong(payload))).expect("pong");
                    }
                    Some(_) => {}
                    None => panic!("socket closed before queue expiry response"),
                }
            }
        })
        .await;
        // Always release the active worker, including on a failing baseline.
        release_tx.send(()).expect("release gate opens");
        let first_response = match first_response {
            Ok(response) => response,
            Err(error) => {
                loop_handle.abort();
                panic!("expired route must settle before active worker is released: {error}");
            }
        };
        assert!(
            first_response.contains("route-expired"),
            "first reply must reject expired queued route: {first_response}"
        );
        let mut texts: Vec<String> = vec![first_response];
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && texts.len() < 2 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, server_rx.recv()).await {
                Ok(Some(Message::Text(text))) => texts.push(text.to_string()),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        loop_handle.abort();
        assert_eq!(texts.len(), 2, "both routes must settle, saw {texts:?}");
        let expired_text = texts
            .iter()
            .find(|text| text.contains("route-expired"))
            .expect("expired route settles");
        let value: serde_json::Value = serde_json::from_str(expired_text).expect("result parses");
        assert_eq!(
            value
                .pointer("/result/error/code")
                .and_then(serde_json::Value::as_str),
            Some("resource_conflict"),
            "expired wait must reject truthfully, saw {value}"
        );
        assert_eq!(
            value
                .pointer("/result/request_id")
                .and_then(serde_json::Value::as_str),
            Some(expired_request_id.as_str()),
            "expired rejection must carry its own request_id"
        );
        // Grace window: a delayed execution would appear in the log. None must.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            *executed.lock().expect("log"),
            vec!["route-first".to_string()],
            "expired item must never reach the executor, even late"
        );
    }

    #[tokio::test]
    async fn reports_measured_silent_socket_detection_time() {
        // Production ratios at 1:100 (interval 5 s, suspect 15 s, dead
        // 20 s become 50/150/200 ms). Detection must land at or just past
        // the dead bound — bounded, not instant (no false trip) and not
        // hanging (fault-matrix row 2 goes from "hangs forever" to timed).
        let (socket, _server_rx, _server_tx) = fake_pair();
        let started = Instant::now();
        let outcome = run_loop(
            socket,
            "device-a",
            Duration::from_millis(50),
            Duration::from_millis(150),
            Duration::from_millis(200),
            Duration::from_secs(5),
            Duration::from_secs(3600),
            json!({}),
            |_route_id: String, _invocation: InvocationEnvelope| async move {
                panic!("measurement needs no executor: silence alone must trip death")
            },
            stub_policy_applier(),
            no_telemetry(),
        )
        .await;
        let elapsed_ms = started.elapsed().as_millis();
        eprintln!("measured silent-socket detection: {elapsed_ms} ms (dead bound 200 ms)");
        assert!(
            matches!(outcome, Err(RelayFailure::Retryable(_))),
            "silence must end Retryable, got {outcome:?}"
        );
        assert!(
            (150..2_000).contains(&elapsed_ms),
            "detection must respect the dead bound, took {elapsed_ms} ms"
        );
    }

    #[test]
    fn heartbeat_independent_under_production_runtime_shape() {
        // main.rs runs #[tokio::main] with defaults: multi-thread
        // scheduler, worker threads sized to available parallelism, all
        // drivers enabled. Rebuild that shape explicitly instead of relying
        // on the harness runtime, and repeat the blocking-invoke proof.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("production-shaped runtime builds");
        runtime.block_on(async {
            let (socket, mut server_rx, server_tx) = fake_pair();
            let invocation = test_invocation("device-a");
            let loop_handle = tokio::spawn(run_loop(
                socket,
                "device-a",
                Duration::from_millis(20),
                Duration::from_secs(5),
                Duration::from_secs(10),
                Duration::from_secs(5),
                Duration::from_secs(3600),
                json!({}),
                move |route_id: String, invocation: InvocationEnvelope| async move {
                    // Non-cooperative block on a pool thread, as a slow
                    // provider would under the production scheduler.
                    std::thread::sleep(Duration::from_millis(500));
                    (route_id, success_envelope(&invocation))
                },
                stub_policy_applier(),
                no_telemetry(),
            ));
            server_tx
                .send(Ok(Message::Text(
                    invoke_text("route-prod", &invocation).into(),
                )))
                .expect("server sends invoke");
            let mut pings_seen = 0_u32;
            let mut result_seen = false;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && !(pings_seen >= 2 && result_seen) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match tokio::time::timeout(remaining, server_rx.recv()).await {
                    Ok(Some(Message::Ping(_))) => pings_seen += 1,
                    Ok(Some(Message::Text(_))) => result_seen = true,
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            loop_handle.abort();
            assert!(
                pings_seen >= 2,
                "production scheduler: heartbeat must outlive blocking work, saw {pings_seen}"
            );
            assert!(
                result_seen,
                "production scheduler: ordered result must still arrive"
            );
        });
    }

    #[test]
    fn policy_sync_inbound_message_deserializes_universal_owner_policy() {
        let message = json!({
            "type": "policy_sync",
            "policy": {
                "device_id": "Leno",
                "owner_account_id": "account-a",
                "owner_principal_id": "human:account-a",
                "revision": 3,
                "updated_at_ms": 1_700_000_000_000_u64,
                "updated_by": "human:account-a",
                "reason": "Grant universal access",
                "emergency_lockdown": false,
                "owner_policy": {
                    "principal_id": "human:account-a",
                    "role": "owner",
                    "profile_id": "universal",
                    "universal_permissions": true,
                    "allowed_families": ["device", "files", "process", "browser", "desktop", "batch"],
                    "denied_families": [],
                    "allowed_capabilities": [],
                    "denied_capabilities": [],
                    "allowed_roots": [],
                    "allow_destructive": true
                },
                "operator_policies": {}
            }
        });

        let parsed: RelayInbound = serde_json::from_value(message).unwrap();
        match parsed {
            RelayInbound::PolicySync { policy } => {
                assert_eq!(policy.device_id, "Leno");
                assert_eq!(policy.revision, 3);
                assert!(policy.owner_policy.universal_permissions);
            }
            RelayInbound::Invoke { .. } => panic!("expected PolicySync"),
        }
    }

    /// Drives raw relay text through the production inbound path
    /// (parse, then apply), as the session loop does.
    fn apply_inbound_text(
        runtime: &AgentRuntime,
        device_id: &str,
        raw: &str,
    ) -> (String, Option<Value>) {
        match parse_inbound(raw).expect("policy_sync parses") {
            RelayInbound::PolicySync { policy } => apply_policy_sync(runtime, device_id, policy)
                .expect("policy_sync applies to an ack"),
            RelayInbound::Invoke { .. } => panic!("expected PolicySync"),
        }
    }

    #[tokio::test]
    async fn stale_policy_sync_returns_failed_policy_ack_with_current_revision() {
        use tether_core::{SynchronizedDevicePolicy, ToolFamily};

        let runtime =
            Arc::new(AgentRuntime::new(vec![std::env::temp_dir()], None, None, None).unwrap());
        let rev1 =
            SynchronizedDevicePolicy::universal_for_owner("Leno", "account-a", "human:account-a");
        let mut rev2 = rev1.clone();
        rev2.revision = 2;
        rev2.emergency_lockdown = true;
        rev2.owner_policy
            .denied_families
            .insert(ToolFamily::Process);
        runtime.apply_synchronized_policy(rev2.clone()).unwrap();

        let stale_payload = json!({
            "type": "policy_sync",
            "policy": rev1,
        });
        let raw = serde_json::to_string(&stale_payload).unwrap();
        let (reply_text, reported_capabilities) = apply_inbound_text(&runtime, "Leno", &raw);
        assert_eq!(reported_capabilities, None);
        let reply: serde_json::Value = serde_json::from_str(&reply_text).unwrap();
        assert_eq!(reply["type"], "policy_ack");
        assert_eq!(reply["deviceId"], "Leno");
        assert_eq!(reply["revision"], 1);
        assert_eq!(reply["currentRevision"], 2);
        assert_eq!(reply["applied"], false);
        assert!(reply["error"].as_str().is_some());

        // Re-delivery of the accepted revision must expose exactly the
        // capability snapshot sent in its successful ACK.
        let accepted = json!({"type": "policy_sync", "policy": rev2});
        let raw = serde_json::to_string(&accepted).unwrap();
        let (reply_text, reported_capabilities) = apply_inbound_text(&runtime, "Leno", &raw);
        let reply: serde_json::Value = serde_json::from_str(&reply_text).unwrap();
        assert_eq!(reply["applied"], true);
        assert_eq!(reported_capabilities, Some(reply["capabilities"].clone()));
        assert!(reply["capabilities"].is_object());
    }

    // Ephemeral localhost test certificates (EC P-256, valid 2026-2126) for custom CA verification tests.
    const TEST_CA_A_PEM: &str = "-----BEGIN CERTIFICATE-----\n\
MIIBwjCCAWegAwIBAgIUGTzA9sn/9iQdoGOsqEw8HCGqHu0wCgYIKoZIzj0EAwIw\n\
LTErMCkGA1UEAwwiVGV0aGVycGxhbmUgU3RhZ2luZyBGaXh0dXJlIFJvb3QgQTAg\n\
Fw0yNjExMTgwMDU5NDRaGA8yMTI2MTAyNTAwNTk0NFowLTErMCkGA1UEAwwiVGV0\n\
aGVycGxhbmUgU3RhZ2luZyBGaXh0dXJlIFJvb3QgQTBZMBMGByqGSM49AgEGCCqG\n\
SM49AwEHA0IABEouItx7LLIWOx7mzrRTOQVWRyIj3SYNcva9DPVG+wc+KLVzMmfU\n\
Zr5VDSVUBvgankl4tvMMTdMyhhWIvlACGB2jYzBhMB0GA1UdDgQWBBQos44yE9AI\n\
e8tbLN4w5zXg+nswvzAfBgNVHSMEGDAWgBQos44yE9AIe8tbLN4w5zXg+nswvzAP\n\
BgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIBBjAKBggqhkjOPQQDAgNJADBG\n\
AiEApN3TC4Y8yNUxfwhWL28tT3gtDFFRR4BB7vDzSpsbvJECIQCVeFqLanu6KXk6\n\
SIz9ptunBcJNQTkMIfPdPTwF6ehHlw==\n\
-----END CERTIFICATE-----\n";

    const TEST_CA_B_PEM: &str = "-----BEGIN CERTIFICATE-----\n\
MIIBwjCCAWegAwIBAgIUEJ9Pe3WR4ChWs2RvSYrHKmdzXPEwCgYIKoZIzj0EAwIw\n\
LTErMCkGA1UEAwwiVGV0aGVycGxhbmUgU3RhZ2luZyBGaXh0dXJlIFJvb3QgQjAg\n\
Fw0yNjExMTgwMDU5NDRaGA8yMTI2MTAyNTAwNTk0NFowLTErMCkGA1UEAwwiVGV0\n\
aGVycGxhbmUgU3RhZ2luZyBGaXh0dXJlIFJvb3QgQjBZMBMGByqGSM49AgEGCCqG\n\
SM49AwEHA0IABOc0GDcaH/CnF6agX4tehBNZqd4aTHnkIwdOv+N5XUFnl/yiXeEr\n\
YR4f31/81n9GPmBPeh8CoM+7Ww5xk9Gs85CjYzBhMB0GA1UdDgQWBBQwtAwztG1/\n\
UcIlJ+hLutrSbUqYbDAfBgNVHSMEGDAWgBQwtAwztG1/UcIlJ+hLutrSbUqYbDAP\n\
BgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIBBjAKBggqhkjOPQQDAgNJADBG\n\
AiEA5Ah/oPSTqmk+M2jc3Vg8j1U9RlVB0LarBGC5oLqPw6wCIQDJmn9gOSxMTvup\n\
TsVWcXw2jdfw2GrmMaUgNd1mqJd04g==\n\
-----END CERTIFICATE-----\n";

    const TEST_LEAF_A_DER: &[u8] = &[
        0x30, 0x82, 0x01, 0xd9, 0x30, 0x82, 0x01, 0x7e, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14,
        0x06, 0x39, 0xb5, 0x46, 0x65, 0xcb, 0xbe, 0x57, 0xbc, 0xb2, 0x23, 0xf7, 0xf1, 0xd7, 0x18,
        0x0e, 0xd8, 0x52, 0xe4, 0x49, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04,
        0x03, 0x02, 0x30, 0x2d, 0x31, 0x2b, 0x30, 0x29, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x22,
        0x54, 0x65, 0x74, 0x68, 0x65, 0x72, 0x70, 0x6c, 0x61, 0x6e, 0x65, 0x20, 0x53, 0x74, 0x61,
        0x67, 0x69, 0x6e, 0x67, 0x20, 0x46, 0x69, 0x78, 0x74, 0x75, 0x72, 0x65, 0x20, 0x52, 0x6f,
        0x6f, 0x74, 0x20, 0x41, 0x30, 0x20, 0x17, 0x0d, 0x32, 0x36, 0x31, 0x31, 0x31, 0x38, 0x30,
        0x30, 0x35, 0x39, 0x34, 0x34, 0x5a, 0x18, 0x0f, 0x32, 0x31, 0x32, 0x36, 0x31, 0x30, 0x32,
        0x35, 0x30, 0x30, 0x35, 0x39, 0x34, 0x34, 0x5a, 0x30, 0x14, 0x31, 0x12, 0x30, 0x10, 0x06,
        0x03, 0x55, 0x04, 0x03, 0x0c, 0x09, 0x31, 0x32, 0x37, 0x2e, 0x30, 0x2e, 0x30, 0x2e, 0x31,
        0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0xe3, 0xde, 0x65,
        0xe7, 0x84, 0x62, 0x28, 0x8d, 0xd3, 0xd7, 0xfe, 0xc9, 0x7a, 0x05, 0x39, 0xd0, 0xfb, 0xf0,
        0x41, 0x53, 0x66, 0x7f, 0xa2, 0x65, 0x12, 0xed, 0x18, 0x1e, 0xe4, 0x75, 0x89, 0xc1, 0x36,
        0xf2, 0xba, 0x90, 0x7f, 0x36, 0x72, 0x00, 0xcd, 0xe2, 0x9d, 0x68, 0xc6, 0x5c, 0x7f, 0x2b,
        0xa3, 0x85, 0x19, 0x44, 0x5b, 0xa6, 0x49, 0xe6, 0x9c, 0xd5, 0xe6, 0xac, 0x86, 0x51, 0xfc,
        0xcc, 0xa3, 0x81, 0x92, 0x30, 0x81, 0x8f, 0x30, 0x0c, 0x06, 0x03, 0x55, 0x1d, 0x13, 0x01,
        0x01, 0xff, 0x04, 0x02, 0x30, 0x00, 0x30, 0x0e, 0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01,
        0xff, 0x04, 0x04, 0x03, 0x02, 0x05, 0xa0, 0x30, 0x13, 0x06, 0x03, 0x55, 0x1d, 0x25, 0x04,
        0x0c, 0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01, 0x30, 0x1a,
        0x06, 0x03, 0x55, 0x1d, 0x11, 0x04, 0x13, 0x30, 0x11, 0x87, 0x04, 0x7f, 0x00, 0x00, 0x01,
        0x82, 0x09, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x30, 0x1d, 0x06, 0x03,
        0x55, 0x1d, 0x0e, 0x04, 0x16, 0x04, 0x14, 0x00, 0x35, 0x48, 0x3a, 0xb0, 0x93, 0xa0, 0x88,
        0x78, 0x9c, 0x91, 0x87, 0xca, 0x1f, 0x7a, 0x07, 0x48, 0x37, 0x53, 0x20, 0x30, 0x1f, 0x06,
        0x03, 0x55, 0x1d, 0x23, 0x04, 0x18, 0x30, 0x16, 0x80, 0x14, 0x28, 0xb3, 0x8e, 0x32, 0x13,
        0xd0, 0x08, 0x7b, 0xcb, 0x5b, 0x2c, 0xde, 0x30, 0xe7, 0x35, 0xe0, 0xfa, 0x7b, 0x30, 0xbf,
        0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x49, 0x00,
        0x30, 0x46, 0x02, 0x21, 0x00, 0x8b, 0xe3, 0xd2, 0xb1, 0x39, 0x93, 0x38, 0x4f, 0x6c, 0x46,
        0x41, 0xe6, 0x54, 0x46, 0xb0, 0xb1, 0x65, 0x88, 0x7a, 0x8f, 0xc2, 0x0a, 0x2f, 0x77, 0x5e,
        0x48, 0x91, 0x7e, 0xc5, 0x98, 0xf5, 0x44, 0x02, 0x21, 0x00, 0xdb, 0x8a, 0x73, 0xb1, 0x9a,
        0x72, 0x7e, 0xe9, 0xd3, 0xea, 0x4d, 0x82, 0x61, 0x2e, 0xb8, 0xe1, 0xac, 0xe4, 0x05, 0x15,
        0xc9, 0x77, 0xd5, 0x81, 0xd0, 0xf4, 0x20, 0x92, 0xa4, 0x24, 0xb7, 0xbd,
    ];

    const TEST_LEAF_A_KEY_PKCS8_DER: &[u8] = &[
        0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d,
        0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x6d, 0x30,
        0x6b, 0x02, 0x01, 0x01, 0x04, 0x20, 0x2a, 0x35, 0x5e, 0x1a, 0xc3, 0xce, 0x84, 0xa4, 0x1c,
        0x46, 0x4c, 0xe2, 0x73, 0x45, 0x79, 0x06, 0xd0, 0xcb, 0xb2, 0x7e, 0x40, 0xce, 0xaf, 0xce,
        0x80, 0x47, 0x4a, 0xd3, 0x39, 0xcb, 0x54, 0x07, 0xa1, 0x44, 0x03, 0x42, 0x00, 0x04, 0xe3,
        0xde, 0x65, 0xe7, 0x84, 0x62, 0x28, 0x8d, 0xd3, 0xd7, 0xfe, 0xc9, 0x7a, 0x05, 0x39, 0xd0,
        0xfb, 0xf0, 0x41, 0x53, 0x66, 0x7f, 0xa2, 0x65, 0x12, 0xed, 0x18, 0x1e, 0xe4, 0x75, 0x89,
        0xc1, 0x36, 0xf2, 0xba, 0x90, 0x7f, 0x36, 0x72, 0x00, 0xcd, 0xe2, 0x9d, 0x68, 0xc6, 0x5c,
        0x7f, 0x2b, 0xa3, 0x85, 0x19, 0x44, 0x5b, 0xa6, 0x49, 0xe6, 0x9c, 0xd5, 0xe6, 0xac, 0x86,
        0x51, 0xfc, 0xcc,
    ];

    async fn spawn_test_wss_server() -> (
        u16,
        tokio::sync::mpsc::UnboundedReceiver<String>,
        tokio::task::JoinHandle<()>,
    ) {
        use futures_util::StreamExt;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::sync::Arc;
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(TEST_LEAF_A_DER.to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(TEST_LEAF_A_KEY_PKCS8_DER.to_vec())),
        )
        .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (hello_tx, hello_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let hello_tx = hello_tx.clone();
                tokio::spawn(async move {
                    let Ok(tls_stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tls_stream).await else {
                        return;
                    };
                    if let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(txt))) =
                        ws.next().await
                    {
                        let _ = hello_tx.send(txt.to_string());
                    }
                    let _ = ws.close(None).await;
                });
            }
        });

        (port, hello_rx, server_task)
    }

    #[tokio::test]
    async fn custom_relay_ca_cert_connects_to_staging_wss_while_untrusted_fails_closed() {
        use uuid::Uuid;

        let dir =
            std::env::temp_dir().join(format!("tetherplane-relay-ca-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ca_a_path = dir.join("ca-a.crt");
        let ca_b_path = dir.join("ca-b.crt");
        let empty_path = dir.join("empty.crt");
        let invalid_path = dir.join("invalid.crt");
        let missing_path = dir.join("missing.crt");
        std::fs::write(&ca_a_path, TEST_CA_A_PEM).unwrap();
        std::fs::write(&ca_b_path, TEST_CA_B_PEM).unwrap();
        std::fs::write(&empty_path, b"not a pem certificate\n").unwrap();
        std::fs::write(
            &invalid_path,
            b"-----BEGIN CERTIFICATE-----\n!!!not-base64!!!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();

        let (port, mut hello_rx, server_task) = spawn_test_wss_server().await;
        let runtime =
            Arc::new(AgentRuntime::new(vec![std::env::temp_dir()], None, None, None).unwrap());
        let wss_url = format!("wss://127.0.0.1:{port}/device");

        // 1. Default system/webpki roots MUST reject our private staging CA A.
        let default_res = connect_and_run(
            Arc::clone(&runtime),
            &RelayConfig {
                url: wss_url.clone(),
                device_id: "staging-win-01".into(),
                credential: "staging-device-credential-secret".into(),
                allow_insecure_localhost: false,
                tls_connector: load_tls_connector(None).unwrap(),
                reconnect_delay: Duration::from_secs(1),
                probe_interval: Duration::from_secs(1),
            },
        )
        .await;
        assert!(
            default_res.is_err(),
            "custom staging CA must fail without --relay-ca-cert"
        );

        // 2. Providing matching CA A MUST succeed the TLS handshake + WebSocket upgrade and send device_hello.
        let custom_connector =
            load_tls_connector(Some(&ca_a_path)).expect("valid custom CA PEM must load cleanly");
        assert!(
            custom_connector.is_some(),
            "custom CA path must construct explicit TLS connector"
        );
        let ok_res = connect_and_run(
            Arc::clone(&runtime),
            &RelayConfig {
                url: wss_url.clone(),
                device_id: "staging-win-01".into(),
                credential: "staging-device-credential-secret".into(),
                allow_insecure_localhost: false,
                tls_connector: custom_connector,
                reconnect_delay: Duration::from_secs(1),
                probe_interval: Duration::from_secs(1),
            },
        )
        .await;
        assert!(
            ok_res.is_ok(),
            "WSS connection with matching --relay-ca-cert must succeed cleanly, got: {ok_res:?}"
        );
        let hello = tokio::time::timeout(Duration::from_secs(2), hello_rx.recv())
            .await
            .expect("server must receive device_hello over WSS")
            .expect("device_hello payload missing");
        let parsed_hello: serde_json::Value = serde_json::from_str(&hello).unwrap();
        assert_eq!(parsed_hello["type"], "device_hello");
        assert_eq!(parsed_hello["deviceId"], "staging-win-01");
        assert_eq!(
            parsed_hello["heartbeatVersion"], 1,
            "integrated agent must negotiate the heartbeat protocol"
        );
        assert_eq!(parsed_hello["appliedPolicyRevision"], 0);
        assert!(parsed_hello["capabilities"].is_object());
        assert!(parsed_hello["status"].is_object());

        // 3. Mismatched CA B MUST fail closed against CA A's server certificate.
        let wrong_connector = load_tls_connector(Some(&ca_b_path)).unwrap();
        let wrong_res = connect_and_run(
            Arc::clone(&runtime),
            &RelayConfig {
                url: wss_url,
                device_id: "staging-win-01".into(),
                credential: "staging-device-credential-secret".into(),
                allow_insecure_localhost: false,
                tls_connector: wrong_connector,
                reconnect_delay: Duration::from_secs(1),
                probe_interval: Duration::from_secs(1),
            },
        )
        .await;
        assert!(
            wrong_res.is_err(),
            "wrong custom CA B must reject server signed by CA A"
        );

        // 4. Unreadable, empty, or malformed CA PEM files must fail closed.
        assert!(load_tls_connector(Some(&missing_path)).is_err());
        assert!(load_tls_connector(Some(&empty_path)).is_err());
        assert!(load_tls_connector(Some(&invalid_path)).is_err());

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn relay_ping_nonce_is_echoed_during_blocking_invoke() {
        // The negotiated heartbeat (heartbeatVersion=1) requires the
        // agent to echo the relay's Ping nonce promptly — even while a
        // long invoke occupies the worker. A delayed echo lets the relay
        // retire a healthy socket.
        let (socket, mut server_rx, server_tx) = fake_pair();
        let invocation = test_invocation("device-a");
        let loop_handle = tokio::spawn(run_loop(
            socket,
            "device-a",
            Duration::from_secs(5),
            Duration::from_secs(15),
            Duration::from_secs(20),
            Duration::from_secs(5),
            Duration::from_secs(3600),
            json!({}),
            move |route_id: String, invocation: InvocationEnvelope| async move {
                std::thread::sleep(Duration::from_millis(500));
                (route_id, success_envelope(&invocation))
            },
            stub_policy_applier(),
            no_telemetry(),
        ));
        server_tx
            .send(Ok(Message::Text(
                invoke_text("route-block", &invocation).into(),
            )))
            .expect("server sends invoke");
        // Let the blocking invoke reach the worker first.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let nonce = b"relay-nonce-9f3c".to_vec();
        server_tx
            .send(Ok(Message::Ping(nonce.clone().into())))
            .expect("server sends ping");

        let started = Instant::now();
        let mut echoed: Option<Vec<u8>> = None;
        let deadline = Duration::from_millis(400);
        while started.elapsed() < deadline && echoed.is_none() {
            let remaining = deadline.saturating_sub(started.elapsed());
            match tokio::time::timeout(remaining, server_rx.recv()).await {
                Ok(Some(Message::Pong(payload))) => echoed = Some(payload.to_vec()),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        loop_handle.abort();
        assert_eq!(
            echoed,
            Some(nonce),
            "relay Ping nonce must be echoed promptly during blocking work"
        );
    }

    #[test]
    fn readiness_freshness_telemetry_cadence_preserves_semantic_changes() {
        let previous = json!({"providers":[{"namespace":"filesystem","state":"ready","observed_at":1,"operations":["read"]}],"policy_revision":1});
        let mut current = previous.clone();
        current["providers"][0]["observed_at"] = json!(2);
        assert!(!readiness_telemetry_due(
            &previous,
            &current,
            Duration::from_secs(1)
        ));
        assert!(readiness_telemetry_due(
            &previous,
            &current,
            Duration::from_secs(10)
        ));
        current["providers"][0]["state"] = json!("degraded");
        assert!(readiness_telemetry_due(&previous, &current, Duration::ZERO));
        current = previous.clone();
        current["policy_revision"] = json!(2);
        assert!(readiness_telemetry_due(&previous, &current, Duration::ZERO));
        current = previous.clone();
        current["providers"][0]["operations"] = json!([]);
        assert!(readiness_telemetry_due(&previous, &current, Duration::ZERO));
    }

    #[tokio::test]
    async fn readiness_freshness_idle_snapshot_is_republished() {
        let (socket, mut server_rx, _server_tx) = fake_pair();
        let baseline = json!({"providers":[{"namespace":"filesystem","state":"ready","observed_at":1,"operations":["read"]}]});
        let expected = baseline.clone();
        let polled = baseline.clone();
        let handle = tokio::spawn(run_loop(
            socket,
            "device-a",
            Duration::from_secs(30),
            Duration::from_secs(45),
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::from_millis(100),
            baseline,
            |route_id: String, invocation: InvocationEnvelope| async move {
                (route_id, success_envelope(&invocation))
            },
            |_policy: SynchronizedDevicePolicy| async {
                Err(RelayFailure::Retryable("unexpected policy sync".into()))
            },
            move || {
                let caps = polled.clone();
                async move { Some((json!({"uptime_ms": 1}), caps)) }
            },
        ));
        let frame = tokio::time::timeout(Duration::from_secs(13), server_rx.recv()).await;
        handle.abort();
        let Some(Message::Text(payload)) = frame.expect("idle telemetry deadline") else {
            panic!("missing idle telemetry frame");
        };
        let value: Value = serde_json::from_str(payload.as_str()).unwrap();
        assert_eq!(value["type"], json!("device_telemetry"));
        assert_eq!(value["capabilities"], expected);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn policy_ack_updates_telemetry_baseline_and_changes_send_once() {
        // The ack-published capability snapshot becomes the telemetry
        // baseline (no redundant telemetry for it); only a later change
        // sends exactly one device_telemetry frame.
        let (socket, mut server_rx, server_tx) = fake_pair();
        let hello_caps = json!({"providers": [], "marker": "hello"});
        let ack_caps = json!({"providers": [], "marker": "ack"});
        let changed_caps = json!({"providers": [], "marker": "changed"});
        let expected_caps = changed_caps.clone();
        // The poller keys off the ack (not a fixed script) so probe ticks
        // landing before the ack are harmless repeats of the baseline.
        let acked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acked_worker = Arc::clone(&acked);
        let ack_caps_worker = ack_caps.clone();
        let apply_policy = move |_policy: SynchronizedDevicePolicy| {
            let caps = ack_caps_worker.clone();
            let acked = Arc::clone(&acked_worker);
            async move {
                acked.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok((
                    String::from("{\"type\":\"policy_ack\",\"applied\":true}"),
                    Some(caps),
                ))
            }
        };
        let polls_after_ack = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let polls_worker = Arc::clone(&polls_after_ack);
        let poll_telemetry = move || {
            let acked = Arc::clone(&acked);
            let polls = Arc::clone(&polls_worker);
            let hello_caps = hello_caps.clone();
            let ack_caps = ack_caps.clone();
            let changed_caps = changed_caps.clone();
            async move {
                if !acked.load(std::sync::atomic::Ordering::SeqCst) {
                    // Pre-ack polls repeat the hello baseline: no telemetry.
                    return Some((json!({"uptime_ms": 1}), hello_caps));
                }
                let poll = polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if poll == 0 {
                    // First post-ack poll repeats the ack snapshot: the ack
                    // already published it, so no redundant telemetry.
                    Some((json!({"uptime_ms": 2}), ack_caps))
                } else {
                    // Later polls report a change, then hold it steady:
                    // exactly one telemetry frame overall.
                    Some((json!({"uptime_ms": 3}), changed_caps))
                }
            }
        };
        let loop_handle = tokio::spawn(run_loop(
            socket,
            "device-a",
            Duration::from_secs(5),
            Duration::from_secs(15),
            Duration::from_secs(20),
            Duration::from_secs(5),
            Duration::from_millis(20),
            json!({"providers": [], "marker": "hello"}),
            |route_id: String, invocation: InvocationEnvelope| async move {
                (route_id, success_envelope(&invocation))
            },
            apply_policy,
            poll_telemetry,
        ));
        let policy = tether_core::SynchronizedDevicePolicy::universal_for_owner(
            "device-a",
            "account-a",
            "human:account-a",
        );
        let push = serde_json::to_string(&json!({"type": "policy_sync", "policy": policy}))
            .expect("policy_sync serializes");
        server_tx
            .send(Ok(Message::Text(push.into())))
            .expect("server sends policy_sync");

        let mut ack_seen = false;
        let mut telemetry: Vec<Value> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && telemetry.len() < 2 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, server_rx.recv()).await {
                Ok(Some(Message::Text(text))) => {
                    let value: Value = serde_json::from_str(text.as_str()).expect("frame parses");
                    match value.get("type").and_then(Value::as_str) {
                        Some("policy_ack") => ack_seen = true,
                        Some("device_telemetry") => telemetry.push(value),
                        other => panic!("unexpected frame type {other:?}"),
                    }
                    if ack_seen && telemetry.len() == 1 {
                        // Grace window: a duplicate telemetry frame would
                        // arrive here. Then stop.
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        break;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        // Drain any late duplicate without waiting for more ticks.
        while let Ok(Some(Message::Text(text))) =
            tokio::time::timeout(Duration::from_millis(50), server_rx.recv()).await
        {
            let value: Value = serde_json::from_str(text.as_str()).expect("frame parses");
            if value.get("type").and_then(Value::as_str) == Some("device_telemetry") {
                telemetry.push(value);
            }
        }
        loop_handle.abort();
        assert!(ack_seen, "policy ack must be sent");
        assert_eq!(
            telemetry.len(),
            1,
            "exactly one telemetry frame for the change, saw {telemetry:?}"
        );
        assert_eq!(telemetry[0]["capabilities"], expected_caps);
        assert_eq!(telemetry[0]["deviceId"], "device-a");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn invoke_for_other_device_is_denied_without_dispatch() {
        // Misaddressed invokes are denied before dispatch; the executor
        // (which would panic) must never run.
        let (socket, mut server_rx, server_tx) = fake_pair();
        let loop_handle = tokio::spawn(run_loop(
            socket,
            "device-a",
            Duration::from_secs(5),
            Duration::from_secs(15),
            Duration::from_secs(20),
            Duration::from_secs(5),
            Duration::from_secs(3600),
            json!({}),
            move |route_id: String, invocation: InvocationEnvelope| async move {
                let result = if invocation.device_id.as_deref() == Some("device-a") {
                    panic!("misaddressed invoke must never dispatch")
                } else {
                    wrong_device_result(&invocation, "device-a")
                };
                (route_id, result)
            },
            stub_policy_applier(),
            no_telemetry(),
        ));
        let invocation = test_invocation("device-b");
        server_tx
            .send(Ok(Message::Text(
                invoke_text("route-wrong", &invocation).into(),
            )))
            .expect("server sends invoke");

        let mut denied: Option<Value> = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && denied.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, server_rx.recv()).await {
                Ok(Some(Message::Text(text))) => {
                    denied = Some(serde_json::from_str(text.as_str()).expect("result parses"));
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        loop_handle.abort();
        let denied = denied.expect("misaddressed invoke settles");
        assert_eq!(
            denied.pointer("/result/error/code").and_then(Value::as_str),
            Some("permission_denied"),
            "wrong-device invoke must be denied, saw {denied}"
        );
    }

    /// A telemetry poll that never resolves (wedged browser bridge)
    /// must not stall heartbeat Pings or ordered invoke execution: the
    /// poll is skipped past its cadence, never awaited forever.
    fn hanging_telemetry() -> impl FnMut() -> std::future::Pending<Option<(Value, Value)>> {
        || std::future::pending()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hanging_telemetry_probe_does_not_stall_heartbeat_or_invokes() {
        let (socket, mut server_rx, server_tx) = fake_pair();
        let invocation = test_invocation("device-a");
        let loop_handle = tokio::spawn(run_loop(
            socket,
            "device-a",
            Duration::from_millis(20),
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_secs(5),
            Duration::from_millis(20),
            json!({}),
            move |route_id: String, invocation: InvocationEnvelope| async move {
                (route_id, success_envelope(&invocation))
            },
            stub_policy_applier(),
            hanging_telemetry(),
        ));
        server_tx
            .send(Ok(Message::Text(
                invoke_text("route-telemetry", &invocation).into(),
            )))
            .expect("server sends invoke");

        let mut pings_seen = 0_u32;
        let mut result_seen = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !(pings_seen >= 2 && result_seen) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, server_rx.recv()).await {
                Ok(Some(Message::Ping(_))) => pings_seen += 1,
                Ok(Some(Message::Text(_))) => result_seen = true,
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        loop_handle.abort();
        assert!(
            pings_seen >= 2,
            "heartbeat must continue past a hanging telemetry probe, saw {pings_seen} pings"
        );
        assert!(
            result_seen,
            "ordered invokes must still execute past a hanging telemetry probe"
        );
    }

    fn close_message(code: u16) -> Message {
        use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::Utf8Bytes};
        Message::Close(Some(CloseFrame {
            code: code.into(),
            reason: Utf8Bytes::from_static("test close"),
        }))
    }

    async fn run_until_close_outcome(close: Message) -> Result<(), RelayFailure> {
        let (socket, _server_rx, server_tx) = fake_pair();
        let loop_handle = tokio::spawn(run_loop(
            socket,
            "device-a",
            Duration::from_secs(5),
            Duration::from_secs(15),
            Duration::from_secs(20),
            Duration::from_secs(5),
            Duration::from_secs(3600),
            json!({}),
            |route_id: String, invocation: InvocationEnvelope| async move {
                (route_id, success_envelope(&invocation))
            },
            stub_policy_applier(),
            no_telemetry(),
        ));
        server_tx.send(Ok(close)).expect("server sends close");
        tokio::time::timeout(Duration::from_secs(2), loop_handle)
            .await
            .expect("close settles promptly")
            .expect("loop joinable")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn close_4000_superseded_backs_off_while_4001_revoked_is_fatal() {
        // Supersede (another live agent holds this device id): retry
        // with a long delay, never exit, never hammer.
        match run_until_close_outcome(close_message(4000)).await {
            Err(RelayFailure::Superseded(_)) => {}
            other => panic!("close 4000 must be Superseded, got {other:?}"),
        }
        // Revoke (credential dead): fatal, no reconnect attempt; the OS
        // supervisor paces any restart.
        match run_until_close_outcome(close_message(4001)).await {
            Err(RelayFailure::AuthFatal(_)) => {}
            other => panic!("close 4001 must be AuthFatal, got {other:?}"),
        }
        // Ordinary closes still reconnect on the normal backoff.
        run_until_close_outcome(close_message(1000))
            .await
            .expect("close 1000 reconnects normally");
        run_until_close_outcome(Message::Close(None))
            .await
            .expect("bare close reconnects normally");
    }
}
