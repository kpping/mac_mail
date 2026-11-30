//! For messages whose body changed: which meaningful words were in the old text but are missing from the new one?
use mail_parser::MessageParser;
use std::collections::HashSet;
const CSS: &[&str] = &["block","bold","border","calibri","center","collapse","color","cursor","display","arial","tahoma","verdana","helvetica","serif","width","height","padding","margin","normal","solid","inherit","relative","absolute","hidden","visible","underline","decoration","align","vertical","middle","baseline","background","transparent","important","family","cambria","times","roman","italic","table","inline","image","spacing","weight","style","left","right","bottom","scheme","mso-","mailto","https","http","gothic","trebuchet","georgia","segoe","fareast","language","minor","major","theme","msonormal","cellpadding","cellspacing","bgcolor","nowrap","rowspan","colspan","valign","align","sans","large","small","medium"];
fn words(t: &str) -> HashSet<String> {
    t.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .filter(|w| w.chars().count() >= 3 && !w.contains(['{', '}', ';', ':', '%', '#', '=']) && !w.ends_with("px") && !w.ends_with("pt")
            && !w.starts_with("mso") && !w.chars().all(|c| c.is_ascii_digit())).collect()
}
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let st = mail_core::Store::open(&a[1]).unwrap();
    let step: usize = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(7);
    let ascii_mode = a.get(3).is_some_and(|m| m == "ascii");
    let (mut changed, mut lossy) = (0, 0);
    let mut worst: Vec<(usize, i64, Vec<String>)> = vec![];
    for id in (1..=st.max_id().unwrap()).step_by(step) {
        let Ok(raw) = st.raw(id) else { continue };
        let Some(m) = MessageParser::default().parse(&raw) else { continue };
        let old = m.body_text(0).map(|b| b.into_owned()).unwrap_or_default();
        let Some(new) = mail_core::render::render(&raw) else { continue };
        if old.trim() == new.body.trim() { continue; }
        changed += 1;
        let (ow, nw) = (words(&old), words(&new.body));
        // the old converter glued table cells together ("amountavg"): a word is present if it appears with spaces removed
        let squashed: String = new.body.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
        // words that repeat a lot in the old text are the junk we meant to remove; ignore those
        let mut freq = std::collections::HashMap::<String, usize>::new();
        for w in old.split_whitespace() { *freq.entry(w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()).or_default() += 1; }
        let mut missing: Vec<String> = ow.difference(&nw)
            .filter(|w| freq.get(*w).copied().unwrap_or(0) < 6 && !w.contains('-') && !(w.len() == 6 && w.chars().all(|c| c.is_ascii_hexdigit())))
                .filter(|w| if ascii_mode { w.chars().count() >= 5 && w.chars().all(|c| c.is_ascii_alphabetic()) && !CSS.contains(&w.as_str()) } else { w.chars().any(|c| !c.is_ascii()) }) // real content in this archive is Thai/CJK; ASCII leftovers are CSS from the old converter
            .filter(|w| { let q: String = w.chars().filter(|c| c.is_alphanumeric()).collect(); !squashed.contains(&q) })
            .cloned().collect();
        missing.sort();
        if missing.len() >= 3 { lossy += 1; worst.push((missing.len(), id, missing.into_iter().take(10).collect())); }
    }
    let mut groups = std::collections::BTreeMap::<String, (usize, i64)>::new();
    for (_, id, w) in &worst { let e = groups.entry(w.iter().take(5).cloned().collect::<Vec<_>>().join(",")).or_insert((0, *id)); e.0 += 1; }
    let mut g: Vec<_> = groups.into_iter().collect();
    g.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    println!("distinct patterns: {}", g.len());
    for (k, (n, id)) in g.iter().take(12) { println!("  x{n:<4} e.g. id {id}: missing {k}"); }
    worst.sort_by(|a, b| b.0.cmp(&a.0));
    println!("changed {changed}; with >=3 distinct Thai/CJK words missing from the new text: {lossy}");
}
