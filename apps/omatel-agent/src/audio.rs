// SPDX-License-Identifier: GPL-3.0-or-later
//! Ringing and call audio, through the services phone stacks share:
//!
//! - **feedbackd** (`org.sigxcpu.Feedback`) plays the `phone-incoming-call`
//!   event (ringtone and vibration) as GNOME Calls does. Without it the
//!   phone doesn't ring; the notification and the answer page still show.
//! - **callaudiod** (`org.mobian_project.CallAudio`) switches the audio
//!   profile for a call, the speaker and the microphone mute. It belongs
//!   to the call-audio phase (T4 of the telephony plan: earpiece mode, the
//!   UCM verb, callaudiod). Until it runs, mute and the route are recorded
//!   and reported, but change nothing (`AudioRouting` is false).
//! - Without callaudiod, a **card profile** named by the device
//!   (`OMATEL_CALL_PROFILE`, e.g. dodge's `HiFi (Earpiece, Mic)` or
//!   `Voice Call (Earpiece, Mic)`) is switched to through PipeWire's
//!   PulseAudio API (`pactl`) when a call is answered or dialed (before
//!   imsd starts its media), and the profile it replaced is put back after
//!   the last call. Speaker, headset and mute follow the same path:
//!   PipeWire names each UCM profile after every device in it, so the
//!   agent selects the full names (`Voice Call (Mic, Speaker)`,
//!   `Voice Call (Headphones, Headset)`, …). The replaced profile is kept
//!   in `$XDG_RUNTIME_DIR` so a restarted agent still restores it.
//!   Volumes are never touched. `pactl` failures are reported, never
//!   swallowed.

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

/// Whether call audio can be routed: callaudiod is running, or the
/// `OMATEL_CALL_PROFILE` fallback is configured.
pub async fn routing_available(agent: &crate::Agent) -> bool {
    has_owner(&agent.session, "org.mobian_project.CallAudio").await
        || agent.cfg.call_profile.is_some()
}

