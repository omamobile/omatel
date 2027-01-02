// SPDX-License-Identifier: GPL-3.0-or-later
//! Calls: follow each Call object (ModemManager or imsd) from arrival to
//! its end, ring and notify for incoming ones, hang up on blocked numbers,
//! place outgoing calls (never emergency ones, yet), switch call audio, and
//! write the call log.

use std::sync::Arc;

use futures_util::StreamExt;
use omatel_api::CallInfo;
use omatel_contacts::number;
use omatel_mm as mm;
use omatel_notify::{Notification, Urgency, DEFAULT_ACTION, PHONE};
use omatel_store::{CallDirection, CallOutcome, CallRecord};
use zbus::zvariant::OwnedObjectPath;

use crate::util::now_ms;
use crate::{audio, iface, ims, Agent, Backend, Target, Tracked};

/// The name Omamobile's shell call card owns while it runs
/// (omamobile-shell's omamobile-call-watch).
const CALL_CARD: &str = "org.omamobile.CallCard";

async fn proxy(agent: &Agent, path: &str) -> zbus::Result<mm::CallProxy<'static>> {
    mm::CallProxy::builder(&agent.system)
        .path(path.to_string())?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
}

/// Start following a ModemManager call (idempotent).
pub async fn track(agent: Arc<Agent>, path: OwnedObjectPath) {
    let key = path.to_string();
    if agent.calls.lock().unwrap().contains_key(&key) {
        return;
    }
    let call = match proxy(&agent, &key).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(path = %key, error = %e, "cannot follow the call");
            return;
        }
    };
    // Subscribe before reading the state, so no change slips between.
    let Ok(mut changes) = call.receive_call_state_changed().await else {
        return;
    };
    let (Ok(number), Ok(direction), Ok(state)) = (
        call.number().await,
        call.direction().await,
        call.state().await,
    ) else {
        tracing::warn!(path = %key, "call vanished before it could be read");
        return;
    };
    let state = mm::CallState::from_i32(state);
    if state == mm::CallState::Terminated {
        // A leftover from before we started: nothing to show or log.
        if let Some(v) = agent.modem_handle().and_then(|m| m.voice) {
            let _ = v.delete_call(&path.as_ref()).await;
        }
        return;
    }
    let incoming = direction == mm::call_direction::INCOMING;
    let info = CallInfo {
        id: key.clone(),
        number: number.clone(),
        name: agent.name_for(&number),
        direction: if incoming { "incoming" } else { "outgoing" }.into(),
        state: state.name().into(),
        started_ms: now_ms(),
        answered_ms: if state == mm::CallState::Active {
            now_ms()
        } else {
            0
        },
    };
    {
        let mut calls = agent.calls.lock().unwrap();
        if calls.contains_key(&key) {
            return;
        }
        calls.insert(
            key.clone(),
            Tracked {
                info,
                backend: Backend::Modem(path.clone()),
                declined: false,
                blocked: false,
                silenced: false,
                post_dial: String::new(),
                feedback: None,
                hushed: false,
                notification: None,
                logged: false,
            },
        );
    }
    tracing::info!(path = %key, incoming, state = state.name(), "call");
    if incoming && matches!(state, mm::CallState::RingingIn | mm::CallState::Waiting) {
        ringing(&agent, &key).await;
    } else {
        if state == mm::CallState::Active {
            audio::call_profile_mode(&agent, true).await;
        }
        emit_state(&agent, &key).await;
    }
    let watcher = agent.clone();
    tokio::spawn(async move {
        while let Some(sig) = changes.next().await {
            let Ok(a) = sig.args() else { continue };
            let new = mm::CallState::from_i32(a.new);
            changed(&watcher, &key, new, a.reason).await;
            if new == mm::CallState::Terminated {
                break;
            }
        }
    });
}

