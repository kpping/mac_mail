//! Apple Mail `.emlx` files: a decimal byte count and newline, that many bytes of RFC822 message, then an XML plist
//! (flags, date received). Read-only parsing; the message bytes are returned untouched so `Store::raw` stays byte-exact.

#[derive(Debug, PartialEq, Eq)]
pub struct Emlx<'a> {
    pub message: &'a [u8],
    /// Apple's flag word (bit 0 read, 2 answered... see `to_store_flags`), 0 when the plist has none.
    pub flags: u64,
    /// Seconds since the epoch, when the plist has `date-received`.
    pub received: Option<i64>,
}

/// None when the count line is missing or larger than the file (a truncated or foreign file).
pub fn parse(data: &[u8]) -> Option<Emlx<'_>> {
    let nl = data.iter().take(24).position(|&b| b == b'\n')?;
    let n: usize = std::str::from_utf8(&data[..nl]).ok()?.trim().parse().ok()?;
    let start = nl + 1;
    let end = start.checked_add(n)?;
    if n == 0 || end > data.len() { return None; }
    let tail = String::from_utf8_lossy(&data[end..]);
    Some(Emlx { message: &data[start..end], flags: plist_int(&tail, "flags").unwrap_or(0) as u64, received: plist_int(&tail, "date-received") })
}

/// `<key>name</key><integer>N</integer>` (also `<real>` for dates).
fn plist_int(plist: &str, key: &str) -> Option<i64> {
    let k = format!("<key>{key}</key>");
    let rest = &plist[plist.find(&k)? + k.len()..];
    let open = rest.find('<')?;
    let rest = &rest[open..];
    let (tag_end, close) = (rest.find('>')?, rest.find("</")?);
    let val = rest[tag_end + 1..close].trim();
    val.parse::<i64>().ok().or_else(|| val.parse::<f64>().ok().map(|f| f as i64))
}

/// Apple bits: 0x1 read, 0x4 answered, 0x10 flagged, 0x2 deleted, 0x40 draft. Mapped to the store's flag byte.
pub fn to_store_flags(apple: u64) -> u8 {
    let mut f = 0;
    if apple & 0x1 != 0 { f |= crate::SEEN; }
    if apple & 0x4 != 0 { f |= crate::ANSWERED; }
    if apple & 0x10 != 0 { f |= crate::FLAGGED; }
    if apple & 0x2 != 0 { f |= crate::DELETED; }
    if apple & 0x40 != 0 { f |= crate::DRAFT; }
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file(msg: &str, plist: &str) -> Vec<u8> { format!("{}\n{msg}{plist}", msg.len()).into_bytes() }
    const PL: &str = "<?xml version=\"1.0\"?><plist><dict><key>date-received</key><integer>1739263534</integer><key>flags</key><integer>8623750147</integer></dict></plist>";

    #[test]
    fn message_bytes_are_returned_exactly() {
        let msg = "From: a@b\r\nSubject: x\r\n\r\nbody ขอบคุณ\r\n";
        let f = file(msg, PL);
        let e = parse(&f).unwrap();
        assert_eq!(e.message, msg.as_bytes());
        assert_eq!(e.received, Some(1739263534));
        assert_eq!(e.flags, 8623750147);
    }
    #[test]
    fn plist_less_file_still_parses() {
        let f = file("From: a@b\r\n\r\nhi\r\n", "");
        let e = parse(&f).unwrap();
        assert_eq!((e.flags, e.received), (0, None));
    }
    #[test]
    fn truncated_or_foreign_files_are_rejected() {
        assert!(parse(b"999\nshort").is_none());
        assert!(parse(b"From: a@b\r\n\r\nhi").is_none());
        assert!(parse(b"0\n").is_none());
        assert!(parse(b"").is_none());
    }
    #[test]
    fn flag_mapping() {
        assert_eq!(to_store_flags(0x1 | 0x10), crate::SEEN | crate::FLAGGED);
        assert_eq!(to_store_flags(0), 0);
        assert_eq!(to_store_flags(8623750147 & 0xff) & crate::SEEN, crate::SEEN);
    }
}
