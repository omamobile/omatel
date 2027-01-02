// SPDX-License-Identifier: GPL-3.0-or-later
//! A scripted imsd (`net.catcrafts.IMS1`, the userspace IMS/VoLTE client)
//! on a (private) bus, beside the mock ModemManager.
//!
//! The network side is the test's: [`MockIms::set_registered`] flips the
//! registration (and sends RegistrationChanged), [`MockIms::ring`] makes
//! an incoming call, [`MockIms::remote_answer`] and
//! [`MockIms::remote_hangup`] are the far end, and [`MockIms::stop`]
//! drops the bus name as an exiting imsd would. Outgoing calls go
//! dialing, then ringing, and with `auto_answer` active. What clients did
//! is recorded: dialed numbers, accepts, hang-ups and touch tones. The
//! member names, signatures and state strings follow imsd's frozen ABI.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zbus::fdo;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{interface, Connection};

pub const SERVICE: &str = "net.catcrafts.IMS1";
pub const PATH: &str = "/net/catcrafts/IMS1";

#[derive(Debug, Clone)]
struct Call {
    number: String,
    state: String,
    incoming: bool,
}

#[derive(Default)]
struct Shared {
    registered: bool,
    auto_answer: bool,
    fail_dial: bool,
    fail_accept: bool,
    timeout_dial: bool,
    hang_dial: bool,
    end_before_reply: bool,
    active_before_reply: bool,
    dial_add_delay: Duration,
    next: u32,
    calls: HashMap<String, Call>,
    dialed: Vec<String>,
    accepted: Vec<String>,
    hung_up: Vec<String>,
    dtmf: Vec<String>,
}

type State = Arc<Mutex<Shared>>;

#[derive(Clone)]
pub struct MockIms {
    conn: Connection,
    state: State,
}

struct ImsIface {
    state: State,
}

fn info(uni: &str, c: &Call) -> HashMap<String, OwnedValue> {
    let v = |x: Value<'_>| x.try_to_owned().expect("owned value");
    HashMap::from([
        ("uni".to_string(), v(Value::from(uni))),
        ("number".to_string(), v(Value::from(c.number.as_str()))),
        ("state".to_string(), v(Value::from(c.state.as_str()))),
        ("reason".to_string(), v(Value::from(""))),
        ("startedAt".to_string(), v(Value::from(0i64))),
        ("answeredAt".to_string(), v(Value::from(0i64))),
        (
            "direction".to_string(),
            v(Value::from(if c.incoming {
                "incoming"
            } else {
                "outgoing"
            })),
        ),
    ])
}

