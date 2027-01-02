// SPDX-License-Identifier: GPL-3.0-or-later
//! `omatel-agent repair-region`: run by a person, never by the agent. It
//! prints to the terminal and logs nothing.

use std::io::IsTerminal;

use omatel_api::settings::Settings;
use omatel_contacts::number;
use omatel_store::repair::{plan_region_repair, repair_region, Rekey};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Move and merge the conversations, after copying the database.
    #[arg(long)]
    apply: bool,
    /// Take numbers along that are also valid as dialed in the US. Look at
    /// them with --show first: one that is right as it is moves as well.
    #[arg(long)]
    also_us: bool,
    /// List the conversations with their numbers (only in a terminal).
    #[arg(long)]
    show: bool,
}

pub fn run(args: &Args) -> anyhow::Result<()> {
    if args.show && !std::io::stdout().is_terminal() {
        anyhow::bail!("--show prints phone numbers: it only works in a terminal");
    }
    let db = omatel_store::data_dir().join("messages.db");
    let settings = Settings::load();
    let region = settings.region(number::default_region);
    // `region()` takes the setting only when it has two letters. Without it
    // the region is a guess, and wrong for someone who is traveling.
    let region_set = settings.region.len() == 2;
    if args.apply && !region_set {
        anyhow::bail!(
            "no region is set in {}: set your own country there first, for example \
             region = \"GR\" for Greece; nothing was changed",
            omatel_api::settings::path().display()
        );
    }
    println!("Region: {region}");
    if !region_set {
        println!(
            "No region is set in {}, so {region} is a guess. --apply needs it: set your own \
             country there, for example region = \"GR\" for Greece.",
            omatel_api::settings::path().display()
        );
    }
    if region == "US" {
        println!("Nothing to do in this region.");
        return Ok(());
    }
    if !db.exists() {
        println!("No messages stored.");
        return Ok(());
    }
    let (plan, copy) = if args.apply {
        repair_region(&db, &region, args.also_us)?
    } else {
        (plan_region_repair(&db, &region, args.also_us)?, None)
    };
    let done = copy.is_some();
    let section = |label: &str, list: &[Rekey]| {
        println!("{label}: {}", list.len());
        if args.show {
            for r in list {
                let us = if r.valid_us() {
                    " (also valid as dialed in the US)"
                } else {
                    ""
                };
                println!("  {}: {} -> {}{us}", r.raw, r.from, r.to);
            }
        }
    };
    section(if done { "Moved" } else { "To move" }, &plan.moves);
    section(if done { "Merged" } else { "To merge" }, &plan.merges);
    if args.also_us {
        println!(
            "Of these, also valid as dialed in the US: {}",
            plan.valid_us()
        );
    } else {
        section("Left alone, also valid as dialed in the US", &plan.maybe_us);
    }
    section("Left alone, not clear", &plan.unclear);
    if let Some(copy) = copy {
        println!("The messages as they were: {}", copy.display());
    } else if plan.nothing_to_do() {
        println!("Nothing to do.");
    } else {
        println!("Nothing changed. Add --apply to do it.");
    }
    Ok(())
}
