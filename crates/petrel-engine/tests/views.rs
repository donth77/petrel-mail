//! The rail's views, as queries.
//!
//! The property under test is that a conversation appears in exactly the views
//! it belongs to — and, just as importantly, that mail the sync has not filed
//! anywhere still shows up in the inbox. A "positive" inbox filter (placed in
//! the inbox folder) passes every other test here and empties the mailbox in
//! production, which is the failure this file exists to prevent.

use petrel_engine::actions::{ActionKind, PlacementPolicy};
use petrel_engine::store::{CountMode, ListView, NewMessage, Store, flags};

/// Every mailbox set to one mode, which is how the rail's numbers used to be
/// asked for before each row could answer for itself. Handy for the tests that
/// are about a mode rather than about the per-mailbox rule.
fn all_at(mode: CountMode) -> std::collections::HashMap<String, CountMode> {
    petrel_engine::store::MAILBOX_KEYS
        .iter()
        .map(|k| ((*k).to_string(), mode))
        .chain(std::iter::once(("folders".to_string(), mode)))
        .collect()
}

/// Nobody has said otherwise, so every mailbox answers by the engine's rule.
fn as_shipped() -> std::collections::HashMap<String, CountMode> {
    std::collections::HashMap::new()
}

/// Places every seeded message in the inbox — the tests that read Inbox
/// call this; the tests that build their own placements do not.
fn inbox_all(store: &Store, account: i64, ids: &[i64]) {
    let inbox = store.ensure_folder(account, "inbox", "INBOX").unwrap();
    for id in ids {
        store.place_message(*id, inbox).unwrap();
    }
}

fn seeded() -> (Store, i64, Vec<i64>) {
    let mut store = Store::open_in_memory().unwrap();
    let account = store.ensure_test_account().unwrap();
    let msgs: Vec<NewMessage> = (0..4)
        .map(|i| NewMessage {
            account_id: account,
            date_ms: 1_000 + i,
            from_addr: "a@example.com".into(),
            from_display: "A".into(),
            to_addr: "me@example.com".into(),
            subject: format!("m{i}"),
            body_text: "body".into(),
        })
        .collect();
    let ids = store.insert_messages(&msgs).unwrap();
    (store, account, ids)
}

fn thread_of(store: &Store, id: i64) -> i64 {
    store.thread_of(id).unwrap().unwrap_or(-id)
}

fn subjects(store: &Store, view: &ListView) -> Vec<String> {
    let mut s: Vec<String> = store
        .list_threads(view, 0, 50, petrel_engine::store::Sort::default())
        .unwrap()
        .into_iter()
        .map(|t| t.subject)
        .collect();
    s.sort();
    s
}

#[test]
fn parse_maps_rail_keys_and_never_errors() {
    assert_eq!(ListView::parse("inbox"), ListView::Inbox);
    assert_eq!(ListView::parse("starred"), ListView::Starred);
    assert_eq!(
        ListView::parse("archive"),
        ListView::Folder("archive".into())
    );
    assert_eq!(ListView::parse("trash"), ListView::Folder("trash".into()));
    assert_eq!(
        ListView::parse("tag:urgent"),
        ListView::Tag("urgent".into())
    );
    assert_eq!(ListView::parse("snoozed"), ListView::Snoozed);
    assert_eq!(ListView::parse("outbox"), ListView::Outbox);
    // A stale or unknown view falls back rather than failing: the worst
    // outcome of a bad rail key should be the wrong list, not a broken screen.
    assert_eq!(ListView::parse("nonsense"), ListView::Inbox);
    assert_eq!(ListView::parse("tag:"), ListView::Inbox);
}

#[test]
fn archiving_moves_a_conversation_between_the_inbox_and_archive_views() {
    let (store, account, ids) = seeded();
    inbox_all(&store, account, &ids);
    let tid = thread_of(&store, ids[0]);

    assert_eq!(subjects(&store, &ListView::Inbox).len(), 4);
    assert!(subjects(&store, &ListView::Folder("archive".into())).is_empty());

    let receipt = store
        .apply_thread_action(
            account,
            tid,
            ActionKind::Archive,
            None,
            PlacementPolicy::Exclusive,
        )
        .unwrap();

    assert_eq!(subjects(&store, &ListView::Inbox), ["m1", "m2", "m3"]);
    assert_eq!(
        subjects(&store, &ListView::Folder("archive".into())),
        ["m0"]
    );

    store.undo_action(receipt.action_id).unwrap();
    assert_eq!(subjects(&store, &ListView::Inbox).len(), 4);
    assert!(subjects(&store, &ListView::Folder("archive".into())).is_empty());
}

#[test]
fn trash_and_spam_are_separate_views() {
    let (store, account, ids) = seeded();
    inbox_all(&store, account, &ids);
    store
        .apply_thread_action(
            account,
            thread_of(&store, ids[0]),
            ActionKind::Trash,
            None,
            PlacementPolicy::Exclusive,
        )
        .unwrap();
    store
        .apply_thread_action(
            account,
            thread_of(&store, ids[1]),
            ActionKind::Spam,
            None,
            PlacementPolicy::Exclusive,
        )
        .unwrap();

    assert_eq!(subjects(&store, &ListView::Folder("trash".into())), ["m0"]);
    assert_eq!(subjects(&store, &ListView::Folder("spam".into())), ["m1"]);
    assert_eq!(subjects(&store, &ListView::Inbox), ["m2", "m3"]);
}

