use std::time::Instant;
fn main() {
    let dir = std::env::args().nth(1).unwrap();
    let st = mail_core::Store::open(&dir).unwrap();
    let t = Instant::now();
    let (ok, bad) = st.verify_all(|i, m| eprintln!("{i}/{m}")).unwrap();
    println!("VERIFY: {ok} messages rebuilt byte-exact, {} bad {:?} in {:.0}s", bad.len(), &bad[..bad.len().min(10)], t.elapsed().as_secs_f32());
}
