//! Re-decode stored subjects that contain U+FFFD (derived data only; the stored messages are never changed).
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let t = std::time::Instant::now();
    println!("repaired {} subjects in {:.1}s", st.repair_subjects().unwrap(), t.elapsed().as_secs_f32());
}
