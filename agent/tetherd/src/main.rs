#![forbid(unsafe_code)]
#![cfg_attr(
    all(windows, feature = "windows-agentw"),
    windows_subsystem = "windows"
)]

mod audit;
mod idempotency;
mod instance_lock;
mod job;
mod relay_ws;
mod runtime;
mod stdio_rpc;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use instance_lock::InstanceLock;
use runtime::AgentRuntime;
use serde_json::json;
use tether_browser_provider::{BrowserBridgeConfig, BrowserProvider};
use tether_core::PrincipalProfile;

const EXIT_OK: i32 = 0;
const EXIT_RUNTIME: i32 = 1;
const EXIT_CONFIG: i32 = 2;
const EXIT_INSTANCE_LOCKED: i32 = 3;
const EXIT_AUTH_FATAL: i32 = 4;

enum TransportMode {
    Stdio,
    Relay {
        url: String,
        device_id: String,
        credential_file: PathBuf,
        ca_cert_file: Option<PathBuf>,
        allow_insecure_localhost: bool,
    },
}

struct CliOptions {
    transport: TransportMode,
    allowed_roots: Vec<PathBuf>,
    principal_profile: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    browser_bridge: Option<String>,
    browser_bridge_token_file: Option<PathBuf>,
    instance_lock: Option<PathBuf>,
    validate_only: bool,
}

fn parse_args() -> Result<CliOptions, String> {
    parse_args_from(std::env::args().skip(1))
}

fn parse_args_from<I, S>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let arguments: Vec<String> = args.into_iter().map(Into::into).collect();
    if arguments
        .first()
        .is_some_and(|arg| arg == "--arguments-file")
    {
        // Existing background launchers supply exactly one JSON string array.
        // Never merge CLI overrides with a file or expand nested files.
        if arguments.len() != 2 {
            return Err(
                "--arguments-file must be the sole launch argument and have one path".to_owned(),
            );
        }
        let expanded = load_arguments_file(std::path::Path::new(&arguments[1]))?;
        return parse_expanded_args(expanded)
            .map_err(|_| "invalid tetherd arguments-file contents".to_owned());
    }
    if arguments
        .first()
        .is_some_and(|arg| arg == "--validate-arguments-file")
    {
        if arguments.len() != 2 {
            return Err(
                "--validate-arguments-file must be the sole launch argument and have one path"
                    .to_owned(),
            );
        }
        let expanded = load_arguments_file(std::path::Path::new(&arguments[1]))?;
        let mut parsed = parse_expanded_args(expanded)
            .map_err(|_| "invalid tetherd arguments-file contents".to_owned())?;
        parsed.validate_only = true;
        return Ok(parsed);
    }
    if arguments.iter().any(|arg| arg == "--arguments-file") {
        return Err("--arguments-file cannot be mixed with other launch arguments".to_owned());
    }
    if arguments
        .iter()
        .any(|arg| arg == "--validate-arguments-file")
    {
        return Err(
            "--validate-arguments-file cannot be mixed with other launch arguments".to_owned(),
        );
    }
    parse_expanded_args(arguments)
}

fn load_arguments_file(path: &std::path::Path) -> Result<Vec<String>, String> {
    use std::io::Read;
    const MAX_ARGUMENT_BYTES: u64 = 65_536;
    let file = std::fs::File::open(path)
        .map_err(|_| "failed to open tetherd arguments-file".to_owned())?;
    let mut bytes = Vec::new();
    file.take(MAX_ARGUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "failed to read tetherd arguments-file".to_owned())?;
    if bytes.len() as u64 > MAX_ARGUMENT_BYTES {
        return Err("tetherd arguments-file exceeds size limit".to_owned());
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    let arguments: Vec<String> = serde_json::from_slice(bytes)
        .map_err(|_| "tetherd arguments-file must contain a JSON string array".to_owned())?;
    if arguments.is_empty()
        || arguments.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "--arguments-file" | "--validate-arguments-file" | "--validate-config"
            )
        })
    {
        return Err(
            "empty, nested, or validation flags inside tetherd arguments-file are not allowed"
                .to_owned(),
        );
    }
    Ok(arguments)
}

