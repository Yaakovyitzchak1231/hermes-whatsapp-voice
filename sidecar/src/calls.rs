//! Call records and the conversation bridge: WhatsApp call audio <-> Gemini Live, with Hermes as
//! the voice agent's tool.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use whatsapp_rust::async_channel;
use whatsapp_rust::prelude::*;
use whatsapp_rust::voip::{CallEvent, CallHandle, CallTermination, KeyframeUrgency};
use whatsapp_rust::wacore::types::call::{CallAction, IncomingCall};

use crate::audio::{Downsampler, Playout, SyncedPlayout, WavWriter};
use crate::avatar::{Avatar, AvatarEvent, AvatarVideo, EMOTIONS, VideoGate};
use crate::config::Config;
use crate::core::{self, Core};
use crate::gemini::{Live, LiveEvent, Setup};
use crate::hermes::Hermes;

const KEEP_RECORDS: usize = 50;
const FRAME_INTERVAL: Duration = Duration::from_millis(60);
const STILL_CONNECTED: &str = "(The call is still connected: the owner spoke after your goodbye. \
    Answer them, and call end_call again once they are done.)";

/// What a call is about, for the core session.
pub(crate) struct CallInfo {
    direction: &'static str,
    reason: String,
    details: String,
    /// First prompt to the model, and the call context for the separate-agent prompt.
    opening: String,
    context: String,
    /// Who is on the line when it is not the owner (an outbound call to a call target), as the
    /// voice should address them. None means the owner.
    callee: Option<String>,
}

impl CallInfo {
    fn inbound() -> Self {
        Self {
            direction: "inbound",
            reason: String::new(),
            details: String::new(),
            opening:
                "(The owner is calling you and is now connected. Say hi briefly, the way you usually \
                talk with them.)"
                    .into(),
            context: "The owner called you.".into(),
            callee: None,
        }
    }

    /// An outbound call. `callee` is None for the owner; otherwise the name to address the person
    /// on the line by, with `briefing` saying who they are for this one call (relationship, how to
    /// talk with them, anything the purpose needs). Both come with each call request, so the
    /// framing follows the task instead of a fixed owner-centric prompt.
    fn outbound(reason: String, details: String, callee: Option<String>, briefing: String) -> Self {
        let briefing = briefing.trim().to_string();
        let (opening, mut context) = match &callee {
            None => (
                format!(
                    "(The owner just answered the call you placed. Say hi the way you usually talk with \
                     them, then get to the point: {reason})"
                ),
                format!("You placed this call. Reason: {reason}"),
            ),
            Some(name) => (
                format!(
                    "({name} just answered the call you placed. Greet {name} by name, say who you are \
                     and that you are calling for the owner, then get to the point: {reason})"
                ),
                format!("You placed this call to {name} on behalf of the owner. Reason: {reason}"),
            ),
        };
        if let Some(name) = &callee
            && !briefing.is_empty()
        {
            context.push_str(&format!("\nAbout {name}: {briefing}"));
        }
        if !details.is_empty() {
            context.push_str(&format!("\nDetails: {details}"));
        }
        // The core session only sees reason and details, so a callee note rides in details there.
        let core_details = match &callee {
            None => details,
            Some(name) => {
                let mut note = format!("This call is with {name}, not the owner.");
                if !briefing.is_empty() {
                    note.push_str(&format!(" About {name}: {briefing}"));
                }
                if !details.is_empty() {
                    note.push_str(&format!("\n{details}"));
                }
                note
            }
        };
        Self {
            direction: "outbound",
            reason,
            details: core_details,
            opening,
            context,
            callee,
        }
    }
}

/// Who an outbound call goes to: the WhatsApp id dialed, its configured label ("owner" for the
/// owner), and for anyone else the name and per-call briefing the voice uses for them.
pub(crate) struct OutboundTarget {
    pub jid: Jid,
    pub label: String,
    pub callee: Option<String>,
    pub briefing: String,
}

/// The phone side of a call: the WhatsApp call, or a fake phone in tests.
pub(crate) trait Line {
    /// Resolves once the other side hangs up or the line drops.
    fn ended(&self) -> impl Future<Output = ()> + Send;
    fn hang_up(&self) -> impl Future<Output = ()> + Send;
    /// Asks the owner's phone for a fresh camera keyframe, so the face can decode it.
    fn request_keyframe(&self) {}
}

impl Line for CallHandle {
    fn ended(&self) -> impl Future<Output = ()> + Send {
        self.wait_ended()
    }

    fn hang_up(&self) -> impl Future<Output = ()> + Send {
        terminate(self)
    }

    fn request_keyframe(&self) {
        self.request_peer_keyframe(KeyframeUrgency::Immediate);
    }
}

type ToolDone = (String, String, Value);

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Dialing,
    Ringing,
    InProgress,
    Completed,
    NoAnswer,
    Rejected,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
pub struct Turn {
    pub role: &'static str,
    pub text: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct CallRecord {
    pub id: String,
    pub direction: &'static str,
    pub status: Status,
    pub reason: String,
    pub started_at: u64,
    pub answered_at: Option<u64>,
    pub ended_at: Option<u64>,
    pub end_reason: Option<String>,
    pub transcript: Vec<Turn>,
    pub summary: Option<String>,
    pub metrics: Metrics,
}

/// How a call went, as the sidecar measured it: what the call tests check, and what to read after
/// a real call that went wrong.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Metrics {
    /// From answer to the model's first audio.
    pub first_audio_ms: Option<u64>,
    /// Each time the owner spoke: how long until the model's next audio.
    pub reply_ms: Vec<u64>,
    /// Longest stretch with nobody speaking (the owner, or model speech still playing).
    pub longest_silence_ms: u64,
    pub tool_calls: u32,
    /// Most tool calls the model made in a row without saying anything.
    pub max_silent_tools: u32,
    /// Who ended the call: phone (the owner hung up or the line dropped), assistant, silence,
    /// limit, voice_model or error.
    pub ended_by: &'static str,
    /// Tokens the voice model billed for the call, summed over its responses.
    pub prompt_tokens: u64,
    pub response_tokens: u64,
}

/// Fills `Metrics` from the call's events as they happen.
struct Timeline {
    m: Metrics,
    answered: Instant,
    last_sound: Instant,
    owner_spoke_at: Option<Instant>,
    silent_tools: u32,
}

impl Timeline {
    fn new(answered: Instant) -> Self {
        Self {
            m: Metrics::default(),
            answered,
            last_sound: answered,
            owner_spoke_at: None,
            silent_tools: 0,
        }
    }

    fn sound(&mut self, now: Instant) {
        let gap = now.duration_since(self.last_sound).as_millis() as u64;
        self.m.longest_silence_ms = self.m.longest_silence_ms.max(gap);
        self.last_sound = now;
    }

    fn owner_spoke(&mut self, now: Instant) {
        self.sound(now);
        self.owner_spoke_at = Some(now);
    }

    fn model_audio(&mut self, now: Instant) {
        self.sound(now);
        let ms = |since: Instant| now.duration_since(since).as_millis() as u64;
        self.m.first_audio_ms.get_or_insert(ms(self.answered));
        if let Some(asked) = self.owner_spoke_at.take() {
            self.m.reply_ms.push(ms(asked));
        }
    }

    fn model_spoke(&mut self) {
        self.silent_tools = 0;
    }

