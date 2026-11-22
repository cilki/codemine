//! Best-effort token accounting. opencode doesn't reliably print token counts
//! in its run output, but it persists each message (with a `tokens` object)
//! in a table of `opencode*.db` under its data directory: `message` in older
//! releases, `session_message` as of 2.3. A turn's cost is the token objects
//! recorded since the turn started by the sessions opened in its clone: the
//! `session` table records the directory each session runs in, and the
//! subagent sessions a turn spawns inherit it. The time window alone isn't
//! enough, because the database is shared by every opencode under the same
//! `$HOME` — a person driving opencode by hand on the runner's host, or
//! another turn running beside this one. Anything unexpected degrades to None
//! rather than failing the turn.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::status::TokenUsage;

/// How far past the turn's start the backwards walk keeps reading before it
/// accepts that every remaining row is older still. The walk relies on rows
/// being inserted in order — a row's rowid is assigned when the message is
/// first recorded, so rowids and `time_created` ascend together — and this
/// is the slack in that: a wall clock stepping backwards mid-turn (an NTP
/// correction, say) is the one thing that can put an older stamp on a later
/// row, and anything larger than this would have moved the turn's own
/// `since` too.
const CLOCK_SLACK: Duration = Duration::from_secs(5 * 60);

/// The tables opencode has kept its messages in, newest layout first, each
/// with the column that says what kind of message a row is. The older one
/// has no such column: the record says so itself, as its `role`.
const TABLES: [(&str, &str); 2] = [("session_message", "type"), ("message", "NULL")];

/// opencode's data dir: `$XDG_DATA_HOME/opencode`, else
/// `$HOME/.local/share/opencode`.
fn opencode_data_dir() -> PathBuf {
    crate::config::xdg_dir("XDG_DATA_HOME", ".local/share").join("opencode")
}

/// One table of one database: where a turn's messages are read from.
#[derive(Clone, PartialEq, Debug)]
struct Source {
    path: PathBuf,
    table: &'static str,
    /// The SQL for the row's kind: see [`TABLES`].
    kind: &'static str,
}

/// One turn's token accounting, resampled while the turn runs.
///
/// The sum is carried across samples rather than rebuilt from the window
/// each time, so a sample costs the messages the agent wrote in the last few
/// seconds, where re-summing the window cost the whole turn so far: six
/// hours in, several hundred messages, among them the session-summary
/// records that carry their diffs with them at a few hundred kilobytes of
/// patch text each.
///
/// Only a row that can no longer change is counted for good, though, and a
/// model's answer is not such a row while it is being written: opencode
/// inserts it when the step starts, with no counts or zeroes, and fills them
/// in when the step completes. Carrying the sum past every row as it was
/// first read counted each answer that outlasted a sample at whatever it
/// said mid-flight — nothing — and never looked at it again: a turn whose
/// every step took longer than the sampling interval was recorded as costing
/// no tokens at all, and the rest at a fraction of what they spent. So the
/// answers still being written are kept apart and read again each sample
/// until they complete.
pub struct Sampler {
    /// The turn's start, in the `time_created` column's own units
    /// (milliseconds since the epoch); messages recorded before it are not
    /// its cost.
    since_ms: i64,
    /// The sum over the rows behind the cursor that are final. None until
    /// one of them has carried a `tokens` object.
    settled: Option<TokenUsage>,
    /// The answers behind the cursor that were still being written when
    /// last read, by rowid, with what each said then.
    unsettled: BTreeMap<i64, Option<TokenUsage>>,
    /// Where the turn's messages are being read from, and the rowid every
    /// row up to which has been read at least once. None until a source
    /// holding this turn's messages is found — see [`read`](Self::read).
    cursor: Option<(Source, i64)>,
    /// Which sessions the turn's messages may come from.
    sessions: Sessions,
}

