//! Run the renderer over every message: any panic? any message that lost its text? how different from the old behaviour?
use mail_parser::MessageParser;
use std::time::Instant;
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let max = st.max_id().unwrap();
    std::panic::set_hook(Box::new(|_| {}));
    let t = Instant::now();
    let (mut n, mut panics, mut none, mut same, mut diff, mut lost, mut shorter, mut longer, mut html_used) = (0u64, 0, 0, 0, 0, 0, 0, 0, 0);
    let (mut slowest, mut slow_id) = (0f64, 0i64);
    let mut examples: Vec<(i64, usize, usize)> = vec![];
    for id in 1..=max {
        let Ok(raw) = st.raw(id) else { continue };
        n += 1;
        let t0 = Instant::now();
        let new = match std::panic::catch_unwind(|| mail_core::render::render(&raw)) { Ok(r) => r, Err(_) => { panics += 1; println!("PANIC on message {id}"); continue } };
        let el = t0.elapsed().as_secs_f64() * 1000.0;
        if el > slowest { slowest = el; slow_id = id; }
        let Some(new) = new else { none += 1; continue };
        let old = MessageParser::default().parse(&raw).and_then(|m| m.body_text(0).map(|b| b.into_owned())).unwrap_or_default();
        let (ol, nl) = (old.trim().chars().count(), new.body.trim().chars().count());
        if old.trim() == new.body.trim() { same += 1; } else {
            diff += 1; html_used += 1;
            if nl == 0 && ol > 0 { lost += 1; if examples.len() < 5 { examples.push((id, ol, nl)); } }
            else if nl * 2 < ol { shorter += 1; if examples.len() < 8 { examples.push((id, ol, nl)); } }
            else if nl > ol * 2 { longer += 1; }
        }
        if id % 10000 == 0 { eprintln!("{id}/{max}"); }
    }
    println!("{n} messages in {:.0}s | panics {panics} | unparsable {none}", t.elapsed().as_secs_f32());
    println!("same body as before: {same} | different: {diff} (shorter by >50%: {shorter}, longer by >2x: {longer}, EMPTIED: {lost})");
    println!("slowest single message: {slowest:.1} ms (id {slow_id})");
    println!("examples (id, old chars, new chars): {examples:?}");
    let _ = html_used;
}
