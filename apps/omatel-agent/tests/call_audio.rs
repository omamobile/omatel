// SPDX-License-Identifier: GPL-3.0-or-later
//! Call audio without callaudiod: the agent switches the card to the
//! device's call profile (`Config::call_profile`) through `pactl` while a
//! call is active and puts the replaced profile back after the last call.
//! `pactl` is a script that plays a card with dodge's profiles and logs
//! every invocation; the scripted ModemManager and imsd carry the calls.
//!
//! What is pinned: an IMS call and a modem call each switch to the call
//! profile when answered or dialed, before the backend accepts or places
//! it (not while an incoming call rings), a refused dial switches nothing, and restore the previous one
//! when they end; imsd going away mid-call restores; a restarted agent
//! restores a profile left behind when no call shows up, and keeps the
//! call profile when it finds the call still active (and switches to it
//! for a call it finds active); a profile chosen
//! during the call is left alone; speaker, headset and mute follow the
//! agent's call list with PipeWire's full profile names; `pactl` errors
//! are not swallowed; and volumes are never touched.

use std::path::{Path, PathBuf};
use std::time::Duration;

use omatel_agent::{CallProfile, Config, Launcher, LockProbe};
use omatel_api::Phone1Proxy;
use omatel_mock::bus::PrivateBus;
use omatel_mock::ims::MockIms;
use omatel_mock::mm::MockModem;
use omatel_mock::notifications::MockNotifications;

const FRIEND: &str = "+12025550100";
const CARD: &str = "alsa_card.platform-sound";
const SPEAKER: &str = "HiFi (Mic, Speaker)";
const EARPIECE: &str = "HiFi (Earpiece, Mic)";
const HEADPHONES: &str = "HiFi (Headphones, Mic)";
const HEADSET: &str = "HiFi (Headphones, Headset)";
const VC_SPEAKER: &str = "Voice Call (Mic, Speaker)";
const VC_EARPIECE: &str = "Voice Call (Earpiece, Mic)";
const VC_HEADPHONES: &str = "Voice Call (Headphones, Mic)";
const VC_HEADSET: &str = "Voice Call (Headphones, Headset)";