impl Sampler {
    /// A sampler for the turn started at `since` in the clone at `dir`.
    pub fn new(since: SystemTime, dir: &Path) -> Sampler {
        Sampler {
            since_ms: since
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_millis() as i64),
            settled: None,
            unsettled: BTreeMap::new(),
            cursor: None,
            sessions: Sessions::new(dir),
        }
    }

    /// The turn's cost as of now, or None while nothing has been recorded
    /// for it. Cheap enough to call on a timer: once a source has been
    /// found, each call reads only the rows appended since the last one and
    /// the few answers that were still being written then.
    pub fn sample(&mut self) -> Option<TokenUsage> {
        self.read(&opencode_data_dir())
    }

    /// A sample out of the databases under `data`, which is opencode's data
    /// directory — the tests pass one of their own.
    fn read(&mut self, data: &Path) -> Option<TokenUsage> {
        match self.cursor.clone() {
            // The file opencode was writing can go away under a turn — a
            // channel switch, a reinstall. What was counted is kept, and the
            // next sample goes looking again rather than reporting nothing
            // from here on.
            Some((source, from)) => match open(&source.path) {
                Some(db) => self.advance(&db, &source, from),
                None => self.cursor = None,
            },
            // Settle on the first source with any of this turn's messages
            // in it: which file opencode writes depends on its release
            // channel, and a stale one from another channel can sort ahead
            // of the live one. The directory is listed only while the
            // sampler is still looking — once it has settled on a source,
            // re-reading the directory every few seconds answers a question
            // it has stopped asking.
            None => {
                for source in sources(data) {
                    if self.open_window(&source) {
                        break;
                    }
                }
            }
        }
        self.sum()
    }

    /// What the turn has cost by every row read so far: the final ones, plus
    /// whatever the answers still being written said when last read. None
    /// until one of them has carried a `tokens` object, which is how a turn
    /// opencode hasn't recorded anything for yet is told from one that has
    /// genuinely cost nothing.
    fn sum(&self) -> Option<TokenUsage> {
        let mut sum = self.settled.clone();
        for tokens in self.unsettled.values().flatten() {
            sum.get_or_insert_default().add(tokens);
        }
        sum
    }

    /// Find where the turn's messages start in `source` and read them from
    /// there. False when it holds nothing of this turn's — another session's
    /// messages in the window don't make it the turn's — or isn't a table
    /// this database has, which leaves the sampler looking.
    fn open_window(&mut self, source: &Source) -> bool {
        let Some(db) = open(&source.path) else {
            return false;
        };
        let stop_ms = self.since_ms - CLOCK_SLACK.as_millis() as i64;
        // Descending rowid is a reverse walk of the table's own b-tree, not
        // a sort: rowid *is* the key, so nothing is materialized and the
        // walk can be abandoned as soon as it reads past the window. Only
        // the stamps and sessions are read on the way back; the records are
        // read once, forwards, by `advance`. A join against `session` is
        // deliberately not used: the planner could drive it from `session`
        // and give up the rowid order this walk depends on.
        let walk = format!(
            "SELECT rowid, time_created, session_id FROM {} ORDER BY rowid DESC",
            source.table
        );
        let (mut found, mut before) = (false, 0);
        {
            let Ok(mut query) = db.prepare(&walk) else {
                return false;
            };
            let Ok(mut rows) = query.query([]) else {
                return false;
            };
            while let Ok(Some(row)) = rows.next() {
                let (Ok(rowid), Ok(created)) = (row.get::<_, i64>(0), row.get::<_, i64>(1)) else {
                    continue;
                };
                // Far enough back that everything behind it is older still.
                if created < stop_ms {
                    before = rowid;
                    break;
                }
                if !found && created >= self.since_ms {
                    let session = row.get_ref(2).ok().and_then(|id| id.as_str().ok());
                    found = session.is_some_and(|id| self.sessions.ours(&db, id));
                }
            }
        }
        if !found {
            return false;
        }
        self.settled = None;
        self.unsettled.clear();
        self.advance(&db, source, before);
        true
    }

    /// Read the answers that were still being written at the last sample
    /// again, each by its own rowid, then the rows appended past `from`.
    /// Both are seeks into the table's own key, so this costs those rows and
    /// nothing for the ones already counted — the whole point of carrying
    /// the sum.
    ///
    /// A row stamped before the turn started doesn't count, and doesn't end
    /// the read the way it ends the backwards walk: within the slack it is
    /// the clock stepping back, never the edge of the window.
    fn advance(&mut self, db: &rusqlite::Connection, source: &Source, from: i64) {
        let select = format!(
            "SELECT rowid, time_created, session_id, {}, data FROM {}",
            source.kind, source.table
        );
        let pending: Vec<i64> = self.unsettled.keys().copied().collect();
        let (since_ms, settled, unsettled, sessions) = (
            self.since_ms,
            &mut self.settled,
            &mut self.unsettled,
            &mut self.sessions,
        );
        let mut reached = from;
        let mut file = |rowid: i64, created: i64, reading: Reading| {
            reached = reached.max(rowid);
            // Whatever it said last time is replaced, not added to.
            unsettled.remove(&rowid);
            if created < since_ms {
                return;
            }
            match (reading.unsettled, reading.tokens) {
                (true, tokens) => drop(unsettled.insert(rowid, tokens)),
                (false, Some(tokens)) => settled.get_or_insert_default().add(&tokens),
                (false, None) => {}
            }
        };
        let one = format!("{select} WHERE rowid = ?1");
        for rowid in pending {
            // A row that has since gone, or a query that fails, leaves what
            // the answer last said standing.
            scan(db, &one, rowid, sessions, &mut file);
        }
        scan(
            db,
            &format!("{select} WHERE rowid > ?1 ORDER BY rowid"),
            from,
            sessions,
            &mut file,
        );
        self.cursor = Some((source.clone(), reached));
    }
}

