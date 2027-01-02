//! The metadata + search store: one SQLite database (WAL), fat rows, and FTS5
//! indexes over a dedicated extracted-text table (`fts_content`).
//!
//! Invariant: `fts_content` is written in the same transaction as its message
//! row, and only through this API. Index consistency is verifiable at any time
//! via [`Store::fts_integrity_check`] and repairable via [`Store::rebuild_fts`].

use crate::retention::RetentionMode;
use rusqlite::OptionalExtension;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, params};
use std::path::Path;
use std::sync::Arc;

mod actions;
mod drafts;
mod folders;
mod listing;
mod maintenance;
mod saved_search;
mod search;

pub use maintenance::{
    CorrespondentStats, ReindexProgress, WalCheckpoint, merge_correspondent_stats,
    rank_correspondents,
};
pub use saved_search::SavedSearch;

pub const SCHEMA_VERSION: i64 = 28;
/// How many of a message's References are kept. Threading only ever looks
/// for the nearest ancestors, and an unbounded header is both a query
/// SQLite refuses to run and a row count nobody reads.
const MAX_REFERENCES: usize = 200;
/// Bumped whenever text extraction changes; a mismatch forces reindexing.
pub const EXTRACTOR_VERSION: i64 = 1;

/// Every schema step in order: the baseline, then each migration by the
/// version it brings the store to. Applied from whatever version the file
/// is at, one transaction each.
const MIGRATIONS: &[(i64, Step)] = &[
    (1, Step::Sql(include_str!("schema.sql"))),
    (2, Step::Sql(include_str!("migrations/0002-tags.sql"))),
    (3, Step::Sql(include_str!("migrations/0003-settings.sql"))),
    (
        4,
        Step::Sql(include_str!("migrations/0004-action-messages.sql")),
    ),
    (5, Step::Sql(include_str!("migrations/0005-snooze.sql"))),
    (6, Step::Sql(include_str!("migrations/0006-identity.sql"))),
    (7, Step::Sql(include_str!("migrations/0007-draft-body.sql"))),
    (8, Step::Sql(include_str!("migrations/0008-send-later.sql"))),
    (
        9,
        Step::Sql(include_str!("migrations/0009-remote-senders.sql")),
    ),
    (
        10,
        Step::Sql(include_str!("migrations/0010-draft-html.sql")),
    ),
    (
        11,
        Step::Sql(include_str!("migrations/0011-outbox-state.sql")),
    ),
    (
        12,
        Step::Sql(include_str!("migrations/0012-draft-envelope.sql")),
    ),
    (
        13,
        Step::Sql(include_str!("migrations/0013-draft-sync.sql")),
    ),
    (14, Step::Sql(include_str!("migrations/0014-rules.sql"))),
    (
        15,
        Step::Sql(include_str!("migrations/0015-thread-key-index.sql")),
    ),
    (
        16,
        Step::Sql(include_str!("migrations/0016-blob-hash-index.sql")),
    ),
    (
        17,
        Step::Sql(include_str!("migrations/0017-gmail-thread-ids.sql")),
    ),
    (
        18,
        Step::Sql(include_str!("migrations/0018-invite-response.sql")),
    ),
    (
        19,
        Step::Sql(include_str!("migrations/0019-trashed-at.sql")),
    ),
    (
        20,
        Step::Sql(include_str!("migrations/0020-sidebar-order.sql")),
    ),
    (
        21,
        Step::Sql(include_str!("migrations/0021-count-view-index.sql")),
    ),
    (
        22,
        Step::Sql(include_str!("migrations/0022-tag-origin.sql")),
    ),
    (
        23,
        Step::Sql(include_str!("migrations/0023-folder-role-index.sql")),
    ),
    (
        24,
        Step::Sql(include_str!("migrations/0024-action-message-outcome.sql")),
    ),
    (
        25,
        Step::Sql(include_str!("migrations/0025-ghost-repair.sql")),
    ),
    (
        26,
        Step::Sql(include_str!("migrations/0026-submission-ports.sql")),
    ),
    (
        27,
        Step::Sql(include_str!("migrations/0027-saved-searches.sql")),
    ),
    // A rebuild that cannot finish waits for the next open, and every step
    // after it waits too (see `init`). Before adding a step the code relies
    // on, take this one out of the sequence: it checks for AUTOINCREMENT
    // first, so it can run on its own at every open, or be made to fail the
    // open again.
    (28, Step::Rebuild(rebuild_messages_with_autoincrement)),
];

/// One schema step: SQL, or a rebuild that needs more than SQL can say.
enum Step {
    Sql(&'static str),
    /// Run with foreign keys off (see the runner), inside the step's
    /// transaction.
    Rebuild(fn(&Connection) -> Result<()>),
}

const _: () = assert!(
    MIGRATIONS[MIGRATIONS.len() - 1].0 == SCHEMA_VERSION,
    "SCHEMA_VERSION must name the last migration"
);

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("fts integrity check failed: {0}")]
    Integrity(String),
    #[error("ingest failed: {0}")]
    Ingest(String),
    /// A caller asked for something the store will not do — as distinct from
    /// something that went wrong while doing it.
    #[error("{0}")]
    Rejected(String),
    /// Writing an export failed. Distinct from a database error because the
    /// thing to tell the user is different: a full disk or an unwritable
    /// folder is theirs to fix.
    #[error("could not write the export: {0}")]
    Export(#[from] std::io::Error),
    /// A schema step that checked its own work and found it wrong, and so
    /// rolled back rather than leave the store changed.
    #[error("schema step failed: {0}")]
    Migration(String),
    /// The store was written by a newer Petrel, whose schema this build does
    /// not know. Refused before anything touches the file.
    #[error(
        "this mailbox was made by a newer version of Petrel (schema {found}; this version reads up to {supported})"
    )]
    NewerSchema { found: i64, supported: i64 },
}

/// What a garbage-collection pass destroyed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcReport {
    pub messages_purged: usize,
    pub blobs_removed: usize,
    /// Queued actions that structurally cannot deliver, renamed out of the
    /// queue — rows predating the action_messages table.
    pub actions_orphaned: usize,
}

/// Outcome of ingesting one raw message.
#[derive(Debug, Clone)]
pub struct Ingested {
    pub message_id: i64,
    pub blob_hash: String,
    /// False when this was a re-ingest of a message already stored (a resync).
    pub was_new: bool,
}

pub type Result<T> = std::result::Result<T, StoreError>;

pub struct Store {
    conn: Connection,
    /// A schema step that could not finish at open, and waits for the next
    /// one; see `deferred_step`.
    deferred: Option<String>,
}

/// Writes that stand or fall together: what a function wrote to a message,
/// its index entry, its recipients and its placements, all of it or none.
///
/// Several store calls wrote those as separate statements, each its own
/// commit, so a failure partway — a full disk, an I/O error — left a draft
/// with its new subject and none of its recipients, or a message tombstoned
/// and still indexed (docs/25 #92). AGENTS.md calls index drift the one
/// unforgivable bug class.
///
/// A savepoint rather than a transaction, because some of these run inside a
/// caller's transaction (`pull_back` saves a draft inside its own) and a
/// savepoint nests where BEGIN cannot. Dropped without `done`, which is what
/// an early `?` does, it takes back everything written since it began.
pub(crate) struct Atomic<'c> {
    conn: &'c Connection,
    kept: bool,
}

impl Atomic<'_> {
    /// Keeps what was written.
    pub(crate) fn done(mut self) -> Result<()> {
        self.conn.execute_batch("RELEASE petrel_atomic")?;
        self.kept = true;
        Ok(())
    }
}

impl Drop for Atomic<'_> {
    fn drop(&mut self) {
        if !self.kept {
            let _ = self
                .conn
                .execute_batch("ROLLBACK TO petrel_atomic; RELEASE petrel_atomic");
        }
    }
}

/// A message's content identity (`petrel_mime::feed_identity`) as a hex
/// digest, and whether it names blind copies. `None` when it does not parse.
fn content_identity(raw: &[u8]) -> Option<(String, bool)> {
    let mut hasher = blake3::Hasher::new();
    let facts = petrel_mime::feed_identity(raw, &mut |bytes| {
        hasher.update(bytes);
    })?;
    Some((hasher.finalize().to_hex().to_string(), facts.has_bcc))
}

/// The Message-ID a stored key stands for on the wire, if it stands for one.
///
/// The key is the header when the message had one, and stands in for it
/// otherwise: a blob hash for a message with no Message-ID, a `::copy-N`
/// suffix on a second server copy of the same message, and a `::b-…` suffix
/// on a different message that shares its Message-ID with another. A reply
/// must name only the real thing — an invented id threads with nothing, and
/// a suffixed one threads with nothing either.
pub(crate) fn wire_message_id(key: &str) -> Option<&str> {
    if key.is_empty() || key.starts_with("blake3:") {
        return None;
    }
    let end = [key.find("::copy-"), key.find("::b-")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(key.len());
    let bare = &key[..end];
    (!bare.is_empty()).then_some(bare)
}

/// The SQL that picks out every key a wire Message-ID stands behind: the
/// plain key, and the keys Petrel suffixes for a second server copy
/// (`::copy-N`) or a different message under the same id (`::b-…`). Exact
/// prefix ranges, not LIKE, in which `_` or `%` in a Message-ID is a
/// wildcard. Binds the Message-ID as `?2`, against the alias `m`.
///
/// The outer range is for the index. No index serves an OR of an equality
/// and two ranges, so without it every call read every live row of the
/// account (docs/26 #169). Each key named is the id followed by nothing or by
/// `::`, and `:` sorts just below `;`, so all of them lie in one range of
/// `idx_messages_msgid`.
const CARRIES_WIRE_ID: &str = "(m.message_id_hdr >= ?2 AND m.message_id_hdr < ?2 || ';'
  AND (m.message_id_hdr = ?2
      OR (m.message_id_hdr >= ?2 || '::b-' AND m.message_id_hdr < ?2 || '::b.')
      OR (m.message_id_hdr >= ?2 || '::copy-' AND m.message_id_hdr < ?2 || '::copy.')))";

/// The rows that already hold these bytes, which ingest asks before anything
/// else (see `ingest_raw_keyed`). Binds the account, the blob hash, the
/// folder, the UID and the bare key, in that order.
///
/// `INDEXED BY` is load-bearing. With no statistics in the store, SQLite
/// chose `idx_messages_gm_thrid` for the account and tested the hash of every
/// row in it, on every message ingested (docs/26 #169).
const SAME_BYTES: &str = "SELECT m.id, m.message_id_hdr
    FROM messages m INDEXED BY idx_messages_blob_hash
   WHERE m.account_id = ?1 AND m.blob_hash = ?2
     AND NOT EXISTS (SELECT 1 FROM placements p
                      WHERE p.message_id = m.id AND p.folder_id = ?3
                        AND p.uid IS NOT NULL AND p.uid IS NOT ?4)
   ORDER BY m.deleted_at_ms IS NOT NULL, m.message_id_hdr = ?5 DESC, m.id";

/// Minimal insertable message for the M0 store spike; the MIME pipeline will
/// replace this with parsed structures.
pub struct NewMessage {
    pub account_id: i64,
    pub date_ms: i64,
    pub from_addr: String,
    pub from_display: String,
    pub to_addr: String,
    pub subject: String,
    pub body_text: String,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub message_id: i64,
    /// Raw FTS5 bm25() value: LOWER is better. Normalize before any fusion.
    pub rank: f64,
    pub snippet: String,
}

/// One conversation as the message list shows it: the newest message's
/// details, plus how many messages it stands for.
/// IMAP system flags (RFC 3501 §2.3.2), stored as a bitfield on `messages.flags`.
/// Named after the wire values rather than the UI words: the server owns these,
/// and "starred" is our word for `\Flagged`, not a separate concept.
pub mod flags {
    pub const SEEN: i64 = 1 << 0;
    pub const ANSWERED: i64 = 1 << 1;
    pub const FLAGGED: i64 = 1 << 2;
    pub const DRAFT: i64 = 1 << 3;
    pub const DELETED: i64 = 1 << 4;
}

