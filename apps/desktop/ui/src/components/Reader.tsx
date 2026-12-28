import {
  Fragment,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ClipboardEvent,
  type MouseEvent,
} from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import { Menu, MenuButton, MenuItem, MenuProvider } from '@ariakit/react';
import {
  Archive,
  CornerUpLeft,
  Forward as ForwardIcon,
  Mail,
  MailOpen,
  MoreVertical,
  Printer,
  FileCode,
  Download,
  Reply as ReplyIcon,
  ReplyAll,
  Star,
} from 'lucide-react';
import {
  api,
  type ActionKind,
  type Thread,
  type ThreadIndexRow,
  type ThreadMessage,
} from '../lib/api';
import { count as fmtCount, fullTime, initials, messageTime } from '../lib/format';
import {
  bodiesToMount,
  COLLAPSED_ROW,
  EXPANDED_ROW_ESTIMATE,
  keepExistingPane,
  nextExpanded,
  pinnedSplit,
  previewCard,
} from '../lib/reader-window';
import { FindBar } from './FindBar';
import { Icon } from './Icon';
import { InvitationCard } from './InvitationCard';
import { MessageBody } from './MessageBody';
import { SenderAuth } from './SenderAuth';
import { Attachments } from './Attachments';
import { MoreMenu } from './MoreMenu';
import { Tip } from './Tip';
import { key } from '../lib/keys';
import { useHoveredLink } from '../lib/links';
import { Marked } from '../lib/search-highlight';
import { t } from '../lib/strings';
import { Unsubscribe } from './Unsubscribe';
import { mailKeyAllowed } from '../lib/useKeyboard';
import {
  ROLE_SLOT,
  addressesForCopy,
  addressesToCopy,
  pairRecipients,
  recipientCopyText,
  splitRole,
} from '../lib/recipient-menu';
import type { StringId } from '../lib/strings';
import { RecipientMenu } from './RecipientMenu';

/** A message that is not the one you came here to read: one line, expandable. */
function messageFromCard(
  card: ThreadIndexRow,
  subject: string,
  detail: ThreadMessage | undefined,
): ThreadMessage {
  if (detail) return detail;
  return {
    id: card.id,
    from_display: card.from_display,
    from_addr: card.from_addr,
    subject,
    snippet: card.snippet,
    date_ms: card.date_ms,
    unread: card.unread,
    to: [],
    cc: [],
    to_addrs: [],
    cc_addrs: [],
    recipients: [],
    recipient_addrs: [],
    attachments: [],
    has_calendar: false,
    invite_response: null,
    msgid: null,
    references: [],
  };
}

function recipientRoles({
  to,
  toAddrs,
  cc,
  ccAddrs,
  bcc,
  bccAddrs,
}: {
  to: string[];
  toAddrs: string[];
  cc: string[];
  ccAddrs: string[];
  bcc: string[];
  bccAddrs: string[];
}): { id: StringId; labels: string[]; addrs: string[] }[] {
  const roles: { id: StringId; labels: string[]; addrs: string[] }[] = [];
  if (to.length > 0) roles.push({ id: 'reader-to', labels: to, addrs: toAddrs });
  if (cc.length > 0) roles.push({ id: 'reader-cc', labels: cc, addrs: ccAddrs });
  if (bcc.length > 0) roles.push({ id: 'reader-bcc', labels: bcc, addrs: bccAddrs });
  return roles;
}

function RecipientRole({
  roleId,
  labels,
  addrs,
  onPartyContextMenu,
}: {
  roleId: StringId;
  labels: string[];
  addrs: string[];
  onPartyContextMenu: (e: MouseEvent<HTMLSpanElement>, label: string) => void;
}) {
  const { before, after } = splitRole(t(roleId, { who: ROLE_SLOT }));
  const paired = pairRecipients({ labels, addrs });
  return (
    <>
      {before}
      {paired.map((p, i) => (
        <Fragment key={`${p.label}\u0000${p.addr}\u0000${i}`}>
          {i > 0 ? ', ' : null}
          {p.addr ? (
            <span data-mail-address={p.addr} onContextMenu={(e) => onPartyContextMenu(e, p.label)}>
              {p.label}
            </span>
          ) : (
            <span>{p.label}</span>
          )}
        </Fragment>
      ))}
      {after}
    </>
  );
}

function Collapsed({ m, onExpand }: { m: ThreadIndexRow; onExpand: () => void }) {
  return (
    <button type="button" className="collapsed" onClick={onExpand}>
      <span className="avatar sm" aria-hidden="true">
        {initials(m.from_display, m.from_addr)}
      </span>
      <span className="collapsed-from">{m.from_display || m.from_addr}</span>
      <span className="collapsed-snip clip">{m.snippet}</span>
      <Tip label={fullTime(m.date_ms)}>
        <time className="mono collapsed-time" dateTime={new Date(m.date_ms).toISOString()}>
          {messageTime(m.date_ms)}
        </time>
      </Tip>
    </button>
  );
}

