//! Missed capture. An event that never reached the private journal leaves its session
//! incomplete, so that session must never be drafted. When the session is known, only it is
//! held: the next processing pass records a `capture_gap` event for it, which the journal turns
//! into a content-free hold, and every other session carries on. When it is not known (the hook
//! could not be read, or the client keeps its own native session records), the whole collector
//! stops drafting until the developer resets into a clean session, as before.
use crate::state;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::Path;

/// The marker that stops all drafting until `reset-capture`.
const GLOBAL: &str = "capture-gap.json";
/// One file per session whose capture missed an event, waiting to be held.
const SESSIONS: &str = "capture-gaps";

/// Record a missed event: for `session` when it is known, otherwise for the whole collector.
pub fn record(dir: &Path, session: Option<&str>) -> Result<(), String> {
    match session.filter(|s| !s.is_empty() && s.len() <= 256) {
        Some(session) => {
            let pending = state::private_dir(&dir.join(SESSIONS), true)?;
            let name = format!("{:x}.json", Sha256::digest(session.as_bytes()));
            state::save(&pending.join(name), &json!({ "session_id": session }))
        }
        None => state::save(&dir.join(GLOBAL), &json!({"gap":true})),
    }
}

/// The session a plain hook event belongs to. Clients with their own native records (enrolled
/// native capture, Cursor recovery) have none here, so a miss there stops all drafting.
pub fn session_of(dir: &Path, client: &str, payload: &serde_json::Value) -> Option<String> {
    let native = crate::native_enrollment::parse_client(client).is_ok()
        || (client == "cursor" && dir.join("cursor-consent.json").exists());
    if native {
        return None;
    }
    wk_adapters::normalize(client, payload)
        .ok()
        .flatten()
        .map(|o| o.session)
}

/// Whether a miss that could not be tied to one session stops all drafting.
pub fn blocks_all(dir: &Path) -> bool {
    dir.join(GLOBAL).exists()
}

/// How many sessions are waiting to be held.
pub fn waiting(dir: &Path) -> usize {
    std::fs::read_dir(dir.join(SESSIONS)).map_or(0, |entries| entries.count())
}

/// Hold every session that missed an event, then forget the record. A session that has no
/// journal yet is created already held, so its later events are dropped too.
pub fn settle(dir: &Path) -> Result<usize, String> {
    if waiting(dir) == 0 {
        return Ok(0);
    }
    let c = state::load(dir)?;
    // The approval as granted, even while paused: holding a session needs no capture permission.
    let b = state::base_binding(&c)?;
    settle_into(dir, &c, &b, &mut state::store(dir)?, crate::daemon::now()?)
}
fn settle_into(
    dir: &Path,
    c: &state::Config,
    b: &wk_scope::enrollment::Binding,
    store: &mut wk_local::LocalStore,
    now: i64,
) -> Result<usize, String> {
    let Ok(entries) = std::fs::read_dir(dir.join(SESSIONS)) else {
        return Ok(0);
    };
    let mut held = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let record: serde_json::Value = serde_json::from_str(&state::read(&path, 4096)?)
            .map_err(|_| "invalid capture gap record")?;
        let session = record["session_id"]
            .as_str()
            .ok_or("invalid capture gap record")?;
        let event = json!({"schema_version":1,"event_id":format!("capture-gap-{now}"),"session_id":session,"agent_id":"collector","turn_id":"unattributed-turn","sequence":0,"kind":"capture_gap","path":c.root.join(&c.service),"text":""});
        wk_capture::journal::ingest(store, b, &event.to_string(), now)?;
        std::fs::remove_file(&path).map_err(|_| "cannot clear capture gap record")?;
        held += 1;
    }
    Ok(held)
}

/// Forget every recorded miss. Used by `reset-capture` after it closes pending sessions.
pub fn clear(dir: &Path) -> Result<(), String> {
    let global = dir.join(GLOBAL);
    if global.exists() {
        std::fs::remove_file(global).map_err(|_| "cannot clear gap marker")?;
    }
    let pending = dir.join(SESSIONS);
    if pending.exists() {
        std::fs::remove_dir_all(pending).map_err(|_| "cannot clear gap marker")?;
    }
    Ok(())
}

