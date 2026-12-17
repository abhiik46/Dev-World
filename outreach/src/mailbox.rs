//! Read-only IMAP for reply suggestions. Neither the mailbox nor message flags are changed.

use std::{
    collections::HashMap,
    env,
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use mailparse::{DispositionType, MailHeader, MailHeaderMap, ParsedMail};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned, pki_types::ServerName};

use crate::{Channel, api::setting, batch::safe_text, delivery, reply::Event};

const MAX_MAIL: usize = 256 * 1024;
const MAX_TEXT: usize = 8 * 1024;

struct OAuth<'a> {
    user: &'a str,
    token: &'a str,
}

impl imap::Authenticator for OAuth<'_> {
    type Response = String;
    fn process(&self, challenge: &[u8]) -> String {
        // An XOAUTH2 error challenge expects an empty acknowledgement.
        if !challenge.is_empty() {
            return String::new();
        }
        format!("user={}\x01auth=Bearer {}\x01\x01", self.user, self.token)
    }
}

// IMAP UIDs identify immutable message bodies only within a UIDVALIDITY epoch.
// Keep at most the current page of parsed text in RAM, never raw MIME or attachments.
#[derive(Default)]
pub struct Page {
    validity: Option<u32>,
    entries: HashMap<u32, Option<Event>>,
    overflow: bool,
}

pub fn inbox(page: &mut Page) -> Result<Vec<Event>> {
    let host = setting("IMAP_HOST", Some("imap.gmail.com"))?;
    let port = setting("IMAP_PORT", Some("993"))?
        .parse::<u16>()
        .context("invalid IMAP_PORT")?;
    ensure!(port != 0, "invalid IMAP_PORT");
    let sender = env::var("SMTP_FROM").ok();
    let user = setting("IMAP_USERNAME", sender.as_deref())?;
    let oauth = env::var_os("IMAP_OAUTH2_TOKEN").is_some();
    ensure!(
        oauth != env::var_os("IMAP_PASSWORD").is_some(),
        "set exactly one of IMAP_PASSWORD or IMAP_OAUTH2_TOKEN"
    );
    let secret = setting(
        if oauth {
            "IMAP_OAUTH2_TOKEN"
        } else {
            "IMAP_PASSWORD"
        },
        None,
    )?;
    ensure!(
        !oauth || !secret.contains(char::is_whitespace),
        "IMAP_OAUTH2_TOKEN must be a raw token"
    );

    let server = ServerName::try_from(host.as_str()).context("invalid IMAP_HOST")?;
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let tls = ClientConnection::new(Arc::new(config), server.to_owned())?;
    let tcp = (host.as_str(), port)
        .to_socket_addrs()
        .context("cannot resolve IMAP_HOST")?
        .find_map(|addr| TcpStream::connect_timeout(&addr, Duration::from_secs(10)).ok())
        .context("cannot reach IMAP server")?;
    let timeout = Some(Duration::from_secs(30));
    tcp.set_read_timeout(timeout)?;
    tcp.set_write_timeout(timeout)?;

    // Avoid including raw server errors, which can contain credentials or mail.
    let mut client = imap::Client::new(StreamOwned::new(tls, tcp));
    client
        .read_greeting()
        .map_err(|_| anyhow!("IMAP TLS or greeting failed"))?;
    let mut session = if oauth {
        client.authenticate(
            "XOAUTH2",
            &OAuth {
                user: &user,
                token: &secret,
            },
        )
    } else {
        client.login(&user, secret)
    }
    .map_err(|_| anyhow!("IMAP login failed. Check access, username and credentials"))?;
    let result = unread(&mut session, &user, sender.as_deref(), page);
    let _ = session.logout();
    result.map_err(|_| anyhow!("IMAP read failed. Check INBOX access and connectivity"))
}

fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn unread<T: Read + Write>(
    session: &mut imap::Session<T>,
    user: &str,
    sender: Option<&str>,
    page: &mut Page,
) -> imap::Result<Vec<Event>> {
    let validity = session.examine("INBOX")?.uid_validity;
    if validity.is_none() || page.validity != validity {
        page.entries.clear();
        page.validity = validity;
    }
    // Recheck flags on every poll, even for cached messages.
    let mut uids: Vec<_> = session
        .uid_search(format!("UNSEEN UNDELETED SMALLER {}", MAX_MAIL + 1))?
        .into_iter()
        .collect();
    uids.sort_unstable_by(|a, b| b.cmp(a));
    if uids.len() > 10 && !page.overflow {
        eprintln!(
            "Only the newest 10 of {} matching emails will be checked. Review older mail in your inbox.",
            uids.len()
        );
    }
    page.overflow = uids.len() > 10;
    uids.truncate(10);
    page.entries.retain(|uid, _| uids.contains(uid));
    let mut missing: Vec<_> = uids
        .iter()
        .copied()
        .filter(|uid| !page.entries.contains_key(uid))
        .collect();
    if !missing.is_empty() {
        let sizes = session.uid_fetch(uid_set(&missing), "(UID RFC822.SIZE)")?;
        missing.retain(|uid| {
            sizes.iter().any(|row| {
                row.uid == Some(*uid) && row.size.is_some_and(|size| size as usize <= MAX_MAIL)
            })
        });
    }
    if !missing.is_empty() {
        let mails = session.uid_fetch(uid_set(&missing), "(UID BODY.PEEK[])")?;
        for row in mails.iter() {
            if let (Some(uid), Some(raw)) = (row.uid, row.body())
                && missing.contains(&uid)
            {
                page.entries.insert(uid, parse_event(raw, user, sender));
            }
        }
    }
    Ok(uids
        .iter()
        .filter_map(|uid| page.entries.get(uid)?.clone())
        .collect())
}

fn one_address(headers: &[MailHeader<'_>], key: &str) -> Option<String> {
    let [header] = headers.get_all_headers(key)[..] else {
        return None;
    };
    let address = mailparse::addrparse_header(header)
        .ok()?
        .extract_single_info()?
        .addr;
    delivery::validate_recipient(Channel::Email, &address).ok()?;
    Some(address)
}

fn automated(headers: &[MailHeader<'_>]) -> bool {
    headers.iter().any(|header| {
        let key = header.get_key_ref().to_ascii_lowercase();
        match key.as_str() {
            "auto-submitted" => !header.get_value().trim().eq_ignore_ascii_case("no"),
            "authentication-results" => header
                .get_value()
                .to_ascii_lowercase()
                .contains("dmarc=fail"),
            "return-path" => header.get_value().trim() == "<>",
            "precedence" => matches!(
                header.get_value().trim().to_ascii_lowercase().as_str(),
                "bulk" | "list" | "junk" | "auto_reply"
            ),
            "x-autoreply"
            | "x-autorespond"
            | "x-auto-response-suppress"
            | "x-failed-recipients"
            | "x-loop" => true,
            _ => key.starts_with("list-"),
        }
    })
}

fn plain_text(mail: &ParsedMail<'_>) -> Option<String> {
    let disposition = mail.get_content_disposition();
    if disposition.disposition != DispositionType::Inline
        || disposition.params.contains_key("filename")
        || mail.ctype.params.contains_key("name")
    {
        return None;
    }
    match mail.ctype.mimetype.as_str() {
        "text/plain" => mail.get_body().ok(),
        "multipart/alternative" | "multipart/mixed" | "multipart/related" | "multipart/signed" => {
            mail.subparts.iter().find_map(plain_text)
        }
        _ => None,
    }
}

// Message-IDs can have a longer local part than an email address. Accept the
// ordinary ASCII dot-atom form and never pass raw headers through to SMTP.
fn message_id(headers: &[MailHeader<'_>]) -> Option<String> {
    let [header] = headers.get_all_headers("Message-ID")[..] else {
        return None;
    };
    let id = header.get_value().trim().to_owned();
    let (local, domain) = id.strip_prefix('<')?.strip_suffix('>')?.split_once('@')?;
    let atom = |text: &str| {
        text.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b))
        })
    };
    if id.len() > 512 || !atom(local) || !atom(domain) {
        return None;
    }
    Some(id)
}

// Do not match rules against the quoted thread or send that history to an AI.
fn newest_text(body: &str) -> String {
    let mut text = String::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('>')
            || trimmed == "-----Original Message-----"
            || (trimmed.starts_with("On ") && trimmed.ends_with(" wrote:"))
        {
            break;
        }
        text.push_str(line);
        text.push('\n');
    }
    text.trim().to_owned()
}

