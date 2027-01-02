// SPDX-License-Identifier: GPL-3.0-or-later
//! A stand-in for callaudiod on the bus `DBUS_SESSION_BUS_ADDRESS` names,
//! for screenshots and trying the apps by hand in a container. It answers
//! yes to everything and changes no sound: never run it on your desktop's
//! session bus.

use omatel_mock::callaudio::MockCallAudio;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let addr = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .map_err(|_| anyhow::anyhow!("set DBUS_SESSION_BUS_ADDRESS to a private bus"))?;
    let conn = zbus::connection::Builder::address(addr.as_str())?
        .build()
        .await?;
    let _audio = MockCallAudio::start(conn).await?;
    eprintln!("omatel-mock-callaudio: serving a stand-in for callaudiod");
    std::future::pending::<()>().await;
    Ok(())
}