/// Start following an IMS call (idempotent): an incoming one rings like a
/// modem call; its state changes arrive through [`ims::watch`]. Returns
/// `true` when the call was newly inserted.
pub(crate) async fn track_ims(agent: Arc<Agent>, call: mm::ims::ImsCall) -> bool {
    let key = ims::key(&call.uni);
    let state = mm::ims::call_state(&call.state);
    if state == mm::CallState::Terminated {
        return false;
    }
    let info = CallInfo {
        id: key.clone(),
        number: call.number.clone(),
        name: agent.name_for(&call.number),
        direction: if call.incoming {
            "incoming"
        } else {
            "outgoing"
        }
        .into(),
        state: state.name().into(),
        started_ms: now_ms(),
        answered_ms: if state == mm::CallState::Active {
            now_ms()
        } else {
            0
        },
    };
    {
        // Lock order everywhere: calls before ims.
        let mut calls = agent.calls.lock().unwrap();
        if calls.contains_key(&key) {
            return false;
        }
        // Never insert a call whose terminal signal already arrived.
        if agent.ims.lock().unwrap().ended_entry(&call.uni).is_some() {
            return false;
        }
        calls.insert(
            key.clone(),
            Tracked {
                info,
                backend: Backend::Ims(call.uni.clone()),
                declined: false,
                blocked: false,
                silenced: false,
                post_dial: String::new(),
                feedback: None,
                hushed: false,
                notification: None,
                logged: false,
            },
        );
    }
    tracing::info!(path = %key, incoming = call.incoming, state = state.name(), "IMS call");
    if call.incoming && matches!(state, mm::CallState::RingingIn | mm::CallState::Waiting) {
        ringing(&agent, &key).await;
    } else {
        if state == mm::CallState::Active {
            audio::call_mode(&agent, true).await;
        }
        emit_state(&agent, &key).await;
    }
    true
}

async fn emit_state(agent: &Agent, key: &str) {
    let info = agent.calls.lock().unwrap().get(key).map(|t| t.info.clone());
    if let Some(info) = info {
        iface::call_state_changed(agent, info).await;
    }
}

async fn hangup_backend(agent: &Agent, backend: &Backend) -> zbus::Result<()> {
    match backend {
        Backend::Modem(path) => proxy(agent, path.as_str()).await?.hangup().await,
        Backend::Ims(uni) => {
            if let Some(p) = agent.ims_proxy() {
                p.hang_up(uni).await
            } else {
                Ok(())
            }
        }
    }
}

async fn ringing(agent: &Arc<Agent>, key: &str) {
    let Some((info, backend)) = agent
        .calls
        .lock()
        .unwrap()
        .get(key)
        .map(|t| (t.info.clone(), t.backend.clone()))
    else {
        return;
    };
    let region = agent.region();
    let blocked = agent
        .blocked
        .lock()
        .unwrap()
        .is_blocked(&info.number, &region)
        .unwrap_or(false);
    if blocked {
        tracing::info!(
            path = key,
            "incoming call from a blocked number: hanging up"
        );
        if let Some(t) = agent.calls.lock().unwrap().get_mut(key) {
            t.blocked = true;
        }
        if let Err(e) = hangup_backend(agent, &backend).await {
            tracing::warn!(error = %e, "hang-up of a blocked call failed");
        }
        return;
    }
    let settings = agent.settings();
    // Silenced: logged and shown quietly, no ring. Unknown callers when the
    // setting says so, and anyone but a starred contact during Omarchy's
    // Do Not Disturb (Android's default for calls).
    let dnd = agent.do_not_disturb();
    let silenced = (!settings.ring_unknown_callers && !agent.is_contact(&info.number))
        || (dnd && !agent.is_starred(&info.number));
    // Recorded before the signals go out, so a client that reads
    // SilencedCalls on IncomingCall (the shell's call card) sees it.
    if let Some(t) = agent.calls.lock().unwrap().get_mut(key) {
        t.silenced = silenced;
    }
    if silenced {
        iface::silenced_calls_changed(agent).await;
    }
    // Omamobile's shell shows ringing calls itself (its call card owns
    // this name): no toast and no answer page of ours on top of it. A
    // silenced call keeps its quiet notification, which the card doesn't
    // replace.
    let card = audio::has_owner(&agent.session, CALL_CARD).await;
    iface::incoming_call(agent, &info).await;
    iface::call_state_changed(agent, info.clone()).await;

    let who = if info.name.is_empty() {
        agent.display_number(&info.number)
    } else {
        info.name.clone()
    };
    let mut n = Notification::new(
        PHONE,
        if silenced {
            "Silenced call"
        } else {
            "Incoming call"
        },
        who,
    )
    .action(DEFAULT_ACTION, "Open")
    .action("answer", "Answer")
    .action("decline", "Decline");
    n.category = "call.incoming".into();
    n.urgency = if silenced {
        Urgency::Low
    } else {
        Urgency::Critical
    };
    n.timeout = 0;
    n.public_summary = Some("Incoming call".into());
    let note = if card && !silenced {
        None
    } else {
        match agent.notifier.show(&n).await {
            Ok(id) => {
                agent
                    .notes
                    .lock()
                    .unwrap()
                    .by_id
                    .insert(id, Target::IncomingCall(key.to_string()));
                Some(id)
            }
            Err(e) => {
                tracing::warn!(error = %e, "no incoming-call notification");
                None
            }
        }
    };
    let feedback = if silenced {
        None
    } else {
        audio::ring(&agent.session).await
    };
    let (still_ringing, hushed) = {
        let mut calls = agent.calls.lock().unwrap();
        match calls.get_mut(key) {
            Some(t) => {
                t.silenced = silenced;
                t.notification = note;
                // Silenced by hand while feedbackd was still answering.
                t.feedback = feedback.filter(|_| !t.hushed);
                (t.info.is_ringing_in(), t.hushed)
            }
            None => (false, false),
        }
    };
    let mut feedback = feedback;
    if hushed {
        if let Some(id) = feedback.take() {
            audio::stop_ring(&agent.session, id).await;
        }
    }
    if !still_ringing {
        // It ended while we were setting up.
        stop_alerting(agent, feedback, note).await;
        return;
    }
    if settings.show_incoming_call_page && !silenced && !card {
        agent.cfg.launcher.launch(&["omaphone", "--incoming", key]);
    }
}