/// Where an account's mail lives, as discovered or as typed. Stored on the
/// account row; the password is the keychain's.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct AccountServers {
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    /// The sign-in name, which is usually the address but not always.
    pub username: String,
    /// "Gmail", "Namecheap Private Email" — what the account was set up as.
    #[serde(default)]
    pub provider: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AccountSummary {
    pub id: i64,
    pub kind: String,
    pub email: String,
    pub display_name: String,
    pub color: String,
    /// True when server deletions do not remove local content (Q24).
    pub local_archive: bool,
    pub message_count: i64,
    pub unread_count: i64,
    /// Newest message we hold, as a stand-in for "last synced" until the sync
    /// engine records its own timestamp.
    pub newest_ms: Option<i64>,
    pub folders: Vec<FolderMapping>,
    /// Whether this is the one the window shows.
    pub active: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct FolderMapping {
    /// The SPECIAL-USE role: archive, sent, drafts, spam, trash.
    pub role: String,
    pub path: String,
}

/// What mending a renumbered folder found. See `remap_folder_after_reset`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RemapOutcome {
    /// Placements whose new UID was learned from the Message-ID match.
    pub rematched: usize,
    /// Placements dropped because a complete listing proved the folder no
    /// longer holds them. Message rows and blobs are untouched.
    pub dropped: usize,
    /// Server UIDs the store could not match: download these in full.
    pub to_fetch: Vec<u32>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Attachment {
    pub filename: String,
    pub size: i64,
    /// Which part of the message this is, for fetching its bytes on demand.
    pub part: i64,
    /// The declared type — what decides whether it can be previewed in place.
    pub mime: String,
}

/// One conversation line for the reading pane: enough to draw a collapsed
/// card. Recipients, attachments and the body stay off this row so a
/// twenty-thousand-message thread is one SELECT, not one hydrate per id.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ThreadIndexRow {
    pub id: i64,
    pub from_display: String,
    pub from_addr: String,
    pub snippet: String,
    pub date_ms: i64,
    pub unread: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ThreadMessage {
    pub id: i64,
    pub from_display: String,
    pub from_addr: String,
    pub subject: String,
    pub snippet: String,
    pub date_ms: i64,
    pub unread: bool,
    /// To, display names — the reading pane's "to" line.
    pub to: Vec<String>,
    /// Cc, display names. Empty when the message copied nobody.
    pub cc: Vec<String>,
    /// To, addresses — header order.
    pub to_addrs: Vec<String>,
    /// Cc, addresses. Empty when the message copied nobody.
    pub cc_addrs: Vec<String>,
    /// Bcc, display names, from any Bcc header the message kept: usually the
    /// sender's own copy, sometimes a draft or a delivery that left the blind
    /// copy's name on it. Not in `recipients`, `recipient_addrs`, `to_addrs`,
    /// or `cc_addrs`, so no reply reaches them; addresses live in `bcc_addrs`.
    pub bcc: Vec<String>,
    /// Bcc, addresses, header order, from the same header as `bcc`. Not in
    /// `recipients`, `recipient_addrs`, `to_addrs`, or `cc_addrs`, so no reply
    /// reaches them. The reading pane copies from this field; a reply must not.
    pub bcc_addrs: Vec<String>,
    /// Display names, To then Cc — "to Sam Ortiz, Dana Wu". Reply-all to
    /// somebody else's message still walks this combined list so original To
    /// people are not left off; reply-all to your own takes `to_addrs` and
    /// `cc_addrs` instead, so the people you copied stay in Cc.
    pub recipients: Vec<String>,
    /// The same people as addresses, for replying to them. Kept separate
    /// because a reply-all built from display names sends to nobody.
    pub recipient_addrs: Vec<String>,
    pub attachments: Vec<Attachment>,
    /// A calendar part is aboard — the reader asks for the invitation then,
    /// and only then; most mail never pays for the question.
    pub has_calendar: bool,
    /// The recorded answer to an invitation: accepted, tentative, declined.
    pub invite_response: Option<String>,
    /// The message's own Message-ID, bare — no angle brackets — for a reply
    /// to name in In-Reply-To. None when the message arrived without one.
    /// Other clients thread by these headers, so a reply that carries none
    /// starts a new conversation on every screen but this one.
    pub msgid: Option<String>,
    /// The ids the message itself referenced, bare, for a reply to carry
    /// forward before adding `msgid` at the end. In stored order rather
    /// than the header's: the one that matters is the message's own id,
    /// which the reply appends last.
    pub references: Vec<String>,
}

/// Somebody worth offering while a recipient is typed.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Correspondent {
    pub addr: String,
    pub display: String,
    /// Whether the user has written to them, which the list shows: "you have
    /// emailed this person" is the single most useful thing to know about a
    /// suggestion, and it is also what decides the ordering.
    pub written_to: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TagSummary {
    pub id: i64,
    pub name: String,
    pub colour: String,
    pub thread_count: i64,
}

/// One message's worth of work waiting to reach the server.
#[derive(Debug, Clone)]
pub struct PendingAction {
    pub action_id: i64,
    pub kind_json: String,
    /// Shared per action, not copied onto every `action_messages` row.
    /// A 22k-message mark_read used to clone a multi-megabyte undo JSON
    /// once per row and hold tens of gigabytes for the length of a drain.
    pub payload_json: Arc<str>,
    pub message_id: i64,
    /// Absent when the message was never placed in a folder — nothing to
    /// address on the server, so nothing that can be delivered.
    pub uid: Option<u32>,
    /// The UIDVALIDITY `uid` belongs to, read with it. The drain hands it to
    /// the server's SELECT, which refuses the command if the folder has been
    /// renumbered since.
    pub uid_validity: Option<u32>,
    pub folder_path: String,
    /// The message's Message-ID header, when it has one: the address of last
    /// resort. With no UID, a drain can still ask a server which of its
    /// numbers carries this header — the question UIDVALIDITY recovery asks,
    /// scoped to one message.
    pub msgid: Option<String>,
    /// The folders worth asking, best guess first: where the message stood
    /// when the action was queued, then wherever a placement still holds it.
    /// Empty whenever a UID is already known — nothing needs asking.
    pub candidate_paths: Vec<String>,
}

/// `Thu Jan  1 00:00:00 1970` — the shape mbox readers expect on a From line.
fn format_asctime(ms: i64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (h, m, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);

    // Civil-from-days (Howard Hinnant's algorithm), so this needs no date crate
    // and no timezone database — mbox From lines are conventionally UTC.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    let dow = (days + 4).rem_euclid(7) as usize;
    format!(
        "{} {} {:>2} {:02}:{:02}:{:02} {}",
        DAYS[dow],
        MONTHS[(month - 1) as usize],
        d,
        h,
        m,
        s,
        year
    )
}

/// A draft, as the composer needs it back.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DraftRecord {
    pub id: i64,
    pub to: String,
    pub cc: String,
    pub subject: String,
    /// Plain text: the snippet, the search index, and the text half of the
    /// message that goes out.
    pub body: String,
    /// The rich-text half, empty for a draft written before there was one.
    pub html: String,
    /// What threads a reply into its conversation, and what is attached.
    pub envelope: DraftEnvelope,
}

/// The parts of an outgoing message that are not its text.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DraftEnvelope {
    #[serde(default)]
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Vec<String>,
    /// Paths on this machine. A draft is local; the file is read when it goes.
    #[serde(default)]
    pub attachments: Vec<String>,
    /// Blind copies, as the composer's field holds them: comma-separated,
    /// like To and Cc. Kept here rather than in `message_addresses`, where
    /// everything that reads To and Cc would have to learn to step around
    /// them; a draft from before there was a Bcc reads as none.
    #[serde(default)]
    pub bcc: String,
}

/// Who a message is sent as.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    pub address: String,
    pub display_name: String,
    pub signature: String,
    pub signature_on_reply: bool,
}

/// What the Storage pane reports.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StorageReport {
    pub messages: i64,
    pub attachments: i64,
    /// The SQLite file, including its write-ahead log — the WAL is often the
    /// larger of the two after a big sync, and leaving it out reports a
    /// mailbox as smaller than it is on disk.
    pub database_bytes: u64,
    pub blob_bytes: u64,
    pub index_bytes: u64,
    /// Each account's share, in account order. The database and index are one
    /// file each and cannot be split, so those figures have no per-account
    /// counterpart.
    pub accounts: Vec<AccountStorage>,
}

/// One account's share of what is on this Mac.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AccountStorage {
    pub account_id: i64,
    pub messages: i64,
    /// Bytes of the blobs this account's messages and attachments point at.
    /// A message two accounts both hold is in both their figures, so these
    /// can sum to more than the total: each row answers "how much of this is
    /// mine", and that answer does not shrink because someone else has a copy.
    pub blob_bytes: u64,
}

/// A folder as the move picker shows it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FolderSummary {
    pub id: i64,
    /// Empty for folders the user made; otherwise archive, sent, trash and so on.
    pub role: String,
    pub path: String,
    /// The hierarchy delimiter the server reported for this folder, once a
    /// survey has said. The rail nests by it, so what it draws inside a
    /// folder is what the engine acts on as inside it.
    pub delim: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ThreadRowTag {
    /// Carried so a row can be untagged without consulting the rail's list.
    /// Without it the only way to name a tag to the engine was to look it up
    /// by name in that list — and a tag missing from the list for any reason
    /// became one the reader could see on the message and could not remove.
    pub id: i64,
    pub name: String,
    pub colour: String,
}

/// One message in the outbox, as the view shows it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct OutboxRow {
    pub id: i64,
    pub subject: String,
    pub to: String,
    pub send_after_ms: i64,
    /// `petrel_engine::outbox::SendState`, by name.
    pub state: String,
    pub error: Option<String>,
    pub attempts: i64,
    pub next_ms: Option<i64>,
    pub attachments: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ThreadListing {
    pub thread_id: i64,
    /// The message the row stands for: the newest one in the view being
    /// listed, which is not always the conversation's newest. A conversation
    /// answered from the inbox carries the other side's last message here
    /// while the reply sits in Sent. Search rows and `thread_by_id` carry the
    /// conversation's newest.
    pub id: i64,
    /// The conversation's newest live message, wherever it sits, as a card
    /// the reading pane can open before it has asked for the index. Usually
    /// the message `id` names; in an answered inbox conversation it is the
    /// reply in Sent. A per-message view (drafts) lists messages rather than
    /// conversations, so there it is the row's own message.
    pub newest: ThreadIndexRow,
    pub from_display: String,
    pub from_addr: String,
    pub subject: String,
    pub snippet: String,
    pub date_ms: i64,
    pub message_count: i64,
    pub participants: String,
    /// Thread-level rollups: a conversation is unread if *any* message in it is,
    /// which is what makes a reply to a read thread pull it back to attention.
    pub unread: bool,
    pub starred: bool,
    pub has_attachments: bool,
    /// Every tag on any message in the conversation, deduplicated.
    pub tags: Vec<ThreadRowTag>,
    /// Why this row matched, when it came from a search: the text around the
    /// hit, with the matched words wrapped in `[` and `]`.
    ///
    /// None for an ordinary list. A search result that shows the same opening
    /// line as every other row cannot say what it was answering — the reason it
    /// is there is exactly the part the reader needs.
    pub match_snippet: Option<String>,
    /// First attachment filename, for the row chip; the reader lists them all.
    pub attachment_name: Option<String>,
    /// What a list sorted by sender or subject placed this row under, as the
    /// walk read it. The list sends it back with the cursor for the next page
    /// (`list_threads_after_shown`). Read off the row's own sender or subject
    /// instead, it could name the other of two messages sent in the same
    /// second, and the next page started in the wrong place. None otherwise.
    pub sort_value: Option<String>,
}

/// A list-ready row shared by recents and search results (UI surfaces).
#[derive(Debug, Clone, serde::Serialize)]
pub struct Listing {
    pub id: i64,
    pub from_display: String,
    pub from_addr: String,
    pub subject: String,
    pub snippet: String,
    pub date_ms: i64,
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF      // hiragana + katakana
        | 0x3400..=0x4DBF    // CJK ext A
        | 0x4E00..=0x9FFF    // CJK unified
        | 0xF900..=0xFAFF    // CJK compat
        | 0xAC00..=0xD7AF) // hangul
}

/// SQLite hands the row's tags back as a JSON array; a malformed or absent
/// value means "no tags", never an error — a row must render even if its tag
/// join went wrong.
fn parse_row_tags(json: Option<String>) -> Vec<ThreadRowTag> {
    let Some(j) = json else { return Vec::new() };
    match serde_json::from_str::<Vec<ThreadRowTag>>(&j) {
        Ok(tags) => tags,
        Err(e) => {
            // An empty list is the right thing to show a reader rather than
            // failing the whole listing over a chip. But it is the wrong thing
            // to do quietly: a query that stopped selecting one of the fields
            // landed here and every row came back untagged, with nothing to
            // distinguish it from a row that genuinely has no tags. In a debug
            // build that is a bug in the SQL, and it should stop the tests.
            debug_assert!(false, "row tags did not parse: {e}: {j}");
            Vec::new()
        }
    }
}

fn has_cjk(s: &str) -> bool {
    s.chars().any(is_cjk)
}

