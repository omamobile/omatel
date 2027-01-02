// SPDX-License-Identifier: GPL-3.0-or-later
//! `omatel-agent repair-region` as a person runs it, on a database in a
//! temporary directory. The number is libphonenumber's Greek example.

use std::process::{Command, Output};

use omatel_store::{MessageStore, NewIncoming};

const KEYS: [&str; 2] = ["+12123456789", "+302123456789"];

fn repair(dir: &tempfile::TempDir, region: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_omatel-agent"))
        .arg("repair-region")
        .args(args)
        .env("XDG_DATA_HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("OMATEL_REGION", region)
        .env("RUST_LOG", "trace")
        // It needs no bus.
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .output()
        .unwrap()
}

#[test]
fn report_refuse_apply() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("omatel/messages.db");
    let settings = dir.path().join("omatel/settings.toml");
    for args in [&[][..], &["--apply"]] {
        let none = repair(&dir, "GR", args);
        assert_eq!(none.status.success(), args.is_empty());
        assert!(!db.exists());
    }

    let store = MessageStore::open(&db).unwrap();
    store
        .insert_incoming(&NewIncoming {
            address: KEYS[0],
            raw_number: "2123456789",
            body: "hello",
            sent_at: Some(1),
            fallback_key: "",
            received_at: None,
        })
        .unwrap();
    let find = |i: usize| store.find_conversation(KEYS[i]).unwrap().is_some();
    let mut printed = Vec::new();
    let mut run_in = |region: &str, args: &[&str]| {
        let o = repair(&dir, region, args);
        let text = String::from_utf8([o.stdout, o.stderr].concat()).unwrap();
        printed.push(text.clone());
        (o.status.success(), text)
    };

    // In the US there is nothing to do, whoever has the database open.
    let (ok, text) = run_in("US", &[]);
    assert!(ok && text.contains("Nothing to do"), "{text}");
    let mut run = |args: &[&str]| run_in("GR", args);

    // The report, next to a program that has the database open.
    let (ok, text) = run(&[]);
    assert!(ok, "{text}");
    assert!(text.contains("GR is a guess"), "{text}");
    assert!(text.contains("To move: 0\nTo merge: 0\n"), "{text}");
    assert!(
        text.contains("also valid as dialed in the US: 1\n"),
        "{text}"
    );
    let (ok, text) = run(&["--also-us"]);
    assert!(ok && text.contains("To move: 1\nTo merge: 0\n"), "{text}");
    assert!(
        text.contains("Of these, also valid as dialed in the US: 1\n"),
        "{text}"
    );
    // --apply doesn't take a guess, or a setting that isn't a country.
    for set in ["", "region = \"\"\n", "region = \"Greece\"\n"] {
        std::fs::write(&settings, set).unwrap();
        let (ok, text) = run(&["--apply", "--also-us"]);
        assert!(!ok && text.contains("no region is set"), "{text}");
    }
    std::fs::write(&settings, "region = \"GR\"\n").unwrap();
    let (ok, text) = run(&[]);
    assert!(ok && text.contains("Region: GR\nTo move: 0\n"), "{text}");
    assert!(find(0));
    // --apply is refused then, and --show without a terminal always.
    let (ok, text) = run(&["--apply"]);
    assert!(!ok && text.contains("another program"), "{text}");
    let (ok, text) = run(&["--show"]);
    assert!(!ok && text.contains("terminal"), "{text}");
    assert!(find(0));
    drop(store);

    // The number is a valid US one too: it takes the option.
    let (ok, text) = run(&["--apply"]);
    assert!(ok && text.contains("Nothing to do"), "{text}");
    let (ok, text) = run(&["--apply", "--also-us"]);
    assert!(ok && text.contains("Moved: 1\n"), "{text}");
    let store = MessageStore::open(&db).unwrap();
    assert_eq!(store.find_conversation(KEYS[0]).unwrap(), None);
    assert!(store.find_conversation(KEYS[1]).unwrap().is_some());
    for text in printed {
        assert!(!text.contains("3456789") && !text.contains("hello"));
    }
}