#[test]
fn starred_spans_folders_but_not_the_bin() {
    let (store, account, ids) = seeded();
    for id in &ids[..3] {
        store.set_flags(*id, flags::FLAGGED, 0).unwrap();
    }
    // Starred mail keeps its star when archived: Starred is a view across the
    // mailbox, not a folder you move things into.
    store
        .apply_thread_action(
            account,
            thread_of(&store, ids[1]),
            ActionKind::Archive,
            None,
            PlacementPolicy::Exclusive,
        )
        .unwrap();
    // ...but trashing something takes it out of Starred. A star is not a reason
    // to keep showing you mail you threw away.
    store
        .apply_thread_action(
            account,
            thread_of(&store, ids[2]),
            ActionKind::Trash,
            None,
            PlacementPolicy::Exclusive,
        )
        .unwrap();

    assert_eq!(subjects(&store, &ListView::Starred), ["m0", "m1"]);
}

#[test]
fn tag_views_select_by_tag_and_are_not_sql() {
    let (store, account, ids) = seeded();
    inbox_all(&store, account, &ids);
    let tag = store.ensure_tag(account, "urgent", None).unwrap();
    store.tag_message(ids[2], tag).unwrap();

    assert_eq!(subjects(&store, &ListView::Tag("urgent".into())), ["m2"]);
    assert!(subjects(&store, &ListView::Tag("nope".into())).is_empty());

    // The tag name reaches the query as a bound parameter. If it were
    // interpolated this would either error or empty the table.
    let hostile = ListView::Tag("' OR 1=1 --".into());
    assert!(subjects(&store, &hostile).is_empty());
    assert_eq!(subjects(&store, &ListView::Inbox).len(), 4, "table intact");
}

/// Gmail has no Archive folder: archiving removes the Inbox label and the
/// message stays in All Mail, which is mapped to the archive role. So the
/// Archive *view* has to mean "not in the inbox" — otherwise, once All Mail is
/// synced, every message in it (which is all of them) would appear archived.
#[test]
fn archive_excludes_anything_still_in_the_inbox() {
    let (store, account, ids) = seeded();
    let inbox = store.ensure_folder(account, "inbox", "INBOX").unwrap();
    let all_mail = store
        .ensure_folder(account, "archive", "[Gmail]/All Mail")
        .unwrap();

    // What syncing All Mail looks like: everything is in it, and the inbox
    // messages are in both.
    for id in &ids {
        store.place_message(*id, all_mail).unwrap();
    }
    store.place_message(ids[0], inbox).unwrap();
    store.place_message(ids[1], inbox).unwrap();

    let archived = subjects(&store, &ListView::Folder("archive".into()));
    assert_eq!(
        archived,
        ["m2", "m3"],
        "inbox mail must not read as archived"
    );
}

/// The rail's numbers. Unread where unread means something, a waiting count
/// where it does not, and nothing at all for Sent.
#[test]
fn view_counts_report_per_mailbox_and_by_conversation() {
    let (store, account, ids) = seeded();
    inbox_all(&store, account, &ids);
    let inbox = store.ensure_folder(account, "inbox", "INBOX").unwrap();
    let spam = store
        .ensure_folder(account, "spam", "[Gmail]/Spam")
        .unwrap();
    let sent = store
        .ensure_folder(account, "sent", "[Gmail]/Sent Mail")
        .unwrap();

    for id in &ids {
        store.place_message(*id, inbox).unwrap();
        store.set_flags(*id, 0, flags::SEEN).unwrap(); // unread
    }
    let counts = |s: &Store| -> std::collections::HashMap<String, i64> {
        s.view_counts(&as_shipped()).unwrap().into_iter().collect()
    };
    assert_eq!(counts(&store).get("inbox"), Some(&4));

    // Reading one drops the count by one, and only that one.
    store.set_flags(ids[0], flags::SEEN, 0).unwrap();
    assert_eq!(counts(&store).get("inbox"), Some(&3));

    // A view with nothing unread is absent rather than present-and-zero, so
    // the rail has nothing to render.
    store.place_message(ids[1], spam).unwrap();
    store.set_flags(ids[1], flags::SEEN, 0).unwrap();
    assert_eq!(counts(&store).get("spam"), None);

    // Sent never reports an unread count: mail you wrote is not unread in any
    // useful sense, and a number that never changes is furniture.
    store.place_message(ids[2], sent).unwrap();
    assert_eq!(counts(&store).get("sent"), None);

    // Asking for totals is a different question, and Sent can answer that one.
    let totals: std::collections::HashMap<String, i64> = store
        .view_counts(&all_at(CountMode::Total))
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(totals.get("sent"), Some(&1));
    // Three, not four — and not two, which the old "not filed elsewhere"
    // inbox produced. Membership reads each placement for what it is: the
    // spam-placed message is binned and leaves, but the sent-placed one
    // still holds its inbox placement and stays — mail you sent to yourself
    // is genuinely both, and only the *filing gestures* (archive, move,
    // trash) take the inbox placement away.
    assert_eq!(totals.get("inbox"), Some(&3));

    // Off means off, not zeroes.
    assert!(
        store
            .view_counts(&all_at(CountMode::Off))
            .unwrap()
            .is_empty()
    );
}

