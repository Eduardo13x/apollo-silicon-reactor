//! Optional cloud labeler for Gold distill (TypeSafe System One).
//!
//! This is the only module that names the vendor, the model, or the HTTP
//! endpoint. Distillation itself lives in `gold_distill`. Unplug this
//! provider (delete the key, `/var/run/apollo.gold-distill.disable`, or
//! `APOLLO_GOLD_DISTILL=off`) and the worker falls back to
//! `gold_distill::local_features`. The daemon tick never calls this.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::gold_distill::{DistillEpisodeState, GoldDistillFeatures, CONFIDENCE_USE};

const ENDPOINT: &str = "https://api.typesafe.ai/v1/systemone";
const MODEL: &str = "jev-latest";
const CURL_TIMEOUT_SECS: &str = "8";
const ENV_KEY: &str = "TYPESAFE_API_KEY";
const ENV_KEY_FILE: &str = "APOLLO_TYPESAFE_KEY_FILE";
const ENV_DISTILL: &str = "APOLLO_GOLD_DISTILL";
const DISABLE_FILE: &str = "/var/run/apollo.gold-distill.disable";

const REGIME_IDLE: &str = "idle";
const REGIME_BROWSER: &str = "occupancy-browser";
const REGIME_MODEL: &str = "occupancy-model";
const REGIME_JETSAM: &str = "jetsam";
const REGIME_MEDIA: &str = "media";
const REGIME_BUILD: &str = "build";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistillClientError {
    NoKey,
    CurlMissing,
    Http(u16),
    Transport,
    Parse(DistillParseError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistillParseError {
    MissingAnswers,
    BadType,
    NonFinite,
}

impl DistillClientError {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NoKey => "no-key",
            Self::CurlMissing => "curl-missing",
            Self::Http(_) => "http",
            Self::Transport => "transport",
            Self::Parse(_) => "parse",
        }
    }
}

/// First non-empty source: env, `APOLLO_TYPESAFE_KEY_FILE`, root key file,
/// then `$HOME/.config/apollo/typesafe.key`. World-readable files are skipped.
pub fn load_key() -> Option<String> {
    if let Ok(value) = std::env::var(ENV_KEY) {
        let trimmed = value.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    if let Ok(path) = std::env::var(ENV_KEY_FILE) {
        if let Some(key) = read_key_file(Path::new(&path)) {
            return Some(key);
        }
    }
    if let Some(key) = read_key_file(Path::new("/var/lib/apollo/typesafe.key")) {
        return Some(key);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let path = PathBuf::from(home).join(".config/apollo/typesafe.key");
        if let Some(key) = read_key_file(&path) {
            return Some(key);
        }
    }
    None
}

/// Cloud labeler is on unless the disable file exists or `APOLLO_GOLD_DISTILL`
/// is `off`/`0`/`false`. Distillation stays; this only unplugs the vendor.
pub fn provider_enabled() -> bool {
    if Path::new(DISABLE_FILE).exists() {
        return false;
    }
    match std::env::var(ENV_DISTILL) {
        Ok(value) => {
            let v = value.trim().to_ascii_lowercase();
            !matches!(v.as_str(), "0" | "off" | "false" | "disable" | "disabled")
        }
        Err(_) => true,
    }
}

pub fn key_available() -> bool {
    provider_enabled() && load_key().is_some()
}

pub fn persist_key(key: &str) -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME unset"))?;
    let dir = PathBuf::from(home).join(".config/apollo");
    fs::create_dir_all(&dir)?;
    let path = dir.join("typesafe.key");
    write_secret_file(&path, key.trim().as_bytes())?;
    Ok(path)
}

pub fn label_episode(
    state: &DistillEpisodeState,
) -> Result<GoldDistillFeatures, DistillClientError> {
    if !provider_enabled() {
        return Err(DistillClientError::NoKey);
    }
    let key = load_key().ok_or(DistillClientError::NoKey)?;
    let body = typesafe_request(state);
    let raw = post_systemone(&key, &body)?;
    parse_answers(&raw).map_err(DistillClientError::Parse)
}