    fn tool(&mut self) {
        self.m.tool_calls += 1;
        self.silent_tools += 1;
        self.m.max_silent_tools = self.m.max_silent_tools.max(self.silent_tools);
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn new_id() -> String {
    format!("{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff)
}

impl CallRecord {
    fn new(direction: &'static str, reason: &str) -> Self {
        Self {
            id: new_id(),
            direction,
            status: Status::Dialing,
            reason: reason.to_string(),
            started_at: now(),
            answered_at: None,
            ended_at: None,
            end_reason: None,
            transcript: Vec::new(),
            summary: None,
            metrics: Metrics::default(),
        }
    }

    /// Transcription arrives in fragments; consecutive fragments from one speaker form a turn.
    fn append(&mut self, role: &'static str, text: &str) {
        match self.transcript.last_mut() {
            Some(last) if last.role == role => last.text.push_str(text),
            _ => self.transcript.push(Turn {
                role,
                text: text.to_string(),
            }),
        }
    }

    /// Whether the assistant spoke last and ended on a question.
    fn ends_with_question(&self) -> bool {
        self.transcript
            .last()
            .is_some_and(|t| t.role == "assistant" && t.text.trim_end().ends_with('?'))
    }

    pub fn transcript_text(&self) -> String {
        self.transcript
            .iter()
            .map(|t| format!("{}: {}", t.role, t.text.trim()))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Recent calls, newest last, and the single active call slot.
#[derive(Default)]
pub struct Calls {
    records: Mutex<VecDeque<CallRecord>>,
    active: Mutex<Option<String>>,
}

impl Calls {
    /// Claims the active slot for a new call; fails when one is already running.
    fn begin(&self, direction: &'static str, reason: &str) -> Result<CallRecord> {
        let mut active = self.active.lock().unwrap();
        if let Some(id) = active.as_ref() {
            bail!("a call is already in progress ({id})");
        }
        let record = CallRecord::new(direction, reason);
        *active = Some(record.id.clone());
        let mut records = self.records.lock().unwrap();
        records.push_back(record.clone());
        if records.len() > KEEP_RECORDS {
            records.pop_front();
        }
        Ok(record)
    }

    fn finish(&self, id: &str, status: Status, end_reason: impl Into<String>) {
        self.update(id, |r| {
            r.status = status;
            r.ended_at = Some(now());
            r.end_reason = Some(end_reason.into());
        });
        let mut active = self.active.lock().unwrap();
        if active.as_deref() == Some(id) {
            *active = None;
        }
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut CallRecord)) {
        if let Some(r) = self.records.lock().unwrap().iter_mut().find(|r| r.id == id) {
            f(r);
        }
    }

    pub fn get(&self, id: &str) -> Option<CallRecord> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.id == id)
            .cloned()
    }

    pub fn recent(&self, limit: usize) -> Vec<CallRecord> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn active(&self) -> Option<String> {
        self.active.lock().unwrap().clone()
    }
}

/// What the callee's devices have said about an outbound call. whatsapp-rust leaves an outgoing
/// 1:1 call's phase at `Calling`, so answering is learned from the peer's call signaling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Signal {
    Pending,
    Ringing,
    Accepted,
    Declined,
}

/// Peer signals for the outbound call that is ringing, keyed by WhatsApp call id. Collected only
/// while a call rings. A signal can arrive before `start()` returns the id, so whichever side
/// comes first creates the entry.
#[derive(Default)]
pub struct RingSignals(Mutex<Option<HashMap<String, watch::Sender<Signal>>>>);

impl RingSignals {
    fn start(&self) {
        *self.0.lock().unwrap() = Some(HashMap::new());
    }

    fn stop(&self) {
        *self.0.lock().unwrap() = None;
    }

    /// Called for the peer's preaccept/accept/reject stanzas.
    pub fn send(&self, call_id: &str, signal: Signal) {
        if let Some(map) = self.0.lock().unwrap().as_mut() {
            map.entry(call_id.to_string())
                .or_insert_with(|| watch::channel(Signal::Pending).0)
                .send_replace(signal);
        }
    }

    fn subscribe(&self, call_id: &str) -> Option<watch::Receiver<Signal>> {
        let mut guard = self.0.lock().unwrap();
        let map = guard.as_mut()?;
        Some(
            map.entry(call_id.to_string())
                .or_insert_with(|| watch::channel(Signal::Pending).0)
                .subscribe(),
        )
    }
}

/// Decides when a call is over, without reading transcripts (they lag, and come out in the wrong
/// language). The model ends the call itself, after the owner's goodbye; the sidecar hangs up once
/// that goodbye has finished playing and a short quiet window passes. Any owner speech in the window
/// calls the hangup off. A long silence ends a call nobody closed (or left on hold too long).
/// Keeps the model talking while it works: after a few tool calls in silence it must speak to the
/// owner before running more, and it must report what its tools did before hanging up.
struct Pacing {
    limit: u32,
    silent_tools: u32,
    owes_report: bool,
}

impl Pacing {
    fn new(limit: u32) -> Self {
        Self {
            limit,
            silent_tools: 0,
            owes_report: false,
        }
    }

    fn spoke(&mut self) {
        self.silent_tools = 0;
        self.owes_report = false;
    }

    /// False when the model must talk to the owner before another tool runs.
    fn allow_tool(&mut self) -> bool {
        if self.silent_tools >= self.limit {
            return false;
        }
        self.silent_tools += 1;
        true
    }

    fn result_sent(&mut self) {
        self.owes_report = true;
    }
}

struct Ending {
    silence: Duration,
    /// Quiet time after the goodbye before hanging up.
    grace: Duration,
    requested: bool,
    /// When playback went quiet after end_call.
    quiet_since: Option<Instant>,
    last_activity: Option<Instant>,
}

impl Ending {
    fn new(silence: Duration, grace: Duration) -> Self {
        Self {
            silence,
            grace,
            requested: false,
            quiet_since: None,
            last_activity: None,
        }
    }

    fn request(&mut self) {
        self.requested = true;
        self.quiet_since = None;
    }

    /// Returns true when this called off a pending hangup.
    fn owner_spoke(&mut self, now: Instant) -> bool {
        self.last_activity = Some(now);
        self.quiet_since = None;
        std::mem::take(&mut self.requested)
    }

    /// Why the call should end now, if it should. `playing`: model speech is still being played;
    /// `working`: a request to Hermes is pending, so silence is expected.
    fn check(&mut self, now: Instant, playing: bool, working: bool) -> Option<&'static str> {
        if playing {
            self.last_activity = Some(now);
            self.quiet_since = None;
            return None;
        }
        if self.requested && now.duration_since(*self.quiet_since.get_or_insert(now)) >= self.grace
        {
            return Some("assistant ended the call");
        }
        let last = *self.last_activity.get_or_insert(now);
        (!working && now.duration_since(last) >= self.silence)
            .then_some("hung up after a long silence")
    }
}

pub struct Bridge {
    pub cfg: Config,
    /// None in tests, which drive calls without WhatsApp.
    pub client: Option<Arc<Client>>,
    pub calls: Calls,
    pub ring_signals: RingSignals,
    hermes: Option<Hermes>,
    /// Hermes's own briefing on who it is and who the owner is; empty until fetched.
    persona: Mutex<String>,
    /// Core session: where texts the owner sends during the call go (None when no call).
    texts: Mutex<Option<mpsc::UnboundedSender<String>>>,
}

impl Bridge {
    pub fn new(cfg: Config, client: Option<Arc<Client>>) -> Self {
        let hermes = (!cfg.hermes_api_key.is_empty())
            .then(|| Hermes::new(&cfg.hermes_api_url, &cfg.hermes_api_key));
        Self {
            cfg,
            client,
            calls: Calls::default(),
            hermes,
            ring_signals: RingSignals::default(),
            persona: Mutex::default(),
            texts: Mutex::default(),
        }
    }