/// Space-separates CJK characters so `unicode61` emits one token per character.
/// Non-CJK text passes through untouched, so a mixed subject still tokenises its
/// Latin words normally. This is what makes 1- and 2-character CJK queries
/// matchable at all: the built-in trigram tokenizer matches nothing shorter than
/// three characters ([07 §5.3]).
fn cjk_spaced(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + s.len() / 2);
    for c in s.chars() {
        if is_cjk(c) {
            out.push(' ');
            out.push(c);
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

fn quote_token(w: &str) -> String {
    format!("\"{}\"", w.replace('"', "\"\""))
}

/// The CJK counterpart to `match_expr`: each run of CJK characters becomes a
/// *phrase* of single-character tokens, so `東京` matches only where the two
/// characters are adjacent — the precision a per-character index would otherwise
/// lose. Latin words in the same query are quoted as ordinary tokens.
fn cjk_match_expr(query: &str) -> Option<String> {
    let parts = cjk_parts(query);
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// The phrases `cjk_match_expr` is made of, one per CJK run or Latin word, for
/// a caller that has to join them itself — the search grammar puts `AND`,
/// `NOT` and a column filter around them, and FTS5 will not take an implicit
/// AND beside a parenthesis.
fn cjk_parts(query: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut run: Vec<char> = Vec::new();
    let mut word = String::new();

    fn flush_run(run: &mut Vec<char>, parts: &mut Vec<String>) {
        if !run.is_empty() {
            let spaced: Vec<String> = run.iter().map(|c| c.to_string()).collect();
            parts.push(format!("\"{}\"", spaced.join(" ")));
            run.clear();
        }
    }
    fn flush_word(word: &mut String, parts: &mut Vec<String>) {
        if word.chars().any(char::is_alphanumeric) {
            parts.push(quote_token(word));
        }
        word.clear();
    }

    for c in query.chars().filter(|c| !c.is_control()) {
        if is_cjk(c) {
            flush_word(&mut word, &mut parts);
            run.push(c);
        } else if c.is_whitespace() {
            flush_run(&mut run, &mut parts);
            flush_word(&mut word, &mut parts);
        } else {
            flush_run(&mut run, &mut parts);
            word.push(c);
        }
    }
    flush_run(&mut run, &mut parts);
    flush_word(&mut word, &mut parts);
    parts
}

/// First contiguous CJK run in the query — what a snippet should highlight.
fn first_cjk_run(query: &str) -> String {
    let mut run = String::new();
    for c in query.chars() {
        if is_cjk(c) {
            run.push(c);
        } else if !run.is_empty() {
            break;
        }
    }
    run
}

/// Snippets come from the original text in `fts_content`, never from the
/// space-separated index copy, which would render with gaps between every
/// character.
/// The row preview: the opening of a message, on one line.
///
/// Shared by ingest and by the re-extraction repair, because two copies of
/// "the first 160 characters, whitespace collapsed" is how a repaired row ends
/// up subtly different from a freshly ingested one.
fn preview_of(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect()
}

/// What wraps a match inside a snippet.
///
/// Private-use codepoints rather than punctuation, because every printable
/// character is something a message might legitimately contain — and one that
/// appears in mail turns the sender's own text into a false highlight.
pub const MARK_START: char = '\u{E000}';
pub const MARK_END: char = '\u{E001}';

fn cjk_snippet(body: &str, query: &str) -> String {
    const PAD: usize = 24;
    let needle = first_cjk_run(query);
    let chars: Vec<char> = body.chars().collect();
    let hit = if needle.is_empty() {
        None
    } else {
        body.find(&needle).map(|b| body[..b].chars().count())
    };
    let Some(at) = hit else {
        return chars.iter().take(96).collect();
    };
    let n = needle.chars().count();
    let start = at.saturating_sub(PAD);
    let end = (at + n + PAD).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..at]);
    // The same private-use markers the FTS path uses: brackets are ordinary
    // text in mail, and two snippet sources must mark matches the same way or
    // the renderer needs to know which produced it.
    out.push(MARK_START);
    out.extend(&chars[at..at + n]);
    out.push(MARK_END);
    out.extend(&chars[at + n..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

/// The last run of letters or digits in a token. Prefix search is decided
/// on this, not on the raw spelling: `[z` is three characters but the
/// tokenizer only sees `z`, and `z*` matches most of a mailbox.
fn last_alnum_run(w: &str) -> &str {
    let mut start = None;
    let mut end = 0;
    let mut run = None;
    for (i, c) in w.char_indices() {
        if c.is_alphanumeric() {
            if run.is_none() {
                run = Some(i);
            }
            end = i + c.len_utf8();
            start = run;
        } else {
            run = None;
        }
    }
    match start {
        Some(s) => &w[s..end],
        None => "",
    }
}

/// Build a safe FTS5 MATCH expression: every token is a quoted phrase (internal
/// quotes doubled), bare tokens AND together, and the final bare token becomes a
/// prefix query for as-you-type search. User text never reaches MATCH unquoted.
fn match_expr(query: &str, prefix_last: bool) -> Option<String> {
    #[derive(PartialEq)]
    enum Tok {
        Phrase(String),
        Word(String),
    }
    let mut toks: Vec<Tok> = Vec::new();
    // Control characters (incl. NUL) break FTS5's own string parser even when
    // quoted — map them to token boundaries before anything else.
    let cleaned: String = query
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut chars = cleaned.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '"' {
            chars.next();
            let mut s = String::new();
            for ch in chars.by_ref() {
                if ch == '"' {
                    break;
                }
                s.push(ch);
            }
            if !s.trim().is_empty() {
                toks.push(Tok::Phrase(s));
            }
        } else {
            let mut s = String::new();
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() || ch == '"' {
                    break;
                }
                s.push(ch);
                chars.next();
            }
            if s.chars().any(char::is_alphanumeric) {
                toks.push(Tok::Word(s));
            }
        }
    }
    if toks.is_empty() {
        return None;
    }
    let esc = |s: &str| s.replace('"', "\"\"");
    let last = toks.len() - 1;
    let parts: Vec<String> = toks
        .iter()
        .enumerate()
        .map(|(i, t)| match t {
            Tok::Phrase(p) => format!("\"{}\"", esc(p)),
            Tok::Word(w) => {
                if prefix_last && i == last && last_alnum_run(w).chars().count() >= 2 {
                    format!("\"{}\"*", esc(w))
                } else {
                    format!("\"{}\"", esc(w))
                }
            }
        })
        .collect();
    Some(parts.join(" "))
}

/// Assigns `row_id` to a conversation and returns the thread id.
///
/// Reference links win; a distinctive subject is a narrow fallback. When a
/// message links two previously separate threads, they are merged — the common
/// case where the middle of a conversation arrives after its ends.
#[allow(clippy::too_many_arguments)]
fn assign_thread(
    tx: &rusqlite::Transaction<'_>,
    account_id: i64,
    row_id: i64,
    msgid: Option<&str>,
    references: &[String],
    subject: &str,
    subject_norm: &str,
    date_ms: i64,
) -> Result<i64> {
    {
        let mut ins = tx.prepare_cached(
            "INSERT OR IGNORE INTO message_refs(message_id, ref_msgid) VALUES (?1, ?2)",
        )?;
        for r in references {
            ins.execute(params![row_id, r])?;
        }
    }

    let mut candidates: std::collections::BTreeSet<i64> = Default::default();

    // Ancestors: messages this one replies to.
    if !references.is_empty() {
        let placeholders = std::iter::repeat_n("?", references.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT DISTINCT thread_id FROM messages
             WHERE account_id = ?1 AND thread_id IS NOT NULL
               AND message_id_hdr IN ({placeholders})"
        );
        let mut stmt = tx.prepare(&sql)?;
        let mut args: Vec<&dyn rusqlite::ToSql> = vec![&account_id];
        for r in references {
            args.push(r);
        }
        let rows = stmt.query_map(args.as_slice(), |r| r.get::<_, i64>(0))?;
        for t in rows {
            candidates.insert(t?);
        }
    }

    // Descendants: messages already stored that reply to this one.
    if let Some(id) = msgid {
        let mut stmt = tx.prepare_cached(
            "SELECT DISTINCT m.thread_id FROM message_refs r
             JOIN messages m ON m.id = r.message_id
             WHERE r.ref_msgid = ?1 AND m.account_id = ?2 AND m.thread_id IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![id, account_id], |r| r.get::<_, i64>(0))?;
        for t in rows {
            candidates.insert(t?);
        }
    }

    // Subject fallback, only for subjects distinctive enough to be evidence and
    // only within a window. A wrong merge hides mail inside an unrelated
    // conversation, where nobody thinks to look — worse than an extra thread.
    //
    // And only for a pair that looks like a conversation: one of the two a
    // reply, a correspondent in common besides the account itself, and
    // neither in the bin. Without that, "Your verification code" from two
    // different services became one conversation, and a thread-wide Delete
    // forever on one deleted the other; rules act on the whole thread too, so
    // a rule for one shop's "Order confirmation" binned another's. The pair
    // is what mailing lists that strip References still produce — a reply,
    // to the list, under the post's subject — whichever arrives first.
    if candidates.is_empty() && crate::threading::subject_is_threadable(subject_norm) {
        let window = crate::threading::SUBJECT_THREAD_WINDOW_MS;
        let reply = crate::threading::has_reply_prefix(subject);
        let nearest: Vec<(i64, i64, String)> = {
            let mut stmt = tx.prepare_cached(&format!(
                "SELECT m.id, m.thread_id, coalesce(m.subject, '') FROM messages m
                 WHERE m.account_id = ?1 AND m.subject_norm = ?2 AND m.thread_id IS NOT NULL
                   AND abs(m.date_ms - ?3) <= ?4
                   AND {}
                 ORDER BY abs(m.date_ms - ?3) LIMIT 20",
                not_binned("m")
            ))?;
            let rows = stmt.query_map(params![account_id, subject_norm, date_ms, window], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let mut shared = tx.prepare_cached(
            "SELECT EXISTS (
               SELECT 1 FROM message_addresses a
               JOIN message_addresses b ON b.addr_norm = a.addr_norm
              WHERE a.message_id = ?1 AND b.message_id = ?2
                AND a.role IN ('from', 'to', 'cc') AND b.role IN ('from', 'to', 'cc')
                AND a.addr_norm <> lower(coalesce(
                      (SELECT email FROM accounts WHERE id = ?3), '')))",
        )?;
        for (other, thread, other_subject) in nearest {
            if !reply && !crate::threading::has_reply_prefix(&other_subject) {
                continue;
            }
            let in_common: bool =
                shared.query_row(params![row_id, other, account_id], |r| r.get(0))?;
            if in_common {
                candidates.insert(thread);
                break;
            }
        }
    }

    let thread_id = match candidates.iter().next().copied() {
        Some(target) => {
            // Merge every other candidate into the lowest id, so thread
            // identity is stable regardless of arrival order.
            for other in candidates.iter().skip(1) {
                tx.execute(
                    "UPDATE messages SET thread_id = ?1 WHERE thread_id = ?2",
                    params![target, other],
                )?;
            }
            target
        }
        // A conversation of one, named after itself.
        None => row_id,
    };

    tx.execute(
        "UPDATE messages SET thread_id = ?2, subject_norm = ?3 WHERE id = ?1",
        params![row_id, thread_id, subject_norm],
    )?;
    Ok(thread_id)
}

/// A conversation belongs in the inbox listing unless it has been filed away.
///
/// Stated as "not in archive, trash or spam" rather than "in the inbox" on
/// purpose. Mail the sync has not placed anywhere yet is still mail, and a
/// positive test would hide all of it — the same class of bug as joining on a
/// NULL `thread_id`. Search deliberately does *not* use this: archived mail is
/// exactly what people search for.
fn in_inbox(alias: &str) -> String {
    // Stated positively: the message holds an inbox placement. The first
    // form was "not filed anywhere else", and it survived until All Mail
    // sync existed — on Gmail every message is in All Mail (the archive
    // role), so the moment the All Mail walk claimed a message, "filed
    // elsewhere" became true of the entire inbox and the view emptied
    // itself, message by message, while the walk ran. Membership is the
    // fact the servers actually maintain: arriving grants the placement,
    // and archiving, binning or moving away takes it — on both kinds of
    // provider. The bin check stays as a belt: mail a sweep marks junk
    // must drop out even if a stale inbox placement lingers.
    // The same check the inbox count makes, so the two cannot disagree.
    format!(
        "EXISTS (SELECT 1 FROM placements p
                 JOIN folders f ON f.id = p.folder_id
                 WHERE p.message_id = {alias}.id AND f.role = 'inbox')
         AND {binned}",
        binned = not_binned(alias),
    )
}

/// Which conversations the list is showing.
///
/// Parsed in the engine rather than at the IPC boundary so the mapping from a
/// rail key to a query is one thing with one set of tests, and so an unknown
/// view can never be turned into SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListView {
    /// Everything that has not been filed away. The default.
    Inbox,
    /// Flagged mail wherever it lives — except trash and spam, which are
    /// where things go to be forgotten.
    Starred,
    /// A server folder by its role: archive, sent, drafts, spam, trash.
    Folder(String),
    /// A folder the user made, addressed by row id — user folders have no
    /// role, and a path makes a poor wire key (it can hold any character).
    UserFolder(i64),
    /// Put aside until a time that has not arrived yet.
    Snoozed,
    /// Written and waiting to go.
    Outbox,
    Tag(String),
    /// Every message in the account, wherever it sits — the export's scope,
    /// not a view anyone navigates to. Trash and Spam are in it deliberately:
    /// "everything" that quietly left some of it out would be the wrong
    /// promise, and the exported folder header says what each message is, so
    /// whoever reads the file can leave out whatever they like.
    All,
    /// Every conversation that has not been thrown away: the inbox, Sent, the
    /// Archive and every folder, but not Trash, Spam or what is filed under
    /// the Trash. Gmail's All Mail, and the one list of everything now that
    /// Archive lists only its own folder. Separate from `All` because an
    /// export of everything has to keep the bins.
    AllMail,
}

/// What the numbers beside the rail's mailboxes count.
///
/// Unread by default, because the question a mailbox usually has to answer is
/// "is there anything here for me". Total suits anyone who wants the rail to
/// say how big each mailbox is, and off suits anyone who finds counts noisy —
/// this is a client that would rather not badge people at things.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountMode {
    Unread,
    Total,
    Off,
}

/// What a list is ordered by, and which way.
///
/// Date is the one the store is built for: conversations are paged by walking
/// an index newest-first and stopping when the page is full, so a mailbox of
/// any size costs about a page. The other two have no such index — a
/// conversation's sender and subject are its *newest message's*, which is not
/// known until the conversation has been resolved — so they group first and
/// sort afterwards. Measured on a real 26,000-message account: date 6ms,
/// sender 139ms. Fine for a deliberate change of sort, which is what this is;
/// it is not the path every list open takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Date,
    Sender,
    Subject,
}

impl SortKey {
    pub fn parse(s: &str) -> SortKey {
        match s {
            "sender" => SortKey::Sender,
            "subject" => SortKey::Subject,
            _ => SortKey::Date,
        }
    }
}

/// A list's order: what by, and which way round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sort {
    pub key: SortKey,
    /// Ascending means oldest first, or A to Z. Newest first is the default
    /// because that is what a mailbox is for.
    pub ascending: bool,
}

impl Default for Sort {
    fn default() -> Self {
        Sort {
            key: SortKey::Date,
            ascending: false,
        }
    }
}

/// The rail's fixed mailboxes, in the order they ship in.
///
/// One list, because the sidebar section that reorders and hides them, the
/// counts query, and the settings that store somebody's arrangement all have
/// to agree on what a mailbox *is*. One more key, `folders`, covers every
/// folder somebody made; it has no row of its own here because it is not a
/// mailbox.
pub const MAILBOX_KEYS: [&str; 10] = [
    "inbox", "starred", "snoozed", "sent", "drafts", "outbox", "archive", "all-mail", "spam",
    "trash",
];

/// The mailbox nobody may hide. Everything else is somebody's business.
pub const ESSENTIAL_MAILBOX: &str = "inbox";

impl Store {
    /// What a mailbox counts when nobody has said otherwise.
    ///
    /// The rule in one function: a list you built by hand counts everything on
    /// it, a place mail lands by itself counts what you have not read, and
    /// Sent counts nothing because nothing waits there. All Mail counts
    /// nothing either: its unread are the inbox's and every folder's, already
    /// counted where they sit, and its total only ever grows.
    pub fn default_count_mode(key: &str) -> CountMode {
        match key {
            "drafts" | "outbox" | "starred" | "snoozed" => CountMode::Total,
            "sent" | "all-mail" => CountMode::Off,
            _ => CountMode::Unread,
        }
    }
}

impl CountMode {
    pub fn parse(s: &str) -> CountMode {
        match s {
            "total" => CountMode::Total,
            "off" => CountMode::Off,
            _ => CountMode::Unread,
        }
    }
}

/// The folders filed under a bin, by id: `Trash/Old`, `Trash.2024`.
///
/// Servers put a deleted folder there whole — Namecheap's webmail does, and
/// an account had thirteen of them — so what sits inside is thrown-away mail,
/// even though only the bin itself wears the role. Every trash-role folder
/// counts, not just the first: that account has both `Trash` and `Deleted
/// Messages`, and a scalar `(SELECT path … WHERE role = 'trash')` read
/// whichever the table happened to return first.
///
/// Compared with `substr` rather than LIKE, which ignores ASCII case and
/// reads `_` and `%` in a folder's own name as wildcards. By the delimiter
/// the server reported for the bin, as `underAnchor` in the rail draws them:
/// on a `/` server a top-level `Trash.2019` is a folder of its own, and
/// reading both separators had Empty Trash expunge it. Both only until the
/// server has said (`folders::child_separators`). Uncorrelated, so SQLite
/// builds the list once per statement.
pub(crate) const TRASH_SUBFOLDER_IDS: &str = "SELECT sub.id FROM folders sub
      JOIN folders bin ON bin.account_id = sub.account_id AND bin.role = 'trash'
     WHERE substr(sub.path, 1, length(bin.path) + 1) IN (
           bin.path || coalesce(CASE WHEN json_valid(bin.sync_state_json)
                                     THEN json_extract(bin.sync_state_json, '$.delim') END, '/'),
           bin.path || coalesce(CASE WHEN json_valid(bin.sync_state_json)
                                     THEN json_extract(bin.sync_state_json, '$.delim') END, '.'))";

