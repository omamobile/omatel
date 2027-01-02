// SPDX-License-Identifier: GPL-3.0-or-later
//! The agent with imsd (`net.catcrafts.IMS1`) beside ModemManager: the
//! scripted imsd and the scripted ModemManager share a private "system"
//! bus, the recording notification server sits on a private "session"
//! bus, and the agent is driven through `org.omamobile.Phone1` exactly as
//! Phone and the shell use it. Every number is a fictional 555-01xx one.
//!
//! What is pinned: calls go over IMS while imsd is registered and through
//! the modem when it isn't, when it refuses a call, or when it isn't
//! running; incoming IMS calls ring, can be answered, declined and hung up
//! and are logged like modem calls; blocked IMS callers are refused; imsd
//! going away ends its calls and leaves the modem's alone; and emergency
//! numbers still never reach either backend.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use omatel_agent::{Config, Launcher, LockProbe};
use omatel_api::Phone1Proxy;
use omatel_mock::bus::PrivateBus;
use omatel_mock::ims::MockIms;
use omatel_mock::mm::MockModem;
use omatel_mock::notifications::MockNotifications;
use omatel_store::{BlockList, CallLog, CallOutcome};

const FRIEND: &str = "+12025550100";
const OTHER: &str = "+12025550101";
const STRANGER: &str = "+12025550150";

struct Rig {
    system: PrivateBus,
    _session: PrivateBus,
    dir: tempfile::TempDir,
    modem: MockModem,
    ims: MockIms,
    notes: MockNotifications,
    phone: Phone1Proxy<'static>,
    launches: Arc<Mutex<Vec<Vec<String>>>>,
}

impl Rig {
    fn log(&self) -> CallLog {
        CallLog::open(&self.dir.path().join("data/calls.db")).unwrap()
    }

    fn launched(&self) -> Vec<Vec<String>> {
        self.launches.lock().unwrap().clone()
    }
}

