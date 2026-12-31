// SPDX-License-Identifier: GPL-3.0-or-later
//! A stand-in for callaudiod on a (private) session bus. It does what it
//! is asked, or with [`MockCallAudio::set_answer`] refuses, fails or never
//! answers. What clients asked for is recorded.

use std::sync::{Arc, Mutex};

use zbus::{fdo, interface, Connection};

pub const SERVICE: &str = "org.mobian_project.CallAudio";
pub const PATH: &str = "/org/mobian_project/CallAudio";

/// How the stand-in answers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Answer {
    /// Done.
    #[default]
    Yes,
    /// Refused, nothing changed.
    No,
    /// A D-Bus error: the client can't know what happened.
    Error,
    /// No answer at all.
    Never,
}

#[derive(Default)]
struct Shared {
    answer: Answer,
    mutes: Vec<bool>,
}

/// A running stand-in for callaudiod.
#[derive(Clone)]
pub struct MockCallAudio {
    conn: Connection,
    state: Arc<Mutex<Shared>>,
}

impl MockCallAudio {
    pub async fn start(conn: Connection) -> anyhow::Result<MockCallAudio> {
        let state = Arc::new(Mutex::new(Shared::default()));
        conn.object_server()
            .at(
                PATH,
                CallAudio {
                    state: state.clone(),
                },
            )
            .await?;
        conn.request_name(SERVICE).await?;
        Ok(MockCallAudio { conn, state })
    }

    /// Leave the bus, as if callaudiod had ended.
    pub async fn stop(&self) -> anyhow::Result<()> {
        self.conn.release_name(SERVICE).await?;
        Ok(())
    }

    pub fn set_answer(&self, answer: Answer) {
        self.state.lock().unwrap().answer = answer;
    }

    /// Every MuteMic request so far.
    pub fn mutes(&self) -> Vec<bool> {
        self.state.lock().unwrap().mutes.clone()
    }
}

struct CallAudio {
    state: Arc<Mutex<Shared>>,
}

impl CallAudio {
    async fn answer(&self) -> fdo::Result<bool> {
        let answer = self.state.lock().unwrap().answer;
        match answer {
            Answer::Yes => Ok(true),
            Answer::No => Ok(false),
            Answer::Error => Err(fdo::Error::Failed("no answer from the sound card".into())),
            Answer::Never => std::future::pending().await,
        }
    }
}

#[interface(name = "org.mobian_project.CallAudio")]
impl CallAudio {
    async fn select_mode(&self, _mode: u32) -> fdo::Result<bool> {
        self.answer().await
    }

    async fn enable_speaker(&self, _enable: bool) -> fdo::Result<bool> {
        self.answer().await
    }

    async fn mute_mic(&self, mute: bool) -> fdo::Result<bool> {
        self.state.lock().unwrap().mutes.push(mute);
        self.answer().await
    }
}