/// A `pactl` with one card: `-f json list cards`, `set-card-profile` and
/// `set-source-mute`. Headphones profiles become available when
/// `$d/headphones` exists. `$d/fail` makes every command fail.
fn fake_pactl(dir: &Path, active: &str) -> PathBuf {
    std::fs::write(dir.join("active"), active).unwrap();
    std::fs::write(dir.join("mute"), "0").unwrap();
    let script = dir.join("pactl");
    let body = format!(
        r#"#!/bin/sh
d='{d}'
echo "$*" >> "$d/log"
if [ -e "$d/fail" ]; then
  echo "pactl: connection refused" >&2
  exit 1
fi
if [ "$1 $2 $3 $4" = "-f json list cards" ]; then
  a=$(cat "$d/active")
  hp=false
  [ -e "$d/headphones" ] && hp=true
  printf '[{{"index":47,"name":"{CARD}","active_profile":"%s","profiles":{{"off":{{"available":true}},"{HEADPHONES}":{{"available":%s}},"{HEADSET}":{{"available":%s}},"{SPEAKER}":{{"available":true}},"{EARPIECE}":{{"available":true}},"{VC_HEADPHONES}":{{"available":%s}},"{VC_HEADSET}":{{"available":%s}},"{VC_SPEAKER}":{{"available":true}},"{VC_EARPIECE}":{{"available":true}}}}}}]' "$a" "$hp" "$hp" "$hp" "$hp"
  exit 0
fi
if [ "$1" = set-card-profile ] && [ "$2" = "{CARD}" ]; then
  [ -e "$d/slow" ] && sleep 0.4
  printf '%s' "$3" > "$d/active"
  exit 0
fi
if [ "$1" = set-source-mute ] && [ "$2" = "@DEFAULT_SOURCE@" ]; then
  printf '%s' "$3" > "$d/mute"
  exit 0
fi
echo "pactl: unexpected invocation: $*" >&2
exit 1
"#,
        d = dir.display()
    );
    std::fs::write(&script, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

enum Before {
    Nothing,
    /// A previous agent left the card on the call profile.
    LeftOver,
    /// ... and imsd still has the call, active.
    LeftOverInCall,
    /// imsd has an active call the agent hasn't seen, on the speaker
    /// profile (the agent and PipeWire restarted during a call).
    InCall,
}

struct Rig {
    _system: PrivateBus,
    session: PrivateBus,
    dir: tempfile::TempDir,
    modem: MockModem,
    ims: MockIms,
    _notes: MockNotifications,
    phone: Phone1Proxy<'static>,
    state: PathBuf,
}

impl Rig {
    fn active(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("active")).unwrap()
    }

    fn pactl_log(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn mute(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("mute")).unwrap()
    }

    async fn call_is(&self, id: &str, state: &str) {
        eventually(|| async {
            self.phone
                .list_calls()
                .await
                .unwrap()
                .iter()
                .any(|c| c.id == id && c.state == state)
        })
        .await;
    }
}

async fn rig(before: Before) -> Rig {
    rig_with_profile(before, EARPIECE).await
}

async fn rig_with_profile(before: Before, profile: &str) -> Rig {
    let system = PrivateBus::start().unwrap();
    let session = PrivateBus::start().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("run/omatel/call-profile");
    let left_over = matches!(before, Before::LeftOver | Before::LeftOverInCall);
    let initial = if left_over { profile } else { SPEAKER };
    let pactl = fake_pactl(dir.path(), initial);
    if left_over {
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        std::fs::write(&state, format!("{CARD}\n{SPEAKER}\n")).unwrap();
    }
    let modem = MockModem::start(system.connect().await.unwrap())
        .await
        .unwrap();
    let ims = MockIms::start(system.connect().await.unwrap(), true)
        .await
        .unwrap();
    if matches!(before, Before::LeftOverInCall | Before::InCall) {
        let uni = ims.ring(FRIEND).await.unwrap();
        ims.remote_answer(&uni).await.unwrap();
    }
    let notes = MockNotifications::start(session.connect().await.unwrap(), true)
        .await
        .unwrap();
    let cfg = Config {
        data_dir: dir.path().join("data"),
        contacts_dir: dir.path().join("contacts"),
        settings_path: dir.path().join("config/settings.toml"),
        launcher: Launcher::Record(Default::default()),
        lock_probe: LockProbe::Fixed(false),
        dnd_path: dir.path().join("omarchy/notifications.json"),
        mms_units: Vec::new(),
        mms_timeout: Duration::from_secs(2),
        ims: true,
        call_profile: Some(CallProfile {
            profile: profile.into(),
            pactl,
            state: state.clone(),
            settle: Duration::from_millis(700),
            switching: Default::default(),
        }),
    };
    let sys = system.connect().await.unwrap();
    let ses = session.connect().await.unwrap();
    tokio::spawn(async move {
        omatel_agent::run(cfg, sys, ses).await.unwrap();
    });
    let client = session.connect().await.unwrap();
    let dbus = zbus::fdo::DBusProxy::new(&client).await.unwrap();
    for _ in 0..200 {
        if dbus
            .name_has_owner("org.omamobile.Phone1".try_into().unwrap())
            .await
            .unwrap()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let phone = Phone1Proxy::builder(&client)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    let r = Rig {
        _system: system,
        session,
        dir,
        modem,
        ims,
        _notes: notes,
        phone,
        state,
    };
    eventually(|| async { r.phone.modem_state().await.ok().as_deref() == Some("ready") }).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    r
}

async fn eventually<F, Fut>(f: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..250 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not reached in 5 s");
}

/// Only the card's profile was read and set: no volume, no mute.
fn only_profiles(log: &[String]) {
    for l in log {
        assert!(
            l == "-f json list cards" || l.starts_with(&format!("set-card-profile {CARD} ")),
            "unexpected pactl call: {l}"
        );
    }
}

fn only_profiles_or_mute(log: &[String]) {
    for l in log {
        assert!(
            l == "-f json list cards"
                || l.starts_with(&format!("set-card-profile {CARD} "))
                || l.starts_with("set-source-mute @DEFAULT_SOURCE@ "),
            "unexpected pactl call: {l}"
        );
        assert!(
            !l.contains("truncated") && !l.contains("Voice Call (Earpiece)")
                || l.contains("Voice Call (Earpiece, Mic)"),
            "truncated profile name: {l}"
        );
    }
}

#[tokio::test]
async fn ims_call_uses_the_earpiece_and_restores() {
    let r = rig(Before::Nothing).await;
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    r.call_is(&id, "ringing-in").await;
    assert_eq!(r.active(), SPEAKER, "ringing keeps the speaker");
    r.phone.answer(&id).await.unwrap();
    r.call_is(&id, "active").await;
    eventually(|| async { r.active() == EARPIECE }).await;
    let saved = std::fs::read_to_string(&r.state).unwrap();
    assert!(
        saved.starts_with(&format!("{CARD}\n{SPEAKER}\n")),
        "saved state keeps the replaced profile: {saved:?}"
    );
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
    eventually(|| async { !r.state.exists() }).await;
    only_profiles(&r.pactl_log());
}

#[tokio::test]
async fn the_switch_comes_before_the_call_is_accepted() {
    // imsd starts its player and recorder as the call turns active; a
    // profile switched after that ends them (seen on dodge, 2026-12-04).
    let r = rig(Before::Nothing).await;
    std::fs::write(r.dir.path().join("slow"), "").unwrap();
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    r.call_is(&id, "ringing-in").await;
    let phone = r.phone.clone();
    let aid = id.clone();
    let answering = tokio::spawn(async move { phone.answer(&aid).await });
    eventually(|| async {
        r.pactl_log()
            .iter()
            .any(|l| l.starts_with("set-card-profile") && l.ends_with(EARPIECE))
    })
    .await;
    assert!(
        r.ims.accepted().is_empty(),
        "the profile is switched before imsd is asked to accept"
    );
    answering.await.unwrap().unwrap();
    assert_eq!(r.ims.accepted(), vec![uni.clone()]);
    assert_eq!(r.active(), EARPIECE);
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
}

#[tokio::test]
async fn an_outgoing_call_switches_before_it_is_answered() {
    let r = rig(Before::Nothing).await;
    r.ims.set_auto_answer(false);
    let id = r.phone.dial("2025550101").await.unwrap();
    let uni = id.trim_start_matches("ims:").to_string();
    eventually(|| async { r.ims.state_of(&uni).as_deref() == Some("ringing") }).await;
    assert_eq!(r.active(), EARPIECE, "switched at Dial, before media");
    // Unanswered: the profile comes back.
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
    eventually(|| async { !r.state.exists() }).await;
}

#[tokio::test]
async fn a_refused_dial_leaves_the_profile_alone() {
    let r = rig(Before::Nothing).await;
    // Emergency and empty numbers are refused before any switch.
    assert!(r.phone.dial("112").await.is_err());
    assert!(r.phone.dial("abc").await.is_err());
    assert_eq!(r.active(), SPEAKER);
    eventually(|| async { !r.state.exists() }).await;
    assert!(
        !r.pactl_log()
            .iter()
            .any(|l| l.starts_with("set-card-profile")),
        "{:?}",
        r.pactl_log()
    );
}

#[tokio::test]
async fn modem_call_uses_the_earpiece_and_restores() {
    let r = rig(Before::Nothing).await;
    // A modem call: imsd isn't registered, the network delivers it CS.
    let path = r.modem.ring(FRIEND).await.unwrap();
    let id = path.to_string();
    r.call_is(&id, "ringing-in").await;
    r.phone.answer(&id).await.unwrap();
    r.call_is(&id, "active").await;
    eventually(|| async { r.active() == EARPIECE }).await;
    r.modem.remote_hangup(&path).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
    eventually(|| async { !r.state.exists() }).await;
    only_profiles(&r.pactl_log());
}

#[tokio::test]
async fn imsd_going_away_restores() {
    let r = rig(Before::Nothing).await;
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    r.call_is(&id, "ringing-in").await;
    r.phone.answer(&id).await.unwrap();
    eventually(|| async { r.active() == EARPIECE }).await;
    r.ims.stop().await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
    eventually(|| async { !r.state.exists() }).await;
}

#[tokio::test]
async fn restarted_agent_restores_a_left_over_profile() {
    let r = rig(Before::LeftOver).await;
    eventually(|| async { r.active() == SPEAKER }).await;
    eventually(|| async { !r.state.exists() }).await;
    only_profiles(&r.pactl_log());
}

#[tokio::test]
async fn restarted_agent_in_a_call_keeps_the_earpiece() {
    let r = rig(Before::LeftOverInCall).await;
    let calls = r.phone.list_calls().await.unwrap();
    assert_eq!(calls.len(), 1, "the call is followed again");
    assert_eq!(calls[0].state, "active");
    // Past the settle time: still the call profile, the original kept.
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(r.active(), EARPIECE);
    let saved = std::fs::read_to_string(&r.state).unwrap();
    assert!(
        saved.starts_with(&format!("{CARD}\n{SPEAKER}\n")),
        "saved state keeps the replaced profile: {saved:?}"
    );
    let uni = calls[0].id.trim_start_matches("ims:").to_string();
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
}

#[tokio::test]
async fn a_call_found_active_uses_the_earpiece() {
    let r = rig(Before::InCall).await;
    eventually(|| async { r.active() == EARPIECE }).await;
    let calls = r.phone.list_calls().await.unwrap();
    let uni = calls[0].id.trim_start_matches("ims:").to_string();
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
    eventually(|| async { !r.state.exists() }).await;
}

#[tokio::test]
async fn a_profile_chosen_during_the_call_stays() {
    let r = rig(Before::Nothing).await;
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    r.call_is(&id, "ringing-in").await;
    r.phone.answer(&id).await.unwrap();
    r.call_is(&id, "active").await;
    eventually(|| async { r.active() == EARPIECE }).await;
    // Headphones (or the user) took over during the call.
    std::fs::write(r.dir.path().join("active"), "HiFi (Headphones, Mic)").unwrap();
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { !r.state.exists() }).await;
    assert_eq!(r.active(), "HiFi (Headphones, Mic)");
}

#[tokio::test]
async fn a_profile_chosen_while_ringing_stays() {
    let r = rig(Before::Nothing).await;
    r.ims.set_auto_answer(false);
    let id = r.phone.dial("2025550102").await.unwrap();
    let uni = id.trim_start_matches("ims:").to_string();
    assert_eq!(r.active(), EARPIECE);
    r.call_is(&id, "ringing-out").await;
    // Headphones plugged in while the outgoing call is ringing.
    std::fs::write(r.dir.path().join("active"), "HiFi (Headphones, Mic)").unwrap();
    r.ims.remote_answer(&uni).await.unwrap();
    r.call_is(&id, "active").await;
    assert_eq!(
        r.active(),
        "HiFi (Headphones, Mic)",
        "becoming active must not override a profile chosen while ringing"
    );
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { !r.state.exists() }).await;
    assert_eq!(r.active(), "HiFi (Headphones, Mic)");
}