/// The database open read-only; None when it can't be, which is a sample
/// that reports what it had before.
fn open(path: &Path) -> Option<rusqlite::Connection> {
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()
}

/// Hand `each` the rows `sql` selects for `param` (`rowid, time_created,
/// session_id, kind, data`): the rowid, the stamp, and what the record says.
/// A row recorded by a session that isn't one of the turn's says nothing,
/// and is told so before its record is parsed: another session's messages
/// cost a lookup the first time and nothing after. A query that can't run,
/// or a row without a rowid or a stamp, is passed over.
fn scan(
    db: &rusqlite::Connection,
    sql: &str,
    param: i64,
    sessions: &mut Sessions,
    mut each: impl FnMut(i64, i64, Reading),
) {
    let Ok(mut query) = db.prepare(sql) else {
        return;
    };
    let Ok(mut rows) = query.query([param]) else {
        return;
    };
    while let Ok(Some(row)) = rows.next() {
        let (Ok(rowid), Ok(created)) = (row.get::<_, i64>(0), row.get::<_, i64>(1)) else {
            continue;
        };
        let session = row.get_ref(2).ok().and_then(|id| id.as_str().ok());
        if !session.is_some_and(|id| sessions.ours(db, id)) {
            each(rowid, created, Reading::default());
            continue;
        }
        let kind = row.get_ref(3).ok().and_then(|kind| kind.as_str().ok());
        let reading = match row.get_ref(4) {
            Ok(rusqlite::types::ValueRef::Text(data)) => reading(kind, data),
            _ => Reading::default(),
        };
        each(rowid, created, reading);
    }
}

/// Which of opencode's sessions belong to the turn: those whose `directory`
/// is the turn's clone. That covers the subagent sessions it spawns too,
/// which opencode opens in their parent's directory.
///
/// A session's directory is fixed when it is created, so each answer is
/// memoized for the rest of the turn: a sample asks once per session it
/// meets rather than once per message.
struct Sessions {
    /// The clone as opencode records it: the working directory it was started
    /// in, which the kernel reports resolved, so the comparison is against
    /// the canonical form.
    dir: String,
    known: HashMap<String, bool>,
}

impl Sessions {
    fn new(dir: &Path) -> Sessions {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
        Sessions {
            dir: dir.to_string_lossy().into_owned(),
            known: HashMap::new(),
        }
    }

    /// Whether `id` is one of the turn's sessions. A lookup that fails says
    /// no without being remembered, so a later row of that session asks
    /// again.
    fn ours(&mut self, db: &rusqlite::Connection, id: &str) -> bool {
        if let Some(&ours) = self.known.get(id) {
            return ours;
        }
        let Ok(directory) =
            db.query_row("SELECT directory FROM session WHERE id = ?1", [id], |row| {
                row.get::<_, String>(0)
            })
        else {
            return false;
        };
        let ours = directory == self.dir;
        self.known.insert(id.to_owned(), ours);
        ours
    }
}

/// Every table opencode may be keeping the turn's messages in: each layout
/// of [`TABLES`] in each of the [`databases`]. A database has one layout or
/// the other, or both when an upgrade left the old table behind; the one
/// being written is the one that turns out to hold the turn.
fn sources(data: &Path) -> Vec<Source> {
    databases(data)
        .into_iter()
        .flat_map(|path| {
            TABLES.map(|(table, kind)| Source {
                path: path.clone(),
                table,
                kind,
            })
        })
        .collect()
}

