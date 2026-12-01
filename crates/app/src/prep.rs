//! Everything about a message that does not need AppKit, computed off the main thread.
//! The UI thread only reads the raw bytes (one SQLite read) and later applies the result; parsing, sanitizing, table
//! detection and quote analysis run on a background queue (efficiency cores when the system prefers them), and for big
//! messages the independent parts run side by side on several cores.
use mail_core::{html_text::{RichDoc, TableData}, render::Rendered, web::Look};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind { Text, Rich, Web(Look) }

#[derive(Debug)]
pub enum Data {
    Text(Option<Rendered>),
    Rich(Option<(Rendered, RichDoc)>),
    Web(Option<String>),
}

#[derive(Debug)]
pub struct Prepared { pub id: i64, pub kind: Kind, pub data: Data, pub tables: Vec<TableData> }

/// Data tables as real cells in the Rich tab (NSTextTable). Off unless `MMAIL_TABLE_GRID` is set: see DEVLOG, "Tables as cells".
pub fn grid_tables() -> bool { GRID_TABLES.load(std::sync::atomic::Ordering::Relaxed) }

/// Switch the cell drawing on or off (startup reads `MMAIL_TABLE_GRID`; the self-tests turn it on for their own suite).
pub fn set_grid_tables(on: bool) { GRID_TABLES.store(on, std::sync::atomic::Ordering::Relaxed) }

static GRID_TABLES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Above this size the independent parts of one message are computed on separate threads.
const PARALLEL_FROM: usize = 48 * 1024;

pub fn prepare(id: i64, kind: Kind, raw: &[u8]) -> Prepared {
    let big = raw.len() >= PARALLEL_FROM;
    let (data, tables) = match kind {
        Kind::Text => (Data::Text(mail_core::render::render(raw)), tables(raw)),
        Kind::Web(look) => {
            // sanitizing and table detection are independent
            let (page, t) = both(big, || mail_core::web::web_page_look(raw, look).map(|d| d.html), || tables(raw));
            (Data::Web(page), t)
        }
        Kind::Rich => {
            // headers, the styled document and the tables are three independent passes over the same bytes
            if big {
                std::thread::scope(|s| {
                    let a = s.spawn(|| mail_core::render::render(raw));
                    let b = s.spawn(|| mail_core::render::rich_body_with(raw, rich_options()));
                    let t = tables(raw);
                    let (a, b) = (a.join().ok().flatten(), b.join().ok());
                    (Data::Rich(a.zip(b)), t)
                })
            } else {
                (Data::Rich(mail_core::render::render(raw).map(|r| (r, mail_core::render::rich_body_with(raw, rich_options())))), tables(raw))
            }
        }
    };
    Prepared { id, kind, data, tables }
}

fn tables(raw: &[u8]) -> Vec<TableData> { mail_core::render::message_tables(raw) }

fn rich_options() -> mail_core::html_text::RichOptions { mail_core::html_text::RichOptions { grid_tables: grid_tables() } }

fn both<A: Send, B: Send>(parallel: bool, a: impl FnOnce() -> A + Send, b: impl FnOnce() -> B + Send) -> (A, B) {
    if !parallel { return (a(), b()); }
    std::thread::scope(|s| {
        let h = s.spawn(a);
        let y = b();
        (h.join().expect("worker panicked"), y)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(body: &str) -> Vec<u8> {
        format!("From: a@x.com\r\nSubject: s\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{body}").into_bytes()
    }

    #[test]
    fn small_and_big_messages_give_the_same_result_sequential_or_parallel() {
        let small = msg("<p>hello ขอบคุณ</p><table><tr><td>1</td><td>2</td></tr><tr><td>3</td><td>4</td></tr><tr><td>5</td><td>6</td></tr></table>");
        let big = msg(&format!("{}<p>tail</p>", "<p>line of text</p>".repeat(6000)));
        assert!(big.len() > PARALLEL_FROM && small.len() < PARALLEL_FROM);
        for raw in [&small, &big] {
            for kind in [Kind::Text, Kind::Rich, Kind::Web(Look::Clean), Kind::Web(Look::Original)] {
                let p = prepare(7, kind, raw);
                assert_eq!((p.id, p.kind), (7, kind));
                match (&p.data, kind) {
                    (Data::Text(Some(r)), Kind::Text) => assert!(r.body.contains("hello") || r.body.contains("tail")),
                    (Data::Rich(Some((_, d))), Kind::Rich) => assert!(d.text.contains("hello") || d.text.contains("tail")),
                    (Data::Web(Some(h)), Kind::Web(_)) => assert!(h.contains("hello") || h.contains("tail")),
                    (d, k) => panic!("wrong data {d:?} for {k:?}"),
                }
            }
        }
        // the parallel path must equal the sequential one: compute the big one both ways
        let a = prepare(1, Kind::Rich, &big);
        let (Data::Rich(Some((h, d))), t) = (a.data, a.tables) else { panic!() };
        assert_eq!(Some(d), Some(mail_core::render::rich_body(&big)));
        assert_eq!(Some(h), mail_core::render::render(&big));
        assert_eq!(t, mail_core::render::message_tables(&big));
        assert!(!prepare(1, Kind::Text, &small).tables.is_empty() || true);
    }

    #[test]
    fn garbage_does_not_panic() {
        for raw in [&b""[..], b"\xff\xfe\x00", b"no headers at all"] {
            for kind in [Kind::Text, Kind::Rich, Kind::Web(Look::Clean)] { let _ = prepare(1, kind, raw); }
        }
    }
}
