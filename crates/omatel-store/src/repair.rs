// SPDX-License-Identifier: GPL-3.0-or-later
//! `omatel-agent repair-region`: put conversations whose number was read
//! as a US one, on a phone that isn't in the US, under the right key.
//!
//! Before the region came from the time zone, a number without a country
//! code was read as a US one: in Greece, a text from 2123456789 went into
//! the conversation +12123456789. A new text from the same person now goes
//! into +302123456789, a second conversation. This moves the old one, or
//! merges it into the new one.
//!
//! Only conversations where the stored data is clear are touched: one
//! person, a number as the network gave it, without a country code, whose
//! key is the US reading of it. The schema keeps one number as given per
//! conversation, from whoever started it, so a conversation the owner
//! started doesn't say how the other side's texts came in: it stays. So
//! does one that would go to a key another misread conversation has now:
//! the two would end up as one person. Once that other one has moved, the
//! next run can move it.
//!
//! A number that is also valid read the US way may be right as it is, on a
//! phone that was used with a US SIM: those move only when asked to.
//!
//! What follows a conversation:
//! - `conversations`: `address`; in a merge also title, pin, mute,
//!   archive, draft and times (see [`merge`]);
//! - `participants.number` (`raw_number` stays: sending uses it);
//! - `messages.conversation_id` and `messages.dedupe_key`; read flags and
//!   `mm_path` are on the message and go with it;
//! - `parts` and the search index hang on message IDs, which don't change;
//!   no message is deleted, so nothing goes on the lists of deleted MMS
//!   and files.
//!
//! A group's key holds several numbers and is left alone.
//!
//! The agent keeps its notifications by conversation ID in memory, and
//! Messages keeps the open thread: [`repair_region`] refuses to run while
//! any program has the database open.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use omatel_contacts::number;
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};

use crate::{messages, now_ms, Error, Result};

/// The agent creates a conversation and stores the text that started it
/// one after the other. An older conversation was there before the text.
const STARTED_BY_TEXT_MS: i64 = 2000;

/// A conversation under the US reading of a number that the region reads
/// differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rekey {
    pub conversation: i64,
    /// The number as it was given.
    pub raw: String,
    pub from: String,
    pub to: String,
}

