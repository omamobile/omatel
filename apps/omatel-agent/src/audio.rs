// SPDX-License-Identifier: GPL-3.0-or-later
//! Ringing and call audio, through the services phone stacks share:
//!
//! - **feedbackd** (`org.sigxcpu.Feedback`) plays the `phone-incoming-call`
//!   event (ringtone and vibration) as GNOME Calls does. Without it the
//!   phone doesn't ring; the notification and the answer page still show.
//! - **callaudiod** (`org.mobian_project.CallAudio`) switches the audio
//!   profile for a call, the speaker and the microphone mute. It belongs
//!   to the call-audio phase (T4 of the telephony plan: earpiece mode, the
//!   UCM verb, callaudiod). Until it runs, the route is recorded and
//!   reported, but changes nothing (`AudioRouting` is false), and the
//!   microphone can't be muted.
//! - Without callaudiod, a **card profile** named by the device
//!   (`OMATEL_CALL_PROFILE`, e.g. dodge's `HiFi (Earpiece, Mic)`) is
//!   switched to through PipeWire's PulseAudio API (`pactl`) when a call
//!   is answered or dialed (before imsd starts its media), and the
//!   profile it replaced is put back after the last call. The replaced
//!   profile is kept in `$XDG_RUNTIME_DIR` so a restarted agent still
//!   restores it. Volumes are never touched.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zbus::zvariant::Value;
use zbus::Connection;

#[zbus::proxy(
    interface = "org.sigxcpu.Feedback",
    default_service = "org.sigxcpu.Feedback",
    default_path = "/org/sigxcpu/Feedback"
)]
trait Feedback {
    fn trigger_feedback(
        &self,
        app_id: &str,
        event: &str,
        hints: HashMap<&str, Value<'_>>,
        timeout: i32,
    ) -> zbus::Result<u32>;
    fn end_feedback(&self, id: u32) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.mobian_project.CallAudio",
    default_service = "org.mobian_project.CallAudio",
    default_path = "/org/mobian_project/CallAudio"
)]
trait CallAudio {
    fn select_mode(&self, mode: u32) -> zbus::Result<bool>;
    fn enable_speaker(&self, enable: bool) -> zbus::Result<bool>;
    fn mute_mic(&self, mute: bool) -> zbus::Result<bool>;
}

pub(crate) async fn has_owner(conn: &Connection, name: &str) -> bool {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(name) = zbus::names::BusName::try_from(name) else {
        return false;
    };
    dbus.name_has_owner(name).await.unwrap_or(false)
}

/// Start ringing; returns feedbackd's id to stop it with.
pub async fn ring(session: &Connection) -> Option<u32> {
    if !has_owner(session, "org.sigxcpu.Feedback").await {
        tracing::info!("no feedbackd: the incoming call doesn't ring");
        return None;
    }
    let p = FeedbackProxy::new(session).await.ok()?;
    match p
        .trigger_feedback(
            "org.omamobile.Phone",
            "phone-incoming-call",
            HashMap::new(),
            // Seconds to repeat for, unless it is ended first; -1 plays the
            // ringtone (1.5 s) once and 0 never stops by itself. The network
            // gives an unanswered call up within about a minute, and a modem
            // can fail to report that end (omamobile#729).
            120,
        )
        .await
    {
        Ok(id) => Some(id),
        Err(e) => {
            tracing::warn!(error = %e, "feedbackd refused the ring");
            None
        }
    }
}

pub async fn stop_ring(session: &Connection, id: u32) {
    if let Ok(p) = FeedbackProxy::new(session).await {
        let _ = p.end_feedback(id).await;
    }
}

/// Whether call audio can be routed (callaudiod is running).
pub async fn routing_available(session: &Connection) -> bool {
    has_owner(session, "org.mobian_project.CallAudio").await
}

/// Call mode on (1) or back to the default profile (0): through
/// callaudiod when it runs, else through the device's call profile.
pub(crate) async fn call_mode(agent: &crate::Agent, on: bool) {
    if routing_available(&agent.session).await {
        if let Ok(p) = CallAudioProxy::new(&agent.session).await {
            if let Err(e) = p.select_mode(u32::from(on)).await {
                tracing::warn!(error = %e, "callaudiod: mode");
            }
        }
        return;
    }
    call_profile_mode(agent, on).await;
}

/// Switch only the `OMATEL_CALL_PROFILE` fallback (when callaudiod is not
/// running), leaving callaudiod's switch-on-active timing unchanged.
pub(crate) async fn call_profile_mode(agent: &crate::Agent, on: bool) {
    let Some(cp) = agent.cfg.call_profile.clone() else {
        return;
    };
    if routing_available(&agent.session).await {
        return;
    }
    let done = tokio::task::spawn_blocking(move || if on { cp.enter() } else { cp.leave() }).await;
    match done {
        Ok(Ok(Some(what))) => tracing::info!(on, "call audio: {what}"),
        Ok(Ok(None)) => {}
        Ok(Err(e)) => tracing::warn!(on, error = %e, "call audio: profile not switched"),
        Err(e) => tracing::warn!(error = %e, "call audio: task failed"),
    }
}

/// After a restart: if a call profile was left behind and no call shows
/// up within `settle`, put the replaced profile back.
pub(crate) fn restore_after_start(agent: Arc<crate::Agent>) {
    let Some(cp) = agent.cfg.call_profile.clone() else {
        return;
    };
    if !cp.state.exists() {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(cp.settle).await;
        if agent.calls.lock().unwrap().is_empty() {
            call_profile_mode(&agent, false).await;
        }
    });
}

