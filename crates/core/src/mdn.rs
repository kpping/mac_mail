//! Read receipts (RFC 8098, `Disposition-Notification-To`). A message can ask its reader to confirm that it was opened. mMail never
//! answers by itself: it tells the person (`request`) and, only when they say yes, builds the receipt (`build`) for the outbox.
//! Sending it is an outward action like any message, so it is queued the same way and never from sync or a background job.
use crate::compose::{self, ComposeError, Mailbox};
use crate::headers::{decode_words, raw_header};
use mail_builder::{headers::{address::Address, raw::Raw}, mime::MimePart, MessageBuilder};

/// What the sender of a message asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Where the receipt goes.
    pub to: Mailbox,
    /// `<id@host>` of the message being answered.
    pub message_id: String,
    pub subject: String,
    /// The author as the message names it (From), for the person's decision.
    pub from: String,
    /// Set when the receipt would go somewhere other than the sender's own domain: worth a second look.
    pub warning: Option<String>,
}

fn domain_of(addr: &str) -> String { addr.rsplit('@').next().unwrap_or("").trim_matches(['<', '>']).to_ascii_lowercase() }

/// The receipt request of this message, if it has a usable one. None when there is none, when it is not one address we can send to, when the
/// message is itself automatic (a receipt for a receipt, a mailing-list robot), or when it asks to be answered by `me` (a message you wrote).
pub fn request(raw: &[u8], my_addresses: &[String]) -> Option<Request> {
    let dnt = raw_header(raw, "Disposition-Notification-To")?;
    let mut list = compose::parse_mailboxes(&decode_words(&dnt)).ok()?;
    if list.len() != 1 { return None; } // one address only: a receipt is never sent to several
    let to = list.remove(0);
    if my_addresses.iter().any(|m| m.eq_ignore_ascii_case(&to.addr)) { return None; }
    if let Some(a) = raw_header(raw, "Auto-Submitted") { if !a.trim().eq_ignore_ascii_case("no") { return None; } }
    let message_id = raw_header(raw, "Message-ID")?.trim().to_string();
    if message_id.is_empty() || message_id.contains(['\r', '\n', '\0']) { return None; }
    let subject = raw_header(raw, "Subject").map(|s| decode_words(&s)).unwrap_or_default();
    let from = raw_header(raw, "From").map(|s| decode_words(&s)).unwrap_or_default();
    // where would the receipt go compared with where the message came from (From and Return-Path)?
    let mut known = Vec::new();
    if let Ok(f) = compose::parse_mailboxes(&from) { known.extend(f.iter().map(|m| domain_of(&m.addr))); }
    if let Some(r) = raw_header(raw, "Return-Path") { known.push(domain_of(r.trim())); }
    let warning = (!known.iter().any(|d| *d == domain_of(&to.addr)))
        .then(|| format!("The receipt would go to {}, which is not where the message came from.", to.addr));
    Some(Request { to, message_id, subject, from, warning })
}