/// The account header's unread is a claim about your mail, not about every row
/// in the database. Spam and the bin are mail already dealt with; counting them
/// would have the header announce work that does not exist.
#[test]
fn account_unread_ignores_spam_and_the_bin() {
    let (store, account, ids) = seeded();
    let inbox = store.ensure_folder(account, "inbox", "INBOX").unwrap();
    let spam = store
        .ensure_folder(account, "spam", "[Gmail]/Spam")
        .unwrap();
    let trash = store
        .ensure_folder(account, "trash", "[Gmail]/Trash")
        .unwrap();
    for id in &ids {
        store.set_flags(*id, 0, flags::SEEN).unwrap();
    }
    store.place_message(ids[0], inbox).unwrap();
    store.place_message(ids[1], inbox).unwrap();
    store.place_message(ids[2], spam).unwrap();
    store.place_message(ids[3], trash).unwrap();

    let summary = store.accounts().unwrap();
    let me = summary.iter().find(|a| a.id == account).unwrap();
    assert_eq!(me.unread_count, 2, "only the inbox pair counts");
}

/// A conversation in the bin is not still "Urgent".
///
/// Starred already excluded the bins; tags did not, so trashing something
/// tagged left it listed under its tag — and the list would have brought it
/// back the moment anything refreshed, whatever the UI did optimistically.
#[test]
fn tag_views_exclude_the_bins_like_starred_does() {
    let (store, account, ids) = seeded();
    let inbox = store.ensure_folder(account, "inbox", "INBOX").unwrap();
    let trash = store.ensure_folder(account, "trash", "Trash").unwrap();
    let spam = store.ensure_folder(account, "spam", "Spam").unwrap();
    let tag = store.ensure_tag(account, "urgent", None).unwrap();
    for id in &ids[..3] {
        store.place_message(*id, inbox).unwrap();
        store.tag_message(*id, tag).unwrap();
    }
    assert_eq!(subjects(&store, &ListView::Tag("urgent".into())).len(), 3);

    store.place_message(ids[0], trash).unwrap();
    store.place_message(ids[1], spam).unwrap();
    let left = subjects(&store, &ListView::Tag("urgent".into()));
    assert_eq!(
        left,
        ["m2"],
        "binned mail should not still be tagged urgent"
    );
}

/// A star is not a place.
///
/// Starred is synced as a folder so that a star on old or archived mail is
/// visible at all — but arriving through it says nothing about where the
/// message lives. The inbox treats a message with no known placement as being
/// in the inbox, so one that came only from Starred must be filed, or every
/// archived favourite reappears in the inbox.
#[test]
fn a_starred_placement_alone_does_not_put_a_message_in_the_inbox() {
    let (store, account, ids) = seeded();
    let inbox = store.ensure_folder(account, "inbox", "INBOX").unwrap();
    let starred = store
        .ensure_folder(account, "starred", "[Gmail]/Starred")
        .unwrap();
    let archive = store
        .ensure_folder(account, "archive", "[Gmail]/All Mail")
        .unwrap();

    // One starred and in the inbox; one starred and archived.
    store.place_message(ids[0], inbox).unwrap();
    store.place_message(ids[0], starred).unwrap();
    store.set_flags(ids[0], flags::FLAGGED, 0).unwrap();

    store.place_message(ids[1], starred).unwrap();
    store.place_message(ids[1], archive).unwrap();
    store.set_flags(ids[1], flags::FLAGGED, 0).unwrap();

    let in_inbox = subjects(&store, &ListView::Inbox);
    assert!(
        in_inbox.contains(&"m0".to_string()),
        "the inbox one stays: {in_inbox:?}"
    );
    assert!(
        !in_inbox.contains(&"m1".to_string()),
        "the archived one must not: {in_inbox:?}"
    );

    // Both are starred, wherever they live — that is the whole point.
    let starred_view = subjects(&store, &ListView::Starred);
    assert!(starred_view.contains(&"m0".to_string()));
    assert!(starred_view.contains(&"m1".to_string()));
}

/// Gmail's labels decide where a message lives, because IMAP cannot say.
mod gmail_labels {
    use super::*;
    use petrel_engine::blob::BlobStore;

    /// Ingested through the real path, because the sweep matches on the
    /// Message-ID header and only ingest records one.
    fn held() -> (Store, BlobStore, tempfile::TempDir, i64) {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::open(dir.path()).unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let account = store.ensure_test_account().unwrap();
        for i in 0..3 {
            let raw = format!(
                "From: sam@example.com\r\nSubject: m{i}\r\nMessage-ID: <m{i}@example.com>\r\n\r\nbody",
            );
            store
                .ingest_raw(&blobs, account, None, None, raw.as_bytes())
                .unwrap();
        }
        (store, blobs, dir, account)
    }

    fn label(id: &str, labels: &[&str]) -> (String, Vec<String>) {
        (id.into(), labels.iter().map(|s| (*s).to_string()).collect())
    }

    #[test]
    fn a_message_without_the_inbox_label_is_archived() {
        let (store, _b, _d, account) = held();
        let n = store
            .apply_gmail_labels(
                account,
                &[
                    label("m0@example.com", &["\\Inbox"]),
                    label("m1@example.com", &["\\Important"]),
                ],
            )
            .unwrap();
        assert_eq!(n, 2);

        assert!(subjects(&store, &ListView::Inbox).contains(&"m0".to_string()));
        assert_eq!(
            subjects(&store, &ListView::Folder("archive".into())),
            ["m1"]
        );
    }