function Expanded({
  m,
  focused,
  mountBody,
  onCollapse,
  onReply,
  onForward,
  onToast,
  later,
  onComposeMailto,
}: {
  m: ThreadMessage;
  focused: boolean;
  mountBody: boolean;
  onCollapse: () => void;
  onReply?: (messageId: number, all: boolean) => void;
  onForward?: (messageId: number) => void;
  onToast: (text: string) => void;
  later?: () => (text: string) => void;
  onComposeMailto?: (to: string, subject: string) => void;
}) {
  const msgToRef = useRef<HTMLDivElement>(null);
  const [recipientMenu, setRecipientMenu] = useState<{
    at: { x: number; y: number };
    copyText: string;
    addressText: string;
  } | null>(null);

  const onPartyContextMenu = useCallback((e: MouseEvent<HTMLSpanElement>, label: string) => {
    e.preventDefault();
    // The handler sits on the party span. The event target can be the text
    // inside it, which has no attribute; the span does.
    const target = e.currentTarget;
    const selection = window.getSelection();
    const parties = Array.from(msgToRef.current?.querySelectorAll('[data-mail-address]') ?? []);
    setRecipientMenu({
      at: { x: e.clientX, y: e.clientY },
      copyText: recipientCopyText({ selection, target, partyLabel: label, parties }),
      addressText: addressesForCopy({ parties, selection, target }),
    });
  }, []);

  // Selected names copy as addresses, so a paste into a new message is the
  // mailbox list Gmail would have written, not the display labels.
  const onCopyAddresses = useCallback((e: ClipboardEvent<HTMLDivElement>) => {
    const selection = window.getSelection();
    if (!selection || selection.isCollapsed) return;
    const parties = Array.from(msgToRef.current?.querySelectorAll('[data-mail-address]') ?? []);
    const selected = parties.filter((p) => selection.containsNode(p, true));
    if (selected.length === 0) return;
    const text = addressesToCopy(selected.map((p) => p.getAttribute('data-mail-address') ?? ''));
    if (!text) return;
    e.preventDefault();
    e.clipboardData.setData('text/plain', text);
  }, []);

  const bccLabels = m.bcc ?? [];
  const bccAddrs = m.bcc_addrs ?? [];
  const showRecipients =
    m.to.length > 0 || m.cc.length > 0 || bccLabels.length > 0;

  return (
    <article className="msg" id={`msg-body-${m.id}`} data-focused={focused || undefined}>
      {/* The toggle is the header's own area rather than the whole header,
          because the actions live in it now and a button cannot contain
          buttons — the markup is invalid and assistive technology reads the
          nested controls as part of the outer one's label.

          Clicking it still collapses, the way it does in every mail client: if
          clicking a collapsed message opens it, clicking the open one has to
          close it again, or the only way back is to leave the conversation. A
          real button, so Enter and Space work without being reimplemented and
          it announces itself as expanded. */}
      <header className="msg-head">
        {/* Addresses sit outside the collapse button. A button is
            user-select: none, so a name inside it cannot be dragged over, and
            a click on the address would close the message. */}
        <div className="msg-head-main">
          <button
            type="button"
            className="msg-toggle"
            aria-expanded="true"
            aria-label={t('reader-collapse', { who: m.from_display || m.from_addr })}
            onClick={onCollapse}
          >
            <span className="avatar" aria-hidden="true">
              {initials(m.from_display, m.from_addr)}
            </span>
            {m.from_display ? <span className="msg-name-text">{m.from_display}</span> : null}
          </button>
          {/* Who wrote it on one line, who received it on the next.

              Both used to share the second line: "to <them> · cc <them> ·
              <sender>". Every item there carried its role except the last one,
              which was the sender's address sitting after a separator with
              nothing to say so — read quickly, the "to" governs the lot. The
              two lines already existed, so putting the sender's address beside
              the sender's name costs no height and leaves the second line
              entirely about recipients. */}
          <div
            className="msg-who"
            ref={msgToRef}
            onCopy={onCopyAddresses}
            onClick={(e) => {
              // Empty space still collapses. A click on an address, or a drag
              // that selected one, must not.
              if ((e.target as HTMLElement).closest('[data-mail-address]')) return;
              const selection = window.getSelection();
              if (selection && !selection.isCollapsed) return;
              onCollapse();
            }}
          >
            <span className="msg-name">
              {!m.from_display ? (
                <span
                  className="msg-name-text"
                  data-mail-address={m.from_addr}
                  onContextMenu={(e) => onPartyContextMenu(e, m.from_addr)}
                >
                  {m.from_addr}
                </span>
              ) : null}
              {/* The address and the mark that vouches for it are one thing and
                  break as one. Loose in the row, the mark was a flex item of its
                  own and a long sender name left it stranded on a line by
                  itself, vouching for nothing visible.

                  The address only appears when it is not already the name: a
                  sender with no display name is shown by their address, and
                  printing it twice reads as a rendering fault. */}
              <span className="msg-ident">
                {m.from_display ? (
                  <span
                    className="msg-addr mono"
                    data-mail-address={m.from_addr}
                    onContextMenu={(e) => onPartyContextMenu(e, m.from_addr)}
                  >
                    {m.from_addr}
                  </span>
                ) : null}
                {/* Next to the address, because the address is what it makes a
                    claim about. A mark anywhere else in the header is a mark
                    about "the message", which is not what it means. Outside the
                    truncating span, so a long address shortens and the mark
                    still shows — losing it silently would be the one omission
                    here that matters. */}
                <SenderAuth messageId={m.id} />
              </span>
            </span>
            {showRecipients && (
              <span className="msg-to">
                {/* Bcc appears wherever the header was kept, which is mostly
                    your own copy: who you blind-copied, as Apple Mail and
                    Thunderbird show it.

                    Each person is their own element. The line used to be one
                    string of display names, so Copy could only write the name
                    a context click had selected. The address lives on the
                    element, paired by index with the label, and the menu reads
                    it from there. */}
                {recipientRoles({
                  to: m.to,
                  toAddrs: m.to_addrs,
                  cc: m.cc,
                  ccAddrs: m.cc_addrs,
                  bcc: bccLabels,
                  bccAddrs,
                }).map((role, i) => (
                  <Fragment key={role.id}>
                    {i > 0 ? ' · ' : null}
                    <RecipientRole
                      roleId={role.id}
                      labels={role.labels}
                      addrs={role.addrs}
                      onPartyContextMenu={onPartyContextMenu}
                    />
                  </Fragment>
                ))}
              </span>
            )}
          </div>
        </div>
        {/* Unsubscribe first, then the time. The offer belongs to the sender
            and the time belongs to the message, and with the time in front the
            right-hand edge of the header jumped between messages depending on
            whether a list header happened to be present. */}
        {(onReply || onForward) && (
          <Unsubscribe
            messageId={m.id}
            sender={m.from_display || m.from_addr}
            onToast={onToast}
            later={later}
            onComposeMailto={onComposeMailto}
          />
        )}
        <Tip label={fullTime(m.date_ms)}>
          <time className="mono msg-time" dateTime={new Date(m.date_ms).toISOString()}>
            {messageTime(m.date_ms)}
          </time>
        </Tip>
        {/* Answering *this* message, as against the row at the foot of the
            conversation, which answers the newest. A thread is a sequence of
            different questions from different people, and forwarding one
            message out of the middle of a long one had no other way to happen.

            Absent in the popped-out window, which has no composer to open. */}
        {(onReply || onForward) && (
          <div className="msg-acts">
            {onReply && (
              <Tip label={t('msg-reply')}>
                <button
                  type="button"
                  className="act-icon"
                  aria-label={t('msg-reply')}
                  onClick={() => onReply(m.id, false)}
                >
                  <Icon icon={ReplyIcon} size={15} />
                </button>
              </Tip>
            )}
            <MenuProvider placement="bottom-end">
              <Tip label={t('msg-actions')}>
                <MenuButton className="act-icon" aria-label={t('msg-actions')}>
                  <Icon icon={MoreVertical} size={15} />
                </MenuButton>
              </Tip>
              {/* Icons and a .menu-label, like every other menu in the app.
                  These items were bare text, which left this one menu sitting
                  a few pixels out of line with the ⋮ next to it and made the
                  three verbs harder to tell apart at a glance than anywhere
                  else they appear.

                  Reply is here as well as on the button beside the menu. The
                  duplication is the point: reply, reply all and forward are
                  one decision with three answers, and offering two of them in
                  a place the third is missing from is how people conclude the
                  third does not exist. */}
              <Menu portal fitViewport gutter={6} className="menu" aria-label={t('msg-actions')}>
                {onReply && (
                  <MenuItem className="menu-item" onClick={() => onReply(m.id, false)}>
                    <Icon icon={ReplyIcon} size={14} />
                    <span className="menu-label">{t('msg-reply')}</span>
                    <span className="menu-key">R</span>
                  </MenuItem>
                )}
                {onReply && (
                  <MenuItem className="menu-item" onClick={() => onReply(m.id, true)}>
                    <Icon icon={ReplyAll} size={14} />
                    <span className="menu-label">{t('msg-reply-all')}</span>
                    <span className="menu-key">A</span>
                  </MenuItem>
                )}
                {onForward && (
                  <MenuItem className="menu-item" onClick={() => onForward(m.id)}>
                    <Icon icon={ForwardIcon} size={14} />
                    <span className="menu-label">{t('msg-forward')}</span>
                    <span className="menu-key">F</span>
                  </MenuItem>
                )}
                <MenuItem
                  className="menu-item"
                  onClick={() =>
                    void api
                      .printMessage(m.id, {
                        from: t('print-from'),
                        to: t('print-to'),
                        cc: t('print-cc'),
                        date: t('print-date'),
                      })
                      .catch((e) => onToast(String(e)))
                  }
                >
                  <Icon icon={Printer} size={14} />
                  <span className="menu-label">{t('msg-print')}</span>
                </MenuItem>
                {/* The bytes as stored, for when this pane and the wire
                    disagree. Named for the message rather than "View source",
                    which in the menu bar means this project's code on GitHub. */}
                <MenuItem
                  className="menu-item"
                  onClick={() =>
                    void api
                      .viewMessageSource(m.id, {
                        title: t('source-title'),
                        copy: t('source-copy'),
                        copied: t('source-copied'),
                        copyManual: t('source-copy-manual'),
                        // Patterns, not finished sentences: the page fills the
                        // counts, because only it knows them.
                        bytes: t('source-bytes', { n: '{n}' }),
                        bytesCapped: t('source-bytes-capped', {
                          shown: '{shown}',
                          total: '{total}',
                        }),
                      })
                      .catch((e) => onToast(String(e)))
                  }
                >
                  <Icon icon={FileCode} size={14} />
                  <span className="menu-label">{t('msg-view-source')}</span>
                </MenuItem>
                {/* The exact bytes, where the source window shows a reading of
                    them. This is the copy another client opens and a test is
                    built from. */}
                <MenuItem
                  className="menu-item"
                  onClick={() => {
                    void (async () => {
                      try {
                        const suggested = await api.emlFilename(m.id);
                        const path = await api.pickSavePath(suggested, 'eml');
                        // Cancelling is an answer, not a failure.
                        if (!path) return;
                        await api.saveMessageEml(m.id, path);
                        onToast(t('msg-saved-eml'));
                      } catch (e) {
                        onToast(String(e));
                      }
                    })();
                  }}
                >
                  <Icon icon={Download} size={14} />
                  <span className="menu-label">{t('msg-save-eml')}</span>
                </MenuItem>
              </Menu>
            </MenuProvider>
          </div>
        )}
      </header>
      {/* Outside the header row. That row is the name, the time and the
          actions, and this menu is not one of them. */}
      {recipientMenu && (
        <RecipientMenu
          at={recipientMenu.at}
          copyText={recipientMenu.copyText}
          addressText={recipientMenu.addressText}
          onClose={() => setRecipientMenu(null)}
        />
      )}

      {m.has_calendar && <InvitationCard messageId={m.id} onToast={onToast} />}

      {mountBody && <MessageBody messageId={m.id} title={m.subject || t('no-subject')} />}

      {m.attachments.length > 0 && (
        <Attachments messageId={m.id} attachments={m.attachments} onToast={onToast} />
      )}
    </article>
  );
}