/// Stop the ringtone and leave the call ringing. Says whether a call that
/// rings aloud was there.
pub async fn silence_ring(agent: &Agent) -> bool {
    let (found, playing) = {
        let mut calls = agent.calls.lock().unwrap();
        let mut found = false;
        let mut playing = Vec::new();
        for t in calls.values_mut() {
            if t.info.is_ringing_in() && !t.silenced && !t.hushed {
                found = true;
                t.hushed = true;
                playing.extend(t.feedback.take());
            }
        }
        (found, playing)
    };
    for id in playing {
        audio::stop_ring(&agent.session, id).await;
    }
    found
}

async fn stop_alerting(agent: &Agent, feedback: Option<u32>, note: Option<u32>) {
    if let Some(f) = feedback {
        audio::stop_ring(&agent.session, f).await;
    }
    if let Some(n) = note {
        let _ = agent.notifier.close(n).await;
        agent.notes.lock().unwrap().by_id.remove(&n);
    }
}

pub(crate) async fn changed(agent: &Arc<Agent>, key: &str, state: mm::CallState, reason: u32) {
    if state == mm::CallState::Terminated {
        ended(agent, key, reason).await;
        return;
    }
    let (feedback, note, post_dial, first_active, backend) = {
        let mut calls = agent.calls.lock().unwrap();
        let Some(t) = calls.get_mut(key) else { return };
        t.info.state = state.name().into();
        let mut first_active = false;
        if state == mm::CallState::Active && t.info.answered_ms == 0 {
            t.info.answered_ms = now_ms();
            first_active = true;
        }
        if t.info.is_ringing_in() {
            (None, None, String::new(), false, t.backend.clone())
        } else {
            (
                t.feedback.take(),
                t.notification.take(),
                if first_active {
                    std::mem::take(&mut t.post_dial)
                } else {
                    String::new()
                },
                first_active,
                t.backend.clone(),
            )
        }
    };
    tracing::info!(path = key, state = state.name(), "call state");
    stop_alerting(agent, feedback, note).await;
    if first_active {
        audio::call_mode(agent, true).await;
    }
    emit_state(agent, key).await;
    if !post_dial.is_empty() {
        send_post_dial(agent, &backend, &post_dial).await;
    }
}

