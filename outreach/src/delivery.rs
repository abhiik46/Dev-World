//! Blocking transports for a single, paced sender. Only live runs load credentials.

use std::{env, net::IpAddr, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use lettre::{
    Address, Message, SmtpTransport, Transport,
    message::header::{ContentType, HeaderName, HeaderValue},
    transport::smtp::{
        self, SmtpTransportBuilder,
        authentication::{Credentials, DEFAULT_MECHANISMS, Mechanism},
    },
};

use crate::{Channel, Draft, api::setting, instagram::Instagram};

const TIMEOUT: Duration = Duration::from_secs(30);

fn email_address(value: &str) -> Result<Address> {
    // Accept one bare mailbox. Display names, address lists and extra headers
    // must never change the envelope or the recipient used for suppression.
    ensure!(value.len() <= 254, "email address exceeds 254 bytes");
    ensure!(
        !value.contains([',', ';', '<', '>'])
            && !value.contains(char::is_whitespace)
            && !value.contains(char::is_control),
        "expected one bare email address"
    );
    let address: Address = value.parse().context("invalid email address")?;
    // The domain must have one spelling for both the opt-out hash and the envelope.
    ensure!(
        address.domain().is_ascii(),
        "use the ASCII (Punycode) form of the email domain"
    );
    Ok(address)
}

pub fn validate_recipient(channel: Channel, to: &str) -> Result<()> {
    match channel {
        Channel::Email => {
            email_address(to)?;
        }
        Channel::Instagram => ensure!(
            crate::instagram::valid_id(to),
            "Instagram requires a numeric Instagram-scoped recipient ID"
        ),
    }
    Ok(())
}

pub fn validate_headers(channel: Channel, to: &str, subject: &str) -> Result<()> {
    validate_recipient(channel, to)?;
    match channel {
        Channel::Email => ensure!(
            !subject.trim().is_empty()
                && !subject.contains(char::is_control)
                && subject.chars().count() <= 200,
            "email requires a single-line subject of at most 200 characters"
        ),
        Channel::Instagram => ensure!(subject.is_empty(), "Instagram has no subject"),
    }
    Ok(())
}

pub fn validate(draft: &Draft) -> Result<()> {
    validate_headers(draft.channel, &draft.to, &draft.subject)?;
    ensure!(!draft.body.trim().is_empty(), "empty message");
    if matches!(draft.channel, Channel::Instagram) {
        ensure!(
            draft.body.len() <= 1000,
            "Instagram text exceeds 1000 bytes"
        );
    }
    Ok(())
}

struct Email {
    sender: Address,
    transport: SmtpTransport,
}

fn smtp_relay(host: &str, tls: &str, port: Option<&str>) -> Result<SmtpTransportBuilder> {
    ensure!(
        host.parse::<IpAddr>().is_ok()
            || (host.len() <= 253
                && host.split('.').all(|label| {
                    (1..=63).contains(&label.len())
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })),
        "SMTP_HOST must be a hostname or IP address without a scheme or port"
    );
    // Both constructors verify certificates. STARTTLS must succeed before AUTH.
    let relay = match tls {
        "implicit" => SmtpTransport::relay(host)?,
        "starttls" => SmtpTransport::starttls_relay(host)?,
        _ => bail!("SMTP_TLS must be implicit or starttls"),
    };
    let Some(port) = port else { return Ok(relay) };
    let port = port.parse::<u16>().context("invalid SMTP_PORT")?;
    ensure!(port != 0, "invalid SMTP_PORT");
    ensure!(
        !matches!((tls, port), ("implicit", 587) | ("starttls", 465)),
        "SMTP_TLS and SMTP_PORT disagree. Use implicit on 465 or starttls on 587"
    );
    Ok(relay.port(port))
}

fn smtp_auth(password: bool, oauth: bool) -> Result<(&'static str, &'static [Mechanism])> {
    match (password, oauth) {
        (true, false) => Ok(("SMTP_PASSWORD", DEFAULT_MECHANISMS)),
        // Never present an OAuth access token to a password mechanism.
        (false, true) => Ok(("SMTP_OAUTH2_TOKEN", &[Mechanism::Xoauth2])),
        _ => bail!("set exactly one of SMTP_PASSWORD or SMTP_OAUTH2_TOKEN"),
    }
}

// Provider responses may echo credentials, recipient addresses or message content.
fn smtp_error(error: smtp::Error) -> anyhow::Error {
    match error.status() {
        Some(status) if u16::from(status) == 535 => {
            anyhow!("SMTP login rejected (535). Check the username, app password or access token")
        }
        Some(status) => anyhow!("SMTP rejected the request ({status})"),
        None if error.is_timeout() => anyhow!("SMTP timed out"),
        None if error.is_tls() => {
            anyhow!("SMTP TLS negotiation failed. Check the host and TLS mode")
        }
        None => {
            anyhow!("SMTP connection failed. Check connectivity, TLS and authentication settings")
        }
    }
}

fn email_message(sender: Address, draft: &Draft) -> Result<Message> {
    let mut builder = Message::builder()
        .from(sender.into())
        .to(email_address(&draft.to)?.into())
        .subject(&draft.subject)
        .header(ContentType::TEXT_PLAIN);
    if let Some(id) = &draft.reply_id {
        // Thread support mail and tell compliant responders to avoid mail loops.
        builder = builder.in_reply_to(id.clone()).raw_header(HeaderValue::new(
            HeaderName::new_from_ascii("Auto-Submitted".into())?,
            "auto-replied".into(),
        ));
    }
    Ok(builder.body(draft.body.clone())?)
}

impl Email {
    fn from_env() -> Result<Self> {
        let sender = email_address(&setting("SMTP_FROM", None)?).context("invalid SMTP_FROM")?;
        let host = setting("SMTP_HOST", Some("smtp.gmail.com"))?;
        let tls = setting("SMTP_TLS", Some("implicit"))?;
        let port = env::var_os("SMTP_PORT")
            .map(|_| setting("SMTP_PORT", None))
            .transpose()?;
        let username = setting("SMTP_USERNAME", Some(sender.as_ref()))?;
        let (name, mechanisms) = smtp_auth(
            env::var_os("SMTP_PASSWORD").is_some(),
            env::var_os("SMTP_OAUTH2_TOKEN").is_some(),
        )?;
        let secret = setting(name, None)?;
        if name == "SMTP_OAUTH2_TOKEN" {
            ensure!(
                !secret.contains(char::is_whitespace),
                "SMTP_OAUTH2_TOKEN must contain only the raw token"
            );
        }
        let transport = smtp_relay(&host, &tls, port.as_deref())?
            .timeout(Some(TIMEOUT))
            .authentication(mechanisms.to_vec())
            .credentials(Credentials::new(username, secret))
            .build();
        Ok(Self { sender, transport })
    }

    fn send(&self, draft: &Draft) -> Result<()> {
        let message = email_message(self.sender.clone(), draft)?;
        self.transport.send(&message).map_err(smtp_error)?;
        Ok(())
    }
}

/// Authenticate and issue NOOP without handing the relay a draft or recipient.
pub fn check_smtp() -> Result<()> {
    let connected = Email::from_env()?
        .transport
        .test_connection()
        .map_err(smtp_error)?;
    ensure!(connected, "SMTP server did not acknowledge NOOP");
    Ok(())
}

pub struct Delivery {
    email: Option<Email>,
    instagram: Option<Instagram>,
}

impl Delivery {
    pub fn new(channels: impl Iterator<Item = Channel>) -> Result<Self> {
        let mut delivery = Self {
            email: None,
            instagram: None,
        };
        for channel in channels {
            match channel {
                Channel::Email if delivery.email.is_none() => {
                    delivery.email = Some(Email::from_env()?)
                }
                Channel::Instagram if delivery.instagram.is_none() => {
                    delivery.instagram = Some(Instagram::from_env()?)
                }
                _ => {}
            }
        }
        Ok(delivery)
    }

    pub fn send(&self, draft: &Draft) -> Result<()> {
        validate(draft)?;
        match draft.channel {
            Channel::Email => self
                .email
                .as_ref()
                .context("SMTP not configured")?
                .send(draft),
            Channel::Instagram => self
                .instagram
                .as_ref()
                .context("Instagram not configured")?
                .send(draft),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smtp_requires_a_secure_transport_and_consistent_settings() {
        let host = "smtp.example.org";
        assert!(smtp_relay(host, "implicit", None).is_ok());
        assert!(smtp_relay(host, "starttls", None).is_ok());
        assert!(smtp_relay(host, "starttls", Some("2525")).is_ok());
        assert!(smtp_relay(host, "plaintext", None).is_err());
        assert!(smtp_relay(host, "starttls", Some("465")).is_err());
        assert!(smtp_relay(host, "implicit", Some("587")).is_err());
        for port in ["", "0", "abc", "65536"] {
            assert!(smtp_relay(host, "implicit", Some(port)).is_err());
        }
        for bad in ["smtp://example.org", "example.org:465", "user@example.org"] {
            assert!(smtp_relay(bad, "implicit", None).is_err());
        }
    }

    #[test]
    fn credentials_are_unambiguous_and_tokens_only_use_xoauth2() {
        assert!(smtp_auth(false, false).is_err());
        assert!(smtp_auth(true, true).is_err());
        let (key, methods) = smtp_auth(false, true).unwrap();
        assert_eq!(key, "SMTP_OAUTH2_TOKEN");
        assert_eq!(methods, &[Mechanism::Xoauth2]);
        let (key, methods) = smtp_auth(true, false).unwrap();
        assert_eq!(key, "SMTP_PASSWORD");
        assert!(!methods.contains(&Mechanism::Xoauth2));
    }

    #[test]
    fn email_accepts_one_address_and_one_subject() {
        let mut draft = Draft {
            reply_id: None,
            channel: Channel::Email,
            to: "alex+test@example.org".into(),
            subject: "The café project".into(),
            body: "How did the opening go?".into(),
            last_inbound_unix: None,
        };
        validate(&draft).unwrap();
        let message = email_message(email_address("me@example.org").unwrap(), &draft).unwrap();
        assert_eq!(
            message.envelope().to(),
            &[email_address(&draft.to).unwrap()]
        );
        let wire = String::from_utf8(message.formatted()).unwrap();
        assert!(wire.contains("Content-Type: text/plain"));
        assert!(wire.contains(&draft.body));
        for bad in [
            "",
            "a@bücher.example",
            "a@b.org,c@d.org",
            "Lee <a@b.org>",
            "a@b.org\r\nBcc:x@y.org",
        ] {
            assert!(email_address(bad).is_err());
        }
        assert!(email_address("a@xn--bcher-kva.example").is_ok());
        assert!(email_address(&format!("me@{}com", "abc.".repeat(63))).is_err());
        draft.subject = "Hello\r\nCc:other@example.org".into();
        assert!(validate(&draft).is_err());
    }

    #[test]
    fn support_email_threads_and_prevents_auto_reply_loops() {
        let draft = Draft {
            channel: Channel::Email,
            to: "rae@example.org".into(),
            subject: "Re: Hours".into(),
            body: "Open weekdays".into(),
            reply_id: Some("<inbound@example.org>".into()),
            last_inbound_unix: None,
        };
        let message = email_message(email_address("team@example.org").unwrap(), &draft).unwrap();
        let wire = String::from_utf8(message.formatted()).unwrap();
        assert!(wire.contains("In-Reply-To: <inbound@example.org>"));
        assert!(wire.contains("Auto-Submitted: auto-replied"));
    }

    #[test]
    fn instagram_uses_scoped_ids_and_counts_bytes() {
        let mut draft = Draft {
            reply_id: None,
            channel: Channel::Instagram,
            to: "12345".into(),
            subject: String::new(),
            body: "é".repeat(500),
            last_inbound_unix: Some(1),
        };
        validate(&draft).unwrap();
        draft.body.push('!');
        assert!(validate(&draft).is_err());
        draft.body.pop();
        draft.to = "@alex".into();
        assert!(validate(&draft).is_err());
    }
}