async fn rig(registered: bool) -> Rig {
    let system = PrivateBus::start().unwrap();
    let session = PrivateBus::start().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut book = omatel_contacts::AddressBook::open(dir.path().join("contacts"), "US");
    let mut c = omatel_contacts::Contact::new("Alex Example");
    c.phones.push(omatel_contacts::Phone {
        number: "(202) 555-0100".into(),
        kind: omatel_contacts::PhoneKind::Mobile,
        label: String::new(),
    });
    book.save(&c).unwrap();

    let modem = MockModem::start(system.connect().await.unwrap())
        .await
        .unwrap();
    let ims = MockIms::start(system.connect().await.unwrap(), registered)
        .await
        .unwrap();
    let notes = MockNotifications::start(session.connect().await.unwrap(), true)
        .await
        .unwrap();
    let launches = Arc::new(Mutex::new(Vec::new()));
    let cfg = Config {
        data_dir: dir.path().join("data"),
        contacts_dir: dir.path().join("contacts"),
        settings_path: dir.path().join("config/settings.toml"),
        launcher: Launcher::Record(launches.clone()),
        lock_probe: LockProbe::Fixed(false),
        dnd_path: dir.path().join("omarchy/notifications.json"),
        mms_units: Vec::new(),
        mms_timeout: Duration::from_secs(2),
        ims_dial_timeout: Duration::from_millis(300),
        ims: true,
        call_profile: None,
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
        system,
        _session: session,
        dir,
        modem,
        ims,
        notes,
        phone,
        launches,
    };
    eventually(|| async { r.phone.modem_state().await.ok().as_deref() == Some("ready") }).await;
    // Let the agent attach to imsd and read its registration.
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

async fn next<S: futures_util::Stream + Unpin>(s: &mut S) -> S::Item {
    tokio::time::timeout(Duration::from_secs(5), s.next())
        .await
        .expect("timed out")
        .expect("stream ended")
}

#[tokio::test]
async fn outgoing_goes_over_ims_while_registered() {
    let r = rig(true).await;
    let mut states = r.phone.receive_call_state_changed().await.unwrap();
    let id = r.phone.dial("+1 (202) 555-0101,12#").await.unwrap();
    assert!(
        id.starts_with("ims:"),
        "the call's id names its backend: {id}"
    );
    assert_eq!(r.ims.dialed(), vec![OTHER]);
    assert!(r.modem.calls().is_empty(), "nothing reached the modem");
    let mut seen = Vec::new();
    while seen.last().map(String::as_str) != Some("active") {
        seen.push(next(&mut states).await.args().unwrap().call.state);
    }
    assert!(seen.contains(&"ringing-out".to_string()), "{seen:?}");
    // Post-dial tones go to imsd once the call is active.
    eventually(|| async { r.ims.dtmf() == vec!["12#"] }).await;
    r.phone.hangup(&id).await.unwrap();
    let uni = id.trim_start_matches("ims:").to_string();
    eventually(|| async { r.ims.hung_up().contains(&uni) }).await;
    eventually(|| async { r.log().recent(10).unwrap().len() == 1 }).await;
    let c = &r.log().recent(1).unwrap()[0];
    assert_eq!(c.outcome, CallOutcome::Answered);
    assert_eq!(c.number, OTHER);
    assert!(r.phone.list_calls().await.unwrap().is_empty());
    assert!(
        r.modem.deleted_calls().is_empty(),
        "no modem call to delete"
    );
}

#[tokio::test]
async fn outgoing_falls_back_to_the_modem() {
    // imsd runs but isn't registered: circuit-switched through the modem.
    let r = rig(false).await;
    let id = r.phone.dial("2025550101").await.unwrap();
    assert!(
        id.starts_with("/org/freedesktop/ModemManager1/Call/"),
        "{id}"
    );
    assert!(r.ims.dialed().is_empty());
    r.phone.hangup(&id).await.unwrap();
    eventually(|| async { r.log().recent(10).unwrap().len() == 1 }).await;

    // Registered: over IMS. Then the registration drops: the modem again.
    r.ims.set_registered(true).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let id = r.phone.dial("2025550101").await.unwrap();
    assert!(id.starts_with("ims:"), "{id}");
    r.phone.hangup(&id).await.unwrap();
    eventually(|| async { r.log().recent(10).unwrap().len() == 2 }).await;
    r.ims.set_registered(false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let id = r.phone.dial("2025550101").await.unwrap();
    assert!(id.starts_with("/org/freedesktop/"), "{id}");
    r.phone.hangup(&id).await.unwrap();
    eventually(|| async { r.log().recent(10).unwrap().len() == 3 }).await;

    // imsd refuses the call outright: placed through the modem instead.
    r.ims.set_registered(true).await.unwrap();
    r.ims.set_fail_dial(true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let id = r.phone.dial("2025550101").await.unwrap();
    assert!(id.starts_with("/org/freedesktop/"), "{id}");
    r.phone.hangup(&id).await.unwrap();
    eventually(|| async { r.log().recent(10).unwrap().len() == 4 }).await;
    assert_eq!(
        r.ims.dialed().len(),
        1,
        "only the registered dial reached imsd"
    );

    // imsd stops: the modem.
    r.ims.set_fail_dial(false);
    r.ims.stop().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let id = r.phone.dial("2025550101").await.unwrap();
    assert!(id.starts_with("/org/freedesktop/"), "{id}");
}

#[tokio::test]
async fn ims_call_that_fails_is_logged_failed() {
    let r = rig(true).await;
    r.ims.set_auto_answer(false);
    let id = r.phone.dial("2025550101").await.unwrap();
    let uni = id.trim_start_matches("ims:").to_string();
    eventually(|| async { r.ims.state_of(&uni).as_deref() == Some("ringing") }).await;
    r.ims.fail(&uni).await.unwrap();
    eventually(|| async { r.log().recent(10).unwrap().len() == 1 }).await;
    assert_eq!(r.log().recent(1).unwrap()[0].outcome, CallOutcome::Failed);
    // No silent redial over the modem.
    assert!(r.modem.calls().is_empty());

    // Busy: refused by the far end.
    let id = r.phone.dial("2025550102").await.unwrap();
    let uni = id.trim_start_matches("ims:").to_string();
    eventually(|| async { r.ims.state_of(&uni).as_deref() == Some("ringing") }).await;
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.log().recent(10).unwrap().len() == 2 }).await;
    assert_eq!(
        r.log().recent(1).unwrap()[0].outcome,
        CallOutcome::Unanswered
    );
}

#[tokio::test]
async fn incoming_ims_call_rings_and_is_answered() {
    let r = rig(true).await;
    let mut incoming = r.phone.receive_incoming_call().await.unwrap();
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    let a = next(&mut incoming).await;
    let a = a.args().unwrap();
    assert_eq!(a.id, id);
    assert_eq!(a.number, FRIEND);
    assert_eq!(a.name, "Alex Example");
    eventually(|| async { r.notes.open().iter().any(|n| n.summary == "Incoming call") }).await;
    eventually(|| async {
        r.launched()
            .contains(&vec!["omaphone".into(), "--incoming".into(), id.clone()])
    })
    .await;
    let calls = r.phone.list_calls().await.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].state, "ringing-in");

    r.phone.answer(&id).await.unwrap();
    assert_eq!(r.ims.accepted(), vec![uni.clone()]);
    eventually(|| async {
        r.phone
            .list_calls()
            .await
            .unwrap()
            .first()
            .map(|c| c.state.clone())
            == Some("active".into())
    })
    .await;
    // Answering withdraws the incoming-call notification.
    eventually(|| async { !r.notes.open().iter().any(|n| n.summary == "Incoming call") }).await;

    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.log().recent(10).unwrap().len() == 1 }).await;
    let c = &r.log().recent(1).unwrap()[0];
    assert_eq!(c.outcome, CallOutcome::Answered);
    assert_eq!(c.number, FRIEND);
    assert!(r.modem.accepted().is_empty() && r.modem.hung_up().is_empty());
}