/// Mail that has been thrown away or judged to be junk.
///
/// Every view except Trash and Spam themselves leaves these out, and so does
/// search. Written once because it was written three times: the fourth place
/// that needed it — search — simply did not have it, and quietly returned junk
/// among the results.
///
/// Folders under the Trash count as the Trash. Their mail is what Empty Trash
/// expunges, and search was still returning it as live.
fn not_binned(alias: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM placements p
                     JOIN folders f ON f.id = p.folder_id
                     WHERE p.message_id = {alias}.id
                       AND (f.role IN ('trash','spam')
                            OR f.id IN ({TRASH_SUBFOLDER_IDS})))"
    )
}

impl ListView {
    /// Rail keys are the wire format, so this is the only place that knows them.
    pub fn parse(key: &str) -> ListView {
        match key {
            "inbox" => ListView::Inbox,
            "starred" => ListView::Starred,
            "archive" | "sent" | "drafts" | "spam" | "trash" => ListView::Folder(key.to_string()),
            "snoozed" => ListView::Snoozed,
            "outbox" => ListView::Outbox,
            "all" => ListView::All,
            "all-mail" => ListView::AllMail,
            other if other.starts_with("folder:") => {
                match other["folder:".len()..].parse::<i64>() {
                    Ok(id) => ListView::UserFolder(id),
                    Err(_) => ListView::Inbox,
                }
            }
            other => match other.strip_prefix("tag:") {
                Some(name) if !name.is_empty() => ListView::Tag(name.to_string()),
                // Anything unrecognised falls back to the inbox rather than
                // erroring: a stale saved view should not leave you looking at
                // a broken screen.
                _ => ListView::Inbox,
            },
        }
    }

    /// The WHERE fragment selecting this view's messages, given the table alias
    /// the surrounding query uses for `messages`.
    ///
    /// The folder role and the tag name are both bound as `?3` rather than
    /// interpolated. Only one of them is ever live, and neither is a literal
    /// this module controls — `Folder` is a public variant and a tag name is
    /// whatever the user typed, so both are user data on its way into SQL.
    fn predicate(&self, alias: &str) -> String {
        match self {
            ListView::Inbox => format!(
                "{} AND ({alias}.snoozed_until_ms IS NULL OR {alias}.snoozed_until_ms <= (strftime('%s','now') * 1000))",
                in_inbox(alias)
            ),
            // Thrown away while it waits, it is in the bin and not here, as
            // with Starred (docs/24 #16).
            ListView::Snoozed => {
                format!(
                    "{alias}.snoozed_until_ms IS NOT NULL AND {alias}.snoozed_until_ms > (strftime('%s','now') * 1000)
                     AND {binned}",
                    binned = not_binned(alias),
                )
            }
            // A draft with a send time is not a draft any more, it is post. The
            // two views are the same rows split on that one column.
            ListView::Outbox => format!("{alias}.send_after_ms IS NOT NULL"),
            ListView::Starred => format!(
                "{alias}.flags & {f} != 0 AND {binned}",
                f = flags::FLAGGED,
                binned = not_binned(alias),
            ),
            ListView::Folder(role) if role == "drafts" => format!(
                "{alias}.send_after_ms IS NULL
                 AND EXISTS (SELECT 1 FROM placements p
                             JOIN folders f ON f.id = p.folder_id
                             WHERE p.message_id = {alias}.id AND f.role = ?3)"
            ),
            // Archive is the one folder that is also a definition. Gmail has
            // no Archive folder — archiving there removes the Inbox label and
            // the message stays in All Mail, which is mapped to this role. So
            // "in the archive folder" is not enough: the day All Mail is
            // synced, every inbox message would have that placement too and
            // Archive would list the entire mailbox. Not-in-the-inbox is what
            // the word actually means, on both kinds of provider.
            //
            // The folder itself, not the folders under it. It did take the
            // whole tree once, so Archive listed 8,191 conversations while
            // the Archive folder held one, and a message filed in Archive/Jobs
            // showed in both lists. Clients and webmail show a folder's own
            // mail; the subfolders have rows of their own under Archive, and
            // a folded Archive row counts what they hold.
            ListView::Folder(role) if role == "archive" => format!(
                "EXISTS (SELECT 1 FROM placements p
                         JOIN folders f ON f.id = p.folder_id
                         WHERE p.message_id = {alias}.id AND f.role = ?3)
                 AND NOT EXISTS (SELECT 1 FROM placements p2
                                 JOIN folders f2 ON f2.id = p2.folder_id
                                 WHERE p2.message_id = {alias}.id AND f2.role = 'inbox')"
            ),
            ListView::Folder(_) => format!(
                "EXISTS (SELECT 1 FROM placements p
                         JOIN folders f ON f.id = p.folder_id
                         WHERE p.message_id = {alias}.id AND f.role = ?3)"
            ),
            // Exactly what is placed there — a user folder is a location,
            // and the list is the location's contents. The id is typed i64,
            // which is what makes writing it into the SQL safe.
            ListView::UserFolder(id) => format!(
                "EXISTS (SELECT 1 FROM placements p
                         WHERE p.message_id = {alias}.id AND p.folder_id = {id})"
            ),
            // No condition at all, which is the point: this is the only view
            // that does not ask where a message sits. The account filter the
            // surrounding query applies is the whole of the selection.
            ListView::All => "1=1".to_string(),
            // Everywhere but the bins, the same check search makes.
            ListView::AllMail => not_binned(alias),
            // Excluding the bins, exactly as Starred does. A tag is a thing
            // you meant; the bin is where things go to stop mattering, and a
            // conversation in it is not still Urgent. Without this, trashing
            // something tagged left it listed under its tag forever.
            ListView::Tag(_) => format!(
                "EXISTS (SELECT 1 FROM message_tags mt
                         JOIN tags tg ON tg.id = mt.tag_id
                         WHERE mt.message_id = {alias}.id AND tg.name = ?3)
                 AND {binned}",
                binned = not_binned(alias),
            ),
        }
    }

    /// The value bound to `?3`, if this view needs one.
    fn bound(&self) -> Option<&str> {
        match self {
            ListView::Folder(role) => Some(role),
            ListView::Tag(name) => Some(name),
            _ => None,
        }
    }
}

fn register_functions(conn: &Connection) -> Result<()> {
    // Registered before the schema runs: the FTS triggers call these on
    // every write, so they must exist on every connection that opens the
    // store, not only the one that created it.
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("petrel_cjk", 1, flags, |ctx| {
        let s: Option<String> = ctx.get(0)?;
        Ok(s.map(|s| cjk_spaced(&s)))
    })?;
    conn.create_scalar_function("petrel_has_cjk", 1, flags, |ctx| {
        let s: Option<String> = ctx.get(0)?;
        Ok(s.is_some_and(|s| has_cjk(&s)))
    })?;
    // SQLite's own `lower` folds ASCII and nothing else, so `from:élodie`
    // never matched "Élodie". Search reaches for this one only when the value
    // typed is not ASCII: a callback per row costs several times what the
    // built-in does, and an ASCII value can only ever match ASCII letters.
    conn.create_scalar_function("petrel_lower", 1, flags, |ctx| {
        let s: Option<String> = ctx.get(0)?;
        Ok(s.map(|s| s.to_lowercase()))
    })?;
    Ok(())
}

/// Returns the journal mode the file ended up in: "wal" unless the
/// filesystem refused it, in which case SQLite keeps the rollback journal.
fn apply_runtime_pragmas(conn: &Connection) -> Result<String> {
    let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    // After a long writer (re-extraction) the WAL file keeps its peak
    // size unless a checkpoint truncates it. A 7GB leftover made every
    // listing and search take tens of seconds. Cap the file so a
    // restart cannot leave that behind.
    conn.pragma_update(None, "journal_size_limit", 64 * 1024 * 1024)?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    Ok(mode)
}

