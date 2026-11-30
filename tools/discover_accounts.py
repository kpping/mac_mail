#!/usr/bin/env python3 -I
"""Find the best protocol and server settings for each account in an env-style file, from scratch.

  tools/discover_accounts.py .env > accounts.conf        (accounts.conf has NO passwords; feed it to `account_cli STORE import-file`)

Input: [name] blocks with username (and optionally host, password). Output: the same block format as export_accounts.py.
Does NOT read Apple Mail or Thunderbird, and does NOT ask third-party settings databases (that would reveal your domains).
Sources: the domain's own DNS (MX, SRV) and its own autoconfig URL, then direct probing of the servers.
Passwords: kept in memory, never printed or written. One login attempt per account, only over a TLS connection whose
certificate verified (system trust store) and only if the server offers a password mechanism. No retries (avoids lockouts).
Progress goes to stderr.
"""
import imaplib, poplib, re, smtplib, socket, ssl, subprocess, sys, urllib.request

CTX = ssl.create_default_context()
T = 8
def log(*a): print(*a, file=sys.stderr)

def dig(args):
    try: return subprocess.run(["dig", "+short", "+time=3", "+tries=1"] + args, capture_output=True, text=True, timeout=10).stdout.split("\n")
    except Exception: return []

def parse_env(path):
    out, cur = [], None
    for line in open(path, encoding="utf-8"):
        l = line.strip()
        if not l or l.startswith("#"): continue
        m = re.fullmatch(r"\[(.+)\]", l)
        if m: cur = {"name": m.group(1)}; out.append(cur)
        elif cur is not None and "=" in l:
            k, v = l.split("=", 1); cur[k.strip().lower()] = v.strip().strip('"')
    return out

def hints(domain, label=""):
    """Candidate hosts from the domain's own DNS, best first. Returns (imap_hosts, smtp_hosts, note)."""
    imap, smtp, note = [], [], ""
    for line in dig(["SRV", f"_imaps._tcp.{domain}"]):
        p = line.split()
        if len(p) == 4 and p[3] != ".": imap.append(p[3].rstrip("."))
    for line in dig(["SRV", f"_submissions._tcp.{domain}"]) + dig(["SRV", f"_submission._tcp.{domain}"]):
        p = line.split()
        if len(p) == 4 and p[3] != ".": smtp.append(p[3].rstrip("."))
    mx = " ".join(dig(["MX", domain])).lower()
    # the section name is the user's own label: trust it as a hint (an Apple ID can use any email address)
    lab = label.lower()
    if "icloud" in lab: imap.append("imap.mail.me.com"); smtp.append("smtp.mail.me.com"); note = "iCloud (from your label)"
    if "yahoo" in lab: imap.append("imap.mail.yahoo.com"); smtp.append("smtp.mail.yahoo.com"); note = "Yahoo (from your label)"
    if "aol" in lab: imap.append("imap.aol.com"); smtp.append("smtp.aol.com"); note = "AOL (from your label)"
    if ("protonmail" in mx or "proton.ch" in mx) and not imap: note = "Proton Mail: no direct IMAP, needs Proton Bridge on localhost"
    if "yahoodns.net" in mx:
        aol = "aol" in mx or "aol" in domain
        imap.append("imap.aol.com" if aol else "imap.mail.yahoo.com"); smtp.append("smtp.aol.com" if aol else "smtp.mail.yahoo.com"); note = "AOL" if aol else "Yahoo"
    if "google.com" in mx or "googlemail.com" in mx: imap.append("imap.gmail.com"); smtp.append("smtp.gmail.com"); note = "Google-hosted"
    elif "mail.protection.outlook.com" in mx: imap.append("outlook.office365.com"); smtp.append("smtp.office365.com"); note = "Microsoft 365-hosted"
    elif "icloud.com" in mx: imap.append("imap.mail.me.com"); smtp.append("smtp.mail.me.com"); note = "iCloud-hosted"
    elif "privateemail" in mx or "registrar-servers" in mx: imap.append("mail.privateemail.com"); smtp.append("mail.privateemail.com"); note = "Namecheap Private Email"
    for h in ("autoconfig." + domain, domain):
        try:
            u = f"https://{h}/.well-known/autoconfig/mail/config-v1.1.xml" if h == domain else f"https://{h}/mail/config-v1.1.xml"
            x = urllib.request.urlopen(u, timeout=5, context=CTX).read(20000).decode("utf-8", "ignore")
            for m in re.finditer(r'<incomingServer type="imap">.*?<hostname>([^<]+)</hostname>', x, re.S): imap.insert(0, m.group(1))
            for m in re.finditer(r'<outgoingServer type="smtp">.*?<hostname>([^<]+)</hostname>', x, re.S): smtp.insert(0, m.group(1))
        except Exception: pass
    if domain in ("outlook.com", "hotmail.com", "live.com", "msn.com"): imap.append("outlook.office365.com"); smtp.append("smtp-mail.outlook.com"); note = "Microsoft personal"
    if domain in ("icloud.com", "me.com", "mac.com"): imap.append("imap.mail.me.com"); smtp.append("smtp.mail.me.com"); note = "iCloud"
    if domain in ("gmail.com", "googlemail.com"): imap.append("imap.gmail.com"); smtp.append("smtp.gmail.com"); note = "Google"
    imap += [f"imap.{domain}", f"mail.{domain}", domain]
    smtp += [f"smtp.{domain}", f"mail.{domain}", domain]
    dedup = lambda l: list(dict.fromkeys(l))
    return dedup(imap), dedup(smtp), note