impl Rekey {
    /// The number is valid read the US way too (one in the US or Canada, or
    /// one abroad after 011). On a phone that was used with a SIM from
    /// there it may be right as it is; nothing stored says.
    pub fn valid_us(&self) -> bool {
        number::to_valid_e164(&self.raw, "US").is_some()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegionPlan {
    /// Get the right key.
    pub moves: Vec<Rekey>,
    /// Join the conversation that already has the right key.
    pub merges: Vec<Rekey>,
    /// Left alone: the stored data doesn't show who the number is, or the
    /// right key is the one another misread conversation has now.
    pub unclear: Vec<Rekey>,
    /// Left alone because they are valid US numbers too, unless asked to
    /// take those along.
    pub maybe_us: Vec<Rekey>,
}

impl RegionPlan {
    pub fn nothing_to_do(&self) -> bool {
        self.moves.is_empty() && self.merges.is_empty()
    }

    /// How many of those to move or merge could be US numbers after all.
    pub fn valid_us(&self) -> usize {
        let all = self.moves.iter().chain(&self.merges);
        all.filter(|r| r.valid_us()).count()
    }
}

/// What [`repair_region`] would do. Changes nothing, and may run next to
/// the agent and the apps. `also_us`: numbers that are valid in the US too.
pub fn plan_region_repair(db: &Path, region: &str, also_us: bool) -> Result<RegionPlan> {
    let conn = open_existing(db)?;
    conn.pragma_update(None, "query_only", "ON")?;
    check_schema(&conn)?;
    plan(&conn, region, also_us)
}

/// Move and merge, in one transaction, after copying the database to a new
/// file next to it. Returns what was done and the copy (None when there was
/// nothing to do). Fails, changing nothing, when another program has the
/// database open; none can open it until this is done.
pub fn repair_region(
    db: &Path,
    region: &str,
    also_us: bool,
) -> Result<(RegionPlan, Option<PathBuf>)> {
    let mut conn = open_alone(db)?;
    check_schema(&conn)?;
    let plan = plan(&conn, region, also_us)?;
    if plan.nothing_to_do() {
        return Ok((plan, None));
    }
    let copy = db.with_file_name(format!("messages-before-repair-{}.db", now_ms()));
    back_up(&conn, &copy)?;
    match apply(&mut conn, &plan) {
        Ok(()) => Ok((plan, Some(copy))),
        Err(e) => Err(Error::Format(format!(
            "{e}; no conversation was changed (the copy {} can be deleted)",
            copy.display()
        ))),
    }
}

/// Open a database that must exist: a report must not create one.
fn open_existing(db: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db, flags)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

/// Open the database for this process alone. In WAL mode every open
/// connection, idle ones too, holds a shared lock on the file, so an
/// exclusive one is refused while the agent or an app has it open, and
/// keeps them out (they wait up to their busy timeout) until it is closed.
fn open_alone(db: &Path) -> Result<Connection> {
    let conn = open_existing(db)?;
    conn.busy_timeout(Duration::from_secs(1))?;
    let lock = || -> rusqlite::Result<()> {
        conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch("BEGIN EXCLUSIVE; COMMIT;")
    };
    match lock() {
        Ok(()) => Ok(conn),
        Err(e)
            if matches!(
                e.sqlite_error_code(),
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
            ) =>
        {
            Err(Error::Format(
                "another program has the messages open: close Messages, stop omatel-agent \
                 and try again; nothing was changed"
                    .into(),
            ))
        }
        Err(e) => Err(e.into()),
    }
}

/// The repair never migrates: it knows one schema.
fn check_schema(conn: &Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version as usize != messages::MIGRATIONS.len() {
        return Err(Error::Format(format!(
            "database schema {version}, but this program repairs schema {} (an older one is \
             updated when omatel-agent starts); nothing was changed",
            messages::MIGRATIONS.len()
        )));
    }
    Ok(())
}

/// Copy the database into a new file only its owner can read, on disk when
/// this returns. Fails when the file exists.
fn back_up(conn: &Connection, to: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)?;
    let copy = || -> Result<()> {
        // VACUUM INTO takes an existing file only when it is empty.
        conn.execute("VACUUM INTO ?1", [to.to_string_lossy()])?;
        file.sync_all()?;
        if let Some(dir) = to.parent() {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    };
    copy().inspect_err(|_| {
        let _ = std::fs::remove_file(to);
    })
}

fn digits(raw: &str) -> String {
    raw.chars().filter(char::is_ascii_digit).collect()
}

fn has_country_code(raw: &str) -> bool {
    raw.contains(['+', '＋']) || digits(raw).starts_with("00")
}

fn plan(conn: &Connection, region: &str, also_us: bool) -> Result<RegionPlan> {
    // `texted`: the first message is a received SMS (only those have a
    // dedupe key), stored as the conversation was created. A conversation
    // that a received MMS started is left alone.
    let mut st = conn.prepare(
        "SELECT c.id, c.address, p.raw_number,
                coalesce((SELECT m.dedupe_key IS NOT NULL
                              AND m.at - c.created_at BETWEEN 0 AND ?1
                          FROM messages m WHERE m.conversation_id = c.id
                          ORDER BY m.id LIMIT 1), 0) AS texted
         FROM conversations c JOIN participants p ON p.conversation_id = c.id
         ORDER BY c.id",
    )?;
    let rows = st.query_map([STARTED_BY_TEXT_MS], |r| {
        Ok((
            Rekey {
                conversation: r.get(0)?,
                from: r.get(1)?,
                raw: r.get(2)?,
                to: String::new(),
            },
            r.get::<_, bool>(3)?,
        ))
    })?;
    let mut misread = Vec::new();
    for row in rows {
        let (mut r, texted) = row?;
        // A group's address is several numbers: never the US reading of one.
        if has_country_code(&r.raw)
            || number::to_e164(&r.raw, "US").as_deref() != Some(r.from.as_str())
        {
            continue;
        }
        match number::to_valid_e164(&r.raw, region) {
            // In the US (and Canada) the two are always the same.
            Some(to) if to != r.from => r.to = to,
            _ => continue,
        }
        misread.push((r, texted));
    }

    let taken: HashSet<String> = misread.iter().map(|(r, _)| r.from.clone()).collect();
    let mut plan = RegionPlan::default();
    for (r, texted) in misread {
        // US networks also give 1 and ten digits, without the plus: that
        // can be a whole US number or a national one here.
        let whole_us_number = r.from.strip_prefix('+') == Some(digits(&r.raw).as_str());
        // Whoever has the right key now is someone else, read wrongly too.
        if !texted || whole_us_number || taken.contains(&r.to) {
            plan.unclear.push(r);
        } else if !also_us && r.valid_us() {
            plan.maybe_us.push(r);
        } else if find(conn, &r.to)?.is_some() || plan.moves.iter().any(|m| m.to == r.to) {
            plan.merges.push(r);
        } else {
            plan.moves.push(r);
        }
    }
    Ok(plan)
}

fn find(conn: &Connection, address: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT id FROM conversations WHERE address = ?1",
        [address],
        |r| r.get(0),
    )
    .optional()
}

fn apply(conn: &mut Connection, plan: &RegionPlan) -> Result<()> {
    let tx = conn.transaction()?;
    for r in &plan.moves {
        move_dedupe_keys(&tx, r)?;
        tx.execute(
            "UPDATE conversations SET address = ?2 WHERE id = ?1",
            params![r.conversation, r.to],
        )?;
        tx.execute(
            "UPDATE participants SET number = ?2 WHERE conversation_id = ?1",
            params![r.conversation, r.to],
        )?;
    }
    for r in &plan.merges {
        let into = find(&tx, &r.to)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        move_dedupe_keys(&tx, r)?;
        merge(&tx, r.conversation, into)?;
    }
    tx.commit()?;
    Ok(())
}

/// The key starts with the conversation's address. A text stored under
/// both keys (the modem handed it over again after the update) stays
/// twice, as no message is ever deleted here: the other copy has the key.
fn move_dedupe_keys(conn: &Connection, r: &Rekey) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE messages AS m SET dedupe_key = (
             SELECT k.new FROM (SELECT ?3 || substr(m.dedupe_key, length(?2) + 1) AS new) k
             WHERE NOT EXISTS (SELECT 1 FROM messages o WHERE o.dedupe_key = k.new))
         WHERE conversation_id = ?1 AND substr(dedupe_key, 1, length(?2) + 1) = ?2 || '|'",
        params![r.conversation, r.from, r.to],
    )?;
    Ok(())
}

