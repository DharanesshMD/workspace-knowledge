mod assistant_draft;
mod assistant_prompt;
mod auto_publish;
mod chat;
mod compliance;
mod cursor_capture;
mod cursor_source;
mod daemon;
mod device;
mod gap;
mod memory_import;
mod memory_map;
mod memory_sources;
mod memory_split;
#[cfg(test)]
mod modelfree_e2e;
mod native_login;
mod network;
mod personal_sync;
mod process;
mod protection;
#[allow(dead_code)] // Integrated by the following transport task.
mod repository;
mod rules_draft;
mod state;
mod support_hint;
mod team;
#[cfg(test)]
mod tls_fixture {
    pub use wk_login::test_support::*;
}
use clap::{Parser, Subcommand};
use rand::RngCore;
use serde_json::{json, Value};
use std::{io::Read, path::PathBuf};
#[derive(Parser)]
#[command(
    name = "wk-agent",
    version,
    about = "Private workspace collector; native credentials required"
)]
struct Cli {
    #[arg(long)]
    state_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Init {
        #[arg(long)]
        binding: PathBuf,
        #[arg(long)]
        service: String,
        #[arg(long)]
        server: String,
        /// Loopback model endpoint; omit it to build drafts from rules instead.
        #[arg(long)]
        inference: Option<String>,
        /// local drafts with a model on this machine; rules builds drafts from the
        /// conversation's structure. Defaults to rules when --inference is absent.
        #[arg(long, value_enum)]
        summarizer: Option<state::Summarizer>,
        /// Model name sent to the local endpoint; ignored with --summarizer rules.
        #[arg(long, default_value = "local-model")]
        model: String,
        #[arg(long, default_value_t = 4319)]
        port: u16,
        #[arg(long)]
        yes: bool,
        /// Do not turn on publish-on-submit for this new collector (it is on by default and still
        /// needs the server operator to enable it).
        #[arg(long)]
        no_auto_publish: bool,
    },
    Serve,
    /// Connect a hosted collector through upstream sign-in and a bound installation key.
    Device {
        #[command(subcommand)]
        action: device::Action,
    },
    /// Opt into version-pinned native capture in the enrolled service.
    NativeEnroll {
        #[arg(long)]
        client: String,
        #[arg(long)]
        yes: bool,
    },
    /// Disable native capture before removing hook configuration.
    NativeDisable {
        #[arg(long)]
        client: String,
    },
    /// Opt in to private Cursor 3.23.23 local session recovery (24 hours, reviewed sharing).
    CursorEnroll {
        #[arg(long)]
        yes: bool,
    },
    Hook {
        #[arg(long)]
        client: String,
        #[arg(long)]
        event: String,
    },
    Process,
    Drafts {
        #[arg(long, default_value = "")]
        after: String,
    },
    Submit {
        #[arg(long)]
        id: String,
        #[arg(long)]
        reviewed: bool,
    },
    /// Configure owner-only hosted summary synchronization (off by default).
    OwnerSync {
        action: String,
        #[arg(long)]
        yes: bool,
    },
    Doctor,
    Auth,
    /// Publish your assistant-written cards on `draft`, without the submit review step (off by default).
    AutoPublish {
        /// enable | disable | status
        action: String,
        #[arg(long)]
        yes: bool,
    },
    /// Pause, resume or show sharing of your live activity ("who is working on what").
    Activity {
        /// pause | resume | status
        action: String,
    },
    /// Bind an operator-approved server repository ID to this approved workspace.
    RepositoryEnroll {
        #[arg(long)]
        repository_id: String,
        #[arg(long)]
        git_dir: Option<PathBuf>,
        #[arg(long)]
        yes: bool,
    },
    /// Show source-backed contributor and rationale context for repository files.
    Context {
        #[arg(long = "file", required = true)]
        files: Vec<String>,
        #[arg(long, default_value = "edit")]
        operation_class: String,
    },
    /// Manage the separate pre-edit confirmation gate.
    Protect {
        #[command(subcommand)]
        action: protection::Action,
    },
    /// Claude Code pre-tool hook; errors are returned as a blocking decision.
    ProtectHook {
        #[arg(long)]
        client: String,
        #[arg(long)]
        version: String,
    },
    ResetCapture {
        #[arg(long)]
        yes: bool,
    },
    Config {
        #[arg(long)]
        client: String,
    },
    Install {
        #[arg(long)]
        client: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// Store a card written by your assistant as a private draft (reads JSON on standard input).
    Draft {
        /// Which assistant wrote it (label only): claude-code, copilot, codex or other.
        #[arg(long, default_value = "other")]
        client: String,
    },
    /// Print the instructions that make an assistant write a private draft summary.
    Prompt {
        #[arg(long)]
        client: String,
        /// Print only the instruction text, so it can be redirected to a file.
        #[arg(long)]
        raw: bool,
    },
    Uninstall {
        #[arg(long)]
        client: String,
        #[arg(long)]
        file: PathBuf,
    },
    Chat {
        #[arg(long)]
        message_file: PathBuf,
        #[arg(long)]
        session: Option<String>,
    },
    Import {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        session: String,
        #[arg(long)]
        approve_transcript: bool,
    },
    /// Import CLAUDE.md, AGENTS.md and Claude Code project notes as private drafts.
    Memory {
        /// scan | import
        action: String,
        #[arg(long)]
        yes: bool,
        /// Claude Code project note to include; repeat per file.
        #[arg(long)]
        file: Vec<PathBuf>,
    },
    Compliance {
        #[arg(long)]
        binding: PathBuf,
    },
}
/// The `doctor` line that tells which summarizer this setup uses.
fn summarizer_status(c: &state::Config) -> &'static str {
    c.summarizer.as_str()
}
fn stdin_limited() -> Result<String, String> {
    let mut s = String::new();
    std::io::stdin()
        .take(256 * 1024 + 1)
        .read_to_string(&mut s)
        .map_err(|_| "invalid input")?;
    if s.len() > 256 * 1024 {
        return Err("input too large".into());
    }
    Ok(s)
}
/// A hook event that could not be handed to `serve`; its session was recorded as incomplete.
const DELIVERY_FAILED: &str = "capture delivery failed";
/// When an enrolled native client was updated (or its approval changed), its hooks can no longer
/// be verified. Turn native capture off for that client alone, rather than stopping every
/// draft: its records are already re-checked against the current enrollment before drafting.
fn native_capture_off(dir: &std::path::Path, client: &str, error: &str) -> bool {
    let Ok(native) = native_enrollment::parse_client(client) else {
        return false;
    };
    if !matches!(
        error,
        "native_version_unverified" | "native_enrollment_changed"
    ) {
        return false;
    }
    if native_enrollment::disable(dir, native).is_err() {
        return false;
    }
    eprintln!("workspace knowledge: native capture for {client} is now off ({error}); run `wk-agent native-enroll` again once the installed version is supported");
    true
}
#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let fallback = match &cli.command {
        Command::Hook { client, event } => {
            Some((client.clone(), wk_adapters::success(client, event)))
        }
        _ => None,
    };
    let directory = cli.state_dir.clone();
    let raw = matches!(&cli.command, Command::Prompt { raw: true, .. });
    match run(cli).await {
        Ok(Value::String(text)) if raw => print!("{text}"),
        Ok(v) => println!("{v}"),
        Err(e) => {
            if let Some((client, output)) = fallback {
                if let Ok(dir) = state::private_dir(&directory, false) {
                    // A failed delivery already recorded its session; a client whose version or
                    // approval changed is switched off instead; anything else stops drafting.
                    if e != DELIVERY_FAILED && !native_capture_off(&dir, &client, &e) {
                        let _ = gap::record(&dir, None);
                    }
                }
                println!("{output}");
                eprintln!("workspace knowledge capture unavailable; coverage is partial");
            } else {
                let help = support_hint::explain(&e);
                eprintln!(
                    "{}",
                    match help {
                        Some(h) => json!({"error":e,"help":h}),
                        None => json!({"error":e}),
                    }
                );
                std::process::exit(2);
            }
        }
    }
}
async fn run(cli: Cli) -> Result<Value, String> {
    let create = matches!(
        &cli.command,
        Command::Init { .. }
            | Command::Device {
                action: device::Action::Connect(_)
            }
    );
    let state = state::private_dir(&cli.state_dir, create)?;
    // Renew a sign-in that is about to expire, so commands keep working when `serve` (which
    // renews on its own) is not running. A failure is not fatal here: a command that needs the
    // server then reports that the sign-in expired. Capture hooks never wait on the network.
    let skip_renewal = matches!(
        &cli.command,
        Command::Init { .. }
            | Command::Hook { .. }
            | Command::Prompt { .. }
            | Command::Device {
                action: device::Action::Connect(_) | device::Action::Login { .. }
            }
    );
    if !skip_renewal {
        let _ = device::renew_if_needed(&state).await;
    }
    match cli.command {
        Command::Device { action } => device::run(&state, action).await,
        Command::Init {
            binding,
            service,
            server,
            inference,
            summarizer,
            model,
            port,
            yes,
            no_auto_publish,
        } => {
            if !yes {
                return Err(
                    "pass --yes after reviewing product, service and summarizer scope".into(),
                );
            }
            if state.join("agent.json").exists() {
                return Err("agent already configured; refusing credential rotation".into());
            }
            let b: wk_scope::enrollment::Binding =
                serde_json::from_str(&state::read(&binding, 65536)?)
                    .map_err(|_| "invalid local approval")?;
            if state.starts_with(&b.root)
                || !b.services.contains(&service)
                || !b.eligible(&b.root.join(&service))
            {
                return Err("invalid approval or state location".into());
            }
            network::server_url(&server)?;
            let (summarizer, inference, model) =
                state::resolve_summarizer(summarizer, inference, model)?;
            let token = zeroize::Zeroizing::new(
                std::env::var("WK_ACCESS_TOKEN")
                    .map_err(|_| "WK_ACCESS_TOKEN required for enrollment")?,
            );
            let c = state::Config {
                root: b.root.clone(),
                binding_file: binding.canonicalize().map_err(|_| "approval unavailable")?,
                service,
                server,
                model,
                inference,
                summarizer,
                port,
                account: "workspace".into(),
                device_id: uuid::Uuid::new_v4().to_string(),

                repository: None,

                device: None,
            };
            let policy = network::policy(&c, &b, &token).await?;
            network::post(&c,&token,"/v1/workspace-bindings",&json!({"product":b.product,"device_id":c.device_id,"approval_hash":b.policy_hash,"services":[c.service],"policy_revision":policy["policy_revision"]})).await?;
            for purpose in ["capture-key", "ipc-key"] {
                let e = state::entry(&state, purpose)?;
                match e.get_secret() {
                    Err(keyring::Error::NoEntry) => {
                        let mut key = [0u8; 32];
                        rand::rngs::OsRng.fill_bytes(&mut key);
                        e.set_secret(&key)
                            .map_err(|_| "native key storage failed")?;
                        zeroize::Zeroize::zeroize(&mut key);
                    }
                    Ok(_) => {}
                    Err(_) => return Err("native credential store unavailable".into()),
                }
            }
            state::entry(&state, "server-token")?
                .set_secret(token.as_bytes())
                .map_err(|_| "native key storage failed")?;
            let auto_publish = auto_publish::initial(&state, &c, &b, no_auto_publish)?;
            state::save(&state.join("agent.json"), &c)?;
            Ok(
                json!({"enrolled":true,"capture_enabled":false,"next":"wk-agent serve","automatic_publication":auto_publish["enabled"],"auto_publish":auto_publish}),
            )
        }
        Command::CursorEnroll { yes } => {
            if !yes {
                return Err("pass --yes to allow private recovery of callback-bound Cursor 3.23.23 local sessions for 24 hours; sharing requires review".into());
            }
            let c = state::load(&state)?;
            let b = state::binding(&c)?;
            let t = state::token(&state, "server-token")?;
            network::policy(&c, &b, &t).await?;
            cursor_source::enroll(&state)?;
            Ok(
                json!({"native_cursor_enrolled":true,"version":cursor_source::VERSION,"surface":"agents-local","raw_ttl_hours":24,"automatic_publication":false,"missed_initial_sessions":"undetectable"}),
            )
        }
        Command::NativeEnroll { client, yes } => {
            if !yes {
                return Err("review native capture boundaries, then pass --yes".into());
            }
            let client = native_enrollment::parse_client(&client)?;
            let c = state::load(&state)?;
            let b = state::binding(&c)?;
            let token = state::token(&state, "server-token")?;
            network::policy(&c, &b, &token).await?;
            native_enrollment::enroll(&state, client)?;
            Ok(json!({"enrolled":true,"automatic_publication":false,"raw_ttl_hours":24}))
        }
        Command::NativeDisable { client } => {
            let client = native_enrollment::parse_client(&client)?;
            let _guard = native_capture::lock(&state).await?;
            native_enrollment::disable(&state, client)?;
            native_capture::clear(&state, Some(client))?;
            Ok(json!({"disabled":true}))
        }
        Command::Serve => daemon::serve(state).await,
        Command::Hook { client, event } => {
            let mut input: Value =
                serde_json::from_str(&stdin_limited()?).map_err(|_| "invalid hook")?;
            if client == "antigravity" && input.get("hook_event_name").is_none() {
                input
                    .as_object_mut()
                    .ok_or("invalid hook")?
                    .insert("hook_event_name".into(), json!(event));
            }
            if let Ok(native) = native_enrollment::parse_client(&client) {
                if native_enrollment::disabled(&state, native)? {
                    return Ok(wk_adapters::success(&client, &event));
                }
                native_enrollment::verify_emitter(&state, native)?;
                input
                    .as_object_mut()
                    .ok_or("invalid hook")?
                    .insert("_wk_emitter_verified".into(), json!(true));
            }
            if input["hook_event_name"] != event {
                return Err("hook event mismatch".into());
            }
            if daemon::send(&state, json!({"client":client,"payload":input}))
                .await
                .is_err()
            {
                gap::record(&state, gap::session_of(&state, &client, &input).as_deref())?;
                return Err(DELIVERY_FAILED.into());
            }
            // Team notices are best effort and bounded so the agent is never held up.
            let context = tokio::time::timeout(
                std::time::Duration::from_millis(1500),
                team::on_hook(&state, &client, &event, &input),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
            Ok(wk_adapters::team_context::output(
                &client,
                &event,
                context.as_deref(),
            ))
        }
        Command::OwnerSync { action, yes } => personal_sync::configure(&state, &action, yes).await,
        Command::Process => process::run(&state).await,
        Command::Drafts { after } => process::list(&state, &after),
        Command::Submit { id, reviewed } => {
            if !reviewed {
                return Err("review the private summary first and pass --reviewed".into());
            }
            process::submit(&state, &id).await
        }
        Command::Auth => {
            let c = state::load(&state)?;
            if c.device.is_some() {
                return Err("hosted devices use device login; token replacement through the legacy command is disabled".into());
            }
            let b = state::binding(&c)?;
            let t = zeroize::Zeroizing::new(
                std::env::var("WK_ACCESS_TOKEN").map_err(|_| "WK_ACCESS_TOKEN required")?,
            );
            network::policy(&c, &b, &t).await?;
            state::entry(&state, "server-token")?
                .set_secret(t.as_bytes())
                .map_err(|_| "credential update failed")?;
            Ok(json!({"credential_updated":true}))
        }
        Command::Activity { action } => team::activity(&state, &action).await,
        Command::AutoPublish { action, yes } => auto_publish::command(&state, &action, yes).await,
        Command::RepositoryEnroll {
            repository_id,
            git_dir,
            yes,
        } => team::enroll_repository(&state, &repository_id, git_dir.as_deref(), yes).await,
        Command::Context {
            files,
            operation_class,
        } => team::change_context(&state, &files, &operation_class).await,
        Command::Protect { action } => match action {
            protection::Action::Enroll { settings_file, yes } => {
                protection::enroll(&state, &settings_file, yes)
            }
            protection::Action::Status => Ok(protection::status(&state)),
            protection::Action::Disable { settings_file } => {
                protection::disable(&state, &settings_file)
            }
        },
        Command::ProtectHook { client, version } => {
            Ok(protection::run_hook(&state, &client, &version).await)
        }
        Command::ResetCapture { yes } => {
            if !yes {
                return Err("--yes closes all pending capture sessions and discards their private drafts; start a genuinely new client session afterward".into());
            }
            let _guard = native_capture::lock(&state).await?;
            let mut store = state::store(&state)?;
            loop {
                let rows = store.pending(daemon::now()?)?;
                if rows.is_empty() {
                    break;
                }
                for (id, _) in rows {
                    store.ack(&id)?;
                }
            }
            gap::clear(&state)?;
            Ok(json!({"closed_pending_sessions":true,"new_client_session_required":true}))
        }
        Command::Doctor => {
            let c = state::load(&state)?;
            let b = state::binding(&c);
            let secure = state::secret(&state, "capture-key").is_ok();
            let member = match &b {
                Ok(b) => match state::token(&state, "server-token") {
                    Ok(t) => network::policy(&c, b, &t).await.is_ok(),
                    Err(_) => false,
                },
                Err(_) => false,
            };
            let daemon = daemon::health(&state)
                .await
                .unwrap_or(json!({"available":false}));
            let auto_publish = b
                .as_ref()
                .is_ok_and(|b| auto_publish::enabled(&state, &c, b));
            Ok(
                json!({"native_clients":native_capture::status(&state).unwrap_or(json!({"unavailable":true})),"native_cursor":cursor_capture::status(&state).unwrap_or(json!({"unavailable":true})),"code_change_protection":protection::status(&state),"summarizer":summarizer_status(&c),"scope_approved":b.is_ok(),"native_key_available":secure,"membership_current":member,"collector":daemon,"clients":wk_adapters::capabilities(),"mcp_handshake":"not_checked","capture_gap":gap::status(&state),"auto_publish":auto_publish,"publication":if auto_publish {"assistant_cards_without_review"} else {"review_required"}}),
            )
        }
        Command::Config { client } => wk_adapters::config(
            &client,
            &std::env::current_exe().map_err(|_| "executable unavailable")?,
            &state,
        ),
        Command::Install { client, file, yes } => {
            if !yes {
                return Err(
                    "review wk-agent config output first, then pass --yes for the explicit file"
                        .into(),
                );
            }
            state::binding(&state::load(&state)?)?;
            if !file.is_absolute() {
                return Err("explicit absolute config path required".into());
            }
            let fragment = wk_adapters::config(
                &client,
                &std::env::current_exe().map_err(|_| "executable unavailable")?,
                &state,
            )?;
            let old: Value = if file.exists() {
                serde_json::from_str(&state::read(&file, 1024 * 1024)?)
                    .map_err(|_| "config must be strict JSON; JSONC left unchanged")?
            } else {
                json!({})
            };
            let result = wk_adapters::install::merge(&old, &fragment)?;
            let receipt = state.join(format!("install-{client}.json"));
            if receipt.exists() {
                let saved: Value = serde_json::from_str(&state::read(&receipt, 1024 * 1024)?)
                    .map_err(|_| "invalid install receipt")?;
                if saved["file"] != file.to_string_lossy().as_ref() {
                    return Err("client already installed in another file".into());
                }
            } else {
                state::save(&state.join(format!("backup-{client}.json")), &old)?;
            }
            state::save(&file, &result)?;
            state::save(&receipt, &json!({"file":file,"fragment":fragment}))?;
            Ok(json!({"installed":true,"live_verified":false}))
        }
        Command::Draft { client } => {
            assistant_draft::valid_client(&client)?;
            let text = stdin_limited()?;
            assistant_draft::run(&state, &client, &text).await
        }
        Command::Prompt { client, raw } => assistant_prompt::output(
            &client,
            &std::env::current_exe().map_err(|_| "executable unavailable")?,
            &state,
            raw,
        ),
        Command::Uninstall { client, file } => {
            if let Ok(native) = native_enrollment::parse_client(&client) {
                let _guard = native_capture::lock(&state).await?;
                native_enrollment::disable(&state, native)?;
                native_capture::clear(&state, Some(native))?;
            }
            if !wk_contracts::valid_id(&client) {
                return Err("invalid client".into());
            }
            let receipt = state.join(format!("install-{client}.json"));
            let saved: Value = serde_json::from_str(&state::read(&receipt, 1024 * 1024)?)
                .map_err(|_| "invalid install receipt")?;
            if saved["file"] != file.to_string_lossy().as_ref() {
                return Err("config does not match owned installation".into());
            }
            let existing: Value = serde_json::from_str(&state::read(&file, 1024 * 1024)?)
                .map_err(|_| "config must be strict JSON; left unchanged")?;
            state::save(
                &file,
                &wk_adapters::install::remove(&existing, &saved["fragment"])?,
            )?;
            std::fs::remove_file(receipt).map_err(|_| "cannot clear receipt")?;
            Ok(json!({"owned_entries_removed":true,"modified_entries_preserved":true}))
        }
        Command::Chat {
            message_file,
            session,
        } => chat::run(&state, &message_file, session).await,
        Command::Import {
            file,
            session,
            approve_transcript,
        } => chat::import(&state, &file, &session, approve_transcript).await,
        Command::Memory { action, yes, file } => {
            memory_import::command(&state, &action, yes, &file).await
        }
        Command::Compliance { binding } => compliance::poll(&state, &binding).await,
    }
}

mod native_enrollment;

mod antigravity_source;

mod native_capture;

mod native_process;

#[cfg(test)]
mod cli_tests {
    use super::{Cli, Command};
    use clap::Parser;

    #[test]
    fn init_needs_no_inference_and_validates_the_summarizer_flag() {
        let init = |extra: &[&str]| {
            let mut args = vec![
                "wk-agent",
                "--state-dir",
                "/s",
                "init",
                "--binding",
                "/b",
                "--service",
                "backend",
                "--server",
                "http://127.0.0.1:4318",
                "--yes",
            ];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args)
        };
        match init(&[]).unwrap().command {
            Command::Init {
                inference,
                summarizer,
                ..
            } => assert!(inference.is_none() && summarizer.is_none()),
            _ => panic!("expected init"),
        }
        match init(&["--summarizer", "rules"]).unwrap().command {
            Command::Init { summarizer, .. } => {
                assert_eq!(summarizer, Some(crate::state::Summarizer::Rules))
            }
            _ => panic!("expected init"),
        }
        assert!(init(&["--summarizer", "bogus"]).is_err());
    }

    #[test]
    fn connect_validates_the_summarizer_flag_and_needs_no_inference() {
        let connect = |summarizer: &str| {
            Cli::try_parse_from([
                "wk-agent",
                "--state-dir",
                "/s",
                "device",
                "connect",
                "--binding",
                "/b",
                "--service",
                "backend",
                "--server",
                "https://team.example",
                "--summarizer",
                summarizer,
            ])
        };
        assert!(connect("rules").is_ok());
        assert!(connect("bogus").is_err());
    }

    #[test]
    fn new_collectors_can_opt_out_of_auto_publish_at_connect_and_init() {
        let connect = |extra: &[&str]| {
            let mut args = vec![
                "wk-agent",
                "--state-dir",
                "/s",
                "device",
                "connect",
                "--binding",
                "/b",
                "--service",
                "backend",
                "--server",
                "https://team.example",
            ];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args).unwrap().command
        };
        assert!(matches!(connect(&[]), Command::Device {
            action: crate::device::Action::Connect(a) } if !a.no_auto_publish));
        assert!(matches!(connect(&["--no-auto-publish"]), Command::Device {
            action: crate::device::Action::Connect(a) } if a.no_auto_publish));
        let init = |extra: &[&str]| {
            let mut args = vec![
                "wk-agent",
                "--state-dir",
                "/s",
                "init",
                "--binding",
                "/b",
                "--service",
                "backend",
                "--server",
                "http://127.0.0.1:4318",
                "--yes",
            ];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args).unwrap().command
        };
        assert!(matches!(init(&[]), Command::Init { no_auto_publish, .. } if !no_auto_publish));
        assert!(matches!(init(&["--no-auto-publish"]),
            Command::Init { no_auto_publish, .. } if no_auto_publish));
    }

    #[test]
    fn doctor_names_the_summarizer() {
        let mut c: crate::state::Config = serde_json::from_str(r#"{"root":"/w","binding_file":"/b.json","service":"backend","server":"http://127.0.0.1:4318","model":"m","inference":"http://127.0.0.1:11434/v1/chat/completions","port":4319,"account":"workspace","device_id":"d"}"#).unwrap();
        assert_eq!(super::summarizer_status(&c), "local");
        c.summarizer = crate::state::Summarizer::Rules;
        assert_eq!(super::summarizer_status(&c), "rules");
    }

    #[test]
    fn prompt_command_takes_a_client() {
        let cli = Cli::try_parse_from([
            "wk-agent",
            "--state-dir",
            "/private/wk",
            "prompt",
            "--client",
            "codex",
        ])
        .unwrap();
        assert!(
            matches!(cli.command, Command::Prompt { client, raw } if client == "codex" && !raw)
        );
        let raw = Cli::try_parse_from([
            "wk-agent",
            "--state-dir",
            "/private/wk",
            "prompt",
            "--client",
            "codex",
            "--raw",
        ])
        .unwrap();
        assert!(matches!(raw.command, Command::Prompt { raw: true, .. }));
        assert!(Cli::try_parse_from(["wk-agent", "--state-dir", "/private/wk", "prompt"]).is_err());
    }

    #[test]
    fn draft_command_takes_an_optional_client() {
        let parse = |extra: &[&str]| {
            let mut args = vec!["wk-agent", "--state-dir", "/private/wk", "draft"];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args).unwrap().command
        };
        assert!(matches!(parse(&[]), Command::Draft { client } if client == "other"));
        assert!(
            matches!(parse(&["--client", "codex"]), Command::Draft { client } if client == "codex")
        );
    }

    #[test]
    fn auto_publish_command_takes_an_action_and_an_optional_yes() {
        let parse = |extra: &[&str]| {
            let mut args = vec!["wk-agent", "--state-dir", "/private/wk", "auto-publish"];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args)
        };
        assert!(matches!(parse(&["enable", "--yes"]).unwrap().command,
            Command::AutoPublish { action, yes } if action == "enable" && yes));
        assert!(matches!(parse(&["status"]).unwrap().command,
            Command::AutoPublish { action, yes } if action == "status" && !yes));
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn memory_command_accepts_repeated_explicit_files() {
        let cli = Cli::try_parse_from([
            "wk-agent",
            "--state-dir",
            "/private/wk",
            "memory",
            "import",
            "--yes",
            "--file",
            "/notes/one.md",
            "--file",
            "/notes/two.md",
        ])
        .unwrap();
        assert!(matches!(cli.command, Command::Memory { action, yes, file }
            if action == "import" && yes && file.len() == 2));
    }

    #[test]
    fn context_command_requires_explicit_files_and_parses_operation_class() {
        let cli = Cli::try_parse_from([
            "wk-agent",
            "--state-dir",
            "/private/wk",
            "context",
            "--file",
            "backend/retry.rs",
            "--operation-class",
            "multi_edit",
        ])
        .unwrap();
        assert!(
            matches!(cli.command, Command::Context { files, operation_class }
            if files == ["backend/retry.rs"] && operation_class == "multi_edit")
        );
        assert!(
            Cli::try_parse_from(["wk-agent", "--state-dir", "/private/wk", "context"]).is_err()
        );
    }
}