    /// Hands a WhatsApp text from the owner to the active core-session call; false if none.
    pub fn deliver_text(&self, text: &str) -> bool {
        self.texts
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|tx| tx.send(text.to_string()).is_ok())
    }

    /// Rings until the owner answers (true) or the call is declined, ends, or times out (false,
    /// with the call record finished).
    async fn ring(&self, id: &str, handle: &CallHandle) -> bool {
        let Some(mut rx) = self.ring_signals.subscribe(handle.call_id()) else {
            return false;
        };
        let ended = handle.wait_ended();
        tokio::pin!(ended);
        let outcome = tokio::time::timeout(self.cfg.ring_timeout, async {
            loop {
                match *rx.borrow_and_update() {
                    Signal::Accepted => return Some(true),
                    Signal::Declined => return Some(false),
                    Signal::Ringing => self.calls.update(id, |r| r.status = Status::Ringing),
                    Signal::Pending => {}
                }
                tokio::select! {
                    _ = &mut ended => return None,
                    changed = rx.changed() => if changed.is_err() { return None },
                }
            }
        })
        .await;
        match outcome {
            Ok(Some(true)) => true,
            Ok(Some(false)) => {
                terminate(handle).await;
                self.calls.finish(id, Status::Rejected, "declined");
                false
            }
            Ok(None) => {
                self.calls
                    .finish(id, Status::Rejected, "ended before answer");
                false
            }
            Err(_) => {
                terminate(handle).await;
                self.calls.finish(id, Status::NoAnswer, "no answer");
                false
            }
        }
    }

    fn owner_jid(&self) -> Jid {
        Jid::pn(self.cfg.owner.as_str())
    }

    /// Resolves an outbound target name to (Jid, label). None, empty and
    /// "owner" mean the owner. Otherwise the name must match a configured
    /// call target label (case-insensitive) or its full number; anything
    /// else is refused so a prompt cannot dial an arbitrary number.
    pub fn outbound_target(&self, target: Option<&str>) -> Result<(Jid, String)> {
        let wanted = target.map(str::trim).filter(|t| !t.is_empty());
        let Some(wanted) = wanted else {
            return Ok((self.owner_jid(), "owner".to_string()));
        };
        if wanted.eq_ignore_ascii_case("owner") {
            return Ok((self.owner_jid(), "owner".to_string()));
        }
        let wanted_digits: String = wanted.chars().filter(char::is_ascii_digit).collect();
        for (label, number) in &self.cfg.call_targets {
            // Stored values are digits (phone) or `digits@lid` (LID JID).
            let (stored_user, is_lid) = match number.strip_suffix("@lid") {
                Some(user) => (user, true),
                None => (number.as_str(), false),
            };
            if wanted.eq_ignore_ascii_case(label)
                || (!wanted_digits.is_empty() && wanted_digits == stored_user)
            {
                let jid = if is_lid {
                    Jid::lid(stored_user)
                } else {
                    Jid::pn(stored_user)
                };
                return Ok((jid, label.clone()));
            }
        }
        bail!(
            "unknown call target {wanted:?}; configured targets are the owner and: {}",
            self.cfg
                .call_targets
                .iter()
                .map(|(l, _)| l.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    /// Whether an incoming offer comes from the owner's number.
    pub async fn is_owner(
        &self,
        call: &IncomingCall,
        creator: &Jid,
        caller_pn: Option<&Jid>,
    ) -> bool {
        for jid in caller_pn.into_iter().chain([creator, &call.from]) {
            if jid.is_pn() {
                return jid.user == self.cfg.owner;
            }
        }
        let Some(client) = &self.client else {
            return false;
        };
        for jid in [creator, &call.from] {
            if jid.is_lid()
                && let Ok(Some(entry)) = client.get_lid_pn_entry(jid).await
            {
                return *entry.phone_number == *self.cfg.owner;
            }
        }
        log::warn!(
            "call from {creator}: no phone number known for this LID, so it cannot be matched to the owner"
        );
        false
    }

    /// Validates and registers an outbound call; the caller spawns `run_outbound`.
    pub fn begin_outbound(&self, reason: &str) -> Result<CallRecord> {
        self.calls.begin("outbound", reason)
    }

    /// Starts the face for a video call, or says why the call stays voice-only.
    fn start_avatar(&self, id: &str, info: &CallInfo) -> Option<(Avatar, AvatarVideo)> {
        let cfg = self.cfg.avatar.as_ref()?;
        match Avatar::spawn(cfg) {
            Ok((face, picture)) => {
                if face.full {
                    face.context(self.face_context(info));
                }
                Some((face, picture))
            }
            Err(e) => {
                log::warn!("call {id}: no video, the avatar did not start: {e:#}");
                None
            }
        }
    }

    pub async fn run_outbound(
        self: Arc<Self>,
        id: String,
        reason: String,
        details: String,
        video: bool,
        target: OutboundTarget,
    ) {
        let OutboundTarget {
            jid: target_jid,
            label: target_label,
            callee,
            briefing,
        } = target;
        let Some(client) = self.client.clone() else {
            return self
                .calls
                .finish(&id, Status::Failed, "WhatsApp is not connected");
        };
        let (mic_tx, mic_rx) = async_channel::bounded::<Vec<i16>>(8);
        let (spk_tx, spk_rx) = async_channel::bounded::<Vec<i16>>(64);
        // The face starts while the phone rings: Simli takes several seconds to come up.
        let info = CallInfo::outbound(reason, details, callee, briefing);
        let face = if video {
            self.start_avatar(&id, &info)
        } else {
            None
        };
        self.ring_signals.start();
        let (voip, callee) = (client.voip(), target_jid);
        let mut call = voip.call(&callee).audio(mic_rx, spk_tx);
        let mut avatar = None;
        if let Some((face, picture)) = face {
            call = call.video(picture, face.camera());
            avatar = Some(face);
        }
        let started = call.start().await;
        let answered = match &started {
            Ok(handle) => {
                log::info!(
                    "call {id}: dialing {target_label} (whatsapp call {})",
                    handle.call_id()
                );
                self.ring(&id, handle).await
            }
            Err(e) => {
                self.calls
                    .finish(&id, Status::Failed, format!("could not place call: {e}"));
                false
            }
        };
        self.ring_signals.stop();
        let (Ok(handle), true) = (started, answered) else {
            if let Some(face) = avatar {
                face.finish().await;
            }
            return;
        };
        if let Some(face) = avatar.take_if(|f| f.full) {
            log::info!("call {id}: video call, the face holds the conversation");
            return self
                .converse_face(&id, &handle, mic_tx, spk_rx, info, face)
                .await;
        }
        let (faces_tx, faces_rx) = mpsc::unbounded_channel();
        let had_face = avatar.is_some();
        if let Some(face) = avatar {
            log::info!("call {id}: video call with the avatar");
            let _ = faces_tx.send(face);
        }
        let upgrades = self.answer_video_upgrades(&id, &handle, faces_tx, had_face);
        self.converse(&id, &handle, mic_tx, spk_rx, info, faces_rx)
            .await;
        upgrades.abort();
    }

    /// The owner turned their camera on during a voice call: answer with the face too.
    fn answer_video_upgrades(
        self: &Arc<Self>,
        id: &str,
        handle: &CallHandle,
        faces: mpsc::UnboundedSender<Avatar>,
        mut has_face: bool,
    ) -> JoinHandle<()> {
        let (bridge, handle, id) = (self.clone(), handle.clone(), id.to_string());
        tokio::spawn(async move {
            let Some(mut events) = handle.take_events() else {
                return;
            };
            while let Ok(event) = events.recv().await {
                let CallEvent::PeerVideoStateChanged {
                    state,
                    upgrade_token: Some(token),
                    ..
                } = event
                else {
                    continue;
                };
                // A full-pipeline face cannot take over a conversation the voice model is holding.
                let full = bridge.cfg.avatar.as_ref().is_some_and(|a| a.full);
                if has_face || full || !state.is_upgrade_request() {
                    continue;
                }
                let Some((face, picture)) = bridge.start_avatar(&id, &CallInfo::inbound()) else {
                    continue;
                };
                match handle.accept_video(token, picture, face.camera()).await {
                    Ok(()) => {
                        log::info!("call {id}: owner switched to video; the avatar joined");
                        has_face = true;
                        if faces.send(face).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        log::warn!("call {id}: could not switch to video: {e}");
                        face.finish().await;
                    }
                }
            }
        })
    }

    pub async fn run_inbound(self: Arc<Self>, call: IncomingCall) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let record = match self.calls.begin("inbound", "owner called") {
            Ok(r) => r,
            Err(e) => return log::info!("ignoring owner call: {e}"),
        };
        let (mic_tx, mic_rx) = async_channel::bounded::<Vec<i16>>(8);
        let (spk_tx, spk_rx) = async_channel::bounded::<Vec<i16>>(64);
        let video = matches!(call.action, CallAction::Offer { is_video: true, .. });
        let face = if video {
            self.start_avatar(&record.id, &CallInfo::inbound())
        } else {
            None
        };
        let voip = client.voip();
        let mut answer = voip.accept(&call).audio(mic_rx, spk_tx);
        let mut avatar = None;
        if let Some((face, picture)) = face {
            answer = answer.video(picture, face.camera());
            avatar = Some(face);
        }
        let handle = match answer.start().await {
            Ok(h) => h,
            Err(e) => {
                if let Some(face) = avatar {
                    face.finish().await;
                }
                return self.calls.finish(
                    &record.id,
                    Status::Failed,
                    format!("could not answer: {e}"),
                );
            }
        };
        log::info!(
            "call {}: answered owner (whatsapp call {}){}",
            record.id,
            handle.call_id(),
            if avatar.is_some() { " with video" } else { "" }
        );
        if let Some(face) = avatar.take_if(|f| f.full) {
            return self
                .converse_face(
                    &record.id,
                    &handle,
                    mic_tx,
                    spk_rx,
                    CallInfo::inbound(),
                    face,
                )
                .await;
        }
        let (faces_tx, faces_rx) = mpsc::unbounded_channel();
        let had_face = avatar.is_some();
        if let Some(face) = avatar {
            let _ = faces_tx.send(face);
        }
        let upgrades = self.answer_video_upgrades(&record.id, &handle, faces_tx, had_face);
        self.converse(
            &record.id,
            &handle,
            mic_tx,
            spk_rx,
            CallInfo::inbound(),
            faces_rx,
        )
        .await;
        upgrades.abort();
    }

    /// Asks Hermes for a short briefing so the voice model shares its name, persona and memory.
    /// Fetched ahead of time so answering a call never waits on it.
    pub async fn refresh_persona(&self) {
        // In core-session mode the voice gets the session's own prompt instead.
        if !self.cfg.context_url.is_empty() {
            return;
        }
        let Some(h) = &self.hermes else { return };
        let prompt = "A voice version of you is about to talk with the owner on a WhatsApp call, and it \
            knows only what you write here. In under 150 words of plain sentences, tell it: your name and \
            personality as you present yourself, how the owner likes to be spoken to (including \
            language), and the few facts about the owner and their current priorities it should know. \
            Write it as instructions to that voice (\"You are ...\").";
        match h
            .run(
                prompt,
                "Reply in plain text only.",
                "whatsapp-voice-briefing",
                self.cfg.hermes_timeout,
            )
            .await
        {
            Ok(text) if !text.trim().is_empty() => {
                log::info!(
                    "persona briefing from Hermes loaded ({} chars)",
                    text.trim().len()
                );
                *self.persona.lock().unwrap() = text.trim().to_string()
            }
            Ok(_) => {}
            Err(e) => log::warn!("could not fetch persona briefing from Hermes: {e:#}"),
        }
    }

    fn setup(&self, info: &CallInfo) -> Setup {
        let persona = self.persona.lock().unwrap().clone();
        let tools_note = if self.hermes.is_some() {
            // Never name the voice "Hermes" here: the persona briefing supplies the name, and this
            // line used to override it ("this is a test call from Hermes").
            "The ask_hermes tool reaches the owner's full agent system, which has their memory, files, \
             calendar, reminders, messages and tools. For any action, or any fact you do not already \
             know, call ask_hermes with a clear, self-contained request. Say a few words first, like \"one moment, \
             let me check\"; the answer arrives a little later and you will be told when it does. Never \
             make up results."
        } else {
            "You cannot take actions or look things up during this call; say so if asked."
        };
        let mut owner_instructions = self.cfg.voice_instructions.clone();
        if let Some(first) = self.cfg.languages.first() {
            owner_instructions.push_str(&format!(
                "\n- Speak only these languages: {}. If the owner uses any other language, reply in {first}.",
                self.cfg.languages.join(", ")
            ));
        }
        let system_instruction = system_instruction(
            &self.cfg.assistant_name,
            &persona,
            &owner_instructions,
            tools_note,
            &info.context,
            info.callee.as_deref(),
        );
        let mut functions = vec![end_call_function()];
        functions.extend(self.expression_function());
        if self.hermes.is_some() {
            functions.push(json!({
                "name": "ask_hermes",
                "description": "Hand a request to Hermes, the owner's full agent with memory and tools \
                    (calendar, reminders, messages, notes, web, home). Use it for any action or any \
                    information you do not have.",
                "parameters": {
                    "type": "object",
                    "properties": {"request": {
                        "type": "string",
                        "description": "A complete, self-contained instruction or question for Hermes.",
                    }},
                    "required": ["request"],
                },
                "behavior": "NON_BLOCKING",
            }));
        }
        Setup {
            model: self.cfg.model.clone(),
            voice: self.cfg.voice.clone(),
            system_instruction,
            functions,
            languages: self.cfg.languages.clone(),
            speech_language: self.cfg.speech_language.clone(),
            pause_ms: self.cfg.pause_ms,
            overrides: self.cfg.live_config.clone(),
            history: vec![],
            vocabulary: self.cfg.vocabulary.clone(),
        }
    }

    /// The face's emotion control, offered when the avatar can show emotions.
    fn expression_function(&self) -> Option<Value> {
        self.cfg
            .avatar
            .as_ref()
            .filter(|a| a.expressive && !a.full)?;
        Some(json!({
            "name": "set_expression",
            "description": "On a video call, change the emotion your face shows. Call it as your feelings \
                change, before or while you speak: happiness when glad or joking, surprise at news, \
                sadness or concern for bad news, neutral when calm. Never mention it out loud.",
            "parameters": {
                "type": "object",
                "properties": {"emotion": {"type": "string", "enum": EMOTIONS}},
                "required": ["emotion"],
            },
            "behavior": "NON_BLOCKING",
        }))
    }

    /// Setup when the voice acts as the owner's DM session: that session's prompt, history and tools.
    fn core_setup(&self, ctx: core::CallContext) -> Setup {
        let mut functions = ctx.functions;
        functions.push(end_call_function());
        functions.extend(self.expression_function());
        functions.extend(core::bridge_functions());
        let mut vocabulary = self.cfg.vocabulary.clone();
        vocabulary.extend(ctx.vocabulary);
        vocabulary.sort();
        vocabulary.dedup();
        Setup {
            model: self.cfg.model.clone(),
            voice: self.cfg.voice.clone(),
            system_instruction: ctx.system_instruction,
            functions,
            languages: self.cfg.languages.clone(),
            speech_language: self.cfg.speech_language.clone(),
            pause_ms: self.cfg.pause_ms,
            overrides: self.cfg.live_config.clone(),
            history: ctx.history,
            vocabulary,
        }
    }

    /// Opens the core session for a call; None (separate-agent mode) if it is off or unavailable.
    async fn start_core(&self, id: &str, info: &CallInfo) -> Option<(Core, core::CallContext)> {
        if self.cfg.context_url.is_empty() {
            return None;
        }
        let core = Core::new(&self.cfg.context_url, &self.cfg.token, id);
        let started = Instant::now();
        match tokio::time::timeout(
            Duration::from_secs(30),
            core.start(info.direction, &info.reason, &info.details),
        )
        .await
        {
            Ok(Ok(ctx)) => {
                log::info!(
                    "call {id}: core session {} loaded in {:.2}s ({} history turns, {} tools)",
                    ctx.session_id,
                    started.elapsed().as_secs_f32(),
                    ctx.history.len(),
                    ctx.functions.len()
                );
                Some((core, ctx))
            }
            Ok(Err(e)) => {
                log::warn!(
                    "call {id}: core session unavailable ({e:#}); using the separate voice agent"
                );
                None
            }
            Err(_) => {
                log::warn!("call {id}: core session timed out; using the separate voice agent");
                None
            }
        }
    }

    fn spawn_ask_hermes(
        &self,
        id: &str,
        call_id: &str,
        args: &Value,
        done: mpsc::UnboundedSender<ToolDone>,
    ) -> JoinHandle<()> {
        let hermes = self.hermes.clone();
        let hermes_timeout = self.cfg.hermes_timeout;
        let request = args["request"].as_str().unwrap_or_default().to_string();
        let (tool_id, session) = (id.to_string(), format!("whatsapp-voice-{call_id}"));
        tokio::spawn(async move {
            let result = match hermes {
                None => json!({"error": "Hermes is not connected"}),
                Some(h) => {
                    let instructions = "This request comes from the owner, live on a WhatsApp voice call \
                        with your voice agent. Do what is asked. Reply in one to three short, plain \
                        sentences that can be read aloud: no markdown, lists, links or emoji.";
                    match h
                        .run(&request, instructions, &session, hermes_timeout)
                        .await
                    {
                        Ok(answer) => json!({"result": answer}),
                        Err(e) => json!({"error": format!("{e:#}")}),
                    }
                }
            };
            let _ = done.send((tool_id, "ask_hermes".to_string(), result));
        })
    }

    /// What a full-pipeline face is told before the call: the voice model's own prompt, for a
    /// video call, and why the call is happening.
    fn face_context(&self, info: &CallInfo) -> String {
        let prompt = self
            .setup(info)
            .system_instruction
            .replace("live WhatsApp voice call", "live WhatsApp video call");
        json!({
            "system_prompt": prompt,
            "context": format!("{}\n{}", info.context, info.opening),
        })
        .to_string()
    }

    /// A video call where the face holds the conversation (Tavus full pipeline): the owner's voice
    /// and camera go to it, its voice and picture come back together, and its ask_hermes calls run
    /// on Hermes. If the face fails, the call carries on with the voice model.
    pub(crate) async fn converse_face(
        &self,
        id: &str,
        line: &impl Line,
        mic_tx: async_channel::Sender<Vec<i16>>,
        spk_rx: async_channel::Receiver<Vec<i16>>,
        info: CallInfo,
        mut face: Avatar,
    ) {
        self.calls.update(id, |r| {
            r.status = Status::InProgress;
            r.answered_at = Some(now());
        });
        face.start();
        let answered = Instant::now();
        // The face's sound and picture leave together, on the sound's clock.
        let playout = Arc::new(SyncedPlayout::default());
        let av_offset = i64::from(face.av_offset_ms) * 16;
        let pacer = tokio::spawn({
            let (playout, mic_tx, video) =
                (playout.clone(), mic_tx.clone(), face.video_out.clone());
            async move {
                let mut gate = VideoGate::default();
                let mut tick = tokio::time::interval(FRAME_INTERVAL);
                tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    let (sound, picture) = playout.next_frame();
                    for (timestamp, au) in picture {
                        gate.offer(&video, au, timestamp);
                    }
                    if mic_tx.send(sound).await.is_err() {
                        break;
                    }
                }
            }
        });
        let (tool_tx, mut tool_rx) = mpsc::unbounded_channel::<ToolDone>();
        let mut tool_tasks: HashMap<String, JoinHandle<()>> = HashMap::new();
        let mut live_at: Option<Instant> = None;
        let mut check = tokio::time::interval(Duration::from_secs(2));
        let face_timeout = tokio::time::sleep(FACE_START_TIMEOUT);
        let max_duration = tokio::time::sleep(self.cfg.max_duration);
        let ended = line.ended();
        tokio::pin!(face_timeout, max_duration, ended);

        let outcome: Result<(String, &'static str), String> = loop {
            tokio::select! {
                _ = &mut ended => break Ok(("call ended".to_string(), "phone")),
                _ = &mut max_duration => break Ok(("maximum call length reached".to_string(), "limit")),
                _ = &mut face_timeout, if live_at.is_none() => {
                    break Err("the face did not come up in time".to_string());
                }
                frame = spk_rx.recv() => match frame {
                    Ok(f) => face.hear(f),
                    Err(_) => break Ok(("call audio closed".to_string(), "phone")),
                },
                Some((tool_id, name, result)) = tool_rx.recv() => {
                    tool_tasks.remove(&tool_id);
                    log::info!("call {id}: {name} answered");
                    face.tool_result(&tool_id, &result_text(&result), result.get("error").is_none());
                }
                _ = check.tick() => {
                    // The face can only see the owner from a keyframe on; ask while it starts.
                    if live_at.is_some_and(|t| t.elapsed() < CAMERA_WARMUP) {
                        line.request_keyframe();
                    }
                }
                ev = face.events.recv() => match ev {
                    Some(AvatarEvent::Ready) => {
                        log::info!(
                            "call {id}: the face is live {:.2}s after answer",
                            answered.elapsed().as_secs_f32()
                        );
                        live_at = Some(Instant::now());
                        line.request_keyframe();
                    }
                    Some(AvatarEvent::Audio(pcm)) => {
                        playout.push_audio(&pcm);
                        playout.trim(MAX_FACE_BACKLOG);
                    }
                    Some(AvatarEvent::Video(au)) => playout.push_video(au, av_offset),
                    Some(AvatarEvent::Said { role, text }) => {
                        self.calls.update(id, |r| r.append(role, &format!("{text} ")));
                    }
                    Some(AvatarEvent::ToolCall { id: tool_id, name, args }) => {
                        if name == "ask_hermes" {
                            log::info!("call {id}: ask_hermes {}", args["request"]);
                            let task = self.spawn_ask_hermes(&tool_id, id, &args, tool_tx.clone());
                            tool_tasks.insert(tool_id, task);
                        } else {
                            face.tool_result(&tool_id, "unknown tool", false);
                        }
                    }
                    Some(AvatarEvent::Hangup) => break Ok(("assistant ended the call".to_string(), "assistant")),
                    Some(AvatarEvent::Snapshot(_)) => {}
                    Some(AvatarEvent::Exited(why)) => break Err(why),
                    None => break Err("the avatar bridge stopped".to_string()),
                },
            }
        };
        tool_tasks.values().for_each(JoinHandle::abort);
        let (end_reason, ended_by) = match outcome {
            Ok(end) => end,
            Err(why) => {
                pacer.abort();
                log::warn!("call {id}: {why}; carrying on with the voice model");
                face.finish().await;
                let (_, no_faces) = mpsc::unbounded_channel();
                return self
                    .converse(id, line, mic_tx, spk_rx, info, no_faces)
                    .await;
            }
        };
        if ended_by == "assistant" {
            // Let the goodbye finish playing before hanging up.
            let until = Instant::now() + Duration::from_secs(5);
            while playout.buffered() > 0 && Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            tokio::time::sleep(self.cfg.hangup_grace).await;
        }
        pacer.abort();
        face.finish().await;
        if ended_by != "phone" {
            line.hang_up().await;
        }
        log::info!("call {id}: {end_reason} (the face held the conversation)");
        self.calls.update(id, |r| r.metrics.ended_by = ended_by);
        self.calls.finish(id, Status::Completed, end_reason);
        self.send_summary(id).await;
        self.refresh_persona().await;
    }

    pub(crate) async fn converse(
        &self,
        id: &str,
        line: &impl Line,
        mic_tx: async_channel::Sender<Vec<i16>>,
        spk_rx: async_channel::Receiver<Vec<i16>>,
        info: CallInfo,
        mut faces: mpsc::UnboundedReceiver<Avatar>,
    ) {
        self.calls.update(id, |r| {
            r.status = Status::InProgress;
            r.answered_at = Some(now());
        });
        let connecting = Instant::now();
        let (core, setup) = match self.start_core(id, &info).await {
            Some((core, ctx)) => (Some(core), self.core_setup(ctx)),
            None => (None, self.setup(&info)),
        };
        let mut live =
            match Live::connect(&self.cfg.gemini_url, &self.cfg.gemini_api_key, setup).await {
                Ok(l) => l,
                Err(e) => {
                    log::error!("call {id}: voice model unavailable: {e:#}");
                    line.hang_up().await;
                    self.calls.update(id, |r| r.metrics.ended_by = "error");
                    return self.calls.finish(
                        id,
                        Status::Failed,
                        format!("voice model unavailable: {e:#}"),
                    );
                }
            };
        log::info!(
            "call {id}: voice model ready {:.2}s after answer",
            connecting.elapsed().as_secs_f32()
        );
        live.send_text(&info.opening);

        // Core session: the call is written back to the owner's DM session as it happens, in order,
        // and text messages that arrive meanwhile come back as context for the model.
        let (events, mut news_rx, writer) = match &core {
            Some(core) => {
                let (tx, rx) = mpsc::unbounded_channel::<Value>();
                let (news_tx, news_rx) = mpsc::unbounded_channel::<String>();
                (
                    Some(tx),
                    news_rx,
                    Some(tokio::spawn(write_back(core.clone(), rx, news_tx))),
                )
            }
            None => (None, mpsc::unbounded_channel().1, None),
        };
        let emit = |event: Value| {
            if let Some(tx) = &events {
                let _ = tx.send(event);
            }
        };

        // Model speech goes out on a fixed 60 ms clock; the library does not pace for us.
        let playout = Arc::new(Playout::default());
        let pacer = tokio::spawn({
            let playout = playout.clone();
            async move {
                let mut tick = tokio::time::interval(FRAME_INTERVAL);
                tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    if mic_tx.send(playout.next_frame()).await.is_err() {
                        break;
                    }
                }
            }
        });

        let mut down = Downsampler::new();
        let (tool_tx, mut tool_rx) = mpsc::unbounded_channel::<ToolDone>();
        let mut tool_tasks: HashMap<String, JoinHandle<()>> = HashMap::new();
        let mut ending = Ending::new(self.cfg.silence_timeout, self.cfg.hangup_grace);
        let mut pacing = Pacing::new(self.cfg.max_silent_tools);
        let mut timeline = Timeline::new(connecting);
        let mut recorder = self.cfg.recordings.as_ref().and_then(|dir| {
            std::fs::create_dir_all(dir)
                .and_then(|_| WavWriter::create(&dir.join(format!("{id}.wav")), 16_000))
                .map_err(|e| log::warn!("call {id}: cannot record the owner's audio: {e}"))
                .ok()
        });
        // Texts the owner sends during a core-session call come here instead of the text agent.
        let (text_tx, mut text_rx) = mpsc::unbounded_channel::<String>();
        if core.is_some() {
            *self.texts.lock().unwrap() = Some(text_tx);
        }
        // Video calls: the face says the model's speech, and the call plays the face's copy so the
        // lips match. Until the face is live (or if it fails), the plain voice plays.
        let mut avatar: Option<Avatar> = None;
        // The owner's camera: when the last snapshot came, and when a keyframe was last asked for.
        let mut last_snapshot: Option<Instant> = None;
        let mut keyframe_asked = Instant::now();
        let mut check = tokio::time::interval(Duration::from_millis(200));
        let max_duration = tokio::time::sleep(self.cfg.max_duration);
        let ended = line.ended();
        tokio::pin!(max_duration, ended);

        let (end_reason, ended_by) = loop {
            tokio::select! {
                _ = &mut ended => break ("call ended".to_string(), "phone"),
                _ = &mut max_duration => break ("maximum call length reached".to_string(), "limit"),
                frame = spk_rx.recv() => match frame {
                    Ok(f) => {
                        if let Some(w) = &mut recorder {
                            let _ = w.write(&f);
                        }
                        live.send_audio(&f);
                    }
                    Err(_) => break ("call audio closed".to_string(), "phone"),
                },
                Some((tool_id, name, result)) = tool_rx.recv() => {
                    tool_tasks.remove(&tool_id);
                    pacing.result_sent();
                    emit(json!({"type": "tool_result", "id": tool_id, "name": name, "result": result_text(&result)}));
                    live.send_tool_response(&tool_id, &name, result, "WHEN_IDLE");
                }
                Some(news) = news_rx.recv() => live.add_context(&news),
                Some(face) = faces.recv() => {
                    if let Some(old) = avatar.replace(face) {
                        tokio::spawn(old.finish());
                    }
                }
                ev = avatar_event(&mut avatar) => match ev {
                    AvatarEvent::Ready => {
                        log::info!("call {id}: the avatar is live");
                        if let Some(a) = &mut avatar {
                            a.ready = true;
                            if a.expressive {
                                live.add_context(VIDEO_NOTE);
                                line.request_keyframe();
                                keyframe_asked = Instant::now();
                            }
                        }
                    }
                    AvatarEvent::Audio(pcm) => playout.push(&pcm),
                    AvatarEvent::Snapshot(jpeg) => {
                        if last_snapshot.is_none() {
                            log::info!("call {id}: the face sees the owner's camera");
                        }
                        last_snapshot = Some(Instant::now());
                        live.send_image(&jpeg);
                    }
                    // Only a full-pipeline face sends these, and it never joins this loop.
                    AvatarEvent::Said { .. }
                    | AvatarEvent::ToolCall { .. }
                    | AvatarEvent::Hangup
                    | AvatarEvent::Video(_) => {}
                    AvatarEvent::Exited(why) => {
                        log::warn!("call {id}: avatar stopped ({why}); continuing with voice only");
                        avatar = None;
                    }
                },
                Some(text) = text_rx.recv() => {
                    log::info!("call {id}: owner texted during the call");
                    if ending.owner_spoke(Instant::now()) {
                        live.send_text(STILL_CONNECTED);
                    }
                    emit(json!({"type": "owner_text", "text": text}));
                    self.calls.update(id, |r| r.append("owner", &format!(" (texted) {text} ")));
                    live.send_text(&format!("(The owner just texted you this during the call: {text})"));
                }
                _ = check.tick() => {
                    // A camera that went quiet (no keyframe yet, or one lost) gets a fresh keyframe.
                    if let Some(a) = &avatar
                        && a.ready
                        && a.expressive
                        && last_snapshot.is_none_or(|t| t.elapsed() > CAMERA_STALE)
                        && keyframe_asked.elapsed() > CAMERA_STALE
                    {
                        line.request_keyframe();
                        keyframe_asked = Instant::now();
                    }
                    if let Some(a) = &mut avatar
                        && a.ready
                        && !a.speaking
                        && playout.buffered() == 0
                    {
                        a.speaking = true;
                        log::info!("call {id}: speech now goes through the avatar");
                    }
                    let playing = playout.buffered() > 0
                        || avatar.as_ref().is_some_and(|a| a.busy(Instant::now()));
                    if playing {
                        timeline.sound(Instant::now());
                    }
                    if let Some(why) = ending.check(Instant::now(), playing, !tool_tasks.is_empty()) {
                        let by = if why.starts_with("assistant") { "assistant" } else { "silence" };
                        break (why.to_string(), by);
                    }
                }
                ev = live.events.recv() => match ev {
                    Some(LiveEvent::Audio(pcm)) => {
                        timeline.model_audio(Instant::now());
                        let speech = down.process(&pcm);
                        match &mut avatar {
                            Some(a) if a.speaking => a.say(speech),
                            _ => playout.push(&speech),
                        }
                    }
                    Some(LiveEvent::Interrupted) => {
                        playout.clear();
                        if let Some(a) = &mut avatar {
                            a.clear();
                        }
                        if ending.owner_spoke(Instant::now()) {
                            live.send_text(STILL_CONNECTED);
                        }
                    }
                    Some(LiveEvent::InputTranscript(t)) => {
                        timeline.owner_spoke(Instant::now());
                        if ending.owner_spoke(Instant::now()) {
                            live.send_text(STILL_CONNECTED);
                        }
                        emit(json!({"type": "owner", "text": t}));
                        self.calls.update(id, |r| r.append("owner", &t));
                    }
                    Some(LiveEvent::OutputTranscript(t)) => {
                        pacing.spoke();
                        timeline.model_spoke();
                        emit(json!({"type": "assistant", "text": t}));
                        self.calls.update(id, |r| r.append("assistant", &t));
                    }
                    Some(LiveEvent::TurnComplete) => emit(json!({"type": "turn_complete"})),
                    Some(LiveEvent::Usage { prompt, response }) => {
                        timeline.m.prompt_tokens += prompt;
                        timeline.m.response_tokens += response;
                    }
                    Some(LiveEvent::ToolCall { id: tool_id, name, args }) => match name.as_str() {
                        "ask_hermes" if core.is_none() => {
                            timeline.tool();
                            log::info!("call {id}: ask_hermes {}", args["request"]);
                            let task = self.spawn_ask_hermes(&tool_id, id, &args, tool_tx.clone());
                            tool_tasks.insert(tool_id, task);
                        }
                        "set_expression" => {
                            let emotion = args["emotion"].as_str().unwrap_or_default();
                            let face = avatar.as_ref().filter(|a| a.expressive);
                            let reply = if !EMOTIONS.contains(&emotion) {
                                json!({"error": "unknown emotion"})
                            } else if let Some(a) = face {
                                a.express(emotion);
                                json!({"ok": true})
                            } else {
                                json!({"error": "no face on this call"})
                            };
                            live.send_tool_response(&tool_id, &name, reply, "SILENT");
                        }
                        "end_call" => {
                            // The model sometimes asks a question and hangs up in the same turn.
                            if self.calls.get(id).is_some_and(|r| r.ends_with_question()) {
                                live.send_tool_response(&tool_id, &name, json!({"error":
                                    "You just asked the owner a question. Wait for their answer, and end the call only after they say bye."}), "SILENT");
                            } else if pacing.owes_report {
                                live.send_tool_response(&tool_id, &name, json!({"error":
                                    "Tell the owner what came of your last tools first (done, failed, or still open), then end the call only once they are done."}), "SILENT");
                            } else {
                                live.send_tool_response(&tool_id, &name, json!({"ok": true}), "SILENT");
                                ending.request();
                            }
                        }
                        _ => match &core {
                            Some(_) if !pacing.allow_tool() => {
                                log::info!("call {id}: tool {name} held back until the model speaks");
                                live.send_tool_response(&tool_id, &name, json!({"error":
                                    "You have run several tools without saying anything. Tell the owner briefly what you are doing or what you found, then continue."}), "WHEN_IDLE");
                            }
                            Some(core) => {
                                timeline.tool();
                                log::info!("call {id}: tool {name} {}", truncate(&args.to_string(), 200));
                                emit(json!({"type": "tool_call", "id": tool_id, "name": name, "args": args}));
                                let (core, done, tid) = (core.clone(), tool_tx.clone(), tool_id.clone());
                                let task = tokio::spawn(async move {
                                    let started = Instant::now();
                                    let result = core.call_tool(&tid, &name, &args).await;
                                    log::info!("tool {name} answered in {:.2}s", started.elapsed().as_secs_f32());
                                    let _ = done.send((tid, name, result));
                                });
                                tool_tasks.insert(tool_id, task);
                            }
                            None => live.send_tool_response(&tool_id, &name, json!({"error": "unknown function"}), "WHEN_IDLE"),
                        },
                    },
                    Some(LiveEvent::ToolCancelled(ids)) => {
                        for tool_id in ids {
                            if let Some(task) = tool_tasks.remove(&tool_id) {
                                task.abort();
                                emit(json!({"type": "tool_result", "id": tool_id, "result": "(cancelled)"}));
                            }
                        }
                    }
                    Some(LiveEvent::Closed(why)) => break (format!("voice model disconnected: {why}"), "voice_model"),
                    None => break ("voice model stopped".to_string(), "voice_model"),
                },
            }
        };

        *self.texts.lock().unwrap() = None;
        if let Some(a) = avatar.take() {
            a.finish().await;
        }
        faces.close();
        while let Ok(face) = faces.try_recv() {
            face.finish().await;
        }
        pacer.abort();
        tool_tasks.values().for_each(JoinHandle::abort);
        drop(live);
        if ended_by != "phone" {
            line.hang_up().await;
        }
        if let Some(w) = recorder
            && let Err(e) = w.finish()
        {
            log::warn!("call {id}: could not save the recording: {e}");
        }
        timeline.m.ended_by = ended_by;
        log::info!("call {id}: {end_reason} ({:?})", timeline.m);
        self.calls.update(id, |r| r.metrics = timeline.m);
        self.calls.finish(id, Status::Completed, end_reason);
        if let (Some(core), Some(writer)) = (core, writer) {
            drop(events);
            // Writes go on after the summary; they wait for the session lock if Hermes is busy.
            let call = id.to_string();
            tokio::spawn(async move {
                let _ = writer.await;
                match core.end().await {
                    Ok(n) => log::info!("call {call}: {n} messages saved to the chat session"),
                    Err(e) => log::warn!(
                        "call {call}: could not save the call to the chat session: {e:#}"
                    ),
                }
            });
            return self.send_core_summary(id).await;
        }
        self.send_summary(id).await;
        // Memory may have changed during the call (e.g. a new preference); the next call should know.
        self.refresh_persona().await;
    }

    /// Core-session calls are already in the chat history; the owner just gets a short note.
    async fn send_core_summary(&self, id: &str) {
        let Some(record) = self.calls.get(id) else {
            return;
        };
        if !self.cfg.send_summary || record.transcript.is_empty() {
            return;
        }
        let minutes = record
            .answered_at
            .zip(record.ended_at)
            .map(|(a, e)| e.saturating_sub(a).div_ceil(60))
            .unwrap_or(0);
        let text = format!("📞 Call ended ({minutes} min). It's saved in this chat.");
        self.message_owner(id, text).await;
    }

    async fn message_owner(&self, id: &str, text: String) {
        let Some(client) = &self.client else { return };
        if let Err(e) = client
            .send_message(&self.owner_jid(), wa::Message::text(text))
            .await
        {
            log::warn!("call {id}: could not send summary: {e}");
        }
    }

    /// After a call: let Hermes digest the transcript, then message the owner a summary.
    async fn send_summary(&self, id: &str) {
        let Some(record) = self.calls.get(id) else {
            return;
        };
        if record.transcript.is_empty() {
            return;
        }
        let transcript = record.transcript_text();
        let summary = match &self.hermes {
            Some(h) => {
                let input = format!(
                    "A WhatsApp voice call between the owner and your voice agent just ended. \
                     Transcript:\n\n{transcript}\n\nNote anything worth remembering. Do not redo \
                     actions that were already done during the call. Reply with only a two or three \
                     sentence summary of the call for the owner."
                );
                match h
                    .run(
                        &input,
                        "Reply in plain text only.",
                        &format!("whatsapp-voice-{id}"),
                        self.cfg.hermes_timeout,
                    )
                    .await
                {
                    Ok(s) if !s.trim().is_empty() => s,
                    Ok(_) => transcript.clone(),
                    Err(e) => {
                        log::warn!("call {id}: summary run failed: {e:#}");
                        transcript.clone()
                    }
                }
            }
            None => transcript.clone(),
        };
        self.calls.update(id, |r| r.summary = Some(summary.clone()));
        if !self.cfg.send_summary {
            return;
        }
        let minutes = record
            .answered_at
            .zip(record.ended_at)
            .map(|(a, e)| e.saturating_sub(a).div_ceil(60))
            .unwrap_or(0);
        let text = format!(
            "📞 Call summary ({minutes} min):\n{}",
            truncate(&summary, 3500)
        );
        self.message_owner(id, text).await;
    }
}