async fn send_post_dial(agent: &Agent, backend: &Backend, tones: &str) {
    let res = match backend {
        Backend::Modem(path) => match proxy(agent, path.as_str()).await {
            Ok(c) => c.send_dtmf(tones).await,
            Err(e) => Err(e),
        },
        Backend::Ims(uni) => match agent.ims_proxy() {
            Some(p) => p.send_dtmf(uni, tones).await,
            None => Ok(()),
        },
    };
    if let Err(e) = res {
        tracing::warn!(error = %e, "post-dial tones failed");
    }
}

/// A call ended (or its modem/imsd went away): log it once and forget it.
pub async fn ended(agent: &Arc<Agent>, key: &str, reason: u32) {
    let removed = {
        let mut calls = agent.calls.lock().unwrap();
        let t = calls.remove(key);
        if let Some(ref t) = t {
            if let Backend::Ims(ref uni) = t.backend {
                agent.ims.lock().unwrap().record_ended(uni, reason, true);
            }
        }
        t
    };
    if let Some(t) = removed {
        finish_call(agent, key, t, reason).await;
    }
}

/// An IMS call's terminal signal arrived: remove it from `calls` and
/// record it in `recent_ended` atomically under the (calls, ims) lock order.
pub(crate) async fn ended_ims(agent: &Arc<Agent>, uni: &str, reason: u32) {
    let key = ims::key(uni);
    let removed = {
        let mut calls = agent.calls.lock().unwrap();
        let t = calls.remove(&key);
        agent
            .ims
            .lock()
            .unwrap()
            .record_ended(uni, reason, t.is_some());
        t
    };
    if let Some(t) = removed {
        finish_call(agent, &key, t, reason).await;
    }
}

async fn finish_call(agent: &Arc<Agent>, key: &str, mut t: Tracked, reason: u32) {
    if t.logged {
        return;
    }
    t.logged = true;
    t.info.state = "terminated".into();
    stop_alerting(agent, t.feedback.take(), t.notification.take()).await;
    iface::call_state_changed(agent, t.info.clone()).await;

    let now = now_ms();
    let answered = t.info.answered_ms > 0;
    let incoming = t.info.is_incoming();
    let outcome = if answered {
        CallOutcome::Answered
    } else if incoming && t.blocked {
        CallOutcome::Blocked
    } else if incoming && t.declined {
        CallOutcome::Rejected
    } else if incoming {
        CallOutcome::Missed
    } else if reason == mm::call_reason::ERROR {
        CallOutcome::Failed
    } else {
        CallOutcome::Unanswered
    };
    let region = agent.region();
    let record = CallRecord {
        id: 0,
        number: number::normalize(&t.info.number, &region),
        raw_number: t.info.number.clone(),
        direction: if incoming {
            CallDirection::In
        } else {
            CallDirection::Out
        },
        outcome,
        started_at: t.info.started_ms,
        answered_at: answered.then_some(t.info.answered_ms),
        ended_at: Some(now),
        duration: if answered {
            ((now - t.info.answered_ms) / 1000).max(0)
        } else {
            0
        },
        seen: outcome != CallOutcome::Missed,
    };
    let logged = agent.log.lock().unwrap().insert(&record);
    match logged {
        Ok(_) => tracing::info!(path = key, outcome = outcome.as_str(), "call logged"),
        Err(e) => tracing::warn!(error = %e, "call not logged"),
    }
    iface::call_log_changed(agent).await;
    if outcome == CallOutcome::Missed {
        missed_notification(agent, &t.info).await;
        iface::missed_calls_changed(agent).await;
    }
    if agent.calls.lock().unwrap().is_empty() {
        audio::call_mode(agent, false).await;
        iface::reset_audio(agent).await;
    }
    if let Backend::Modem(path) = t.backend {
        if let Some(v) = agent.modem_handle().and_then(|m| m.voice) {
            let _ = v.delete_call(&path.as_ref()).await;
        }
    }
}

