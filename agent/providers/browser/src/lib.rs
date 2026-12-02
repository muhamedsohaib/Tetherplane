#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tether_core::{
    CapabilityError, CapabilityProvider, ErrorCode, InvocationEnvelope, ProviderResult,
    VerificationStatus,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct BrowserBridgeConfig {
    pub address: String,
    pub token: Option<String>,
    pub timeout_ms: u64,
}

/// Current backend evidence, separate from the static RPC operation catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserCapabilityReport {
    pub available: bool,
    pub unavailable_reason: Option<String>,
    pub operations: Vec<String>,
}

pub struct BrowserProvider {
    config: BrowserBridgeConfig,
    operations: Vec<String>,
    availability: RwLock<BrowserCapabilityReport>,
}

impl BrowserProvider {
    /// Connects to an authenticated local browser bridge and records its advertised operations.
    ///
    /// # Errors
    ///
    /// Returns a capability error when the endpoint is invalid or non-loopback, the bridge cannot
    /// be reached within the configured timeout, authentication fails, or the handshake is malformed.
    pub async fn connect(config: BrowserBridgeConfig) -> Result<Self, CapabilityError> {
        if config.address.trim().is_empty() {
            return Err(invalid("browser bridge address must be non-empty"));
        }
        let address = config
            .address
            .parse::<SocketAddr>()
            .map_err(|_| invalid("browser bridge address must be an IP socket address"))?;
        if !address.ip().is_loopback() {
            return Err(invalid("browser bridge address must be loopback-only"));
        }
        let response = rpc_call(
            &config,
            json!({
                "type": "handshake",
                "request_id": "handshake",
                "token": config.token,
            }),
        )
        .await?;
        if response["status"] != "success" {
            return Err(response_error(&response));
        }
        let operations = response
            .pointer("/data/operations")
            .and_then(Value::as_array)
            .ok_or_else(|| provider_failure("browser bridge handshake omitted operations"))?
            .iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        Ok(Self {
            config,
            operations,
            availability: RwLock::new(BrowserCapabilityReport {
                available: true,
                unavailable_reason: None,
                operations: Vec::new(),
            }),
        })
    }

    /// Retries transient loopback connection failures during startup.
    ///
    /// Non-transient authentication, validation, and protocol failures are returned immediately.
    ///
    /// # Errors
    ///
    /// Returns the first non-transient error, the final transient error after all attempts, or an
    /// invalid-arguments error when no attempts are requested.
    pub async fn connect_with_retry(
        config: BrowserBridgeConfig,
        attempts: u32,
        retry_delay: Duration,
    ) -> Result<Self, CapabilityError> {
        if attempts == 0 {
            return Err(invalid(
                "browser bridge startup attempts must be greater than zero",
            ));
        }

        let mut last_error = None;
        for attempt in 0..attempts {
            match Self::connect(config.clone()).await {
                Ok(provider) => return Ok(provider),
                Err(error)
                    if matches!(error.code, ErrorCode::Disconnected | ErrorCode::Timeout)
                        && attempt + 1 < attempts =>
                {
                    last_error = Some(error);
                    sleep(retry_delay).await;
                }
                Err(error) => return Err(error),
            }
        }

        match last_error {
            Some(error) => Err(error),
            None => Err(provider_failure(
                "browser bridge startup retry exhausted without an error",
            )),
        }
    }