    /// The star that started all this: carried by the sweep, so it shows on
    /// mail that was never fetched from the Starred mailbox.
    #[test]
    fn the_starred_label_sets_the_flag() {
        let (store, _b, _d, account) = held();
        store
            .apply_gmail_labels(
                account,
                &[label("m2@example.com", &["\\Inbox", "\\Starred"])],
            )
            .unwrap();
        assert_eq!(subjects(&store, &ListView::Starred), ["m2"]);
    }

    /// Unstarring on the server has to reach us too, or a star can be set and
    /// never cleared.
    #[test]
    fn losing_the_label_clears_the_flag() {
        let (store, _b, _d, account) = held();
        store
            .apply_gmail_labels(
                account,
                &[label("m0@example.com", &["\\Inbox", "\\Starred"])],
            )
            .unwrap();
        assert_eq!(subjects(&store, &ListView::Starred), ["m0"]);

        store
            .apply_gmail_labels(account, &[label("m0@example.com", &["\\Inbox"])])
            .unwrap();
        assert!(subjects(&store, &ListView::Starred).is_empty());
    }

    /// A message we do not hold is not worth a row we could not open.
    #[test]
    fn labels_for_unknown_messages_are_ignored() {
        let (store, _b, _d, account) = held();
        let n = store
            .apply_gmail_labels(account, &[label("never-seen@example.com", &["\\Inbox"])])
            .unwrap();
        assert_eq!(n, 0);
    }
}

/// Finding one conversation when you know its id and nothing else.
///
/// The popped-out window's case: it is handed an id and cannot say which
/// mailbox the conversation is in. Looking through a view only ever found the
/// ones that happened to be in the view guessed at.
mod by_id {
    use super::*;

    #[test]
    fn finds_a_conversation_that_is_in_no_view_at_all() {
        let (store, account, ids) = seeded();
        // Archived and starred: absent from the inbox, which is where the
        // window used to look.
        let archive = store.ensure_folder(account, "archive", "archive").unwrap();
        store.place_message(ids[0], archive).unwrap();
        store.set_flags(ids[0], flags::FLAGGED, 0).unwrap();

        let thread = thread_of(&store, ids[0]);
        assert!(
            !subjects(&store, &ListView::Inbox).contains(&"m0".to_string()),
            "precondition: the conversation must not be in the inbox"
        );

        let found = store.thread_by_id(thread).unwrap();
        assert_eq!(found.map(|t| t.subject), Some("m0".to_string()));
    }

    #[test]
    fn reports_nothing_for_an_id_that_does_not_exist() {
        let (store, _account, _ids) = seeded();
        assert!(store.thread_by_id(987_654).unwrap().is_none());
    }

    #[test]
    fn agrees_with_the_listing_it_shares_a_query_with() {
        let (store, account, ids) = seeded();
        inbox_all(&store, account, &ids);
        let thread = thread_of(&store, ids[3]);
        let from_view = store
            .list_threads(
                &ListView::Inbox,
                0,
                50,
                petrel_engine::store::Sort::default(),
            )
            .unwrap()
            .into_iter()
            .find(|t| t.thread_id == thread)
            .expect("in the inbox");
        let by_id = store.thread_by_id(thread).unwrap().expect("found by id");
        assert_eq!(by_id.subject, from_view.subject);
        assert_eq!(by_id.date_ms, from_view.date_ms);
        assert_eq!(by_id.message_count, from_view.message_count);
        assert_eq!(by_id.starred, from_view.starred);
    }
}

/// Archive and Trash are folders with trees under them. Each row lists its own
/// folder, the way clients and webmail do, and what is filed under the Trash is
/// still thrown away.
mod role_trees {
    use petrel_engine::blob::BlobStore;
    use petrel_engine::store::{ListView, Store, flags};