fn typesafe_request(state: &DistillEpisodeState) -> Value {
    json!({
        "state": state,
        "model": MODEL,
        "questions": typesafe_questions(),
    })
}

fn typesafe_questions() -> Value {
    json!({
        "regime": {
            "type": "choice",
            "instructions": "Which memory/workload regime best describes this closed Apollo episode? Use occupancy-browser when Helium/Chromium/Cursor hold RAM, occupancy-model when a local inference process holds RAM, jetsam when swap/compressor is the story, media when audio/video blocked reclaim, build when compilers dominate, idle when nothing worth acting on happened.",
            "criteria": {
                (REGIME_IDLE): "No meaningful occupancy or pressure change; action was a no-op or leftover.",
                (REGIME_BROWSER): "Browser/Electron helpers dominate mapped RAM.",
                (REGIME_MODEL): "A local model/python/inference process dominates mapped RAM.",
                (REGIME_JETSAM): "Swap or compressor pressure is the dominant story.",
                (REGIME_MEDIA): "Audio/video/call is active and reclaim was correctly blocked.",
                (REGIME_BUILD): "Compiler/toolchain is the dominant actor."
            }
        },
        "target_visible": {
            "type": "noul",
            "instructions": "Was the actuated target the user-visible foreground process (or a member of that app family)?",
            "criteria": {
                "true": "Target name/pid matches foreground or its helpers.",
                "false": "Target is a different process (e.g. python3 while Helium is foreground)."
            }
        },
        "outcome_confounded": {
            "type": "noul",
            "instructions": "Is the measured utility likely caused by the user or the environment rather than the Apollo action (app quit, model unloaded, tab closed, reboot)?",
            "criteria": {
                "true": "An external event explains the before/after delta.",
                "false": "The delta is attributable to the recorded action."
            }
        },
        "ux_visible": {
            "type": "score",
            "instructions": "How visible was the effect to interactive UX (stutter, latency, foreground jank)?",
            "criteria": ["none", "faint", "clear"]
        },
        "who_agrees": {
            "type": "noul",
            "instructions": "Does matcher_who name the same process family as target? noop or empty who is disagreement.",
            "criteria": {
                "true": "who and target refer to the same app/process family.",
                "false": "who and target disagree or who is empty/noop."
            }
        }
    })
}

fn parse_answers(body: &Value) -> Result<GoldDistillFeatures, DistillParseError> {
    let answers = body
        .get("answers")
        .and_then(Value::as_object)
        .ok_or(DistillParseError::MissingAnswers)?;
    Ok(GoldDistillFeatures {
        regime: choice_used(answers, "regime")?.unwrap_or_default(),
        regime_confidence: choice_confidence(answers, "regime")?,
        target_visible: noul(answers, "target_visible")?,
        outcome_confounded: noul(answers, "outcome_confounded")?,
        ux_visible: score_value(answers, "ux_visible")?,
        ux_confidence: score_confidence(answers, "ux_visible")?,
        who_agrees: noul(answers, "who_agrees")?,
        measurement_loud: false,
    })
}