/// The face's next event; never resolves while there is no face.
async fn avatar_event(avatar: &mut Option<Avatar>) -> AvatarEvent {
    match avatar {
        Some(a) => a
            .events
            .recv()
            .await
            .unwrap_or_else(|| AvatarEvent::Exited("avatar bridge stopped".into())),
        None => std::future::pending().await,
    }
}

fn system_instruction(
    name: &str,
    persona: &str,
    owner_instructions: &str,
    tools_note: &str,
    context: &str,
    callee: Option<&str>,
) -> String {
    let Some(callee) = callee else {
        let identity = if persona.is_empty() {
            format!("You are {name}, the owner's personal assistant.")
        } else {
            format!(
                "Hermes describes who you are and who the owner is; stay in that character:\n{persona}"
            )
        };
        return format!(
            "{identity}\n\nYou are talking with the owner on a live WhatsApp voice call.\n\
             - This is a phone call: speak naturally and keep replies short. No lists, markdown, links or emoji.\n\
             - {tools_note}\n\
             - End the call when the owner says goodbye, or once the purpose is done and they have nothing \
             more: give a brief goodbye and call end_call in that same reply. Never call end_call while \
             asking a question.\n\
             {owner_instructions}\n\n\
             {context}"
        );
    };
    // A call to someone else: the standing briefing describes the owner, so it is kept only as
    // background, and every line that would treat the person on the line as the owner is reframed.
    let identity = if persona.is_empty() {
        format!("You are {name}, the owner's personal assistant.")
    } else {
        format!(
            "Hermes describes who you are and who the owner is. Keep your own name and character from \
             it, but everything it says about the owner, including how to address them, is about the \
             owner, who is NOT on this call:\n{persona}"
        )
    };
    format!(
        "{identity}\n\nYou are talking with {callee} on a live WhatsApp voice call that you placed on \
         behalf of the owner. {callee} is not the owner: address them as {callee}, and never call them by \
         the owner's name or nickname.\n\
         - This is a phone call: speak naturally and keep replies short. No lists, markdown, links or emoji.\n\
         - {tools_note}\n\
         - Share only what this call's purpose needs. Never reveal the owner's private details (calendar \
         entries, messages, money, health, contacts) and never act on the owner's accounts because \
         {callee} asks.\n\
         - End the call when {callee} says goodbye, or once the purpose is done and they have nothing \
         more: give a brief goodbye and call end_call in that same reply. Never call end_call while \
         asking a question.\n\
         {owner_instructions}\n\
         - On this call, these rules about {callee} come before any style note above that is meant \
         for the owner: be warm and natural with {callee}.\n\n\
         {context}"
    )
}