/// Step 28: message ids that are never given out twice.
///
/// `messages.id` was a plain INTEGER PRIMARY KEY, so once the row holding the
/// highest id was deleted the next row took that id. A draft sent and removed
/// passed its id to the mail that arrived next, often its own copy in Sent,
/// and anything still holding the id (an Undo, a Discard, a row on screen)
/// acted on the newcomer. AUTOINCREMENT can only be declared when a table is
/// created, so the table is rebuilt: its definition as it stands now, taken
/// from the schema so no column is left behind, with the key made
/// AUTOINCREMENT; every row copied under its own id; its indexes and trigger
/// put back as they were. Nothing that points at a message changes, and the
/// step checks that: the same rows, and no reference broken that was not
/// broken before. Otherwise it fails, and its transaction takes it back.
fn rebuild_messages_with_autoincrement(conn: &Connection) -> Result<()> {
    let table: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'messages'",
        [],
        |r| r.get(0),
    )?;
    if table.contains("AUTOINCREMENT") {
        return Ok(());
    }
    let key = "INTEGER PRIMARY KEY";
    let at = table
        .find(key)
        .ok_or_else(|| StoreError::Migration("messages has no integer key".into()))?;
    let rebuilt = format!(
        "{}{key} AUTOINCREMENT{}",
        &table[..at],
        &table[at + key.len()..]
    )
    .replacen("CREATE TABLE messages", "CREATE TABLE messages_rebuilt", 1);

    // Everything hung on the table by name goes with it, so it is kept first.
    let dependents: Vec<String> = conn
        .prepare(
            "SELECT sql FROM sqlite_master
              WHERE tbl_name = 'messages' AND type IN ('index', 'trigger') AND sql IS NOT NULL
              ORDER BY type, name",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let count = |conn: &Connection| -> Result<(i64, i64)> {
        Ok((
            conn.query_row("SELECT count(*) FROM messages", [], |r| r.get(0))?,
            conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })?,
        ))
    };
    let before = count(conn)?;

    conn.execute_batch(&rebuilt)?;
    conn.execute_batch("INSERT INTO messages_rebuilt SELECT * FROM messages")?;
    // The rename checks the whole schema unless told not to, and until it
    // lands every reference to `messages` names a table that is not there.
    conn.pragma_update(None, "legacy_alter_table", "ON")?;
    let renamed =
        conn.execute_batch("DROP TABLE messages; ALTER TABLE messages_rebuilt RENAME TO messages;");
    // Off again whether that worked or not. A failure here is rolled back
    // and tried at the next launch, and the switch must not outlive it.
    conn.pragma_update(None, "legacy_alter_table", "OFF")?;
    renamed?;
    for sql in &dependents {
        conn.execute_batch(sql)?;
    }

    let after = count(conn)?;
    if after != before {
        return Err(StoreError::Migration(format!(
            "rebuilding messages changed (rows, broken references) from {before:?} to {after:?}"
        )));
    }
    Ok(())
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    /// Begins writes that stand or fall together; see [`Atomic`].
    pub(crate) fn atomic(&self) -> Result<Atomic<'_>> {
        self.conn.execute_batch("SAVEPOINT petrel_atomic")?;
        Ok(Atomic {
            conn: &self.conn,
            kept: false,
        })
    }

    /// A second connection to a store that is already open.
    ///
    /// WAL lets this connection read while the writer is mid-transaction.
    /// It does not migrate: the primary connection owns the schema. Writes
    /// are refused so a SELECT helper cannot become a second writer.
    pub fn open_secondary(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        register_functions(&conn)?;
        let mode = apply_runtime_pragmas(&conn)?;
        // Only WAL lets a reader run beside the writer. On a rollback
        // journal, which is what a filesystem that refuses WAL leaves the
        // file on, a second connection would take shared locks that block
        // every commit, and the busy timeout would turn that into stalls.
        // Better no reader than that one.
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::Rejected(format!(
                "the mailbox is on a {mode} journal, not WAL; a second connection would contend with the writer"
            )));
        }
        conn.pragma_update(None, "query_only", "ON")?;
        Ok(Store {
            conn,
            deferred: None,
        })
    }

    /// Holds an uncommitted IMMEDIATE transaction while `f` runs, then
    /// rolls it back. Used to prove a secondary reader is not blocked by
    /// a writer that has reserved the file.
    #[cfg(feature = "testkit")]
    pub fn with_uncommitted_write<R>(&mut self, f: impl FnOnce() -> R) -> Result<R> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let r = f();
        drop(tx);
        Ok(r)
    }

    fn init(conn: Connection) -> Result<Self> {
        // A store a newer Petrel wrote is refused before anything is set on
        // it. Opened here, the older code would run against tables it does not
        // understand, and the file would keep the newer version number, so
        // whatever this build wrote in its own shape would never be migrated
        // on the way back up (docs/25 #91). Thunderbird refuses a newer
        // profile for the same reason.
        let ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if ver > SCHEMA_VERSION {
            return Err(StoreError::NewerSchema {
                found: ver,
                supported: SCHEMA_VERSION,
            });
        }
        register_functions(&conn)?;
        apply_runtime_pragmas(&conn)?;
        // Migrations apply in order from whatever version the file is at, so a
        // fresh database runs the baseline and then every step, and an existing
        // one runs only what it is missing. Re-running schema.sql over a
        // populated store would fail on "table already exists".
        let mut deferred = None;
        for (n, step) in MIGRATIONS {
            if ver < *n {
                // One transaction per step, with the version written inside
                // it. A crash halfway through a multi-statement migration
                // used to leave some of its columns added and the version
                // unchanged, and the next open failed on "duplicate column
                // name" for good.
                match step {
                    Step::Sql(sql) => {
                        let tx = conn.unchecked_transaction()?;
                        tx.execute_batch(sql)?;
                        tx.pragma_update(None, "user_version", *n)?;
                        tx.commit()?;
                    }
                    // A table rebuilt under foreign keys that are on is a
                    // table emptied first: dropping the old one deletes every
                    // row that points at it, down the cascades. They go off
                    // for the step, outside its transaction, where alone the
                    // pragma takes effect, and come back on whatever happened.
                    Step::Rebuild(rebuild) => {
                        conn.pragma_update(None, "foreign_keys", "OFF")?;
                        let done = (|| -> Result<()> {
                            let tx = conn.unchecked_transaction()?;
                            rebuild(&tx)?;
                            tx.pragma_update(None, "user_version", *n)?;
                            tx.commit()?;
                            Ok(())
                        })();
                        conn.pragma_update(None, "foreign_keys", "ON")?;
                        // A rebuild improves the store; it is not needed to
                        // open it. One that cannot finish (a disk too full
                        // for the copy) has been rolled back, and is tried
                        // again at the next open rather than keeping the app
                        // from starting. The steps after it wait with it:
                        // they come in order.
                        if let Err(e) = done {
                            deferred = Some(format!("step {n}: {e}"));
                            break;
                        }
                    }
                }
            }
        }
        if ver < SCHEMA_VERSION {
            conn.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES ('extractor_version', ?1)",
                params![EXTRACTOR_VERSION.to_string()],
            )?;
        }
        Ok(Store { conn, deferred })
    }

    /// The schema step that could not finish at open, if one could not, and
    /// why. The store works without it and tries again at the next open;
    /// this is for saying so in the log.
    pub fn deferred_step(&self) -> Option<&str> {
        self.deferred.as_deref()
    }

    /// The account the window is showing.
    ///
    /// One at a time, by design: a merged inbox is the single largest source
    /// of send-from-the-wrong-address mistakes, and scoping removes the risk
    /// rather than mitigating it. The choice is remembered in settings, and
    /// falls back to the first account when there is no choice yet or the
    /// chosen one has been removed — so every caller that used to read "the
    /// first account" now reads "the active account" and nothing else changes.
    pub fn active_account(&self) -> Result<Option<i64>> {
        let chosen: Option<i64> = self
            .conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'active_account'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|v| v.parse().ok());
        if let Some(id) = chosen {
            let exists: bool = self
                .conn
                .query_row("SELECT 1 FROM accounts WHERE id = ?1", [id], |_| Ok(()))
                .optional()?
                .is_some();
            if exists {
                return Ok(Some(id));
            }
        }
        self.first_account()
    }

    /// Makes an account the one the window shows.
    pub fn set_active_account(&self, account_id: i64) -> Result<()> {
        self.set_setting("active_account", &account_id.to_string())
    }

    /// Every account, oldest first — the order the switcher numbers them in.
    pub fn account_ids(&self) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare("SELECT id FROM accounts ORDER BY id")?;
        let ids = stmt
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<i64>, _>>()?;
        Ok(ids)
    }

    /// The first account row, if the store has been used before.
    ///
    /// Only the fallback for `active_account` and the seam onboarding uses to
    /// find the environment-driven row. Everything that shows or acts on mail
    /// wants `active_account`.
    pub fn first_account(&self) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT id FROM accounts ORDER BY id LIMIT 1", [], |r| {
                r.get(0)
            })
            .ok())
    }

    /// Creates an account with its server settings. The password is not
    /// here and never will be: it goes to the OS keychain, keyed by this id.
    pub fn add_account(
        &self,
        kind: &str,
        email: &str,
        display_name: &str,
        servers: &AccountServers,
    ) -> Result<i64> {
        let json = serde_json::to_string(servers).unwrap_or_else(|_| "{}".into());
        let colour = self.next_account_colour()?;
        self.conn.execute(
            "INSERT INTO accounts(kind, email, display_name, settings_json, color)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![kind, email, display_name, json, colour],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Gives an existing account its server settings — the adoption path for
    /// a row that was created from environment variables before onboarding
    /// existed and so has none.
    pub fn set_account_servers(&self, account_id: i64, servers: &AccountServers) -> Result<()> {
        let json = serde_json::to_string(servers).unwrap_or_else(|_| "{}".into());
        self.conn.execute(
            "UPDATE accounts SET settings_json = ?2 WHERE id = ?1",
            params![account_id, json],
        )?;
        Ok(())
    }

    /// An account's server settings, if it has been set up with any. The
    /// row the environment variables created has none, which is how the
    /// caller tells the two apart.
    pub fn account_servers(&self, account_id: i64) -> Result<Option<AccountServers>> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT settings_json FROM accounts WHERE id = ?1",
                [account_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json.and_then(|j| serde_json::from_str::<AccountServers>(&j).ok()))
    }

    /// Removes an account and everything it holds.
    ///
    /// The foreign keys cascade from `accounts`, so messages, folders, tags
    /// and placements go with the row. Blobs are not touched here: they are
    /// content-addressed and may be shared, and the blob GC reclaims what
    /// nothing references any more.
    pub fn remove_account(&self, account_id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM accounts WHERE id = ?1", [account_id])?;
        Ok(())
    }

    pub fn ensure_test_account(&self) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO accounts(kind, email) VALUES ('imap', 'test@example.com')",
            [],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Ingests a real message: raw bytes to blob, parsed view to the database.
    ///
    /// Ordering is deliberate — the blob is written **first**, so a failure
    /// midway leaves at most an unreferenced blob (which GC reclaims), never a
    /// row pointing at bytes that aren't there. The reverse order would mean a
    /// message that exists in the index but cannot be opened.
    ///
    /// Idempotent per (account, Message-ID): re-ingesting the same message —
    /// which happens constantly, since a resync re-fetches — updates rather
    /// than duplicating.
    /// Ingests a message the server holds as a *second copy* of one already
    /// stored — same Message-ID, different UID, both live. Dedupe would fold
    /// it into the first and throw its content away; a draft edited into two
    /// drafts, or a double-delivered message, is two rows on the server and
    /// stays two rows here. The dedupe key is suffixed with the UID so later
    /// refetches of the same copy still land on this row.
    pub fn ingest_raw_second_copy(
        &mut self,
        blobs: &crate::blob::BlobStore,
        account_id: i64,
        folder_id: Option<i64>,
        uid: u32,
        raw: &[u8],
    ) -> Result<Ingested> {
        self.ingest_raw_keyed(blobs, account_id, folder_id, Some(uid), raw, Some(uid))
    }

    pub fn ingest_raw(
        &mut self,
        blobs: &crate::blob::BlobStore,
        account_id: i64,
        folder_id: Option<i64>,
        uid: Option<u32>,
        raw: &[u8],
    ) -> Result<Ingested> {
        self.ingest_raw_keyed(blobs, account_id, folder_id, uid, raw, None)
    }

    fn ingest_raw_keyed(
        &mut self,
        blobs: &crate::blob::BlobStore,
        account_id: i64,
        folder_id: Option<i64>,
        uid: Option<u32>,
        raw: &[u8],
        copy_suffix: Option<u32>,
    ) -> Result<Ingested> {
        let (hash, blob_size) = blobs
            .write(raw)
            .map_err(|e| StoreError::Ingest(format!("blob write failed: {e}")))?;

        let parsed = petrel_mime::parse_message(raw)
            .ok_or_else(|| StoreError::Ingest("unparseable message".into()))?;

        let index_text = parsed.index_text();
        let snippet = preview_of(&index_text);
        let attachment_names = parsed
            .attachments
            .iter()
            .filter_map(|a| a.filename.clone())
            .collect::<Vec<_>>()
            .join(" ");
        let addrs_text = parsed
            .addresses()
            .iter()
            .map(|(_, addr, name)| match name {
                Some(n) => format!("{n} {addr}"),
                None => addr.clone(),
            })
            .collect::<Vec<_>>()
            .join(" ");

        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO blobs(hash, kind, size) VALUES (?1, 'raw', ?2)",
            params![hash, blob_size as i64],
        )?;
        // These bytes are already stored, but the file under their hash is
        // not the size it was written at: damaged, truncated or replaced since
        // — a disk error, a restore without its blobs. `write` leaves any file
        // already there alone, so the same bytes fetched again never mended
        // it; they do now (docs/25 review). Free on the ordinary path: the
        // size is what `write` just read, and a mismatch is rare enough that
        // reading the file to be sure costs nothing anyone will notice.
        let recorded: Option<i64> = tx
            .query_row(
                "SELECT size FROM blobs WHERE hash = ?1",
                params![hash],
                |r| r.get(0),
            )
            .optional()?;
        if recorded.is_some_and(|size| size != blob_size as i64) {
            blobs
                .repair(raw)
                .map_err(|e| StoreError::Ingest(format!("blob repair failed: {e}")))?;
        }

        // Message-ID is the dedupe key; without one, fall back to the blob hash
        // so a broken message still can't multiply on every resync.
        let bare_key = parsed
            .message_id
            .clone()
            .unwrap_or_else(|| format!("blake3:{hash}"));

        let row_for = |key: &str| -> Option<i64> {
            tx.query_row(
                "SELECT id FROM messages WHERE account_id = ?1 AND message_id_hdr = ?2",
                params![account_id, key],
                |r| r.get(0),
            )
            .ok()
        };
        // A row the composer owns — a draft being written here, or post
        // waiting in the outbox — is its own authority for what it says. Its
        // pushed copy comes back through ordinary folder sync and lands here
        // by Message-ID, and taking that copy's subject and recipients for the
        // row's own reverted every edit made since the push: a Send Later went
        // to the recipient who had been removed, under the subject that had
        // been replaced. From such a copy the row takes what describes the
        // copy itself — its bytes, where it sits, the conversation its
        // references name — and nothing the composer writes. A revision saved
        // by another client arrives as a second copy and is offered as a
        // conflict instead (`draft_conflict`). `Some` holds the row's own
        // subject, which threading reads in place of the copy's.
        let composer_subject_of = |id: Option<i64>| -> Result<Option<String>> {
            Ok(match id {
                Some(id) => tx
                    .query_row(
                        &format!(
                            "SELECT coalesce(m.subject, '') FROM messages m
                              WHERE m.id = ?1 AND NOT ({})",
                            folders::NOT_DRAFT_OR_OUTBOX
                        ),
                        params![id],
                        |r| r.get(0),
                    )
                    .optional()?,
                None => None,
            })
        };
        // The bytes a live row stands on, when they are other than these. A
        // row with no bytes of its own, or one Petrel had thrown away, has
        // nothing to keep, and takes what the server holds now.
        let other_bytes_of = |id: i64| -> Result<Option<String>> {
            let (stored, live): (Option<String>, bool) = tx.query_row(
                "SELECT blob_hash, deleted_at_ms IS NULL FROM messages WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok(stored.filter(|s| live && *s != hash))
        };
        let role_of_arrival = match folder_id {
            Some(fid) => tx
                .query_row(
                    "SELECT coalesce(role, '') FROM folders WHERE id = ?1",
                    params![fid],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .unwrap_or_default(),
            None => String::new(),
        };

        // A Message-ID is no secret: the sender, every co-recipient, anyone the
        // thread reached and every list archive knows it, and so does everyone
        // a message of yours was sent to. Two messages under one Message-ID
        // are told apart by what they say, never by which arrived first (docs/25
        // #78). Rewriting the stored row let anyone who had seen an invoice
        // change its bank details in place; keeping whichever came first let a
        // forgery fetched before the real invoice — the newest mail is fetched
        // first and older folders backfilled after — stand in for it, and hid
        // a sender's new message behind its old one.
        //
        // So: the same message seen twice (sent to yourself, delivered under an
        // alias, fetched again with other trace headers) is one row, and the
        // arrival adds where it is filed. A different message is a row of its
        // own under a key made from its content, `<id>::b-<identity>`: new
        // mail, with its own words, flags and conversation, and the key any
        // later fetch of it, in any folder, finds again.
        //
        // The identity is worked out only here, where a live row shares the
        // Message-ID and holds other bytes; the same bytes are the same message
        // without asking. See `petrel_mime::feed_identity` for what it reads.
        let mut arrival_identity: Option<Option<(String, bool)>> = None;
        let mut arrival = || -> Option<(String, bool)> {
            arrival_identity
                .get_or_insert_with(|| content_identity(raw))
                .clone()
        };
        // A stored row's identity, from its own bytes. `Err` when its bytes
        // cannot be read: then there is nothing to keep, as with no bytes.
        let stored_identity =
            |stored_hash: &str| -> std::result::Result<Option<(String, bool)>, ()> {
                let bytes = blobs.read(stored_hash).map_err(|_| ())?;
                Ok(content_identity(&bytes))
            };
        let content_key = |identity: Option<&(String, bool)>| -> String {
            let digest = identity.map_or(hash.as_str(), |(d, _)| d.as_str());
            format!("{bare_key}::b-{}", &digest[..16.min(digest.len())])
        };
        // The sender's own copy is the authoritative version of their own
        // message, and only their own clients write to Sent: arriving there
        // with blind copies the stored copy lacks, it is what the row shows.
        let into_sent = role_of_arrival == "sent";

        let mut key = bare_key.clone();
        // Bytes a row already holds are that row, whatever its key says. A
        // content key is a digest of what the parser read, so a parser change
        // moves it, and the next fetch of the same message, looked up by the
        // new digest, became a second row announced as new mail (docs/25
        // review). The bytes do not move. Checked before anything compares
        // identities; a row Petrel had thrown away counts too, so a fetch
        // after a renumbering brings back the row it was, not another. Not a
        // row whose copy in this folder is another UID: that is a second copy
        // on the server, which the paths below keep apart.
        let same_bytes: Option<(i64, String)> = {
            let mut stmt = tx.prepare_cached(SAME_BYTES)?;
            let rows = stmt.query_map(
                params![account_id, hash, folder_id, uid.map(i64::from), bare_key],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)),
            )?;
            let mut found = None;
            for row in rows {
                let (id, row_key) = row?;
                let Some(row_key) = row_key else { continue };
                let ours = row_key == bare_key
                    || row_key.strip_prefix(bare_key.as_str()).is_some_and(|rest| {
                        rest.starts_with("::b-") || rest.starts_with("::copy-")
                    });
                if ours {
                    found = Some((id, row_key));
                    break;
                }
            }
            found
        };
        let found_by_bytes = same_bytes.is_some();
        if let Some((_, row_key)) = &same_bytes {
            key = row_key.clone();
        }
        // The reconcile's second copy: the bare row holds another UID in this
        // folder. A different message gets the key the ordinary fetch gives
        // it, so whichever meets it first, later fetches land on one row; the
        // same message twice in one folder keeps the UID's key, since one row
        // cannot hold two numbers in one folder. A composer's row keeps its
        // second copies as they were: they are how `draft_conflict` sees
        // another client's revision of a draft.
        if let Some(n) = copy_suffix
            && !found_by_bytes
        {
            key = format!("{bare_key}::copy-{n}");
            if let Some(bare_row) = row_for(&bare_key)
                && composer_subject_of(Some(bare_row))?.is_none()
                && let Some(stored_hash) = other_bytes_of(bare_row)?
            {
                let stored = stored_identity(&stored_hash).ok().flatten();
                let arriving = arrival();
                let same = matches!((&stored, &arriving), (Some((s, _)), Some((a, _))) if s == a);
                if !same {
                    key = content_key(arriving.as_ref());
                }
            }
        }

        let mut existing = match &same_bytes {
            Some((id, _)) => Some(*id),
            None => row_for(&key),
        };
        // The row under the bare key is gone or holds nothing, but the message
        // arriving already has a row of its own: it lands there, rather than
        // reviving the thrown-away row as a second copy of it.
        if copy_suffix.is_none() && !found_by_bytes {
            let empty = match existing {
                None => true,
                Some(id) => tx.query_row(
                    "SELECT deleted_at_ms IS NOT NULL OR blob_hash IS NULL FROM messages WHERE id = ?1",
                    params![id],
                    |r| r.get::<_, bool>(0),
                )?,
            };
            let has_content_rows = empty
                && tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM messages
                          WHERE account_id = ?1 AND message_id_hdr >= ?2 AND message_id_hdr < ?3
                            AND deleted_at_ms IS NULL)",
                    params![
                        account_id,
                        format!("{bare_key}::b-"),
                        format!("{bare_key}::b.")
                    ],
                    |r| r.get::<_, bool>(0),
                )?;
            if has_content_rows {
                let own = content_key(arrival().as_ref());
                if let Some(row) = row_for(&own) {
                    key = own;
                    existing = Some(row);
                }
            }
        }
        let mut composer_subject = composer_subject_of(existing)?;

        // Whether the stored row keeps its content and the arrival adds only
        // its placement.
        let mut stored_wins = false;
        if let Some(id) = existing
            && composer_subject.is_none()
            && let Some(stored_hash) = other_bytes_of(id)?
        {
            // Drafts are the exception IMAP has: a draft written on another
            // device is saved again under the same Message-ID, and the newer
            // copy is the draft. That holds only where the stored row is a
            // draft itself; anything else filed into Drafts — by a filter
            // rule, or plus-address delivery — is judged like any arrival.
            let replaces_a_draft = role_of_arrival == "drafts"
                && tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM placements p JOIN folders f ON f.id = p.folder_id
                                     WHERE p.message_id = ?1 AND f.role = 'drafts')
                         OR (SELECT flags & ?2 FROM messages WHERE id = ?1) != 0",
                    params![id, flags::DRAFT],
                    |r| r.get::<_, bool>(0),
                )?;
            if !replaces_a_draft {
                let arriving = arrival();
                // Bytes that can no longer be read compare with nothing, so
                // nothing is assumed: the arrival is another message, kept on
                // a row of its own. Taking it for the same message let any
                // arrival under the Message-ID replace a message whose file a
                // disk error or a bad restore had damaged (docs/25 review).
                // The same bytes never come here: they are the plain path
                // below, which also mends the file.
                let stored = stored_identity(&stored_hash).ok().flatten();
                let same = matches!((&stored, &arriving), (Some((s, _)), Some((a, _))) if s == a);
                let arrival_bcc = arriving.as_ref().is_some_and(|(_, bcc)| *bcc);
                // Whether the arrival is the sender's own copy of a message the
                // row holds without its blind copies: the first copy of it to
                // reach Sent. Never over a Sent copy the row already has. A
                // filter rule or a plus-address delivery can put a copy in
                // Sent too, and one that adds only a Bcc line is the same
                // message by every field the identity reads (docs/25 review).
                let adopts_bcc = |row: i64, row_bcc: Option<bool>| -> Result<bool> {
                    if !(into_sent && arrival_bcc && row_bcc == Some(false)) {
                        return Ok(false);
                    }
                    let in_sent: bool = tx.query_row(
                        "SELECT EXISTS (SELECT 1 FROM placements p JOIN folders f ON f.id = p.folder_id
                                         WHERE p.message_id = ?1 AND f.role = 'sent')",
                        params![row],
                        |r| r.get(0),
                    )?;
                    Ok(!in_sent)
                };
                // The same message delivered a second time into a folder where
                // its row already holds another UID: two messages on the
                // server, kept as two rows, under the row's key and the UID.
                // One row cannot hold two numbers in one folder, and folding
                // them moved its number back and forth — for the plain row
                // (round one) and for a row under a content key (docs/25
                // review) alike.
                let second_delivery = |row: i64, row_key: &str| -> Result<Option<String>> {
                    let (Some(fid), Some(u)) = (folder_id, uid) else {
                        return Ok(None);
                    };
                    if row_key.contains("::copy-") {
                        return Ok(None);
                    }
                    let held: Option<i64> = tx
                        .query_row(
                            "SELECT uid FROM placements WHERE message_id = ?1 AND folder_id = ?2",
                            params![row, fid],
                            |r| r.get::<_, Option<i64>>(0),
                        )
                        .optional()?
                        .flatten();
                    Ok(held
                        .filter(|h| *h != i64::from(u))
                        .map(|_| format!("{row_key}::copy-{u}")))
                };
                // The row the arrival is the same message as, holding other
                // bytes: it keeps them, unless this is its second delivery
                // into the folder, or the first Sent copy with the blind
                // copies the row lacks.
                let settle = |row: i64,
                              row_key: String,
                              row_bcc: Option<bool>,
                              key: &mut String,
                              existing: &mut Option<i64>,
                              composer_subject: &mut Option<String>|
                 -> Result<bool> {
                    match second_delivery(row, &row_key)? {
                        Some(copy_key) => {
                            *key = copy_key;
                            *existing = row_for(key);
                            *composer_subject = composer_subject_of(*existing)?;
                            match *existing {
                                Some(copy) if composer_subject.is_none() => {
                                    match other_bytes_of(copy)? {
                                        Some(copy_hash) => {
                                            let copy_bcc = stored_identity(&copy_hash)
                                                .ok()
                                                .flatten()
                                                .map(|(_, b)| b);
                                            Ok(!adopts_bcc(copy, copy_bcc)?)
                                        }
                                        None => Ok(false),
                                    }
                                }
                                _ => Ok(false),
                            }
                        }
                        None => {
                            *key = row_key;
                            Ok(!adopts_bcc(row, row_bcc)?)
                        }
                    }
                };
                if same {
                    let row_bcc = stored.as_ref().map(|(_, b)| *b);
                    let row_key = key.clone();
                    stored_wins = settle(
                        id,
                        row_key,
                        row_bcc,
                        &mut key,
                        &mut existing,
                        &mut composer_subject,
                    )?;
                } else {
                    key = content_key(arriving.as_ref());
                    existing = row_for(&key);
                    composer_subject = composer_subject_of(existing)?;
                    if let Some(own) = existing
                        && composer_subject.is_none()
                        && let Some(own_hash) = other_bytes_of(own)?
                    {
                        // The same message as the row its content names,
                        // fetched as other bytes.
                        let own_bcc = stored_identity(&own_hash).ok().flatten().map(|(_, b)| b);
                        let row_key = key.clone();
                        stored_wins = settle(
                            own,
                            row_key,
                            own_bcc,
                            &mut key,
                            &mut existing,
                            &mut composer_subject,
                        )?;
                    }
                }
            }
        }
        let dedupe_key = key;
        let composer_owned = composer_subject.is_some();
        let date_ms = parsed.date_ms.unwrap_or(0);
        let id = match existing {
            Some(id) if stored_wins => id,
            Some(id) if composer_owned => {
                tx.execute(
                    "UPDATE messages SET blob_hash = ?2, blob_kind = 'raw', size = ?3,
                        has_attachments = ?4, deleted_at_ms = NULL
                     WHERE id = ?1",
                    params![id, hash, raw.len() as i64, !parsed.attachments.is_empty()],
                )?;
                tx.execute("DELETE FROM attachments WHERE message_id = ?1", params![id])?;
                tx.execute(
                    "DELETE FROM message_refs WHERE message_id = ?1",
                    params![id],
                )?;
                id
            }
            Some(id) => {
                // `deleted_at_ms` cleared: the server just handed this
                // message back, so whatever tombstoned it — a folder pruned
                // from the survey, a deletion seen elsewhere — is no longer
                // true. A folder renamed on another device used to land here
                // with the tombstone intact, invisible in every view and in
                // search until GC purged it thirty days later. The search row
                // is rewritten below with the rest.
                tx.execute(
                    "UPDATE messages SET blob_hash = ?2, blob_kind = 'raw', date_ms = ?3,
                        from_addr = ?4, from_display = ?5, subject = ?6, snippet = ?7,
                        size = ?8, has_attachments = ?9, deleted_at_ms = NULL
                     WHERE id = ?1",
                    params![
                        id,
                        hash,
                        date_ms,
                        parsed.from_addr,
                        parsed.from_display,
                        parsed.subject,
                        snippet,
                        raw.len() as i64,
                        !parsed.attachments.is_empty()
                    ],
                )?;
                tx.execute(
                    "DELETE FROM message_addresses WHERE message_id = ?1",
                    params![id],
                )?;
                tx.execute("DELETE FROM attachments WHERE message_id = ?1", params![id])?;
                tx.execute(
                    "DELETE FROM message_refs WHERE message_id = ?1",
                    params![id],
                )?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO messages(account_id, blob_hash, blob_kind, date_ms, from_addr,
                        from_display, subject, snippet, size, message_id_hdr, has_attachments)
                     VALUES (?1, ?2, 'raw', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        account_id,
                        hash,
                        date_ms,
                        parsed.from_addr,
                        parsed.from_display,
                        parsed.subject,
                        snippet,
                        raw.len() as i64,
                        dedupe_key,
                        !parsed.attachments.is_empty()
                    ],
                )?;
                tx.last_insert_rowid()
            }
        };

        {
            if !composer_owned && !stored_wins {
                let mut ins_addr = tx.prepare_cached(
                    "INSERT INTO message_addresses(message_id, role, addr_norm, display)
                     VALUES (?1, ?2, ?3, ?4)",
                )?;
                for (role, addr, name) in parsed.addresses() {
                    ins_addr.execute(params![id, role, addr, name])?;
                }
            }

            if !stored_wins {
                let mut ins_att = tx.prepare_cached(
                    "INSERT INTO attachments(message_id, part_id, filename, mime, size)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )?;
                for (i, a) in parsed.attachments.iter().enumerate() {
                    ins_att.execute(params![
                        id,
                        i as i64,
                        a.filename,
                        a.content_type,
                        a.size as i64
                    ])?;
                }
            }

            if let Some(fid) = folder_id {
                // Not while local triage is still queued. A resync that re-files
                // an archived conversation back into the inbox undoes the user's
                // work on the next launch, long after they did it — which reads
                // as "archiving does not stick" rather than as a sync bug.
                let pending: i64 = tx.query_row(
                    "SELECT EXISTS (
                       SELECT 1 FROM action_messages am
                       JOIN actions a ON a.id = am.action_id
                       WHERE am.message_id = ?1 AND a.state = 'queued'
                     )",
                    params![id],
                    |r| r.get(0),
                )?;
                if pending == 0 {
                    tx.execute(
                        "INSERT OR REPLACE INTO placements(message_id, folder_id, uid) VALUES (?1, ?2, ?3)",
                        params![id, fid, uid],
                    )?;
                }
            }
        }

        let subject = match &composer_subject {
            Some(own) => own.as_str(),
            None => parsed.subject.as_deref().unwrap_or(""),
        };
        let subject_norm = crate::threading::normalize_subject(subject);
        // The nearest ancestors, and no more of them. References grows by one
        // id per reply and nothing trims it: a long-running list thread
        // arrived carrying 32,771 of them, and the ancestor lookup binds one
        // variable per reference — past SQLite's limit of 32,766, so the
        // whole message failed to ingest and was refetched forever. The tail
        // is the part that threads, because that is where the parent is.
        let references =
            &parsed.references[parsed.references.len().saturating_sub(MAX_REFERENCES)..];
        // A message that kept its own words keeps its own conversation too:
        // the newcomer's References are a stranger's, and could move it into
        // any thread its sender liked.
        if !stored_wins {
            assign_thread(
                &tx,
                account_id,
                id,
                parsed.message_id.as_deref(),
                references,
                subject,
                &subject_norm,
                date_ms,
            )?;
        }

        // Same transaction as the message row: the anti-drift invariant. A
        // row the composer owns keeps the entry its last save wrote, which is
        // what it says; the copy's text is what it said at the push. One that
        // kept its own words keeps the entry that says them.
        if stored_wins {
            // Nothing to write: its entry already says what it says.
        } else if !composer_owned {
            tx.execute(
                "INSERT INTO fts_content(message_id, subject, body_text, addrs, attachment_names)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(message_id) DO UPDATE SET
                    subject = excluded.subject, body_text = excluded.body_text,
                    addrs = excluded.addrs, attachment_names = excluded.attachment_names",
                params![
                    id,
                    parsed.subject.clone().unwrap_or_default(),
                    index_text,
                    addrs_text,
                    attachment_names
                ],
            )?;
        } else {
            // Unless it has none. Deleting forever takes the entry with the
            // tombstone, and a copy landing after that — the drain's expunge
            // racing a watched folder's fetch — makes the row live again, and
            // live with no entry is drift nothing repairs: the re-extraction
            // walk leaves these rows alone. Rebuilt from what the row says,
            // as its saves write it.
            tx.execute(
                "INSERT INTO fts_content(message_id, subject, body_text, addrs, attachment_names)
                 SELECT m.id, coalesce(m.subject, ''), coalesce(m.draft_body, ''),
                        coalesce((SELECT group_concat(a.addr_norm, ' ')
                                    FROM message_addresses a
                                   WHERE a.message_id = m.id AND a.role IN ('to', 'cc')), ''),
                        ''
                   FROM messages m WHERE m.id = ?1
                 ON CONFLICT(message_id) DO NOTHING",
                params![id],
            )?;
        }
        // The bytes the row stands on, which for a row that kept its own are
        // not the newcomer's: those are left to the blob GC.
        let blob_hash = if stored_wins {
            tx.query_row(
                "SELECT blob_hash FROM messages WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )?
        } else {
            hash
        };
        tx.commit()?;

        Ok(Ingested {
            message_id: id,
            blob_hash,
            was_new: existing.is_none(),
        })
    }

    /// Inserts a batch in one transaction: message row, address rows, and the
    /// searchable text — the anti-drift invariant lives here.
    pub fn insert_messages(&mut self, msgs: &[NewMessage]) -> Result<Vec<i64>> {
        let tx = self.conn.transaction()?;
        let mut ids = Vec::with_capacity(msgs.len());
        {
            let mut ins_msg = tx.prepare_cached(
                "INSERT INTO messages(account_id, date_ms, from_addr, from_display, subject, snippet)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let mut ins_addr = tx.prepare_cached(
                "INSERT INTO message_addresses(message_id, role, addr_norm, display)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            let mut ins_fts = tx.prepare_cached(
                "INSERT INTO fts_content(message_id, subject, body_text, addrs, attachment_names)
                 VALUES (?1, ?2, ?3, ?4, '')",
            )?;
            for m in msgs {
                let snippet: String = m.body_text.chars().take(120).collect();
                ins_msg.execute(params![
                    m.account_id,
                    m.date_ms,
                    m.from_addr,
                    m.from_display,
                    m.subject,
                    snippet
                ])?;
                let id = tx.last_insert_rowid();
                ins_addr.execute(params![
                    id,
                    "from",
                    m.from_addr.to_lowercase(),
                    m.from_display
                ])?;
                ins_addr.execute(params![id, "to", m.to_addr.to_lowercase(), ""])?;
                let addrs = format!("{} {} {}", m.from_addr, m.from_display, m.to_addr);
                ins_fts.execute(params![id, m.subject, m.body_text, addrs])?;
                ids.push(id);
            }
        }
        tx.commit()?;
        Ok(ids)
    }

    /// How the indexed text is derived. Bumped when that changes.
    ///
    /// The index is built once, when a message arrives, so an improvement to
    /// extraction reaches only new mail — everything already held keeps
    /// whatever the old code produced. This is the version that says otherwise.
    ///
    /// 13: a body labelled `us-ascii` whose bytes are UTF-8 is read as UTF-8.
    /// It was read as windows-1252, so `café` was indexed as `cafÃ©` and a
    /// search for the word missed it.
    /// 12: a body with no charset, or with `us-ascii`, is read as ISO-2022-JP
    /// when the bytes carry that encoding's designators. Japanese mail that
    /// omitted Content-Type was indexed as the escape sequences themselves.
    /// 11: Bcc is read, so Sent mail stored before it shows its blind copies
    /// and is found by their addresses (docs/26 #185); and an HTML-only
    /// message in a charset decoded here is indexed by its words, not its
    /// markup (docs/24 #18).
    /// 10: a charset the Encoding Standard cannot place is no longer read as
    /// UTF-8 and replaced. That covers the vendor names Windows mailers send,
    /// CP932 for Japanese, CP949 and UHC for Korean, CP936 and CP950 for
    /// Chinese, which are exact aliases of tables already shipped; UTF-7,
    /// which the Standard dropped; and every remaining unplaceable name, which
    /// now reads as windows-1252 when the bytes are not UTF-8 rather than
    /// losing them to U+FFFD. Latin-1 text under such a label was the common
    /// casualty and now arrives correct. 9: ISO-2022-KR, ISO-2022-CN and HZ-GB-2312
    /// decode to text rather than to the single U+FFFD the Encoding Standard
    /// answers them with, so mail held in them has a subject and a body again
    /// instead of one replacement character. 8 was the ISO-2022-JP join:
    /// self-contained encoded-words were concatenated and encoding_rs inserted
    /// U+FFFD at every `ESC ( B ESC $ B`. A row the extractor now agrees with
    /// is still not written, so a store with none of this costs the read and
    /// no database pages.
    pub const EXTRACTION_VERSION: i64 = 13;

    /// The blob backing a message, for the reading pane to fetch and render.
    /// Who sent a message and when — the two facts an attribution line needs.
    pub fn message_header(&self, message_id: i64) -> Result<Option<(String, i64)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT coalesce(nullif(from_display, ''), coalesce(from_addr, '')), date_ms
                 FROM messages WHERE id = ?1",
                params![message_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn blob_hash_for(&self, message_id: i64) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT blob_hash FROM messages WHERE id = ?1")?;
        let hash = stmt
            .query_row(params![message_id], |r| r.get::<_, Option<String>>(0))
            .ok()
            .flatten();
        Ok(hash)
    }

    /// Every stored preference, as a map. Read once at start-up rather than
    /// queried per key: there are a few dozen of them and they are all wanted.
    /// Every account, with the counts and folder mapping the settings pane shows.
    pub fn accounts(&self) -> Result<Vec<AccountSummary>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT a.id, a.kind, a.email, coalesce(a.display_name,''),
                    coalesce(a.color,''), a.local_archive,
                    (SELECT count(*) FROM messages m
                      WHERE m.account_id = a.id AND m.deleted_at_ms IS NULL),
                    -- The inbox's unread, because that is the number every
                    -- other surface shows. Counting unread *anywhere* had the
                    -- switcher announce seven for an account whose inbox said
                    -- zero — old newsletters filed unread into the archive,
                    -- true but useless, and disagreeing with the pane below.
                    --
                    -- Conversations, not messages, and snoozed mail left out:
                    -- the rail beside the Inbox counts that way, the list
                    -- shows conversations, and two badges for the same
                    -- mailbox that disagree are one badge that is wrong. An
                    -- account with a three-message unread thread said 3 in
                    -- the switcher and 1 beside the mailbox it came from.
                    (SELECT count(*) FROM (
                       SELECT coalesce(m.thread_id, -m.id) AS tid
                         FROM messages m
                        WHERE m.account_id = a.id AND m.deleted_at_ms IS NULL
                          AND m.flags & 1 = 0
                          AND (m.snoozed_until_ms IS NULL
                               OR m.snoozed_until_ms <= (strftime('%s','now') * 1000))
                          AND EXISTS (SELECT 1 FROM placements p
                                      JOIN folders f ON f.id = p.folder_id
                                      WHERE p.message_id = m.id AND f.role = 'inbox')
                          AND NOT EXISTS (SELECT 1 FROM placements p
                                          JOIN folders f ON f.id = p.folder_id
                                          WHERE p.message_id = m.id
                                            AND f.role IN ('spam','trash'))
                        GROUP BY tid)),
                    (SELECT max(m.date_ms) FROM messages m
                      WHERE m.account_id = a.id AND m.deleted_at_ms IS NULL)
             FROM accounts a ORDER BY a.id",
        )?;
        let rows: Vec<AccountSummary> = stmt
            .query_map([], |r| {
                Ok(AccountSummary {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    email: r.get(2)?,
                    display_name: r.get(3)?,
                    color: r.get(4)?,
                    local_archive: r.get::<_, i64>(5)? != 0,
                    message_count: r.get(6)?,
                    unread_count: r.get(7)?,
                    newest_ms: r.get(8)?,
                    folders: Vec::new(),
                    active: false,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut out = Vec::with_capacity(rows.len());
        for mut a in rows {
            let mut f = self.conn.prepare_cached(
                "SELECT coalesce(role,''), path FROM folders
                 WHERE account_id = ?1 AND role IS NOT NULL AND role <> ''
                 ORDER BY role",
            )?;
            a.folders = f
                .query_map(params![a.id], |r| {
                    Ok(FolderMapping {
                        role: r.get(0)?,
                        path: r.get(1)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            out.push(a);
        }
        let active = self.active_account()?;
        for a in &mut out {
            a.active = Some(a.id) == active;
        }
        Ok(out)
    }

    /// The colours an account can wear, in the order they are handed out.
    /// The same six the Settings pane offers, so an assigned colour is always
    /// one the person could have chosen — and can change to any other.
    pub const ACCOUNT_COLOURS: [&'static str; 6] = [
        "#0E7C86", "#9A6B1F", "#6B7F87", "#3B6EA5", "#6B5CA5", "#5E7C4A",
    ];

    /// The first palette colour no other account is wearing.
    ///
    /// Two accounts with the same colour are indistinguishable in the
    /// switcher, which is the one place the colour exists to be read. With
    /// more accounts than colours it wraps, which is the least bad answer.
    pub fn next_account_colour(&self) -> Result<&'static str> {
        let mut stmt = self
            .conn
            .prepare("SELECT coalesce(color,'') FROM accounts")?;
        let used: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Self::ACCOUNT_COLOURS
            .iter()
            .find(|c| !used.iter().any(|u| u.eq_ignore_ascii_case(c)))
            .copied()
            .unwrap_or(Self::ACCOUNT_COLOURS[used.len() % Self::ACCOUNT_COLOURS.len()]))
    }

    /// Gives an account a colour if it has none — the rows made before
    /// colours were assigned, and the one the environment makes.
    pub fn ensure_account_colour(&self, account_id: i64) -> Result<()> {
        let has: Option<String> = self
            .conn
            .query_row(
                "SELECT color FROM accounts WHERE id = ?1",
                [account_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        if has.as_deref().unwrap_or("").is_empty() {
            let c = self.next_account_colour()?;
            self.set_account_color(account_id, c)?;
        }
        Ok(())
    }

    pub fn set_account_color(&self, account_id: i64, color: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE accounts SET color = ?2 WHERE id = ?1",
            params![account_id, color],
        )?;
        Ok(())
    }

    /// The account's rules, in run order.
    pub fn rules_for_account(&self, account_id: i64) -> Result<Vec<crate::rules::Rule>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, position, enabled, name, conditions_json, actions_json
             FROM rules WHERE account_id = ?1 ORDER BY position, id",
        )?;
        let rows = stmt.query_map(params![account_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)? != 0,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, position, enabled, name, conds, acts) = row?;
            out.push(crate::rules::Rule {
                id,
                position,
                enabled,
                name,
                conditions: serde_json::from_str(&conds).unwrap_or_default(),
                actions: serde_json::from_str(&acts).unwrap_or_default(),
            });
        }
        Ok(out)
    }

    /// Creates or updates a rule. New rules land at the end of the order.
    pub fn save_rule(
        &mut self,
        account_id: i64,
        rule_id: Option<i64>,
        name: &str,
        enabled: bool,
        conditions: &[crate::rules::Condition],
        actions: &crate::rules::Actions,
    ) -> Result<i64> {
        let conds = serde_json::to_string(conditions).unwrap_or_else(|_| "[]".into());
        let acts = serde_json::to_string(actions).unwrap_or_else(|_| "{}".into());
        match rule_id {
            Some(id) => {
                self.conn.execute(
                    "UPDATE rules SET name = ?2, enabled = ?3, conditions_json = ?4,
                            actions_json = ?5
                     WHERE id = ?1",
                    params![id, name, enabled as i64, conds, acts],
                )?;
                Ok(id)
            }
            None => {
                let position: i64 = self.conn.query_row(
                    "SELECT coalesce(max(position), -1) + 1 FROM rules WHERE account_id = ?1",
                    params![account_id],
                    |r| r.get(0),
                )?;
                self.conn.execute(
                    "INSERT INTO rules(account_id, position, enabled, name, conditions_json, actions_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![account_id, position, enabled as i64, name, conds, acts],
                )?;
                Ok(self.conn.last_insert_rowid())
            }
        }
    }

    pub fn delete_rule(&mut self, rule_id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM rules WHERE id = ?1", params![rule_id])?;
        Ok(())
    }

    /// Swaps a rule one step up or down its account's order — the whole of
    /// reordering, because run order is the one thing about a rule that is
    /// not visible in the rule itself.
    pub fn move_rule(&mut self, rule_id: i64, up: bool) -> Result<()> {
        let (account, position): (i64, i64) = self.conn.query_row(
            "SELECT account_id, position FROM rules WHERE id = ?1",
            params![rule_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let neighbour: Option<(i64, i64)> = self
            .conn
            .query_row(
                &format!(
                    "SELECT id, position FROM rules
                     WHERE account_id = ?1 AND position {} ?2
                     ORDER BY position {} LIMIT 1",
                    if up { "<" } else { ">" },
                    if up { "DESC" } else { "ASC" },
                ),
                params![account, position],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((other_id, other_pos)) = neighbour {
            let tx = self.conn.transaction()?;
            tx.execute(
                "UPDATE rules SET position = ?2 WHERE id = ?1",
                params![rule_id, other_pos],
            )?;
            tx.execute(
                "UPDATE rules SET position = ?2 WHERE id = ?1",
                params![other_id, position],
            )?;
            tx.commit()?;
        }
        Ok(())
    }

    /// The identity a message is sent as: who it is from, and what goes at the
    /// bottom.
    pub fn identity(&self, account_id: i64) -> Result<Identity> {
        Ok(self.conn.query_row(
            "SELECT email, coalesce(display_name,''), signature, signature_on_reply
             FROM accounts WHERE id = ?1",
            params![account_id],
            |r| {
                Ok(Identity {
                    address: r.get(0)?,
                    display_name: r.get(1)?,
                    signature: r.get(2)?,
                    signature_on_reply: r.get::<_, i64>(3)? != 0,
                })
            },
        )?)
    }

    pub fn set_identity(
        &self,
        account_id: i64,
        display_name: &str,
        signature: &str,
        signature_on_reply: bool,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE accounts
             SET display_name = ?2, signature = ?3, signature_on_reply = ?4
             WHERE id = ?1",
            params![
                account_id,
                display_name,
                signature,
                if signature_on_reply { 1 } else { 0 }
            ],
        )?;
        Ok(())
    }

    /// Names the account after the address it actually signs in as.
    ///
    /// The placeholder row exists so the app has something to hang mail off
    /// before any account is configured; once one is, leaving it called
    /// test@example.com tells the user their real mailbox is not connected
    /// while it quietly is. Single-account for now — the account model arrives
    /// with the setup UI, and this becomes an insert rather than an update.
    pub fn set_account_email(&self, account_id: i64, email: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE accounts SET email = ?2 WHERE id = ?1",
            params![account_id, email],
        )?;
        Ok(())
    }

    /// Records which provider an account turned out to be, once a sync has seen
    /// the server. Called after capability discovery, not guessed at setup.
    pub fn set_account_kind(&self, account_id: i64, kind: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE accounts SET kind = ?2 WHERE id = ?1",
            params![account_id, kind],
        )?;
        Ok(())
    }

    pub fn settings(&self) -> Result<std::collections::HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT key, value FROM settings")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.collect::<std::result::Result<std::collections::HashMap<_, _>, _>>()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Removing a preference restores its default, which is not the same as
    /// storing the default: a default that later changes should move with it.
    pub fn clear_setting(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    /// A tag's name, for the action that has to name it to the server.
    ///
    /// The queued action carries the tag's id, because a name can be edited
    /// between queueing and delivery and the action means "this tag" rather
    /// than "whatever is called that now".
    pub fn tag_name(&self, tag_id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT name FROM tags WHERE id = ?1", [tag_id], |r| {
                r.get::<_, String>(0)
            })
            .optional()?)
    }
}