#[tokio::test]
async fn failed_answer_restores_the_fallback_profile() {
    let r = rig(Before::Nothing).await;
    r.ims.set_fail_accept(true);
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    r.call_is(&id, "ringing-in").await;
    assert_eq!(r.active(), SPEAKER);

    assert!(r.phone.answer(&id).await.is_err());
    eventually(|| async { r.active() == SPEAKER }).await;
    eventually(|| async { !r.state.exists() }).await;

    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.phone.list_calls().await.unwrap().is_empty() }).await;
}

#[tokio::test]
async fn callaudiod_keeps_active_only_timing() {
    use std::sync::{Arc, Mutex};
    use zbus::interface;

    struct FakeCallAudio {
        modes: Arc<Mutex<Vec<u32>>>,
    }
    #[interface(name = "org.mobian_project.CallAudio")]
    impl FakeCallAudio {
        fn select_mode(&self, mode: u32) -> bool {
            self.modes.lock().unwrap().push(mode);
            true
        }
        fn enable_speaker(&self, _enable: bool) -> bool {
            true
        }
        fn mute_mic(&self, _mute: bool) -> bool {
            true
        }
    }

    let r = rig(Before::Nothing).await;
    let modes = Arc::new(Mutex::new(Vec::new()));
    let conn = r.session.connect().await.unwrap();
    conn.object_server()
        .at(
            "/org/mobian_project/CallAudio",
            FakeCallAudio {
                modes: modes.clone(),
            },
        )
        .await
        .unwrap();
    conn.request_name("org.mobian_project.CallAudio")
        .await
        .unwrap();

    // A refused dial must not poke callaudiod at all.
    assert!(r.phone.dial("112").await.is_err());
    assert!(modes.lock().unwrap().is_empty());

    // An outgoing call switches callaudiod only when it turns active, not on dial.
    r.ims.set_auto_answer(false);
    let id = r.phone.dial(FRIEND).await.unwrap();
    let uni = id.trim_start_matches("ims:").to_string();
    r.call_is(&id, "ringing-out").await;
    assert!(
        modes.lock().unwrap().is_empty(),
        "callaudiod must not be switched before active: {:?}",
        modes.lock().unwrap()
    );
    r.ims.remote_answer(&uni).await.unwrap();
    r.call_is(&id, "active").await;
    eventually(|| async { *modes.lock().unwrap() == vec![1] }).await;
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { *modes.lock().unwrap() == vec![1, 0] }).await;
    // Fallback pactl was never touched while callaudiod owned the name.
    assert!(r.pactl_log().is_empty());
}