/// Join `old` into `into`, keeping what the owner set: pinned or muted if
/// either was, archived only if both were, and both drafts. With two titles
/// the one of `into` stays.
fn merge(conn: &Connection, old: i64, into: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE messages SET conversation_id = ?2 WHERE conversation_id = ?1",
        [old, into],
    )?;
    conn.execute(
        "UPDATE conversations AS c SET
             title = CASE WHEN c.title = '' THEN o.title ELSE c.title END,
             pinned = max(c.pinned, o.pinned),
             muted = max(c.muted, o.muted),
             archived = min(c.archived, o.archived),
             draft = CASE WHEN trim(o.draft) = '' OR o.draft = c.draft THEN c.draft
                          WHEN trim(c.draft) = '' THEN o.draft
                          ELSE c.draft || char(10) || o.draft END,
             draft_at = nullif(max(coalesce(c.draft_at, 0), coalesce(o.draft_at, 0)), 0),
             last_at = max(c.last_at, o.last_at),
             created_at = min(c.created_at, o.created_at)
         FROM conversations o WHERE c.id = ?2 AND o.id = ?1",
        [old, into],
    )?;
    // Its participant goes with it (ON DELETE CASCADE).
    conn.execute("DELETE FROM conversations WHERE id = ?1", [old])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Direction, MessageState, MessageStore, NewIncoming, NewMms, NewPart};

    // libphonenumber's example numbers for Greece, as the network gives
    // them there, with the key the US reading gave and the right one.
    const FIXED: [&str; 3] = ["2123456789", "+12123456789", "+302123456789"];
    const MOBILE: [&str; 3] = ["6912345678", "+16912345678", "+306912345678"];

    struct Db {
        dir: tempfile::TempDir,
    }

    impl Db {
        fn new() -> Db {
            let db = Db {
                dir: tempfile::tempdir().unwrap(),
            };
            db.store();
            db
        }
        fn path(&self) -> PathBuf {
            self.dir.path().join("messages.db")
        }
        fn store(&self) -> MessageStore {
            MessageStore::open(&self.path()).unwrap()
        }
        fn sql(&self, sql: &str) {
            Connection::open(self.path())
                .unwrap()
                .execute_batch(sql)
                .unwrap();
        }
        fn text(&self, key: &str, raw: &str, body: &str, sent_at: i64) -> i64 {
            let m = text(key, raw, body, sent_at);
            self.store().insert_incoming(&m).unwrap().unwrap().0
        }
        /// With the numbers that are valid in the US too: the two above are
        /// a mobile that isn't and a landline that is.
        fn plan(&self, region: &str) -> [usize; 3] {
            counts(&plan_region_repair(&self.path(), region, true).unwrap())
        }
        fn repair(&self) -> [usize; 3] {
            counts(&repair_region(&self.path(), "GR", true).unwrap().0)
        }
        fn copies(&self) -> Vec<PathBuf> {
            std::fs::read_dir(self.dir.path())
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.to_str().unwrap().contains("before-repair"))
                .collect()
        }
        fn dump(&self) -> String {
            dump(&self.path())
        }
    }

    fn counts(p: &RegionPlan) -> [usize; 3] {
        [p.moves.len(), p.merges.len(), p.unclear.len()]
    }

    fn text<'a>(key: &'a str, raw: &'a str, body: &'a str, sent_at: i64) -> NewIncoming<'a> {
        NewIncoming {
            address: key,
            raw_number: raw,
            body,
            sent_at: Some(sent_at),
            fallback_key: "",
            received_at: None,
        }
    }

    /// Every row of every table.
    fn dump(path: &Path) -> String {
        let c = Connection::open(path).unwrap();
        let mut out = String::new();
        for t in [
            "conversations",
            "participants",
            "messages",
            "parts",
            "mms_forgotten",
            "files_forgotten",
        ] {
            let mut st = c.prepare(&format!("SELECT * FROM {t} ORDER BY 1")).unwrap();
            let n = st.column_count();
            let mut rows = st.query([]).unwrap();
            while let Some(r) = rows.next().unwrap() {
                let row: Vec<rusqlite::types::Value> = (0..n).map(|i| r.get(i).unwrap()).collect();
                out += &format!("{t} {row:?}\n");
            }
        }
        out
    }

    #[test]
    fn moves_a_conversation_with_everything_in_it() {
        let db = Db::new();
        let c = db.text(FIXED[1], FIXED[0], "about dinner", 1);
        let s = db.store();
        s.insert_outgoing(c, "yes").unwrap();
        s.set_pinned(c, true).unwrap();
        s.set_muted(c, true).unwrap();
        s.set_draft(c, "and then").unwrap();
        let before = s.conversation(c).unwrap().unwrap();
        drop(s);
        assert_eq!(db.plan("GR"), [1, 0, 0]);
        assert_eq!(db.repair(), [1, 0, 0]);

        let s = db.store();
        assert_eq!(s.find_conversation(FIXED[1]).unwrap(), None);
        let after = s.conversation(c).unwrap().unwrap();
        let expected = crate::Conversation {
            address: FIXED[2].into(),
            ..before
        };
        assert_eq!(after, expected);
        assert_eq!(after.unread, 1);
        assert_eq!(s.search("dinner", 9).unwrap()[0].address, FIXED[2]);
        let n: String = Connection::open(db.path())
            .unwrap()
            .query_row("SELECT number FROM participants", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, FIXED[2]);
        // The modem hands the text over again: still known.
        let again = text(FIXED[2], FIXED[0], "about dinner", 1);
        assert_eq!(s.insert_incoming(&again).unwrap(), None);
    }

    #[test]
    fn merges_into_the_conversation_with_the_right_key() {
        let db = Db::new();
        let old = db.text(MOBILE[1], MOBILE[0], "first words", 1);
        let new = db.text(MOBILE[2], MOBILE[0], "second words", 2);
        let s = db.store();
        s.mark_read(new).unwrap();
        s.set_pinned(old, true).unwrap();
        s.set_muted(old, true).unwrap();
        s.set_archived(old, true).unwrap();
        s.set_draft(old, "old draft").unwrap();
        s.set_draft(new, "new draft").unwrap();
        drop(s);
        db.sql(&format!(
            "UPDATE conversations SET title = 'Example', last_at = 9000000000000,
                 draft_at = 9000000000001, created_at = 5 WHERE id = {old};
             UPDATE messages SET at = 6 WHERE conversation_id = {old}"
        ));
        assert_eq!(db.plan("GR"), [0, 1, 0]);
        assert_eq!(db.repair(), [0, 1, 0]);

        let s = db.store();
        assert_eq!(s.conversation(old).unwrap(), None);
        let c = s.conversation(new).unwrap().unwrap();
        assert_eq!(c.address, MOBILE[2]);
        assert_eq!((c.pinned, c.muted, c.archived), (true, true, false));
        assert_eq!((c.title.as_str(), c.last_at), ("Example", 9000000000000));
        assert_eq!(c.draft, "new draft\nold draft");
        assert_eq!((c.unread, c.numbers.len()), (1, 1));
        let bodies: Vec<_> = s.messages(new, 9, None).unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(s.search("first", 9).unwrap()[0].conversation_id, new);
        for (body, at) in [("first words", 1), ("second words", 2)] {
            let again = text(MOBILE[2], MOBILE[0], body, at);
            assert_eq!(s.insert_incoming(&again).unwrap(), None);
        }
        let times: (i64, i64) = Connection::open(db.path())
            .unwrap()
            .query_row("SELECT created_at, draft_at FROM conversations", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(times, (5, 9000000000001));
        assert!(!db.dump().contains(MOBILE[1]));
    }

    #[test]
    fn merging_keeps_a_lone_draft_and_both_archived() {
        let db = Db::new();
        let old = db.text(MOBILE[1], MOBILE[0], "a", 1);
        let new = db.text(MOBILE[2], MOBILE[0], "b", 2);
        let s = db.store();
        s.set_draft(old, "only here").unwrap();
        s.set_archived(old, true).unwrap();
        s.set_archived(new, true).unwrap();
        drop(s);
        db.repair();
        let c = db.store().conversation(new).unwrap().unwrap();
        assert_eq!((c.draft.as_str(), c.archived), ("only here", true));
    }

    #[test]
    fn a_text_stored_under_both_keys_is_not_lost() {
        let db = Db::new();
        db.text(MOBILE[1], MOBILE[0], "same", 1);
        let new = db.text(MOBILE[2], MOBILE[0], "same", 1);
        assert_eq!(db.repair(), [0, 1, 0]);
        let s = db.store();
        assert_eq!(s.messages(new, 9, None).unwrap().len(), 2);
        let again = text(MOBILE[2], MOBILE[0], "same", 1);
        assert_eq!(s.insert_incoming(&again).unwrap(), None);
    }

    #[test]
    fn two_us_keys_of_one_person_end_in_one_conversation() {
        // The number with and without the country code's digits.
        let db = Db::new();
        for raw in [FIXED[0], "302123456789"] {
            let key = number::normalize(raw, "US");
            db.text(&key, raw, raw, 1);
        }
        assert_eq!(db.repair(), [1, 1, 0]);
        let s = db.store();
        let list = s.conversations(false).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].address, FIXED[2]);
        assert_eq!(s.messages(list[0].id, 9, None).unwrap().len(), 2);
    }

    #[test]
    fn the_us_reading_can_be_another_country() {
        // 011 is the US international prefix: a Leeds number (from the
        // range kept for drama) was read as a Spanish one.
        let db = Db::new();
        let key = number::normalize("01134960123", "US");
        assert_eq!(key, "+34960123");
        db.text(&key, "01134960123", "a", 1);
        let (p, _) = repair_region(&db.path(), "GB", true).unwrap();
        assert_eq!(counts(&p), [1, 0, 0]);
        assert_eq!(p.moves[0].to, "+441134960123");
    }

    #[test]
    fn leaves_what_is_not_a_misread_national_number() {
        let db = Db::new();
        // A real US number, with its country code.
        db.text("+12025550100", "+12025550100", "a", 1);
        // The same digits as a Greek number, but given as a US one.
        db.text(FIXED[1], "+1 212 345 6789", "b", 2);
        // An international prefix, read as US digits.
        let raw = "00302123456789";
        db.text(&number::normalize(raw, "US"), raw, "c", 3);
        // Not a valid number in Greece.
        db.text("+12025550101", "2025550101", "d", 4);
        // A short code, a sender's name, the right key already.
        db.text("54321", "54321", "e", 5);
        db.text("EXAMPLE", "EXAMPLE", "f", 6);
        db.text(MOBILE[2], MOBILE[0], "g", 7);
        // A key that isn't the US reading of the number.
        db.text("+12025550102", MOBILE[0], "h", 8);
        // A group.
        db.store()
            .conversation_for("+12025550103,+16912345678", &["2025550103", MOBILE[0]])
            .unwrap();
        let before = db.dump();
        assert_eq!(db.plan("GR"), [0, 0, 0]);
        assert_eq!(db.repair(), [0, 0, 0]);
        assert_eq!(db.dump(), before);
        assert!(db.copies().is_empty());
    }

    #[test]
    fn leaves_a_us_number_given_with_its_1_but_no_plus() {
        // Valid in the US, and as a national number in Austria.
        let db = Db::new();
        let raw = "12025550100";
        assert_eq!(number::normalize(raw, "US"), "+12025550100");
        db.text("+12025550100", raw, "a", 1);
        let before = db.dump();
        let p = plan_region_repair(&db.path(), "AT", true).unwrap();
        assert_eq!(counts(&p), [0, 0, 1]);
        assert_eq!(p.unclear[0].to, "+4312025550100");
        let (p, copy) = repair_region(&db.path(), "AT", true).unwrap();
        assert_eq!((counts(&p), copy), ([0, 0, 1], None));
        assert_eq!(db.dump(), before);
    }

    #[test]
    fn counts_the_numbers_that_are_valid_in_the_us_too() {
        let db = Db::new();
        db.text(FIXED[1], FIXED[0], "a", 1);
        db.text(MOBILE[1], MOBILE[0], "b", 2);
        let p = plan_region_repair(&db.path(), "GR", true).unwrap();
        assert_eq!((counts(&p), p.valid_us()), ([2, 0, 0], 1));
        // One to merge counts as well.
        db.text(FIXED[2], FIXED[0], "c", 3);
        let p = plan_region_repair(&db.path(), "GR", true).unwrap();
        assert_eq!((counts(&p), p.valid_us()), ([1, 1, 0], 1));
        assert!(p.merges[0].valid_us() && !p.moves[0].valid_us());
    }

    /// A phone in Italy. Rome's number reads as a US one. Turin's starts
    /// with 011, the US international prefix, so it reads as Rome's.
    const ROME: [&str; 3] = ["0612345", "+10612345", "+390612345"];
    const TURIN: [&str; 3] = ["011390612345", "+390612345", "+39011390612345"];

    fn texts_of(db: &Db, key: &str) -> Vec<String> {
        let s = db.store();
        let Some(c) = s.find_conversation(key).unwrap() else {
            return Vec::new();
        };
        let list = s.messages(c, 9, None).unwrap();
        let mut bodies: Vec<_> = list.into_iter().map(|m| m.body).collect();
        bodies.sort();
        bodies
    }

    #[test]
    fn never_moves_into_a_conversation_that_is_misread_too() {
        for raw in [ROME, TURIN] {
            assert_eq!(number::normalize(raw[0], "US"), raw[1]);
            assert_eq!(number::normalize(raw[0], "IT"), raw[2]);
        }
        let all = [
            (ROME[1], ROME[0], "rome"),
            (TURIN[1], TURIN[0], "turin old"),
            (TURIN[2], TURIN[0], "turin new"),
        ];
        // In every order, and without the conversation under Turin's right
        // key: then Turin's moves instead of merging.
        let orders: [&[usize]; 8] = [
            &[0, 1, 2],
            &[0, 2, 1],
            &[1, 0, 2],
            &[1, 2, 0],
            &[2, 0, 1],
            &[2, 1, 0],
            &[0, 1],
            &[1, 0],
        ];
        for order in orders {
            let db = Db::new();
            for (at, i) in order.iter().enumerate() {
                let (key, raw, body) = all[*i];
                db.text(key, raw, body, at as i64 + 1);
            }
            let run = || repair_region(&db.path(), "IT", true).unwrap().0;
            let turin: &[&str] = match order.len() {
                3 => &["turin new", "turin old"],
                _ => &["turin old"],
            };
            let first = run();
            assert_eq!(first.unclear.len(), 1, "{order:?}");
            assert_eq!(first.unclear[0].raw, ROME[0]);
            assert_eq!(texts_of(&db, ROME[1]), ["rome"], "{order:?}");
            assert_eq!(texts_of(&db, TURIN[2]), turin, "{order:?}");
            assert!(texts_of(&db, ROME[2]).is_empty());
            // Rome's key is free now.
            assert_eq!(counts(&run()), [1, 0, 0], "{order:?}");
            assert_eq!(texts_of(&db, ROME[2]), ["rome"], "{order:?}");
            assert_eq!(texts_of(&db, TURIN[2]), turin, "{order:?}");
            assert!(run().nothing_to_do());
        }
    }

    #[test]
    fn a_misread_conversation_that_stays_keeps_others_out() {
        // Turin's stays because the owner started it, or because its number
        // is also valid read the US way. Rome's must not join it.
        for started_by_owner in [true, false] {
            let db = Db::new();
            db.text(ROME[1], ROME[0], "rome", 1);
            if started_by_owner {
                let s = db.store();
                let c = s.conversation_for(TURIN[1], &[TURIN[0]]).unwrap();
                s.insert_outgoing(c, "turin").unwrap();
            } else {
                db.text(TURIN[1], TURIN[0], "turin", 2);
            }
            let before = db.dump();
            let (p, copy) = repair_region(&db.path(), "IT", started_by_owner).unwrap();
            assert_eq!((p.nothing_to_do(), copy), (true, None));
            assert_eq!(p.unclear[0].raw, ROME[0]);
            assert_eq!(db.dump(), before);
        }
    }

    #[test]
    fn leaves_numbers_that_are_valid_in_the_us_too_unless_asked() {
        let db = Db::new();
        db.text(FIXED[1], FIXED[0], "a", 1);
        db.text(MOBILE[1], MOBILE[0], "b", 2);
        // One to merge is left as well.
        db.text(FIXED[2], FIXED[0], "c", 3);
        let p = plan_region_repair(&db.path(), "GR", false).unwrap();
        assert_eq!((counts(&p), p.valid_us()), ([1, 0, 0], 0));
        assert_eq!(p.maybe_us.len(), 1);
        assert_eq!(p.maybe_us[0].raw, FIXED[0]);
        assert_eq!(repair_region(&db.path(), "GR", false).unwrap().0, p);
        assert_eq!(texts_of(&db, FIXED[1]), ["a"]);
        assert_eq!(texts_of(&db, MOBILE[2]), ["b"]);
        assert_eq!(texts_of(&db, FIXED[2]), ["c"]);

        let (p, _) = repair_region(&db.path(), "GR", true).unwrap();
        assert_eq!((counts(&p), p.maybe_us.len()), ([0, 1, 0], 0));
        assert_eq!(texts_of(&db, FIXED[2]), ["a", "c"]);
    }

    #[test]
    fn zero_zero_is_a_country_code() {
        assert!(has_country_code("00302123456789"));
        assert!(has_country_code(" 00 30 212 345 6789"));
        assert!(has_country_code("(+30) 2123456789"));
        assert!(!has_country_code("07700900123"));
    }

    #[test]
    fn leaves_conversations_the_owner_started() {
        let sent_first = Db::new();
        let s = sent_first.store();
        let c = s.conversation_for(FIXED[1], &[FIXED[0]]).unwrap();
        s.insert_outgoing(c, "hello").unwrap();
        s.insert_incoming(&text(FIXED[1], FIXED[0], "hi", 1))
            .unwrap();
        drop(s);

        // Opened, nothing sent; a text came a minute later.
        let opened = Db::new();
        opened.text(FIXED[1], FIXED[0], "hi", 1);
        opened.sql("UPDATE conversations SET created_at = created_at - 60000");

        // Only a draft.
        let draft = Db::new();
        let s = draft.store();
        let c = s.conversation_for(FIXED[1], &[FIXED[0]]).unwrap();
        s.set_draft(c, "hm").unwrap();
        drop(s);

        // From an export: that has no word on how a number came.
        let imported = Db::new();
        imported.text(FIXED[1], FIXED[0], "hi", 1);
        imported.sql("UPDATE messages SET dedupe_key = NULL");

        for db in [sent_first, opened, draft, imported] {
            let before = db.dump();
            assert_eq!(db.plan("GR"), [0, 0, 1]);
            assert_eq!(db.repair(), [0, 0, 1]);
            assert_eq!(db.dump(), before);
        }
    }

    #[test]
    fn nothing_in_the_us() {
        let db = Db::new();
        db.text(FIXED[1], FIXED[0], "a", 1);
        assert_eq!(db.plan("US"), [0, 0, 0]);
        let (p, copy) = repair_region(&db.path(), "US", true).unwrap();
        assert_eq!((counts(&p), copy), ([0, 0, 0], None));
    }

    #[test]
    fn the_report_changes_nothing_and_runs_next_to_the_agent() {
        let db = Db::new();
        db.text(FIXED[1], FIXED[0], "a", 1);
        let before = db.dump();
        let _agent = db.store();
        assert_eq!(db.plan("GR"), [1, 0, 0]);
        assert_eq!(db.dump(), before);
        assert!(db.copies().is_empty());
        let none = db.dir.path().join("none.db");
        assert!(plan_region_repair(&none, "GR", true).is_err());
        assert!(!none.exists());
    }

    #[test]
    fn a_second_run_changes_nothing() {
        let db = Db::new();
        db.text(FIXED[1], FIXED[0], "a", 1);
        db.text(MOBILE[1], MOBILE[0], "b", 2);
        db.text(MOBILE[2], MOBILE[0], "c", 3);
        assert_eq!(db.repair(), [1, 1, 0]);
        let once = db.dump();
        assert_eq!(db.repair(), [0, 0, 0]);
        assert_eq!(db.dump(), once);
        assert_eq!(db.copies().len(), 1);
    }

    #[test]
    fn a_failure_in_the_middle_changes_nothing() {
        let db = Db::new();
        db.text(FIXED[1], FIXED[0], "moved before the failure", 1);
        db.text(MOBILE[1], MOBILE[0], "b", 2);
        db.text(MOBILE[2], MOBILE[0], "c", 3);
        db.sql(
            "CREATE TRIGGER broken BEFORE DELETE ON conversations
             BEGIN SELECT RAISE(ABORT, 'broken'); END;",
        );
        let before = db.dump();
        let e = repair_region(&db.path(), "GR", true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("broken"), "{e}");
        assert_eq!(db.dump(), before);
    }

    #[test]
    fn copies_the_database_first() {
        use std::os::unix::fs::PermissionsExt;
        let db = Db::new();
        db.text(FIXED[1], FIXED[0], "find me", 1);
        let before = db.dump();
        let (_, copy) = repair_region(&db.path(), "GR", true).unwrap();
        let copy = copy.unwrap();
        assert_eq!(copy.parent(), Some(db.dir.path()));
        assert_eq!(dump(&copy), before);
        assert_ne!(db.dump(), before);
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // It is a database the apps can use.
        let s = MessageStore::open(&copy).unwrap();
        assert_eq!(s.search("find", 9).unwrap()[0].address, FIXED[1]);
    }

    #[test]
    fn never_overwrites_a_copy() {
        let db = Db::new();
        for old in ["", "an older copy"] {
            let to = db.dir.path().join("copy.db");
            std::fs::write(&to, old).unwrap();
            let conn = open_existing(&db.path()).unwrap();
            assert!(back_up(&conn, &to).is_err());
            assert_eq!(std::fs::read_to_string(&to).unwrap(), old);
        }
    }

    #[test]
    fn refuses_while_the_database_is_open_and_keeps_others_out() {
        let db = Db::new();
        db.text(FIXED[1], FIXED[0], "a", 1);
        let before = db.dump();
        let agent = db.store();
        let e = repair_region(&db.path(), "GR", true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("another program"), "{e}");
        assert_eq!(db.dump(), before);
        assert!(db.copies().is_empty());
        drop(agent);

        // The other way around: the lock stays between statements, and an
        // agent that starts now waits for it.
        let alone = open_alone(&db.path()).unwrap();
        let other = Connection::open(db.path()).unwrap();
        other.busy_timeout(Duration::ZERO).unwrap();
        let read = |c: &Connection| {
            c.query_row("SELECT count(*) FROM messages", [], |r| r.get::<_, i64>(0))
        };
        assert!(read(&other).is_err());
        let path = db.path();
        let start = std::time::Instant::now();
        let agent = std::thread::spawn(move || {
            MessageStore::open(&path).map(|s| (s.unread_total().unwrap(), start.elapsed()))
        });
        std::thread::sleep(Duration::from_millis(300));
        drop(alone);
        let (unread, waited) = agent.join().unwrap().unwrap();
        assert_eq!(unread, 1);
        assert!(waited >= Duration::from_millis(300));
        assert_eq!(read(&other).unwrap(), 1);
    }

    #[test]
    fn refuses_another_schema() {
        let db = Db::new();
        db.text(FIXED[1], FIXED[0], "a", 1);
        let latest = messages::MIGRATIONS.len();
        for version in [latest - 1, latest + 1] {
            db.sql(&format!("PRAGMA user_version = {version}"));
            let before = db.dump();
            assert!(plan_region_repair(&db.path(), "GR", true).is_err());
            assert!(repair_region(&db.path(), "GR", true).is_err());
            assert_eq!(db.dump(), before);
        }
    }

    #[test]
    fn a_picture_message_goes_along() {
        let db = Db::new();
        let [raw, us, gr] = FIXED;
        let old = db.text(us, raw, "before", 1_000);
        let new = db.text(gr, raw, "after", 2_000);
        assert_ne!(old, new);
        let store = db.store();
        let mms = NewMms {
            conversation: old,
            direction: Direction::In,
            sender: "",
            body: "",
            at: 1_500,
            sent_at: Some(1_500),
            state: MessageState::Received,
            mms_path: "/org/ofono/mms/modemmanager/1",
        };
        let part = NewPart {
            mime: "image/jpeg".into(),
            file: "parts/1/a.jpg".into(),
            size: 3,
        };
        let id = store.insert_mms(&mms, &[part]).unwrap().unwrap();
        drop(store);
        assert_eq!(db.repair(), [0, 1, 0]);
        let store = db.store();
        let m = store.by_mms_path(mms.mms_path).unwrap().unwrap();
        assert_eq!((m.id, m.conversation_id), (id, new));
        assert_eq!(store.parts(id).unwrap().len(), 1);
        drop(store);
        let forgotten: i64 = Connection::open(db.path())
            .unwrap()
            .query_row(
                "SELECT (SELECT count(*) FROM mms_forgotten) + (SELECT count(*) FROM files_forgotten)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(forgotten, 0);
    }
}
