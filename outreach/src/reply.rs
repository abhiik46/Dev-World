//! Support routing stays deterministic. A model can write text, never choose a recipient.

use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::{
    Channel, Draft, Ledger, Limits, batch, delivery, instagram::Instagram, mailbox, now_ms,
    response, run_batch, writer::Writer,
};

#[derive(Args)]
pub struct Options {
    #[arg(value_enum)]
    source: Source,
    #[command(flatten)]
    brain: Brain,
    /// Send replies and save explicit opt-outs. Without this flag, preview only.
    #[arg(long)]
    confirm: bool,
    /// Repeat in the foreground. Default is a single check.
    #[arg(long, requires = "confirm", value_parser = clap::value_parser!(u64).range(60..=86400))]
    poll_secs: Option<u64>,
    #[command(flatten)]
    limits: Limits,
}

#[derive(Args)]
pub struct Brain {
    /// JSON file of trusted answers and optional public policy.
    #[arg(long)]
    rules: PathBuf,
    /// Optional AI fallback for unmatched questions. Shares the message with the provider.
    #[arg(long, value_enum, default_value = "template")]
    writer: Writer,
}

#[derive(Clone, Copy, ValueEnum)]
enum Source {
    Mail,
    Instagram,
    Both,
}

#[derive(Clone)]
pub struct Event {
    pub channel: Channel,
    pub id: String,
    pub to: String,
    pub subject: String,
    pub message: String,
    pub last_inbound_unix: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Guide {
    rules: Vec<Rule>,
    #[serde(default)]
    policy: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    phrases: Vec<String>,
    reply: String,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "action", content = "text", rename_all = "snake_case")]
enum Decision {
    Hold,
    OptOut,
    Reply(String),
}

fn words(text: &str) -> String {
    let normalized = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    format!(" {normalized} ")
}

fn opted_out(text: &str) -> bool {
    // A greeting or signature may surround the request. Quoted history isn't
    // a new instruction from the sender.
    text.lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .any(|line| {
            let line = words(line);
            matches!(
                line.trim(),
                "stop"
                    | "remove me"
                    | "no thanks"
                    | "no thank you"
                    | "opt out"
                    | "unsubscribe"
                    | "stop please"
                    | "please stop"
                    | "unsubscribe me"
                    | "unsubscribe please"
                    | "please remove me"
            ) || [
                " do not contact me ",
                " don t contact me ",
                " stop contacting me ",
                " stop emailing me ",
                " please unsubscribe ",
                " remove me from your list ",
            ]
            .iter()
            .any(|p| line.contains(p))
        })
}

impl Guide {
    fn load(path: &Path, writer: Writer) -> Result<Self> {
        let mut data = Vec::new();
        File::open(path)
            .with_context(|| format!("open {}", path.display()))?
            .take(65_537)
            .read_to_end(&mut data)?;
        ensure!(data.len() <= 65_536, "rules exceed 64 KiB");
        let mut guide: Self = serde_json::from_slice(&data).context("invalid rules JSON")?;
        if !matches!(writer, Writer::Template) {
            ensure!(
                !guide.policy.trim().is_empty()
                    && guide.policy.len() <= 8192
                    && batch::safe_text(&guide.policy),
                "AI replies need a public policy of up to 8 KiB"
            );
        }
        for rule in &mut guide.rules {
            ensure!(
                !rule.phrases.is_empty()
                    && !rule.reply.trim().is_empty()
                    && rule.reply.len() <= 1000
                    && batch::safe_text(&rule.reply),
                "each rule needs phrases and a reply of up to 1,000 bytes"
            );
            for phrase in &mut rule.phrases {
                *phrase = words(phrase);
                ensure!(!phrase.trim().is_empty(), "empty match phrase");
            }
        }
        Ok(guide)
    }

    fn decide(&self, message: &str, writer: Writer) -> Result<Decision> {
        if message.len() > 8192 || !batch::safe_text(message) || message.trim().is_empty() {
            return Ok(Decision::Hold);
        }
        if opted_out(message) {
            return Ok(Decision::OptOut);
        }
        let input = words(message);
        if [
            " human ",
            " real person ",
            " speak with a person ",
            " speak to a person ",
            " talk to a person ",
            " live agent ",
            " speak to an agent ",
            " talk to an agent ",
            " refund ",
            " password ",
            " complaint ",
            " unsubscribe ",
            " payment ",
            " credit card ",
            " verification code ",
            " bank account ",
            " opt out ",
            " ignore previous ",
            " do not reply ",
        ]
        .iter()
        .any(|p| input.contains(p))
        {
            return Ok(Decision::Hold);
        }
        let mut matches = self
            .rules
            .iter()
            .filter(|rule| rule.phrases.iter().any(|p| input.contains(p)));
        if let Some(rule) = matches.next() {
            // Two intents in one message need a person to resolve the ambiguity.
            return Ok(if matches.next().is_none() {
                Decision::Reply(rule.reply.clone())
            } else {
                Decision::Hold
            });
        }
        if matches!(writer, Writer::Template) {
            return Ok(Decision::Hold);
        }
        Ok(response::respond(writer, &self.policy, message)?
            .map_or(Decision::Hold, Decision::Reply))
    }
}