    /// Creates a reconnectable browser provider bound to a validated loopback bridge address.
    ///
    /// # Errors
    ///
    /// Returns an `invalid_arguments` error when `config.address` is empty or not a loopback IP socket.
    pub fn new_reconnectable(config: BrowserBridgeConfig) -> Result<Self, CapabilityError> {
        if config.address.trim().is_empty() {
            return Err(invalid("browser bridge address must be non-empty"));
        }
        let address = config
            .address
            .parse::<SocketAddr>()
            .map_err(|_| invalid("browser bridge address must be an IP socket address"))?;
        if !address.ip().is_loopback() {
            return Err(invalid("browser bridge address must be loopback-only"));
        }
        let operations = [
            "status",
            "pages",
            "create_tab",
            "snapshot",
            "navigate",
            "close",
            "act",
            "wait",
            "upload",
            "downloads",
            "diagnostics",
            "checkpoint",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
        Ok(Self {
            config,
            operations,
            availability: RwLock::new(BrowserCapabilityReport {
                available: false,
                unavailable_reason: Some(
                    "browser bridge is in standby / not yet connected".to_owned(),
                ),
                operations: Vec::new(),
            }),
        })
    }

    #[must_use]
    pub fn operations(&self) -> &[String] {
        &self.operations
    }

    #[must_use]
    pub fn current_capability_report(&self) -> BrowserCapabilityReport {
        self.availability.read().map_or_else(
            |_| BrowserCapabilityReport {
                available: false,
                unavailable_reason: Some("browser provider availability lock poisoned".to_owned()),
                operations: Vec::new(),
            },
            |guard| guard.clone(),
        )
    }

    #[must_use]
    pub fn current_availability(&self) -> (bool, Option<String>) {
        let report = self.current_capability_report();
        (report.available, report.unavailable_reason)
    }

    /// Probes the loopback browser bridge using `browser.status` and updates cached availability.
    pub async fn probe_status(&self) -> (bool, Option<String>) {
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let next = match rpc_call(
            &self.config,
            json!({
                "type": "invoke",
                "request_id": format!("probe-{seq}"),
                "token": self.config.token,
                "capability": "browser.status",
                "arguments": {},
            }),
        )
        .await
        {
            Ok(response) if response["status"] == "success" => {
                return self.set_status_report(&response["data"]);
            }
            Ok(response) => (false, Some(response_error(&response).message)),
            Err(error) => (false, Some(error.message)),
        };
        self.set_availability(next.0, next.1.clone());
        next
    }

    fn set_status_report(&self, data: &Value) -> (bool, Option<String>) {
        let (available, reason) = availability_from_status_data(data);
        let advertised = data
            .pointer("/capabilities/operations")
            .and_then(Value::as_array);
        let unavailable = data
            .pointer("/capabilities/unavailable_operations")
            .and_then(Value::as_array);
        // The RPC handshake describes what the bridge understands, not what its
        // currently attached backend can do. Only report observed support.
        let mut operations = if available {
            self.operations
                .iter()
                .filter(|op| {
                    let name = op.as_str();
                    let reported = name == "status"
                        || advertised.is_some_and(|items| {
                            items.iter().any(|item| item.as_str() == Some(name))
                        });
                    reported
                        && !unavailable.is_some_and(|items| {
                            items.iter().any(|item| item.as_str() == Some(name))
                        })
                })
                .cloned()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        operations.sort();
        operations.dedup();
        if let Ok(mut guard) = self.availability.write() {
            *guard = BrowserCapabilityReport {
                available,
                unavailable_reason: reason.clone(),
                operations,
            };
        }
        (available, reason)
    }

    fn set_availability(&self, available: bool, reason: Option<String>) {
        if let Ok(mut guard) = self.availability.write() {
            guard.available = available;
            guard.unavailable_reason = reason;
            if !available {
                guard.operations.clear();
            }
        }
    }

    /// Single-RPC refresh: performs one side-effect-free
    /// `browser.status` RPC, updates the cached capability report exactly
    /// as [`BrowserProvider::probe_status`], and returns the
    /// [`ProbeReport`] exactly as [`BrowserProvider::probe`]. Runtime
    /// refresh paths use this so one bridge round-trip serves both the
    /// cached operations list and health tracking.
    ///
    /// # Errors
    ///
    /// Returns the bridge RPC error when the probe cannot complete.
    pub async fn probe_with_report(&self) -> Result<ProbeReport, CapabilityError> {
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let response = rpc_call(
            &self.config,
            json!({
                "type": "invoke",
                "request_id": format!("probe-{seq}"),
                "token": self.config.token,
                "capability": "browser.status",
                "arguments": {},
            }),
        )
        .await;
        match response {
            Ok(response) if response["status"] == "success" => {
                self.set_status_report(&response["data"]);
                let degraded_reason =
                    if response.pointer("/data/available") == Some(&Value::Bool(false)) {
                        Some("browser bridge reports unavailable".to_owned())
                    } else {
                        None
                    };
                Ok(ProbeReport { degraded_reason })
            }
            Ok(response) => {
                let error = response_error(&response);
                self.set_availability(false, Some(error.message.clone()));
                Err(error)
            }
            Err(error) => {
                self.set_availability(false, Some(error.message.clone()));
                Err(error)
            }
        }
    }

    /// Live-readiness probe: a side-effect-free `browser.status` RPC.
    ///
    /// Used by runtime capability reporting to re-verify the bridge at
    /// read time instead of trusting the startup handshake. A reachable
    /// bridge that reports itself unavailable yields a degraded report;
    /// transport failures reuse the standard error mapping so callers can
    /// distinguish unreachable (`Disconnected`) from impaired.
    ///
    /// # Errors
    ///
    /// Returns the bridge RPC error when the probe cannot complete.
    pub async fn probe(&self) -> Result<ProbeReport, CapabilityError> {
        let response = rpc_call(
            &self.config,
            json!({
                "type": "invoke",
                "request_id": "probe",
                "token": self.config.token,
                "capability": "browser.status",
                "arguments": {},
            }),
        )
        .await?;
        if response["status"] != "success" {
            return Err(response_error(&response));
        }
        let degraded_reason = if response.pointer("/data/available") == Some(&Value::Bool(false)) {
            Some("browser bridge reports unavailable".to_owned())
        } else {
            None
        };
        Ok(ProbeReport { degraded_reason })
    }
}

/// Outcome of a [`BrowserProvider::probe`]: reachable-and-healthy when
/// `degraded_reason` is `None`, reachable-but-impaired otherwise.
#[derive(Clone, Debug)]
pub struct ProbeReport {
    pub degraded_reason: Option<String>,
}

#[async_trait]
impl CapabilityProvider for BrowserProvider {
    fn namespace(&self) -> &'static str {
        "browser"
    }

    async fn execute(
        &self,
        invocation: &InvocationEnvelope,
    ) -> Result<ProviderResult, CapabilityError> {
        let mut arguments = invocation.arguments.clone();
        if let Some(object) = arguments.as_object_mut() {
            object.remove("ownership");
        }
        let response = match rpc_call(
            &self.config,
            json!({
                "type": "invoke",
                "request_id": invocation.request_id.to_string(),
                "token": self.config.token,
                "capability": invocation.capability,
                "arguments": arguments,
                "principal_id": invocation.principal_id,
                "job_id": invocation.job_id,
                "session_id": invocation.session_id,
                "idempotency_key": invocation.idempotency_key,
                "preconditions": invocation.preconditions,
                "expectations": invocation.expectations,
            }),
        )
        .await
        {
            Ok(response) => response,
            Err(error) => {
                if matches!(
                    error.code,
                    ErrorCode::Disconnected | ErrorCode::Timeout | ErrorCode::CapabilityUnavailable
                ) {
                    self.set_availability(false, Some(error.message.clone()));
                }
                return Err(error);
            }
        };

        if response["status"] != "success" {
            let error = response_error(&response);
            if matches!(
                error.code,
                ErrorCode::CapabilityUnavailable | ErrorCode::Disconnected | ErrorCode::Timeout
            ) {
                self.set_availability(false, Some(error.message.clone()));
            }
            return Err(error);
        }

        let data = response.get("data").cloned().unwrap_or(Value::Null);
        if invocation.capability == "browser.status" {
            self.set_status_report(&data);
        } else {
            self.set_availability(true, None);
        }

        Ok(ProviderResult {
            data,
            delta: response.get("delta").cloned(),
            verification: parse_verification(response.get("verification")),
        })
    }
}

fn availability_from_status_data(data: &Value) -> (bool, Option<String>) {
    if data.get("available").and_then(Value::as_bool) == Some(false) {
        let reason = data
            .get("unavailable_reason")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| {
                data.pointer("/capabilities/status")
                    .and_then(Value::as_str)
                    .map(|status| format!("Chrome extension is in standby ({status})"))
            })
            .unwrap_or_else(|| "browser bridge reported standby / unavailable".to_owned());
        return (false, Some(reason));
    }
    if data
        .pointer("/capabilities/connected")
        .and_then(Value::as_bool)
        == Some(false)
    {
        let status = data
            .pointer("/capabilities/status")
            .and_then(Value::as_str)
            .unwrap_or("waiting_for_extension");
        return (
            false,
            Some(format!("Chrome extension is in standby ({status})")),
        );
    }
    (true, None)
}

