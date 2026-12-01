# mac_mail development log

An email client for macOS aimed at low CPU, low RAM, low power and speed. Rust, native AppKit, English UI, multilingual
content (Thai, Japanese, Chinese, English, emoji). Log started 2026-11-28; this file is the record of what was built,
why, and what is still open. Keep it updated: add dated entries, correct anything that turns out wrong.

## Goals and decisions (made with the user)

| Decision | Choice | Why |
|---|---|---|
| Platform / language | macOS only, Rust | User requirement |
| UI | Native AppKit via `objc2` (not SwiftUI, not a web view) | Lowest CPU/RAM/power; list views recycle rows; same engine Apple Mail uses |
| Storage | SQLite (metadata + FTS5) + zstd bodies + content-addressed attachment files | See "Storage" |
| Search | FTS5 `trigram` tokenizer | Thai/CJK have no spaces, so word tokenizers cannot search them |
| TLS | rustls first, vendored OpenSSL fallback, independent of the macOS TLS stack | User preference. rustls refuses the CBC suites the user's own servers use |
| Security policy | Support everything, never silently: show a security level, warn on any drop | User: "support all, note the warning" |
| Certificates | Mozilla root list + per-account pinning by SHA-256 of the leaf | Servers with expired certs must still work, but only the exact certificate the user accepted |
| Passwords | macOS Keychain only, `Secret` type in memory | Never in files or the database |
| Server deletions | Forget the server location, KEEP the local message | The local archive must never lose mail |
| Message-level crypto (S/MIME, PGP) | Planned, not built | Discussed; S/MIME first (Keychain support), PGP later |

## Layout

```
crates/core   (mail-core)  store, mbox import, MIME render/compose, outbox, search
crates/sync   (mail-sync)  TLS, IMAP sync, SMTP, outbox sender, engine loop, Keychain, mocks
crates/app    (mmail)   AppKit windows (main + compose), model, sync bridge, self-tests
docs/DEVLOG.md             this file
```

Examples (run with `cargo run --release -p <crate> --example <name> -- args`):
- core: `import_mbox`, `import_tree`, `verify_store`, `bench_search`, `bench_list`, `dedup_probe`
- sync: `account_cli` (accounts, Keychain, `set-smtp`), `send_cli` (compose+queue+send ONE message; dry run unless `--yes`), `sync_env` (one-shot sync), `watch` (run the engine N seconds),
  `tlsinfo` (negotiated TLS per host), `trust_cert` (inspect / pin a server certificate)
- app: `cargo run --release -p mmail -- [STORE_DIR] [--no-sync]`; test modes `--selftest`, `--selftest-fixture`,
  `--snapshot=PATH.png` (the app renders its own window to a PNG; screen capture is blocked for the terminal)

## Status by task