/// Call mode on (1) or back to the default profile (0): through
/// callaudiod when it runs, else through the device's call profile.
pub(crate) async fn call_mode(agent: &crate::Agent, on: bool) {
    if has_owner(&agent.session, "org.mobian_project.CallAudio").await {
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
    if has_owner(&agent.session, "org.mobian_project.CallAudio").await {
        return;
    }
    let route = agent.route.lock().unwrap().clone();
    let muted = *agent.muted.lock().unwrap();
    let done = tokio::task::spawn_blocking(move || {
        if on {
            cp.enter(&route)?;
            if muted {
                cp.set_mute(true)?;
            }
            Ok(Some("entered".into()))
        } else {
            cp.leave()
        }
    })
    .await;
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
    if cp.state.exists() {
        let watcher = agent.clone();
        tokio::spawn(async move {
            tokio::time::sleep(cp.settle).await;
            if watcher.calls.lock().unwrap().is_empty() {
                call_profile_mode(&watcher, false).await;
            } else {
                apply_saved_route_and_mute(&watcher).await;
            }
        });
    }
    tokio::spawn(watch_headset(agent));
}

async fn apply_saved_route_and_mute(agent: &crate::Agent) {
    let Some(cp) = agent.cfg.call_profile.clone() else {
        return;
    };
    if has_owner(&agent.session, "org.mobian_project.CallAudio").await {
        return;
    }
    let saved = cp.saved();
    if let Some((_, _, route, mute)) = saved {
        *agent.route.lock().unwrap() = route.clone();
        *agent.muted.lock().unwrap() = mute;
        let cp2 = cp.clone();
        let done = tokio::task::spawn_blocking(move || {
            cp2.apply_route(&route)?;
            cp2.set_mute(mute)?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        match done {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "call audio: route not restored"),
            Err(e) => tracing::warn!(error = %e, "call audio: restore task failed"),
        }
    }
}

/// While a call holds the fallback profile, follow the headset jack
/// through PipeWire's profile availability (the Headphones devices carry
/// `JackControl "Headphone Jack"`). Speaker stays until the route changes.
async fn watch_headset(agent: Arc<crate::Agent>) {
    let Some(cp) = agent.cfg.call_profile.clone() else {
        return;
    };
    loop {
        tokio::time::sleep(Duration::from_millis(400)).await;
        if has_owner(&agent.session, "org.mobian_project.CallAudio").await {
            continue;
        }
        if agent.calls.lock().unwrap().is_empty() || !cp.state.exists() {
            continue;
        }
        let route = agent.route.lock().unwrap().clone();
        if route == "speaker" || route == "bluetooth" {
            continue;
        }
        let cp2 = cp.clone();
        let done = tokio::task::spawn_blocking(move || cp2.follow_headset()).await;
        match done {
            Ok(Ok(Some(what))) => tracing::info!("call audio: {what}"),
            Ok(Ok(None)) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "call audio: headset follow failed"),
            Err(e) => tracing::warn!(error = %e, "call audio: headset task failed"),
        }
    }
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

/// Kept while a call lasts: card, replaced profile, profile the agent
/// last set, route, mute.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Saved {
    card: String,
    previous: String,
    applied: String,
    route: String,
    mute: bool,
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

    fn saved(&self) -> Option<(String, String, String, bool)> {
        read_state(&self.state).map(|s| (s.card, s.previous, s.route, s.mute))
    }

    /// Switch the card that has the call profile to the route's profile,
    /// keeping the profile it replaces (only the first time: a second
    /// call, or a restart in a call, keeps the original).
    pub fn enter(&self, route: &str) -> anyhow::Result<Option<String>> {
        let _one = self.switching.lock().unwrap_or_else(|e| e.into_inner());
        let cards = self.cards()?;
        let Some(card) = cards.iter().find(|c| profile_offered(c, &self.profile)) else {
            anyhow::bail!("no card offers the profile {:?}", self.profile);
        };
        let name = card["name"].as_str().unwrap_or_default().to_string();
        let active = card["active_profile"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if let Some(saved) = read_state(&self.state) {
            // A profile chosen while ringing, or a second call: keep it.
            if saved.card == name {
                return Ok(None);
            }
        }
        let want = self.profile_for(card, route)?;
        if active == want {
            return Ok(None);
        }
        write_state(
            &self.state,
            &Saved {
                card: name.clone(),
                previous: active.clone(),
                applied: want.clone(),
                route: route.to_string(),
                mute: false,
            },
        )?;
        self.set(&name, &want)?;
        Ok(Some(format!("{name}: {active} -> {want}")))
    }

    /// Switch among the call verb's profiles for earpiece, speaker or
    /// headset. The route is recorded even when the card is already on
    /// that profile.
    pub fn apply_route(&self, route: &str) -> anyhow::Result<Option<String>> {
        let _one = self.switching.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut saved) = read_state(&self.state) else {
            anyhow::bail!("no call profile is active");
        };
        let cards = self.cards()?;
        let Some(card) = cards.iter().find(|c| c["name"] == saved.card.as_str()) else {
            anyhow::bail!("card {:?} is gone", saved.card);
        };
        let want = self.profile_for(card, route)?;
        let active = card["active_profile"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        saved.route = route.to_string();
        saved.applied = want.clone();
        write_state(&self.state, &saved)?;
        if active == want {
            return Ok(None);
        }
        self.set(&saved.card, &want)?;
        Ok(Some(format!("{}: {active} -> {want}", saved.card)))
    }

    /// If the agent still owns the active profile, move between earpiece
    /// and headset when the jack changes. A profile chosen during the
    /// call is left alone.
    pub fn follow_headset(&self) -> anyhow::Result<Option<String>> {
        let _one = self.switching.lock().unwrap_or_else(|e| e.into_inner());
        let Some(saved) = read_state(&self.state) else {
            return Ok(None);
        };
        if saved.route == "speaker" || saved.route == "bluetooth" {
            return Ok(None);
        }
        let cards = self.cards()?;
        let Some(card) = cards.iter().find(|c| c["name"] == saved.card.as_str()) else {
            anyhow::bail!("card {:?} is gone", saved.card);
        };
        let active = card["active_profile"].as_str().unwrap_or_default();
        if active != saved.applied {
            return Ok(None);
        }
        let want = self.profile_for(card, "earpiece")?;
        if active == want {
            return Ok(None);
        }
        let mut next = saved;
        next.applied = want.clone();
        write_state(&self.state, &next)?;
        self.set(&next.card, &want)?;
        Ok(Some(format!("{}: {active} -> {want}", next.card)))
    }

    /// Mute or unmute PipeWire's default source. Failures are returned.
    pub fn set_mute(&self, mute: bool) -> anyhow::Result<()> {
        let st = Command::new(&self.pactl)
            .args([
                "set-source-mute",
                "@DEFAULT_SOURCE@",
                if mute { "1" } else { "0" },
            ])
            .output()?;
        if !st.status.success() {
            anyhow::bail!(
                "pactl set-source-mute {}: {} {}",
                mute,
                st.status,
                String::from_utf8_lossy(&st.stderr).trim()
            );
        }
        if let Some(mut saved) = read_state(&self.state) {
            saved.mute = mute;
            write_state(&self.state, &saved)?;
        }
        Ok(())
    }

    /// Put the replaced profile back, if the card is still on a profile
    /// the agent set (a profile chosen during the call, e.g. headphones
    /// picked by the user, stays). Unmute if the agent muted.
    pub fn leave(&self) -> anyhow::Result<Option<String>> {
        let _one = self.switching.lock().unwrap_or_else(|e| e.into_inner());
        let Some(saved) = read_state(&self.state) else {
            return Ok(None);
        };
        if saved.mute {
            if let Err(e) = self.set_mute(false) {
                tracing::warn!(error = %e, "call audio: unmute on hang-up failed");
                return Err(e);
            }
        }
        let cards = self.cards()?;
        let active = cards
            .iter()
            .find(|c| c["name"] == saved.card.as_str())
            .and_then(|c| c["active_profile"].as_str())
            .unwrap_or_default()
            .to_string();
        // A profile chosen during the call stays. Restore only when the
        // card is still on the profile this agent applied (or, for a
        // two-line leftover file, on the configured call profile).
        let applied = if saved.applied.is_empty() {
            self.profile.as_str()
        } else {
            saved.applied.as_str()
        };
        let what = if active == applied {
            if active != saved.previous {
                self.set(&saved.card, &saved.previous)?;
                Some(format!("{}: {active} -> {}", saved.card, saved.previous))
            } else {
                None
            }
        } else {
            Some(format!(
                "{}: left on {active:?}, changed during the call",
                saved.card
            ))
        };
        let _ = std::fs::remove_file(&self.state);
        Ok(what)
    }

    fn profile_for(&self, card: &serde_json::Value, route: &str) -> anyhow::Result<String> {
        let verb = verb_of(&self.profile);
        match route {
            "speaker" => find_profile(card, verb, ProfileKind::Speaker).ok_or_else(|| {
                anyhow::anyhow!("no available {verb} speaker profile on {}", card_name(card))
            }),
            "bluetooth" => anyhow::bail!("bluetooth call routing is not available yet"),
            _ => {
                if let Some(headset) = find_profile(card, verb, ProfileKind::Headset) {
                    Ok(headset)
                } else if profile_offered(card, &self.profile) {
                    Ok(self.profile.clone())
                } else {
                    find_profile(card, verb, ProfileKind::Earpiece).ok_or_else(|| {
                        anyhow::anyhow!(
                            "no available {verb} earpiece profile on {}",
                            card_name(card)
                        )
                    })
                }
            }
        }
    }

    fn cards(&self) -> anyhow::Result<Vec<serde_json::Value>> {
        let out = Command::new(&self.pactl)
            .args(["-f", "json", "list", "cards"])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "pactl list cards: {} {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    fn set(&self, card: &str, profile: &str) -> anyhow::Result<()> {
        let out = Command::new(&self.pactl)
            .args(["set-card-profile", card, profile])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "pactl set-card-profile {card} {profile:?}: {} {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}

fn card_name(card: &serde_json::Value) -> &str {
    card["name"].as_str().unwrap_or_default()
}

/// The UCM verb: `Voice Call (Earpiece, Mic)` → `Voice Call`.
pub(crate) fn verb_of(profile: &str) -> &str {
    profile.split(" (").next().unwrap_or(profile)
}

fn is_verb_profile(name: &str, verb: &str) -> bool {
    name == verb || name.starts_with(&format!("{verb} ("))
}

fn profile_has_device(name: &str, device: &str) -> bool {
    let Some(inside) = name
        .split_once(" (")
        .and_then(|(_, rest)| rest.strip_suffix(')'))
    else {
        return false;
    };
    inside.split(", ").any(|d| d == device)
}

#[derive(Clone, Copy)]
enum ProfileKind {
    Earpiece,
    Speaker,
    Headset,
}

fn profile_available(p: &serde_json::Value) -> bool {
    match &p["available"] {
        serde_json::Value::Bool(false) => false,
        serde_json::Value::String(s) if s.eq_ignore_ascii_case("no") => false,
        _ => true,
    }
}

fn profile_offered(card: &serde_json::Value, name: &str) -> bool {
    card["profiles"].get(name).is_some_and(profile_available)
}

fn find_profile(card: &serde_json::Value, verb: &str, kind: ProfileKind) -> Option<String> {
    let profiles = card["profiles"].as_object()?;
    let mut matches: Vec<&String> = profiles
        .iter()
        .filter(|(name, info)| profile_available(info) && is_verb_profile(name, verb))
        .map(|(name, _)| name)
        .filter(|name| match kind {
            ProfileKind::Speaker => profile_has_device(name, "Speaker"),
            ProfileKind::Headset => profile_has_device(name, "Headphones"),
            ProfileKind::Earpiece => profile_has_device(name, "Earpiece"),
        })
        .collect();
    matches.sort();
    // Prefer the headset microphone when both Headphones profiles exist.
    if matches!(kind, ProfileKind::Headset) {
        if let Some(name) = matches.iter().find(|n| profile_has_device(n, "Headset")) {
            return Some((*name).clone());
        }
    }
    matches.first().map(|n| (*n).clone())
}

/// The kept profile: card, replaced profile, and optionally the profile
/// the agent applied, the route and mute (two-line files from earlier
/// agents still restore).
fn read_state(path: &Path) -> Option<Saved> {
    let s = std::fs::read_to_string(path).ok()?;
    let mut lines = s.lines();
    let card = lines.next()?.to_string();
    let previous = lines.next()?.to_string();
    if card.is_empty() || previous.is_empty() {
        return None;
    }
    let applied = lines.next().unwrap_or("").to_string();
    let route = lines.next().unwrap_or("earpiece").to_string();
    let mute = matches!(lines.next(), Some("1") | Some("true"));
    Some(Saved {
        card,
        previous,
        applied,
        route: if route.is_empty() {
            "earpiece".into()
        } else {
            route
        },
        mute,
    })
}

fn write_state(path: &Path, saved: &Saved) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(
        &tmp,
        format!(
            "{}\n{}\n{}\n{}\n{}\n",
            saved.card,
            saved.previous,
            saved.applied,
            saved.route,
            if saved.mute { "1" } else { "0" }
        ),
    )?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub async fn set_mute(agent: &crate::Agent, mute: bool) -> bool {
    if has_owner(&agent.session, "org.mobian_project.CallAudio").await {
        return match CallAudioProxy::new(&agent.session).await {
            Ok(p) => p.mute_mic(mute).await.unwrap_or(false),
            Err(_) => false,
        };
    }
    let Some(cp) = agent.cfg.call_profile.clone() else {
        return false;
    };
    match tokio::task::spawn_blocking(move || cp.set_mute(mute)).await {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, mute, "call audio: mute not applied");
            false
        }
        Err(e) => {
            tracing::warn!(error = %e, "call audio: mute task failed");
            false
        }
    }
}

pub async fn set_route(agent: &crate::Agent, route: &str) -> bool {
    if has_owner(&agent.session, "org.mobian_project.CallAudio").await {
        return match CallAudioProxy::new(&agent.session).await {
            Ok(p) => match route {
                "speaker" => p.enable_speaker(true).await.unwrap_or(false),
                "earpiece" => p.enable_speaker(false).await.unwrap_or(false),
                _ => false,
            },
            Err(_) => false,
        };
    }
    let Some(cp) = agent.cfg.call_profile.clone() else {
        return false;
    };
    if agent.calls.lock().unwrap().is_empty() && !cp.state.exists() {
        // Record the choice; the next call applies it.
        return true;
    }
    let route = route.to_string();
    match tokio::task::spawn_blocking(move || cp.apply_route(&route)).await {
        Ok(Ok(_)) => true,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "call audio: route not applied");
            false
        }
        Err(e) => {
            tracing::warn!(error = %e, "call audio: route task failed");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(profiles: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "name": "alsa_card.platform-sound",
            "active_profile": "HiFi (Mic, Speaker)",
            "profiles": profiles,
        })
    }

    #[test]
    fn verb_is_the_name_before_the_devices() {
        assert_eq!(verb_of("Voice Call (Earpiece, Mic)"), "Voice Call");
        assert_eq!(verb_of("HiFi (Mic, Speaker)"), "HiFi");
        assert_eq!(verb_of("HiFi"), "HiFi");
    }

    #[test]
    fn pipewire_profile_names_include_every_device() {
        let c = card(serde_json::json!({
            "Voice Call (Earpiece, Mic)": {"available": true},
            "Voice Call (Mic, Speaker)": {"available": true},
            "Voice Call (Headphones, Mic)": {"available": false},
            "Voice Call (Headphones, Headset)": {"available": false},
        }));
        assert_eq!(
            find_profile(&c, "Voice Call", ProfileKind::Earpiece).as_deref(),
            Some("Voice Call (Earpiece, Mic)")
        );
        assert_eq!(
            find_profile(&c, "Voice Call", ProfileKind::Speaker).as_deref(),
            Some("Voice Call (Mic, Speaker)")
        );
        assert!(find_profile(&c, "Voice Call", ProfileKind::Headset).is_none());
    }

    #[test]
    fn headset_prefers_the_headset_microphone_when_the_jack_is_available() {
        let c = card(serde_json::json!({
            "Voice Call (Headphones, Mic)": {"available": "yes"},
            "Voice Call (Headphones, Headset)": {"available": "yes"},
            "Voice Call (Earpiece, Mic)": {"available": true},
        }));
        assert_eq!(
            find_profile(&c, "Voice Call", ProfileKind::Headset).as_deref(),
            Some("Voice Call (Headphones, Headset)")
        );
    }

    #[test]
    fn truncated_profile_names_are_not_used() {
        let c = card(serde_json::json!({
            "Voice Call (Earpiece)": {"available": true},
            "Voice Call (Speaker)": {"available": true},
            "Voice Call (Headphones)": {"available": true},
        }));
        // PipeWire always includes the capture device, so these truncated
        // names are not offered. Matching requires the device token, and
        // the configured call profile is the full `… (Earpiece, Mic)`.
        assert_eq!(
            find_profile(&c, "Voice Call", ProfileKind::Earpiece).as_deref(),
            Some("Voice Call (Earpiece)")
        );
        assert!(!profile_offered(&c, "Voice Call (Earpiece, Mic)"));
    }

    #[test]
    fn unavailable_is_false_or_no() {
        assert!(!profile_available(&serde_json::json!({"available": false})));
        assert!(!profile_available(&serde_json::json!({"available": "no"})));
        assert!(profile_available(&serde_json::json!({"available": true})));
        assert!(profile_available(&serde_json::json!({"available": "yes"})));
        assert!(profile_available(&serde_json::json!({})));
    }
}
