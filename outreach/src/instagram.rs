//! Instagram Login for professional accounts. Fetch metadata only, on demand.

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, macros::format_description};

use crate::{
    Channel, Draft,
    api::{self, setting},
    batch, now_ms,
};

pub struct Instagram {
    endpoint: String,
    account: String,
    token: String,
    client: ureq::Agent,
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

pub fn valid_id(value: &str) -> bool {
    digits(value) && !value.starts_with('0')
}

fn instagram_endpoint(version: &str, account: &str) -> Result<String> {
    ensure!(valid_id(account), "IG_ACCOUNT_ID must be numeric");
    ensure!(
        version
            .strip_prefix('v')
            .and_then(|v| v.split_once('.'))
            .is_some_and(|(major, minor)| digits(major) && digits(minor)),
        "IG_API_VERSION must have the form v27.0"
    );
    Ok(format!("https://graph.instagram.com/{version}/{account}"))
}

impl Instagram {
    pub fn from_env() -> Result<Self> {
        let account = setting("IG_ACCOUNT_ID", None)?;
        Ok(Self {
            endpoint: instagram_endpoint(&setting("IG_API_VERSION", None)?, &account)?,
            account,
            token: setting("IG_ACCESS_TOKEN", None)?,
            client: api::client(30),
        })
    }

    pub fn send(&self, draft: &Draft) -> Result<()> {
        #[derive(Deserialize)]
        struct Receipt {
            message_id: String,
        }
        let receipt: Receipt = api::read(
            "Instagram",
            self.client
                .post(format!("{}/messages", self.endpoint))
                .header("Authorization", format!("Bearer {}", self.token))
                .send_json(json!({
                    "recipient": {"id": draft.to},
                    "message": {"text": draft.body}
                })),
        )?;
        ensure!(!receipt.message_id.is_empty(), "empty Instagram message ID");
        Ok(())
    }

    pub fn inbox(&self) -> Result<()> {
        let page: Page<Conversation> = api::read(
            "Instagram",
            self.client
                .get(format!("{}/conversations", self.endpoint))
                .header("Authorization", format!("Bearer {}", self.token))
                .query("platform", "instagram")
                .query("limit", "10")
                .query("fields", "messages.limit(1){from,created_time}")
                .call(),
        )?;
        let contacts = recent_contacts(page, &self.account, now_ms()?)?;
        println!("{}", serde_json::to_string_pretty(&contacts)?);
        Ok(())
    }
}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
}

#[derive(Deserialize)]
struct Conversation {
    messages: Page<Message>,
}

#[derive(Deserialize)]
struct Message {
    from: Sender,
    created_time: String,
}

#[derive(Deserialize)]
struct Sender {
    id: String,
    #[serde(default)]
    username: String,
}

fn timestamp(value: &str) -> Result<u64> {
    if let Ok(unix) = value.parse() {
        return Ok(unix);
    }
    // Graph commonly returns an offset without a colon, e.g. +0000.
    let format = format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second][offset_hour sign:mandatory][offset_minute]"
    );
    let date = OffsetDateTime::parse(value, format).context("invalid Instagram timestamp")?;
    Ok(date.unix_timestamp().try_into()?)
}

fn recent_contacts(page: Page<Conversation>, account: &str, now: i64) -> Result<Vec<Value>> {
    let mut contacts = Vec::new();
    for thread in page.data {
        let Some(message) = thread.messages.data.first() else {
            continue;
        };
        if message.from.id == account || !valid_id(&message.from.id) {
            continue;
        }
        let last = timestamp(&message.created_time)?;
        if batch::check_window(Channel::Instagram, Some(last), now).is_ok() {
            contacts.push(json!({
                "channel": "instagram", "to": message.from.id, "name": message.from.username,
                "last_inbound_unix": last, "detail": "", "ask": ""
            }));
        }
    }
    Ok(contacts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_excludes_expired_and_outgoing_messages() {
        let page = serde_json::from_value(json!({"data":[
            {"messages":{"data":[{"from":{"id":"123"},"created_time":"90000"}]}},
            {"messages":{"data":[{"from":{"id":"321"},"created_time":"1"}]}},
            {"messages":{"data":[{"from":{"id":"456","username":"rae"},"created_time":"1970-01-02T01:00:00+0000"}]}}
        ]})).unwrap();
        let rows = recent_contacts(page, "123", 91_000_000).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["to"], "456");
        assert_eq!(rows[0]["last_inbound_unix"], 90_000);
    }

    #[test]
    fn checks_endpoint_components() {
        assert!(instagram_endpoint("v23.0", "12").is_ok());
        assert!(instagram_endpoint("v23.0/other", "12").is_err());
        assert!(instagram_endpoint("v23.0", "../12").is_err());
    }

    #[test]
    fn instagram_sends_text_and_requires_a_receipt() {
        use ureq::{
            Body, SendBody,
            http::{Request, Response},
            middleware::MiddlewareNext,
        };

        // Intercept before any DNS lookup or network I/O.
        fn intercept(
            req: Request<SendBody>,
            _: MiddlewareNext,
        ) -> Result<Response<Body>, ureq::Error> {
            assert_eq!(req.method(), "POST");
            assert_eq!(req.uri(), "https://graph.instagram.com/v23.0/123/messages");
            assert_eq!(req.headers()["Authorization"], "Bearer test");
            let payload: serde_json::Value =
                serde_json::from_reader(req.into_body().into_reader()).unwrap();
            assert_eq!(payload["recipient"]["id"], "456");
            let body = match payload["message"]["text"].as_str().unwrap() {
                "Hello" => r#"{"message_id":"mid.1"}"#,
                "Missing receipt" => r#"{}"#,
                _ => panic!("unexpected message text"),
            };
            Ok(Response::new(Body::builder().data(body)))
        }
        let instagram = Instagram {
            endpoint: instagram_endpoint("v23.0", "123").unwrap(),
            account: "123".into(),
            token: "test".into(),
            client: ureq::Agent::config_builder()
                .middleware(intercept)
                .build()
                .into(),
        };
        let mut draft = Draft {
            channel: Channel::Instagram,
            to: "456".into(),
            subject: String::new(),
            body: "Hello".into(),
            last_inbound_unix: Some(1),
        };
        instagram.send(&draft).unwrap();
        draft.body = "Missing receipt".into();
        assert!(instagram.send(&draft).is_err());
    }
}