    fn raw(mid: &str, subject: &str) -> Vec<u8> {
        format!(
            "From: a@example.com\r\nTo: b@example.com\r\nSubject: {subject}\r\n\
             Message-ID: <{mid}>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain\r\n\r\n\
             quarterly figures\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn archive_lists_its_own_folder_and_not_the_folders_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        let blobs = BlobStore::open(&dir.path().join("blobs")).unwrap();
        let account = store.ensure_test_account().unwrap();
        let archive = store.ensure_folder(account, "archive", "Archive").unwrap();
        let sub = store
            .ensure_named_folder(account, "Archive/Yearly/2023")
            .unwrap();
        let near = store.ensure_named_folder(account, "Archivedream").unwrap();
        for (folder, mid, subject) in [
            (archive, "own@x", "archived"),
            (sub, "filed@x", "filed"),
            (near, "near@x", "near-miss"),
        ] {
            store
                .ingest_raw(&blobs, account, Some(folder), Some(1), &raw(mid, subject))
                .unwrap();
        }

        // It used to take the whole tree, so a message filed in Archive/2023
        // was listed twice: under its folder and again under Archive.
        let archived = ListView::parse("archive");
        assert_eq!(super::subjects(&store, &archived), ["archived"]);
        assert_eq!(
            store.count_view(&archived, true).unwrap(),
            1,
            "the count is the list's"
        );
        assert_eq!(
            super::subjects(&store, &ListView::UserFolder(sub)),
            ["filed"],
            "a subfolder lists what is filed in it"
        );
    }

    /// The Namecheap account's layout: the server marks `Deleted Messages` as
    /// the trash, `Trash` is adopted by name, and webmail puts deleted folders
    /// inside `Trash`. `Deleted Messages` comes first, which is what hid the
    /// folders under `Trash` from a lookup that read one bin.
    #[test]
    fn mail_filed_under_the_trash_is_thrown_away() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        let blobs = BlobStore::open(&dir.path().join("blobs")).unwrap();
        let account = store.ensure_test_account().unwrap();
        store
            .sync_folders(
                account,
                &[
                    ("INBOX".into(), Some("inbox".into())),
                    ("Deleted Messages".into(), Some("trash".into())),
                    ("Trash".into(), Some("trash".into())),
                    ("Trash/Old job".into(), None),
                    // Starts with the bin's name, but is not inside it.
                    ("Trashy".into(), None),
                ],
            )
            .unwrap();
        let trash = store.ensure_named_folder(account, "Trash").unwrap();
        let old_job = store.ensure_named_folder(account, "Trash/Old job").unwrap();
        let trashy = store.ensure_named_folder(account, "Trashy").unwrap();
        let ingest = |store: &mut Store, folder: i64, uid: u32, mid: &str, subject: &str| {
            store
                .ingest_raw(&blobs, account, Some(folder), Some(uid), &raw(mid, subject))
                .unwrap()
                .message_id
        };
        let binned = ingest(&mut store, trash, 1, "binned@x", "binned");
        let filed = ingest(&mut store, old_job, 2, "filed@x", "filed in the bin");
        let live = ingest(&mut store, trashy, 3, "live@x", "live");

        // Starred and tagged, so every list that hides the bin gets a chance
        // to show it.
        let tag = store.ensure_tag(account, "Urgent", None).unwrap();
        for id in [filed, live] {
            store.set_flags(id, flags::FLAGGED, 0).unwrap();
            store.tag_message(id, tag).unwrap();
        }

        assert_eq!(super::subjects(&store, &ListView::Starred), ["live"]);
        assert_eq!(
            super::subjects(&store, &ListView::Tag("Urgent".into())),
            ["live"]
        );
        let urgent = store
            .tags_for_account(account)
            .unwrap()
            .into_iter()
            .find(|t| t.name == "Urgent")
            .unwrap();
        assert_eq!(urgent.thread_count, 1, "the tag's count is its list's");
        // The search the app runs, which is the one that knows about bins.
        let found: Vec<String> = store
            .search_threads("quarterly", 10)
            .unwrap()
            .into_iter()
            .map(|t| t.subject)
            .collect();
        assert_eq!(found, ["live"], "search leaves the bin out, subfolders too");

        // The rows still show what each folder holds.
        assert_eq!(
            super::subjects(&store, &ListView::parse("trash")),
            ["binned"]
        );
        assert_eq!(
            super::subjects(&store, &ListView::UserFolder(old_job)),
            ["filed in the bin"]
        );

        // Empty Trash takes the subfolder with it, and the expiry clock
        // watches it; neither touches the look-alike.
        let mut emptied: Vec<i64> = store
            .trash_contents(account)
            .unwrap()
            .into_iter()
            .map(|(_, _, id)| id)
            .collect();
        emptied.sort();
        assert_eq!(emptied, [binned, filed]);
        let now = 1_800_000_000_000i64;
        store.refresh_trash_clock(account, now).unwrap();
        let mut due: Vec<i64> = store
            .trash_expired(account, 0, now)
            .unwrap()
            .into_iter()
            .map(|(_, _, id)| id)
            .collect();
        due.sort();
        assert_eq!(due, [binned, filed]);
    }

    /// All Mail is every place mail sits except the bins, the way Gmail's is.
    /// The export's `All` keeps the bins, since "everything" has to mean it.
    #[test]
    fn all_mail_is_everywhere_but_the_bins() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        let blobs = BlobStore::open(&dir.path().join("blobs")).unwrap();
        let account = store.ensure_test_account().unwrap();
        store
            .sync_folders(
                account,
                &[
                    ("INBOX".into(), Some("inbox".into())),
                    ("Sent".into(), Some("sent".into())),
                    ("Archive".into(), Some("archive".into())),
                    ("Archive/2023".into(), None),
                    ("Junk".into(), Some("spam".into())),
                    ("Trash".into(), Some("trash".into())),
                    ("Trash/Old job".into(), None),
                ],
            )
            .unwrap();
        let mut uid = 0;
        for (path, subject) in [
            ("INBOX", "arrived"),
            ("Sent", "written"),
            ("Archive", "archived"),
            ("Archive/2023", "filed"),
            ("Junk", "junk"),
            ("Trash", "binned"),
            ("Trash/Old job", "binned with its folder"),
        ] {
            uid += 1;
            let folder = store.ensure_named_folder(account, path).unwrap();
            store
                .ingest_raw(
                    &blobs,
                    account,
                    Some(folder),
                    Some(uid),
                    &raw(&format!("{uid}@x"), subject),
                )
                .unwrap();
        }

