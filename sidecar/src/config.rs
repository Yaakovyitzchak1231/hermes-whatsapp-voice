//! Configuration from the environment. `hermes whatsapp-voice serve` fills it from the plugin's
//! settings and Hermes secrets.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::avatar::AvatarConfig;

#[derive(Clone, Debug)]
pub struct Config {
    /// Owner's phone number, digits only.
    pub owner: String,
    /// Extra named outbound targets: (label, digits-only number). Parsed from
    /// HWV_CALL_TARGETS as `label:number,label:number`. Only these labels (and
    /// the owner) may be dialed; arbitrary numbers from a prompt are refused.
    pub call_targets: Vec<(String, String)>,
    pub listen: String,
    pub token: String,
    pub gemini_api_key: String,
    /// Live API WebSocket endpoint (a proxy, or a local fake in tests).
    pub gemini_url: String,
    pub model: String,
    pub voice: String,
    pub assistant_name: String,
    /// The owner's own extra rules for the voice (style, language, call length).
    pub voice_instructions: String,
    /// Language codes (e.g. en-US) the voice may use; empty means any.
    pub languages: Vec<String>,
    /// The owner's main spoken language (one code, e.g. ta-IN); empty leaves it to Gemini.
    pub speech_language: String,
    /// Owner pause (ms) that ends their turn.
    pub pause_ms: u32,
    /// Raw Gemini Live setup fields (JSON object) merged over the defaults.
    pub live_config: serde_json::Value,
    pub hermes_api_url: String,
    /// Empty disables ask_hermes.
    pub hermes_api_key: String,
    /// How long one Hermes run may take before it is abandoned: an owner's request during a
    /// call, the post-call digest, and the persona briefing. Raise it when real work (test
    /// runs, audits, long reports) legitimately needs more than three minutes.
    pub hermes_timeout: Duration,
    pub ring_timeout: Duration,
    pub max_duration: Duration,
    /// End a call after this long with nobody speaking.
    pub silence_timeout: Duration,
    /// Quiet time after the assistant's goodbye before it hangs up.
    pub hangup_grace: Duration,
    /// Tool calls the model may make in a row before it must speak to the owner.
    pub max_silent_tools: u32,
    /// Where each call's owner audio is saved as a WAV file; None turns recording off.
    pub recordings: Option<PathBuf>,
    pub answer_inbound: bool,
    pub send_summary: bool,
    /// Where the plugin's core-session service listens; empty means the separate-agent mode
    /// (persona briefing + ask_hermes) instead of acting as the owner's DM session.
    pub context_url: String,
    /// Words transcription should spell as given (names).
    pub vocabulary: Vec<String>,
    /// The face for video calls (a Simli or Tavus avatar); None leaves every call voice-only.
    pub avatar: Option<AvatarConfig>,
    /// Calls Hermes places are video calls when the face is set up (a call can still ask for
    /// voice only).
    pub video_calls: bool,
}

pub(crate) fn list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

fn var(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn required(name: &str) -> Result<String> {
    let v = var(name, "");
    if v.is_empty() {
        bail!("{name} is not set");
    }
    Ok(v)
}

/// Parses "45s", "15m", "1h" or plain seconds.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    if s.trim_start_matches('0')
        .trim_end_matches(['s', 'm', 'h'])
        .is_empty()
    {
        bail!("duration {s:?} must be more than zero");
    }
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num.parse().with_context(|| format!("bad duration {s:?}"))?;
    let secs = match unit {
        "" | "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => bail!("bad duration unit in {s:?}"),
    };
    Ok(Duration::from_secs(secs))
}

/// Parses `label:number,label:number` into (label, digits) pairs. Labels keep
/// their case; matching is case-insensitive in `Bridge::outbound_target`.
pub(crate) fn parse_call_targets(raw: &str) -> Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (label, number) = entry
            .split_once(':')
            .with_context(|| format!("call target {entry:?} must be label:number"))?;
        let label = label.trim().to_string();
        let raw_number = number.trim();
        // A value like `214237750268087@lid` is a LID JID kept as-is; anything
        // else is a phone number reduced to digits.
        let number = match raw_number.strip_suffix("@lid") {
            Some(lid) => {
                let lid = digits(lid);
                if lid.len() < 7 {
                    bail!("call target {entry:?} must be label:full-international-number");
                }
                format!("{lid}@lid")
            }
            None => digits(raw_number),
        };
        if label.is_empty() || number.len() < 7 {
            bail!("call target {entry:?} must be label:full-international-number");
        }
        out.push((label, number));
    }
    Ok(out)
}

fn live_config(raw: &str) -> Result<serde_json::Value> {
    let value: serde_json::Value =
        serde_json::from_str(raw).context("live_config is not valid JSON")?;
    if !value.is_object() {
        bail!("live_config must be a JSON object of Gemini Live setup fields");
    }
    Ok(value)
}

/// The avatar bridge settings, when video calls are on.
fn avatar_config(max_call: Duration, ring: Duration) -> Result<Option<AvatarConfig>> {
    let provider = var("HWV_VIDEO_AVATAR", "off");
    let (face, key, expressive, full) = match provider.as_str() {
        "off" => return Ok(None),
        "simli" => ("HWV_SIMLI_FACE_ID", "SIMLI_API_KEY", false, false),
        "tavus" => ("HWV_TAVUS_FACE_ID", "TAVUS_API_KEY", true, true),
        "tavus-echo" => ("HWV_TAVUS_FACE_ID", "TAVUS_API_KEY", true, false),
        other => bail!("HWV_VIDEO_AVATAR must be off, simli, tavus or tavus-echo, got {other:?}"),
    };
    Ok(Some(AvatarConfig {
        python: var("HWV_AVATAR_PYTHON", "python3"),
        script: PathBuf::from(required("HWV_AVATAR_SCRIPT")?),
        face_id: required(face)?,
        key: (key.to_string(), required(key)?),
        expressive,
        full,
        av_offset_ms: var("HWV_AVATAR_VIDEO_DELAY_MS", "200")
            .parse()
            .context("HWV_AVATAR_VIDEO_DELAY_MS must be a whole number of milliseconds")?,
        // The session starts at dialing, so it must outlast the ring and the longest call.
        max_session: max_call + ring + Duration::from_secs(60),
    }))
}