#[interface(name = "net.catcrafts.IMS1")]
impl ImsIface {
    async fn dial(
        &self,
        number: &str,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<String> {
        let hang = {
            let mut s = self.state.lock().unwrap();
            if s.hang_dial {
                s.dialed.push(number.to_string());
            }
            s.hang_dial
        };
        if hang {
            // imsd hangs: never answer.
            std::future::pending::<()>().await;
        }
        let (uni, auto, instant_end, instant_active, add_delay, call) = {
            let mut s = self.state.lock().unwrap();
            if s.timeout_dial {
                return Err(fdo::Error::NoReply("Did not receive a reply".into()));
            }
            if s.fail_dial {
                return Err(fdo::Error::Failed("not registered".into()));
            }
            s.next += 1;
            let uni = format!("ims-call-{}", s.next);
            s.dialed.push(number.to_string());
            let call = Call {
                number: number.to_string(),
                state: "dialing".into(),
                incoming: false,
            };
            (
                uni,
                s.auto_answer,
                s.end_before_reply,
                s.active_before_reply,
                s.dial_add_delay,
                call,
            )
        };
        if instant_end {
            // Simulate imsd ending the call before the agent's Dial reply is
            // processed: CallAdded, CallStateChanged(terminated), CallDeleted
            // all go out before Dial returns.
            self.state
                .lock()
                .unwrap()
                .calls
                .insert(uni.clone(), call.clone());
            let _ = emit_added(conn, &uni, &call).await;
            let _ = end(conn, &self.state, &uni, "error").await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            return Ok(uni);
        }
        if instant_active {
            // Simulate a call that becomes active before Dial's reply is
            // processed by the agent.
            self.state
                .lock()
                .unwrap()
                .calls
                .insert(uni.clone(), call.clone());
            let _ = emit_added(conn, &uni, &call).await;
            let _ = transition(conn, &self.state, &uni, "active", "").await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            return Ok(uni);
        }
        let (conn, state, u) = (conn.clone(), self.state.clone(), uni.clone());
        // Like real imsd, Dial allocates the uni and replies before the
        // engine adds the call to GetCalls or emits CallAdded.
        tokio::spawn(async move {
            if !add_delay.is_zero() {
                tokio::time::sleep(add_delay).await;
            }
            let already_hung_up = {
                let mut s = state.lock().unwrap();
                s.calls.insert(u.clone(), call.clone());
                s.hung_up.iter().any(|h| h == &u)
            };
            let _ = emit_added(&conn, &u, &call).await;
            if already_hung_up {
                let _ = end(&conn, &state, &u, "local-hangup").await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = transition(&conn, &state, &u, "ringing", "").await;
            if auto {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let _ = transition(&conn, &state, &u, "active", "").await;
            }
        });
        Ok(uni)
    }

    async fn hang_up(
        &self,
        call_uni: &str,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        let known = {
            let mut s = self.state.lock().unwrap();
            s.hung_up.push(call_uni.to_string());
            s.calls.contains_key(call_uni)
        };
        if known {
            let (conn, state, u) = (conn.clone(), self.state.clone(), call_uni.to_string());
            tokio::spawn(async move {
                let _ = end(&conn, &state, &u, "local-hangup").await;
            });
        }
        Ok(())
    }

    async fn accept(
        &self,
        call_uni: &str,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        let ringing = {
            let mut s = self.state.lock().unwrap();
            s.accepted.push(call_uni.to_string());
            if s.fail_accept {
                return Err(fdo::Error::Failed("accept refused".into()));
            }
            s.calls
                .get(call_uni)
                .map(|c| c.state == "incoming")
                .unwrap_or(false)
        };
        if ringing {
            let (conn, state, u) = (conn.clone(), self.state.clone(), call_uni.to_string());
            tokio::spawn(async move {
                let _ = transition(&conn, &state, &u, "active", "").await;
            });
        }
        Ok(())
    }

    fn send_dtmf(&self, call_uni: &str, tones: &str) -> fdo::Result<()> {
        let _ = call_uni;
        self.state.lock().unwrap().dtmf.push(tones.to_string());
        Ok(())
    }

    fn get_calls(&self) -> Vec<HashMap<String, OwnedValue>> {
        let s = self.state.lock().unwrap();
        s.calls.iter().map(|(u, c)| info(u, c)).collect()
    }

    fn get_status(&self) -> HashMap<String, OwnedValue> {
        let r = self.state.lock().unwrap().registered;
        HashMap::from([(
            "registered".to_string(),
            Value::from(r).try_to_owned().expect("owned value"),
        )])
    }

    #[zbus(signal)]
    async fn call_added(
        emitter: &SignalEmitter<'_>,
        call_uni: &str,
        info: HashMap<String, OwnedValue>,
    ) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn call_state_changed(
        emitter: &SignalEmitter<'_>,
        call_uni: &str,
        state: &str,
        reason: &str,
    ) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn call_deleted(emitter: &SignalEmitter<'_>, call_uni: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn registration_changed(
        emitter: &SignalEmitter<'_>,
        registered: bool,
    ) -> zbus::Result<()>;
}

async fn emitter(conn: &Connection) -> zbus::Result<SignalEmitter<'static>> {
    let iface = conn.object_server().interface::<_, ImsIface>(PATH).await?;
    Ok(iface.signal_emitter().clone())
}

async fn emit_added(conn: &Connection, uni: &str, c: &Call) -> zbus::Result<()> {
    ImsIface::call_added(&emitter(conn).await?, uni, info(uni, c)).await
}

async fn transition(
    conn: &Connection,
    state: &State,
    uni: &str,
    to: &str,
    reason: &str,
) -> zbus::Result<()> {
    {
        let mut s = state.lock().unwrap();
        match s.calls.get_mut(uni) {
            Some(c) if c.state != "terminated" => c.state = to.to_string(),
            _ => return Ok(()),
        }
    }
    ImsIface::call_state_changed(&emitter(conn).await?, uni, to, reason).await
}

async fn end(conn: &Connection, state: &State, uni: &str, reason: &str) -> zbus::Result<()> {
    transition(conn, state, uni, "terminated", reason).await?;
    state.lock().unwrap().calls.remove(uni);
    ImsIface::call_deleted(&emitter(conn).await?, uni).await
}

impl MockIms {
    /// Serve the mock on `conn` and take imsd's bus name.
    pub async fn start(conn: Connection, registered: bool) -> zbus::Result<MockIms> {
        let state: State = Arc::new(Mutex::new(Shared {
            registered,
            auto_answer: true,
            ..Shared::default()
        }));
        conn.object_server()
            .at(
                PATH,
                ImsIface {
                    state: state.clone(),
                },
            )
            .await?;
        conn.request_name(SERVICE).await?;
        Ok(MockIms { conn, state })
    }

