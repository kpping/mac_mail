fn main() {
    let a: Vec<String> = std::env::args().collect();
    let st = mail_core::Store::open(&a[1]).unwrap();
    let mut n = 0;
    for id in 1..=st.max_id().unwrap() {
        let Ok(raw) = st.raw(id) else { continue };
        let Some(r) = mail_core::render::render(&raw) else { continue };
        if !r.subject.contains(&a[2]) { continue; }
        if let Some(h) = mail_core::quotes::find_history(&r.body, &r.subject) { if h.hidden >= 2 { println!("{id} hidden {} :: {}", h.hidden, r.subject.chars().take(50).collect::<String>()); n += 1; if n >= 5 { break; } } }
    }
}