#[tokio::test]
async fn fallback_routing_is_available_without_callaudiod() {
    let r = rig(Before::Nothing).await;
    assert!(r.phone.audio_routing().await.unwrap());
}

#[tokio::test]
async fn speaker_and_earpiece_use_full_profile_names() {
    let r = rig(Before::Nothing).await;
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    r.call_is(&id, "ringing-in").await;
    r.phone.answer(&id).await.unwrap();
    r.call_is(&id, "active").await;
    eventually(|| async { r.active() == EARPIECE }).await;
    r.phone.set_route("speaker").await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
    assert_eq!(r.phone.route().await.unwrap(), "speaker");
    r.phone.set_route("earpiece").await.unwrap();
    eventually(|| async { r.active() == EARPIECE }).await;
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
    eventually(|| async { !r.state.exists() }).await;
}

#[tokio::test]
async fn mute_and_unmute_use_pactl_and_restore_on_hangup() {
    let r = rig(Before::Nothing).await;
    let path = r.modem.ring(FRIEND).await.unwrap();
    let id = path.to_string();
    r.call_is(&id, "ringing-in").await;
    r.phone.answer(&id).await.unwrap();
    eventually(|| async { r.active() == EARPIECE }).await;
    r.phone.set_mute(true).await.unwrap();
    eventually(|| async { r.mute() == "1" }).await;
    assert!(r.phone.muted().await.unwrap());
    r.phone.set_mute(false).await.unwrap();
    eventually(|| async { r.mute() == "0" }).await;
    r.phone.set_mute(true).await.unwrap();
    eventually(|| async { r.mute() == "1" }).await;
    r.modem.remote_hangup(&path).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
    eventually(|| async { r.mute() == "0" }).await;
    eventually(|| async { !r.phone.muted().await.unwrap() }).await;
    only_profiles_or_mute(&r.pactl_log());
}

