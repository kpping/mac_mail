use std::time::Instant;
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (dir, mbox, name) = (&a[1], &a[2], &a[3]);
    let st = mail_core::Store::open(dir).unwrap();
    st.set_cache_kib(32768).unwrap();
    let t = Instant::now();
    let s = st.import_mbox(mbox, name, |s| eprint!("\r{} msgs  {:.0}s", s.seen, t.elapsed().as_secs_f32())).unwrap();
    eprintln!();
    println!("{s:?} in {:.1}s", t.elapsed().as_secs_f32());
}