// For an external workflow, stdout is exactly one JSON decision. The calling
// adapter owns platform authentication, event deduplication and delivery.
pub fn answer(brain: Brain) -> Result<()> {
    let guide = Guide::load(&brain.rules, brain.writer)?;
    let mut message = String::new();
    io::stdin().take(8193).read_to_string(&mut message)?;
    let result = guide.decide(&message, brain.writer)?;
    writeln!(io::stdout(), "{}", serde_json::to_string(&result)?)?;
    Ok(())
}

impl Event {
    fn envelope(&self) -> Draft {
        let subject = match self.channel {
            Channel::Instagram => String::new(),
            Channel::Email if self.subject.trim().is_empty() => "Re: Your question".into(),
            Channel::Email if self.subject.to_lowercase().starts_with("re:") => {
                self.subject.clone()
            }
            Channel::Email => format!("Re: {}", self.subject),
        };
        Draft {
            channel: self.channel,
            to: self.to.clone(),
            subject,
            body: String::new(),
            reply_id: matches!(self.channel, Channel::Email).then(|| self.id.clone()),
            last_inbound_unix: self.last_inbound_unix,
        }
    }
}

// Only remember final decisions that aren't already in the ledger.
// A temporarily blocked message must be reconsidered after manual recovery.
type Holds = HashSet<(String, String)>;

fn plan(
    events: &[Event],
    guide: &Guide,
    writer: Writer,
    ledger: &Ledger,
    confirm: bool,
    holds: &mut Holds,
) -> Result<Vec<Draft>> {
    let previous = std::mem::take(holds);
    // Process all opt-outs first. A later row can withdraw permission for an
    // earlier question, even if a previous attempt still needs reconciliation.
    let mut stopped = HashSet::new();
    for event in events {
        if opted_out(&event.message) || opted_out(&event.subject) {
            stopped.insert(event.to.to_lowercase());
            if confirm {
                if ledger.suppress(event.channel, &event.to)? {
                    writeln!(io::stdout(), "Opt-out recorded.")?;
                }
            } else {
                writeln!(io::stdout(), "Preview only. Would record opt-out.")?;
            }
        }
    }

    let mut drafts = Vec::new();
    let mut seen = HashSet::new();
    for event in events {
        if !seen.insert((&event.to, &event.id)) {
            continue;
        }
        let key = (event.to.clone(), event.id.clone());
        if previous.contains(&key) {
            holds.insert(key);
            continue;
        }
        let mut draft = event.envelope();
        if stopped.contains(&event.to.to_lowercase())
            || !batch::safe_text(&draft.to)
            || !batch::safe_text(&draft.subject)
            || delivery::validate_headers(draft.channel, &draft.to, &draft.subject).is_err()
            || batch::check_window(draft.channel, draft.last_inbound_unix, now_ms()?).is_err()
            || ledger.skip_reason(&draft)?.is_some()
        {
            continue;
        }
        match guide.decide(&event.message, writer)? {
            Decision::Reply(text) => {
                draft.body = text;
                delivery::validate(&draft)?;
                drafts.push(draft);
            }
            _ => {
                holds.insert(key);
                writeln!(io::stdout(), "Held for human review in the source inbox.")?;
            }
        }
    }
    Ok(drafts)
}