/// The receipt message, ready for the outbox. `me` is the identity that received the message; `now` is Unix seconds.
pub fn build(req: &Request, me: &Mailbox, now: i64) -> Result<compose::Built, ComposeError> {
    if !compose::valid_address(&me.addr) { return Err(ComposeError::BadAddress(me.addr.clone())); }
    if !compose::valid_address(&req.to.addr) { return Err(ComposeError::BadAddress(req.to.addr.clone())); }
    for (v, w) in [(&req.subject, "the subject"), (&req.message_id, "the message id")] {
        if v.contains(['\r', '\n', '\0']) { return Err(ComposeError::HeaderInjection(if w == "the subject" { "the subject" } else { "the message id" })); }
    }
    let domain = me.addr.rsplit('@').next().unwrap_or("localhost");
    let id = compose::fresh_message_id(domain);
    let shown = compose::fmt_utc(now);
    let human = format!("The message \"{}\" was displayed on {shown}.\r\n\r\nThis is no guarantee that the message has been read or understood.\r\n", req.subject.replace(['\r', '\n'], " "));
    let report = format!(
        "Reporting-UA: mMail; mMail\r\nFinal-Recipient: rfc822; {}\r\nOriginal-Message-ID: {}\r\nDisposition: manual-action/MDN-sent-manually; displayed\r\n",
        me.addr, req.message_id);
    let from = match &me.name { Some(n) if !n.is_empty() => Address::new_address(Some(n.clone()), me.addr.clone()), _ => Address::new_address(None::<String>, me.addr.clone()) };
    let body = MimePart::new("multipart/report; report-type=disposition-notification", vec![
        MimePart::new("text/plain", human),
        MimePart::new("message/disposition-notification", report).transfer_encoding("7bit"),
    ]);
    let raw = MessageBuilder::new()
        .from(from)
        .to(Address::new_address(req.to.name.clone().filter(|n| !n.is_empty()), req.to.addr.clone()))
        .subject(format!("Read: {}", req.subject))
        .message_id(id.clone())
        .date(now)
        .in_reply_to(req.message_id.trim_matches(['<', '>']).to_string())
        .header("Auto-Submitted", Raw::new("auto-replied"))
        .body(body)
        .write_to_vec().map_err(|e| ComposeError::Build(e.to_string()))?;
    Ok(compose::Built { raw, message_id: format!("<{id}>"), recipients: vec![req.to.addr.clone()] })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(extra: &str) -> Vec<u8> {
        format!("From: Ann <ann@corp.example>\r\nTo: me@mine.example\r\nSubject: =?UTF-8?B?4Lir4Lit4Lih?= plan\r\nMessage-ID: <m1@corp.example>\r\nDisposition-Notification-To: ann@corp.example\r\n{extra}\r\nbody\r\n").into_bytes()
    }
    const ME: &[&str] = &["me@mine.example"];
    fn mine() -> Vec<String> { ME.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn a_request_is_found_with_its_details() {
        let r = request(&msg(""), &mine()).unwrap();
        assert_eq!((r.to.addr.as_str(), r.message_id.as_str(), r.subject.as_str()), ("ann@corp.example", "<m1@corp.example>", "หอม plan"));
        assert!(r.warning.is_none(), "same domain as the sender: nothing to warn about");
    }

    #[test]
    fn no_request_for_automatic_mail_my_own_mail_several_addresses_or_none() {
        assert!(request(b"From: a@x.example\r\nMessage-ID: <1@x>\r\n\r\nhi", &mine()).is_none(), "no header");
        assert!(request(&msg("Auto-Submitted: auto-generated\r\n"), &mine()).is_none(), "robots do not get receipts");
        assert!(request(&msg("Auto-Submitted: no\r\n"), &mine()).is_some());
        let own = b"From: me@mine.example\r\nMessage-ID: <1@x>\r\nDisposition-Notification-To: me@mine.example\r\n\r\nhi";
        assert!(request(own, &mine()).is_none(), "a message I wrote");
        let many = b"From: a@x.example\r\nMessage-ID: <1@x>\r\nDisposition-Notification-To: a@x.example, b@y.example\r\n\r\nhi";
        assert!(request(many, &mine()).is_none(), "never to several");
        let bad = b"From: a@x.example\r\nMessage-ID: <1@x>\r\nDisposition-Notification-To: not an address\r\n\r\nhi";
        assert!(request(bad, &mine()).is_none());
        assert!(request(b"From: a@x.example\r\nDisposition-Notification-To: a@x.example\r\n\r\nhi", &mine()).is_none(), "nothing to refer to without a Message-ID");
    }

    #[test]
    fn a_receipt_that_would_go_elsewhere_carries_a_warning() {
        let raw = b"From: Bank <service@bank.example>\r\nMessage-ID: <1@x>\r\nDisposition-Notification-To: track@collector.example\r\n\r\nhi";
        let r = request(raw, &mine()).unwrap();
        assert!(r.warning.as_deref().is_some_and(|w| w.contains("track@collector.example")), "{:?}", r.warning);
    }

    #[test]
    fn the_receipt_is_a_multipart_report_to_the_requester_and_nothing_else() {
        let req = request(&msg(""), &mine()).unwrap();
        let built = build(&req, &Mailbox::named("Me", "me@mine.example"), 1_700_000_000).unwrap();
        let text = String::from_utf8(built.raw.clone()).unwrap();
        assert!(text.is_ascii(), "7-bit safe even with a Thai subject");
        assert_eq!(built.recipients, ["ann@corp.example"]);
        for want in ["To: <ann@corp.example>", "In-Reply-To: <m1@corp.example>", "Auto-Submitted: auto-replied", "multipart/report", "report-type=disposition-notification",
            "message/disposition-notification", "Final-Recipient: rfc822; me@mine.example", "Original-Message-ID: <m1@corp.example>", "Disposition: manual-action/MDN-sent-manually; displayed"] {
            assert!(text.contains(want), "missing {want:?} in:\r\n{text}");
        }
        let parsed = mail_parser::MessageParser::default().parse(&built.raw).unwrap();
        assert_eq!(parsed.subject().unwrap(), "Read: หอม plan");
        assert_eq!(parsed.from().unwrap().first().unwrap().address().unwrap(), "me@mine.example");
    }

    #[test]
    fn building_refuses_bad_addresses_and_header_injection() {
        let mut req = request(&msg(""), &mine()).unwrap();
        assert!(build(&req, &Mailbox::new("not-an-address"), 0).is_err());
        req.subject = "x\r\nBcc: evil@x.example".into();
        assert!(matches!(build(&req, &Mailbox::new("me@mine.example"), 0), Err(ComposeError::HeaderInjection(_))));
    }
}