#[tokio::test]
async fn incoming_ims_call_declined_missed_and_blocked() {
    let r = rig(true).await;
    // Declined: imsd is told to hang up (it answers 486), logged rejected.
    let uni = r.ims.ring(FRIEND).await.unwrap();
    let id = format!("ims:{uni}");
    eventually(|| async { r.phone.list_calls().await.unwrap().len() == 1 }).await;
    r.phone.decline(&id).await.unwrap();
    eventually(|| async { r.ims.hung_up().contains(&uni) }).await;
    eventually(|| async { r.log().recent(10).unwrap().len() == 1 }).await;
    assert_eq!(r.log().recent(1).unwrap()[0].outcome, CallOutcome::Rejected);

    // Hung up while ringing (the in-call screen's red button) declines too.
    let uni = r.ims.ring(FRIEND).await.unwrap();
    eventually(|| async { r.phone.list_calls().await.unwrap().len() == 1 }).await;
    r.phone.hangup(&format!("ims:{uni}")).await.unwrap();
    eventually(|| async { r.log().recent(10).unwrap().len() == 2 }).await;
    assert_eq!(r.log().recent(1).unwrap()[0].outcome, CallOutcome::Rejected);

    // The caller gives up: missed, with a missed-call notification.
    let uni = r.ims.ring(FRIEND).await.unwrap();
    eventually(|| async { r.phone.list_calls().await.unwrap().len() == 1 }).await;
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.log().recent(10).unwrap().len() == 3 }).await;
    assert_eq!(r.log().recent(1).unwrap()[0].outcome, CallOutcome::Missed);
    eventually(|| async { r.notes.open().iter().any(|n| n.summary == "Missed call") }).await;

    // Blocked: refused at once, logged, never announced.
    BlockList::open(&r.dir.path().join("data/blocked.db"))
        .unwrap()
        .add("202-555-0150", "US")
        .unwrap();
    let mut incoming = r.phone.receive_incoming_call().await.unwrap();
    let blocked = r.ims.ring(STRANGER).await.unwrap();
    eventually(|| async { r.ims.hung_up().contains(&blocked) }).await;
    eventually(|| async { r.log().recent(10).unwrap().len() == 4 }).await;
    assert_eq!(r.log().recent(1).unwrap()[0].outcome, CallOutcome::Blocked);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), incoming.next())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn imsd_going_away_ends_only_its_calls() {
    let r = rig(true).await;
    r.ims.set_auto_answer(false);
    r.modem.set_auto_answer(false);
    // One call on each backend.
    let ims_id = r.phone.dial("2025550101").await.unwrap();
    assert!(ims_id.starts_with("ims:"));
    let modem_call = r.modem.ring(FRIEND).await.unwrap();
    eventually(|| async { r.phone.list_calls().await.unwrap().len() == 2 }).await;

    r.ims.stop().await.unwrap();
    eventually(|| async { r.phone.list_calls().await.unwrap().len() == 1 }).await;
    let left = r.phone.list_calls().await.unwrap();
    assert_eq!(left[0].id, modem_call.as_str(), "the modem's call goes on");
    eventually(|| async { r.log().recent(10).unwrap().len() == 1 }).await;
    assert_eq!(r.log().recent(1).unwrap()[0].outcome, CallOutcome::Failed);
}