#[tokio::test]
async fn headset_jack_selects_headphones_profile() {
    let r = rig(Before::Nothing).await;
    std::fs::write(r.dir.path().join("headphones"), "").unwrap();
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    r.call_is(&id, "ringing-in").await;
    r.phone.answer(&id).await.unwrap();
    eventually(|| async { r.active() == HEADSET || r.active() == HEADPHONES }).await;
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
}

#[tokio::test]
async fn voice_call_profiles_use_the_full_pipewire_names() {
    let r = rig_with_profile(Before::Nothing, VC_EARPIECE).await;
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    r.call_is(&id, "ringing-in").await;
    r.phone.answer(&id).await.unwrap();
    eventually(|| async { r.active() == VC_EARPIECE }).await;
    r.phone.set_route("speaker").await.unwrap();
    eventually(|| async { r.active() == VC_SPEAKER }).await;
    assert!(
        r.pactl_log()
            .iter()
            .any(|l| l == &format!("set-card-profile {CARD} {VC_SPEAKER}")),
        "{:?}",
        r.pactl_log()
    );
    assert!(
        !r.pactl_log()
            .iter()
            .any(|l| l.contains("Voice Call (Speaker)")
                || l.contains("Voice Call (Earpiece)") && !l.contains("Mic")),
        "{:?}",
        r.pactl_log()
    );
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
}