async fn missed_notification(agent: &Arc<Agent>, info: &CallInfo) {
    let count = agent.log.lock().unwrap().unseen_missed().unwrap_or(1);
    let who = if info.name.is_empty() {
        agent.display_number(&info.number)
    } else {
        info.name.clone()
    };
    let (summary, body) = if count <= 1 {
        ("Missed call".to_string(), who)
    } else {
        (format!("{count} missed calls"), format!("Latest: {who}"))
    };
    let mut n = Notification::new(PHONE, summary, body)
        .action(DEFAULT_ACTION, "Open")
        .action("call-back", "Call back")
        .action("message", "Message");
    n.category = "call.unanswered".into();
    n.resident = true;
    n.public_summary = Some("Missed call".into());
    let old = agent.notes.lock().unwrap().missed;
    n.replaces = old.unwrap_or(0);
    match agent.notifier.show(&n).await {
        Ok(id) => {
            let mut notes = agent.notes.lock().unwrap();
            notes.missed = Some(id);
            notes.by_id.insert(
                id,
                Target::MissedCalls {
                    number: info.number.clone(),
                },
            );
        }
        Err(e) => tracing::warn!(error = %e, "no missed-call notification"),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DialError {
    Invalid,
    Emergency,
    NoModem,
    Failed(String),
}

/// Convert a dialed string to E.164 for IMS using the phone's region,
/// leaving short codes and `*`/`#` service codes untouched.
fn ims_dial_number(main: &str, region: &str) -> String {
    if main.contains(['*', '#']) {
        return main.to_string();
    }
    number::to_e164(main, region).unwrap_or_else(|| main.to_string())
}

/// Place a call. Emergency numbers are refused: emergency calling isn't
/// supported until the telephony plan's §3.3 tests pass.
pub async fn dial(agent: &Arc<Agent>, raw: &str) -> Result<String, DialError> {
    let dial = number::sanitize_dial_string(raw);
    let (main, post) = number::dial_part(&dial);
    if main.chars().filter(|c| c.is_ascii_digit()).count() == 0 {
        return Err(DialError::Invalid);
    }
    if number::is_emergency(main, &agent.emergency_numbers()) {
        tracing::warn!(
            "an emergency number was dialed: refused (emergency calls aren't supported yet)"
        );
        return Err(DialError::Emergency);
    }
    let post: String = post
        .chars()
        .filter(|c| c.is_ascii_digit() || matches!(c, '*' | '#'))
        .collect();
    // Switch only the OMATEL_CALL_PROFILE fallback before the call exists:
    // imsd starts its player and recorder the moment the call turns active,
    // and a profile switched under them then ends them (the old card's nodes
    // go away). callaudiod keeps its normal switch-on-active timing.
    audio::call_profile_mode(agent, true).await;
    let placed = place(agent, main, post).await;
    if placed.is_err() && agent.calls.lock().unwrap().is_empty() {
        // Nothing was placed: put back the fallback profile switched to above.
        audio::call_profile_mode(agent, false).await;
    }
    placed
}

fn outgoing_ims_tracked(
    key: &str,
    uni: &str,
    number: &str,
    name: String,
    post_dial: String,
) -> Tracked {
    Tracked {
        info: CallInfo {
            id: key.to_string(),
            number: number.to_string(),
            name,
            direction: "outgoing".into(),
            state: "dialing".into(),
            started_ms: now_ms(),
            answered_ms: 0,
        },
        backend: Backend::Ims(uni.to_string()),
        declined: false,
        blocked: false,
        silenced: false,
        post_dial,
        feedback: None,
        hushed: false,
        notification: None,
        logged: false,
    }
}

async fn place(agent: &Arc<Agent>, main: &str, post: String) -> Result<String, DialError> {
    // Domain selection: IMS while imsd holds a registration, the modem
    // (circuit-switched, CSFB on LTE) otherwise, and the modem as well
    // when imsd refuses the call outright.
    if let Some(proxy) = agent.ims_for_calls() {
        let ims_number = ims_dial_number(main, &agent.region());
        // zbus waits for a reply without a limit unless the connection sets
        // a method timeout, so a hung imsd would hold Dial forever.
        let reply = tokio::time::timeout(agent.cfg.ims_dial_timeout, proxy.dial(&ims_number)).await;
        let reply = match reply {
            Ok(reply) => reply,
            Err(_) => {
                // Like a lost reply: imsd may have queued the call.
                tracing::warn!("imsd did not answer Dial in time: not falling back to the modem");
                return Err(DialError::Failed("imsd did not answer Dial in time".into()));
            }
        };
        match reply {
            Ok(uni) => {
                let key = ims::key(&uni);
                let name = agent.name_for(&ims_number);
                enum Action {
                    EmitDialing,
                    SendPostDial(String),
                    FinishEarly(Tracked, u32),
                    AlreadyDone,
                }
                // imsd allocates the uni and replies to Dial before the
                // engine adds the call to GetCalls, so absence from GetCalls
                // is normal. Reconcile atomically against ims::watch's
                // terminal signals under the (calls, ims) lock order.
                let action = {
                    let mut calls = agent.calls.lock().unwrap();
                    let mut ims_state = agent.ims.lock().unwrap();
                    if let Some(t) = calls.get_mut(&key) {
                        if !post.is_empty() && t.info.answered_ms > 0 {
                            Action::SendPostDial(post)
                        } else {
                            t.post_dial = post;
                            Action::AlreadyDone
                        }
                    } else if let Some((reason, logged)) = ims_state.ended_entry(&uni) {
                        if logged {
                            Action::AlreadyDone
                        } else {
                            ims_state.record_ended(&uni, reason, true);
                            let t =
                                outgoing_ims_tracked(&key, &uni, &ims_number, name, String::new());
                            Action::FinishEarly(t, reason)
                        }
                    } else {
                        let t = outgoing_ims_tracked(&key, &uni, &ims_number, name, post);
                        calls.insert(key.clone(), t);
                        Action::EmitDialing
                    }
                };
                match action {
                    Action::EmitDialing => {
                        tracing::info!(path = %key, "outgoing call placed over IMS");
                        emit_state(agent, &key).await;
                    }
                    Action::SendPostDial(tones) => {
                        tracing::info!(path = %key, "outgoing call placed over IMS");
                        send_post_dial(agent, &Backend::Ims(uni), &tones).await;
                    }
                    Action::FinishEarly(t, reason) => {
                        tracing::info!(path = %key, "outgoing IMS call ended before Dial returned");
                        finish_call(agent, &key, t, reason).await;
                    }
                    Action::AlreadyDone => {
                        tracing::info!(path = %key, "outgoing call placed over IMS");
                    }
                }
                return Ok(key);
            }
            Err(e) if ims_dial_uncertain(&e) => {
                tracing::warn!(
                    error = %e,
                    "imsd dial reply timed out or dropped: not falling back to the modem"
                );
                return Err(DialError::Failed(e.to_string()));
            }
            Err(e) => {
                tracing::warn!(error = %e, "imsd refused the call: placing it through the modem");
            }
        }
    }
    dial_modem(agent, main, post).await
}

/// True when a failed `imsd` `Dial` may still have placed the call (e.g. a
/// D-Bus reply timeout or dropped connection), so falling back to the modem
/// would risk placing the call twice.
fn ims_dial_uncertain(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::MethodError(name, ..) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.NoReply" | "org.freedesktop.DBus.Error.Timeout"
        ),
        _ => true,
    }
}

