//! Manage accounts. Settings go in the store; passwords go ONLY in mMail's encrypted credential store (see mail_sync::secrets::FileSecrets).
//!   account_cli STORE list
//!   account_cli STORE add ID HOST PORT USERNAME        (password is prompted, not echoed)
//!   account_cli STORE add-from-env ENVFILE             (reads url/username/password; does not modify the file)
//!   account_cli STORE import-file FILE [--yes]         (connection settings from tools/export_accounts.py or discover_accounts.py; no passwords; preview unless --yes;
//!                                                        --pins also stores the certificate pins listed in the file: tls_pin / smtp_tls_pin)
//!   account_cli STORE load-env ENVFILE [--yes] [--force]  (per [block] password -> credential store for the account user@host that is already in the store; preview unless --yes;
//!                                                        never prints a password; read-back verified; an existing different stored password is kept unless --force; the file is not modified)
//!   account_cli STORE migrate-keychain [--yes]         (copy password / OAuth items of every account from the old macOS Keychain service "mMail" into the credential store;
//!                                                        preview unless --yes; only items missing from the store are read from the Keychain, and macOS asks once per such item; never prints; the Keychain items are NOT deleted)
//!   account_cli STORE check [ID]                       (is the password available? never prints it)
//!   account_cli STORE set-smtp ID HOST PORT implicit|starttls FROM_ADDR [FROM_NAME]   (outgoing server; same stored password)
//!   account_cli STORE remove ID                        (settings + stored credentials; downloaded mail is kept)
use mail_sync::secrets::{oauth_client_secret_key, oauth_key, FileSecrets, Keychain, Secret, SecretStore};
use std::collections::HashMap;