#[tokio::test]
async fn emergency_numbers_reach_neither_backend() {
    let r = rig(true).await;
    for n in ["112", "911"] {
        assert!(r.phone.dial(n).await.is_err());
    }
    assert!(r.ims.dialed().is_empty());
    assert!(r.modem.calls().is_empty());
}

#[tokio::test]
async fn ims_dial_timeout_does_not_double_dial_modem() {
    let r = rig(true).await;
    r.ims.set_timeout_dial(true);
    let err = r.phone.dial("2025550101").await;
    assert!(err.is_err(), "timed-out IMS dial should fail: {err:?}");
    assert!(
        r.modem.calls().is_empty(),
        "a D-Bus timeout on imsd Dial must not place a second call through the modem"
    );
}

#[tokio::test]
async fn ims_dial_hang_gives_up_without_dialing_the_modem() {
    let r = rig(true).await;
    r.ims.set_auto_answer(false);
    r.ims.set_hang_dial(true);

    // imsd never answers Dial: the agent gives up after its time limit
    // (300 ms in this rig) instead of waiting forever.
    let asked = std::time::Instant::now();
    let answer = tokio::time::timeout(Duration::from_secs(5), r.phone.dial("2025550101")).await;
    let err = answer
        .expect("Dial gives up on a hung imsd")
        .expect_err("a hung imsd Dial fails");
    assert!(
        err.to_string().contains("imsd did not answer Dial in time"),
        "{err}"
    );
    assert!(asked.elapsed() >= Duration::from_millis(300));
    assert_eq!(r.ims.dialed(), vec![OTHER], "imsd got the Dial");
    assert!(
        r.modem.calls().is_empty(),
        "a hung imsd Dial must not place a second call through the modem"
    );
    assert!(r.phone.list_calls().await.unwrap().is_empty());

    // The agent still answers, and the next call goes over IMS as usual.
    r.ims.set_hang_dial(false);
    let id = tokio::time::timeout(Duration::from_secs(5), r.phone.dial(FRIEND))
        .await
        .expect("the agent answers after a hung Dial")
        .unwrap();
    assert!(id.starts_with("ims:"), "{id}");
    assert_eq!(r.ims.dialed(), vec![OTHER, FRIEND]);
    assert!(r.modem.calls().is_empty());
    r.phone.hangup(&id).await.unwrap();
    eventually(|| async { r.phone.list_calls().await.unwrap().is_empty() }).await;
}

#[tokio::test]
async fn uk_national_number_converts_to_e164_and_short_codes_stay_untouched() {
    let rig = rig(true).await;
    // Switch the phone's region to GB (UK).
    std::fs::create_dir_all(rig.dir.path().join("config")).unwrap();
    std::fs::write(
        rig.dir.path().join("config/settings.toml"),
        "region = \"GB\"\n",
    )
    .unwrap();
    rig.ims.set_auto_answer(false);

    // UK national number (Ofcom drama range 07700 900xxx) becomes +44...
    let id1 = rig.phone.dial("07700 900123").await.unwrap();
    assert!(id1.starts_with("ims:"));
    rig.phone.hangup(&id1).await.unwrap();
    eventually(|| async { rig.phone.list_calls().await.unwrap().is_empty() }).await;

    // Short code stays untouched.
    let id2 = rig.phone.dial("1233").await.unwrap();
    rig.phone.hangup(&id2).await.unwrap();
    eventually(|| async { rig.phone.list_calls().await.unwrap().is_empty() }).await;

    // Service code with * / # stays untouched.
    let id3 = rig.phone.dial("*100#").await.unwrap();
    rig.phone.hangup(&id3).await.unwrap();
    eventually(|| async { rig.phone.list_calls().await.unwrap().is_empty() }).await;

    // Already-international number stays untouched.
    let id4 = rig.phone.dial("+1 202 555 0199").await.unwrap();
    rig.phone.hangup(&id4).await.unwrap();
    eventually(|| async { rig.phone.list_calls().await.unwrap().is_empty() }).await;

    assert_eq!(
        rig.ims.dialed(),
        vec!["+447700900123", "1233", "*100#", "+12025550199"]
    );
}

