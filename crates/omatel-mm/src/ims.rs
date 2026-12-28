// SPDX-License-Identifier: GPL-3.0-or-later
//! imsd's call API, `net.catcrafts.IMS1` on the system bus: a userspace
//! IMS (VoLTE) client that places and answers calls over the ims PDN
//! itself, beside ModemManager rather than through it. Written by hand from
//! imsd's introspection XML and its README's "D-Bus ABI" table, which imsd
//! declares frozen. Only the call members are declared; imsd's
//! `net.catcrafts.IMS1.Messaging` (SMS over IMS) is not used.
//!
//! Calls are named by a "uni" string (`ims-call-N`), not object paths.
//! States are strings: `dialing`, `ringing` (outgoing, the far end
//! alerting), `incoming`, `active`, `held`, `terminated`. A terminated
//! call's reason is `local-hangup`, `remote-hangup`, `refused-or-busy` or
//! `error`.

use std::collections::HashMap;

use zbus::proxy;
use zbus::zvariant::OwnedValue;

use crate::{call_reason, CallState};

pub const SERVICE: &str = "net.catcrafts.IMS1";
pub const PATH: &str = "/net/catcrafts/IMS1";

#[proxy(
    interface = "net.catcrafts.IMS1",
    default_service = "net.catcrafts.IMS1",
    default_path = "/net/catcrafts/IMS1"
)]
pub trait Ims {
    fn dial(&self, number: &str) -> zbus::Result<String>;
    fn hang_up(&self, call_uni: &str) -> zbus::Result<()>;
    fn accept(&self, call_uni: &str) -> zbus::Result<()>;
    fn send_dtmf(&self, call_uni: &str, tones: &str) -> zbus::Result<()>;
    fn get_calls(&self) -> zbus::Result<Vec<HashMap<String, OwnedValue>>>;
    fn get_status(&self) -> zbus::Result<HashMap<String, OwnedValue>>;

    #[zbus(signal)]
    fn call_added(&self, call_uni: String, info: HashMap<String, OwnedValue>) -> zbus::Result<()>;
    #[zbus(signal, name = "CallStateChanged")]
    fn ims_call_state_changed(
        &self,
        call_uni: String,
        state: String,
        reason: String,
    ) -> zbus::Result<()>;
    #[zbus(signal)]
    fn call_deleted(&self, call_uni: String) -> zbus::Result<()>;
    #[zbus(signal)]
    fn registration_changed(&self, registered: bool) -> zbus::Result<()>;
}

/// imsd's state string as ModemManager's call state, the agent's one
/// vocabulary. Unknown strings stay `Unknown` (a newer imsd's state).
pub fn call_state(s: &str) -> CallState {
    match s {
        "dialing" => CallState::Dialing,
        "ringing" => CallState::RingingOut,
        "incoming" => CallState::RingingIn,
        "active" => CallState::Active,
        "held" => CallState::Held,
        "terminated" => CallState::Terminated,
        _ => CallState::Unknown,
    }
}

/// imsd's end reason as ModemManager's MMCallStateReason.
pub fn call_reason(s: &str) -> u32 {
    match s {
        "refused-or-busy" => call_reason::REFUSED_OR_BUSY,
        "error" => call_reason::ERROR,
        "local-hangup" | "remote-hangup" => call_reason::TERMINATED,
        _ => call_reason::UNKNOWN,
    }
}

/// A call as `GetCalls` and `CallAdded` describe it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImsCall {
    pub uni: String,
    pub number: String,
    pub state: String,
    pub incoming: bool,
}

impl ImsCall {
    pub fn from_dict(uni: &str, d: &HashMap<String, OwnedValue>) -> ImsCall {
        let s = |k: &str| {
            d.get(k)
                .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
                .unwrap_or_default()
        };
        let uni = if uni.is_empty() {
            s("uni")
        } else {
            uni.to_string()
        };
        ImsCall {
            uni,
            number: s("number"),
            state: s("state"),
            incoming: s("direction") == "incoming",
        }
    }
}

/// Whether a `GetStatus` answer says imsd holds a registration.
pub fn registered(status: &HashMap<String, OwnedValue>) -> bool {
    status
        .get("registered")
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

    fn dict(pairs: &[(&str, Value<'_>)]) -> HashMap<String, OwnedValue> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.try_to_owned().unwrap()))
            .collect()
    }

    #[test]
    fn states_map_onto_modemmanagers() {
        assert_eq!(call_state("dialing"), CallState::Dialing);
        assert_eq!(call_state("ringing"), CallState::RingingOut);
        assert_eq!(call_state("incoming"), CallState::RingingIn);
        assert_eq!(call_state("active"), CallState::Active);
        assert_eq!(call_state("held"), CallState::Held);
        assert_eq!(call_state("terminated"), CallState::Terminated);
        assert_eq!(call_state("early-media"), CallState::Unknown);
    }

    #[test]
    fn reasons_map_onto_modemmanagers() {
        assert_eq!(call_reason("error"), call_reason::ERROR);
        assert_eq!(call_reason("refused-or-busy"), call_reason::REFUSED_OR_BUSY);
        assert_eq!(call_reason("remote-hangup"), call_reason::TERMINATED);
        assert_eq!(call_reason("local-hangup"), call_reason::TERMINATED);
        assert_eq!(call_reason(""), call_reason::UNKNOWN);
    }

    #[test]
    fn a_call_dict_reads() {
        let d = dict(&[
            ("uni", Value::from("ims-call-3")),
            ("number", Value::from("+12025550100")),
            ("state", Value::from("incoming")),
            ("direction", Value::from("incoming")),
            ("startedAt", Value::from(5i64)),
        ]);
        let c = ImsCall::from_dict("", &d);
        assert_eq!(c.uni, "ims-call-3");
        assert_eq!(c.number, "+12025550100");
        assert!(c.incoming);
        let out = ImsCall::from_dict(
            "ims-call-4",
            &dict(&[("direction", Value::from("outgoing"))]),
        );
        assert_eq!(out.uni, "ims-call-4");
        assert!(!out.incoming);
    }

    #[test]
    fn status_reads_registered() {
        assert!(registered(&dict(&[("registered", Value::from(true))])));
        assert!(!registered(&dict(&[("registered", Value::from(false))])));
        assert!(!registered(&dict(&[])));
    }
}