def cert_info(host, port=993):
    """Certificate of a server we do NOT trust, read without sending anything: subject names, issuer, expiry, SHA-256."""
    try:
        ctx = ssl.create_default_context(); ctx.check_hostname = False; ctx.verify_mode = ssl.CERT_NONE
        with socket.create_connection((host, port), timeout=T) as raw, ctx.wrap_socket(raw, server_hostname=host) as s:
            pem = ssl.DER_cert_to_PEM_cert(s.getpeercert(True))
        txt = subprocess.run(["openssl", "x509", "-noout", "-text", "-enddate", "-fingerprint", "-sha256"], input=pem, capture_output=True, text=True, timeout=10).stdout
        names = sorted(set(re.findall(r"DNS:([^,\s]+)", txt)))
        cn = re.search(r"Subject:.*?CN\s*=\s*([^,\n]+)", txt)
        iss = re.search(r"Issuer:.*?(?:O|CN)\s*=\s*([^,\n]+)", txt)
        end = re.search(r"notAfter=(.+)", txt); fp = re.search(r"Fingerprint=(.+)", txt)
        return f"cert CN={cn.group(1).strip() if cn else '?'} names={','.join(names[:6]) or '-'} issuer={iss.group(1).strip() if iss else '?'} expires={end.group(1).strip() if end else '?'} sha256={fp.group(1).strip() if fp else '?'}"
    except Exception as e: return f"cert unreadable ({type(e).__name__})"

def mechs(caps):
    return sorted({c.split("=", 1)[1].upper() for c in caps if c.upper().startswith("AUTH=")})

def probe_imap(host):
    """-> dict(port, security, caps, mechs, tls_ok, error) for the best working IMAP endpoint, else {error}."""
    err = []
    try:
        c = imaplib.IMAP4_SSL(host, 993, ssl_context=CTX, timeout=T)
        caps = list(c.capabilities); c.logout()
        return dict(port=993, security="implicit", caps=caps, mechs=mechs(caps), tls_ok=True)
    except ssl.SSLCertVerificationError as e: err.append(f"993 certificate not trusted ({e.verify_message})")
    except Exception as e: err.append(f"993 {type(e).__name__}")
    try:
        c = imaplib.IMAP4(host, 143, timeout=T)
        if "STARTTLS" in c.capabilities:
            c.starttls(CTX); caps = list(c.capabilities); c.logout()
            return dict(port=143, security="starttls", caps=caps, mechs=mechs(caps), tls_ok=True)
        err.append("143 no STARTTLS (plaintext only: refused)"); c.logout()
    except ssl.SSLCertVerificationError as e: err.append(f"143 certificate not trusted ({e.verify_message})")
    except Exception as e: err.append(f"143 {type(e).__name__}")
    return dict(error="; ".join(err))

def probe_pop(host):
    try:
        c = poplib.POP3_SSL(host, 995, context=CTX, timeout=T); caps = list(c.capa()); c.quit()
        return dict(port=995, security="implicit", caps=caps)
    except Exception: return None

def probe_smtp(host):
    for port, mode in ((465, "implicit"), (587, "starttls")):
        try:
            if mode == "implicit": s = smtplib.SMTP_SSL(host, port, context=CTX, timeout=T)
            else:
                s = smtplib.SMTP(host, port, timeout=T); s.ehlo(); s.starttls(context=CTX)
            s.ehlo(); auth = set(s.esmtp_features.get("auth", "").upper().split()); s.quit()
            return dict(port=port, security=mode, mechs=sorted(auth))
        except Exception: continue
    return None

