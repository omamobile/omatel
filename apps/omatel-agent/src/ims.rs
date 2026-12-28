// SPDX-License-Identifier: GPL-3.0-or-later
//! Follow imsd (`net.catcrafts.IMS1` on the system bus), the userspace IMS
//! (VoLTE) client, the way `watch_modems` follows ModemManager: attach
//! whenever its name has an owner, read its registration and calls, then
//! track CallAdded, CallStateChanged, CallDeleted and RegistrationChanged
//! until it goes away. Its calls become [`crate::Backend::Ims`] calls,
//! keyed `ims:<uni>`, and run through the same ringing, blocking,
//! notification and call-log code as the modem's ([`crate::calls`]).
//!
//! imsd is optional: without it (not installed, not started, or
//! `OMATEL_IMS=0`) the agent behaves exactly as before.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use mm::ims::{ImsCall, ImsProxy};
use omatel_mm as mm;

use crate::{calls, Agent, Backend};

const RECENT_ENDED_CAP: usize = 64;

/// imsd as the agent sees it.
#[derive(Default)]
pub(crate) struct ImsState {
    pub proxy: Option<ImsProxy<'static>>,
    pub registered: bool,
    /// Recently terminated IMS call unis: `(uni, reason, logged)`. Used to
    /// reconcile `place()` if imsd ends a call before `place()` starts
    /// tracking it, so the call can never be inserted as stuck at "dialing"
    /// and is logged exactly once.
    recent_ended: VecDeque<(String, u32, bool)>,
}

impl ImsState {
    pub(crate) fn record_ended(&mut self, uni: &str, reason: u32, logged: bool) {
        if let Some(entry) = self.recent_ended.iter_mut().find(|(u, _, _)| u == uni) {
            if entry.1 == mm::call_reason::UNKNOWN && reason != mm::call_reason::UNKNOWN {
                entry.1 = reason;
            }
            entry.2 |= logged;
            return;
        }
        if self.recent_ended.len() >= RECENT_ENDED_CAP {
            self.recent_ended.pop_front();
        }
        self.recent_ended
            .push_back((uni.to_string(), reason, logged));
    }

    pub(crate) fn ended_entry(&self, uni: &str) -> Option<(u32, bool)> {
        self.recent_ended
            .iter()
            .find(|(u, _, _)| u == uni)
            .map(|(_, reason, logged)| (*reason, *logged))
    }

    pub(crate) fn clear_ended(&mut self) {
        self.recent_ended.clear();
    }
}

/// The agent's call id for an imsd call.
pub(crate) fn key(uni: &str) -> String {
    format!("ims:{uni}")
}