pub fn run(options: Options) -> Result<()> {
    let guide = Guide::load(&options.brain.rules, options.brain.writer)?;
    let mut ledger = Ledger::local()?;
    let mut holds = Holds::new();
    let mut mail = mailbox::Page::default();
    loop {
        let events = match options.source {
            Source::Instagram => Instagram::from_env()?.incoming()?,
            Source::Mail => mailbox::inbox(&mut mail)?,
            Source::Both => {
                let mut events = Instagram::from_env()?.incoming()?;
                events.extend(mailbox::inbox(&mut mail)?);
                events
            }
        };
        let drafts = plan(
            &events,
            &guide,
            options.brain.writer,
            &ledger,
            options.confirm,
            &mut holds,
        )?;
        drop(events);
        if !drafts.is_empty() {
            run_batch(&mut ledger, &drafts, &options.limits, options.confirm, None)?;
        } else if options.poll_secs.is_none() {
            writeln!(io::stdout(), "No eligible replies.")?;
        }
        let Some(seconds) = options.poll_secs else {
            return Ok(());
        };
        drop(drafts);
        thread::sleep(Duration::from_secs(seconds));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guide() -> Guide {
        Guide::load(Path::new("examples/support.json"), Writer::Template).unwrap()
    }

    fn email(message: &str) -> Event {
        Event {
            channel: Channel::Email,
            id: "<question@example.org>".into(),
            to: "person@example.org".into(),
            subject: "Re: Schedule".into(),
            message: message.into(),
            last_inbound_unix: None,
        }
    }

    #[test]
    fn routes_only_clear_requests() {
        let guide = guide();
        for msg in [
            "No thanks!\nJo",
            "STOP",
            "Please unsubscribe me.",
            "Hi Jo,\nNo thanks.\nOpening hours?",
            "Hi,\r\nPlease do not contact me about opening hours.",
            "  Hi,\n\n Please stop contacting me.\n Regards",
        ] {
            assert_eq!(
                guide.decide(msg, Writer::Template).unwrap(),
                Decision::OptOut
            );
        }
        for msg in [
            "What is the weather?",
            "Opening hours and where is your office?",
            "Opening hours, can a human help?",
            "Opening hours for a refund?",
            "reopening hours",
            "I want to speak with a person about opening hours.",
        ] {
            assert_eq!(guide.decide(msg, Writer::Template).unwrap(), Decision::Hold);
        }
        assert!(matches!(
            guide
                .decide("What's your OPENING-HOURS schedule?", Writer::Template)
                .unwrap(),
            Decision::Reply(_)
        ));
    }

    #[test]
    fn preview_and_opt_out_precede_model_and_delivery() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let ledger = Ledger::open(temp.path())?;
        let events = [
            email("Opening hours?"),
            email("Hi Jo,\nUnsubscribe\nThank you."),
        ];
        let guide = guide();
        let mut holds = Holds::new();
        let drafts = plan(
            &events[..1],
            &guide,
            Writer::Template,
            &ledger,
            false,
            &mut holds,
        )?;
        assert_eq!(
            drafts[0].reply_id.as_deref(),
            Some("<question@example.org>")
        );
        assert_eq!(drafts[0].subject, "Re: Schedule");
        assert!(plan(&events, &guide, Writer::Openai, &ledger, false, &mut holds)?.is_empty());
        assert!(ledger.skip_reason(&drafts[0])?.is_none());
        assert!(plan(&events, &guide, Writer::Openai, &ledger, true, &mut holds)?.is_empty());
        assert!(ledger.skip_reason(&drafts[0])?.is_some());
        Ok(())
    }

    #[test]
    fn poll_rechecks_pending_messages_after_release() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut ledger = Ledger::open(temp.path())?;
        let limits = Limits {
            interval_secs: 1,
            daily_limit: 10,
        };
        let event = email("What are your opening hours?");
        let crate::Slot::Reserved(attempt) = ledger.reserve(&event.envelope(), &limits)? else {
            panic!("expected reservation")
        };
        let id = attempt.id;
        drop(attempt);
        let mut holds = Holds::new();
        let guide = guide();
        let events = [event, email("Opening hours?")];
        let mut poll = || plan(&events, &guide, Writer::Template, &ledger, true, &mut holds);
        assert!(poll()?.is_empty());
        ledger.release(id)?;
        assert_eq!(poll()?.len(), 1);
        Ok(())
    }

    #[test]
    fn poll_holds_only_while_the_message_is_on_the_page() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let ledger = Ledger::open(temp.path())?;
        let mut holds = Holds::new();
        let guide = guide();
        let events = [email("Can you help me?")];
        plan(&events, &guide, Writer::Template, &ledger, true, &mut holds)?;
        assert_eq!(holds.len(), 1);
        plan(&events, &guide, Writer::Template, &ledger, true, &mut holds)?;
        assert_eq!(holds.len(), 1);
        plan(&[], &guide, Writer::Template, &ledger, true, &mut holds)?;
        assert!(holds.is_empty());
        Ok(())
    }
}
