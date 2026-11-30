#!/usr/bin/env python3 -I
"""Export mail account CONNECTION settings (no passwords) from Apple Mail and Thunderbird. Read-only on both.

  tools/export_accounts.py > accounts.conf          then:  account_cli STORE import-file accounts.conf [--yes]

Sources: ~/Library/Accounts/Accounts4.sqlite (opened immutable) and the Thunderbird profile's prefs.js.
Passwords are never read: Apple keeps them in the Keychain, Thunderbird in logins.json (not opened here).
"""
import glob, os, plistlib, re, sqlite3, sys

HOME = os.path.expanduser("~")

def plain(v):
    """Apple stores property values as binary plists; strings may be NSKeyedArchiver wrappers."""
    try: v = plistlib.loads(v)
    except Exception: return None
    if isinstance(v, dict) and "$objects" in v:
        for o in v["$objects"][1:]:
            if isinstance(o, dict) and "NS.string" in o: return o["NS.string"]
            if isinstance(o, (str, int, bool)): return o
        return None
    return v

def apple():
    out = []
    db = sqlite3.connect(f"file:{HOME}/Library/Accounts/Accounts4.sqlite?immutable=1", uri=True)
    def props(pk):
        return {k: plain(v) for k, v in db.execute(
            "select ZKEY,ZVALUE from ZACCOUNTPROPERTY where ZOWNER=? and ZKEY in "
            "('Hostname','PortNumber','SSLEnabled','SSLIsDirect','AuthenticationScheme','IdentityEmailAddress',"
            "'ACPropertyFullName','SendingAccountIdentifier')", (pk,))}
    smtp = {}
    for pk, ident, user in db.execute("select a.Z_PK,a.ZIDENTIFIER,a.ZUSERNAME from ZACCOUNT a join ZACCOUNTTYPE t on t.Z_PK=a.ZACCOUNTTYPE where t.ZIDENTIFIER='com.apple.account.SMTP'"):
        smtp[ident] = (props(pk), user)
    for pk, ident, desc, user, t in db.execute("select a.Z_PK,a.ZIDENTIFIER,a.ZACCOUNTDESCRIPTION,coalesce(a.ZUSERNAME,(select ZUSERNAME from ZACCOUNT p where p.Z_PK=a.ZPARENTACCOUNT)),t.ZIDENTIFIER from ZACCOUNT a join ZACCOUNTTYPE t on t.Z_PK=a.ZACCOUNTTYPE where t.ZIDENTIFIER in ('com.apple.account.IMAP','com.apple.account.Exchange')"):
        p = props(pk)
        if t.endswith("Exchange"):
            out.append(dict(source="apple", name=desc or "exchange", protocol="exchange", host="outlook.office365.com", port="", username=user or p.get("IdentityEmailAddress") or "",
                            security="", auth="oauth2", from_addr=p.get("IdentityEmailAddress") or "", from_name=p.get("ACPropertyFullName") or ""))
            continue
        host = p.get("Hostname")
        if not host: continue  # the iCloud IMAP stub carries no host
        direct = p.get("SSLIsDirect"); tls = p.get("SSLEnabled")
        sec = "implicit" if direct else ("starttls" if tls else "none")
        auth = {"OAUTHBEARER": "oauth2", "ATOKEN2": "token"}.get((p.get("AuthenticationScheme") or "").upper(), "password")
        e = dict(source="apple", name=desc or user or host, protocol="imap", host=host, port=p.get("PortNumber") or "", username=user or p.get("IdentityEmailAddress") or "",
                 security=sec, auth=auth, auth_scheme=p.get("AuthenticationScheme") or "", from_addr=p.get("IdentityEmailAddress") or user or "", from_name=p.get("ACPropertyFullName") or "")
        s = smtp.get(p.get("SendingAccountIdentifier"))
        if s:
            sp, _ = s
            ssec = "implicit" if sp.get("SSLIsDirect") else ("starttls" if sp.get("SSLEnabled") else "none")
            e.update(smtp_host=sp.get("Hostname") or "", smtp_port=sp.get("PortNumber") or "", smtp_security=ssec)
        out.append(e)
    return out

def thunderbird():
    out = []
    for prefs in glob.glob(f"{HOME}/Library/Thunderbird/Profiles/*/prefs.js"):
        pr = {}
        for m in re.finditer(r'user_pref\("([^"]+)",\s*(.+?)\);\s*$', open(prefs, encoding="utf-8").read(), re.M):
            v = m.group(2).strip()
            pr[m.group(1)] = v[1:-1] if v.startswith('"') else (v == "true" if v in ("true", "false") else int(v) if re.fullmatch(r"-?\d+", v) else v)
        smtps = {}
        for k in pr:
            m = re.fullmatch(r"mail\.smtpserver\.(smtp\d+)\.hostname", k)
            if m: smtps[m.group(1)] = m.group(1)
        def smtp_of(sid):
            return {n: pr.get(f"mail.smtpserver.{sid}.{n}") for n in ("hostname", "port", "try_ssl", "username")}
        ident_of = {}
        for k, v in pr.items():
            m = re.fullmatch(r"mail\.account\.(account\d+)\.server", k)
            if m:
                acc = m.group(1)
                ids = str(pr.get(f"mail.account.{acc}.identities", "")).split(",")[0]
                ident_of[v] = ids
        for k, host in list(pr.items()):
            m = re.fullmatch(r"mail\.server\.(server\d+)\.hostname", k)
            if not m: continue
            s = m.group(1); typ = pr.get(f"mail.server.{s}.type")
            if typ not in ("imap", "pop3"): continue
            ident = ident_of.get(s, "")
            sock = pr.get(f"mail.server.{s}.socketType", 0)
            auth = {10: "oauth2"}.get(pr.get(f"mail.server.{s}.authMethod"), "password")
            e = dict(source="thunderbird", name=pr.get(f"mail.server.{s}.name") or host, protocol=typ, host=host,
                     port=pr.get(f"mail.server.{s}.port", 993 if typ == "imap" else 995), username=pr.get(f"mail.server.{s}.userName", ""),
                     security={3: "implicit", 2: "starttls"}.get(sock, "none"), auth=auth,
                     from_addr=pr.get(f"mail.identity.{ident}.useremail", ""), from_name=pr.get(f"mail.identity.{ident}.fullName", ""))
            sid = pr.get(f"mail.identity.{ident}.smtpServer")
            if sid and pr.get(f"mail.smtpserver.{sid}.hostname"):
                sp = smtp_of(sid)
                e.update(smtp_host=sp["hostname"], smtp_port=sp["port"] or "", smtp_security={3: "implicit", 2: "starttls"}.get(sp["try_ssl"], "starttls"))
            out.append(e)
    return out

def main():
    seen, rows = set(), []
    for e in apple() + thunderbird():   # Apple first: it carries the live IMAP accounts
        key = (str(e["host"]).lower(), str(e["username"]).lower(), e["protocol"])
        if key in seen: continue
        seen.add(key); rows.append(e)
    print("# Mail account connection settings. No passwords. Generated by tools/export_accounts.py (read-only on Apple Mail and Thunderbird).")
    for e in rows:
        print(f"\n[{e['name']}]")
        for k, v in e.items():
            if k != "name" and v not in ("", None): print(f"{k} = {v}")

main()
