//! Blocking transports for a single, paced sender. Only live runs load credentials.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use lettre::{
    Address, Message, SmtpTransport, Transport, message::header::ContentType,
    transport::smtp::authentication::Credentials,
};

use crate::{Channel, Draft, api::setting, instagram::Instagram};

const TIMEOUT: Duration = Duration::from_secs(30);

fn email_address(value: &str) -> Result<Address> {
    // Accept one bare mailbox. Display names, address lists and extra headers
    // must never change the envelope or the recipient used for suppression.
    ensure!(
        !value.contains([',', ';', '<', '>'])
            && !value.contains(char::is_whitespace)
            && !value.contains(char::is_control),
        "expected one bare email address"
    );
    value.parse().context("invalid email address")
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

fn email_message(sender: Address, draft: &Draft) -> Result<Message> {
    Ok(Message::builder()
        .from(sender.into())
        .to(email_address(&draft.to)?.into())
        .subject(&draft.subject)
        .header(ContentType::TEXT_PLAIN)
        .body(draft.body.clone())?)
}

impl Email {
    fn from_env() -> Result<Self> {
        let sender = email_address(&setting("SMTP_FROM", None)?).context("invalid SMTP_FROM")?;
        let host = setting("SMTP_HOST", Some("smtp.gmail.com"))?;
        let port = setting("SMTP_PORT", Some("465"))?
            .parse::<u16>()
            .context("invalid SMTP_PORT")?;
        ensure!(port != 0, "invalid SMTP_PORT");
        let username = setting("SMTP_USERNAME", Some(sender.as_ref()))?;
        let password = setting("SMTP_PASSWORD", None)?;
        // relay() requires TLS from the first byte, even on a custom port.
        let transport = SmtpTransport::relay(&host)?
            .port(port)
            .timeout(Some(TIMEOUT))
            .credentials(Credentials::new(username, password))
            .build();
        Ok(Self { sender, transport })
    }

    fn send(&self, draft: &Draft) -> Result<()> {
        let message = email_message(self.sender.clone(), draft)?;
        // Provider error messages can echo sensitive data. Only expose status codes.
        self.transport
            .send(&message)
            .map_err(|error| match error.status() {
                Some(status) => anyhow!("SMTP rejected the message ({status})"),
                None => anyhow!("SMTP transfer failed, check connectivity and TLS settings"),
            })?;
        Ok(())
    }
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
    fn email_accepts_one_address_and_one_subject() {
        let mut draft = Draft {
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
            "a@b.org,c@d.org",
            "Lee <a@b.org>",
            "a@b.org\r\nBcc:x@y.org",
        ] {
            assert!(email_address(bad).is_err());
        }
        draft.subject = "Hello\r\nCc:other@example.org".into();
        assert!(validate(&draft).is_err());
    }

    #[test]
    fn instagram_uses_scoped_ids_and_counts_bytes() {
        let mut draft = Draft {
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