/// Place a call through ModemManager's Voice API.
async fn dial_modem(agent: &Arc<Agent>, main: &str, post: String) -> Result<String, DialError> {
    let voice = agent
        .modem_handle()
        .and_then(|m| m.voice)
        .ok_or(DialError::NoModem)?;
    let path = voice
        .create_call(mm::call_properties(main))
        .await
        .map_err(|e| DialError::Failed(e.to_string()))?;
    track(agent.clone(), path.clone()).await;
    let key = path.to_string();
    let send_now = {
        let mut calls = agent.calls.lock().unwrap();
        if let Some(t) = calls.get_mut(&key) {
            if !post.is_empty() && t.info.answered_ms > 0 {
                Some((t.backend.clone(), post))
            } else {
                t.post_dial = post;
                None
            }
        } else {
            None
        }
    };
    if let Some((backend, tones)) = send_now {
        send_post_dial(agent, &backend, &tones).await;
    }
    let call = proxy(agent, &key)
        .await
        .map_err(|e| DialError::Failed(e.to_string()))?;
    if let Err(e) = call.start().await {
        tracing::warn!(path = %key, error = %e, "the call could not be placed");
        ended(agent, &key, mm::call_reason::ERROR).await;
        return Err(DialError::Failed(e.to_string()));
    }
    tracing::info!(path = %key, "outgoing call placed");
    Ok(key)
}