async fn rpc_call(config: &BrowserBridgeConfig, request: Value) -> Result<Value, CapabilityError> {
    let duration = Duration::from_millis(config.timeout_ms.clamp(100, 60_000));
    let stream = timeout(duration, TcpStream::connect(&config.address))
        .await
        .map_err(|_| timeout_error("timed out connecting to browser bridge"))?
        .map_err(|_| disconnected("browser bridge is unavailable"))?;
    let (read, mut write) = stream.into_split();
    let encoded = serde_json::to_vec(&request)
        .map_err(|_| provider_failure("failed to serialize browser bridge request"))?;
    timeout(duration, async {
        write.write_all(&encoded).await?;
        write.write_all(b"\n").await?;
        write.flush().await
    })
    .await
    .map_err(|_| timeout_error("timed out writing to browser bridge"))?
    .map_err(|_| disconnected("browser bridge disconnected during request"))?;

    let mut lines = BufReader::new(read).lines();
    let line = timeout(duration, lines.next_line())
        .await
        .map_err(|_| timeout_error("timed out waiting for browser bridge"))?
        .map_err(|_| disconnected("browser bridge disconnected during response"))?
        .ok_or_else(|| disconnected("browser bridge closed without a response"))?;
    serde_json::from_str(&line)
        .map_err(|_| provider_failure("browser bridge returned invalid JSON"))
}