1. **Full archive import + search benchmark** - DONE
2. **Attachment dedup** - DONE
3. **Sync loop** (IDLE, reconnect, flags, deletions, multi-account) - DONE
4. **Keychain credentials** - DONE
5. **AppKit UI** - DONE (read-only; see gaps)
6. **SMTP send** - DONE in code and tests (client, outbox, compose window, reply); a REAL send to a real server is still unverified (needs the user's OK)
7. **Archive rules** (move old mail off the server, verify-then-delete) - NOT STARTED
8. **OAuth2 for Gmail / Outlook** - NOT STARTED (Outlook offers no password login at all)
9. **S/MIME, then PGP** - NOT STARTED

Foundation work done before task 1: Rust workspace; multilingual decoding + trigram search; hybrid body storage;
IMAP connection probing; TLS policy design; certificate pinning; downgrade alerts.

## Storage design

- `msg`: one row per distinct message, keyed by blake3 of the raw bytes (`hash`, UNIQUE). Bodies are zstd.
  Small ones are inline in SQLite; larger go to `blobs/` files.
- **Attachment dedup**: attachment bodies >= 16 KB (as encoded in the message) are cut out into `parts/` files named by
  content hash; the message keeps a "skeleton" plus `msg_part` splice points. `Store::raw(id)` rebuilds the original
  BYTE-EXACT (needed so signed mail still verifies). Every message is rebuilt and compared at ingest; if it differs
  it is stored whole. Nested attachments (an email attached to an email) are not cut twice.
- `msg_fts`: contentless FTS5, trigram. Indexed body text capped at 64 KB per message. Queries under 3 characters
  fall back to `LIKE` on the subject only (so a 2-character Chinese word finds subject hits only).
- `remote(account, folder, uid, msg_id, flags)`: where a message lives on a server; flags are per location.
- `folder_state(account, folder, uidvalidity, last_uid)`: resumable sync position.
- `account` (settings, no secrets), `account_trust` (pin, best TLS level + backend seen, allow_insecure).
- WAL mode + `busy_timeout`: the UI and the sync thread each hold their own connection.

## Measurements (all on the user's real data unless noted)

| What | Result |
|---|---|
| Archive | 50 mbox files, 51,896 messages, 41.1 GB read; 0 unparsable, 0 exact-duplicate messages |
| Import | 200 s without dedup, 228 s with |
| Store size | 26 GB without dedup, 20 GB with (-23%); attachments were 24.7% duplicated (signature images repeated 60-100x) |
| Integrity | all 51,896 messages rebuilt byte-exact from the deduplicated store (100 s) |
| Search | median 2-4 ms, p95 13-22 ms (terms from real subjects; Thai and Latin measured, **no Japanese/Chinese in the sample**) |
| UI queries | folders 6 ms; any list page ~1 ms incl. last rows of 52k; search 19 ms; read+render a message ~2 ms |
| App idle (release), window visible | **~49 MB footprint** (13 MB of it is the window's pixel surface), 0.0% CPU, 0-1 wake-ups/s; live sync + sender add ~3 MB. **Earlier 21-22 MB figures were wrong**: measured while the window was not composited (IOSurface 3 MB instead of 13 MB). Footprint varies with window visibility, so always check `footprint -p PID` shows IOSurface ~13 MB before trusting a number |
| Sync engine idle | ~0.2% average CPU over 48 s, 20 MB resident |
| Reference only | Thunderbird was using ~357 MB across 5 processes when checked (not a controlled comparison), roughly 7x ours |
| SQLite page cache | 8 MB/connection kept: shrinking to 2 MB saved no memory and made search 2.5x slower (19 -> 51 ms) |

## Bugs found by tests (and fixed)

1. `mail-parser` silently did not decode Shift_JIS etc. until the `full_encoding` feature was on; the first test passed by accident.
2. **Silent data loss on a dropped connection**: async-imap ends a response quietly at EOF (even `NOOP` returned OK),
   and an early version advanced the saved position past messages never received. Fix: `Strict<S>` stream wrapper
   turns EOF into an error; state advances only over messages actually stored.
3. Transaction left open after an error -> `Store::in_transaction` rolls back.
4. FTS option is `tokenize=`, not `tokenizer=`; SQL placeholder numbering (`?3` mixed with `?`) broke folder paging.
5. UI: table registered after its first `reloadData`, so the folder list reported the message count.
6. OpenSSL fallback first chose a DHE suite with a weak DH group and called it Secure -> now checks DH >= 2048 bits and tries ECDHE first.

Method note: security-relevant tests were "mutation checked" (deliberately broken, confirmed to fail, restored).

## Corrections to earlier claims (so nobody relies on them)

- I first said the user's servers had no forward secrecy; the real handshake shows ECDHE-RSA-AES128-CBC-SHA256 (forward secret, no AES-GCM).
  An `openssl` test of only ECDHE+GCM had misled me. rustls fails on them because it refuses all CBC suites.
- One private server's certificate really is expired (since mid-2023, on every port). macOS accepted it only because the
  user had stored trust overrides in the login keychain (three hosts). Our independent trust store correctly refuses it,
  hence pinning. Mozilla's current root list also lacks the old "DigiCert Global Root CA", so that chain cannot complete either.
- Secure Transport (macOS TLS) negotiated TLS 1.2 with big providers; rustls gets TLS 1.3. This was one reason to leave it.

## Security properties

- Levels: Secure (TLS 1.3, or 1.2 with forward secrecy) / Degraded (no FS, weak DH) / Insecure (TLS <= 1.1). Nothing is blocked.
- `assess()` warns when level drops below the best ever seen for the account, when rustls -> OpenSSL fallback appears
  where it was not needed before (possible downgrade attack), and always while a pinned-but-invalid certificate is in use.
- Pin: accepted only if the leaf SHA-256 matches; a valid CA-trusted certificate always works; a different invalid one is `PinMismatch`.
  Pin matching skips the hostname check on purpose (the pin identifies the exact certificate).
- OpenSSL fallback never triggers on certificate errors, only protocol/cipher incompatibility. TLS 1.0/1.1 only behind `allow_insecure` (untested).
- Passwords: Keychain only; `Secret` redacts in Debug and zeroizes on drop. The IMAP library makes its own unwiped copies while logging in.
- UI shows mail as plain text only and never loads remote content.
- Inbound mail is not controlled by this client; the user's domains publish no MTA-STS/DANE, so senders use opportunistic TLS.

## Known gaps / not verified

- **Real IDLE push from a real server was never observed** (mock only). Needs SMTP to self-send.
- **Sleep/wake**: a dead connection may go unnoticed up to 25 min. Needs a macOS wake notification.
- No local->server flag changes (mark read), no delete/archive/move, no attachment saving or attaching, no threading, no draft saving (closing the compose window discards the text), no reply-from-a-chosen-identity (uses the first account with an outgoing server), no Sent copy appended to the server's Sent folder (kept locally only).
- No STARTTLS (port 143); TLS 1.0/1.1 path untested; no CONDSTORE/QRESYNC (each full pass re-reads all flags per folder).
- Sender shown as address only (schema keeps no display name; needs a column + backfill of existing mail).
- Text tab has no clickable links (plain text); URL linkification + collapsible quotes + format=flowed are still to do. Remote images can never be loaded (no opt-in yet). Web tab: no print, no find-in-page, no dark-mode adaptation of the sender's colours. Rich tables are tab-aligned text, not a real grid.
- Per-account backend memory exists but the pin accept-UI and pin renew/clear flow do not.
- `.env` in the project still holds one plaintext password (Keychain copy exists; the user has not yet asked to remove it).
- The app is not a signed `.app` bundle. A freshly built binary's first Keychain read took 8-10 s (macOS access check); other Macs may prompt.
- Real-screen behaviour (scrolling, resizing) not seen; verified via self-tests and self-rendered PNGs only.

## Where the data lives now (since 2026-11-29)

- Real store: `~/Library/Application Support/mac_mail` (mode 700, `.metadata_never_index` so Spotlight skips it). 51,949 messages
  (51,896 imported from the Thunderbird archive + 53 synced from the server), re-verified byte-exact after the move. The 20 GB store was
  MOVED (same volume) from the session scratch folder, not copied.
- The account is registered in that store; its password is in the Keychain (service `mac_mail`). Outgoing server configured with
  `account_cli STORE set-smtp ...` (port 465 implicit TLS; the server also offers 587 STARTTLS, AUTH PLAIN/LOGIN, SIZE ~67 MB).
- Time Machine is NOT excluded (a decision for the user).

## Source data (read-only, never modified)

- Thunderbird profile: `~/Library/Thunderbird/Profiles/*.IETimport/Mail/Local Folders` (mbox, 38 GB on disk, Thunderbird "From " separators).
- Apple Mail: `~/Library/Mail/V10` (2.1 GB; ~4.1k `.emlx`, 2.7k of them header-only `.partial`). Reading it needs Full Disk Access
  Importer now exists (see "Apple Mail importer" below).
  (granted). No importer written yet.

## Tests

`cargo test --workspace`: 176 unit tests (app 10, core 111, sync 55) + 1 ignored (real Keychain round-trip:
`cargo test -p mail-sync keychain -- --ignored`). UI wiring: `mmail --selftest-fixture` (synthetic store, also checks refresh from
another thread) and `--selftest STORE` (read-only on a real store). Sync logic is tested against an in-process mock IMAP server
(`crates/sync/src/mock.rs`): flags, expunge, UIDVALIDITY reset, batching, dropped connection, IDLE wake, shutdown.

## 2026-11-29: task 6, SMTP send (and moving the data)

Built: `compose` (draft -> RFC 5322, 7-bit CRLF, RFC 2047/2231 via mail-builder; refuses header injection and non-ASCII addresses; bcc never in headers;
recipient parsing; reply / reply-all drafts with quoting and threading headers), `outbox` (durable queue in the store: Outbox -> Sent folder,
retry 1m/5m/15m/1h/4h then give up, crash recovery, atomic claim), `smtp` (own client over our TLS layer: implicit TLS and STARTTLS, AUTH PLAIN/LOGIN,
pinning + OpenSSL fallback + security level, dot-stuffing, SIZE check), `outbox::run_outbox` (sender loop, wakes on new mail), compose window
(New/Reply/Reply All, autocorrect off, errors keep the text).

SMTP safety rules (each has a test that was mutation-checked): never send credentials before TLS; STARTTLS mandatory (no downgrade); bytes injected after the
STARTTLS reply abort the send; one bad recipient aborts the whole send (no partial delivery); server lines are length-limited and every wait has a timeout;
a rejected password is permanent (no retry loop that could lock the account); errors never echo the password.
Semantics to remember: delivery is AT-LEAST-ONCE (a crash after the server accepted but before we recorded it sends again).

Bugs found by tests: (1) `do_send` held a RefCell borrow of the model while `refresh_all` needed a mutable one: the app would have PANICKED on the first real Send;
(2) test fixtures were sometimes wrong (size limit above the sample size; hard-coded Message-ID prefix) - fixed, not product bugs.

Measurement correction: see the table above (idle footprint ~49 MB, not 21-22 MB).
Snapshot note: the offscreen renderer omits the window background, so dark-mode (white) labels vanish on the transparent PNG; compose snapshots force light appearance. A layout self-test checks all controls exist inside the window.

## 2026-11-29 (later): content rendering fixes, found by the user comparing with Thunderbird

The user's screenshot (same message in both clients) showed: a huge block of `คำอธิบาย: คำอธิบาย: ...` in mac_mail, 3 attachments listed vs Thunderbird's 1.
Root causes (my first guess, "converter bug", was wrong for this message):
1. The message's own text/plain alternative was junk (Outlook generated 88 repeats of the image alt text). We preferred text/plain; Thunderbird shows the HTML part.
2. Inline images (Content-ID, embedded in the HTML) were listed as attachments.
3. Found while checking: the old HTML->text path (mail-parser) also printed raw CSS (`table.tblForm { width:100%...`) for HTML-only mail and glued table cells together.
4. Found from the same screenshot session: multi-word search was an exact PHRASE, so `Q431 รายงานสรุป 29/12/2023` found nothing for a subject with other words in between.

Fixes: own `html_text` converter (ignores attributes and images, drops script/style/hidden/Outlook conditional comments, full Latin-1 entity table, soft hyphens removed, tables/lists);
`choose_body` (prefer sender's plain text unless it is degenerate = one word >= 40% of >= 12 words, or a stub < 120 chars next to a real HTML body);
inline parts excluded from the attachment list; search now ANDs words (each by substring; words under 3 chars are ignored when others exist).
Bugs in my own new code, caught by tests/comparison: converter PANICKED on Thai text (sliced inside a multi-byte character; any Thai HTML mail would have crashed it); pending-newline leftovers; `&shy;` printed literally.
Validation: full archive 51,950 messages: 0 panics, 0 emptied bodies, slowest 70 ms; 20,822 bodies changed (mostly CSS/junk removed; some template stubs like "The text version with multiple lines." replaced by the real HTML body);
`loss_check` over ~7,000 changed messages found 0 with lost Thai/CJK words and one benign English pattern (that stub). Tools kept: `render_all`, `loss_check`, `inspect` (core examples).
Lesson: a comparison script that truncated its own output (`head`) once made a correct result look like data loss. Verify with counts, not by eye.

Still different from Thunderbird by design: no images/styling (text only), and the To line shows addresses only (Thunderbird substitutes names from its address book). An HTML view (WebKit, created on demand, no JS, no network, cid images only) is the planned next step.

## 2026-11-29 (later still): the four reading tabs

**Text** (plain, one font and size, nothing bold or small, headers as ordinary lines, best of plain/HTML text) | **Rich** (own renderer) | **Source** (MIME outline + raw, 1 MB cap, monospace) | **Web** (WebKit, hardened).
Only the visible tab does work; the Web engine exists only while its tab is open. Choice remembered (Text/Rich/Source), Web never restored at launch.

Engine decision (user asked: WebKit / ungoogled-chromium / Gecko / Servo / light alternatives): WebKit, behind a small interface. Chromium (372 MB installed here), Firefox (528 MB) and Thunderbird's Gecko (529 MB) fail the footprint
and patching goals; Servo (crate 0.8) and Blitz (0.3 beta) are not production-ready; litehtml would need our own drawing. Revisit Servo later.

Rich: `html_to_rich` (core) = one pass producing text + style runs (bold/italic/underline/strike/mono/headings/lists/quotes/links/image markers), ignoring sender colours and fonts. Validated on all 50,072 HTML parts in the archive:
0 malformed runs, 0 panics, slowest 17 ms; words identical to the plain converter except 2 of 2,475 sampled parts (a stray space in a token). Links: only http/https/mailto, always through a confirmation showing the REAL URL, mismatch warning when the
link text names a different host (`links.rs`, 4 tests). Embedded images (PNG/JPEG/GIF, <= 8 MB, bytes must match the claimed type) only after a per-message "Show images" click; remote images never loaded; tracking pixels dropped.

Web: layers, each tested on its own (mutation-checked): (1) sanitizer = tag AND attribute allowlist (`web.rs`, 52-payload XSS corpus incl. entity/whitespace/comment tricks); (2) CSP in the page (default-src 'none', img-src data:);
(3) WebKit content rules block every request except data:/about:; (4) page JavaScript off, non-persistent data store; (5) every click cancelled and routed through the link policy. Test: a real local TCP server counts connections;
hostile mail and hostile HTML fed straight to the engine (bypassing the sanitizer) produced ZERO connections and no script execution. If the rules cannot compile the Web tab refuses to show anything.
Measured cost while open: ~72 MB total (app 42 + 3 WebKit helper processes ~30) vs 36 MB with another tab; CPU 0.0%; helpers gone after quit/leaving the tab. (Footprint varies with window visibility; compare within one session.)

Bugs found on the way: converter sliced inside a Thai character (panic) and printed `&shy;`; rich walker lost a space when a chunk was just `&nbsp;` (judged the raw text, not the decoded); sanitizer re-emitted an attribute named `<script` (-> switched to allowlists);
a mutation of the plain-text rule initially "passed" because the mutation itself hung (invalid mutation; redone); a JS-switch mutation initially passed because the test page had its own CSP (added a test where only the switch can stop the script);
a quoted comparison script truncated its own output with `head` and looked like data loss (it was not).

## 2026-11-29 (evening): tables, and a header-decoding bug found while looking for table examples

**CORRECTED (see below): the first scan numbers in this paragraph were wrong.** Table scan of the archive (49,098 HTML messages): 60% contain any table; FIRST (WRONG) result: only 922 messages (1.9%) had a DATA table. Tables overall: 68% layout, 30% "unsure" (90% of those: 2-column, many rows, longish cells,
consistent with notification templates; only 163 look like data by shape). Data tables are WIDE (85% of messages have >= 6 columns, 562 tables 10-11 columns), SHORT (69% have 2-3 rows), usually nested in a layout table (62%),
rarely use <th> (9%; numbers 90% and a border attribute 80% are the real signals), 24% use colspan/rowspan. Analysis is fast (<= 7 ms).
Built: `analyze_tables`/`data_tables` (grid with spans expanded, title row = caption, header detection), stacked `Label: value` records for wide tables with <= 12 rows (empty cells omitted), `a | b | c` lines for narrow or long ones,
`to_tsv` (spreadsheets) and `to_markdown`, and a Copy table button (menu: spreadsheet / Markdown; tests use a private pasteboard). Validation on the whole archive: 27,891 cells, 0 lost (19 were header labels of all-empty columns, intentionally
not shown), rich == plain, 0 panics, <= 43 ms. Found by LOOKING at a real message: senders' plain-text alternatives already flatten tables, so a data table in the HTML now makes the HTML-derived text win (`choose_body_with_tables`).
Bugs on the way: a rowspan made a table look non-uniform (judge on the expanded grid); hostile colspan/rowspan amplified a few bytes into 400 KB (trailing empties trimmed, 200 KB cap).

Header bug: 846 stored subjects (1.6%, every year) contained U+FFFD: some senders split an RFC 2047 encoded word INSIDE a Thai character; mail-parser decodes words one by one. New `headers.rs` joins adjacent same-charset words
before decoding (tests: cuts inside characters, Q and B, mixed charsets, malformed words). Used at ingest and in the reading pane; `Store::repair_subjects` (+ example) repaired the 846 in 0.7 s (subject column + search index only;
raw bytes untouched). From/To DISPLAY NAMES are not yet covered by this repair.
OPEN FINDING (not fixed): the search index is built from mail-parser's `body_text(0)`, not from our cleaned text, so for HTML-only mail it still contains the old converter's CSS junk (searching "border" or "calibri" can hit). A re-index
from `render().body` would fix it (one pass over the archive).
Launch options: `mmail --open-id=N --tab=text|rich|source|web` opens a given message.

**Correction after the user's report of a mail whose partner table came out one cell per line (id 2452):** the classifier called a table "layout" when most cells contained a block element, but Outlook wraps the text of EVERY cell in one `<p>`.
Layout now needs cells with SEVERAL blocks. Corrected prevalence: **5,025 messages (10.2% of HTML mail) have a data table; 9,882 data tables (19.1% of tables)**; layout 46%, unsure 35% (of which 14.2k are 2-column notification-style tables; 1,737 look like data by shape but
have no header/numbers/border: candidates for looser rules). Corrected shape: 2-3 rows 34%, 4-10 rows 52%, 11-30 rows 9%, 31+ rows 5%; columns spread 2-12 (6+ columns: 3,599 tables); 31% use colspan/rowspan; <th in <1%; 88% top-level, 12% nested in layout.
The earlier conclusion that data tables are rare was wrong: the feature matters for about 1 in 10 HTML messages.
Also added from that message: header detection looks at the first 3 rows (group-heading rows above the labels become caption lines), a value merged down by rowspan is repeated in each stacked record (copies keep the blank merged layout), STACK_MAX_ROWS 12 -> 40.
Full re-validation on the corrected classifier: 5,025 messages, 9,882 tables (3,875 stacked, 6,007 pipe rows), 439,850 cells, 0 lost, 0 panics, rich vs plain differ on 4 messages by one space inside a token (`“ ”`), slowest 38 ms, longest output 134 KB.
Method lesson: a prevalence number from a heuristic classifier is only as good as the classifier; look at real misses (this one was found from a screenshot) before drawing conclusions.

## Next

Suggested: (with the user's OK) send ONE real test message to the user's own address with `send_cli --yes` - this also gives the first real IDLE push
observation; then archive rules, OAuth2, S/MIME/PGP. Add attaching/saving attachments, drafts, HTML view, sender names, sleep/wake handling.

## Web background, whitespace trim, reply/forward collapse

- **Web tab is always a white page.** Cause of black-on-dark: my page wrapper declared `color-scheme: light dark`. Now `only light` + `html{background:#fff;color:#000}`, and the WKWebView under-page colour is white. Self-test forces the app into dark mode and reads the computed colours (mutation-checked: old wrapper fails).
- **Archive scan (51,950 messages, `examples/body_scan`)**: 51% of plain-text bodies had trailing spaces, 70% had runs of 3+ blank lines, 68% trailing blank lines, 56–66% had leading spaces. Indented lines in blocks of 3+ are rare (5% plain, 0.7% HTML) so they are kept; isolated indentation is dropped.
- **`textnorm::normalize_text`** (all body text): trailing spaces, blank lines at top/bottom, blank-line runs -> one, isolated leading indentation removed; blocks of 3+ indented lines keep theirs. Test proves only whitespace changes (word lists equal), idempotent, 200k lines < 2 s. HTML converters also drop nbsp padding at line starts. Not yet re-measured on the whole archive after this change.
- **Reply/forward (`quotes.rs`)**: 18.4% of messages have a marker; Outlook English header blocks are by far the most common (16%), Thai blocks 0.5%, "On … wrote:" 1.4%, `>` quotes 2.5%. Median 88% of such a body is history. Detector is conservative: header block needs From + Sent/Date + Subject within a few lines, `>` runs only when they reach the end of the message (inline replies are never collapsed), a lone forward stays open. On the archive: 8,317 messages (16.0%) collapse, median 85% of text hidden, visible part never empty, slowest 19 ms.
- **UI**: Text and Rich show the newest part + a footer listing the hidden messages; a "Show N earlier messages" button reveals everything (resets when another message is selected). Source and Web never collapse. Search and Copy table are unaffected (they use the full message).
- Tests: 193 unit tests (app 10, core 128, sync 55 + 1 ignored); fixture self-test with history checks (mutation-checked: detector off -> 4 failures); real-store read-only self-test passes.
- Known gaps: HTML-only replies where the quoted part is an HTML blockquote without a text header are only caught if the converted text has a header/`>`; "Show N earlier messages" shows all at once (no per-message expand); no setting to turn collapsing off.

## Shared header block (Text + Rich)
- Both tabs now start with the same front-matter style block: `---`, From / To / (Cc) / Date / Subject / (Attachments), `---`, blank line, then the body (`Controller::header_block`). Rich draws it plain, grey, 12 pt (no bold title any more); body styling is unchanged. Self-tests updated (193 unit tests, fixture and real-store self-tests pass).

## Web tab: Clean look (default) and Original toggle
- **Scan of 49,098 HTML messages (`examples/style_scan`)**: inline font-size 61%, font-family 60%, margins 59%, empty `<p>/<div>` spacers 45%, fixed width >=500px 53%, MsoNormal (Word/Outlook) 51%, 3+ distinct font sizes in one message 46%, 3+ font families 42%, line-height 26%, runs of 3+ `<br>` 9%, `<font>` 2.7%, `<center>` 1.2%. Text under 10 px in 4.1%, over 24 px in 5.4%. Most common sizes: 11pt, 10pt, 12pt, 14pt (Word/Outlook defaults).
- Prettier/tidy-style formatting of the source was rejected: browsers ignore source whitespace, so it changes nothing visible. The variety is in styling, so the fix is in the sanitizer.
- **`web::Look { Clean (default), Original }`**. Clean = Original's sanitizing PLUS: `strip_visual_noise` removes font-size/font-family/font/line-height/letter-spacing/word-spacing/text-indent/margin* declarations (style attributes and `<style>` blocks; data: URIs and quoted strings never split), `<font size= face=>` dropped (colour kept), `tidy_structure` removes empty `<p>/<div>` spacers (not ones carrying a border/background) and squeezes 3+ `<br>` to two, and one reader stylesheet (14px/1.5 system font, paragraph spacing .7em, headings 1.5/1.3/1.15em, monospace for code, tables/cells `max-width:100%!important`). Colours, bold/italic, links, images, tables and padding are untouched. Nothing relaxes a safety rule: Clean only removes.
- UI: a "Show original" / "Show clean" button on the Web tab (only there); the choice is kept while the app runs (not saved across launches yet). Toggling reloads the page.
- Bug found by tests: `continue` inside the inner `for` of `tidy_structure` continued the wrong loop after removing a spacer (stale text, corrupt output); fixed with a labelled loop.
- Verification: the whole XSS payload list now runs under BOTH looks; window self-test computes real font sizes in WebKit (Clean: every paragraph 14px, 2 `<p>`, 2 `<br>`; Original: 40px/9.3px/48px, 3 `<p>`, 5 `<br>`, 50px margin), identical words in both, hostile message under Original still zero connections and no script. Mutation (stripping off) caught by 2 core tests + 1 window check. Over all 51,950 real messages: 0 panics, 0 differences in visible text between looks (whitespace ignored), Clean avg 1.5 ms per message, slowest 143 ms (id 2354, the 133 KB table message); HTML 2% smaller.
- Tests: 195 unit tests (app 10, core 131, sync 55 + 1 ignored); fixture and real-store self-tests pass.
- Not done: width cap is CSS-only (`max-width:100%`), fixed-width layout tables still keep their own `width` attributes when narrower than the pane; the choice is not persisted; no per-sender override.

## Earlier messages as flat cards (Text, Rich, Web) + button overlap fix
- **Button overlap**: action buttons had fixed x positions ("Show original" 280-410 vs "Copy table" at 400). Now `layout_buttons` places the visible ones left to right at natural width (look, images, expand-all, copy). Self-test checks no two visible buttons intersect; mutation (layout off) reproduces the exact overlap from the screenshot (280+130 > 400).
- **Cards (flat, all collapsed by default)**: `quotes::scan_segments` (markers) + `compose`/`compose_rich` build "newest part, then one header line per earlier message": `▸ From · date · subject` (closed) / `▾ …` (open, followed by that message's full text). Label for Gmail/Apple is the "On … wrote:" line; `>`-only quotes are "Quoted text". A forward's first message stays in the head (it is the content); only deeper ones are cards.
  - **Text**: header lines are real links (`mailblock:N`, Text view now has the link delegate); open cards get a `│ ` left rule and grey. **Rich**: headers small grey links, open cards grey + indented, runs/images carried into the card that holds them. Click toggles that card and keeps the scroll position; "Expand all (N)" / "Collapse all" button; state resets when another message is selected; Source never folds.
  - **Web**: the sanitized HTML is folded into native closed `<details><summary>label</summary>…</details>` (works with page JavaScript off, no new tags allowed from senders). Markers: Outlook web `divRplyFwdMsg` (+ the rule above it), Outlook desktop `border-top:solid #E1E1E1/#B5C4DF` header block (climbs to its wrapper `<div>`, which is how Outlook nests it), Thunderbird `moz-cite-prefix`, Gmail `gmail_quote`, `<blockquote>`, "-----Original Message-----". Conservative: needs >=20 visible chars before the first block and <=120 after the last; sibling regions end at the next header-style marker or the end of the parent; nested quotes stay inside their outer block. Both looks fold.
- **Archive (51,950 messages)**: text detector 16.0% collapsible; Web fold 8,779 messages (16.9%), 30,755 blocks (1 block: 4,961 messages, 2: 1,351, 3: 684, 4+: 1,783), 0 unbalanced pages, 0 differences in visible text, 0 panics. First attempt folded only 3.7% because Outlook desktop wraps its header in an extra `<div>` (found by probing real messages).
- **Bugs found by tests/probing**: `<blockquote` marker position (needle starts with `<`), Thunderbird reply split into two blocks (sibling region must not stop at a blockquote of the same reply), `continue` in the wrong loop (earlier), quadratic quoted-tail scan (precomputed), quadratic token scans (binary search). Early return when no marker text exists.
- **Cost**: one extra pass over the page; most pages exit early. Worst: 34 MB page (embedded images) ~0.7-0.9 s total, of which the fold ~150 ms.
- **Verification**: 205 unit tests (app 10, core 140, sync 55 + 1 ignored); fixture self-test clicks real header links in Text and Rich and reads the real DOM of the Web tab (2 closed details, labels, open one, zero connections); mutations (web fold off, cards never open) caught; real-store read-only self-test passes.
- **Not verified / gaps**: I could not look at a real chain on screen (the saved search in app preferences keeps selecting another message; I do not touch the user's preferences), and a physical mouse click was not exercised: the self-test calls the same function the link delegate calls. Web card open/closed state is separate from Text/Rich (native `<details>`). Apple "Begin forwarded message" forwards and HTML with no recognisable marker are not folded. Nested blockquote chains are one block on Web.

## Button row, no Expand all, Text/Rich same style, card indent (2026-11-29)
- Buttons were placed at a fixed y=748, but the window is taller, so they drifted into the text (screenshots). `layout_buttons` now takes y from the tab control; self-test checks buttons share its row.
- "Expand all" button removed (cards open one by one; internal toggle-all kept for tests).
- Text header block now small grey 12pt like Rich; card headers 12pt links in both. Self-test compares the two.
- Rich open cards: list/quote paragraph styles replaced the card's 14pt indent (ragged left edge); now card indent is added to list/quote indent. Fixture "List chain" + mutation check (indent off -> fails).

## Settings file, zoom, line gap, weight boost, background preparation (learned from ../mac_terminal)
- `crates/app/src/settings.rs`: `~/.config/mail/config` (`key = value`), Cmd+, creates a commented template and opens it. Keys: text_font, source_font (default: system fonts, as before), font_size 13, header_size 12, line_gap 2, weight_boost auto|on|off, boost. Read at startup (tests use defaults).
- Cmd +/-/0 (View menu): zoom in points per window for Text, Rich, Source (Web uses page zoom). Bounded -4..+24.
- Line gap via paragraph style on Text, Rich, Source (Thai marks need room). Header block and card headers use one font in Text and Rich.
- Weight boost: negative stroke width on body text (fill+stroke). Auto = dark appearance AND backing scale < 2 (so none on retina).
- Multicore: `prep.rs` computes everything non-AppKit (render, rich_body, sanitize, table detection) on a global queue (QoS user-initiated); big messages (>=48 KB) run render/rich/tables on separate threads. Main thread only reads the raw bytes and applies the result; stale results (selection moved on) are dropped; the view is cleared while waiting. Tests/snapshots run inline (`sync_prep`), one test drives the real async path.
- Measured (fixture 4 MB HTML, Rich tab, debug build): select returns in ~2 ms; rendering inline took ~1.9 s.
- Gaps: search (FTS) and list paging are still on the main thread; Web page zoom not asserted in self-test; settings are not live-reloaded; Cmd+= may need Shift (key is "+").
- Follow-up: Text and Rich header blocks (and card header lines) are now plain body text, the original white look; `header_size` setting removed. Line gap was missing on Rich's header block (paragraph style covered only the body); now one style over the whole text in both tabs, with a self-test.
- Rich emphasis: kept bold, italic, strike, mono, links; headings are bold at body size (no 1.5x scale); underline only on links; bold is the system Heavy weight (bolder than regular bold).
- Source tab removed (tabs are now Text, Rich, Web). Raw message/MIME structure is no longer viewable in the app (Store still keeps the exact bytes; `verify_all`, examples/inspect.rs). Settings key `source_font` is now `mono_font` (old name still accepted). Saved tab restore: Rich or Text only.

## Web sideways scroll (Clean look)
- Measured widths: Text and Rich are identical (pane 662 -> text view 645 -> container 621, 12pt inset, 5pt padding; both wrap, no horizontal scroller). Web viewport 662; body 621.
- Found: 91 of the newest 200 messages scrolled sideways in Web (tables with fixed widths / nowrap cells; `max-width` does not shrink tables). Clean CSS now forces `table{width:auto}`, `td,th{width:auto; white-space:normal; overflow-wrap:anywhere}` -> 1 of 200. Fixture test (1200px nowrap table) + mutation check. Original look unchanged (sender layout).
- Diagnostics: `LAYOUT_REPORT=<id>` / `LAYOUT_SCAN=<n>` with `--snapshot=x.png` print widths / count sideways-scrolling messages.
- Images (Web): width attribute or inline width now forces height:auto!important so a capped image scales proportionally instead of squeezing; height-only images keep their height. Fixture + mutation check. Rich caps images at 480pt wide keeping the ratio (fixed cap, not the pane width).
- Text history detection: Subject may be up to 60 lines below From when no blank line intervenes (wrapped To/Cc lists). Archive collapsible 16.0% -> 17.8% (+937 messages), 0 bad boundaries. Found with msg 51907 (Text did not fold, Rich did). Diagnostics: examples/one_msg, SNAPSHOT_ID=<id>.

## Table cells one-per-paragraph (Outlook) -> one line per row
- Message 51903 (a CRM account, tables pasted from Excel): every cell was its own paragraph with blank lines. Two causes: (1) Text showed the sender's plain part, which Outlook wrote cell-per-paragraph; (2) the HTML converters gave each `<p>` in a cell a blank line.
- Converters (`html_to_text`, `html_to_rich`): short one-line cells (<= 60 chars) of a non-data table share the row's line (space in plain text, tab in Rich); empty spacer cells do not break the row; the first paragraph of a cell has no blank line before it, the last none after it. Multi-paragraph and long cells keep their blank lines. Data tables unchanged (stacked / pipe rows).
- `choose_body_full`: when the HTML has a table and the plain part is cell-per-paragraph (>= 20 paragraphs, >= 75% one short line), and the HTML text holds >= 95% of the plain words, the HTML-derived text is used for Text. Archive: 312 of 30,130 messages with both parts switch; 0 of them lose >15% of plain words (`examples/shred_scan`). rich/plain equivalence unchanged (10 pre-existing ZWSP/quote differences of 12,561 HTML parts).
- Not solved: tables laid out side by side with merged cells are inherently 2-D; Text/Rich show rows left to right, not the grid. Web shows the real grid.

## Aligned columns for tables flattened to text (tab stops)
- `html_to_text` now separates merged cells with a tab too (`RichDoc::plain()` keeps tabs), so Text and Rich share the cell structure.
- UI (`align_tab_blocks`): runs of 2+ lines that contain tabs (and do not start with one) are a table block. Each column's width = widest cell measured with the real fonts (`NSAttributedString.size`, Thai/CJK/bold correct) among rows that have a following cell; tab stop = cumulative width + 18pt gap (+ the paragraph's own indent). Stops go on every row's paragraph style. A block whose last stop exceeds 85% of the pane keeps the default tab interval. Max 4000 rows, max 24 columns.
- Test: fixture "Columns test" (3 rows, one with a Thai cell): same cell lines in Text and Rich, second column at the same pen x in every row, increasing stops; mutation (alignment off) fails.
- Limits: stops are fixed at build time (not recomputed on window resize); a rowspan cell makes only its own row one column longer; a row whose first cell is empty has no leading tab so it starts in column 1.

## Grid tables, right-aligned numbers, message id line
- `table_blocks` now also renders small plain tables (not Data; no nested tables, images or links; 2-24 cols, <=500 rows, cells <= 60 chars, >= 4 text cells) from the real expanded grid: one row per line, cells tab separated, empty and rowspan-covered cells keep their column, a row starting with an empty cell starts with U+200B (leading white space is trimmed elsewhere). Header row/caption bold in Rich. Tables with links or images keep the flowing converter. rich/plain equivalence unchanged (10 of 12,561 pre-existing differences).
- UI tab stops: a column is numeric when >= 60% of its non-empty cells are numbers/"-"/%; numeric columns get RIGHT aligned stops (end at column start + widest cell), others left aligned. Self-test fixture "Grid test": same right edge for 1 / 1,250 / 33.3%.
- Header block has `Id: N` (store id) as its last line; Message > Copy Message ID (Cmd+Opt+C) copies it. Use it to name a message (`SNAPSHOT_ID=N`, `examples/one_msg`, `TAB_TIMING=N`) instead of screenshots.
- Lost vs the flowing path in grid tables: bold inside cells other than the header row.

## Plain part wrapped by the sender's client (msg 51933)
- Symptom: Text showed a line break the sender never typed (`…ทีมงาน,` / `หัวหน้า`); Rich (HTML) did not. The plain part had been wrapped at a column limit by Outlook; Thai has no spaces, so the break can land mid-sentence or even mid-word (msg 59: `การ`/`เงิน`).
- Rule (`render::rewrapped`, used by `choose_body_full`): the HTML text wins when its content equals the plain part's (ignoring whitespace and ASCII punctuation), it has the same number of paragraphs, and the plain part has more lines. Plain parts with `>` quote markers are left alone (quote folding reads them). Equal content means no words can be lost.
- Archive scan (`examples/wrap_scan`, `wrap_show`): 1,625 of 30,130 messages switch (5.4%). A first, looser rule (any extra line) would have hit 3,631, mostly blank-line noise, so the paragraph-count condition matters.
- Test: `a_plain_part_wrapped_by_the_sender_client_yields_to_the_html_paragraphs` (mutation-checked).
- Fixture self-test: the two `(0..10).find(...)` list lookups failed once ("hostile message" not in the first 10 rows); widened to 40. Cause not pinned down.
- Looser rule (msg 51935, Outlook adds `<mailto:..>` tokens and spacer lines): `rewrapped` also accepts a plain part whose every 6-character run (link tokens dropped, whitespace/ASCII punctuation ignored) occurs in the HTML text, with the HTML covering >= 90% of the plain's runs back, >= 40 characters, and at least 2 fewer lines in the HTML. Plain content is never lost; only layout changes. Scan: 6,183 of 30,130 switch in total (20.5%; strict rule alone was 1,625). A 98% variant was rejected: 1,314 extra messages would have lost up to 2% of the plain text. Test `a_wrapped_plain_part_with_link_tokens_and_spacer_lines_yields_to_the_html` (mutation-checked). Examples `wrap_scan`, `wrap_scan2` (`ONLY=<id>` for one message), `wrap_show`.

## Fold/unfold of long From/To/Cc lists
- Before: `clip()` cut a header line at 300 characters and appended a dead `… (+N more)` (N = count of ", ", so wrong for names with commas); no way to see the full list.
- Now (`recipient_line`, `header_block` in ui.rs): the lines are built from the structured recipient lists. A list over 100 characters (`LIST_MAX`) is cut between recipients (at least one is kept), N is exact, and `(+N more)` is a link (`mailfield:N`, same click path as the earlier-message cards). Expanded, the full list is shown, followed by a `(show less)` link. State is per message and per field (`open_fields`, From/To/Cc), reset when another message is selected, not stored on disk. Same header block in Text and Rich; Web has no header block.
- Bug found by the fixture run: stale link ranges from the previous message were applied to a shorter view (NSRangeException). Ranges are now cleared on every show and bounds-checked.
- Test: `recipient_checks` (fixture "Recipients test": To 40 incl. a name with a comma, Cc 30), Text and Rich; mutation-checked (links not attached -> click checks fail).
- Recipient names with list/address specials (e.g. `Doe, John`) are shown quoted (`"Doe, John" <..>`) in the header, folded or not (`recipient` in ui.rs). The fixture "Recipients test" and 205 unit tests pass.

## Scoped self-test suites
- `--only=a,b` (env MAIL_ONLY) runs named suites; `light()` fixture skips content messages. `--only=sidebar` ~1 s vs ~26 s full. Full run still required before commit.

## Apple Mail importer (2026-11-29)
- `mail_core::emlx` parses `.emlx` (count line, message bytes, plist with flags/date-received); `examples/import_applemail MAIL_DIR [STORE]` (dry run without STORE). Read-only on `~/Library/Mail/V10`; account names from `Accounts4.sqlite` (read-only, immutable). Mailbox name `AppleMail/<account>/<path>`.
- Result: 4,168 `.emlx`; 2,718 header-only `.partial.emlx` skipped (no body); 1,450 full messages read, 0 unreadable. Scratch import: 1,251 added, 199 duplicates (content already present), `verify_store` 1,251 byte-exact; re-run adds 0.
- Not done: Apple flags (read/flagged) are parsed (`to_store_flags`) but not stored (`ingest` takes no flags; bit meanings unverified against real data); `On My Mac/Outbox` (62 unsent) and Deleted/Trash are imported like any folder; partial messages need the server (IMAP) to fill in. Nothing imported into the real store yet.

## Account connection import (2026-11-29)
- `tools/export_accounts.py` (read-only; Apple `Accounts4.sqlite` immutable + Thunderbird `prefs.js`) writes `[name]` blocks: protocol, host, port, username, security, auth, SMTP host/port/security, From. No passwords are read. `mail_core::accounts_file` parses it; `account_cli STORE import-file FILE [--yes]` previews, or with `--yes` adds accounts + SMTP (no Keychain, no passwords).
- Found 17: 12 Apple IMAP (incl. Gmail), Apple Exchange (Microsoft), 4 Thunderbird POP3 (Yahoo, AOL, Hotmail, ag1 admin). Importable now: 10 (IMAP, implicit TLS, password). Skipped with reason: Gmail (oauth2), Microsoft (Exchange/EWS, oauth2), the name-mismatched account (IMAP 143 STARTTLS), 4 POP3.
- Scratch-store run only; the real store has not been touched. Account id is `username@host`, same as `add-from-env`. Passwords still need entering into the Keychain per account. `account_cli list` reads the Keychain (blocks on this machine; use sqlite to inspect).

## Decision: account management strategy (2026-11-29)
- **Secrets in the macOS Keychain, everything else in our own store.** No home-made vault: an encrypted file needs a key, and the key would live in the Keychain anyway. Keychain gives encryption at rest, per-app access control and device-lock integration.
- **Split**: passwords and OAuth2 refresh tokens -> Keychain, one item per account (service `mac_mail`, account = account id; one item per account so one locked or broken entry cannot block the others). Host/port/TLS/auth type/SMTP/From/display name/folders to sync -> SQLite `account` table. Sidebar short names, order, expand state -> settings file. OAuth2 access tokens -> memory only.
- **Real problem is prompts and latency**: the binary is unsigned, first Keychain read took 8-10 s, `account_cli list` blocks, and 17 accounts could mean many prompts. Plan: (1) signed `.app` bundle with a stable identity so "Always Allow" persists, (2) load secrets off the UI thread into in-memory `Secret`, each account on its first sync, (3) account list UI (add/edit/remove/enable, host presets, "Test connection" naming the failing step, never printing a secret) which also feeds the sidebar, (4) OAuth2 token storage with that phase.
- Removing an account deletes its Keychain item and keeps downloaded mail (as `account_cli remove` does).

## Rename to mMail (2026-11-29)
- App is now **mMail** (like ../mac_terminal -> mTerm): cargo package/binary `mmail` (was `mail-app`), window title and menu say mMail. Repo dir, data dir `~/Library/Application Support/mac_mail`, Keychain service `mac_mail` and library crates `mail-core`/`mail-sync` keep their names on purpose (renaming would orphan the store and saved passwords). Old preferences domain `mail-app` (window frames etc.) deleted; the new binary creates its own.
- Data folder moved `~/Library/Application Support/mac_mail` -> `mMail` (same volume, 57,712 files and 51,950 messages checked before/after) and the Keychain service default is now `mMail` (`crates/sync/examples/migrate_keychain.rs` copies items, verifies read-back, keeps the old one; the first account migrated, 19 chars). The old Keychain item under service `mac_mail` is still there: delete it (Keychain Access) once the app syncs fine under the new name. This supersedes "keep their names" above for the data folder and Keychain service; library crates keep `mail-core`/`mail-sync`.

## Sidebar redesign, phase 1 (2026-11-29)
- **Model** (`mail_core::sidebar`, no UI code): `Scope` (All, Mailbox prefix, Remote folder [+subtree], Account, AllInboxes, Unread, Flagged) with `count_scope`/`list_scope`/`position_scope`; `Store::sidebar()` returns groups **Favorites** (All Mail, All Inboxes, Unread, Flagged, Outbox/Sent when local copies exist), **Accounts** (one node per account, server folders as a tree), **Archive** (imported mailboxes, e.g. Thunderbird `old/...` and `AppleMail/<account>/...`). Server folder membership goes through the `remote` table, so two accounts each have their own INBOX and a Gmail message in two labels shows in both. Server-synced messages are not double-listed in Archive. Parents combine their children. Roles come from folder names (`role_of`); account short names from the username domain (country second levels handled; same-domain accounts use the part before the @).
- **UI**: the sidebar is still a source-list `NSTableView` showing a flattened tree (`model::flatten`): group headers (unselectable), indented rows, SF Symbol role icons, ▾/▸ for folders with children, right-aligned unread badge (blank at 0), double-click folds/unfolds. Folders other than accounts start folded.
- **Tests**: 7 core tests (mutation: re-listing synced mail in Archive fails), model flatten test, self-test suite `sidebar` (13 checks, ~1 s; mutation: folding broken fails 2). Full fixture run and workspace tests pass.
- **Gaps**: fold state is not saved (settings file planned); badge tab stop fixed at build (176 pt); no keyboard fold (Left/Right); no tooltip with totals; IMAP hierarchy delimiter assumed `/` (not read from the server); roles by name only (SPECIAL-USE not yet stored); counts of parents sum folder counts (a Gmail message in two labels counts twice there, the list is exact); no per-account "folders to sync"; smart mailboxes later; I saw the first rendering but not a real mouse double-click; sidebar order/names not configurable.

## Account discovery from scratch (2026-11-29)
- `tools/discover_accounts.py ENVFILE [NAME,NAME]` (stdlib Python): per `[name]` block with username (host optional), finds the best server from the domain's own DNS (MX, SRV), its own autoconfig URL, the user's own label (e.g. iCloud) and direct probing (IMAP 993, then 143+STARTTLS, never plaintext; SMTP 465 then 587). Does not read Apple Mail/Thunderbird and does not query third-party settings databases (they would learn the user's domains). Output has NO passwords (`accounts.discovered.conf`, gitignored; same format `account_cli import-file` reads).
- Passwords: in memory only; one IMAP LOGIN per account, only over a TLS connection whose certificate verified, no retries; error text is scrubbed. (The `.env` file itself is still plaintext: the Keychain import is the next step.)
- Results (17 accounts, iCloud dropped by the user): **8 work now** with IMAP 993 implicit TLS + SMTP 465 (6 accounts on mail.host1.example; 2 other accounts, one on mail.privateemail.com), login verified. **Gmail**: needs an app password. **Yahoo, AOL** (imap.mail.yahoo.com / imap.aol.com): server accepts only OAuth2 or app passwords; the account password was rejected. **Microsoft x2** (outlook.office365.com): OAuth2 only. **Expired-cert accounts x2** mail.ag1.example: certificate expired 2023-06. **Name-mismatched account** mail.d1.example: serves a valid Let's Encrypt cert for `mail.valid-name.example` (name mismatch; mail.valid-name.example itself times out). **Account B** mail.brandtwo.co.th: self-signed cert for `mail.valid-name.example`. No password was sent to the untrusted servers; their certificate details are in the output for pinning.
- Lesson: a trailing `%` in a password came from an editor with no final newline.

## Certificate pins for the expired, name-mismatched and self-signed accounts (2026-11-29)
- **Why not macOS trust**: the user had trusted these certificates in the login keychain, but the client deliberately keeps its own trust store (independent of per-user macOS overrides), so each account carries an explicit leaf SHA-256 pin. The fingerprints were taken from the servers and cross-checked: each one equals a certificate already trusted in the user's macOS keychain (read-only `security find-certificate -Z`).
- **Gap fixed**: `Account::load` ignored the stored pin and SMTP reused the default policy, so a pinned account could read mail but not send. Now `Account::load` applies the account's pin to IMAP and SMTP. New `account_trust.smtp_pin_sha256` (migrated column) for servers whose outgoing certificate differs (the name-mismatched account: IMAP 6B2C73.., SMTP 932AE3..); SMTP uses it when set, else the incoming pin.
- Pins in the settings file: `tls_pin`, `smtp_tls_pin`; `account_cli STORE import-file FILE --yes --pins` stores them (without `--pins` they are listed, never applied; a malformed pin skips the entry). `trust_cert ... FP smtp` pins the outgoing certificate.
- Verified against the real servers with a TLS handshake only (no credentials sent): without a pin all three are refused; with the right pin they connect and are flagged `PinnedInvalid` (expired / name mismatch / CA-as-leaf); a wrong pin is `PinMismatch`. Tests: `a_pinned_account_carries_its_pins...` (mutations: SMTP ignoring its pin, load forgetting the pin, both fail), pin parsing.
- **Known weak spot**: That account's certificate is Let's Encrypt (about 90 days). A leaf pin stops matching at each renewal (`PinMismatch`, never retried) until re-pinned. Better for it: verify the valid certificate against the name `mail.valid-name.example` (a per-account TLS server name) instead of pinning. Not built. The expired and the self-signed certificates are stable. Account B's certificate has CA:TRUE (`CaUsedAsEndEntity`), so it can only ever work through the pin.
- Not done: no UI to review or accept a pin (the pin is set from the command line); the pins were not imported into the real store.

## Gmail and AOL app passwords (2026-11-29)
- With app passwords in `.env`, one IMAP LOGIN each succeeded: **Gmail** imap.gmail.com:993 + smtp.gmail.com:465, **AOL** imap.aol.com:993 + smtp.aol.com:465 (both implicit TLS, `auth = password`). Importable accounts: 14 (the 12 before + Gmail + AOL). Still skipped: Microsoft x2 (OAuth2 only), Yahoo (account password rejected; user reports no app-password option for the account).
- Tool bug fixed: once `host` was written back into `.env`, `discover_accounts.py` treated it as an SMTP candidate too and picked `imap.gmail.com` for sending. Outgoing now tries `smtp_host`, then the domain's hints, and the incoming host only last.

## OAuth2 (2026-11-29)
- Built for the two Microsoft accounts (OAuth2 only) and available for Google. See `docs/OAUTH.md` (flow, registration steps, commands). Code: `crates/sync/src/oauth.rs` (PKCE, state-checked loopback receiver, HTTPS token client over our TLS layer, `OAuthSource` token cache with refresh-token rotation saved via `SecretStore::persister`), `Account.oauth`, IMAP `AUTHENTICATE XOAUTH2` (`sync::sign_in`), SMTP `AUTH XOAUTH2`, `examples/oauth_cli`. Account table gained `auth`, `oauth_provider`, `oauth_client_id`; the settings file keys `auth = oauth2`, `oauth_provider`, `oauth_client_id`.
- **Bugs found by the mock servers**: async-imap's `authenticate` does not skip the server greeting (unlike `login`), so it hung against any server until the greeting was read first; SMTP returned the intermediate 334 instead of the final 535 on a refused token.
- **Tests** (offline: mock IMAP/SMTP + local token endpoint): RFC 7636 PKCE vector, URL contents, loopback state check, token exchange/refresh/rotation, concurrent refresh shares one request, revoked refresh token -> "sign in again" with nothing sent to the mail server, refused token replaced once then reported, no password fallback for OAuth accounts, plain HTTP refused for remote hosts. Mutations (state check off, plain HTTP allowed, no invalidate on refusal, XOAUTH2 requirement removed) each fail a test.
- **Not verified live**: no client id exists yet, so no real Microsoft/Google sign-in has happened (scope names for personal accounts, `http://localhost` redirect matching, outlook.office365.com XOAUTH2 behaviour). The user must register an app (docs/OAUTH.md) and run `oauth_cli login`.
- Gaps: no UI for sign-in or "sign in again" (the app shows the sync error); Yahoo/AOL not supported; the refresh-token write by the token source is fire-and-forget (a Keychain failure is silent until the next refresh fails).

## Session summary, 2026-11-29 (what changed, in commit order)
1. Recipient names with list/address specials shown quoted; `--only=` scoped self-test suites with a light fixture (1 s vs 26 s).
2. Importers: Apple Mail `.emlx` (read-only, dry run first), account connection settings from Apple Mail and Thunderbird (`tools/export_accounts.py`, `account_cli import-file`).
3. Renamed the app to **mMail**; data folder and Keychain service moved to `mMail` (store moved, not copied; one password copied and verified); old `mail-app` preferences deleted.
4. Sidebar redesign phase 1 (core `sidebar` model + source-list tree).
5. Account strategy decision (Keychain for secrets, SQLite for settings); discovery of server settings from scratch (`tools/discover_accounts.py`); results written back into `.env` without touching username/password lines.
6. Certificate pins applied to IMAP and SMTP (bug fixed), separate SMTP pin, `import-file --pins`; pins verified against the real servers (handshake only).
7. Gmail and AOL app passwords verified; discovery bug (outgoing host) fixed; iCloud dropped.
8. OAuth2 (PKCE + loopback, XOAUTH2 for IMAP/SMTP, `oauth_cli`), tested offline only.
Open: see `docs/TODO.md` (account import into the real store, Microsoft client id, 4 untested pinned logins).

## Yahoo OAuth via an existing Yahoo registration, rewritten not extracted (2026-11-29, late)
- While our own Yahoo app registration is pending, the user chose (private use) to sign in the way the existing registered Yahoo client does instead of extracting another client's stored token: no profile decryption, that client untouched, the two clients hold independent refresh tokens. Its OAuth code is platform-bound JavaScript, not a reusable library; its issuer entry is data, and our `oauth.rs` already had the engine.
- Built: `YAHOO` provider (endpoints `api.login.yahoo.com/oauth2/request_auth` + `/get_token`, scope `mail-w`, PKCE, no client secret, the registered client's id set per account in the store only — never in this repo), `Provider.fixed_redirect = https://127.0.0.1` with paste-back sign-in (`oauth::code_from_redirect`, state-checked, hidden prompt in `oauth_cli`), and a scope-less Yahoo refresh matching the registered client's token request. `accounts_file` now accepts `oauth_provider = yahoo`. Tests: Yahoo URL shape, scope-less refresh against the mock token server, pasted-redirect parsing (mutation: removing the state check fails it). Suites: mail-core 163, mail-sync 82 passed.
- **Verified live**: paste-back sign-in succeeded (refresh token in the Keychain, verified by read-back), then `oauth_cli check` signed in to `imap.mail.yahoo.com:993` with XOAUTH2 (Secure, TLS 1.3), first against a scratch store and again after `import-file --yes` added the account (IMAP + SMTP `smtp.mail.yahoo.com:465`) to the REAL store. The scratch store was deleted. The real store now holds 2 accounts (the first account, Yahoo); the other discovered accounts remain unimported at the user's choice.
- Not verified live: Yahoo SMTP XOAUTH2 send (needs the user's explicit OK per message, as always); Yahoo refresh-token rotation over time; what happens when Yahoo approves our own app (swap client id in the account row, sign in again, discard the borrowed-client token).

## Text tab prints the sender's plain text raw (2026-12-01)
- Decision (the user's): the sender's text is not ours to judge. The Text tab shows the decoded `text/plain` part exactly (`Rendered.text_raw`: transfer encoding and charset decoded, nothing else; CRLF is drawn as a line break), in the monospace font so the sender's own columns line up, soft-wrapped at the window edge. No choosing the HTML instead, no unfolding of HTML snippets, no whitespace clean-up, no quote cards, no tab-column alignment. A message with no `text/plain` part says so and points to Rich/Web (`has_plain`).
- Left as it was: `Rendered.body` (with `choose_body*`, `plain_is_markup`, `expand_inline_html`, `textnorm`) still feeds reply drafts, and the quote cards stay in Rich and Web. The Text tab no longer uses any of it.
- Tests: `text_raw_is_the_plain_part_exactly_as_sent`; the Text-tab card, column, grid and table checks now cover Rich, or assert the raw behaviour.

## Form tables with line breaks in cells: one line per row, aligned columns (2026-12-01)
- Problem: a two-column HR form (every cell "local text<br>English text", full-width banner rows, a nested button table, links) drew in Rich as a stack of lines, because a `<br>` makes a cell several lines and then the cell is no longer "short" and never shares its row's line.
- Fix, two parts. (1) Core: for a grid-like table that is not a Data table and not drawn as a tab-grid block (it has links, or cells over 60 characters), a `<br>` inside it is a space (`TableData::br_grid`, ranges from `table_blocks`). The cells then share a line, tab separated, as short cells already did, and links and bold stay. (2) Window: `align_block` sets a hanging indent at the last tab stop, so a long last cell wraps under its column.
- Not changed: classification (`TableKind`), the tab-grid block rule (`tab_grid_ok`), Data tables, Web tab.
- Backtest (`examples/table_backtest.rs` and `ws_hash.rs`, run on a scratch copy of the real store: 55,218 messages, 31,936 with a table, 98,840 tables; reads only, prints hashes and shapes, never text). Baseline before the change, then after: 1,195 messages change (one dealer-portal sender 1,078, one HR-notification sender 82, a dozen others); in every one of them the text is identical once whitespace is removed (`ws_hash`: no word lost or moved).
- Tried and dropped: relaxing the tab-grid gates (nested block, long cells) for all tables. It newly accepted 15,906 tables and changed 14,607 messages, 14,514 of them one automated broker template, only by blank-line spacing; no gain. The targeted rule (cells with `<br>`) touches 1,220 tables instead.
- Tests: `a_form_table_with_line_breaks_in_cells_keeps_one_line_per_row_and_its_links`, `line_breaks_stay_line_breaks_in_layout_tables_and_outside_tables`, selftest `columns Rich: the last column hangs` (mutation-checked: removing either part fails its test).
- Lesson: measure on the real archive before widening a heuristic. The obvious fix (loosen the gates) was 13x the blast radius of the targeted one.

## Tables as cells in the Rich tab (NSTextTable), 2026-12-01, branch `proto/nstexttable`, off by default
- What: with `MMAIL_TABLE_GRID` set, a Data table that is not shown as stacked records, has 2 to 24 columns, at most 500 cells and no images is drawn as real cells: borders, a tinted header row, measured column widths, number and date columns right aligned, spans (`colspan`, `rowspan`), links and bold kept inside cells. Core: `html_to_rich_with(html, RichOptions { grid_tables: true })` puts each cell in the text as its own paragraph(s) and records `RichDoc::grids` (cell ranges with row, column and spans); `quotes::compose_rich` carries a grid along when the whole table is in the visible part. Window: `table_grid.rs` styles the cells with NSTextTableBlock, shares the pane out between the columns' minimum (longest unbreakable word) and preferred (longest cell) widths like a browser, and a table that does not fit makes the text container as wide as the table so the pane scrolls sideways; paragraphs outside tables keep the pane width through a negative tail indent. The next message resets the view.
- Unchanged: tables that are stacked, layout or unsure, the plain-text converter, the Text, Web and Source tabs, and everything with the switch off (backtest: the plain and Rich text of all 31,936 messages with a table is byte-identical to before).
- Found while building it (TextKit 1 / NSTextTable): (1) a cell holding Thai SARA AM (U+0E33) makes the layout stack the following cells of the row on top of one another; cell text writes it as NIKHAHIT + SARA AA (`split_sara_am`, nikhahit before any tone mark). (2) The automatic algorithm splits the columns evenly and breaks words mid-word, so widths are set (fixed layout). (3) Layout costs about 50-70 microseconds per cell on the window thread (68 cells 11 ms, 2,100 cells 140 ms), hence the 500-cell cap. (4) The pane width must come from the scroll view, not the text view: after a wide table the text view itself is wide.
- Column lines (found on a real report, 2026-12-01): a cell is drawn its asked width plus 9 points (padding and a border on each side) when the asked width binds, and a cell whose text is narrower than the asked width shrinks to the text. Two earlier mistakes put the column lines a point off in a row that has a spanning cell: the span was asked for 8.5 points less than its columns while single cells were asked for 9 less, and fractional widths were floored per cell by the layout. Now every column pitch is a whole number of points (rounded down when the columns are shared out, so the table never outgrows the pane; up otherwise) and every cell, spanning or not, is asked for the pitch of its columns less 9. `SNAPSHOT_GRID_RECTS=1` prints each cell's left edge and width per row (measured with the layout manager), and the self-test checks that a cell starting in a column starts at the same x in every row (mutation: asking spans for 1 point more fails it).
- Backtest on the archive (55,218 messages; `examples/grid_equiv.rs`): 3,256 messages (6,737 tables, 193,065 cells) would get a grid; in every one the Rich text has the same words in the same order as without it, apart from whitespace, the `|` and en dash of the old table text, the SARA AM split, and list markers inside cells (18 messages: the grid keeps a list's bullets or numbers, the old text dropped them). An `<hr>` inside a cell is skipped.
- Tests: core (`a_data_table_becomes_cells_with_spans_links_and_bold_kept`, `grid_cells_hold_thai_sara_am_...`, `tables_that_are_not_grid_candidates_flow_as_before`, `a_rule_inside_a_cell_...`, `a_grid_table_in_the_visible_part_moves_with_the_folding_...`), width sharing (`table_grid.rs`), and the self-test suite `tablecells` (cells and spans in the real view, no stacked rows, SARA AM, link, right alignment, a wide table scrolling with text around it still wrapping at the pane width, reset for the next message; mutation-checked for the SARA AM split, the tail indent and the reset).
- Not done yet: the stricter rule for stacked records (only regular tables, 8+ columns that do not fit; everything else a grid or scrolled grid), tables above the cell cap (they keep the old drawing), images inside cells, re-laying out the table when the window is resized (widths are measured when the message is shown, like the tab aligner's), a settings key instead of the environment variable, and a decision whether to turn it on by default. Selecting text in a cell and copying gives the decomposed SARA AM (Copy table reads the table data and is not affected).

## Text tab: a light tidy of the plain part (2026-12-01)
- At the user's request, the Text tab no longer shows the plain part byte for byte: `render::tidy_plain` trims the start of the text and the end of every line, drops blank lines at the top and bottom, and cuts any run of blank lines to one (never more than two line breaks in a row). Left indentation, tabs, quote marks and everything inside a line are untouched (indentation is the sender's layout; the Text tab is monospace for it). The stored message is unchanged and the Rich and Web tabs are not affected. Tests: `text_raw_is_the_plain_part_as_sent_with_only_a_light_tidy`, `tidy_plain_never_leaves_more_than_two_line_breaks_in_a_row_and_keeps_indentation`.
- Second round, same day (the user asked for inline spaces at most 1, and noticed a leading space on lines of a newsletter): `tidy_plain` also removes ONE space of indentation (a converter's leftover; two or more stay), cuts runs of spaces inside a line to one (no-break spaces count as spaces), and treats lines holding only invisible padding (zero-width space and joiners, word joiner, BOM, soft hyphen, combining grapheme joiner) as blank. Never touched: indentation of 2+, the gap after `>` quote markers, tabs, the wide space U+3000, and aligned blocks (3+ consecutive unquoted lines whose fields start at one column; numbered and bulleted lists with a hanging indent are not blocks). Real plain-text tables are rare here: 449 of 34,519 plain parts have such a block (an earlier count of about 3,200 was my loose test counting quoted text and indentation, and I said so).
- Backtest on the archive (`examples/tidy_backtest.rs`, plain parts only): 24,129 of 34,519 plain-text messages change visibly (219,891 of 4,179,078 lines, 5%); no character other than a space or an invisible one differs in any message; a second pass changes nothing. It found a panic (slicing a string by bytes in the list-marker test) and a stability bug (indentation made of no-break spaces), both fixed with tests.
- Third round (links): a blank line between two lines that are only a URL (with or without `<...>`) is removed; a blank line between a URL and text stays (it separates paragraphs). The blank lines came from empty link labels in newsletters (a message of 59 lines became 48, its links one block). 504 of 34,519 plain parts have such a blank line (2,632 of 952,561 blank lines). Backtest after this rule: no non-space character differs from the original text, no blank line is left between URL-only lines, the tidy is stable.
- Fourth round (a lone indent, found on a real message): a line indented by 2+ spaces whose nearest non-blank neighbours above and below are not indented loses its indentation (a paragraph indent or a centred leftover); runs of indented lines (code, nested quotes, signatures) and quoted lines keep theirs. Backtest: lines indented by 2+ spaces 102,582 before, 61,011 after (41% were lone lines); no non-space character differs; stable in one pass. The backtest found four ways to be unstable, all fixed with tests: a neighbour's single leading space (counted as indent but removed in the same pass), the first line of the text (trimmed whatever its indent), a space followed by a tab (is indentation, not a single space), and no-break-space indentation (earlier).

## Text tab: long links collapse to a placeholder (2026-12-01)
- What: in the Text tab every `http(s)://` URL that has something to hide (a path longer than `/`, a query or a fragment) shows as `<host/…>` until clicked; a click shows that address in place (a second click hides it), and hovering a placeholder shows the address. No length threshold (the user's decision: the median URL is 47 characters but the host is the part that matters). A bare `https://host`, `mailto:` and other schemes are left alone. When the sender wrapped the URL in `<...>` the brackets are part of the replaced text. The placeholder shows the real host: an address with a `user@` part (`https://paypal.com@evil.example/…`) shows the host after the `@` and a warning mark (`<⚠ evil.example/…>`). The state is per message and resets when another message is chosen (like the cards).
- Where: core `render::find_text_links` (run on the tidied text when the message is prepared, so the window thread only swaps text; `Rendered::text_links` holds byte ranges, the URL, the host, the user-part flag; at most 5000 per message). Window: `message_text_marked` builds the text with placeholders and `set_text_marked` gives them a `textlink:N` link (the same mechanism as the cards' `mailblock:N`) and the address as tooltip; `toggle_text_link` flips one. The stored message and the other tabs are unchanged. Selecting and copying a collapsed link gives the placeholder; opening it first gives the address.
- A URL ends at a space, `<`, `>`, `"` or the first non-ASCII character (Thai text glued to a link); trailing `. , ; : ! ? ' *` and an unbalanced `)` or `]` are not part of it.
- Backtest (`examples/link_backtest.rs`, plain parts of the archive): 5,640 of 34,519 messages have a link that collapses; 29,663 links (13,167 wrapped in `<>`, 12,529 over 150 characters); no address with a user part; no invalid range; the placeholders hide 3.1% of all plain-text characters.
- Tests: six core tests (finding, brackets, nothing-to-hide cases, punctuation and glued text, the user part, any script without panics, `render` lists them) and the self-test suite `textlinks` (placeholders, no threshold, bare host and mailto untouched, user part, a click opens only that link, a click closes it, the next message starts collapsed, same font and size as the text around, opening all gives the sender's text); mutation-checked (the reset between messages, the user part taken as the host).
- Not done: an "Expand all links" control (the cards' button no longer exists in the Text tab), a setting to turn the collapse off, links in the Rich tab.
- Fifth round (found on a Thai memo): runs of en spaces (U+2002), which Word writes between a label and its value, were not collapsed because only the ordinary and the no-break space counted as spaces. Now every Unicode space separator counts as one (no-break, Ogham U+1680, U+2000..U+200A, narrow U+202F, medium U+205F); the ideographic space U+3000 stays, since CJK text indents paragraphs with it. 251 of 34,519 plain parts have such spaces (104 as runs), 13 have U+3000. Backtest unchanged in its guarantees: no other character differs, stable in one pass.

## A blank line after a table block that ends its cell (2026-12-01)
- Found on a real message (a parts statement): the stacked records were followed directly by the next paragraph. The converters ask for a blank line after a table block (`pending_nl = 2`), but when the block is the last thing in a cell of the mailer's layout table, closing the cell cut the pending line breaks to 1 (the rule that stops a cell's last paragraph adding a blank line). A `block_gap` flag now keeps the blank line until the next text is written; ordinary last-in-cell paragraphs are unchanged. Both converters (`html_to_text`, `html_to_rich`) and the cell-drawing path.
- Backtest on the archive (`table_backtest` hashes, `ws_hash` for content): 775 of 31,936 messages with a table gain that blank line (763 plain, 681 Rich); no content differs beyond whitespace. Test: `a_blank_line_follows_a_stacked_table_even_when_it_ends_its_cell` (mutation-checked).

## Rich and plain converters: a second <br> and an empty block are a blank line (2026-12-01)
- Found on a real message (an editor's mail whose paragraphs are `<div>`s separated by `<div><br></div>`): the Web tab showed a blank line between the paragraphs, Rich none. The converters keep a count of line breaks owed before the next text and each break only raised it to at least 1, so a second `<br>` (or `<div><br></div>` between two divs) added nothing, where a browser draws a line for each. Now a `<br>` on a line that has no text yet (after another `<br>`, or alone in an empty block) asks for a blank line, as does an empty `<div>` holding only `&nbsp;`; never more than one blank line in a row. A `<br>` after text, adjacent divs and `<div>text<br></div>` are unchanged. Both converters (`html_to_text`, `html_to_rich`), kept equal.
- Backtest on the archive (`examples/html_hash.rs`, run on the build before and after; exact and whitespace-free hashes of both converters over all 52,517 HTML messages): 10,844 messages (21%) change; in every one the words are the same ignoring whitespace; 10,813 gain blank lines (51,323 in total) and none loses any. Test: `a_browser_draws_a_second_br_and_an_empty_block_as_a_blank_line_so_do_we_never_more_than_one` (mutation-checked).
- Not changed (a separate, larger visual change): Word paragraphs. Word declares `margin: 0` for `p.MsoNormal`, so Outlook shows them tight with a blank line only where the author left an empty paragraph, while Rich still puts a blank line between every `<p>`; 22,811 messages declare it.
- Sixth round (option 3, chosen by the user after a newsletter whose headings stayed indented): each paragraph (lines between blank lines) loses the indentation its lines have in common (a heading alone in its paragraph goes flush left; a block such as code at 4, 4, 6, 8 keeps its shape at 0, 0, 2, 4; a whole indented message goes flush left); a paragraph with an aligned block or a quoted line is left as it was. The old "lone indented line" rule shrank to a paragraph's first line over flush-left lines (a typewriter paragraph indent), because applied to any line it also flattened a sub-item between two flush lines. Order matters for stability: single leading space, common indent, the single space that can be left, then the first-line rule (the backtest found 296 unstable messages before the second single-space pass). Backtest: indented lines (2+ spaces, unquoted) 61,011 before this round, 20,480 after (102,735 with the first tidy only); no non-space character differs; stable in one pass.
- What is left (20,489 lines in 3,545 messages, 10%): 12,972 in runs of adjacent indented lines (structure, kept); 2,344 alone as the last line of a paragraph (a caption under a flush line, e.g. "   Caption" under a link); 5,162 alone in the middle of a paragraph. The last two are the open question: stripping them also flattens a single sub-item.
- Seventh round (the user said yes to the open question): an indented line with no indented line next to it (the line before and the one after are flush left, blank or missing) goes flush left: a caption under a link, a single stray indent, a paragraph indent. This replaces the "first line of a paragraph" rule (`isolated_indents`). Runs of two or more adjacent indented lines (code, nested lists, signatures) keep their indent. Cost accepted by the user: a single sub-item between flush lines is flattened. Backtest: indented lines (2+ spaces, unquoted) 20,480 before this round, 12,979 after (what is left are runs); no non-space character differs; stable in one pass. The four messages the user had pointed at have no line left that starts with whitespace.

## Web: a blocked remote image keeps the sender's box (2026-12-01)
- Remote images are still never fetched (no URL in the page, CSP and the network rules unchanged). What changed is the hole they left: `height:auto!important` on any image with a width collapsed a missing picture to a line, so a banner, a logo row or a spacer stopped holding the layout the message was built on.
- A blocked image whose width and height are both px or pt (attributes or style) is given a 1×1 transparent gif (`img-src data:` already allows it) and `aspect-ratio` of the declared size. The existing cap (`max-width:100%`, height follows) then scales that box the way a loaded image of that size would scale. A height with no px width (a `width="100%"` bar) keeps an explicit height and is marked `data-keep-height` so the `height:auto!important` rule does not wipe it. A hairline (the short side ≤ 2px) is the same box with no grey fill. An image with no size we can read is unchanged: no stand-in, the alt text remains, the address is still dropped. Embedded images are untouched, and a sender cannot set `data-blocked` / `data-keep-height` / `data-spacer` to opt a real image out of the scaling rule.
- Both looks. Clean's table reflow is unchanged. Tests: `a_blocked_remote_image_keeps_the_box_the_sender_declared`; self-test on the Web tab measures the banner (600×200 ratio), an 80×40 logo, a 20×40 gap, a 12px-tall percent bar and a 1×1 tracker, and checks the host is absent.
- A newsletter slice usually states only the width (`width="600"`/`150`/`300`) and `height:auto`: the height belongs to the picture and is not in the message (message 55225, a Bee/Iterable template, is that shape: 24 of its 27 images). Such an image gets a stand-in of `width:Npx;max-width:100%;height:32px` (a thin strip, flagged `data-keep-height`) (N is the width attribute, else a px width in the style; a bare `100%` or a width of 3px or less gets none). A percentage max-width counts as zero in a cell's minimum width, so cells shrink as before and a row of slices stays a row; where a cell has room the stand-in grows to N. Tables and cells are NOT rewritten (a first draft pinned widths with `!important` and `table-layout:fixed` on every ancestor table; dropped: it would have split an image column and a text column into equal halves). Using `width:100%;max-width:Npx` instead collapses every slice to 48x24 in an auto cell: the self-test fails on that mutation. No height is guessed: 95 real images fetched from 19 newsletters (one-off, user-approved, plain curl, stored outside the repo) have true height/width from 0.15 to 1.25 (median 0.56); the best constant is off by about 2x and only 43% fall within x1.5, and a mail's total image height is 0.13x to 2.9x of a 2:1 guess. So only the columns and widths are kept; vertical positions differ from the sender's. A differential test (9 layouts, real PNGs at design size against the stand-ins, in WebKit) shows left edge and width agree to 0.0px; the mutations `width:100%;max-width:N` and no stand-in fail 8 and 7 of the 9. The real fix is loading the images (not built: it needs a user-triggered fetch outside the Web view and a rule change).
- Backtest on a copy of the real store (55,255 messages, both looks): remote images blocked 18,650, of which 14,527 (77.9%) in 4,025 messages now get a stand-in (the committed code: 3); average 4.66 ms for both looks, the same as before (4.65 ms); no `src`, `srcset` or `url(http` attribute in any page that is not a data: image (the 20 hits are escaped text such as `&lt;img src=...` in signatures, identical before and after). Tests: `a_remote_slice_with_only_a_width_keeps_a_band_that_shrinks_with_its_cell`; the Web self-test measures a band, four equal cells, two equal cells, three cells with no widths, an image beside a text column (the text keeps more room) and nested tables, with no sideways scroll.

## Web: Clean keeps the sender's layout, fixes what it broke (2026-12-01)
- Findings from Klook (id 55225), AIA (55211) and Instagram (54740): Clean was changing layout it should not. (1) It stripped every `margin*`, including `margin:0 auto`, the way Bee/Iterable centre a 600px column. (2) `table{width:auto!important}` and `td,th{width:auto!important}` shrink-wrapped every table, so a centred column lost its room and an icon row packed together. (3) `table,td,th,div{max-width:100%!important}` replaced the sender's own `max-width:600px` container (Instagram) with the whole window. (4) An `<h1 style="font-size:11px">` (AIA footer lines) lost its size and fell back to the heading size, 21px.
- Now: the auto sides of a margin are kept (`margin:0 auto` becomes `margin-left:auto;margin-right:auto`; the other sides are still noise). A table with a fixed pixel width (attribute or style) gets `width:min(Npx,100cqw)!important` (`body{container-type:inline-size}`; 100cqw is the body's own width, without the scrollbar and margins), because the engine ignores `max-width` on a table (without it a 600px or 1200px table scrolls sideways again); percentage and missing widths are left alone. A cell with a percentage `width` attribute keeps it; other cells are `width:auto`. The page's `max-width:100%` is a default, no longer important, so the sender's `max-width:Npx` wins; a sender `min-width` is ignored (the page keeps `min-width:0!important`): a rewrite was tried, but removing it changed nothing on Instagram, so it was dropped. A cell that states a width (attribute or style) keeps it; only cells with none are `width:auto`. NEVER put a percentage inside `min()` or `max-width` here: while the engine sizes a shrink-wrapped parent table the percentage is unresolved, so the parent sizes itself to the text and not to the stated width (measured twice: a 402px column became 525px; on Instagram, id 54740, the canvas was 508px at the left against 443px centred in Original). A container length is definite, so it is used instead. `calc(100vw - 24px)` was tried first and overshot by the width of a classic vertical scrollbar (about 15px, a small sideways scroll on the Mazda CRM mail, id 55254; overlay scrollbars in the self-test window hid it), because 100vw includes the scrollbar. A heading (h1-h6) the sender sized takes the page size (1em); 191 of 55,255 messages, 488 tags.
- Tried and reverted at the user's request ("it breaks a lot"): turning every centred alignment left. Also not done, by the user's choice: reader-mode changes (column cap, stacked tables, dropped backgrounds): they would make Web too like Rich. Web keeps the sender's design; Clean only removes the noise.
- Tests: `clean_keeps_the_auto_sides_of_a_margin_and_strips_the_sizes`, `clean_keeps_a_stated_container_width_and_never_lets_a_min_width_exceed_the_window`, `clean_gives_a_heading_the_sender_sized_the_page_size...`; Web self-test: a centred 400px column with an icon row, a max-width column (Instagram shape) and a 150px picture styled width:100%, each compared Original against Clean (0.0px), plus the sideways-scroll checks; breaking the table rule fails 3 of them, restoring `max-width:100%!important` fails the container one. Whole-archive Clean vs Original (55,255 messages): 0 words differ, 0 unbalanced pages.
- Known limit: a picture declared 150px but styled `width:100%` in a wider cell fills the cell when real; its stand-in keeps 150px (a self-test states this).
- How the Instagram case was found (a bisect, not a guess): that mail has no fixed container. Its outer table is unsized and centred; the width comes from fixed 394px / 342px tables and `min-width:394px` / `370px` cells inside it. A temporary `MMAIL_DIAG_EML` hook in the Web self-test (removed) printed every table and cell of Original against Clean. Ruled out by experiment: the base font size (12px gave the same widths), `min-width:0`, the cell wrap rule, `width:auto` on cells, the body font and the whole table/div rule. Removing the table-fit rule gave 437px centred against 443px in Original; replacing its percentage with `100vw - 24px` gave the same, and the whole Web self-test still passed. Test: `look: a canvas whose width comes from a fixed 394px table inside it...` (Instagram nesting: unsized centred table, `width:100%` wrappers, 16px spacer cells); with the percentage back the canvas is 525px at the left against 448px centred, so the test fails.
- Cost of the container length: a fixed table nested inside padded cells in a very narrow window (under about 450px) can overflow by the padding, where a percentage would have shrunk it. Not covered by a test.
- Spacing after a button (GuitarJamz, id 55209): the button is a table with `style="margin:8px 0 24px"`; Clean stripped it as text noise and nothing gave a table a margin back, so the next paragraph touched the button. Now `margin*` is kept on `table` elements (their margin is the sender's spacing around a block, and `margin:0 auto` stays as written); text blocks (p, div, headings, cells) still lose theirs. Test `clean_keeps_the_margins_of_a_table_but_not_of_text`. Not checked: whether tables with large sender margins elsewhere now leave more space than before (whole-archive length not measured).

## Web: a blocked remote `background:` paints the gray stand-in (2026-12-01)
Instagram's photo grid (and avatar) are `<div style="width:130px;height:162px;background:url(https://…) no-repeat center / cover">`, not `<img>`, so
the blocked picture left a white hole. `clean_css` now turns a blocked `url()` in the `background:` shorthand into `linear-gradient(#f2f2f2,#f2f2f2)`
(local, no request; the sender's `no-repeat center / cover` and box size apply as before). Only when the shorthand has no colour of its own
(`#`, `rgb`, `hsl`, `transparent`): with one, the picture is dropped (`none`) and the sender's colour shows. `background-image:` and the `background=`
attribute are still dropped, not painted (a separate `background-color` may sit beside them, and gray would cover it). Instagram: 10 gray boxes, 0 left to load.
Known limit: white text laid over a hero photo is still white on light gray (it was white on white).