/// The database files opencode may be writing: `opencode.db` historically,
/// `opencode-<channel>.db` (`opencode-stable.db` and friends) since 1.15.
fn databases(data: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(data)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("opencode") && name.ends_with(".db"))
        })
        .collect();
    found.sort();
    found
}

/// The fields of a recorded message this module is after. Deserializing
/// into this walks past every other field without building it, where asking
/// for the record as a `serde_json::Value` built the whole thing — and
/// opencode's records are not uniformly small: the ones that carry a session
/// summary carry the diffs with it, a few hundred kilobytes of patch text
/// each.
///
/// The `tokens` object itself stays a `Value`: it is five numbers, and the
/// tolerance of [`token_fields`] towards a field that is missing or isn't a
/// number is the point of reading it that way.
#[derive(serde::Deserialize)]
struct Recorded {
    /// Absent on the messages that aren't a model's answer — a user turn, a
    /// tool result — which is how a record with no cost on it is told from
    /// one whose cost is zero.
    tokens: Option<serde_json::Value>,
    /// Who the message is from, where the record says so itself: the older
    /// layout, whose table has no column for it.
    role: Option<String>,
    time: Option<Times>,
}

#[derive(serde::Deserialize)]
struct Times {
    /// Set once the message is finished, and with it its counts.
    completed: Option<serde_json::Value>,
}

/// What one row says about the turn's cost.
#[derive(Default)]
struct Reading {
    /// Its `tokens` object, if it has one.
    tokens: Option<TokenUsage>,
    /// Whether the row may still change: a model's answer that hasn't
    /// completed, whose counts are filled in when it does.
    unsettled: bool,
}

/// Read one message record. `kind` is what the row's own column says the
/// message is, where the table has one. A record that isn't a JSON object
/// of the shape opencode writes has no cost to report and nothing to wait
/// for.
fn reading(kind: Option<&str>, data: &[u8]) -> Reading {
    let Ok(record) = serde_json::from_slice::<Recorded>(data) else {
        return Reading::default();
    };
    let answer = kind.or(record.role.as_deref()) == Some("assistant");
    let completed = record.time.is_some_and(|time| time.completed.is_some());
    Reading {
        tokens: record.tokens.as_ref().and_then(token_fields),
        unsettled: answer && !completed,
    }
}