    /// Drop the bus name, as imsd stopping does.
    pub async fn stop(&self) -> zbus::Result<()> {
        self.conn.release_name(SERVICE).await?;
        Ok(())
    }

    pub async fn set_registered(&self, on: bool) -> zbus::Result<()> {
        self.state.lock().unwrap().registered = on;
        ImsIface::registration_changed(&emitter(&self.conn).await?, on).await
    }

    pub fn set_auto_answer(&self, on: bool) {
        self.state.lock().unwrap().auto_answer = on;
    }

    /// Make Dial fail with a D-Bus error (imsd refusing the call).
    pub fn set_fail_dial(&self, on: bool) {
        self.state.lock().unwrap().fail_dial = on;
    }

    /// Make Dial time out with NoReply (imsd may have placed the call).
    pub fn set_timeout_dial(&self, on: bool) {
        self.state.lock().unwrap().timeout_dial = on;
    }

    /// Make Dial never answer (imsd hanging).
    pub fn set_hang_dial(&self, on: bool) {
        self.state.lock().unwrap().hang_dial = on;
    }

    /// Make Accept fail with a D-Bus error.
    pub fn set_fail_accept(&self, on: bool) {
        self.state.lock().unwrap().fail_accept = on;
    }

    /// Make Dial terminate and delete the call before returning its uni.
    pub fn set_end_before_reply(&self, on: bool) {
        self.state.lock().unwrap().end_before_reply = on;
    }

    /// Make Dial emit CallAdded and active before returning its uni.
    pub fn set_active_before_reply(&self, on: bool) {
        self.state.lock().unwrap().active_before_reply = on;
    }

    /// Delay adding the call to GetCalls and emitting CallAdded after Dial returns.
    pub fn set_dial_add_delay(&self, delay: Duration) {
        self.state.lock().unwrap().dial_add_delay = delay;
    }

    /// An incoming call, ringing.
    pub async fn ring(&self, number: &str) -> zbus::Result<String> {
        let (uni, c) = {
            let mut s = self.state.lock().unwrap();
            s.next += 1;
            let uni = format!("ims-call-{}", s.next);
            let c = Call {
                number: number.to_string(),
                state: "incoming".into(),
                incoming: true,
            };
            s.calls.insert(uni.clone(), c.clone());
            (uni, c)
        };
        emit_added(&self.conn, &uni, &c).await?;
        Ok(uni)
    }

    pub async fn remote_answer(&self, uni: &str) -> zbus::Result<()> {
        transition(&self.conn, &self.state, uni, "active", "").await
    }

    /// The far end hangs up (or, before answering, refuses).
    pub async fn remote_hangup(&self, uni: &str) -> zbus::Result<()> {
        let active = self
            .state
            .lock()
            .unwrap()
            .calls
            .get(uni)
            .map(|c| c.state == "active")
            .unwrap_or(false);
        let reason = if active {
            "remote-hangup"
        } else {
            "refused-or-busy"
        };
        end(&self.conn, &self.state, uni, reason).await
    }

    /// A call that fails on the network side (SIP error, setup deadline).
    pub async fn fail(&self, uni: &str) -> zbus::Result<()> {
        end(&self.conn, &self.state, uni, "error").await
    }

    pub fn state_of(&self, uni: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .calls
            .get(uni)
            .map(|c| c.state.clone())
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.keys().cloned().collect()
    }

    pub fn dialed(&self) -> Vec<String> {
        self.state.lock().unwrap().dialed.clone()
    }

    pub fn accepted(&self) -> Vec<String> {
        self.state.lock().unwrap().accepted.clone()
    }

    pub fn hung_up(&self) -> Vec<String> {
        self.state.lock().unwrap().hung_up.clone()
    }

    pub fn dtmf(&self) -> Vec<String> {
        self.state.lock().unwrap().dtmf.clone()
    }
}