/// The card profile a call uses when callaudiod doesn't run.
#[derive(Debug, Clone)]
pub struct CallProfile {
    /// The profile's name as `pactl list cards` shows it.
    pub profile: String,
    /// The `pactl` to run (PipeWire's PulseAudio API).
    pub pactl: PathBuf,
    /// Where the replaced profile is kept while a call lasts.
    pub state: PathBuf,
    /// How long a restarted agent waits for calls before it restores.
    pub settle: Duration,
    /// One `enter`/`leave` at a time for this agent.
    pub switching: Arc<Mutex<()>>,
}

impl CallProfile {
    /// `OMATEL_CALL_PROFILE` names the profile (unset or empty: off);
    /// `OMATEL_PACTL` overrides `pactl`.
    pub fn from_environment() -> Option<CallProfile> {
        let profile = std::env::var("OMATEL_CALL_PROFILE").ok()?;
        if profile.trim().is_empty() {
            return None;
        }
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
        Some(CallProfile {
            profile,
            pactl: std::env::var_os("OMATEL_PACTL")
                .map(PathBuf::from)
                .unwrap_or_else(|| "pactl".into()),
            state: runtime.join("omatel/call-profile"),
            settle: Duration::from_secs(5),
            switching: Arc::new(Mutex::new(())),
        })
    }

    /// Switch the card that has the call profile to it, keeping the
    /// profile it replaces (only the first time: a second call, or a
    /// restart in a call, keeps the original).
    pub fn enter(&self) -> anyhow::Result<Option<String>> {
        let _one = self.switching.lock().unwrap_or_else(|e| e.into_inner());
        let cards = self.cards()?;
        let Some(card) = cards.iter().find(|c| {
            c["profiles"]
                .get(&self.profile)
                .is_some_and(|p| p["available"] != serde_json::Value::Bool(false))
        }) else {
            anyhow::bail!("no card offers the profile {:?}", self.profile);
        };
        let name = card["name"].as_str().unwrap_or_default();
        let active = card["active_profile"].as_str().unwrap_or_default();
        if active == self.profile {
            return Ok(None);
        }
        if read_state(&self.state).is_some() {
            return Ok(None);
        }
        write_state(&self.state, name, active)?;
        self.set(name, &self.profile)?;
        Ok(Some(format!("{name}: {active} -> {}", self.profile)))
    }

    /// Put the replaced profile back, if the card is still on the call
    /// profile (a profile chosen during the call, e.g. headphones, stays).
    pub fn leave(&self) -> anyhow::Result<Option<String>> {
        let _one = self.switching.lock().unwrap_or_else(|e| e.into_inner());
        let Some((name, previous)) = read_state(&self.state) else {
            return Ok(None);
        };
        let cards = self.cards()?;
        let active = cards
            .iter()
            .find(|c| c["name"] == name.as_str())
            .and_then(|c| c["active_profile"].as_str())
            .unwrap_or_default()
            .to_string();
        let what = if active == self.profile {
            self.set(&name, &previous)?;
            Some(format!("{name}: {active} -> {previous}"))
        } else {
            Some(format!(
                "{name}: left on {active:?}, changed during the call"
            ))
        };
        let _ = std::fs::remove_file(&self.state);
        Ok(what)
    }

    fn cards(&self) -> anyhow::Result<Vec<serde_json::Value>> {
        let out = Command::new(&self.pactl)
            .args(["-f", "json", "list", "cards"])
            .output()?;
        if !out.status.success() {
            anyhow::bail!("pactl list cards: {}", out.status);
        }
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    fn set(&self, card: &str, profile: &str) -> anyhow::Result<()> {
        let st = Command::new(&self.pactl)
            .args(["set-card-profile", card, profile])
            .status()?;
        if !st.success() {
            anyhow::bail!("pactl set-card-profile {card} {profile:?}: {st}");
        }
        Ok(())
    }
}

/// The kept profile: the card's name, then the profile, one per line.
fn read_state(path: &Path) -> Option<(String, String)> {
    let s = std::fs::read_to_string(path).ok()?;
    let mut lines = s.lines();
    let card = lines.next()?.to_string();
    let profile = lines.next()?.to_string();
    (!card.is_empty() && !profile.is_empty()).then_some((card, profile))
}

fn write_state(path: &Path, card: &str, profile: &str) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, format!("{card}\n{profile}\n"))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// How long callaudiod may take to mute the microphone before that is no
/// answer. The app's button shows the wish until then.
const MUTE_ANSWER_IN: Duration = Duration::from_secs(3);

/// Mute the microphone or open it again. `Some(true)` if callaudiod did
/// it, `Some(false)` if it refused and nothing changed, `None` if there is
/// no answer in time: then nobody knows what the microphone does. Needs
/// the agent's runtime, for the time limit.
pub async fn set_mute(session: &Connection, mute: bool) -> Option<bool> {
    match tokio::time::timeout(MUTE_ANSWER_IN, ask_mute(session, mute)).await {
        Ok(applied) => applied,
        Err(_) => {
            tracing::warn!("callaudiod: no answer to mute");
            None
        }
    }
}

async fn ask_mute(session: &Connection, mute: bool) -> Option<bool> {
    if !routing_available(session).await {
        return None;
    }
    let p = CallAudioProxy::new(session).await.ok()?;
    match p.mute_mic(mute).await {
        Ok(applied) => Some(applied),
        Err(e) => {
            tracing::warn!(error = %e, "callaudiod: mute");
            None
        }
    }
}

pub async fn set_speaker(session: &Connection, on: bool) -> bool {
    if !routing_available(session).await {
        return false;
    }
    match CallAudioProxy::new(session).await {
        Ok(p) => p.enable_speaker(on).await.unwrap_or(false),
        Err(_) => false,
    }
}