fn env_file(path: &str) -> HashMap<String, String> {
    std::fs::read_to_string(path).unwrap().lines().filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches('"').to_string())).collect()
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let store = mail_core::Store::open(&a[1]).unwrap();
    let kc = FileSecrets::standard();
    match a.get(2).map(String::as_str) {
        Some("list") => {
            for r in store.accounts().unwrap() {
                println!("{:<40} {}:{}  user={}  password stored: {}", r.id, r.host, r.port, r.username,
                    if kc.get(&r.id).map(|p| p.is_some()).unwrap_or(false) { "yes" } else { "NO" });
                match &r.smtp {
                    Some(s) => println!("    sends via {}:{} ({}), From: {} <{}>", s.host, s.port, s.security, r.from_name, if r.from_addr.is_empty() { &r.username } else { &r.from_addr }),
                    None => println!("    sending not configured (use set-smtp)"),
                }
            }
        }
        Some("add") => {
            let (id, host, port, user) = (&a[3], &a[4], a[5].parse().unwrap(), &a[6]);
            let pw = rpassword::prompt_password(format!("Password for {id}: ")).unwrap();
            kc.set(id, &Secret::new(pw)).unwrap();
            store.add_account(&mail_core::AccountRow { id: id.clone(), host: host.clone(), port, username: user.clone(), ..Default::default() }).unwrap();
            println!("added {id}");
        }
        Some("add-from-env") => {
            let e = env_file(&a[3]);
            let host = e["url"].split("://").last().unwrap().split(['/', ':']).next().unwrap().to_string();
            let id = format!("{}@{}", e["username"], host);
            kc.set(&id, &Secret::new(e["password"].clone())).unwrap();
            // Prove it before telling the user the file's password is now redundant.
            let back = kc.get(&id).unwrap().expect("not found after set");
            assert_eq!(back.expose(), e["password"], "credential store read-back differs");
            store.add_account(&mail_core::AccountRow { id: id.clone(), host, port: 993, username: e["username"].clone(), ..Default::default() }).unwrap();
            println!("stored password for {id} in the credential store and verified it reads back.");
            println!("{} was NOT modified. Once you are happy, delete its `password=` line.", a[3]);
        }
        Some("import-file") => {
            let yes = a.iter().any(|x| x == "--yes");
            let with_pins = a.iter().any(|x| x == "--pins");
            let (mut ok, mut skipped) = (0, 0);
            for e in mail_core::accounts_file::parse(&std::fs::read_to_string(&a[3]).unwrap()) {
                match mail_core::accounts_file::plan(&e) {
                    mail_core::accounts_file::Plan::Import(r) => {
                        println!("{} {:<12} {}:{} user={} smtp={}", if yes { "ADD " } else { "WOULD ADD" }, e.name, r.host, r.port, r.username,
                            r.smtp.as_ref().map(|s| format!("{}:{} {}", s.host, s.port, s.security)).unwrap_or("none".into()));
                        let (pin, smtp_pin) = match mail_core::accounts_file::pins(&e) { Ok(p) => p, Err(m) => { println!("SKIP {:<12} {m}", e.name); skipped += 1; continue; } };
                        if pin.is_some() || smtp_pin.is_some() {
                            println!("     pin: incoming {} outgoing {}{}", if pin.is_some() { "yes" } else { "-" }, if smtp_pin.is_some() { "own" } else { "same" },
                                if with_pins { "" } else { "  (not applied: pass --pins)" });
                        }
                        if yes {
                            store.add_account(&r).unwrap();
                            if let Some(s) = &r.smtp { store.set_smtp(&r.id, s, &r.from_addr, &r.from_name).unwrap(); }
                            if with_pins && (pin.is_some() || smtp_pin.is_some()) {
                                let mut t = store.trust(&r.id).unwrap().unwrap_or(mail_core::AccountTrust { pin_sha256: None, baseline_level: 0, backend: "openssl".into(), allow_insecure: false, smtp_pin_sha256: None });
                                if let Some(p) = pin { t.pin_sha256 = Some(p.to_vec()); }
                                if let Some(p) = smtp_pin { t.smtp_pin_sha256 = Some(p.to_vec()); }
                                store.set_trust(&r.id, &t).unwrap();
                            }
                        }
                        ok += 1;
                    }
                    mail_core::accounts_file::Plan::Skip(why) => { println!("SKIP {:<12} {}", e.name, why); skipped += 1; }
                }
            }
            println!("{ok} importable, {skipped} skipped.{}", if yes { " Passwords are NOT set: load them with `load-env` or `add` before syncing." } else { " (preview; pass --yes to write)" });
        }
        Some("load-env") => {
            let (yes, force) = (a.iter().any(|x| x == "--yes"), a.iter().any(|x| x == "--force"));
            let known: Vec<String> = store.accounts().unwrap().into_iter().map(|r| r.id).collect();
            // Blocks: "[name]" then key = value lines.
            let mut blocks: Vec<(String, HashMap<String, String>)> = Vec::new();
            for l in std::fs::read_to_string(&a[3]).unwrap().lines() {
                let l = l.trim();
                if let Some(n) = l.strip_prefix('[').and_then(|x| x.strip_suffix(']')) { blocks.push((n.to_string(), HashMap::new())); }
                else if let (Some((k, v)), Some(b)) = (l.split_once('='), blocks.last_mut()) { b.1.insert(k.trim().to_string(), v.trim().trim_matches('"').to_string()); }
            }
            let (mut done, mut problems) = (0, 0);
            for (name, b) in &blocks {
                let (Some(user), Some(host)) = (b.get("username"), b.get("host")) else { println!("SKIP {name:<18} no username/host"); continue };
                let id = format!("{user}@{host}");
                if b.get("auth").map(String::as_str).unwrap_or("password") != "password" { println!("SKIP {name:<18} not a password account"); continue }
                let Some(pw) = b.get("password").filter(|p| !p.is_empty()) else { println!("SKIP {name:<18} no password in file"); continue };
                if !known.contains(&id) { println!("SKIP {name:<18} not in the store (import it first)"); continue }
                let state = match kc.get(&id) {
                    Ok(Some(cur)) if cur.expose() == pw => { println!("OK   {name:<18} already stored with this password"); done += 1; continue }
                    Ok(Some(_)) => "differs",
                    Ok(None) => "missing",
                    Err(e) => { println!("FAIL {name:<18} read: {e}"); problems += 1; continue }
                };
                if state == "differs" && !force { println!("KEEP {name:<18} a DIFFERENT password is stored; not changed (use --force to replace)"); problems += 1; continue }
                if !yes { println!("WOULD STORE {name:<12} ({} chars, {state})", pw.chars().count()); continue }
                kc.set(&id, &Secret::new(pw.clone())).unwrap();
                match kc.get(&id) {
                    Ok(Some(back)) if back.expose() == pw => { println!("STORED {name:<15} read-back verified"); done += 1; }
                    _ => { println!("FAIL {name:<18} read-back differs"); problems += 1; }
                }
            }
            println!("{done} verified in the store, {problems} problems.{}", if yes { " The file was not modified: delete its `password` lines yourself once happy." } else { " (preview; pass --yes to write)" });
        }
        Some("migrate-keychain") => {
            let yes = a.iter().any(|x| x == "--yes");
            let old = Keychain::new();
            let (mut copied, mut same, mut absent, mut problems) = (0, 0, 0, 0);
            for r in store.accounts().unwrap() {
                for key in [r.id.clone(), oauth_key(&r.id), oauth_client_secret_key(&r.id)] {
                    let what = if key == r.id { "password" } else if key.starts_with("oauth:") { "OAuth refresh token" } else { "OAuth client secret" };
                    // Look in the credential store FIRST: whatever is already there is kept, and the Keychain (which asks once per item) is not touched for it.
                    match kc.get(&key) {
                        Ok(Some(_)) => { println!("OK   {:<48} {what} already in the store", r.id); same += 1; continue }
                        Ok(None) => {}
                        Err(e) => { println!("FAIL {:<48} {what}: {e}", r.id); problems += 1; continue }
                    }
                    let from = match old.get(&key) { Ok(Some(v)) => v, Ok(None) => { absent += 1; continue } Err(e) => { println!("FAIL {:<48} {what}: Keychain read: {e}", r.id); problems += 1; continue } };
                    if !yes { println!("WOULD COPY {:<43} {what}", r.id); continue }
                    kc.set(&key, &from).unwrap();
                    match kc.get(&key) {
                        Ok(Some(back)) if back.expose() == from.expose() => { println!("COPIED {:<45} {what}, read-back verified", r.id); copied += 1; }
                        _ => { println!("FAIL {:<48} {what}: read-back differs", r.id); problems += 1; }
                    }
                }
            }
            println!("{copied} copied, {same} already there, {absent} not in the Keychain, {problems} problems.{}", if yes { " Keychain items were left in place." } else { " (preview; pass --yes to write)" });
        }
        Some("check") => {
            let ids: Vec<String> = match a.get(3) { Some(id) => vec![id.clone()], None => store.accounts().unwrap().into_iter().map(|r| r.id).collect() };
            for id in ids {
                match kc.get(&id) {
                    Ok(Some(p)) => println!("{id}: password present ({} chars)", p.expose().chars().count()),
                    Ok(None) => println!("{id}: NO password stored"),
                    Err(e) => println!("{id}: {e}"),
                }
            }
        }
        Some("set-smtp") => {
            let (id, host, port, sec, from) = (&a[3], &a[4], a[5].parse().expect("port"), &a[6], &a[7]);
            assert!(sec == "implicit" || sec == "starttls", "security must be 'implicit' or 'starttls'");
            assert!(mail_core::compose::valid_address(from), "FROM_ADDR is not a valid address");
            let name = a.get(8).cloned().unwrap_or_default();
            let n = store.set_smtp(id, &mail_core::SmtpSettings { host: host.clone(), port, security: sec.clone(), username: None }, from, &name).unwrap();
            println!("{}", if n == 1 { "outgoing server saved" } else { "no such account" });
        }
        Some("remove") => {
            kc.delete(&a[3]).unwrap();
            store.remove_account(&a[3]).unwrap();
            println!("removed {}", a[3]);
        }
        _ => eprintln!("usage: account_cli STORE list|add|add-from-env|load-env|check|remove ..."),
    }
}