#[cfg(test)]
mod message_id_tests {
    use super::*;

    /// A store as step 27 left it, the last before ids stopped being reused,
    /// with a row in every table that points at a message, and the top id
    /// freed the way a sent draft frees it.
    fn store_at_27(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        register_functions(&conn).unwrap();
        apply_runtime_pragmas(&conn).unwrap();
        for (n, step) in MIGRATIONS.iter().filter(|(n, _)| *n <= 27) {
            let Step::Sql(sql) = step else {
                panic!("step {n} is not SQL")
            };
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", *n).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO accounts (id, kind, email) VALUES (1, 'imap', 'me@example.com');
             INSERT INTO folders (id, account_id, role, name, path)
                  VALUES (10, 1, 'inbox', 'Inbox', 'INBOX'), (11, 1, 'drafts', 'Drafts', 'Drafts');
             INSERT INTO messages (id, account_id, thread_id, date_ms, from_addr, subject, flags, message_id_hdr)
                  VALUES (1, 1, 1, 1000, 'sam@example.com', 'First', 0, '<a@x>'),
                         (2, 1, 1, 2000, 'dana@example.com', 'Re: First', 1, '<b@x>'),
                         (3, 1, 3, 3000, 'me@example.com', 'A draft', 0, NULL),
                         (4, 1, 4, 4000, 'alex@example.com', 'Newest', 0, '<d@x>');
             UPDATE messages SET draft_body = 'hello', draft_envelope = '{}', send_after_ms = 5000
              WHERE id = 3;
             INSERT INTO placements (message_id, folder_id, uid, uidvalidity)
                  VALUES (1, 10, 1, 7), (2, 10, 2, 7), (3, 11, NULL, NULL), (4, 10, 4, 7);
             INSERT INTO message_addresses (message_id, role, addr_norm, display)
                  VALUES (1, 'from', 'sam@example.com', 'Sam'), (2, 'to', 'me@example.com', NULL);
             INSERT INTO message_refs (message_id, ref_msgid) VALUES (2, 'a@x');
             INSERT INTO attachments (message_id, part_id, filename, mime, size)
                  VALUES (1, 2, 'board-pack.pdf', 'application/pdf', 1024);
             INSERT INTO tags (id, account_id, name) VALUES (1, 1, 'Work');
             INSERT INTO message_tags (message_id, tag_id) VALUES (2, 1);
             INSERT INTO actions (id, account_id, kind, payload_json, created_ms)
                  VALUES (1, 1, 'archive', '{}', 1);
             INSERT INTO action_messages (action_id, message_id) VALUES (1, 1);
             INSERT INTO fts_content (message_id, subject, body_text)
                  VALUES (1, 'First', 'minutes attached'), (2, 'Re: First', 'thanks');
             INSERT INTO messages (id, account_id, date_ms, subject) VALUES (5, 1, 6000, 'Sent');
             DELETE FROM messages WHERE id = 5;",
        )
        .unwrap();
        conn
    }