        let all_mail = ListView::parse("all-mail");
        assert_eq!(all_mail, ListView::AllMail);
        assert_eq!(
            super::subjects(&store, &all_mail),
            ["archived", "arrived", "filed", "written"]
        );
        assert_eq!(store.count_view(&all_mail, true).unwrap(), 4);
        assert_eq!(
            super::subjects(&store, &ListView::All).len(),
            7,
            "an export of everything keeps the bins"
        );
        // Its unread are already counted where they sit, so it has no number
        // unless somebody asks for one.
        let counts: std::collections::HashMap<String, i64> = store
            .view_counts(&super::as_shipped())
            .unwrap()
            .into_iter()
            .collect();
        assert!(!counts.contains_key("all-mail"), "{counts:?}");
        let asked: std::collections::HashMap<String, i64> = store
            .view_counts(&super::all_at(petrel_engine::store::CountMode::Total))
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(asked.get("all-mail"), Some(&4));
    }

    /// A folder under the Trash answers to the Trash's badge setting, not
    /// the Folders one. Trash set to None was still showing a 2 for the unread
    /// in a folder binned under it.
    #[test]
    fn folders_in_the_trash_count_by_the_trash_setting() {
        use petrel_engine::store::CountMode;
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        let blobs = BlobStore::open(&dir.path().join("blobs")).unwrap();
        let account = store.ensure_test_account().unwrap();
        store
            .sync_folders(
                account,
                &[
                    ("Trash".into(), Some("trash".into())),
                    ("Trash/Old job".into(), None),
                    ("Receipts".into(), None),
                ],
            )
            .unwrap();
        let binned = store.ensure_named_folder(account, "Trash/Old job").unwrap();
        let receipts = store.ensure_named_folder(account, "Receipts").unwrap();
        for (uid, folder) in [(1, binned), (2, receipts)] {
            store
                .ingest_raw(
                    &blobs,
                    account,
                    Some(folder),
                    Some(uid),
                    &raw(&format!("{uid}@x"), "unread"),
                )
                .unwrap();
        }
        let badges = |modes: &[(&str, CountMode)]| -> Vec<String> {
            let modes = modes.iter().map(|(k, m)| ((*k).to_string(), *m)).collect();
            let mut keys: Vec<String> = store
                .view_counts(&modes)
                .unwrap()
                .into_iter()
                .map(|(k, _)| k)
                .filter(|k| k.starts_with("folder:"))
                .collect();
            keys.sort();
            keys
        };
        let (b, r) = (format!("folder:{binned}"), format!("folder:{receipts}"));

        let mut both = vec![b.clone(), r.clone()];
        both.sort();
        assert_eq!(badges(&[]), both);
        assert_eq!(badges(&[("trash", CountMode::Off)]), [r.as_str()]);
        assert_eq!(badges(&[("folders", CountMode::Off)]), [b.as_str()]);
    }

    /// A bin's own name is not a pattern. LIKE read `_` as any character and
    /// ignored case, so `DeletedXItems` counted as inside `Deleted_Items`.
    #[test]
    fn a_bins_name_is_matched_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        let blobs = BlobStore::open(&dir.path().join("blobs")).unwrap();
        let account = store.ensure_test_account().unwrap();
        store
            .sync_folders(
                account,
                &[
                    ("Deleted_Items".into(), Some("trash".into())),
                    ("Deleted_Items/Kept".into(), None),
                    ("DeletedXItems/Live".into(), None),
                ],
            )
            .unwrap();
        let inside = store
            .ensure_named_folder(account, "Deleted_Items/Kept")
            .unwrap();
        let lookalike = store
            .ensure_named_folder(account, "DeletedXItems/Live")
            .unwrap();
        let inside_id = store
            .ingest_raw(&blobs, account, Some(inside), Some(1), &raw("in@x", "in"))
            .unwrap()
            .message_id;
        store
            .ingest_raw(
                &blobs,
                account,
                Some(lookalike),
                Some(1),
                &raw("out@x", "out"),
            )
            .unwrap();
        let emptied: Vec<i64> = store
            .trash_contents(account)
            .unwrap()
            .into_iter()
            .map(|(_, _, id)| id)
            .collect();
        assert_eq!(emptied, [inside_id]);
    }
}

/// Starred and Snoozed count what is on them, not how much of it is unread.
///
/// A star is not something mail arrives carrying, like unread; it is a person
/// deciding to keep something in front of them. So the number that means
/// anything is how many are on the list. Counting only the unread ones is the
/// same mistake the Drafts badge would make sitting at zero with three drafts
/// in it — and on a real account it showed nothing at all beside eighteen
/// starred conversations, every one of them read.
///
/// Snoozed follows for the same reason: you deferred those on purpose, and the
/// useful number is how many are coming back.
#[test]
fn a_list_you_made_yourself_counts_everything_on_it() {
    let (store, account, ids) = seeded();
    inbox_all(&store, account, &ids);
    let counts = |s: &Store| -> std::collections::HashMap<String, i64> {
        s.view_counts(&as_shipped()).unwrap().into_iter().collect()
    };

    // Two starred conversations, both read.
    for id in &ids[..2] {
        store
            .set_flags(*id, flags::FLAGGED | flags::SEEN, 0)
            .unwrap();
    }
    assert_eq!(
        counts(&store).get("starred"),
        Some(&2),
        "starring is the act that puts it on the list; reading it does not take it off"
    );

    // And one snoozed, read, still counted.
    store
        .apply_thread_action(
            account,
            store.thread_of(ids[3]).unwrap().unwrap_or(-ids[3]),
            ActionKind::Snooze,
            Some(1_900_000_000_000),
            PlacementPolicy::Exclusive,
        )
        .unwrap();
    store.set_flags(ids[3], flags::SEEN, 0).unwrap();
    assert_eq!(
        counts(&store).get("snoozed"),
        Some(&1),
        "a snoozed conversation is waiting to come back whether or not it was read"
    );
}