pub fn digits(number: &str) -> String {
    number.chars().filter(char::is_ascii_digit).collect()
}

impl Config {
    /// Settings needed by both `pair` and `serve`.
    pub fn data_dir() -> Result<PathBuf> {
        Ok(PathBuf::from(required("HWV_DATA_DIR")?))
    }

    pub fn from_env() -> Result<Self> {
        let owner = digits(&required("HWV_OWNER")?);
        let listen = var("HWV_LISTEN", "127.0.0.1:8796");
        // The API's bearer token travels over plain HTTP, so it must never leave this machine.
        if !listen
            .parse::<std::net::SocketAddr>()
            .is_ok_and(|a| a.ip().is_loopback())
        {
            bail!("HWV_LISTEN must be a loopback address like 127.0.0.1:8796, got {listen:?}");
        }
        if owner.len() < 7 {
            bail!("HWV_OWNER must be a full international phone number");
        }
        let ring_timeout = parse_duration(&var("HWV_RING_TIMEOUT", "45s"))?;
        let max_duration = parse_duration(&var("HWV_MAX_DURATION", "15m"))?;
        Ok(Self {
            owner,
            call_targets: parse_call_targets(&var("HWV_CALL_TARGETS", ""))?,
            listen,
            token: required("HWV_TOKEN")?,
            gemini_api_key: required("GEMINI_API_KEY")?,
            gemini_url: var("HWV_GEMINI_URL", crate::gemini::ENDPOINT),
            model: var("HWV_MODEL", "gemini-3.8-live"),
            voice: var("HWV_VOICE", "Kore"),
            assistant_name: var("HWV_ASSISTANT_NAME", "Hermes"),
            voice_instructions: var("HWV_VOICE_INSTRUCTIONS", ""),
            languages: list(&var("HWV_LANGUAGES", "")),
            speech_language: var("HWV_SPEECH_LANGUAGE", "").trim().to_string(),
            pause_ms: var("HWV_PAUSE_MS", "600")
                .parse()
                .context("HWV_PAUSE_MS must be a whole number of milliseconds")?,
            live_config: live_config(&var("HWV_LIVE_CONFIG", "{}"))?,
            hermes_api_url: var("HERMES_API_URL", "http://127.0.0.1:8642")
                .trim_end_matches('/')
                .to_string(),
            hermes_api_key: var("HERMES_API_KEY", ""),
            hermes_timeout: parse_duration(&var("HWV_HERMES_TIMEOUT", "180s"))?,
            ring_timeout,
            max_duration,
            silence_timeout: parse_duration(&var("HWV_SILENCE_TIMEOUT", "180s"))?,
            hangup_grace: parse_duration(&var("HWV_HANGUP_GRACE", "3s"))?,
            max_silent_tools: var("HWV_MAX_SILENT_TOOLS", "5")
                .parse()
                .context("HWV_MAX_SILENT_TOOLS must be a whole number")?,
            recordings: (var("HWV_RECORD_CALLS", "false") == "true")
                .then(|| Self::data_dir().map(|d| d.join("recordings")))
                .transpose()?,
            answer_inbound: var("HWV_ANSWER_INBOUND", "true") == "true",
            send_summary: var("HWV_SEND_SUMMARY", "true") == "true",
            context_url: var("HWV_CONTEXT_URL", "").trim_end_matches('/').to_string(),
            vocabulary: list(&var("HWV_VOCABULARY", "")),
            avatar: avatar_config(max_duration, ring_timeout)?,
            video_calls: var("HWV_VIDEO_CALLS", "true") == "true",
        })
    }

    pub fn store_path(data_dir: &std::path::Path) -> String {
        data_dir.join("whatsapp.db").to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("45s").unwrap(), Duration::from_secs(45));
        assert_eq!(parse_duration("15m").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert!(parse_duration("5x").is_err());
        assert!(parse_duration("0m").is_err());
        assert!(parse_duration("0").is_err());
    }

    #[test]
    fn live_config_must_be_an_object() {
        assert_eq!(live_config("{}").unwrap(), serde_json::json!({}));
        assert!(live_config("[1]").is_err());
        assert!(live_config("{bad").is_err());
    }

    #[test]
    fn owner_digits() {
        assert_eq!(digits("+1 (555) 123-4567"), "15551234567");
    }

    #[test]
    fn call_targets_parse() {
        assert_eq!(
            parse_call_targets("yosef:+1 929-568-8292, Mom:+15550000000, zel:214237750268087@lid")
                .unwrap(),
            vec![
                ("yosef".to_string(), "19295688292".to_string()),
                ("Mom".to_string(), "15550000000".to_string()),
                ("zel".to_string(), "214237750268087@lid".to_string()),
            ]
        );
        assert!(parse_call_targets("").unwrap().is_empty());
        assert!(parse_call_targets("yosef").is_err());
        assert!(parse_call_targets("yosef:123").is_err());
    }
}