/// What `doctor` says about missed capture.
pub fn status(dir: &Path) -> serde_json::Value {
    if blocks_all(dir) {
        json!({"state":"blocking","next":"an event could not be tied to a session, so drafting is stopped; start a new client session, then run `wk-agent --state-dir DIR reset-capture --yes` (pending drafts are discarded)"})
    } else if waiting(dir) > 0 {
        json!({"state":"sessions_held","sessions":waiting(dir),"next":"sessions that missed an event are held when the collector next processes; other sessions are unaffected"})
    } else {
        json!({"state":"none"})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn setup() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        state::Config,
        wk_scope::enrollment::Binding,
        wk_local::LocalStore,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("workspace");
        std::fs::create_dir_all(root.join("backend")).unwrap();
        let dir = state::private_dir(&base.join("state"), true).unwrap();
        let b =
            wk_scope::enrollment::Binding::approve(&root, "demo", vec!["backend".into()]).unwrap();
        let c = state::Config {
            root: b.root.clone(),
            binding_file: dir.join("binding.json"),
            service: "backend".into(),
            server: "http://127.0.0.1:4318".into(),
            model: String::new(),
            inference: String::new(),
            summarizer: state::Summarizer::Rules,
            port: 4319,
            account: "workspace".into(),
            device_id: "d".into(),
            repository: None,
            device: None,
        };
        let store =
            wk_local::LocalStore::open(&dir.join("journal.db"), [7; 32], 1_000_000).unwrap();
        (temp, dir, c, b, store)
    }
    fn ingest(
        store: &mut wk_local::LocalStore,
        c: &state::Config,
        b: &wk_scope::enrollment::Binding,
        session: &str,
        text: &str,
    ) {
        let event = json!({"schema_version":1,"event_id":format!("{session}-{text}"),"session_id":session,"agent_id":"main","turn_id":"one","sequence":1,"kind":"user_prompt","path":c.root.join("backend"),"text":text});
        wk_capture::journal::ingest(store, b, &event.to_string(), 100).unwrap();
    }
    fn session(store: &wk_local::LocalStore, b: &wk_scope::enrollment::Binding, id: &str) -> Value {
        let identity = serde_json::to_vec(&(&b.root, &b.product, id)).unwrap();
        let key = format!("session:{:x}", Sha256::digest(identity));
        serde_json::from_slice(&store.read_record(&key, 100).unwrap().unwrap()).unwrap()
    }

    #[test]
    fn a_missed_event_holds_only_its_own_session() {
        let (_t, dir, c, b, mut store) = setup();
        ingest(&mut store, &c, &b, "missed", "first prompt");
        ingest(&mut store, &c, &b, "fine", "other prompt");
        record(&dir, Some("missed")).unwrap();
        assert!(
            !blocks_all(&dir),
            "one session's miss does not stop every draft"
        );
        assert_eq!(waiting(&dir), 1);
        assert_eq!(status(&dir)["state"], "sessions_held");
        assert_eq!(settle_into(&dir, &c, &b, &mut store, 100).unwrap(), 1);
        let missed = session(&store, &b, "missed");
        assert_eq!(missed["held"], true);
        assert_eq!(missed["events"], json!([]), "a held session keeps no text");
        let fine = session(&store, &b, "fine");
        assert_eq!(fine["held"], false);
        assert_eq!(fine["events"].as_array().unwrap().len(), 1);
        assert_eq!(waiting(&dir), 0);
        assert_eq!(status(&dir)["state"], "none");
        // Later events of the held session stay out.
        ingest(&mut store, &c, &b, "missed", "second prompt");
        assert_eq!(session(&store, &b, "missed")["events"], json!([]));
    }

    #[test]
    fn a_miss_with_no_known_session_stops_all_drafting_until_reset() {
        let (_t, dir, _c, _b, _store) = setup();
        record(&dir, None).unwrap();
        assert!(blocks_all(&dir));
        assert_eq!(status(&dir)["state"], "blocking");
        record(&dir, Some("other")).unwrap();
        clear(&dir).unwrap();
        assert!(!blocks_all(&dir));
        assert_eq!(waiting(&dir), 0);
        // A marker written before sessions were tracked still blocks.
        std::fs::write(dir.join("capture-gap.json"), "{\"gap\":true}").unwrap();
        assert!(blocks_all(&dir));
    }

    #[test]
    fn native_clients_have_no_session_here_but_plain_hooks_do() {
        let (_t, dir, _c, _b, _store) = setup();
        let hook = json!({"hook_event_name":"UserPromptSubmit","session_id":"s-1","prompt":"hi","cwd":"/w/backend"});
        assert_eq!(
            session_of(&dir, "claude-code", &hook).as_deref(),
            Some("claude-code:s-1"),
            "the same namespaced id the journal keys the session by"
        );
        assert_eq!(session_of(&dir, "codex", &hook), None);
    }
}