#[allow(
    clippy::too_many_lines,
    reason = "Centralize the exhaustive CLI flag parser and validation"
)]
fn parse_expanded_args<I, S>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut arguments = args.into_iter().map(Into::into);
    let mut stdio_rpc = false;
    let mut allowed_roots = Vec::new();
    let mut principal_profile = None;
    let mut state_dir = None;
    let mut browser_bridge = None;
    let mut browser_bridge_token_file = None;
    let mut instance_lock = None;
    let mut validate_only = false;
    let mut relay_url = None;
    let mut device_id = None;
    let mut device_credential_file = None;
    let mut relay_ca_cert = None;
    let mut relay_allow_insecure_localhost = false;

    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--stdio-rpc" => stdio_rpc = true,
            "--validate-config" => validate_only = true,
            "--allow" => {
                let path = arguments
                    .next()
                    .ok_or_else(|| "--allow requires a path".to_owned())?;
                allowed_roots.push(PathBuf::from(path));
            }
            "--principal-profile" => {
                let path = arguments
                    .next()
                    .ok_or_else(|| "--principal-profile requires a path".to_owned())?;
                principal_profile = Some(PathBuf::from(path));
            }
            "--state-dir" => {
                let path = arguments
                    .next()
                    .ok_or_else(|| "--state-dir requires a path".to_owned())?;
                state_dir = Some(PathBuf::from(path));
            }
            "--browser-bridge" => {
                browser_bridge =
                    Some(arguments.next().ok_or_else(|| {
                        "--browser-bridge requires a loopback address".to_owned()
                    })?);
            }
            "--browser-bridge-token-file" => {
                let path = arguments
                    .next()
                    .ok_or_else(|| "--browser-bridge-token-file requires a path".to_owned())?;
                browser_bridge_token_file = Some(PathBuf::from(path));
            }
            "--instance-lock" => {
                let path = arguments
                    .next()
                    .ok_or_else(|| "--instance-lock requires a path".to_owned())?;
                instance_lock = Some(PathBuf::from(path));
            }
            "--relay-url" => {
                relay_url = Some(
                    arguments
                        .next()
                        .ok_or_else(|| "--relay-url requires a URL".to_owned())?,
                );
            }
            "--device-id" => {
                device_id = Some(
                    arguments
                        .next()
                        .ok_or_else(|| "--device-id requires a value".to_owned())?,
                );
            }
            "--device-credential-file" => {
                device_credential_file =
                    Some(PathBuf::from(arguments.next().ok_or_else(|| {
                        "--device-credential-file requires a path".to_owned()
                    })?));
            }
            "--relay-ca-cert" => {
                relay_ca_cert =
                    Some(PathBuf::from(arguments.next().ok_or_else(|| {
                        "--relay-ca-cert requires a path".to_owned()
                    })?));
            }
            "--relay-allow-insecure-localhost" => relay_allow_insecure_localhost = true,
            _ => return Err(format!("unknown tetherd argument: {argument}")),
        }
    }

    let transport = resolve_transport_mode(
        stdio_rpc,
        relay_url,
        device_id,
        device_credential_file,
        relay_ca_cert,
        relay_allow_insecure_localhost,
        state_dir.as_deref(),
        instance_lock.as_deref(),
    )?;

    Ok(CliOptions {
        transport,
        allowed_roots,
        principal_profile,
        state_dir,
        browser_bridge,
        browser_bridge_token_file,
        instance_lock,
        validate_only,
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_transport_mode(
    stdio_rpc: bool,
    relay_url: Option<String>,
    device_id: Option<String>,
    device_credential_file: Option<PathBuf>,
    ca_cert_file: Option<PathBuf>,
    allow_insecure_localhost: bool,
    state_dir: Option<&Path>,
    instance_lock: Option<&Path>,
) -> Result<TransportMode, String> {
    match (stdio_rpc, relay_url) {
        (true, None) => {
            if device_id.is_some()
                || device_credential_file.is_some()
                || ca_cert_file.is_some()
                || instance_lock.is_some()
            {
                return Err(
                    "--device-id, --device-credential-file, --relay-ca-cert, and --instance-lock require --relay-url"
                        .into(),
                );
            }
            Ok(TransportMode::Stdio)
        }
        (false, Some(url)) => {
            if state_dir.is_none() {
                return Err(
                    "--relay-url requires --state-dir for durable policy persistence".to_owned(),
                );
            }
            if ca_cert_file.is_some() {
                let parsed =
                    url::Url::parse(&url).map_err(|error| format!("invalid relay URL: {error}"))?;
                if parsed.scheme() != "wss" {
                    return Err("--relay-ca-cert requires --relay-url to use wss://".to_owned());
                }
            }
            Ok(TransportMode::Relay {
                url,
                device_id: device_id
                    .ok_or_else(|| "--relay-url requires --device-id".to_owned())?,
                credential_file: device_credential_file
                    .ok_or_else(|| "--relay-url requires --device-credential-file".to_owned())?,
                ca_cert_file,
                allow_insecure_localhost,
            })
        }
        (true, Some(_)) => Err("--stdio-rpc and --relay-url are mutually exclusive".into()),
        (false, None) => Err("tetherd requires either --stdio-rpc or --relay-url".into()),
    }
}

fn load_principal_profile(path: Option<&PathBuf>) -> Result<Option<PrincipalProfile>, String> {
    let Some(path) = path else {
        return Ok(None);
    };

    let content = std::fs::read_to_string(path).map_err(|error| {
        format!(
            "failed to read principal profile {}: {error}",
            path.display()
        )
    })?;
    let profile = serde_json::from_str::<PrincipalProfile>(&content)
        .map_err(|error| format!("invalid principal profile {}: {error}", path.display()))?;
    Ok(Some(profile))
}

fn load_browser_token(path: Option<&PathBuf>) -> Result<Option<String>, String> {
    let Some(path) = path else {
        return Ok(None);
    };

    let content = std::fs::read_to_string(path)
        .map_err(|error| format!("failed to read browser bridge token file: {error}"))?;
    let token = content.trim();
    if token.is_empty() {
        return Err("browser bridge token file is empty".to_owned());
    }
    Ok(Some(token.to_owned()))
}

async fn init_browser_provider(
    address: Option<String>,
    browser_token: Option<String>,
    is_relay_mode: bool,
) -> Result<Option<Arc<BrowserProvider>>, String> {
    let Some(address) = address else {
        return Ok(None);
    };
    let bridge_config = BrowserBridgeConfig {
        address,
        token: browser_token,
        timeout_ms: 2_000,
    };
    // The authenticated combined router may be listening while neither backend
    // is ready (including after a battery-power transition). Keep relay core
    // connectivity independent of that availability failure. Authentication,
    // invalid endpoints and malformed protocol remain fatal; stdio is strict.
    match BrowserProvider::connect_with_retry(bridge_config.clone(), 5, Duration::from_millis(100))
        .await
    {
        Ok(provider) => {
            // The handshake advertises RPC methods, not attached-backend support.
            // Relay mode probes before device_hello; stdio must obtain its own
            // initial capability evidence before accepting discovery requests.
            if !is_relay_mode {
                let _ = provider.probe_status().await;
            }
            Ok(Some(Arc::new(provider)))
        }
        Err(error)
            if is_relay_mode
                && matches!(
                    error.code,
                    tether_core::ErrorCode::Disconnected
                        | tether_core::ErrorCode::Timeout
                        | tether_core::ErrorCode::CapabilityUnavailable
                ) =>
        {
            BrowserProvider::new_reconnectable(bridge_config)
                .map(|provider| {
                    eprintln!(
                        "browser bridge not ready ({}); registered reconnectable browser provider",
                        error.message
                    );
                    Some(Arc::new(provider))
                })
                .map_err(|init_err| format!("browser bridge unavailable: {}", init_err.message))
        }
        Err(error) => Err(format!("browser bridge unavailable: {}", error.message)),
    }
}

fn load_relay_tls_connector(
    transport: &TransportMode,
) -> Result<Option<tokio_tungstenite::Connector>, String> {
    match transport {
        TransportMode::Relay { ca_cert_file, .. } => {
            relay_ws::load_tls_connector(ca_cert_file.as_deref())
        }
        TransportMode::Stdio => Ok(None),
    }
}

fn validate_configuration(options: &CliOptions) -> Result<serde_json::Value, (i32, String)> {
    let principal = load_principal_profile(options.principal_profile.as_ref())
        .map_err(|message| (EXIT_CONFIG, message))?;
    let _browser_token = load_browser_token(options.browser_bridge_token_file.as_ref())
        .map_err(|message| (EXIT_CONFIG, message))?;
    let _relay_tls_connector =
        load_relay_tls_connector(&options.transport).map_err(|message| (EXIT_CONFIG, message))?;

    if let Some(state_dir) = options.state_dir.as_ref()
        && state_dir.exists()
        && !state_dir.is_dir()
    {
        return Err((
            EXIT_CONFIG,
            format!(
                "state directory path is not a directory: {}",
                state_dir.display()
            ),
        ));
    }

    match &options.transport {
        TransportMode::Stdio => {
            let applied_policy_revision = if let Some(state_dir) = options.state_dir.as_deref()
                && state_dir.exists()
            {
                runtime::inspect_persisted_policy(state_dir, None)
                    .map_err(|error| (EXIT_CONFIG, error.message))?
            } else {
                0
            };
            Ok(json!({
                "valid": true,
                "mode": "stdio",
                "device_id": serde_json::Value::Null,
                "state_dir": options.state_dir.as_ref().map(|p| p.to_string_lossy().into_owned()),
                "allowed_roots_count": options.allowed_roots.len(),
                "has_principal_profile": principal.is_some(),
                "has_browser_bridge": options.browser_bridge.is_some(),
                "applied_policy_revision": applied_policy_revision,
            }))
        }
        TransportMode::Relay {
            url,
            device_id,
            credential_file,
            ca_cert_file: _,
            allow_insecure_localhost,
        } => {
            relay_ws::validate_relay_url(url, *allow_insecure_localhost)
                .map_err(|message| (EXIT_CONFIG, message))?;
            let _credential = relay_ws::load_device_credential(credential_file)
                .map_err(|message| (EXIT_CONFIG, message))?;
            let state_dir = options.state_dir.as_deref().ok_or_else(|| {
                (
                    EXIT_CONFIG,
                    "--relay-url requires --state-dir for durable policy persistence".to_owned(),
                )
            })?;
            let applied_policy_revision = if state_dir.exists() {
                runtime::inspect_persisted_policy(state_dir, Some(device_id))
                    .map_err(|error| (EXIT_CONFIG, error.message))?
            } else {
                0
            };
            Ok(json!({
                "valid": true,
                "mode": "relay",
                "device_id": device_id,
                "state_dir": state_dir.to_string_lossy().into_owned(),
                "allowed_roots_count": options.allowed_roots.len(),
                "has_principal_profile": principal.is_some(),
                "has_browser_bridge": options.browser_bridge.is_some(),
                "applied_policy_revision": applied_policy_revision,
            }))
        }
    }
}

#[tokio::main]
async fn main() {
    let code = run().await;
    std::process::exit(code);
}

#[allow(
    clippy::too_many_lines,
    reason = "Keep configuration validation, instance lock lifetime and runtime startup order explicit"
)]
async fn run() -> i32 {
    let options = match parse_args() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_CONFIG;
        }
    };

    if options.validate_only {
        return match validate_configuration(&options) {
            Ok(summary) => {
                println!("{summary}");
                EXIT_OK
            }
            Err((code, message)) => {
                eprintln!("{message}");
                code
            }
        };
    }

    let transport = options.transport;

    let principal = match load_principal_profile(options.principal_profile.as_ref()) {
        Ok(principal) => principal,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_CONFIG;
        }
    };
    let browser_token = match load_browser_token(options.browser_bridge_token_file.as_ref()) {
        Ok(token) => token,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_CONFIG;
        }
    };
    let relay_tls_connector = match load_relay_tls_connector(&transport) {
        Ok(connector) => connector,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_CONFIG;
        }
    };

    let _instance_lock = match &transport {
        TransportMode::Relay { device_id, .. } => {
            let extra_lock = options.instance_lock.clone().or_else(|| {
                std::env::var_os("TETHERPLANE_INSTANCE_LOCK_PATH")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            });
            match InstanceLock::acquire(
                options.state_dir.as_deref(),
                extra_lock.as_deref(),
                Some(device_id.as_str()),
            ) {
                Ok(lock) => Some(lock),
                Err(error) => {
                    eprintln!("{}", error.diagnostic_message());
                    return if error.is_already_locked() {
                        EXIT_INSTANCE_LOCKED
                    } else {
                        EXIT_RUNTIME
                    };
                }
            }
        }
        TransportMode::Stdio => None,
    };

    let browser_provider = match init_browser_provider(
        options.browser_bridge,
        browser_token,
        matches!(transport, TransportMode::Relay { .. }),
    )
    .await
    {
        Ok(provider) => provider,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_RUNTIME;
        }
    };

    let relay_device_id = match &transport {
        TransportMode::Relay { device_id, .. } => Some(device_id.as_str()),
        TransportMode::Stdio => None,
    };

    let runtime = match AgentRuntime::new_with_device(
        options.allowed_roots,
        principal,
        options.state_dir.as_deref(),
        browser_provider,
        relay_device_id,
    ) {
        Ok(runtime) => Arc::new(runtime),
        Err(error) => {
            eprintln!("failed to initialize tetherd runtime: {}", error.message);
            return EXIT_RUNTIME;
        }
    };

    match transport {
        TransportMode::Stdio => {
            eprintln!("TETHERPLANE_STDIO_READY_V1");
            if let Err(error) = stdio_rpc::serve(runtime).await {
                eprintln!("stdio RPC failed: {error}");
                return EXIT_RUNTIME;
            }
            EXIT_OK
        }
        TransportMode::Relay {
            url,
            device_id,
            credential_file,
            ca_cert_file: _,
            allow_insecure_localhost,
        } => {
            let credential = match relay_ws::load_device_credential(&credential_file) {
                Ok(credential) => credential,
                Err(message) => {
                    eprintln!("{message}");
                    return EXIT_CONFIG;
                }
            };
            if let Err(error) = relay_ws::serve(
                runtime,
                relay_ws::RelayConfig {
                    url,
                    device_id,
                    credential,
                    allow_insecure_localhost,
                    tls_connector: relay_tls_connector,
                    reconnect_delay: Duration::from_secs(2),
                    probe_interval: Duration::from_millis(500),
                },
            )
            .await
            {
                eprintln!("relay transport failed: {}", error.message());
                return if error.is_auth_fatal() {
                    EXIT_AUTH_FATAL
                } else {
                    EXIT_RUNTIME
                };
            }
            EXIT_OK
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unavailable_combined_backend_degrades_relay_only_and_recovers() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let mock = tokio::spawn(async move {
            for phase in 0..5 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let request: serde_json::Value = serde_json::from_str(
                    &BufReader::new(read)
                        .lines()
                        .next_line()
                        .await
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(request["token"], "synthetic-bridge-token");
                let response = match phase {
                    0 | 4 => {
                        assert_eq!(request["type"], "handshake");
                        json!({
                            "request_id": request["request_id"],
                            "status": "error",
                            "error": {"code": "capability_unavailable", "message": "authenticated browser backends unavailable"}
                        })
                    }
                    1 | 3 => {
                        assert_eq!(request["capability"], "browser.status");
                        json!({
                            "request_id": request["request_id"], "status": "success",
                            "data": {"available": false, "unavailable_reason": "backend stopped",
                                "capabilities": {"operations": ["status", "pages"]}}
                        })
                    }
                    _ => {
                        assert_eq!(request["capability"], "browser.status");
                        json!({
                            "request_id": request["request_id"], "status": "success",
                            "data": {"available": true, "capabilities": {"operations": ["status", "pages"]}}
                        })
                    }
                };
                write
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let provider = init_browser_provider(
            Some(address.clone()),
            Some("synthetic-bridge-token".into()),
            true,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!provider.current_capability_report().available);
        assert_eq!(
            provider.current_capability_report().operations,
            [] as [String; 0]
        );
        assert!(!provider.probe_status().await.0);
        assert!(provider.probe_status().await.0);
        assert_eq!(
            provider.current_capability_report().operations,
            ["pages", "status"]
        );
        assert!(!provider.probe_status().await.0);
        assert_eq!(
            provider.current_capability_report().operations,
            [] as [String; 0]
        );
        assert!(
            init_browser_provider(Some(address), Some("synthetic-bridge-token".into()), false)
                .await
                .is_err()
        );
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn relay_browser_auth_and_protocol_errors_still_fail_closed() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        for response in [
            r#"{"request_id":"handshake","status":"error","error":{"code":"permission_denied","message":"auth denied"}}"#,
            r#"{"request_id":"handshake","status":"error","error":{"code":"invalid_arguments","message":"invalid"}}"#,
            r#"{"request_id":"handshake","status":"success","data":{}}"#,
            "not-json",
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let mock = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let _ = BufReader::new(read).lines().next_line().await.unwrap();
                write
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            });
            assert!(
                init_browser_provider(Some(address), Some("synthetic-bridge-token".into()), true)
                    .await
                    .is_err()
            );
            mock.await.unwrap();
        }
        assert!(
            init_browser_provider(Some("192.0.2.1:17660".into()), None, true)
                .await
                .is_err()
        );
    }

    #[test]
    fn relay_mode_requires_state_dir_while_stdio_keeps_state_dir_optional() {
        let missing_state_dir = parse_args_from([
            "--relay-url",
            "wss://relay.example.com/devices/ws",
            "--device-id",
            "Leno",
            "--device-credential-file",
            "/tmp/cred",
        ]);
        assert!(
            missing_state_dir.is_err(),
            "--relay-url without --state-dir must fail closed"
        );
        let msg = missing_state_dir.err().unwrap();
        assert!(
            msg.contains("--state-dir"),
            "unexpected error message: {msg}"
        );

        let with_state_dir = parse_args_from([
            "--relay-url",
            "wss://relay.example.com/devices/ws",
            "--device-id",
            "Leno",
            "--device-credential-file",
            "/tmp/cred",
            "--state-dir",
            "/tmp/tether-state",
        ]);
        assert!(with_state_dir.is_ok());

        let stdio_without_state = parse_args_from(["--stdio-rpc"]);
        assert!(stdio_without_state.is_ok());
    }

    #[test]
    fn relay_ca_cert_requires_wss_relay_mode() {
        let valid = parse_args_from([
            "--relay-url",
            "wss://127.0.0.1:18788/device",
            "--device-id",
            "staging-win-01",
            "--device-credential-file",
            "/tmp/cred",
            "--state-dir",
            "/tmp/tether-state",
            "--relay-ca-cert",
            "/tmp/staging-ca.crt",
        ]);
        let opts = valid.expect("--relay-ca-cert should parse in wss:// relay mode");
        match opts.transport {
            TransportMode::Relay { ca_cert_file, .. } => {
                assert_eq!(ca_cert_file, Some(PathBuf::from("/tmp/staging-ca.crt")));
            }
            TransportMode::Stdio => panic!("expected relay transport"),
        }

        let with_stdio = parse_args_from(["--stdio-rpc", "--relay-ca-cert", "/tmp/staging-ca.crt"]);
        assert!(
            with_stdio.is_err(),
            "--relay-ca-cert with --stdio-rpc must fail"
        );

        let with_ws = parse_args_from([
            "--relay-url",
            "ws://127.0.0.1:18788/device",
            "--relay-allow-insecure-localhost",
            "--device-id",
            "staging-win-01",
            "--device-credential-file",
            "/tmp/cred",
            "--state-dir",
            "/tmp/tether-state",
            "--relay-ca-cert",
            "/tmp/staging-ca.crt",
        ]);
        assert!(
            with_ws.is_err(),
            "--relay-ca-cert with ws:// must be rejected"
        );
    }

    struct ArgumentsFileFixture {
        root: PathBuf,
        file: PathBuf,
    }

    impl ArgumentsFileFixture {
        fn new(contents: &[u8]) -> Self {
            let root =
                std::env::temp_dir().join(format!("tether-launch-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            let file = root.join("arguments.json");
            std::fs::write(&file, contents).unwrap();
            Self { root, file }
        }

        fn args(&self) -> Vec<String> {
            vec![
                "--arguments-file".to_owned(),
                self.file.to_string_lossy().into_owned(),
            ]
        }
    }

    impl Drop for ArgumentsFileFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.file);
            let _ = std::fs::remove_dir(&self.root);
        }
    }

    #[test]
    fn deployed_json_argument_array_preserves_relay_and_browser_options() {
        let values = [
            "--relay-url",
            "wss://example.invalid/device",
            "--device-id",
            "synthetic-launch-test",
            "--device-credential-file",
            "synthetic credential.ref",
            "--principal-profile",
            "synthetic profile.json",
            "--state-dir",
            "synthetic state",
            "--browser-bridge",
            "127.0.0.1:23456",
            "--browser-bridge-token-file",
            "synthetic browser.ref",
            "--allow",
            "synthetic root one",
            "--allow",
            "synthetic root two",
        ];
        let mut bytes = vec![0xef, 0xbb, 0xbf];
        bytes.extend(serde_json::to_vec(&values).unwrap());
        let fixture = ArgumentsFileFixture::new(&bytes);
        let options =
            parse_args_from(fixture.args()).expect("deployed JSON argument array should parse");
        assert_eq!(
            options.allowed_roots,
            vec![
                PathBuf::from("synthetic root one"),
                PathBuf::from("synthetic root two")
            ]
        );
        assert_eq!(
            options.principal_profile,
            Some(PathBuf::from("synthetic profile.json"))
        );
        assert_eq!(options.state_dir, Some(PathBuf::from("synthetic state")));
        assert_eq!(options.browser_bridge.as_deref(), Some("127.0.0.1:23456"));
        assert_eq!(
            options.browser_bridge_token_file,
            Some(PathBuf::from("synthetic browser.ref"))
        );
        match options.transport {
            TransportMode::Relay {
                url,
                device_id,
                credential_file,
                ca_cert_file,
                allow_insecure_localhost,
            } => {
                assert_eq!(url, "wss://example.invalid/device");
                assert_eq!(device_id, "synthetic-launch-test");
                assert_eq!(credential_file, PathBuf::from("synthetic credential.ref"));
                assert!(ca_cert_file.is_none());
                assert!(!allow_insecure_localhost);
            }
            TransportMode::Stdio => panic!("expected relay transport"),
        }
    }

    #[test]
    fn arguments_file_rejects_mixed_overrides_and_recursive_expansion() {
        let fixture = ArgumentsFileFixture::new(br#"["--stdio-rpc"]"#);
        assert!(parse_args_from(fixture.args()).is_ok());
        let mut after = fixture.args();
        after.extend(["--allow".to_owned(), "unexpected-root".to_owned()]);
        assert!(parse_args_from(after).is_err());
        let mut before = vec!["--stdio-rpc".to_owned()];
        before.extend(fixture.args());
        assert!(parse_args_from(before).is_err());
        let nested = ArgumentsFileFixture::new(br#"["--arguments-file","nested.json"]"#);
        assert!(parse_args_from(nested.args()).is_err());
    }

    #[test]
    fn arguments_file_rejects_invalid_and_oversized_input_without_disclosing_contents() {
        for bytes in [
            b"not-json".as_slice(),
            br#"{"args":["--stdio-rpc"]}"#.as_slice(),
            br#"["--stdio-rpc",42]"#.as_slice(),
            b"[]".as_slice(),
            br#"["--stdio-rpc","synthetic-sensitive-marker"]"#.as_slice(),
        ] {
            let fixture = ArgumentsFileFixture::new(bytes);
            let error = parse_args_from(fixture.args())
                .err()
                .expect("malformed arguments must fail");
            assert!(!error.contains("synthetic-sensitive-marker"));
        }
        let oversized = ArgumentsFileFixture::new(&vec![b' '; 65_537]);
        assert!(parse_args_from(oversized.args()).is_err());
    }

    #[test]
    fn arguments_file_cannot_bypass_relay_state_requirement() {
        let fixture = ArgumentsFileFixture::new(br#"["--relay-url","wss://example.invalid/device","--device-id","test","--device-credential-file","test.ref"]"#);
        assert!(parse_args_from(fixture.args()).is_err());
    }

    #[test]
    fn validate_arguments_file_sets_validate_only_and_rejects_nested_validation_flags() {
        let fixture = ArgumentsFileFixture::new(br#"["--stdio-rpc"]"#);
        let opts = parse_args_from(["--validate-arguments-file", fixture.file.to_str().unwrap()])
            .expect("validate-arguments-file should parse valid arguments file");
        assert!(opts.validate_only);

        let mixed = parse_args_from([
            "--validate-arguments-file",
            fixture.file.to_str().unwrap(),
            "--allow",
            "extra",
        ]);
        assert!(mixed.is_err());

        let nested_validate = ArgumentsFileFixture::new(br#"["--stdio-rpc","--validate-config"]"#);
        assert!(parse_args_from(nested_validate.args()).is_err());

        assert!(parse_args_from(["--stdio-rpc", "--instance-lock", "foo.lock"]).is_err());
    }
}