fn response_error(response: &Value) -> CapabilityError {
    let error = response.get("error").unwrap_or(&Value::Null);
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("provider_failure");
    CapabilityError {
        code: map_error_code(code),
        message: error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("browser provider failed")
            .to_owned(),
        recovery_hint: error
            .get("recovery_hint")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        details: error.get("details").cloned().unwrap_or(Value::Null),
    }
}

fn map_error_code(code: &str) -> ErrorCode {
    match code {
        "invalid_arguments" => ErrorCode::InvalidArguments,
        "capability_unavailable" => ErrorCode::CapabilityUnavailable,
        "permission_denied" => ErrorCode::PermissionDenied,
        "approval_required" => ErrorCode::ApprovalRequired,
        "foreground_lease_required" => ErrorCode::ForegroundLeaseRequired,
        "human_activity_conflict" => ErrorCode::HumanActivityConflict,
        "stale_reference" => ErrorCode::StaleReference,
        "resource_conflict" => ErrorCode::ResourceConflict,
        "precondition_failed" => ErrorCode::PreconditionFailed,
        "action_unverified" | "validation_failed" | "semantic_wait_timeout" => {
            ErrorCode::ActionUnverified
        }
        "timeout" => ErrorCode::Timeout,
        "disconnected" => ErrorCode::Disconnected,
        _ => ErrorCode::ProviderFailure,
    }
}

fn parse_verification(value: Option<&Value>) -> VerificationStatus {
    match value.and_then(Value::as_str) {
        Some("verified") => VerificationStatus::Verified,
        Some("executed_unverified") => VerificationStatus::ExecutedUnverified,
        Some("failed") => VerificationStatus::Failed,
        _ => VerificationStatus::NotApplicable,
    }
}

fn invalid(message: &str) -> CapabilityError {
    CapabilityError {
        code: ErrorCode::InvalidArguments,
        message: message.to_owned(),
        recovery_hint: None,
        details: serde_json::json!({}),
    }
}
fn provider_failure(message: &str) -> CapabilityError {
    CapabilityError {
        code: ErrorCode::ProviderFailure,
        message: message.to_owned(),
        recovery_hint: None,
        details: serde_json::json!({}),
    }
}
fn disconnected(message: &str) -> CapabilityError {
    CapabilityError {
        code: ErrorCode::Disconnected,
        message: message.to_owned(),
        recovery_hint: Some("restart or reconnect the local browser bridge".into()),
        details: serde_json::json!({}),
    }
}
fn timeout_error(message: &str) -> CapabilityError {
    CapabilityError {
        code: ErrorCode::Timeout,
        message: message.to_owned(),
        recovery_hint: None,
        details: serde_json::json!({}),
    }
}