def try_login(host, port, security, user, pw):
    """One attempt over verified TLS. -> 'ok' | 'rejected' | 'error: ...' (never contains the password)."""
    try:
        c = imaplib.IMAP4_SSL(host, port, ssl_context=CTX, timeout=T) if security == "implicit" else imaplib.IMAP4(host, port, timeout=T)
        if security == "starttls": c.starttls(CTX)
        if "LOGINDISABLED" in c.capabilities: return "not offered (LOGINDISABLED)"
        try: c.login(user, pw)
        except imaplib.IMAP4.error as e:
            return "rejected: " + str(e).replace(pw, "***")[:80]
        c.logout(); return "ok"
    except Exception as e: return "error: " + type(e).__name__

def main(path):
    entries = parse_env(path)
    only = sys.argv[2].split(",") if len(sys.argv) > 2 else None
    if only: entries = [e for e in entries if e["name"] in only]
    cache, out = {}, ["# Discovered account settings. No passwords. Generated by tools/discover_accounts.py.", ""]
    for e in entries:
        name, user = e["name"], e.get("username", "")
        domain = user.split("@", 1)[1].lower() if "@" in user else ""
        log(f"[{name}] domain {domain or '?'}")
        himap, hsmtp, note = hints(domain, name) if domain else ([], [], "")
        given = e.get("host", "")
        cands = ([given] + himap) if given else himap
        if "Proton" in note: cands = []
        notes, found = [], None
        for h in cands:
            if h not in cache: cache[h] = probe_imap(h)
            r = cache[h]
            log(f"   imap {h}: {r.get('port', r.get('error'))}")
            if "port" in r: found = (h, r); break
            notes.append(f"{h}: {r['error']}")
            if given and h == given and len(notes) >= 1 and not himap: break
        out.append(f"[{name}]")
        out.append("source = discovered")
        if note: out.append(f"note = {note}")
        out.append(f"username = {user}")
        if not found:
            pop = next((probe_pop(h) for h in cands[:3] if probe_pop(h)), None)
            out.append("protocol = " + ("pop3" if pop else "unknown"))
            out.append("status = no trusted IMAP endpoint; " + " | ".join(notes)[:300])
            bad = next((h for h in cands if "certificate not trusted" in cache.get(h, {}).get("error", "")), None)
            if bad: out.append(f"untrusted_server = {bad}"); out.append("cert = " + cert_info(bad))
            out.append(""); continue
        host, r = found
        out += ["protocol = imap", f"host = {host}", f"port = {r['port']}", f"security = {r['security']}"]
        out.append("auth_mechanisms = " + (",".join(r["mechs"]) or "none advertised"))
        pw = e.get("password", "")
        mech_pw = any(m in r["mechs"] for m in ("PLAIN", "LOGIN", "CRAM-MD5")) or "LOGINDISABLED" not in r["caps"]
        if pw and mech_pw:
            res = try_login(host, r["port"], r["security"], user, pw)
            log(f"   login: {res.split(':')[0]}")
            out.append(f"login = {res}")
            out.append("auth = " + ("password" if res == "ok" else ("oauth2" if "XOAUTH2" in r["mechs"] or "OAUTHBEARER" in r["mechs"] else "password")))
        else:
            out.append("login = not tried"); out.append("auth = " + ("oauth2" if any("OAUTH" in m for m in r["mechs"]) else "password"))
        prov = {"outlook.office365.com": "microsoft", "imap.gmail.com": "google"}.get(host)
        if prov and out[-1].startswith("auth = oauth2") or (prov and any(l.startswith("auth = oauth2") for l in out[-4:])): out.append(f"oauth_provider = {prov}")
        sm = None
        # outgoing: an explicit smtp_host first, then the domain's own hints; the incoming host is only a last resort
        # (it is the IMAP host, e.g. imap.gmail.com, which is not where mail is submitted)
        for h in ([e["smtp_host"]] if e.get("smtp_host") else []) + hsmtp + ([given] if given else []):
            sm = cache.get(("s", h)) or probe_smtp(h); cache[("s", h)] = sm
            if sm: out += [f"smtp_host = {h}", f"smtp_port = {sm['port']}", f"smtp_security = {sm['security']}", "smtp_auth = " + (",".join(sm['mechs']) or "none advertised")]; break
        if not sm: out.append("smtp = not found")
        out += [f"from_addr = {user}", ""]
    print("\n".join(out))

main(sys.argv[1])