/// The list in an order somebody chose.
///
/// Date is the order the paging is built around — walk the index newest first
/// and the first sighting of a conversation is its newest message, which is
/// its position. The other two are properties of that newest message and have
/// no index, so they group first and sort after. What this pins is that all
/// three actually reorder, and that reversing means reversing.
#[test]
fn a_list_can_be_ordered_by_date_sender_or_subject() {
    use petrel_engine::store::{Sort, SortKey};
    let mut store = Store::open_in_memory().unwrap();
    let account = store.ensure_test_account().unwrap();
    // Deliberately: alphabetical by sender is the reverse of by date, and by
    // subject agrees with neither, so no two orders can pass by coincidence.
    let msgs: Vec<NewMessage> = [
        ("Zoe Adams", "Apples", 3_000i64),
        ("Mia Brown", "Zebras", 2_000),
        ("Al Carter", "Mangoes", 1_000),
    ]
    .iter()
    .map(|(who, subject, when)| NewMessage {
        account_id: account,
        date_ms: *when,
        from_addr: format!("{}@example.com", who.to_lowercase().replace(' ', ".")),
        from_display: (*who).into(),
        to_addr: "me@example.com".into(),
        subject: (*subject).into(),
        body_text: "body".into(),
    })
    .collect();
    let ids = store.insert_messages(&msgs).unwrap();
    let inbox = store.ensure_folder(account, "inbox", "INBOX").unwrap();
    for id in &ids {
        store.place_message(*id, inbox).unwrap();
    }

    let order = |key: SortKey, ascending: bool| -> Vec<String> {
        store
            .list_threads(&ListView::Inbox, 0, 50, Sort { key, ascending })
            .unwrap()
            .into_iter()
            .map(|r| r.from_display)
            .collect()
    };
    let subjects = |key: SortKey, ascending: bool| -> Vec<String> {
        store
            .list_threads(&ListView::Inbox, 0, 50, Sort { key, ascending })
            .unwrap()
            .into_iter()
            .map(|r| r.subject)
            .collect()
    };

    assert_eq!(
        order(SortKey::Date, false),
        ["Zoe Adams", "Mia Brown", "Al Carter"]
    );
    assert_eq!(
        order(SortKey::Date, true),
        ["Al Carter", "Mia Brown", "Zoe Adams"]
    );
    assert_eq!(
        order(SortKey::Sender, true),
        ["Al Carter", "Mia Brown", "Zoe Adams"]
    );
    assert_eq!(
        order(SortKey::Sender, false),
        ["Zoe Adams", "Mia Brown", "Al Carter"]
    );
    assert_eq!(
        subjects(SortKey::Subject, true),
        ["Apples", "Mangoes", "Zebras"]
    );
    assert_eq!(
        subjects(SortKey::Subject, false),
        ["Zebras", "Mangoes", "Apples"]
    );
}

/// The next page starts after a row the caller already has, not after a
/// numeric skip — so new mail at the top does not shift every later page.
#[test]
fn a_list_page_resumes_after_the_last_row() {
    use petrel_engine::store::Sort;
    let mut store = Store::open_in_memory().unwrap();
    let account = store.ensure_test_account().unwrap();
    let msgs: Vec<NewMessage> = (0..8)
        .map(|i| NewMessage {
            account_id: account,
            date_ms: 1_000 + i,
            from_addr: "a@example.com".into(),
            from_display: "A".into(),
            to_addr: "me@example.com".into(),
            subject: format!("m{i}"),
            body_text: "body".into(),
        })
        .collect();
    let ids = store.insert_messages(&msgs).unwrap();
    inbox_all(&store, account, &ids);

    let sort = Sort::default();
    let all = store.list_threads(&ListView::Inbox, 0, 50, sort).unwrap();
    assert_eq!(all.len(), 8);
    assert_eq!(
        store.conversations_in(&ListView::Inbox).unwrap(),
        8,
        "the placement-based count must agree with the listing"
    );

    let first = store.list_threads(&ListView::Inbox, 0, 3, sort).unwrap();
    assert_eq!(first.len(), 3);
    let rest = store
        .list_threads_after(
            &ListView::Inbox,
            3,
            sort,
            first[2].date_ms,
            first[2].thread_id,
        )
        .unwrap();
    assert_eq!(rest.len(), 3);
    let first_ids: Vec<i64> = first.iter().map(|r| r.thread_id).collect();
    let rest_ids: Vec<i64> = rest.iter().map(|r| r.thread_id).collect();
    for id in &rest_ids {
        assert!(
            !first_ids.contains(id),
            "a later page must not repeat a conversation already shown"
        );
    }
    assert_eq!(
        first_ids
            .iter()
            .chain(rest_ids.iter())
            .copied()
            .collect::<Vec<_>>(),
        all.iter().take(6).map(|r| r.thread_id).collect::<Vec<_>>(),
    );

    let past_end = store
        .list_threads_after(&ListView::Inbox, 3, sort, all[7].date_ms, all[7].thread_id)
        .unwrap();
    assert!(past_end.is_empty(), "nothing follows the last row");
}