#[tokio::test]
async fn instant_end_before_dial_reply_does_not_stick_at_dialing() {
    let rig = rig(true).await;
    rig.ims.set_end_before_reply(true);

    let id = rig.phone.dial(FRIEND).await.unwrap();
    assert!(id.starts_with("ims:"));

    // The call already terminated before Dial returned: it must NOT be stuck
    // at "dialing" in ListCalls, and it must be logged exactly once as Failed.
    assert!(
        rig.phone.list_calls().await.unwrap().is_empty(),
        "call that ended before Dial returned must not remain stuck in ListCalls"
    );
    eventually(|| async { !rig.log().recent(10).unwrap().is_empty() }).await;
    // Give any stray duplicate a moment to surface.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let rows = rig.log().recent(10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, CallOutcome::Failed);
    assert!(rig.phone.list_calls().await.unwrap().is_empty());
}

#[tokio::test]
async fn call_added_after_dial_returns_is_tracked_and_works() {
    let r = rig(true).await;
    // Like real imsd, Dial replies before the engine adds the call to
    // GetCalls or emits CallAdded.
    r.ims.set_dial_add_delay(Duration::from_millis(80));

    let id = r.phone.dial(FRIEND).await.unwrap();
    assert!(id.starts_with("ims:"));
    let uni = id.trim_start_matches("ims:").to_string();

    // Immediately after Dial returns, the call is not yet in imsd's GetCalls,
    // but the agent tracks it as dialing instead of treating it as failed.
    let listed = r.phone.list_calls().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);
    assert_eq!(listed[0].state, "dialing");

    // Once CallAdded arrives, the call progresses to active and logs cleanly.
    eventually(|| async {
        r.phone
            .list_calls()
            .await
            .unwrap()
            .iter()
            .any(|c| c.id == id && c.state == "active")
    })
    .await;
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.phone.list_calls().await.unwrap().is_empty() }).await;
    eventually(|| async { !r.log().recent(10).unwrap().is_empty() }).await;
    let rows = r.log().recent(10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, CallOutcome::Answered);
}

#[tokio::test]
async fn imsd_restart_reusing_uni_works() {
    let r = rig(true).await;
    // First imsd instance assigns ims-call-1 and ends it.
    let id1 = r.phone.dial(FRIEND).await.unwrap();
    assert_eq!(id1, "ims:ims-call-1");
    eventually(|| async {
        r.phone
            .list_calls()
            .await
            .unwrap()
            .iter()
            .any(|c| c.id == id1 && c.state == "active")
    })
    .await;
    r.ims.remote_hangup("ims-call-1").await.unwrap();
    eventually(|| async { r.phone.list_calls().await.unwrap().is_empty() }).await;

    // Stop imsd and start a fresh instance whose callSeq_ starts at 0 again.
    r.ims.stop().await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let ims2 = MockIms::start(r.system.connect().await.unwrap(), true)
        .await
        .unwrap();
    // The restarted imsd reuses ims-call-1; the agent must track it (either
    // via GetCalls on re-attach or CallAdded) rather than dropping it as an
    // old ended uni.
    let uni = ims2.ring(OTHER).await.unwrap();
    assert_eq!(uni, "ims-call-1");
    eventually(|| async {
        r.phone
            .list_calls()
            .await
            .unwrap()
            .iter()
            .any(|c| c.id == "ims:ims-call-1" && c.state == "ringing-in")
    })
    .await;
    r.phone.answer("ims:ims-call-1").await.unwrap();
    eventually(|| async {
        r.phone
            .list_calls()
            .await
            .unwrap()
            .iter()
            .any(|c| c.id == "ims:ims-call-1" && c.state == "active")
    })
    .await;
    ims2.remote_hangup("ims-call-1").await.unwrap();
    eventually(|| async { r.phone.list_calls().await.unwrap().is_empty() }).await;
    eventually(|| async { r.log().recent(10).unwrap().len() == 2 }).await;
}

#[tokio::test]
async fn post_dial_tones_sent_when_call_already_active() {
    let r = rig(true).await;
    r.ims.set_active_before_reply(true);

    let id = r.phone.dial("+12025550100,123#").await.unwrap();
    assert!(id.starts_with("ims:"));
    eventually(|| async { r.ims.dtmf() == vec!["123#".to_string()] }).await;

    let uni = id.trim_start_matches("ims:").to_string();
    r.ims.remote_hangup(&uni).await.unwrap();
    eventually(|| async { r.phone.list_calls().await.unwrap().is_empty() }).await;
}