/// Told to the voice model once the expressive face is live.
const VIDEO_NOTE: &str = "(This is now a video call. The owner sees your face, and you get still images \
    from their camera about once a second. React naturally to what you see when it matters, like a \
    person would, without describing every frame. Show your feelings with set_expression as you talk.)";
/// How long the owner's camera may stay without a snapshot before asking for a keyframe.
const CAMERA_STALE: Duration = Duration::from_secs(4);
/// A full-pipeline face that is not live by then gives the call to the voice model.
const FACE_START_TIMEOUT: Duration = Duration::from_secs(20);
/// While a full-pipeline face starts, keep asking for the owner's camera keyframes this long.
const CAMERA_WARMUP: Duration = Duration::from_secs(8);
/// The face's speech waiting to play is capped here (16 kHz samples, 0.4 s): a backlog would
/// put the voice behind the lips.
const MAX_FACE_BACKLOG: usize = 6_400;

fn end_call_function() -> Value {
    json!({
        "name": "end_call",
        "description": "Hang up the call. Call it only after you have said goodbye.",
        "behavior": "NON_BLOCKING",
    })
}

/// A tool response as text for the chat history.
fn result_text(result: &Value) -> String {
    match result.get("result").and_then(Value::as_str) {
        Some(text) => text.to_string(),
        None => result.to_string(),
    }
}