export function Reader({
  thread,
  view,
  full,
  finding,
  onCloseFind,
  onToggleFull,
  onPopOut,
  onAction,
  onMove,
  onMoveInbox,
  onTag,
  onSnooze,
  onReplyTo,
  onForwardFrom,
  onToast,
  later,
  onComposeMailto,
  onOpenUnread,
  onShown,
  extractionGen = 0,
}: {
  thread: Thread | null;
  /** Bumps after a re-extraction rewrites stored text. The pane drops the
   *  open message and fetches it again, so a repaired sender name reaches the
   *  card. The heading needs no help: the same bump reloads the list, and the
   *  h1 is the list row's subject. */
  extractionGen?: number;
  /** Reply to one message of the thread rather than to its newest. Absent in
      the popped-out window, which has no composer to open. */
  onReplyTo?: (messageId: number, all: boolean) => void;
  onForwardFrom?: (messageId: number) => void;
  /** Where outcomes are reported — "Saved contract.pdf", or why not. */
  onToast: (text: string) => void;
  /** Where an answer from a sender's server is reported, taken when it is
   *  asked for: an unsubscribe can come back after something else was done,
   *  and must not take that one's Undo away. Absent in the popped-out
   *  window, which has no Undo to take; `onToast` answers there. */
  later?: () => (text: string) => void;
  onComposeMailto?: (to: string, subject: string) => void;
  /** A message not yet read was opened: its card expanded by a click, or by
   *  `[` and `]`. How a reply that landed while the conversation was open
   *  gets read — when it is opened, not when it arrives. */
  onOpenUnread?: () => void;
  /** The messages on screen opened, for the conversation shown: a reply the
   *  list catches up with after the pane already showed it has been seen. */
  onShown?: (threadId: number, messageId: number) => void;
  /** Which view is open, so the destructive action can mean the right thing. */
  view: string;
  /** Reading pane has the window to itself. */
  full: boolean;
  /** Find-in-conversation is up. Owned above, because ⌘F is a global key and
   *  the bar has to survive this pane re-rendering under it. */
  finding?: boolean;
  onCloseFind?: () => void;
  /** Both optional, and omitted rather than disabled where they mean nothing —
   *  a conversation already alone in its own window can be neither expanded
   *  nor popped out again, and a button that does nothing is worse than one
   *  that is not there. */
  onToggleFull?: () => void;
  onPopOut?: () => void;
  onAction: (kind: ActionKind) => void;
  onMove: () => void;
  onMoveInbox?: () => void;
  onTag: () => void;
  onSnooze: () => void;
}) {
  const [cards, setCards] = useState<ThreadIndexRow[]>([]);
  const [details, setDetails] = useState<Map<number, ThreadMessage>>(() => new Map());
  const [loadedThreadId, setLoadedThreadId] = useState<number | null>(null);
  const [expanded, setExpanded] = useState<Set<number>>(new Set());
  // The message that was the conversation's newest when it opened. It and
  // everything after it are drawn below the virtual stack (see `pinned`).
  const [pinFrom, setPinFrom] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  // Which message [ and ] move from. Separate from `expanded` because you can
  // have several open at once and still be reading one of them.
  const [focused, setFocused] = useState<number | null>(null);
  const bodyRef = useRef<HTMLDivElement>(null);
  const pinnedThread = useRef<number | null>(null);
  const olderSizeRef = useRef(0);
  const loadedThreadIdRef = useRef(loadedThreadId);
  loadedThreadIdRef.current = loadedThreadId;
  const cardsRef = useRef(cards);
  const olderRef = useRef<ThreadIndexRow[]>([]);
  const newestIdRef = useRef<number | null>(null);
  const focusedRef = useRef(focused);
  focusedRef.current = focused;
  const threadIdRef = useRef(thread?.thread_id);
  threadIdRef.current = thread?.thread_id;
  const detailsRef = useRef(details);
  detailsRef.current = details;
  const onOpenUnreadRef = useRef(onOpenUnread);
  onOpenUnreadRef.current = onOpenUnread;
  const onShownRef = useRef(onShown);
  onShownRef.current = onShown;
  const extractionGenRef = useRef(extractionGen);

  // With the other hooks, above the empty-pane early return: a hook called
  // after it runs on some renders and not others, which is not a hook.
  const hoveredLink = useHoveredLink();

  // Scrolling a long message from the keyboard.
  //
  // Nothing else can do this. The body renders in a sandboxed frame that is
  // sized to its own content and told not to scroll, so there is no scrollable
  // region inside it; the scroll lives out here, on a div the frame cannot
  // reach. And once the frame has focus — which it does the moment anyone
  // clicks a message — every key goes to it, and only the *identity* of the key
  // comes back out. So the app has to do the scrolling on the frame\'s behalf.
  //
  // Listening on window rather than the element for exactly that reason: the
  // forwarded keys are re-dispatched there, and a listener on the div would
  // never see the ones that matter most.
  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      // The same rule as every other single key, though these only scroll.
      if (!mailKeyAllowed(e)) return;
      const body = bodyRef.current;
      const reader = body?.closest('.reader');
      // Only when the reading pane is where the user is. Otherwise Space would
      // scroll a message while they were working down the list.
      if (!body || !reader || !reader.contains(document.activeElement)) return;
      // Not while a control has focus. Space on a focused button means press
      // it, and stealing that to scroll would break every action in the header
      // for anyone working without a mouse.
      const on = document.activeElement as HTMLElement | null;
      const tag = on?.tagName;
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'BUTTON' || tag === 'A') return;
      if (on?.getAttribute('role') === 'button' || on?.isContentEditable) return;

      const page = body.clientHeight * 0.9;
      const by =
        e.key === ' ' ? (e.shiftKey ? -page : page)
        : e.key === 'PageDown' ? page
        : e.key === 'PageUp' ? -page
        : e.key === 'ArrowDown' ? 60
        : e.key === 'ArrowUp' ? -60
        : null;

      if (by !== null) {
        e.preventDefault();
        body.scrollBy({ top: by, behavior: 'instant' as ScrollBehavior });
        return;
      }
      // Home and End are the "start again" and "how does it end" keys, and on
      // a long message both are otherwise a lot of scrolling.
      if (e.key === 'Home' || e.key === 'End') {
        e.preventDefault();
        body.scrollTo({ top: e.key === 'Home' ? 0 : body.scrollHeight, behavior: 'instant' as ScrollBehavior });
      }
    }
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);


  useEffect(() => {
    let live = true;
    setError(null);
    if (!thread) {
      return;
    }
    const requested = thread.thread_id;
    // The conversation's newest, which the engine put on the row. Opening
    // it here rather than the row's own message is what keeps the pane
    // from painting one body and then swapping it for another.
    const openId = thread.newest.id;
    const hold = keepExistingPane({
      loadedThreadId: loadedThreadIdRef.current,
      requestedThreadId: requested,
    });
    const genChanged = extractionGen !== extractionGenRef.current;
    extractionGenRef.current = extractionGen;
    if (genChanged && hold) {
      setDetails((prev) => {
        if (!prev.has(openId)) return prev;
        const next = new Map(prev);
        next.delete(openId);
        return next;
      });
    }
    const applyFat = (fat: ThreadMessage) => {
      setDetails((prev) => {
        const next = new Map(prev);
        next.set(fat.id, fat);
        return next;
      });
    };
    if (!hold) {
      setCards([]);
      setDetails(new Map());
      setExpanded(new Set([openId]));
      setFocused(openId);
      setPinFrom(null);
      void api
        .threadMessage(openId)
        .then((fat) => {
          if (!live || !fat) return;
          applyFat(fat);
        })
        .catch((err: unknown) => {
          api.log(`thread_message FAILED id=${openId}: ${err}`);
        });
    }
    api
      .threadIndex(requested)
      .then((index) => {
        if (!live) return;
        setCards(index);
        setLoadedThreadId(requested);
        const last = index[index.length - 1];
        if (!hold && last) {
          setExpanded(new Set([last.id]));
          setFocused(last.id);
          setPinFrom(last.id);
        }
        api.log(`thread_index ok thread=${requested} messages=${index.length}`);
        if (!last) return;
        // Already in flight on a first open. Fetch the index's newest only
        // when it is not the one the row named (mail that arrived between
        // the listing and the open), or when the held conversation grew and
        // that row is not hydrated yet.
        // First open already fetched openId. A held conversation used to
        // skip this too, so a rewritten subject never reached the h1.
        if (!hold && !genChanged && last.id === openId) return;
        return api.threadMessage(last.id).then((fat) => {
          if (!live || !fat) return;
          applyFat(fat);
        });
      })
      // Never swallow this: an empty reading pane and a failed call look
      // identical to the user, and only one of them is worth reporting.
      .catch((err: unknown) => {
        if (!live) return;
        setError(String(err));
        if (!hold) setLoadedThreadId(null);
        api.log(`thread_index FAILED thread=${requested}: ${err}`);
      });
    return () => {
      live = false;
    };
    // The count as well as the id: a reply landing in the open conversation
    // changed the header's "3 messages" and not the cards until you left
    // and came back. Same thread, so the pane is held and only the index
    // and the newest message are fetched.
  }, [thread?.thread_id, thread?.message_count, thread?.newest.id, extractionGen]);

  // [ and ] walk the conversation. Handled here rather than in the global map
  // for the same reason j/k live in the list: the keys mean "within the thing
  // in front of you", and the component holding that thing is the only one
  // that knows what is in it.
  //
  // Moving expands what it lands on. A navigation key that leaves you looking
  // at a collapsed line has not taken you anywhere.
  const virtualizerRef = useRef<{
    scrollToIndex: (index: number, opts: { align: 'auto' }) => void;
  } | null>(null);
  const hydrate = useCallback((id: number) => {
    if (detailsRef.current.has(id)) return;
    void api
      .threadMessage(id)
      .then((fat) => {
        if (!fat) return;
        setDetails((prev) => {
          const next = new Map(prev);
          next.set(fat.id, fat);
          return next;
        });
      })
      .catch((err: unknown) => {
        api.log(`thread_message FAILED id=${id}: ${err}`);
      });
  }, []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      if (e.key !== '[' && e.key !== ']') return;
      // The rule every single key obeys; see `mailKeyAllowed`. Kept here, [
      // and ] stepped and read messages from the composer's toolbar.
      if (!mailKeyAllowed(e)) return;
      if (loadedThreadIdRef.current !== threadIdRef.current) return;

      const list = cardsRef.current;
      if (list.length === 0) return;
      e.preventDefault();

      const at = list.findIndex((m) => m.id === focusedRef.current);
      const nextIndex = at < 0 ? list.length - 1 : at + (e.key === ']' ? 1 : -1);
      const target = list[nextIndex];
      if (!target) return;

      setFocused(target.id);
      const newestId = newestIdRef.current;
      setExpanded((prev) => nextExpanded({ prev, add: target.id, newestId }));
      hydrate(target.id);
      if (target.unread) onOpenUnreadRef.current?.();
      const olderAt = olderRef.current.findIndex((m) => m.id === target.id);
      if (olderAt >= 0) {
        virtualizerRef.current?.scrollToIndex(olderAt, { align: 'auto' });
      } else {
        // A card below the stack, found by the card rather than its body: a
        // collapsed card has no body until this opens it, and a reply that
        // landed below the message being read opened out of sight, thousands
        // of pixels down, and was read there. After the render that opens it,
        // and only when it starts off the screen or low on it.
        requestAnimationFrame(() => {
          const body = bodyRef.current;
          const card = body?.querySelector<HTMLElement>(
            `.reader-newest[data-msg="${target.id}"]`,
          );
          if (!body || !card) return;
          const top = card.getBoundingClientRect().top - body.getBoundingClientRect().top;
          if (top < 0 || top > body.clientHeight / 2) card.scrollIntoView({ block: 'start' });
        });
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [hydrate]);

  const hold = thread
    ? keepExistingPane({
        loadedThreadId,
        requestedThreadId: thread.thread_id,
      })
    : false;
  // The newest is the index's last row once the index is here, and the card
  // the engine put on the list row until then. They name the same message
  // unless mail arrived in between, in which case the index wins.
  const conversationNewestId =
    hold && cards.length > 0 ? (cards[cards.length - 1]?.id ?? null) : null;
  const newestId = conversationNewestId ?? thread?.newest.id ?? null;
  const newestCard = thread
    ? conversationNewestId != null
      ? (cards.find((c) => c.id === conversationNewestId) ?? previewCard(thread))
      : previewCard(thread)
    : null;
  const split =
    hold && conversationNewestId != null
      ? pinnedSplit({ index: cards, newestId: conversationNewestId, pinFrom })
      : null;
  const older = split ? split.older : [];
  // Drawn below the stack: see `pinnedSplit`.
  const pinned = split && split.pinned.length > 0 ? split.pinned : newestCard ? [newestCard] : [];
  const newestExpanded = Boolean(thread && (!hold || (newestId != null && expanded.has(newestId))));
  const paintedExpanded =
    newestExpanded && newestId != null ? new Set([...expanded, newestId]) : expanded;
  const mounted = bodiesToMount(paintedExpanded, newestId);
  const subject = thread?.subject || t('no-subject');
  const walkCards = hold && cards.length > 0 ? cards : newestCard ? [newestCard] : [];
  cardsRef.current = walkCards;
  olderRef.current = older;
  newestIdRef.current = newestId;

  const estimateSize = useCallback(
    (index: number) => {
      const card = older[index];
      if (!card) return COLLAPSED_ROW;
      return paintedExpanded.has(card.id) ? EXPANDED_ROW_ESTIMATE : COLLAPSED_ROW;
    },
    [older, paintedExpanded],
  );

  const virtualizer = useVirtualizer({
    count: older.length,
    getScrollElement: () => bodyRef.current,
    estimateSize,
    getItemKey: (index) => older[index]?.id ?? index,
    overscan: 8,
    useFlushSync: false,
  });
  virtualizerRef.current = virtualizer;

  useEffect(() => {
    virtualizer.measure();
  }, [expanded, virtualizer]);

  // What is on screen opened, said once per change rather than per render.
  const shownThread = thread?.thread_id ?? null;
  const shownIds = [...paintedExpanded].join(',');
  useEffect(() => {
    if (shownThread == null || !onShownRef.current) return;
    for (const id of shownIds.split(',')) {
      if (id) onShownRef.current(shownThread, Number(id));
    }
  }, [shownThread, shownIds]);

  // A new conversation starts with the row on screen. Older rows arriving
  // above it grow the stack; add that growth to scrollTop so the pinned
  // body stays where it was.
  useLayoutEffect(() => {
    if (!thread) {
      pinnedThread.current = null;
      olderSizeRef.current = 0;
      return;
    }
    if (pinnedThread.current !== thread.thread_id) {
      pinnedThread.current = thread.thread_id;
      olderSizeRef.current = 0;
      if (bodyRef.current) bodyRef.current.scrollTop = 0;
    }
    const body = bodyRef.current;
    if (!body) return;
    const size = virtualizer.getTotalSize();
    const delta = size - olderSizeRef.current;
    olderSizeRef.current = size;
    if (delta !== 0) body.scrollTop += delta;
  }, [thread?.thread_id, older.length, virtualizer]);

  if (!thread) {
    return (
      <section className="reader" aria-label={t('reader-none-title')} tabIndex={-1}>
        <div className="empty">
          <h2>{t('reader-none-title')}</h2>
          <p>{t('reader-none-body')}</p>
        </div>
      </section>
    );
  }

  const paneReady = hold;

  return (
    // Focusable at -1: a click on the header's text puts focus in the reader,
    // not on the page, where single keys are refused while a message is
    // being written.
    <section className="reader" aria-label={subject} tabIndex={-1}>
      <header className="reader-head">
        <div className="reader-headrow">
          <div className="reader-title">
            <h1 className="reader-subject">
              {thread?.subject ? <Marked text={thread.subject} /> : subject}
            </h1>
            <div className="reader-meta">
              {thread.participants || thread.from_display || thread.from_addr}
              {thread.message_count > 1 && (
                <>
                  {' · '}
                  <span className="mono">
                    {t('reader-message-count', { count: fmtCount(thread.message_count) })}
                  </span>
                </>
              )}
            </div>
          </div>
          <div className="reader-actions">
            <Tip label={thread.starred ? t('menu-unstar') : t('menu-star')} keys={['S']}>
              <button
                type="button"
                className={`act-icon${thread.starred ? ' on' : ''}`}
                aria-label={t('reader-star')}
                aria-pressed={thread.starred}
                onClick={() => onAction(thread.starred ? 'unstar' : 'star')}
              >
                <Icon icon={Star} />
              </button>
            </Tip>
            <Tip label={t('reader-archive')} keys={['E']}>
              <button
                type="button"
                className="act-icon"
                aria-label={t('reader-archive')}
                onClick={() => onAction('archive')}
              >
                <Icon icon={Archive} />
              </button>
            </Tip>
            {/* A conversation you are reading is read by definition, so in
                practice this is the "put it back, I will deal with it later"
                gesture — which is why it belongs here and not only on the row. */}
            <Tip
              label={thread.unread ? t('reader-mark-read') : t('reader-mark-unread')}
              keys={[thread.unread ? key('read') : key('unread')]}
            >
              <button
                type="button"
                className="act-icon"
                aria-label={thread.unread ? t('reader-mark-read') : t('reader-mark-unread')}
                onClick={() => onAction(thread.unread ? 'mark_read' : 'mark_unread')}
              >
                <Icon icon={thread.unread ? MailOpen : Mail} />
              </button>
            </Tip>
            {/* Reading room, then a room of its own. Two different needs:
                one long message wants the width this window can give it, and
                a message you are working *from* wants to stay open while you
                do something else in the app. */}
            {/* No reply, reply all or forward here. This pane already offers
                all three as buttons along the bottom, again on the R, A and F
                keys, and once more in each message's own menu — a fourth
                route to the same three actions, in the same pane, is a longer
                menu and nothing else. They belong on the list row's menu,
                which had no way to reply at all, and that is where they went. */}
            <MoreMenu
              thread={thread}
              view={view}
              onPopOut={onPopOut}
              full={full}
              onToggleFull={onToggleFull}
              onAction={onAction}
              onMove={onMove}
              onMoveInbox={onMoveInbox}
              onTag={onTag}
              onSnooze={onSnooze}
            />
          </div>
        </div>
      </header>

      <div className="reader-body" ref={bodyRef} tabIndex={-1}>
        {error && (
          <div className="empty">
            <h2 style={{ color: 'var(--danger)' }}>{t('reader-failed')}</h2>
            <p className="mono" style={{ fontSize: 11.5 }}>{error}</p>
          </div>
        )}
        <div className="reader-stack" style={{ height: virtualizer.getTotalSize() }}>
          {virtualizer.getVirtualItems().map((v) => {
            const card = older[v.index];
            if (!card) return null;
            const isExpanded = paintedExpanded.has(card.id);
            return (
              <div
                className="msg-slot"
                key={card.id}
                data-index={v.index}
                ref={virtualizer.measureElement}
                style={{ transform: `translateY(${v.start}px)` }}
              >
                {isExpanded ? (
                  <Expanded
                    m={messageFromCard(card, subject, details.get(card.id))}
                    focused={focused === card.id}
                    mountBody={mounted.has(card.id)}
                    onReply={onReplyTo}
                    onForward={onForwardFrom}
                    onToast={onToast}
                    later={later}
                    onComposeMailto={onComposeMailto}
                    onCollapse={() =>
                      setExpanded((prev) => {
                        const next = new Set(prev);
                        next.delete(card.id);
                        return next;
                      })
                    }
                  />
                ) : (
                  <Collapsed
                    m={card}
                    onExpand={() => {
                      setFocused(card.id);
                      setExpanded((prev) =>
                        nextExpanded({ prev, add: card.id, newestId }),
                      );
                      hydrate(card.id);
                      if (card.unread) onOpenUnread?.();
                    }}
                  />
                )}
              </div>
            );
          })}
        </div>
        {pinned.map((card) => (
          // Keyed by message, each: a message joining these mounts a card of
          // its own rather than taking over another's frame state, and the one
          // being read keeps its frame when a reply lands after it.
          <div className="reader-newest" key={card.id} data-msg={card.id}>
            {paintedExpanded.has(card.id) ? (
              <Expanded
                m={messageFromCard(card, subject, details.get(card.id))}
                focused={focused === card.id}
                mountBody={mounted.has(card.id)}
                onReply={onReplyTo}
                onForward={onForwardFrom}
                onToast={onToast}
                later={later}
                onComposeMailto={onComposeMailto}
                onCollapse={() =>
                  setExpanded((prev) => {
                    const next = new Set(prev);
                    next.delete(card.id);
                    return next;
                  })
                }
              />
            ) : (
              <Collapsed
                m={card}
                onExpand={() => {
                  setFocused(card.id);
                  setExpanded((prev) => nextExpanded({ prev, add: card.id, newestId }));
                  hydrate(card.id);
                  if (card.unread) onOpenUnread?.();
                }}
              />
            )}
          </div>
        ))}

        {/* These answer the newest message, which is what the conversation's
            Reply means everywhere — the per-message controls in each header
            answer the one they sit on. Both routes go through the same call so
            the button and the R key cannot come to mean different things.

            Shown only where there is something to open. The popped-out window
            has no composer, and three buttons that do nothing when pressed are
            worse than three buttons that are not there. */}
        {newestCard && (onReplyTo || onForwardFrom) && paneReady && (
          <div className="reply-row">
            {onReplyTo && (
              <button
                type="button"
                className="reply primary"
                onClick={() => onReplyTo(newestCard.id, false)}
              >
                <Icon icon={CornerUpLeft} size={14} />
                {t('reader-reply')} <span className="kbd on-accent">R</span>
              </button>
            )}
            {onReplyTo && (
              <button type="button" className="reply" onClick={() => onReplyTo(newestCard.id, true)}>
                <Icon icon={ReplyAll} size={14} />
                {t('reader-reply-all')} <span className="kbd">A</span>
              </button>
            )}
            {onForwardFrom && (
              <button type="button" className="reply" onClick={() => onForwardFrom(newestCard.id)}>
                <Icon icon={ForwardIcon} size={14} />
                {t('reader-forward')} <span className="kbd">F</span>
              </button>
            )}
          </div>
        )}
      </div>

      {/* Where a browser puts it: bottom-left, over the content rather than
          displacing it, so the page does not shift every time the pointer
          crosses a link. Truncated by CSS rather than here — the beginning of
          a URL is the part that says who you are about to visit, and cutting
          it from the front to fit is how a deceptive link stays deceptive. */}
      {hoveredLink && !finding && (
        <div className="link-peek mono" role="status">
          {hoveredLink}
        </div>
      )}

      {/* At the foot of the pane, as every find bar is — out of the way of what
          you are reading, and where the eye is not. */}
      {onCloseFind && <FindBar open={Boolean(finding)} onClose={onCloseFind} />}
    </section>
  );
}