    /// Every row of every table that holds or points at a message.
    fn rows(conn: &Connection) -> Vec<String> {
        let mut out = Vec::new();
        for table in [
            "messages",
            "placements",
            "message_addresses",
            "message_refs",
            "attachments",
            "message_tags",
            "action_messages",
            "fts_content",
        ] {
            let mut stmt = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let columns = stmt.column_count();
            let found = stmt
                .query_map([], |r| {
                    (0..columns)
                        .map(|i| {
                            r.get::<_, rusqlite::types::Value>(i)
                                .map(|v| format!("{v:?}"))
                        })
                        .collect::<std::result::Result<Vec<_>, _>>()
                })
                .unwrap();
            for row in found {
                out.push(format!("{table}: {}", row.unwrap().join(" | ")));
            }
        }
        out.sort();
        out
    }

    /// The indexes and triggers hung on `messages`, with their definitions.
    fn hung_on_messages(conn: &Connection) -> Vec<(String, String, String)> {
        conn.prepare(
            "SELECT type, name, sql FROM sqlite_master
              WHERE tbl_name = 'messages' AND type IN ('index', 'trigger') AND sql IS NOT NULL
              ORDER BY 1, 2",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
    }

    fn one(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn rebuilding_for_autoincrement_keeps_every_row_and_reference() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("petrel.db");
        let (before, hung) = {
            let conn = store_at_27(&path);
            (rows(&conn), hung_on_messages(&conn))
        };
        assert!(
            before.len() > 12,
            "the fixture has rows to keep: {before:?}"
        );

        let store = Store::open(&path).unwrap();
        let conn = &store.conn;
        assert_eq!(one(conn, "PRAGMA user_version"), SCHEMA_VERSION);
        let table: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'messages'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            table.contains("INTEGER PRIMARY KEY AUTOINCREMENT"),
            "{table}"
        );
        assert_eq!(rows(conn), before, "every row, as it was");
        assert_eq!(
            hung_on_messages(conn),
            hung,
            "every index and the trigger, back"
        );
        assert_eq!(one(conn, "PRAGMA foreign_keys"), 1, "foreign keys on again");
        assert_eq!(one(conn, "PRAGMA legacy_alter_table"), 0);
        assert_eq!(
            one(conn, "SELECT count(*) FROM pragma_foreign_key_check"),
            0
        );

        // A top id freed from here on is not given out again.
        conn.execute(
            "INSERT INTO messages (account_id, date_ms, subject) VALUES (1, 7000, 'Next')",
            [],
        )
        .unwrap();
        let next = conn.last_insert_rowid();
        conn.execute("DELETE FROM messages WHERE id = ?1", [next])
            .unwrap();
        conn.execute(
            "INSERT INTO messages (account_id, date_ms, subject) VALUES (1, 8000, 'After')",
            [],
        )
        .unwrap();
        assert!(conn.last_insert_rowid() > next, "id {next} given out twice");

        // The cascades and the trigger still hold on the new table.
        conn.execute("DELETE FROM messages WHERE id = 1", [])
            .unwrap();
        for table in [
            "placements",
            "message_addresses",
            "attachments",
            "action_messages",
            "fts_content",
        ] {
            let left = one(
                conn,
                &format!("SELECT count(*) FROM {table} WHERE message_id = 1"),
            );
            assert_eq!(left, 0, "{table} kept a row for a deleted message");
        }
    }

