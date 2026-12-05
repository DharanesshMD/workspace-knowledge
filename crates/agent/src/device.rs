//! Device binding and typed controls; all credential material stays in the OS keyring.
use crate::{daemon, network, state};
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use wk_contracts::device::*;
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub state_dir: PathBuf,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    config_hash: String,
    approval_hash: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    pub revision: i64,
    pub settings: DeviceSettings,
}
pub struct Effective {
    pub paused: bool,
    pub owner_sync: bool,
    pub activity: bool,
}
pub fn effective(
    local_pause: bool,
    local_owner: bool,
    local_activity: bool,
    r: &DeviceSettings,
) -> Effective {
    Effective {
        paused: local_pause || r.paused,
        owner_sync: local_owner && r.owner_sync && !local_pause && !r.paused,
        activity: local_activity && r.activity && !local_pause && !r.paused,
    }
}
fn directory(c: &state::Config) -> Result<&std::path::Path, String> {
    Ok(&c.device.as_ref().ok_or("device not connected")?.state_dir)
}
fn config_hash(c: &state::Config) -> Result<String, String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(c).map_err(|_| "invalid device configuration")?)
    ))
}
pub fn save_receipt(c: &state::Config, b: &wk_scope::enrollment::Binding) -> Result<(), String> {
    state::save(
        &directory(c)?.join("device-receipt.json"),
        &Receipt {
            config_hash: config_hash(c)?,
            approval_hash: b.policy_hash.clone(),
        },
    )
}
pub fn validate(c: &state::Config, b: &wk_scope::enrollment::Binding) -> Result<(), String> {
    let dir = directory(c)?;
    let receipt: Receipt =
        serde_json::from_str(&state::read(&dir.join("device-receipt.json"), 1024)?)
            .map_err(|_| "invalid device approval receipt")?;
    let current = state::load(dir)?;
    let binding = state::base_binding(&current)?;
    if current != *c
        || receipt.config_hash != config_hash(c)?
        || receipt.approval_hash != b.policy_hash
        || binding.policy_hash != b.policy_hash
    {
        return Err("device configuration or local approval changed; reconnect locally".into());
    }
    Ok(())
}
pub fn remote(c: &state::Config) -> Result<Remote, String> {
    let path = directory(c)?.join("device-controls.json");
    if !path.exists() {
        return Ok(Remote {
            revision: 0,
            settings: DeviceSettings {
                paused: true,
                ..Default::default()
            },
        });
    }
    serde_json::from_str(&state::read(&path, 1024)?).map_err(|_| "invalid device controls".into())
}
pub fn require_device_for_remote(server: &str, connected: bool) -> Result<(), String> {
    let origin = network::server_url(server)?;
    let u = reqwest::Url::parse(&origin).map_err(|_| "invalid server")?;
    if !connected && u.scheme() == "https" {
        return Err("hosted collectors require device connect; unsigned legacy enrollment is loopback development only".into());
    }
    Ok(())
}
#[allow(clippy::too_many_arguments)]
pub fn proof_headers(
    key: &SigningKey,
    origin: &str,
    method: &str,
    path: &str,
    time: i64,
    nonce: uuid::Uuid,
    id: uuid::Uuid,
    token: &str,
    body: &[u8],
) -> Result<reqwest::header::HeaderMap, String> {
    let mut h = reqwest::header::HeaderMap::new();
    let signature = key.sign(&signing_bytes(
        origin, method, path, time, nonce, id, token, body,
    ));
    for (name, value) in [
        ("x-wk-device", id.to_string()),
        ("x-wk-time", time.to_string()),
        ("x-wk-nonce", nonce.to_string()),
        ("x-wk-signature", hex::encode(signature.to_bytes())),
    ] {
        h.insert(
            name,
            reqwest::header::HeaderValue::from_str(&value).map_err(|_| "invalid device proof")?,
        );
    }
    Ok(h)
}
pub async fn signed(
    c: &state::Config,
    token: &str,
    operation: &str,
    request: &Value,
    seconds: u64,
) -> Result<Value, String> {
    let b = state::base_binding(c)?;
    validate(c, &b)?;
    let remote = remote(c)?;
    let local_owner = crate::personal_sync::declared_consent(directory(c)?, c, &b)?;
    let flags = effective(
        !b.enabled,
        local_owner,
        !directory(c)?.join("activity-paused").exists(),
        &remote.settings,
    );
    if matches!(operation, "cards" | "personal" | "activity")
        && (flags.paused
            || operation == "personal" && !flags.owner_sync
            || operation == "activity" && !flags.activity)
    {
        return Err("device privacy setting blocks upload".into());
    }
    let secret = state::secret(directory(c)?, "device-key")?;
    let raw: &[u8; 32] = secret
        .as_slice()
        .try_into()
        .map_err(|_| "invalid device credential")?;
    let key = SigningKey::from_bytes(raw);
    let value = json!({"product":b.product,"approval_hash":b.policy_hash,"request":request});
    send_with_key(c, token, operation, &key, &value, seconds).await
}
pub async fn send_with_key(
    c: &state::Config,
    token: &str,
    operation: &str,
    key: &SigningKey,
    value: &Value,
    seconds: u64,
) -> Result<Value, String> {
    if ![
        "register",
        "policy",
        "cards",
        "personal",
        "activity",
        "activity-clear",
        "overlaps",
        "report",
        "change-context",
        "preflight-consume",
        "repository-enroll",
    ]
    .contains(&operation)
    {
        return Err("unsupported collector operation".into());
    }
    let origin = network::server_url(&c.server)?;
    let path = format!("/collector/{operation}");
    let bytes = serde_json::to_vec(value).map_err(|_| "invalid device request")?;
    if bytes.len() > 65536 {
        return Err("device request too large".into());
    }
    let id = c.device_id.parse().map_err(|_| "invalid device identity")?;
    let headers = proof_headers(
        key,
        &origin,
        "POST",
        &path,
        daemon::now()?,
        uuid::Uuid::new_v4(),
        id,
        token,
        &bytes,
    )?;
    let response = network::server_client(c, seconds)?
        .post(format!("{origin}{path}"))
        .bearer_auth(token)
        .headers(headers)
        .header("content-type", "application/json")
        .body(bytes)
        .send()
        .await
        .map_err(|_| "collector service unavailable")?;
    if matches!(response.status().as_u16(), 401 | 403) {
        return Err(network::AUTH_DENIED.into());
    }
    wk_summarize::bounded_json(response, 1024 * 1024).await
}
pub(crate) async fn apply_remote(
    c: &state::Config,
    b: &wk_scope::enrollment::Binding,
    r: Remote,
) -> Result<Remote, String> {
    let dir = directory(c)?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock = options
        .open(dir.join("device-controls.lock"))
        .map_err(|_| "device controls unavailable")?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(_) => return Err("device controls unavailable".into()),
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("device controls busy".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    validate(c, b)?;
    let current = remote(c)?;
    if r.revision < 1
        || r.revision < current.revision
        || r.revision == current.revision && r.settings != current.settings
    {
        return Err("stale or conflicting device controls".into());
    }
    state::save(&dir.join("device-controls.json"), &r)?;
    Ok(r)
}
pub async fn poll(dir: &std::path::Path) -> Result<(), String> {
    let c = state::load(dir)?;
    if c.device.is_none() {
        return Ok(());
    }
    let b = state::base_binding(&c)?;
    let t = state::token(dir, "server-token")?;
    let response = signed(&c, &t, "policy", &json!({}), 3).await?;
    let r:Remote=serde_json::from_value(json!({"revision":response["device"]["revision"],"settings":response["device"]["settings"]})).map_err(|_|"invalid device policy")?;
    if r.revision < 1 {
        return Err("invalid device revision".into());
    }
    let r = apply_remote(&c, &b, r).await?;
    let report = health_report(&c, &b, &r)?;
    signed(
        &c,
        &t,
        "report",
        &serde_json::to_value(report).map_err(|_| "invalid report")?,
        3,
    )
    .await?;
    Ok(())
}
fn health_report(
    c: &state::Config,
    b: &wk_scope::enrollment::Binding,
    r: &Remote,
) -> Result<DeviceReport, String> {
    let dir = directory(c)?;
    let queue = state::store(dir)
        .and_then(|s| s.pending_ids("draft:", "", daemon::now()?, 50))
        .map(|ids| match ids.len() {
            0 => Queue::Empty,
            1..=49 => Queue::Small,
            _ => Queue::Large,
        })
        .unwrap_or(Queue::Unknown);
    report_content(c, b, r, queue)
}
fn report_content(
    c: &state::Config,
    b: &wk_scope::enrollment::Binding,
    r: &Remote,
    queue: Queue,
) -> Result<DeviceReport, String> {
    let dir = directory(c)?;
    let report = DeviceReport {
        collector_version: env!("CARGO_PKG_VERSION").into(),
        config_revision: r.revision,
        config_status: ConfigStatus::Applied,
        local_pause: !b.enabled,
        local_owner_sync: crate::personal_sync::declared_consent(dir, c, b)?,
        local_activity: !dir.join("activity-paused").exists(),
        queue,
        reason: if r.settings.paused {
            Reason::RemotePause
        } else if crate::gap::blocks_all(dir) {
            Reason::CaptureGap
        } else {
            Reason::None
        },
        capabilities: vec![
            Capability {
                client: Client::Codex,
                surface: Surface::Cli,
                version: None,
                status: CapabilityStatus::Unknown,
            },
            Capability {
                client: Client::Antigravity,
                surface: Surface::Desktop,
                version: None,
                status: CapabilityStatus::Unknown,
            },
            Capability {
                client: Client::Cursor,
                surface: Surface::Editor,
                version: None,
                status: CapabilityStatus::Unknown,
            },
            Capability {
                client: Client::Claude,
                surface: Surface::Cli,
                version: None,
                status: CapabilityStatus::Unknown,
            },
            Capability {
                client: Client::Gemini,
                surface: Surface::Cli,
                version: None,
                status: CapabilityStatus::Unknown,
            },
        ],
    };
    report.validate()?;
    Ok(report)
}
#[derive(clap::Args)]
pub struct ConnectArgs {
    #[arg(long)]
    pub binding: PathBuf,
    #[arg(long)]
    pub service: String,
    #[arg(long)]
    pub server: String,
    /// Loopback model endpoint; omit it to build drafts from rules instead.
    #[arg(long)]
    pub inference: Option<String>,
    /// local drafts with a model on this machine; rules builds drafts from the
    /// conversation's structure. Defaults to rules when --inference is absent.
    #[arg(long, value_enum)]
    pub summarizer: Option<state::Summarizer>,
    /// Model name sent to the local endpoint; ignored with --summarizer rules.
    #[arg(long, default_value = "local-model")]
    pub model: String,
    #[arg(long, default_value_t = 4319)]
    pub port: u16,
    /// PEM bundle of the private CA behind the server and its identity provider. It replaces
    /// the public roots for those requests only and is copied into private state.
    #[arg(long)]
    pub ca_file: Option<PathBuf>,
    #[arg(long)]
    pub yes: bool,
    #[arg(long)]
    pub no_browser: bool,
    /// Do not turn on publish-on-submit for this new collector. By default it is on (it still
    /// needs the server operator to enable it); `auto-publish disable` turns it off later.
    #[arg(long)]
    pub no_auto_publish: bool,
    /// Explicit synthetic loopback token fixture; unavailable for HTTPS deployments.
    #[arg(long)]
    pub test_token: bool,
}
#[derive(clap::Subcommand)]
pub enum Action {
    Connect(ConnectArgs),
    Login {
        #[arg(long)]
        no_browser: bool,
    },
    Status,
    /// Diagnose native capture policy authorization without claiming capture coverage.
    CheckNativePolicy,
    Poll,
}
#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AuthState {
    pub expires_at: i64,
    /// Where the refresh token (kept in the OS keyring) is redeemed. Absent for sign-ins made
    /// before renewal existed, or when the provider issued no refresh token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}
/// Renew this long before the access token expires, so a request never starts with one that
/// is about to lapse.
const RENEW_MARGIN_SECONDS: i64 = 60;
const SIGN_IN_ENDED: &str = "collector sign-in expired or revoked; run device login";
#[derive(Debug, PartialEq, Eq)]
enum Renewal {
    /// The access token has more than the margin left.
    NotDue,
    /// Due, and a refresh token is stored. `usable` says whether the current token still works
    /// if renewal fails.
    Due { usable: bool },
    /// Due, with nothing to renew with: an older sign-in, or no refresh token was issued.
    Unrenewable { usable: bool },
}
fn renewal_step(auth: &AuthState, now: i64) -> Renewal {
    let usable = auth.expires_at > now + 5;
    if auth.expires_at > now + RENEW_MARGIN_SECONDS {
        Renewal::NotDue
    } else if auth.issuer.is_some() && auth.client_id.is_some() {
        Renewal::Due { usable }
    } else {
        Renewal::Unrenewable { usable }
    }
}
fn read_auth(dir: &std::path::Path) -> Result<AuthState, String> {
    serde_json::from_str(&state::read(&dir.join("device-auth.json"), 4096)?)
        .map_err(|_| "invalid device authentication state".into())
}
/// Renew the collector's sign-in with its refresh token shortly before the access token
/// expires. Does nothing for a collector that is not connected to a hosted server. Fails only
/// when the current token no longer works and could not be renewed.
pub async fn renew_if_needed(dir: &std::path::Path) -> Result<(), String> {
    let Ok(c) = state::load(dir) else {
        return Ok(());
    };
    if c.device.is_none() {
        return Ok(());
    }
    let Ok(auth) = read_auth(dir) else {
        return Ok(());
    };
    match renewal_step(&auth, daemon::now()?) {
        Renewal::NotDue | Renewal::Unrenewable { usable: true } => Ok(()),
        Renewal::Unrenewable { usable: false } => Err(SIGN_IN_ENDED.into()),
        Renewal::Due { usable } => match renew(dir, &c, &auth).await {
            Err(_) if usable => Ok(()),
            outcome => outcome,
        },
    }
}
async fn renew(dir: &std::path::Path, c: &state::Config, auth: &AuthState) -> Result<(), String> {
    let (Some(issuer), Some(client_id)) = (auth.issuer.clone(), auth.client_id.clone()) else {
        return Err(SIGN_IN_ENDED.into());
    };
    let refresh_token = zeroize::Zeroizing::new(
        String::from_utf8(state::secret(dir, "refresh-token")?.to_vec())
            .map_err(|_| "invalid stored credential")?,
    );
    let stored = crate::native_login::Renewal {
        issuer,
        client_id,
        refresh_token,
    };
    match crate::native_login::renew(&c.server, network::server_ca(c)?.as_deref(), &stored).await {
        Ok(credential) => persist_auth(dir, &credential),
        // `serve` and a command can renew at the same moment; if the provider rotated the
        // refresh token, the one that lost finds the winner's fresh token already stored.
        Err(wk_login::RefreshError::Rejected)
            if read_auth(dir).is_ok_and(|now| now.expires_at > auth.expires_at) =>
        {
            Ok(())
        }
        Err(wk_login::RefreshError::Rejected) => Err(SIGN_IN_ENDED.into()),
        Err(wk_login::RefreshError::Unavailable(_)) => {
            Err("collector sign-in could not be renewed: identity provider unavailable".into())
        }
    }
}
async fn authenticate(
    server: &str,
    no_browser: bool,
    test_token: bool,
    ca: Option<&[reqwest::Certificate]>,
) -> Result<crate::native_login::Credential, String> {
    if test_token {
        let origin = network::server_url(server)?;
        if !origin.starts_with("http://") {
            return Err("synthetic token is loopback only".into());
        }
        return Ok(crate::native_login::Credential {
            token: zeroize::Zeroizing::new(
                std::env::var("WK_ACCESS_TOKEN")
                    .map_err(|_| "synthetic WK_ACCESS_TOKEN required")?,
            ),
            expires_at: daemon::now()? + 300,
            renewal: None,
        });
    }
    let attempt = crate::native_login::begin(server, ca).await?;
    eprintln!(
        "{}",
        json!({"authorization_url":attempt.url,"expires_in_seconds":300})
    );
    if !no_browser {
        attempt.open_browser()?;
    }
    attempt.complete().await
}
fn persist_auth(
    dir: &std::path::Path,
    credential: &crate::native_login::Credential,
) -> Result<(), String> {
    let refresh = state::entry(dir, "refresh-token")?;
    match &credential.renewal {
        Some(r) => refresh
            .set_secret(r.refresh_token.as_bytes())
            .map_err(|_| "native credential storage failed")?,
        None => match refresh.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(_) => return Err("native credential storage failed".into()),
        },
    }
    state::entry(dir, "server-token")?
        .set_secret(credential.token.as_bytes())
        .map_err(|_| "native credential storage failed")?;
    state::save(
        &dir.join("device-auth.json"),
        &AuthState {
            expires_at: credential.expires_at,
            issuer: credential.renewal.as_ref().map(|r| r.issuer.clone()),
            client_id: credential.renewal.as_ref().map(|r| r.client_id.clone()),
        },
    )
}
pub fn credential_current(dir: &std::path::Path) -> Result<bool, String> {
    Ok(read_auth(dir)?.expires_at > daemon::now()? + 5)
}
/// Place the approved bundle in private state before any request, so registration uses it.
/// Without `--ca-file` any leftover bundle is removed: trust is never inherited.
fn install_ca(dir: &std::path::Path, pem: Option<&[u8]>) -> Result<(), String> {
    let path = dir.join(network::SERVER_CA_FILE);
    let Some(pem) = pem else {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err("state unavailable".into()),
            _ => Ok(()),
        };
    };
    let mut f = tempfile::NamedTempFile::new_in(dir).map_err(|_| "state unavailable")?;
    std::io::Write::write_all(&mut f, pem).map_err(|_| "state write failed")?;
    f.as_file().sync_all().map_err(|_| "state sync failed")?;
    f.persist(path).map_err(|_| "state commit failed")?;
    Ok(())
}
/// The files that mark a NEW collector as configured, written last. Publish-on-submit is on by
/// default for a new collector unless the developer passed `--no-auto-publish`; the choice is written
/// before `agent.json`, so a failure leaves the directory unconfigured and connect can be retried.
fn write_new_state(
    dir: &std::path::Path,
    c: &state::Config,
    b: &wk_scope::enrollment::Binding,
    remote: &Remote,
    no_auto_publish: bool,
) -> Result<Value, String> {
    state::save(&dir.join("activity-paused"), &json!({"paused":true}))?;
    let auto_publish = crate::auto_publish::initial(dir, c, b, no_auto_publish)?;
    state::save(&dir.join("agent.json"), c)?;
    save_receipt(c, b)?;
    state::save(&dir.join("device-controls.json"), remote)?;
    Ok(auto_publish)
}
pub async fn connect(dir: &std::path::Path, args: ConnectArgs) -> Result<Value, String> {
    let result = connect_with_ca(dir, args).await;
    // A failed attempt must not leave a bundle behind for a later one to inherit.
    if result.is_err() && !dir.join("agent.json").exists() {
        let _ = std::fs::remove_file(dir.join(network::SERVER_CA_FILE));
    }
    result
}
async fn connect_with_ca(dir: &std::path::Path, args: ConnectArgs) -> Result<Value, String> {
    if !args.yes {
        return Err(
            "review exact product, service, server and summarizer settings, then pass --yes".into(),
        );
    }
    if dir.join("agent.json").exists() {
        return Err("collector already configured; use device login for authentication or a new private state directory for a new local approval".into());
    }
    let b: wk_scope::enrollment::Binding =
        serde_json::from_str(&state::read(&args.binding, 65536)?)
            .map_err(|_| "invalid workspace approval")?;
    if dir.starts_with(&b.root)
        || !b.services.contains(&args.service)
        || !b.eligible(&b.root.join(&args.service))
    {
        return Err("invalid local approval or state location".into());
    }
    network::server_url(&args.server)?;
    let ca_pem = args
        .ca_file
        .as_deref()
        .map(wk_summarize::tls::read_ca_file)
        .transpose()?;
    if ca_pem.is_some() && !args.server.starts_with("https://") {
        return Err("--ca-file requires an HTTPS server".into());
    }
    let ca = ca_pem
        .as_deref()
        .map(wk_summarize::tls::parse_ca_bundle)
        .transpose()?;
    install_ca(dir, ca_pem.as_deref())?;
    let (summarizer, inference, model) =
        state::resolve_summarizer(args.summarizer, args.inference, args.model)?;
    let c = state::Config {
        root: b.root.clone(),
        binding_file: args
            .binding
            .canonicalize()
            .map_err(|_| "approval unavailable")?,
        service: args.service,
        server: args.server,
        model,
        inference,
        summarizer,
        port: args.port,
        account: "workspace".into(),
        device_id: uuid::Uuid::new_v4().to_string(),
        repository: None,
        device: Some(Connection {
            state_dir: dir.to_path_buf(),
        }),
    };
    let credential =
        authenticate(&c.server, args.no_browser, args.test_token, ca.as_deref()).await?;
    let mut seed = zeroize::Zeroizing::new([0u8; 32]);
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut *seed);
    let key = SigningKey::from_bytes(&seed);
    let registration = DeviceRegistration {
        id: c.device_id.parse().map_err(|_| "invalid installation")?,
        public_key: hex::encode(key.verifying_key().to_bytes()),
        product: b.product.clone(),
        services: vec![c.service.clone()],
        approval_hash: b.policy_hash.clone(),
    };
    let result = send_with_key(
        &c,
        &credential.token,
        "register",
        &key,
        &serde_json::to_value(registration).map_err(|_| "invalid registration")?,
        10,
    )
    .await?;
    let remote: Remote = serde_json::from_value(
        json!({"revision":result["device"]["revision"],"settings":result["device"]["settings"]}),
    )
    .map_err(|_| "invalid enrollment acknowledgment")?;
    for purpose in ["capture-key", "ipc-key"] {
        let entry = state::entry(dir, purpose)?;
        match entry.get_secret() {
            Err(keyring::Error::NoEntry) => {
                let mut value = zeroize::Zeroizing::new([0u8; 32]);
                rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut *value);
                entry
                    .set_secret(value.as_slice())
                    .map_err(|_| "native credential storage failed")?;
            }
            Ok(_) => {}
            Err(_) => return Err("native credential store unavailable".into()),
        }
    }
    state::entry(dir, "device-key")?
        .set_secret(seed.as_slice())
        .map_err(|_| "native device key storage failed")?;
    persist_auth(dir, &credential)?;
    let auto_publish = write_new_state(dir, &c, &b, &remote, args.no_auto_publish)?;
    Ok(
        json!({"connected":true,"device_id":c.device_id,"owner_sync":false,"activity_permission":false,"capture_coverage":"unknown","automatic_publication":auto_publish["enabled"],"auto_publish":auto_publish,"next":"Install and verify hooks locally; enable sharing only after reviewing local and hosted settings."}),
    )
}
pub async fn run(dir: &std::path::Path, action: Action) -> Result<Value, String> {
    match action {
        Action::Connect(args) => connect(dir, args).await,
        Action::Poll => {
            poll(dir).await?;
            status(dir)
        }
        Action::Status => status(dir),
        Action::CheckNativePolicy => {
            crate::native_capture::policy(dir).await?;
            Ok(json!({"native_policy_authorized":true,"capture_coverage":"unknown"}))
        }
        Action::Login { no_browser } => {
            let c = state::load(dir)?;
            let b = state::base_binding(&c)?;
            validate(&c, &b)?;
            let credential = authenticate(
                &c.server,
                no_browser,
                false,
                network::server_ca(&c)?.as_deref(),
            )
            .await?;
            signed(&c, &credential.token, "policy", &json!({}), 3).await?;
            persist_auth(dir, &credential)?;
            Ok(json!({"authenticated":true,"device_id":c.device_id}))
        }
    }
}
pub fn status(dir: &std::path::Path) -> Result<Value, String> {
    let c = state::load(dir)?;
    if c.device.is_none() {
        return Ok(json!({"registered_device":false,"mode":"legacy_loopback"}));
    }
    let b = state::base_binding(&c)?;
    validate(&c, &b)?;
    Ok(
        json!({"registered_device":true,"device_id":c.device_id,"requested":remote(&c)?,"upstream_auth_current":credential_current(dir).unwrap_or(false),"server_trust":if dir.join(network::SERVER_CA_FILE).exists(){"private_ca"}else{"public_roots"},"capture_coverage":"unknown"}),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn renewal_is_due_a_minute_before_expiry_and_needs_a_stored_provider() {
        let renewable = |expires_at| AuthState {
            expires_at,
            issuer: Some("https://id.example".into()),
            client_id: Some("wk-collector".into()),
        };
        let older = |expires_at| AuthState {
            expires_at,
            ..Default::default()
        };
        let now = 1_000;
        assert_eq!(renewal_step(&renewable(now + 61), now), Renewal::NotDue);
        assert_eq!(
            renewal_step(&renewable(now + 60), now),
            Renewal::Due { usable: true }
        );
        assert_eq!(
            renewal_step(&renewable(now), now),
            Renewal::Due { usable: false }
        );
        assert_eq!(renewal_step(&older(now + 300), now), Renewal::NotDue);
        assert_eq!(
            renewal_step(&older(now + 30), now),
            Renewal::Unrenewable { usable: true }
        );
        assert_eq!(
            renewal_step(&older(now), now),
            Renewal::Unrenewable { usable: false }
        );
    }
    #[test]
    fn sign_ins_saved_before_renewal_existed_still_load() {
        let old: AuthState = serde_json::from_str(r#"{"expires_at":42}"#).unwrap();
        assert_eq!(
            (old.expires_at, old.issuer, old.client_id),
            (42, None, None)
        );
        let written = serde_json::to_string(&AuthState {
            expires_at: 42,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(written, r#"{"expires_at":42}"#);
    }
    use crate::state;
    use ed25519_dalek::SigningKey;
    fn fixture() -> (
        tempfile::TempDir,
        state::Config,
        wk_scope::enrollment::Binding,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        std::fs::create_dir_all(root.join("backend")).unwrap();
        let local = dir.path().join("state");
        std::fs::create_dir(&local).unwrap();
        let b =
            wk_scope::enrollment::Binding::approve(&root, "demo", vec!["backend".into()]).unwrap();
        let c = state::Config {
            root: b.root.clone(),
            binding_file: local.join("binding.json"),
            service: "backend".into(),
            server: "https://team.example".into(),
            model: "local-model".into(),
            inference: "http://127.0.0.1:11434/v1/chat/completions".into(),
            summarizer: crate::state::Summarizer::Local,
            port: 4319,
            account: "workspace".into(),
            device_id: uuid::Uuid::new_v4().to_string(),
            repository: None,
            device: Some(Connection {
                state_dir: local.clone(),
            }),
        };
        state::save(&c.binding_file, &b).unwrap();
        state::save(&local.join("agent.json"), &c).unwrap();
        (dir, c, b)
    }
    #[test]
    fn local_receipt_hash_is_unchanged_by_the_summarizer_field() {
        let (_dir, c, _b) = fixture();
        // The configuration exactly as it was serialized before the summarizer setting existed.
        #[derive(Serialize)]
        struct Before<'a> {
            root: &'a std::path::Path,
            binding_file: &'a std::path::Path,
            service: &'a str,
            server: &'a str,
            model: &'a str,
            inference: &'a str,
            port: u16,
            account: &'a str,
            device_id: &'a str,
            device: &'a Option<Connection>,
            repository: Option<()>,
        }
        let before = Before {
            root: &c.root,
            binding_file: &c.binding_file,
            service: &c.service,
            server: &c.server,
            model: &c.model,
            inference: &c.inference,
            port: c.port,
            account: &c.account,
            device_id: &c.device_id,
            device: &c.device,
            repository: None,
        };
        let by_hand = format!("{:x}", Sha256::digest(serde_json::to_vec(&before).unwrap()));
        assert_eq!(config_hash(&c).unwrap(), by_hand);
        let mut rules = c.clone();
        rules.summarizer = state::Summarizer::Rules;
        assert_ne!(config_hash(&rules).unwrap(), by_hand);
    }
    #[tokio::test]
    async fn connect_rejects_inconsistent_summarizer_flags_before_signing_in() {
        let (dir, c, _b) = fixture();
        let fresh = dir.path().join("fresh");
        std::fs::create_dir(&fresh).unwrap();
        let args = |summarizer, inference: Option<&str>| ConnectArgs {
            binding: c.binding_file.clone(),
            service: "backend".into(),
            server: "https://team.example".into(),
            inference: inference.map(Into::into),
            summarizer,
            model: "local-model".into(),
            port: 4319,
            yes: true,
            no_browser: true,
            test_token: false,
            no_auto_publish: false,
            ca_file: None,
        };
        let e = connect(&fresh, args(Some(state::Summarizer::Local), None))
            .await
            .unwrap_err();
        assert!(e.contains("needs --inference"), "{e}");
        let e = connect(
            &fresh,
            args(
                Some(state::Summarizer::Rules),
                Some("http://127.0.0.1:11434/v1/chat/completions"),
            ),
        )
        .await
        .unwrap_err();
        assert!(e.contains("cannot be combined"), "{e}");
        assert!(!fresh.join("agent.json").exists());
    }
    fn new_collector_dir(
        dir: &tempfile::TempDir,
        c: &state::Config,
    ) -> (std::path::PathBuf, state::Config) {
        let fresh = dir.path().join("new-collector");
        std::fs::create_dir(&fresh).unwrap();
        let mut c = c.clone();
        c.device = Some(Connection {
            state_dir: fresh.clone(),
        });
        (fresh, c)
    }
    #[test]
    fn a_new_collector_gets_publish_on_submit_on_unless_opted_out() {
        let remote = Remote {
            revision: 1,
            settings: DeviceSettings::default(),
        };
        let (dir, c, b) = fixture();
        let (fresh, c_on) = new_collector_dir(&dir, &c);
        let out = write_new_state(&fresh, &c_on, &b, &remote, false).unwrap();
        assert_eq!(out["enabled"], true);
        assert_eq!(out["meaning"], crate::auto_publish::MEANING);
        assert!(out["turn_off"]
            .as_str()
            .unwrap()
            .ends_with(" auto-publish disable"));
        assert!(fresh.join("agent.json").exists() && fresh.join("device-receipt.json").exists());
        assert!(crate::auto_publish::enabled(&fresh, &c_on, &b));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(fresh.join("auto-publish.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let (dir, c, b) = fixture();
        let (fresh, c_off) = new_collector_dir(&dir, &c);
        let out = write_new_state(&fresh, &c_off, &b, &remote, true).unwrap();
        assert_eq!(out["enabled"], false);
        assert!(out["how"]
            .as_str()
            .unwrap()
            .contains("auto-publish enable --yes"));
        assert!(fresh.join("agent.json").exists());
        assert!(!fresh.join("auto-publish.json").exists());
        assert!(!crate::auto_publish::enabled(&fresh, &c_off, &b));
    }
    #[test]
    fn connect_writes_its_state_through_the_one_helper_with_the_flag() {
        let code = include_str!("device.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(code.contains("= write_new_state(dir, &c, &b, &remote, args.no_auto_publish)?"));
        assert_eq!(
            code.matches("write_new_state(").count(),
            2,
            "definition and one call"
        );
        assert_eq!(
            code.matches("state::save(&dir.join(\"agent.json\")")
                .count(),
            1,
            "only the helper marks the collector configured"
        );
    }
    #[test]
    fn status_names_the_server_trust_in_use() {
        let (_dir, c, b) = fixture();
        save_receipt(&c, &b).unwrap();
        let dir = c.device.as_ref().unwrap().state_dir.clone();
        assert_eq!(status(&dir).unwrap()["server_trust"], "public_roots");
        std::fs::write(
            dir.join(network::SERVER_CA_FILE),
            &crate::tls_fixture::pki().ca,
        )
        .unwrap();
        assert_eq!(status(&dir).unwrap()["server_trust"], "private_ca");
    }
    #[tokio::test]
    async fn connect_pins_a_private_ca_only_when_one_is_named_and_leaves_nothing_on_failure() {
        let (dir, c, _b) = fixture();
        let fresh = dir.path().join("fresh");
        std::fs::create_dir(&fresh).unwrap();
        let args = |server: &str, ca_file: Option<std::path::PathBuf>| ConnectArgs {
            binding: c.binding_file.clone(),
            service: "backend".into(),
            server: server.into(),
            inference: None,
            summarizer: None,
            model: "local-model".into(),
            port: 4319,
            yes: true,
            no_browser: true,
            test_token: false,
            no_auto_publish: false,
            ca_file,
        };
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let good = write("ca.pem", &crate::tls_fixture::pki().ca);
        let missing = dir.path().join("missing.pem");
        let junk = write("junk.pem", b"not a certificate");
        let oversized = write("big.pem", &vec![b'A'; 70_000]);
        for bad in [missing, junk, oversized] {
            assert!(connect(&fresh, args("https://127.0.0.1:1", Some(bad)))
                .await
                .is_err());
        }
        let e = connect(&fresh, args("http://127.0.0.1:1", Some(good.clone())))
            .await
            .unwrap_err();
        assert!(e.contains("requires an HTTPS server"), "{e}");
        // A valid bundle with an unreachable server fails at sign-in and leaves no trust behind.
        assert!(connect(&fresh, args("https://127.0.0.1:1", Some(good)))
            .await
            .is_err());
        assert!(!fresh.join("agent.json").exists());
        assert!(!fresh.join(network::SERVER_CA_FILE).exists());
        // Without --ca-file a stale bundle from an interrupted attempt is not trusted.
        std::fs::write(
            fresh.join(network::SERVER_CA_FILE),
            &crate::tls_fixture::pki().ca,
        )
        .unwrap();
        assert!(connect(&fresh, args("https://127.0.0.1:1", None))
            .await
            .is_err());
        assert!(!fresh.join(network::SERVER_CA_FILE).exists());
    }
    #[tokio::test]
    async fn delayed_controls_cannot_roll_back_a_newer_pause_revision() {
        let (_dir, c, b) = fixture();
        save_receipt(&c, &b).unwrap();
        apply_remote(
            &c,
            &b,
            Remote {
                revision: 3,
                settings: DeviceSettings {
                    paused: true,
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
        assert!(apply_remote(
            &c,
            &b,
            Remote {
                revision: 2,
                settings: DeviceSettings::default()
            }
        )
        .await
        .is_err());
        assert_eq!(remote(&c).unwrap().revision, 3);
        assert!(remote(&c).unwrap().settings.paused);
    }
    #[test]
    fn health_content_omits_local_configuration_and_acknowledges_pause() {
        let (_dir, mut c, b) = fixture();
        c.model = "PRIVATE_RAW_CANARY".into();
        let r = Remote {
            revision: 2,
            settings: DeviceSettings {
                paused: true,
                ..Default::default()
            },
        };
        let report = report_content(&c, &b, &r, Queue::Unknown).unwrap();
        let text = serde_json::to_string(&report).unwrap();
        for private in [
            "PRIVATE_RAW_CANARY",
            "binding.json",
            "state_dir",
            "root",
            "inference",
            "session_id",
        ] {
            assert!(!text.contains(private));
        }
        assert_eq!(report.config_revision, 2);
        assert_eq!(report.reason, Reason::RemotePause);
        assert!(report
            .capabilities
            .iter()
            .all(|c| c.status == CapabilityStatus::Unknown));
    }
    #[test]
    fn remote_pause_blocks_capture_but_preserves_control_and_retention_access() {
        let (_dir, c, mut b) = fixture();
        save_receipt(&c, &b).unwrap();
        let dir = c.device.as_ref().unwrap().state_dir.clone();
        state::save(
            &dir.join("device-controls.json"),
            &Remote {
                revision: 2,
                settings: DeviceSettings {
                    paused: true,
                    ..Default::default()
                },
            },
        )
        .unwrap();
        assert!(state::binding(&c).is_err());
        assert!(state::base_binding(&c).is_ok());
        assert!(validate(&c, &b).is_ok());
        b.enabled = false;
        state::save(&c.binding_file, &b).unwrap();
        state::save(
            &dir.join("device-controls.json"),
            &Remote {
                revision: 3,
                settings: DeviceSettings::default(),
            },
        )
        .unwrap();
        assert!(state::binding(&c).is_err());
        assert!(validate(&c, &b).is_ok());
        state::save(
            &dir.join("device-auth.json"),
            &AuthState {
                expires_at: 0,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!credential_current(&dir).unwrap());
        assert!(state::token(&dir, "server-token").is_err());
    }
    #[test]
    fn device_consent_binds_exact_configuration_and_local_approval() {
        let (_dir, c, b) = fixture();
        save_receipt(&c, &b).unwrap();
        assert!(validate(&c, &b).is_ok());
        let mut changed = c.clone();
        changed.server = "https://other.example".into();
        assert!(validate(&changed, &b).is_err());
        let mut different = b;
        different.policy_hash = "aa".repeat(32);
        assert!(validate(&c, &different).is_err());
    }
    #[test]
    fn remote_settings_cannot_override_local_privacy() {
        let remote = DeviceSettings {
            paused: false,
            owner_sync: true,
            activity: true,
        };
        let flags = effective(true, false, false, &remote);
        assert!(flags.paused);
        assert!(!flags.owner_sync);
        assert!(!flags.activity);
        let remote = DeviceSettings {
            paused: true,
            ..Default::default()
        };
        assert!(effective(false, true, true, &remote).paused);
    }
    #[test]
    fn request_signature_binds_origin_route_and_exact_body() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let id = uuid::Uuid::new_v4();
        let nonce = uuid::Uuid::new_v4();
        let proof = proof_headers(
            &key,
            "https://team.example",
            "POST",
            "/collector/policy",
            10,
            nonce,
            id,
            "upstream-token",
            b"{}",
        )
        .unwrap();
        let sig = ed25519_dalek::Signature::from_slice(
            &hex::decode(proof.get("x-wk-signature").unwrap()).unwrap(),
        )
        .unwrap();
        for (origin, path, body, expected) in [
            (
                "https://team.example",
                "/collector/policy",
                b"{}".as_slice(),
                true,
            ),
            (
                "https://other.example",
                "/collector/policy",
                b"{}".as_slice(),
                false,
            ),
            (
                "https://team.example",
                "/collector/cards",
                b"{}".as_slice(),
                false,
            ),
            (
                "https://team.example",
                "/collector/policy",
                b"{} ".as_slice(),
                false,
            ),
        ] {
            assert_eq!(
                key.verifying_key()
                    .verify_strict(
                        &signing_bytes(origin, "POST", path, 10, nonce, id, "upstream-token", body),
                        &sig
                    )
                    .is_ok(),
                expected
            )
        }
    }
    /// Produced with ed25519-dalek 2.2.0 (curve25519-dalek 4.1.3). Device keys stored before the
    /// RUSTSEC-2026-0620 upgrade must keep their registered public key and proof signatures.
    #[test]
    fn device_keys_and_proofs_match_ed25519_dalek_2() {
        let public = "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c";
        let signature = "4ba2e7f6883a5605c43d5f4c0778e8a8ecd056933cd0b6355587c9c538a0ff8db930dc4cd3c4f49f468dc5baab9c9b54056789a583a4d09942d7a8da3499ba0a";
        let key = SigningKey::from_bytes(&[7; 32]);
        assert_eq!(hex::encode(key.verifying_key().to_bytes()), public);
        let nonce = uuid::Uuid::from_u128(0x1111_1111_1111_4111_8111_1111_1111_1111);
        let id = uuid::Uuid::from_u128(0x2222_2222_2222_4222_8222_2222_2222_2222);
        let proof = proof_headers(
            &key,
            "https://team.example",
            "POST",
            "/collector/policy",
            10,
            nonce,
            id,
            "upstream-token",
            b"{}",
        )
        .unwrap();
        assert_eq!(proof.get("x-wk-signature").unwrap(), signature);
        let old: [u8; 32] = hex::decode(public).unwrap().try_into().unwrap();
        let old = ed25519_dalek::VerifyingKey::from_bytes(&old).unwrap();
        let sig = ed25519_dalek::Signature::from_slice(&hex::decode(signature).unwrap()).unwrap();
        let message = signing_bytes(
            "https://team.example",
            "POST",
            "/collector/policy",
            10,
            nonce,
            id,
            "upstream-token",
            b"{}",
        );
        assert!(!old.is_weak());
        assert!(old.verify_strict(&message, &sig).is_ok());
    }
    #[test]
    fn unsigned_collectors_are_only_allowed_on_literal_loopback() {
        assert!(require_device_for_remote("http://127.0.0.1:4141", false).is_ok());
        assert!(require_device_for_remote("https://team.example", false).is_err());
        assert!(require_device_for_remote("https://team.example", true).is_ok());
    }
}
