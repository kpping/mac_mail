//! Sign an account in with OAuth2 and inspect it. Tokens are never printed; the refresh token goes to mMail's credential store.
//!   oauth_cli STORE set-client ID PROVIDER CLIENT_ID   mark the account OAuth2 (PROVIDER: microsoft|google|yahoo) with the app registration's client id
//!   oauth_cli STORE set-client-secret ID               Google only: the client secret (prompted, not echoed) -> credential store
//!   oauth_cli STORE login ID [--no-open]               browser sign-in (PKCE + loopback; Yahoo: paste the redirected address back); stores the refresh token
//!   oauth_cli STORE status [ID]                        provider, client id, whether a refresh token is stored (no network)
//!   oauth_cli STORE check ID                           refresh and sign in to IMAP with XOAUTH2 (network); reports the outcome
//!   oauth_cli STORE logout ID                          forget the refresh token (and the client secret)
use mail_sync::{oauth, secrets::{oauth_client_secret_key, oauth_key, FileSecrets, Secret, SecretStore}};
use std::time::Duration;

fn row(store: &mail_core::Store, id: &str) -> mail_core::AccountRow {
    store.accounts().unwrap().into_iter().find(|r| r.id == id).unwrap_or_else(|| { eprintln!("no account '{id}' (list them with account_cli)"); std::process::exit(2) })
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 3 { eprintln!("usage: oauth_cli STORE set-client|set-client-secret|login|status|check|logout ..."); std::process::exit(2); }
    let store = mail_core::Store::open(&a[1]).unwrap();
    let kc = FileSecrets::standard();
    match a[2].as_str() {
        "set-client" => {
            let mut r = row(&store, &a[3]);
            assert!(oauth::provider(&a[4]).is_some(), "provider must be microsoft, google or yahoo");
            r.auth = "oauth2".into(); r.oauth_provider = a[4].clone(); r.oauth_client_id = a[5].clone();
            store.add_account(&r).unwrap();
            println!("{} is now an OAuth2 account ({}). Next: oauth_cli STORE login {}", r.id, a[4], r.id);
        }
        "set-client-secret" => {
            let pw = rpassword::prompt_password("Client secret: ").unwrap();
            kc.set(&oauth_client_secret_key(&a[3]), &Secret::new(pw)).unwrap();
            println!("stored in the credential store");
        }
        "login" => {
            let r = row(&store, &a[3]);
            let p = oauth::provider(&r.oauth_provider).unwrap_or_else(|| { eprintln!("not an OAuth2 account: run set-client first"); std::process::exit(2) });
            if r.oauth_client_id.is_empty() { eprintln!("no client id: run set-client first"); std::process::exit(2); }
            let secret = kc.get(&oauth_client_secret_key(&r.id)).unwrap();
            let (verifier, challenge) = oauth::pkce();
            let state = oauth::new_state();
            let (redirect_uri, code) = if let Some(fixed) = p.fixed_redirect {
                // Yahoo registered only `https://127.0.0.1` for this client and accepts no loopback listener:
                // the browser lands on a page that cannot load, and the user pastes its address back here.
                let url = oauth::authorize_url(&p, &r.oauth_client_id, fixed, &state, &challenge, &r.username);
                println!("Open this address in your browser and sign in as {}:\n\n{url}\n", r.username);
                if !a.iter().any(|x| x == "--no-open") { let _ = std::process::Command::new("open").arg(&url).status(); }
                println!("The browser will then try to open {fixed} and fail to load it. That is expected:");
                println!("copy the FULL address from its address bar and paste it below (input is hidden; the address carries a one-time code).");
                let pasted = rpassword::prompt_password("Pasted address: ").unwrap_or_else(|e| { eprintln!("{e}"); std::process::exit(1) });
                let code = oauth::code_from_redirect(&pasted, &state).unwrap_or_else(|e| { eprintln!("{e}"); std::process::exit(1) });
                (fixed.to_string(), code)
            } else {
                let lb = oauth::Loopback::bind().await.expect("cannot open a local port");
                let url = oauth::authorize_url(&p, &r.oauth_client_id, &lb.redirect_uri, &state, &challenge, &r.username);
                println!("Open this address in your browser and sign in as {}:\n\n{url}\n", r.username);
                if !a.iter().any(|x| x == "--no-open") { let _ = std::process::Command::new("open").arg(&url).status(); }
                println!("Waiting for the sign-in (3 minutes)...");
                let code = lb.wait_code(&state, Duration::from_secs(180)).await.unwrap_or_else(|e| { eprintln!("{e}"); std::process::exit(1) });
                (lb.redirect_uri.clone(), code)
            };
            let t = oauth::exchange_code(&p, &r.oauth_client_id, secret.as_ref(), &code, &verifier, &redirect_uri).await.unwrap_or_else(|e| { eprintln!("{e}"); std::process::exit(1) });
            let Some(rt) = t.refresh else { eprintln!("The provider issued no refresh token (offline access not granted). Nothing was stored."); std::process::exit(1) };
            kc.set(&oauth_key(&r.id), &rt).unwrap();
            let back = kc.get(&oauth_key(&r.id)).unwrap().expect("missing after set");
            assert_eq!(back.expose(), rt.expose(), "credential store read-back differs");
            println!("Signed in. Refresh token stored and verified (not shown). Access token valid for about {} minutes.", (t.expires_at - oauth::unix_now()) / 60);
        }
        "status" => {
            let ids: Vec<mail_core::AccountRow> = match a.get(3) { Some(id) => vec![row(&store, id)], None => store.accounts().unwrap() };
            for r in ids.into_iter().filter(|r| r.auth == "oauth2") {
                println!("{:<48} {:<10} client id {}  refresh token stored: {}", r.id, r.oauth_provider,
                    if r.oauth_client_id.is_empty() { "MISSING" } else { "set" }, if kc.get(&oauth_key(&r.id)).ok().flatten().is_some() { "yes" } else { "NO (run login)" });
            }
        }
        "check" => {
            let acct = mail_sync::sync::Account::load(&store, &kc, &a[3]).unwrap_or_else(|e| { eprintln!("{e}"); std::process::exit(1) });
            match tokio::time::timeout(Duration::from_secs(40), mail_sync::sync::connect(&acct)).await {
                Ok(Ok((mut s, info))) => { println!("IMAP sign-in with XOAUTH2 succeeded ({:?}, {}).", info.level, info.protocol); let _ = s.logout().await; }
                Ok(Err(e)) => { println!("sign-in failed: {e}"); std::process::exit(1) }
                Err(_) => { println!("timed out"); std::process::exit(1) }
            }
        }
        "logout" => {
            kc.delete(&oauth_key(&a[3])).unwrap(); kc.delete(&oauth_client_secret_key(&a[3])).unwrap();
            println!("refresh token and client secret removed");
        }
        other => eprintln!("unknown command {other}"),
    }
}
