use mail_core::{sidebar::{Role, Scope}, Store};
use std::time::Instant;
fn main() {
    let st = Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let t = |name: &str, f: &dyn Fn() -> String| { let s = Instant::now(); let r = f(); println!("{:>7.1} ms  {name}  {r}", s.elapsed().as_secs_f64() * 1000.0); };
    for round in 0..2 {
        println!("-- round {round}");
        t("sidebar()", &|| format!("{} groups", st.sidebar().unwrap().len()));
        for (n, sc) in [
            ("All", Scope::All), ("AllInboxes", Scope::AllInboxes), ("Unread", Scope::Unread), ("Flagged", Scope::Flagged),
            ("Role Trash", Scope::Role(Role::Trash)), ("Role Sent", Scope::Role(Role::Sent)),
        ] {
            t(&format!("count {n}"), &|| st.count_scope(&sc).unwrap().to_string());
            t(&format!("page  {n}"), &|| st.list_scope(&sc, 0, 200).unwrap().len().to_string());
        }
        for acc in st.accounts().unwrap().iter().take(3) {
            let sc = Scope::Account(acc.id.clone());
            t(&format!("count account {}", &acc.id[..8]), &|| st.count_scope(&sc).unwrap().to_string());
        }
        // the imported mailboxes: the biggest ones
        for g in st.sidebar().unwrap().iter().filter(|g| g.title == "Imported") {
            for n in g.nodes.iter().take(4) {
                if let Some(sc) = &n.scope {
                    t(&format!("count imported {} ({})", n.title, n.count), &|| st.count_scope(sc).unwrap().to_string());
                    t(&format!("page  imported {}", n.title), &|| st.list_scope(sc, 0, 200).unwrap().len().to_string());
                }
            }
        }
    }
}