fn backend_of(agent: &Agent, id: &str) -> Option<Backend> {
    agent
        .calls
        .lock()
        .unwrap()
        .get(id)
        .map(|t| t.backend.clone())
}

pub async fn answer(agent: &Arc<Agent>, id: &str) -> zbus::Result<bool> {
    let Some(backend) = backend_of(agent, id) else {
        return Ok(false);
    };
    // Switch only the fallback call profile before accepting, so imsd's
    // media helpers open the call sink/source directly. callaudiod keeps
    // its normal switch-on-active timing.
    audio::call_profile_mode(agent, true).await;
    let res = match backend {
        Backend::Modem(path) => match proxy(agent, path.as_str()).await {
            Ok(p) => p.accept().await,
            Err(e) => Err(e),
        },
        Backend::Ims(uni) => match agent.ims_proxy() {
            Some(p) => p.accept(&uni).await,
            None => Ok(()),
        },
    };
    if let Err(e) = res {
        let any_using_profile = agent
            .calls
            .lock()
            .unwrap()
            .values()
            .any(|t| !t.info.is_ringing_in());
        if !any_using_profile {
            audio::call_profile_mode(agent, false).await;
        }
        return Err(e);
    }
    Ok(true)
}

pub async fn decline(agent: &Arc<Agent>, id: &str) -> zbus::Result<bool> {
    let backend = match agent.calls.lock().unwrap().get_mut(id) {
        Some(t) => {
            t.declined = true;
            t.backend.clone()
        }
        None => return Ok(false),
    };
    hangup_backend(agent, &backend).await?;
    Ok(true)
}

pub async fn hangup(agent: &Arc<Agent>, id: &str) -> zbus::Result<bool> {
    let ids: Vec<String> = if id.is_empty() {
        agent.calls.lock().unwrap().keys().cloned().collect()
    } else if backend_of(agent, id).is_some() {
        vec![id.to_string()]
    } else {
        return Ok(false);
    };
    for i in ids {
        // Hanging up a ringing call declines it.
        let backend = {
            let mut calls = agent.calls.lock().unwrap();
            let Some(t) = calls.get_mut(&i) else {
                continue;
            };
            if t.info.is_ringing_in() {
                t.declined = true;
            }
            t.backend.clone()
        };
        hangup_backend(agent, &backend).await?;
    }
    Ok(true)
}

pub async fn send_dtmf(agent: &Arc<Agent>, id: &str, keys: &str) -> zbus::Result<bool> {
    let Some(backend) = backend_of(agent, id) else {
        return Ok(false);
    };
    match backend {
        Backend::Modem(path) => proxy(agent, path.as_str()).await?.send_dtmf(keys).await?,
        Backend::Ims(uni) => {
            if let Some(p) = agent.ims_proxy() {
                p.send_dtmf(&uni, keys).await?;
            }
        }
    }
    Ok(true)
}

pub fn list(agent: &Agent) -> Vec<CallInfo> {
    let mut v: Vec<CallInfo> = agent
        .calls
        .lock()
        .unwrap()
        .values()
        .map(|t| t.info.clone())
        .collect();
    v.sort_by_key(|c| c.started_ms);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ims_dial_converts_national_numbers_with_region() {
        assert_eq!(ims_dial_number("07700900123", "GB"), "+447700900123");
        assert_eq!(ims_dial_number("+447700900123", "US"), "+447700900123");
        assert_eq!(ims_dial_number("2025550100", "US"), "+12025550100");
    }

    #[test]
    fn ims_dial_leaves_short_and_service_codes_alone() {
        assert_eq!(ims_dial_number("1233", "GB"), "1233");
        assert_eq!(ims_dial_number("*100#", "GB"), "*100#");
        assert_eq!(ims_dial_number("*31#07700900123", "GB"), "*31#07700900123");
    }
}