    /// What the one-time rebuild costs at launch, on a store the size of a
    /// long-used mailbox. Run by hand, in release:
    /// `cargo test --release -p petrel-engine --lib rebuilding_a_large -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn rebuilding_a_large_store_is_quick() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("petrel.db");
        let n: i64 = std::env::var("PETREL_BENCH_N")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(100_000);
        {
            let conn = store_at_27(&path);
            conn.execute_batch("BEGIN").unwrap();
            for i in 100..100 + n {
                conn.execute(
                    "INSERT INTO messages (id, account_id, thread_id, date_ms, from_addr, subject,
                                           subject_norm, snippet, message_id_hdr, doc_json)
                     VALUES (?1, 1, ?1 / 3, ?1 * 1000, 'sender@example.com', 'Subject ' || ?1,
                             'subject ' || ?1, 'A snippet of the message body, as the list shows it',
                             '<' || ?1 || '@example.com>', '{\"blocks\":[]}')",
                    [i],
                )
                .unwrap();
                conn.execute("INSERT INTO placements (message_id, folder_id, uid, uidvalidity) VALUES (?1, 10, ?1, 7)", [i]).unwrap();
                conn.execute("INSERT INTO message_addresses (message_id, role, addr_norm) VALUES (?1, 'from', 'sender@example.com'), (?1, 'to', 'me@example.com')", [i]).unwrap();
                conn.execute("INSERT INTO fts_content (message_id, subject, body_text) VALUES (?1, 'Subject ' || ?1, 'body text of the message')", [i]).unwrap();
            }
            conn.execute_batch("COMMIT").unwrap();
        }
        let started = std::time::Instant::now();
        let store = Store::open(&path).unwrap();
        let took = started.elapsed();
        eprintln!("rebuilt {} messages in {took:?}", n + 4);
        assert_eq!(one(&store.conn, "SELECT count(*) FROM messages"), n + 4);
    }

    /// A rebuild that cannot finish leaves the store as it was, and opens:
    /// here a table in the way of the copy stands in for a full disk.
    #[test]
    fn a_rebuild_that_cannot_finish_waits_for_the_next_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("petrel.db");
        let before = {
            let conn = store_at_27(&path);
            conn.execute_batch("CREATE TABLE messages_rebuilt (id INTEGER)")
                .unwrap();
            rows(&conn)
        };
        let store = Store::open(&path).unwrap();
        let conn = &store.conn;
        assert!(
            store
                .deferred_step()
                .is_some_and(|e| e.starts_with("step 28"))
        );
        assert_eq!(
            one(conn, "PRAGMA user_version"),
            27,
            "the step is still to do"
        );
        assert_eq!(rows(conn), before, "nothing changed");
        assert_eq!(one(conn, "PRAGMA foreign_keys"), 1, "foreign keys on again");
        let table: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'messages'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!table.contains("AUTOINCREMENT"));
        drop(store);

        // Out of the way, the next open finishes it.
        Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE messages_rebuilt")
            .unwrap();
        let store = Store::open(&path).unwrap();
        assert!(store.deferred_step().is_none());
        assert_eq!(one(&store.conn, "PRAGMA user_version"), SCHEMA_VERSION);
        assert_eq!(rows(&store.conn), before);
    }

    #[test]
    fn a_new_store_never_gives_an_id_out_twice() {
        let store = Store::open_in_memory().unwrap();
        let account = store.ensure_test_account().unwrap();
        let first = store
            .save_draft(account, None, "a@example.com", "One", "b", "")
            .unwrap();
        store.delete_draft(first).unwrap();
        let second = store
            .save_draft(account, None, "a@example.com", "Two", "b", "")
            .unwrap();
        assert!(second > first, "id {first} given out twice");
    }
}

#[cfg(test)]
mod tests {
    use super::match_expr;

    #[test]
    fn match_expr_quotes_and_prefixes() {
        assert_eq!(
            match_expr("hello world", true).unwrap(),
            "\"hello\" \"world\"*"
        );
        assert_eq!(
            match_expr("\"exact phrase\" tail", true).unwrap(),
            "\"exact phrase\" \"tail\"*"
        );
        // FTS5 operators and injection attempts arrive quoted, i.e. inert.
        assert_eq!(match_expr("OR", true).unwrap(), "\"OR\"*");
        // An embedded quote splits tokens; nothing unquoted ever reaches MATCH.
        assert_eq!(match_expr("a\"b", true).unwrap(), "\"a\" \"b\"");
        assert!(match_expr("   ", true).is_none());
        // Brackets are ordinary subject punctuation. The last letters are
        // what FTS sees, so prefix follows those, not the raw token length.
        assert_eq!(match_expr("[z.com]", true).unwrap(), "\"[z.com]\"*");
        assert_eq!(match_expr("[z", true).unwrap(), "\"[z\"");
        assert!(match_expr("[", true).is_none());
        assert_eq!(match_expr("z.com", true).unwrap(), "\"z.com\"*");
    }
}

/// The plans of the lookups every arrival and every server copy matched by
/// Message-ID make, asked of the store's own connection (docs/26 #169).
///
/// With no statistics in the store, SQLite answered both from an index that
/// leads with the account alone, so each one read the whole account: about
/// 1.5 seconds to claim 300 server copies at 25,000 messages, with the store
/// locked throughout. A plan is asserted rather than a time, so a planner that
/// changes its mind is caught on any machine.
#[cfg(test)]
mod matching_plans {
    use super::*;

    fn plan(store: &Store, sql: &str, args: &[&dyn rusqlite::ToSql]) -> String {
        let mut stmt = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let rows = stmt
            .query_map(args, |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        rows.join("\n")
    }

    #[test]
    fn ingest_looks_up_the_same_bytes_by_their_hash() {
        let store = Store::open_in_memory().unwrap();
        let p = plan(
            &store,
            SAME_BYTES,
            params![1, "ab12", 1, 7, "x@example.com"],
        );
        eprintln!("same_bytes plan:\n{p}");
        assert!(
            p.contains("USING INDEX idx_messages_blob_hash (blob_hash=?)"),
            "ingest must find the bytes by their hash, not walk the account:\n{p}"
        );
    }

    /// `sole_holder_of` and `carries_its_message_id_alone` (folders.rs),
    /// written as they are there around the shared predicate.
    #[test]
    fn a_message_id_is_looked_up_by_its_index() {
        let store = Store::open_in_memory().unwrap();
        let sole_holder = format!(
            "SELECT m.id, m.message_id_hdr = ?2 FROM messages m
              WHERE m.account_id = ?1 AND m.deleted_at_ms IS NULL AND {CARRIES_WIRE_ID}
              LIMIT 2"
        );
        let alone = format!(
            "SELECT count(*) FROM messages m
              WHERE m.account_id = ?1 AND m.deleted_at_ms IS NULL AND m.id != ?3
                AND {CARRIES_WIRE_ID}"
        );
        for (name, sql, args) in [
            ("sole_holder_of", sole_holder, params![1, "x@example.com"]),
            (
                "carries_its_message_id_alone",
                alone,
                params![1, "x@example.com", 5],
            ),
        ] {
            let p = plan(&store, &sql, args);
            eprintln!("{name} plan:\n{p}");
            assert!(
                p.contains(
                    "idx_messages_msgid (account_id=? AND message_id_hdr>? AND message_id_hdr<?)"
                ),
                "{name} must look the id up, not walk the account:\n{p}"
            );
        }
    }
}
