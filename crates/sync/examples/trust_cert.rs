//! Review (and optionally pin) the certificate a server presents.
//!   trust_cert HOST [PORT]                       show details only
//!   trust_cert HOST PORT STORE_DIR ACCOUNT FP [smtp]   pin FP (must equal what the server presents right now);
//!                                                       `smtp` pins the OUTGOING server's certificate instead (when it differs)
use mail_sync::tls::{fetch_cert_details, fmt_fingerprint, parse_fingerprint};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (host, port) = (&a[0], a.get(1).and_then(|p| p.parse().ok()).unwrap_or(993));
    let d = match fetch_cert_details(host, port).await { Ok(d) => d, Err(e) => { println!("cannot read certificate: {e}"); return; } };
    println!("subject     {}\nissuer      {}\nvalid from  {}\nvalid until {}\nnames       {:?}\nSHA-256     {}",
        d.subject, d.issuer, d.not_before, d.not_after, d.dns_names, fmt_fingerprint(&d.sha256));
    match &d.problem { Some(p) => println!("PROBLEM     {p}"), None => println!("status      valid, no pin needed") }

    if a.len() >= 5 {
        let want = parse_fingerprint(&a[4]).expect("bad fingerprint");
        if want != d.sha256 { println!("REFUSED: the fingerprint you gave is not the one the server presents now."); return; }
        let store = mail_core::Store::open(&a[2]).unwrap();
        let mut t = store.trust(&a[3]).unwrap().unwrap_or(mail_core::AccountTrust {
            pin_sha256: None, baseline_level: 0, backend: "openssl".into(), allow_insecure: false, smtp_pin_sha256: None });
        if a.get(5).is_some_and(|x| x == "smtp") { t.smtp_pin_sha256 = Some(want.to_vec()); } else { t.pin_sha256 = Some(want.to_vec()); }
        store.set_trust(&a[3], &t).unwrap();
        println!("pinned for account {}", a[3]);
    }
}