/// One message's token counts, read out of its `tokens` object. Anything
/// that isn't an object has no counts in it; a count that is missing or isn't
/// a number reads as zero, since a partially recorded message is still worth
/// what it does say.
fn token_fields(tokens: &serde_json::Value) -> Option<TokenUsage> {
    let tokens = tokens.as_object()?;
    let count =
        |value: Option<&serde_json::Value>| value.and_then(|v| v.as_f64()).unwrap_or(0.0) as u64;
    Some(TokenUsage {
        input: count(tokens.get("input")),
        output: count(tokens.get("output")),
        reasoning: count(tokens.get("reasoning")),
        cache_read: count(tokens.get("cache").and_then(|c| c.get("read"))),
        cache_write: count(tokens.get("cache").and_then(|c| c.get("write"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `tokens` object of one message record, if it has one.
    fn tokens_in(data: &[u8]) -> Option<TokenUsage> {
        reading(None, data).tokens
    }

    /// A record is read for its `tokens` object alone, so whatever else it
    /// carries has to be walked past rather than tripped over: the fields
    /// around it, in any order, and the hundreds of kilobytes of patch text
    /// the session-summary records carry.
    #[test]
    fn tokens_in_reads_a_message_record() {
        let record = serde_json::json!({
            "id": "msg_123",
            "role": "assistant",
            "tokens": {
                "input": 1200, "output": 340, "reasoning": 0,
                "cache": { "read": 56000, "write": 1800 }
            },
            "summary": { "diffs": [{ "file": "a.rs", "patch": "x".repeat(4096) }] },
            "time": { "created": 1, "completed": 2 },
        })
        .to_string();
        let tokens = tokens_in(record.as_bytes()).unwrap();
        assert_eq!(tokens.input, 1200);
        assert_eq!(tokens.output, 340);
        assert_eq!(tokens.cache_read, 56000);
        assert_eq!(tokens.cache_write, 1800);
        assert_eq!(tokens.reasoning, 0);
    }

    #[test]
    fn tokens_in_tolerates_missing_fields() {
        let tokens = tokens_in(br#"{ "tokens": { "input": 5, "output": 2 } }"#).unwrap();
        assert_eq!(tokens.input, 5);
        assert_eq!(tokens.cache_read, 0);
    }

    /// A record with no `tokens` object has no cost to report, which is what
    /// tells a user turn or a tool result from a model's answer that happened
    /// to cost nothing. Neither has a record that isn't a JSON object at all,
    /// or one opencode was still writing when the sample read it.
    #[test]
    fn tokens_in_rejects_other_json() {
        assert!(tokens_in(br#"{ "id": "ses_1" }"#).is_none());
        assert!(tokens_in(br#"{ "tokens": 7 }"#).is_none());
        assert!(tokens_in(br#"{ "tokens": null }"#).is_none());
        assert!(tokens_in(b"[1, 2, 3]").is_none());
        assert!(tokens_in(br#"{ "tokens": { "input": 5 "#).is_none());
        assert!(tokens_in(b"").is_none());
    }

    const SINCE_MS: i64 = 1_700_000_000_000;

    /// The turn's clone. It doesn't exist, so it is compared as written.
    const CLONE: &str = "/workspace/gitea/owner/repo";

    fn at(ms: i64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(ms as u64)
    }

    /// A sampler for the turn started at `ms` in [`CLONE`].
    fn turn(ms: i64) -> Sampler {
        Sampler::new(at(ms), Path::new(CLONE))
    }

    /// An empty database with the `session` and `message` tables opencode's
    /// sqlite migration produces (down to the columns read here), holding
    /// the turn's own session, `ses`, plus a hand for appending rows to it.
    fn message_table(path: &Path) -> rusqlite::Connection {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT NOT NULL
            );
            CREATE TABLE message (
                id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
            );",
        )
        .unwrap();
        session(&db, "ses", None, CLONE);
        db
    }

    fn session(db: &rusqlite::Connection, id: &str, parent: Option<&str>, dir: &str) {
        db.execute(
            "INSERT INTO session VALUES (?1, ?2, ?3)",
            rusqlite::params![id, parent, dir],
        )
        .unwrap();
    }

    fn record(db: &rusqlite::Connection, id: &str, at: i64, data: &str) {
        record_in(db, "ses", id, at, data);
    }

    fn record_in(db: &rusqlite::Connection, session: &str, id: &str, at: i64, data: &str) {
        db.execute(
            "INSERT INTO message VALUES (?1, ?2, ?3, ?3, ?4)",
            rusqlite::params![id, session, at, data],
        )
        .unwrap();
    }

    /// A model's answer costing `input` tokens, as opencode records one.
    fn answer(input: u64) -> String {
        serde_json::json!({ "tokens": { "input": input } }).to_string()
    }

    #[test]
    fn database_sums_only_messages_since_the_turn_started() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        let db = message_table(&path);
        let message = |tokens: serde_json::Value| {
            serde_json::json!({ "id": "msg", "role": "assistant", "tokens": tokens }).to_string()
        };
        let earlier = message(serde_json::json!({ "input": 999, "output": 999 }));
        record(&db, "old", SINCE_MS - 5_000, &earlier);
        let first = message(serde_json::json!({
            "input": 100, "output": 20, "cache": { "read": 4000, "write": 300 }
        }));
        record(&db, "new1", SINCE_MS + 1_000, &first);
        let second = message(serde_json::json!({ "input": 10, "output": 5, "reasoning": 7 }));
        record(&db, "new2", SINCE_MS + 2_000, &second);
        record(
            &db,
            "tool",
            SINCE_MS + 3_000,
            r#"{ "id": "msg", "role": "user" }"#,
        );
        drop(db);

        let sum = turn(SINCE_MS).read(dir.path()).unwrap();
        assert_eq!(sum.input, 110);
        assert_eq!(sum.output, 25);
        assert_eq!(sum.reasoning, 7);
        assert_eq!(sum.cache_read, 4000);
        assert_eq!(sum.cache_write, 300);

        // Nothing recorded for this turn, or no database at all, reports
        // None and not a cost of zero: the page shows a turn opencode hasn't
        // accounted for yet as unknown, and "unknown" is also what a turn
        // that died before its first message is recorded with.
        assert!(turn(SINCE_MS + 60_000).read(dir.path()).is_none());
        let empty = tempfile::tempdir().unwrap();
        assert!(turn(SINCE_MS).read(empty.path()).is_none());
    }

    /// The database is shared by every opencode under the same `$HOME`, so
    /// the window alone would bill the turn for whatever else ran in it: a
    /// session someone opened by hand, or another turn in another clone.
    /// Only the sessions opened in the turn's clone count — its subagents
    /// among them — on the first sample and on every resample alike.
    #[test]
    fn only_the_sessions_opened_in_the_clone_count() {
        let dir = tempfile::tempdir().unwrap();
        let db = message_table(&dir.path().join("opencode.db"));
        session(&db, "sub", Some("ses"), CLONE);
        session(&db, "other", None, "/workspace/gitea/owner/elsewhere");
        // A clone nested under this one's path is still not this clone.
        session(&db, "nested", None, &format!("{CLONE}/sub"));
        record(&db, "mine", SINCE_MS + 1_000, &answer(100));
        record_in(&db, "sub", "sub1", SINCE_MS + 2_000, &answer(20));
        record_in(&db, "other", "theirs", SINCE_MS + 3_000, &answer(999));
        record_in(&db, "nested", "nest", SINCE_MS + 3_500, &answer(999));
        // A message whose session can't be found isn't anyone's to bill.
        record_in(&db, "gone", "orphan", SINCE_MS + 4_000, &answer(999));

        let mut live = turn(SINCE_MS);
        assert_eq!(live.read(dir.path()).map(|t| t.input), Some(120));

        record_in(&db, "other", "theirs2", SINCE_MS + 5_000, &answer(999));
        record_in(&db, "sub", "sub2", SINCE_MS + 6_000, &answer(3));
        assert_eq!(live.read(dir.path()).map(|t| t.input), Some(123));

        // A turn whose clone has no sessions in the window has nothing
        // recorded for it, however busy the database is, and isn't settled
        // on it either: the turn's messages may yet turn up in another.
        let mut idle = Sampler::new(at(SINCE_MS), Path::new("/workspace/gitea/owner/idle"));
        assert!(idle.read(dir.path()).is_none());
        assert!(idle.cursor.is_none());
    }

    /// The first sample walks the table backwards and ends on the first row
    /// older than the window, so the slack is what keeps a stamp that steps
    /// backward mid-turn — and every message recorded after it — from being
    /// dropped off the sum. The far side of the slack is the bound on that
    /// tolerance, pinned here so it can't be narrowed without noticing.
    #[test]
    fn database_tolerates_a_stamp_that_steps_back_within_the_slack() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        let db = message_table(&path);
        let slack_ms = CLOCK_SLACK.as_millis() as i64;
        let fresh = || turn(SINCE_MS).read(dir.path()).unwrap().input;

        // Recorded in order, but the clock stepped back between the first
        // message and the second, putting a pre-turn stamp on a mid-turn row.
        record(&db, "first", SINCE_MS + 1_000, &answer(100));
        record(&db, "stepped", SINCE_MS - 1_000, &answer(7));
        record(&db, "third", SINCE_MS + 2_000, &answer(20));
        // The stepped-back row is neither counted nor allowed to end the
        // walk, so the message behind it still lands.
        assert_eq!(fresh(), 120);

        // A row from before the slack does end it: the walk takes the table
        // to be ordered by `time_created` from there on, and anything behind
        // such a row goes unseen.
        record(&db, "ancient", SINCE_MS - slack_ms - 1, &answer(999));
        record(&db, "fourth", SINCE_MS + 3_000, &answer(5));
        assert_eq!(fresh(), 5);
    }

    /// A resample reads only what was appended since the last one, and has
    /// to land on the figure a full re-read of the window would: counting a
    /// row twice or not at all is the whole risk of carrying the sum
    /// forward. Checked against a fresh sampler at every step, which is the
    /// reading this replaced.
    #[test]
    fn resampling_counts_each_message_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        let db = message_table(&path);
        let fresh = || turn(SINCE_MS).read(dir.path()).map(|t| t.input);

        let mut live = turn(SINCE_MS);
        // Sampled before opencode has recorded anything: nothing to report,
        // and nothing remembered either, so the next sample still looks.
        assert!(live.read(dir.path()).is_none());
        assert!(live.cursor.is_none());

        record(&db, "first", SINCE_MS + 1_000, &answer(100));
        assert_eq!(live.read(dir.path()).map(|t| t.input), Some(100));
        // A sample with nothing new to read repeats itself rather than
        // double-counting what it already has.
        assert_eq!(live.read(dir.path()).map(|t| t.input), Some(100));
        assert_eq!(fresh(), Some(100));

        // The rows that carry no cost — a user turn, a tool result — move
        // the cursor without moving the sum.
        record(&db, "tool", SINCE_MS + 2_000, r#"{ "role": "user" }"#);
        record(&db, "second", SINCE_MS + 3_000, &answer(20));
        assert_eq!(live.read(dir.path()).map(|t| t.input), Some(120));
        assert_eq!(fresh(), Some(120));

        // A row appended with a stamp from before the turn is the clock
        // stepping back, not the edge of the window: it isn't this turn's
        // cost, and — unlike in the backwards walk — it can't end a read
        // that is going forwards through rows newer than everything counted.
        record(&db, "stepped", SINCE_MS - 1, &answer(999));
        record(&db, "third", SINCE_MS + 4_000, &answer(5));
        assert_eq!(live.read(dir.path()).map(|t| t.input), Some(125));

        // The database opencode was writing going away mid-turn leaves the
        // sum standing and sets the sampler looking again, where reporting
        // nothing from then on would blank the figure for the rest of the
        // turn.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(live.read(dir.path()).map(|t| t.input), Some(125));
        assert!(live.cursor.is_none());
    }

    /// Which database holds the turn is settled once, by the first sample
    /// that finds this turn's messages in one: a stale file from an older
    /// channel sorts ahead of the live one and must not be the one the rest
    /// of the turn is read from.
    #[test]
    fn the_database_holding_the_turn_is_the_one_sampled() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("opencode-dev.db");
        let live = dir.path().join("opencode-stable.db");
        let stale_db = message_table(&stale);
        let live_db = message_table(&live);
        // The stale file has messages, but all of them predate the turn.
        record(&stale_db, "old", SINCE_MS - 10_000, &answer(999));
        record(&live_db, "first", SINCE_MS + 1_000, &answer(100));

        // `databases` sorts, so the stale `-dev` file is the one tried first.
        let mut sampler = turn(SINCE_MS);
        assert_eq!(sampler.read(dir.path()).map(|t| t.input), Some(100));
        let settled_on = sampler.cursor.as_ref().map(|(source, _)| &source.path);
        assert_eq!(settled_on, Some(&live));

        // And it stays settled: a later write to the stale file is not this
        // turn's, however recently stamped.
        record(&stale_db, "intruder", SINCE_MS + 2_000, &answer(42));
        record(&live_db, "second", SINCE_MS + 3_000, &answer(20));
        assert_eq!(sampler.read(dir.path()).map(|t| t.input), Some(120));
    }

    /// A model's answer as the older layout records it while the step is
    /// still running: the row is there, its counts are zeroes, and nothing
    /// says it completed.
    fn in_flight() -> String {
        serde_json::json!({
            "role": "assistant",
            "time": { "created": 1 },
            "tokens": { "input": 0, "output": 0, "cache": { "read": 0, "write": 0 } },
        })
        .to_string()
    }

    /// The same answer once its step has completed, costing `input` tokens.
    fn completed(input: u64) -> String {
        serde_json::json!({
            "role": "assistant",
            "time": { "created": 1, "completed": 2 },
            "tokens": { "input": input },
        })
        .to_string()
    }

    fn rewrite(db: &rusqlite::Connection, table: &str, id: &str, data: &str) {
        let sql = format!("UPDATE {table} SET data = ?2 WHERE id = ?1");
        let changed = db.execute(&sql, rusqlite::params![id, data]).unwrap();
        assert_eq!(changed, 1, "{id}");
    }

    /// opencode writes an answer's row when the step starts and fills its
    /// counts in when the step completes, so a sample that lands in between
    /// reads zeroes. The row has to be read again until it completes: taken
    /// at what it first said, a turn whose every step outlasted the sampling
    /// interval was recorded as costing nothing, which is what a third of
    /// the production runner's skipped turns showed.
    #[test]
    fn an_answer_sampled_mid_flight_is_counted_once_it_completes() {
        let dir = tempfile::tempdir().unwrap();
        let db = message_table(&dir.path().join("opencode.db"));
        let fresh = || turn(SINCE_MS).read(dir.path()).map(|t| t.input);
        let mut live = turn(SINCE_MS);
        let mut sample = || live.read(dir.path()).map(|t| t.input);

        record(
            &db,
            "user",
            SINCE_MS + 1_000,
            r#"{ "role": "user", "time": { "created": 1 } }"#,
        );
        record(&db, "first", SINCE_MS + 2_000, &in_flight());
        assert_eq!(sample(), Some(0));
        // Still running a sample later, with nothing new to say.
        assert_eq!(sample(), Some(0));

        rewrite(&db, "message", "first", &completed(100));
        assert_eq!(sample(), Some(100));
        // Final now, so it isn't added a second time.
        assert_eq!(sample(), Some(100));

        // A step that runs a subagent stays open while the subagent's own
        // answers are recorded behind it. Those are counted as they
        // complete, and the one they were recorded behind when it does.
        record(&db, "parent", SINCE_MS + 3_000, &in_flight());
        record(&db, "child1", SINCE_MS + 4_000, &completed(20));
        assert_eq!(sample(), Some(120));
        record(&db, "child2", SINCE_MS + 5_000, &in_flight());
        assert_eq!(sample(), Some(120));
        rewrite(&db, "message", "child2", &completed(7));
        rewrite(&db, "message", "parent", &completed(1_000));
        assert_eq!(sample(), Some(1_127));
        assert_eq!(sample(), Some(1_127));
        assert_eq!(fresh(), Some(1_127));

        // An answer the turn was killed in the middle of never completes.
        // It still counts for whatever it had recorded by then.
        let partial = serde_json::json!({
            "role": "assistant", "time": { "created": 1 }, "tokens": { "input": 3 },
        });
        record(&db, "killed", SINCE_MS + 6_000, &partial.to_string());
        assert_eq!(sample(), Some(1_130));
        assert_eq!(sample(), Some(1_130));
        assert_eq!(fresh(), Some(1_130));
    }

    /// opencode 2.3 keeps its messages in `session_message`, says what each
    /// is in a column rather than in the record, and writes an answer with
    /// no `tokens` at all until it completes. A database upgraded in place
    /// can still hold the `message` table it used to write, which has
    /// nothing of this turn's in it.
    #[test]
    fn the_newer_message_table_is_read_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        let db = message_table(&path);
        record(&db, "old", SINCE_MS - 60_000, &completed(999));
        db.execute_batch(
            "CREATE TABLE session_message (
                id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL,
                seq INTEGER NOT NULL, time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL, data TEXT NOT NULL
            );",
        )
        .unwrap();
        let record = |id: &str, kind: &str, at: i64, data: serde_json::Value| {
            db.execute(
                "INSERT INTO session_message VALUES (?1, 'ses', ?2, 0, ?3, ?3, ?4)",
                rusqlite::params![id, kind, at, data.to_string()],
            )
            .unwrap();
        };
        let done = |input: u64| {
            serde_json::json!({
                "time": { "created": 1, "completed": 2 },
                "tokens": { "input": input, "cache": { "read": 10 * input } },
            })
        };
        let mut live = turn(SINCE_MS);
        assert!(live.read(dir.path()).is_none());

        let text = serde_json::json!({ "time": { "created": 1 }, "text": "go" });
        record("user", "user", SINCE_MS + 1_000, text);
        record("first", "assistant", SINCE_MS + 2_000, done(5));
        let streaming = serde_json::json!({ "time": { "created": 1, "firstToken": 2 } });
        record("second", "assistant", SINCE_MS + 3_000, streaming);
        let sum = live.read(dir.path()).unwrap();
        assert_eq!((sum.input, sum.cache_read), (5, 50));
        assert_eq!(live.cursor.as_ref().unwrap().0.table, "session_message");

        rewrite(&db, "session_message", "second", &done(7).to_string());
        let sum = live.read(dir.path()).unwrap();
        assert_eq!((sum.input, sum.cache_read), (12, 120));
        assert_eq!(live.read(dir.path()).map(|t| t.input), Some(12));
    }

    #[test]
    fn databases_finds_channel_named_files() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["opencode-stable.db", "opencode.db", "other.db", "notes"] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        assert_eq!(
            databases(dir.path()),
            vec![
                dir.path().join("opencode-stable.db"),
                dir.path().join("opencode.db"),
            ]
        );
        assert!(databases(&dir.path().join("missing")).is_empty());
    }
}