fn choice_used(
    answers: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, DistillParseError> {
    let answer = answers.get(key).ok_or(DistillParseError::MissingAnswers)?;
    if answer.get("type").and_then(Value::as_str) != Some("choice") {
        return Err(DistillParseError::BadType);
    }
    let confidence = answer
        .get("confidence")
        .and_then(Value::as_f64)
        .ok_or(DistillParseError::BadType)?;
    if !confidence.is_finite() {
        return Err(DistillParseError::NonFinite);
    }
    if confidence < CONFIDENCE_USE {
        return Ok(None);
    }
    let choice = answer
        .get("choice")
        .and_then(Value::as_str)
        .ok_or(DistillParseError::BadType)?;
    Ok(Some(choice.to_string()))
}

fn choice_confidence(answers: &Map<String, Value>, key: &str) -> Result<f64, DistillParseError> {
    let answer = answers.get(key).ok_or(DistillParseError::MissingAnswers)?;
    let confidence = answer
        .get("confidence")
        .and_then(Value::as_f64)
        .ok_or(DistillParseError::BadType)?;
    if !confidence.is_finite() {
        return Err(DistillParseError::NonFinite);
    }
    Ok(confidence.clamp(0.0, 1.0))
}

fn noul(answers: &Map<String, Value>, key: &str) -> Result<f64, DistillParseError> {
    let answer = answers.get(key).ok_or(DistillParseError::MissingAnswers)?;
    if answer.get("type").and_then(Value::as_str) != Some("noul") {
        return Err(DistillParseError::BadType);
    }
    let value = answer
        .get("noul")
        .and_then(Value::as_f64)
        .ok_or(DistillParseError::BadType)?;
    if !value.is_finite() {
        return Err(DistillParseError::NonFinite);
    }
    Ok(value.clamp(0.0, 1.0))
}

fn score_value(answers: &Map<String, Value>, key: &str) -> Result<f64, DistillParseError> {
    let answer = answers.get(key).ok_or(DistillParseError::MissingAnswers)?;
    if answer.get("type").and_then(Value::as_str) != Some("score") {
        return Err(DistillParseError::BadType);
    }
    let value = answer
        .get("score")
        .and_then(Value::as_f64)
        .ok_or(DistillParseError::BadType)?;
    if !value.is_finite() {
        return Err(DistillParseError::NonFinite);
    }
    Ok(value)
}

fn score_confidence(answers: &Map<String, Value>, key: &str) -> Result<f64, DistillParseError> {
    let answer = answers.get(key).ok_or(DistillParseError::MissingAnswers)?;
    let confidence = answer
        .get("confidence")
        .and_then(Value::as_f64)
        .ok_or(DistillParseError::BadType)?;
    if !confidence.is_finite() {
        return Err(DistillParseError::NonFinite);
    }
    Ok(confidence.clamp(0.0, 1.0))
}

fn read_key_file(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if too_open(&meta) {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn too_open(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o077 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

fn write_secret_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

struct SecretFiles {
    config: PathBuf,
    body: PathBuf,
}

impl Drop for SecretFiles {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.config);
        let _ = fs::remove_file(&self.body);
    }
}

fn post_systemone(key: &str, body: &Value) -> Result<Value, DistillClientError> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir();
    let files = SecretFiles {
        config: dir.join(format!("apollo-ts-cfg-{}-{stamp}", std::process::id())),
        body: dir.join(format!("apollo-ts-body-{}-{stamp}", std::process::id())),
    };
    let payload = serde_json::to_vec(body).map_err(|_| DistillClientError::Transport)?;
    write_secret_file(&files.body, &payload).map_err(|_| DistillClientError::Transport)?;
    let escaped = escape_curl_config(key);
    let config = format!(
        "silent\nshow-error\nmax-time = {CURL_TIMEOUT_SECS}\nurl = \"{ENDPOINT}\"\nheader = \"Content-Type: application/json\"\nheader = \"Authorization: Bearer {escaped}\"\n"
    );
    write_secret_file(&files.config, config.as_bytes())
        .map_err(|_| DistillClientError::Transport)?;

    let data_arg = format!("@{}", files.body.display());
    let output = Command::new("curl")
        .arg("--config")
        .arg(&files.config)
        .arg("--data-binary")
        .arg(&data_arg)
        .arg("--write-out")
        .arg("\nHTTPSTATUS:%{http_code}")
        .output()
        .map_err(|_| DistillClientError::CurlMissing)?;
    drop(files);

    if !output.status.success() && output.stdout.is_empty() {
        return Err(DistillClientError::Transport);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (json_part, status_part) = stdout.rsplit_once("HTTPSTATUS:").unwrap_or((&stdout, "0"));
    let status: u16 = status_part.trim().parse().unwrap_or(0);
    if status != 200 {
        return Err(DistillClientError::Http(status));
    }
    serde_json::from_str(json_part.trim()).map_err(|_| DistillClientError::Transport)
}

fn escape_curl_config(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn production_half(src: &str) -> &str {
        src.split("#[cfg(test)]").next().unwrap_or(src)
    }

    #[test]
    fn production_keeps_the_key_off_argv_and_logs() {
        let production = production_half(include_str!("gold_distill_client.rs"));
        assert!(production.contains("--config"));
        assert!(production.contains(ENDPOINT));
        assert!(production.contains(MODEL));
        assert!(!production.contains("println!"));
        assert!(!production.contains("tracing::"));
        assert!(!production.contains("Jevlike"));
        assert!(!production.contains("jevlike"));
    }

    #[test]
    fn env_off_unplugs_the_provider_without_deleting_the_key() {
        let prev = std::env::var(ENV_DISTILL).ok();
        std::env::set_var(ENV_DISTILL, "off");
        assert!(!provider_enabled());
        let err = label_episode(&DistillEpisodeState::default()).unwrap_err();
        assert_eq!(err, DistillClientError::NoKey);
        match prev {
            Some(value) => std::env::set_var(ENV_DISTILL, value),
            None => std::env::remove_var(ENV_DISTILL),
        }
    }

    #[test]
    fn request_asks_five_isolated_questions() {
        let request = typesafe_request(&DistillEpisodeState {
            action_key: "interaction_qos:task_qos".to_string(),
            target: "python3:pid:9".to_string(),
            foreground: "Helium".to_string(),
            ..DistillEpisodeState::default()
        });
        let questions = request["questions"].as_object().unwrap();
        assert_eq!(questions.len(), 5);
        assert_eq!(request["model"], MODEL);
        for key in [
            "regime",
            "target_visible",
            "outcome_confounded",
            "ux_visible",
            "who_agrees",
        ] {
            assert!(questions.contains_key(key), "{key}");
        }
    }

    #[test]
    fn curl_config_escapes_quotes() {
        assert_eq!(escape_curl_config(r#"a"b"#), r#"a\"b"#);
    }

    #[test]
    fn missing_key_fail_closes() {
        let prev = std::env::var(ENV_KEY).ok();
        std::env::remove_var(ENV_KEY);
        std::env::remove_var(ENV_KEY_FILE);
        // HOME may still contain a real key file; this only checks the helper
        // error path via label_episode when load_key is stubbed by empty env
        // and unreadable default paths. We assert DistillClientError::NoKey
        // only when load_key returns None.
        if load_key().is_none() {
            let err = label_episode(&DistillEpisodeState::default()).unwrap_err();
            assert_eq!(err, DistillClientError::NoKey);
        }
        match prev {
            Some(value) => std::env::set_var(ENV_KEY, value),
            None => std::env::remove_var(ENV_KEY),
        }
    }

    #[test]
    fn persist_and_read_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("typesafe.key");
        write_secret_file(&path, b"apikey_test_not_real").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert_eq!(
            read_key_file(&path).as_deref(),
            Some("apikey_test_not_real")
        );
    }

    #[test]
    fn world_readable_key_is_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("open.key");
        fs::write(&path, "apikey_open\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&path, perms).unwrap();
            assert!(read_key_file(&path).is_none());
        }
    }

    #[test]
    fn parse_live_shape() {
        let features = parse_answers(&json!({
            "answers": {
                "regime": {
                    "type": "choice",
                    "choice": "occupancy-browser",
                    "probabilities": { "occupancy-browser": 1.0 },
                    "confidence": 0.9
                },
                "target_visible": { "type": "noul", "noul": 0.1 },
                "outcome_confounded": { "type": "noul", "noul": 0.8 },
                "ux_visible": {
                    "type": "score",
                    "score": 0.2,
                    "legend": { "0": "none", "1": "faint", "2": "clear" },
                    "probabilities": { "0": 1.0 },
                    "confidence": 0.5
                },
                "who_agrees": { "type": "noul", "noul": 0.05 }
            }
        }))
        .unwrap();
        assert!(!features.decision().admit_gold);
    }
}