/// Follow imsd for as long as the agent runs.
pub async fn watch(agent: Arc<Agent>) {
    loop {
        if let Err(e) = wait_for_owner(&agent).await {
            tracing::warn!(error = %e, "cannot watch imsd");
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        }
        match attach(&agent).await {
            Ok(()) => tracing::info!("imsd gone"),
            Err(e) => tracing::warn!(error = %e, "imsd watch ended"),
        }
        detach(&agent).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn wait_for_owner(agent: &Agent) -> zbus::Result<()> {
    let dbus = zbus::fdo::DBusProxy::new(&agent.system).await?;
    let mut changes = dbus.receive_name_owner_changed().await?;
    if dbus
        .name_has_owner(mm::ims::SERVICE.try_into().expect("valid name"))
        .await?
    {
        return Ok(());
    }
    while let Some(sig) = changes.next().await {
        if let Ok(a) = sig.args() {
            if a.name() == mm::ims::SERVICE && a.new_owner().is_some() {
                return Ok(());
            }
        }
    }
    Err(zbus::Error::Failure("the bus closed".into()))
}

async fn set_registered(agent: &Agent, on: bool) {
    let changed = {
        let mut s = agent.ims.lock().unwrap();
        let changed = s.registered != on;
        s.registered = on;
        changed
    };
    if changed {
        tracing::info!(registered = on, "IMS registration");
    }
}

async fn attach(agent: &Arc<Agent>) -> anyhow::Result<()> {
    let proxy = ImsProxy::builder(&agent.system)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    // Subscribe first, so nothing slips between the reads and the signals.
    let mut added = proxy.receive_call_added().await?;
    let mut states = proxy.receive_ims_call_state_changed().await?;
    let mut deleted = proxy.receive_call_deleted().await?;
    let mut registration = proxy.receive_registration_changed().await?;
    let dbus = zbus::fdo::DBusProxy::new(&agent.system).await?;
    let mut owners = dbus.receive_name_owner_changed().await?;

    agent.ims.lock().unwrap().proxy = Some(proxy.clone());
    let status = proxy.get_status().await?;
    set_registered(agent, mm::ims::registered(&status)).await;
    tracing::info!("imsd found");
    for d in proxy.get_calls().await.unwrap_or_default() {
        calls::track_ims(agent.clone(), ImsCall::from_dict("", &d)).await;
    }

    loop {
        tokio::select! {
            biased;
            Some(sig) = added.next() => {
                if let Ok(a) = sig.args() {
                    let call = ImsCall::from_dict(&a.call_uni, &a.info);
                    calls::track_ims(agent.clone(), call).await;
                }
            }
            Some(sig) = states.next() => {
                if let Ok(a) = sig.args() {
                    state_changed(agent, &proxy, &a.call_uni, &a.state, &a.reason).await;
                }
            }
            Some(sig) = deleted.next() => {
                if let Ok(a) = sig.args() {
                    // A call imsd dropped without a terminated state.
                    calls::ended_ims(agent, &a.call_uni, mm::call_reason::UNKNOWN).await;
                }
            }
            Some(sig) = registration.next() => {
                if let Ok(a) = sig.args() {
                    set_registered(agent, a.registered).await;
                }
            }
            Some(sig) = owners.next() => {
                if let Ok(a) = sig.args() {
                    if a.name() == mm::ims::SERVICE && a.new_owner().is_none() {
                        return Ok(());
                    }
                }
            }
            else => return Ok(()),
        }
    }
}

async fn state_changed(
    agent: &Arc<Agent>,
    proxy: &ImsProxy<'static>,
    uni: &str,
    state: &str,
    reason: &str,
) {
    let k = key(uni);
    let new = mm::ims::call_state(state);
    if new == mm::CallState::Unknown {
        return;
    }
    let reason = mm::ims::call_reason(reason);
    if new == mm::CallState::Terminated {
        calls::ended_ims(agent, uni, reason).await;
        return;
    }
    if !agent.calls.lock().unwrap().contains_key(&k) {
        // A state before we tracked the call (our own Dial racing its
        // signals): follow it as GetCalls describes it now.
        let found = proxy
            .get_calls()
            .await
            .unwrap_or_default()
            .iter()
            .map(|d| ImsCall::from_dict("", d))
            .find(|c| c.uni == uni);
        if let Some(c) = found {
            if calls::track_ims(agent.clone(), c).await {
                return;
            }
        }
        if !agent.calls.lock().unwrap().contains_key(&k) {
            return;
        }
    }
    calls::changed(agent, &k, new, reason).await;
}

/// imsd went away: its calls are gone with it, and new calls go through
/// the modem.
async fn detach(agent: &Arc<Agent>) {
    {
        let mut s = agent.ims.lock().unwrap();
        s.proxy = None;
        s.registered = false;
    }
    let keys: Vec<String> = agent
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, t)| matches!(t.backend, Backend::Ims(_)))
        .map(|(k, _)| k.clone())
        .collect();
    for k in keys {
        calls::ended(agent, &k, mm::call_reason::ERROR).await;
    }
    // imsd's callSeq_ starts at 0 on every process start, so a restarted
    // imsd reuses ims-call-1; forget ended unis from the previous instance.
    agent.ims.lock().unwrap().clear_ended();
}
