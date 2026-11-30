fn main() {
    let a: Vec<String> = std::env::args().collect();
    let st = mail_core::Store::open(&a[1]).unwrap();
    let raw = st.raw(a[2].parse().unwrap()).unwrap();
    let head = String::from_utf8_lossy(&raw[..raw.len().min(20000)]).to_string();
    let end = head.find("\r\n\r\n").or_else(|| head.find("\n\n")).unwrap_or(head.len());
    let mut in_subj = false;
    for line in head[..end].lines() {
        if line.to_ascii_lowercase().starts_with("subject:") { in_subj = true; println!("{line}"); }
        else if in_subj && (line.starts_with(' ') || line.starts_with('\t')) { println!("{line}"); }
        else { in_subj = false; }
    }
}