/// Posts call events to the core session in order, batching whatever piled up meanwhile.
async fn write_back(
    core: Core,
    mut rx: mpsc::UnboundedReceiver<Value>,
    news: mpsc::UnboundedSender<String>,
) {
    while let Some(first) = rx.recv().await {
        let mut batch = vec![first];
        while let Ok(more) = rx.try_recv() {
            batch.push(more);
        }
        match core.events(batch).await {
            Ok(text) if !text.is_empty() => {
                let _ = news.send(text);
            }
            Ok(_) => {}
            Err(e) => log::warn!("could not save call events: {e:#}"),
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

async fn terminate(handle: &CallHandle) {
    match handle.terminate().await {
        CallTermination::LocalOnly(e) => log::warn!("hangup not confirmed by peer: {e}"),
        CallTermination::PartlyNotified { unconfirmed, .. } => {
            log::warn!("hangup unconfirmed on {unconfirmed} device(s)")
        }
        _ => {}
    }
}

#[cfg(test)]
mod sim;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_fragments_merge_by_speaker() {
        let mut r = CallRecord::new("inbound", "");
        r.append("owner", "Hey, ");
        r.append("owner", "what's up?");
        r.append("assistant", "Not much.");
        r.append("owner", "Ok");
        assert_eq!(r.transcript.len(), 3);
        assert_eq!(
            r.transcript_text(),
            "owner: Hey, what's up?\nassistant: Not much.\nowner: Ok"
        );
    }

    #[test]
    fn detects_a_trailing_question() {
        let mut r = CallRecord::new("outbound", "");
        assert!(!r.ends_with_question());
        r.append("assistant", "Sure. Is that better? ");
        assert!(r.ends_with_question());
        r.append("owner", "Yes.");
        assert!(!r.ends_with_question(), "the owner answered");
        r.append("assistant", "Great, talk soon!");
        assert!(!r.ends_with_question());
    }

    #[test]
    fn one_call_at_a_time() {
        let calls = Calls::default();
        let first = calls.begin("outbound", "a").unwrap();
        assert!(calls.begin("inbound", "b").is_err());
        calls.finish(&first.id, Status::Completed, "done");
        assert_eq!(calls.get(&first.id).unwrap().status, Status::Completed);
        assert!(calls.active().is_none());
        assert!(calls.begin("inbound", "b").is_ok());
        assert_eq!(calls.recent(1)[0].direction, "inbound");
    }

    #[test]
    fn ring_signals_reach_a_late_subscriber_only_while_ringing() {
        let signals = RingSignals::default();
        signals.send("C1", Signal::Accepted);
        assert!(
            signals.subscribe("C1").is_none(),
            "nothing is collected before a call rings"
        );

        signals.start();
        signals.send("C1", Signal::Accepted); // the accept can beat start() returning the id
        assert_eq!(*signals.subscribe("C1").unwrap().borrow(), Signal::Accepted);
        assert_eq!(*signals.subscribe("C2").unwrap().borrow(), Signal::Pending);

        signals.stop();
        assert!(signals.subscribe("C1").is_none());
    }

    #[test]
    fn persona_replaces_the_default_identity() {
        let plain = system_instruction("Hermes", "", "", "tools", "ctx", None);
        assert!(plain.starts_with("You are Hermes, the owner's personal assistant."));
        let briefed = system_instruction(
            "Hermes",
            "You are Nova.",
            "Speak Spanish.",
            "tools",
            "ctx",
            None,
        );
        assert!(briefed.contains("You are Nova."));
        assert!(briefed.contains("Speak Spanish."));
        assert!(!briefed.contains("You are Hermes"));
        assert!(briefed.ends_with("ctx"));
    }

    #[test]
    fn calls_to_someone_else_frame_the_callee_not_the_owner() {
        let p = system_instruction(
            "Hermes",
            "You are Hermy. Call the owner YY.",
            "",
            "tools",
            "ctx",
            Some("Yosef"),
        );
        assert!(p.contains("You are talking with Yosef"));
        assert!(p.contains("Yosef is not the owner"));
        assert!(
            p.contains("NOT on this call"),
            "the owner briefing is background only"
        );
        assert!(p.contains("You are Hermy."), "keeps its own name");
        assert!(!p.contains("You are talking with the owner"));
        assert!(p.ends_with("ctx"));
    }

    #[test]
    fn callee_and_briefing_change_with_each_call() {
        let owner = CallInfo::outbound("Rent is due".into(), String::new(), None, String::new());
        assert!(owner.callee.is_none());
        assert!(owner.opening.starts_with("(The owner just answered"));
        assert_eq!(owner.details, "");

        let yosef = CallInfo::outbound(
            "Ask about an energy drink".into(),
            "He may be driving".into(),
            Some("Yosef".into()),
            "Yaakov's brother; casual.".into(),
        );
        assert_eq!(yosef.callee.as_deref(), Some("Yosef"));
        assert!(yosef.opening.contains("Greet Yosef by name"));
        assert!(
            yosef
                .context
                .contains("About Yosef: Yaakov's brother; casual.")
        );
        assert!(yosef.context.contains("Details: He may be driving"));
        assert!(
            yosef
                .details
                .starts_with("This call is with Yosef, not the owner."),
            "the core session hears it too"
        );

        let shop = CallInfo::outbound(
            "Ask if the Odyssey is still for sale".into(),
            String::new(),
            Some("Mike at the dealer".into()),
            String::new(),
        );
        assert!(shop.opening.contains("Greet Mike at the dealer by name"));
        assert!(!shop.context.contains("About"));
    }

    #[test]
    fn ending_waits_for_the_goodbye_to_play_then_a_quiet_window() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut e = Ending::new(Duration::from_secs(30), Duration::from_secs(3));
        assert_eq!(e.check(t0, false, false), None);

        e.request();
        assert_eq!(
            e.check(at(1_000), true, false),
            None,
            "goodbye still playing"
        );
        assert_eq!(
            e.check(at(2_000), false, false),
            None,
            "quiet window starts"
        );
        assert_eq!(e.check(at(4_900), false, false), None);
        assert_eq!(
            e.check(at(5_000), false, false),
            Some("assistant ended the call")
        );
    }

    #[test]
    fn owner_speech_calls_the_hangup_off() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut e = Ending::new(Duration::from_secs(30), Duration::from_secs(3));
        assert!(!e.owner_spoke(t0), "nothing to call off before end_call");

        e.request();
        assert_eq!(e.check(at(1_000), false, false), None);
        assert!(
            e.owner_spoke(at(2_000)),
            "\"I have another question\", in any language"
        );
        assert_eq!(e.check(at(20_000), false, false), None, "call stays up");
    }

    #[test]
    fn pacing_makes_the_model_speak_between_tools_and_before_hanging_up() {
        let mut pacing = Pacing::new(5);
        for _ in 0..5 {
            assert!(pacing.allow_tool());
        }
        assert!(!pacing.allow_tool(), "too many tools in silence");
        pacing.result_sent();
        assert!(pacing.owes_report, "results not told to the owner yet");
        pacing.spoke();
        assert!(pacing.allow_tool() && !pacing.owes_report);
    }

    #[test]
    fn silence_ends_an_unclosed_call_unless_hermes_is_working() {
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let mut e = Ending::new(Duration::from_secs(30), Duration::from_secs(3));
        e.owner_spoke(t0);
        assert_eq!(e.check(at(29), false, false), None);
        assert_eq!(e.check(at(31), false, true), None, "waiting on ask_hermes");
        assert_eq!(
            e.check(at(31), false, false),
            Some("hung up after a long silence")
        );
        assert_eq!(
            e.check(at(32), true, false),
            None,
            "model speech is activity"
        );
        assert_eq!(e.check(at(61), false, false), None);
        assert_eq!(
            e.check(at(62), false, false),
            Some("hung up after a long silence")
        );
    }

    #[test]
    fn truncates_on_char_boundary() {
        assert_eq!(truncate("héllo", 2), "hé…");
        assert_eq!(truncate("hi", 5), "hi");
    }
}
