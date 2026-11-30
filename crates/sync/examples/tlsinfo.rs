#[tokio::main(flavor = "current_thread")]
async fn main() {
    for h in std::env::args().skip(1) {
        match tokio::time::timeout(std::time::Duration::from_secs(20), mail_sync::tls::connect(&h, 993, policy())).await {
            Ok(Ok((_, i))) => println!("{h:<26} {:?} {} {} -> {:?} cert={:?}", i.backend, i.protocol, i.cipher, i.level, i.cert),
            Ok(Err(e)) => println!("{h:<26} ERROR {e}"),
            Err(_) => println!("{h:<26} TIMEOUT"),
        }
    }
}

fn policy() -> mail_sync::tls::Policy {
    use mail_sync::tls::{Policy, Prefer};
    let prefer = match std::env::var("PREFER").as_deref() {
        Ok("openssl") => Prefer::OpenSslOnly,
        Ok("rustls") => Prefer::RustlsOnly,
        _ => Prefer::Auto,
    };
    let pinned = std::env::var("PIN").ok().and_then(|p| mail_sync::tls::parse_fingerprint(&p));
    Policy { prefer, allow_insecure: false, pinned }
}