/// Folder counts start from placements, so a tiny mailbox (drafts, archive
/// with nothing filed) must not take the "scan every message" plan and still
/// has to agree with the list.
#[test]
fn a_small_folder_count_matches_its_list() {
    let (store, account, ids) = seeded();
    inbox_all(&store, account, &ids);
    assert_eq!(
        store
            .conversations_in(&ListView::Folder("archive".into()))
            .unwrap(),
        store
            .list_threads(
                &ListView::Folder("archive".into()),
                0,
                50,
                petrel_engine::store::Sort::default(),
            )
            .unwrap()
            .len() as i64
    );

    let drafts = store.ensure_folder(account, "drafts", "Drafts").unwrap();
    store.place_message(ids[0], drafts).unwrap();
    store.place_message(ids[1], drafts).unwrap();
    let draft_view = ListView::Folder("drafts".into());
    assert_eq!(
        store.conversations_in(&draft_view).unwrap(),
        store
            .list_threads(&draft_view, 0, 50, petrel_engine::store::Sort::default())
            .unwrap()
            .len() as i64
    );
}

/// Inbox count starts from placements and then drops anything in a bin.
/// Collecting the binned ids once has to agree with the list, including a
/// message that still holds a stale inbox placement after it was trashed.
#[test]
fn inbox_count_drops_binned_mail_and_matches_the_list() {
    let (store, account, ids) = seeded();
    inbox_all(&store, account, &ids);
    let trash = store.ensure_folder(account, "trash", "Trash").unwrap();
    store.place_message(ids[0], trash).unwrap();

    let listed = store
        .list_threads(
            &ListView::Inbox,
            0,
            50,
            petrel_engine::store::Sort::default(),
        )
        .unwrap()
        .len() as i64;
    assert_eq!(store.conversations_in(&ListView::Inbox).unwrap(), listed);
    assert_eq!(listed, 3);

    let counts: std::collections::HashMap<String, i64> = store
        .view_counts(&as_shipped())
        .unwrap()
        .into_iter()
        .collect();
    // Unread by default, and every seeded message is unread.
    assert_eq!(counts.get("inbox"), Some(&3));
}

/// A folder left open while the account changes belongs to the account that
/// went away. Its list is empty there, so its count has to be too.
#[test]
fn another_accounts_folder_counts_what_it_lists() {
    let (store, account, ids) = seeded();
    let work = store.ensure_folder(account, "", "Work").unwrap();
    store.place_message(ids[0], work).unwrap();
    let view = ListView::UserFolder(work);
    let listed = |store: &Store| {
        store
            .list_threads(&view, 0, 50, petrel_engine::store::Sort::default())
            .unwrap()
            .len() as i64
    };
    assert_eq!(store.conversations_in(&view).unwrap(), 1);
    assert_eq!(listed(&store), 1);

    let other = store
        .add_account(
            "imap",
            "second@example.com",
            "Second",
            &petrel_engine::store::AccountServers::default(),
        )
        .unwrap();
    store.set_active_account(other).unwrap();
    assert_eq!(listed(&store), 0);
    assert_eq!(store.conversations_in(&view).unwrap(), 0);
}

/// The cursor row may not be there any more: another client archived it,
/// and the store learned so on the next sync. The next page still has to
/// follow from where that row *was*, or the list ends early.
#[test]
fn a_list_page_follows_a_cursor_that_has_gone() {
    use petrel_engine::store::Sort;
    let mut store = Store::open_in_memory().unwrap();
    let account = store.ensure_test_account().unwrap();
    let msgs: Vec<NewMessage> = (0..8)
        .map(|i| NewMessage {
            account_id: account,
            date_ms: 1_000 + i,
            from_addr: "a@example.com".into(),
            from_display: "A".into(),
            to_addr: "me@example.com".into(),
            subject: format!("m{i}"),
            body_text: "body".into(),
        })
        .collect();
    let ids = store.insert_messages(&msgs).unwrap();
    inbox_all(&store, account, &ids);

    let sort = Sort::default();
    let all = store.list_threads(&ListView::Inbox, 0, 50, sort).unwrap();
    let first = store.list_threads(&ListView::Inbox, 0, 3, sort).unwrap();
    let cursor = &first[2];
    store
        .apply_thread_action(
            account,
            cursor.thread_id,
            ActionKind::Archive,
            None,
            PlacementPolicy::Exclusive,
        )
        .unwrap();

    let rest = store
        .list_threads_after(&ListView::Inbox, 3, sort, cursor.date_ms, cursor.thread_id)
        .unwrap();
    assert_eq!(
        rest.iter().map(|r| r.thread_id).collect::<Vec<_>>(),
        all[3..6].iter().map(|r| r.thread_id).collect::<Vec<_>>(),
        "the page after a vanished cursor is the page that followed it"
    );

    // Oldest first, the same cursor rule read the other way round.
    let asc = Sort {
        key: petrel_engine::store::SortKey::Date,
        ascending: true,
    };
    let all_asc = store.list_threads(&ListView::Inbox, 0, 50, asc).unwrap();
    let first_asc = store.list_threads(&ListView::Inbox, 0, 3, asc).unwrap();
    let rest_asc = store
        .list_threads_after(
            &ListView::Inbox,
            3,
            asc,
            first_asc[2].date_ms,
            first_asc[2].thread_id,
        )
        .unwrap();
    assert_eq!(
        rest_asc.iter().map(|r| r.thread_id).collect::<Vec<_>>(),
        all_asc[3..6]
            .iter()
            .map(|r| r.thread_id)
            .collect::<Vec<_>>()
    );
}