fn parse_event(raw: &[u8], user: &str, sender: Option<&str>) -> Option<Event> {
    // Bound MIME recursion before handing potentially nested multipart mail to the parser.
    if raw.len() > MAX_MAIL
        || raw
            .split(|c| *c == b'\n')
            .filter(|line| {
                line.get(..12)
                    .is_some_and(|key| key.eq_ignore_ascii_case(b"Content-Type"))
            })
            .nth(32)
            .is_some()
    {
        return None;
    }
    let mail = mailparse::parse_mail(raw).ok()?;
    let headers = &mail.headers;
    if automated(headers) {
        return None;
    }
    let to = one_address(headers, "From")?;
    // A Reply-To must not turn an inbound message into mail to a third party.
    if headers.get_first_header("Reply-To").is_some()
        && !one_address(headers, "Reply-To")?.eq_ignore_ascii_case(&to)
    {
        return None;
    }
    let local = to.split_once('@')?.0.to_ascii_lowercase();
    if to.eq_ignore_ascii_case(user)
        || sender.is_some_and(|s| to.eq_ignore_ascii_case(s))
        || matches!(
            local.as_str(),
            "mailer-daemon" | "postmaster" | "noreply" | "no-reply" | "do-not-reply" | "donotreply"
        )
    {
        return None;
    }
    let id = message_id(headers)?;
    let subject = headers.get_first_value("Subject").unwrap_or_default();
    let message = newest_text(&plain_text(&mail)?);
    if subject.chars().count() > 200
        || subject.contains(char::is_control)
        || message.is_empty()
        || message.len() > MAX_TEXT
        || !safe_text(&message)
        || !safe_text(&subject)
        || !safe_text(&to)
    {
        return None;
    }
    Some(Event {
        channel: Channel::Email,
        to,
        id,
        subject,
        message,
        last_inbound_unix: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADERS: &str = "From: Ada <ada@example.org>\r\nMessage-ID: <abc@example.org>\r\n";

    #[test]
    fn oauth_responds_once_and_acknowledges_errors() {
        use imap::Authenticator;
        let auth = OAuth {
            user: "jo@example.org",
            token: "token",
        };
        assert_eq!(
            auth.process(&[]),
            "user=jo@example.org\x01auth=Bearer token\x01\x01"
        );
        assert!(auth.process(b"error").is_empty());
    }

    fn parsed(raw: &str) -> Option<Event> {
        parse_event(raw.as_bytes(), "user@example.org", Some("me@example.org"))
    }

    #[test]
    fn extracts_only_inline_plain_text_and_decodes_mime() {
        let event = parsed(&format!("{HEADERS}Reply-To: ada@example.org\r\n\
            Subject: =?UTF-8?Q?Caf=C3=A9?=\r\nContent-Type: multipart/mixed; boundary=test\r\n\r\n\
            --test\r\nContent-Type: text/plain\r\nContent-Disposition: attachment\r\n\r\nAttachment\r\n\
            --test\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nHours=3F\r\n--test--\r\n")).unwrap();
        assert_eq!(event.id, "<abc@example.org>");
        assert_eq!(event.to, "ada@example.org");
        assert_eq!(event.subject, "Café");
        assert_eq!(event.message, "Hours?");
    }

    #[test]
    fn keeps_the_new_reply_separate_from_quoted_history() {
        let raw =
            format!("{HEADERS}\r\nNo thanks\r\n\r\nOn Sun, Rae wrote:\r\n> What are your hours?");
        assert_eq!(parsed(&raw).unwrap().message, "No thanks");
        assert!(parsed(&format!("{HEADERS}\r\n> What are your hours?")).is_none());
    }

    #[test]
    fn ignores_ambiguous_automated_or_unsafe_messages() {
        for header in [
            "Auto-Submitted: auto-replied",
            "Authentication-Results: mx.example.org; dmarc=fail",
            "List-Id: example",
            "Precedence: bulk",
            "Return-Path: <>",
            "From: other@example.org",
            "Reply-To: other@example.org",
            "Message-ID: <second@example.org>",
            "Content-Type: text/html",
        ] {
            assert!(
                parsed(&format!("{HEADERS}{header}\r\n\r\nHello")).is_none(),
                "{header}"
            );
        }
        for address in [
            "Me@example.org",
            "user@example.org",
            "no-reply@example.org",
            "mailer-daemon@example.org",
        ] {
            assert!(
                parsed(&format!("{HEADERS}\r\nHello").replace("ada@example.org", address))
                    .is_none()
            );
        }
        for id in ["", "<invalid>", "<a@example.org> <b@example.org>"] {
            assert!(
                parsed(&format!("{HEADERS}\r\nHello").replace("<abc@example.org>", id)).is_none()
            );
        }
        assert!(parsed(&format!("{HEADERS}\r\n{}", "a".repeat(MAX_TEXT + 1))).is_none());
        assert!(parsed(&format!("{HEADERS}\r\nHi\x1b[1m")).is_none());
    }

    fn simulate(responses: &str) -> (Vec<Event>, String) {
        simulate_page(responses, &mut Page::default())
    }

    fn simulate_page(responses: &str, page: &mut Page) -> (Vec<Event>, String) {
        struct Script<'a> {
            responses: &'a [u8],
            commands: &'a mut Vec<u8>,
        }
        impl Read for Script<'_> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.responses.read(b)
            }
        }
        impl Write for Script<'_> {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.commands.write(b)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut commands = Vec::new();
        let mut client = imap::Client::new(Script {
            responses: responses.as_bytes(),
            commands: &mut commands,
        });
        client.read_greeting().unwrap();
        let mut session = client.login("me", "test").map_err(|(err, _)| err).unwrap();
        let events = unread(&mut session, "me@example.org", None, page).unwrap();
        drop(session);
        (events, String::from_utf8(commands).unwrap())
    }

    #[test]
    fn empty_inbox_has_no_fetch() {
        let (events, sent) = simulate(
            "* OK ready\r\na1 OK login\r\na2 OK read only\r\n* SEARCH\r\na3 OK search\r\n",
        );
        assert!(events.is_empty());
        assert!(!sent.contains("FETCH"));
    }

    #[test]
    fn imap_is_read_only_and_skips_oversized_mail_before_downloading() {
        let raw = format!("{HEADERS}\r\nHours?");
        let n = raw.len();
        let responses = format!(
            "* OK ready\r\na1 OK login\r\n* 2 EXISTS\r\na2 OK read only\r\n\
            * SEARCH 5 6\r\na3 OK search\r\n\
            * 1 FETCH (UID 5 RFC822.SIZE 999999)\r\n* 2 FETCH (UID 6 RFC822.SIZE {n})\r\na4 OK sizes\r\n\
            * 2 FETCH (UID 6 BODY[] {{{n}}}\r\n{raw})\r\na5 OK bodies\r\n"
        );
        let (events, sent) = simulate(&responses);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message, "Hours?");
        assert!(sent.contains("EXAMINE"));
        assert!(sent.contains("UID SEARCH UNSEEN"));
        assert!(sent.contains("UID FETCH 6 (UID BODY.PEEK[])"));
        assert!(!sent.contains("STORE") && !sent.contains("EXPUNGE"));
    }

    #[test]
    fn polls_reuse_bodies_only_for_unchanged_unread_uids() {
        let mut page = Page::default();
        let search = |epoch, ids| {
            format!(
                "* OK ready\r\na1 OK login\r\n* OK [UIDVALIDITY {epoch}] valid\r\n\
             a2 OK read only\r\n* SEARCH{ids}\r\na3 OK search\r\n"
            )
        };
        let fetch = |epoch, text| {
            let raw = format!("{HEADERS}\r\n{text}");
            let n = raw.len();
            format!(
                "{}* 1 FETCH (UID 6 RFC822.SIZE {n})\r\na4 OK sizes\r\n\
                     * 1 FETCH (UID 6 BODY[] {{{n}}}\r\n{raw})\r\na5 OK body\r\n",
                search(epoch, " 6")
            )
        };

        let (first, _) = simulate_page(&fetch(7, "Hours?"), &mut page);
        assert_eq!(first[0].message, "Hours?");
        let (again, sent) = simulate_page(&search(7, " 6"), &mut page);
        assert_eq!(again[0].message, "Hours?");
        assert!(sent.contains("UID SEARCH") && !sent.contains("FETCH"));

        let (changed, sent) = simulate_page(&fetch(8, "Stop"), &mut page);
        assert_eq!(changed[0].message, "Stop");
        assert!(sent.contains("BODY.PEEK"));
        let (read, _) = simulate_page(&search(8, ""), &mut page);
        assert!(read.is_empty() && page.entries.is_empty());
    }
}