#[tokio::test]
async fn modem_and_ims_calls_share_the_profile_until_the_last_ends() {
    let r = rig(Before::Nothing).await;
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let ims_id = format!("ims:{uni}");
    r.call_is(&ims_id, "ringing-in").await;
    r.phone.answer(&ims_id).await.unwrap();
    eventually(|| async { r.active() == EARPIECE }).await;
    let path = r.modem.ring("+12025550101").await.unwrap();
    r.call_is(path.as_str(), "ringing-in").await;
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async {
        r.phone
            .list_calls()
            .await
            .unwrap()
            .iter()
            .all(|c| c.id != ims_id)
    })
    .await;
    assert_eq!(
        r.active(),
        EARPIECE,
        "the modem call still holds the profile"
    );
    r.phone.answer(path.as_str()).await.unwrap();
    r.modem.remote_hangup(&path).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
}

#[tokio::test]
async fn pactl_errors_are_not_swallowed() {
    let r = rig(Before::Nothing).await;
    std::fs::write(r.dir.path().join("fail"), "").unwrap();
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    r.call_is(&id, "ringing-in").await;
    r.phone.answer(&id).await.unwrap();
    r.call_is(&id, "active").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(r.active(), SPEAKER, "a failed pactl must not look switched");
    assert!(
        r.pactl_log()
            .iter()
            .any(|l| l.contains("list cards") || l.starts_with("set-card-profile")),
        "{:?}",
        r.pactl_log()
    );
    r.ims.remote_hangup(&uni).await.unwrap();
}

#[tokio::test]
async fn speaker_route_restores_the_previous_profile_on_hangup() {
    let r = rig(Before::Nothing).await;
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    r.call_is(&id, "ringing-in").await;
    r.phone.answer(&id).await.unwrap();
    eventually(|| async { r.active() == EARPIECE }).await;
    r.phone.set_route("speaker").await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.active() == SPEAKER }).await;
    eventually(|| async { !r.state.exists() }).await;
    eventually(|| async { r.phone.route().await.unwrap() == "earpiece" }).await;
}
