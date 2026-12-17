mod api;
mod batch;
mod delivery;
mod instagram;
mod ledger;
mod mailbox;
mod reply;
mod response;
mod writer;

use std::{
    io::{self, Write},
    path::PathBuf,
    thread,
    time::{Duration, SystemTime},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};

use delivery::Delivery;
use ledger::{Ledger, Slot};
use writer::Writer;

#[derive(Parser)]
#[command(version, about = "Draft and send personal outreach from your computer")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Turn a JSON contact list into editable drafts. Never sends messages.
    Draft {
        contacts: PathBuf,
        #[arg(long, default_value = "drafts.json")]
        out: PathBuf,
        /// OpenAI and Claude use paid network APIs. Template works offline.
        #[arg(long, value_enum, default_value = "template")]
        writer: Writer,
    },
    /// Preview a draft file offline. Add --confirm to deliver it.
    Send {
        drafts: PathBuf,
        #[arg(long)]
        confirm: bool,
        /// Start at an RFC 3339 time with offset. Keep the process running.
        #[arg(long, value_parser = parse_start)]
        at: Option<i64>,
        #[command(flatten)]
        limits: Limits,
    },
    /// Read recent incoming Instagram conversations as contact stubs (JSON).
    Inbox {
        /// Save a new private file instead of writing to stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Preview or run contextual support replies for mail or Instagram.
    Reply(reply::Options),
    /// Read one plain text message from stdin and return a JSON decision to another app.
    Answer(reply::Brain),
    /// Check SMTP login and TLS without sending mail.
    CheckSmtp,
    /// Show recent attempts, pending deliveries and opt-outs.
    Status,
    /// Close a pending attempt after the provider confirms acceptance.
    ConfirmSent { attempt: i64 },
    /// Record an opt-out for an email address or Instagram-scoped ID.
    Suppress { channel: Channel, to: String },
    /// Allow another attempt only after verifying that a pending message was not sent.
    Release {
        attempt: i64,
        #[arg(long, required = true)]
        verified_unsent: bool,
    },
}

#[derive(Args)]
struct Limits {
    /// Minimum time between delivery attempts across all channels.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=86400))]
    interval_secs: u32,
    /// Maximum attempts in a rolling 24 hours.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..))]
    daily_limit: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Channel {
    Email,
    Instagram,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Contact {
    channel: Channel,
    to: String,
    name: String,
    detail: String,
    ask: String,
    #[serde(default)]
    sender: String,
    #[serde(default)]
    subject: String,
    last_inbound_unix: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    channel: Channel,
    to: String,
    #[serde(default)]
    subject: String,
    body: String,
    // Only a trusted mail adapter can open a new support thread.
    #[serde(skip)]
    reply_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_inbound_unix: Option<u64>,
}

fn now_ms() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

fn parse_start(value: &str) -> Result<i64> {
    let date = OffsetDateTime::parse(value, &Rfc3339)
        .context("include the time zone, e.g. 2030-07-01T09:00:00+05:30")?;
    // Round up to avoid starting early when the input has fractional seconds.
    Ok(((date.unix_timestamp_nanos() + 999_999) / 1_000_000).try_into()?)
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Draft {
            contacts,
            out,
            writer,
        } => batch::compose(&contacts, &out, writer),
        Command::Send {
            drafts,
            confirm,
            at,
            limits,
        } => {
            let drafts = batch::load_drafts(&drafts)?;
            run_batch(&mut Ledger::local()?, &drafts, &limits, confirm, at)
        }
        Command::Inbox { out } => {
            let contacts = instagram::Instagram::from_env()?.inbox()?;
            match out {
                Some(path) => batch::save(&path, &contacts),
                None => Ok(writeln!(
                    io::stdout(),
                    "{}",
                    serde_json::to_string_pretty(&contacts)?
                )?),
            }
        }
        Command::Reply(options) => reply::run(options),
        Command::Answer(brain) => reply::answer(brain),
        Command::CheckSmtp => {
            delivery::check_smtp()?;
            Ok(writeln!(
                io::stdout(),
                "SMTP login and TLS verified. No email sent."
            )?)
        }
        Command::Status => Ok(writeln!(io::stdout(), "{}", Ledger::local()?.status()?)?),
        Command::ConfirmSent { attempt } => {
            Ledger::local()?.confirm_sent(attempt)?;
            Ok(writeln!(
                io::stdout(),
                "Recorded attempt {attempt} as accepted."
            )?)
        }
        Command::Suppress { channel, to } => {
            delivery::validate_recipient(channel, &to)?;
            Ledger::local()?.suppress(channel, &to)?;
            writeln!(io::stdout(), "Opt-out saved.")?;
            Ok(())
        }
        Command::Release {
            attempt,
            verified_unsent,
        } => {
            ensure!(verified_unsent, "verify non-delivery first");
            Ledger::local()?.release(attempt)?;
            writeln!(
                io::stdout(),
                "Released attempt {attempt}. No messages sent."
            )?;
            Ok(())
        }
    }
}

fn run_batch(
    ledger: &mut Ledger,
    drafts: &[Draft],
    limits: &Limits,
    confirm: bool,
    at: Option<i64>,
) -> Result<()> {
    let mut queue = Vec::new();
    if let Some(start) = at {
        ensure!(start > now_ms()?, "--at must be in the future");
    }
    if !confirm {
        writeln!(io::stdout(), "Preview only. No messages sent.")?;
    }
    let mut earliest = at.unwrap_or(now_ms()?);
    for (index, draft) in drafts.iter().enumerate() {
        let row = index + 1;
        let skip = ledger.skip_reason(draft)?;
        // Check the whole queue before sending even the first message.
        // Actual delivery may be later, so the ledger also rechecks on reservation.
        if skip.is_none() {
            batch::check_window(draft.channel, draft.last_inbound_unix, earliest)
                .with_context(|| format!("draft {row} at earliest delivery time"))?;
            earliest += i64::from(limits.interval_secs) * 1000;
        }
        if !confirm {
            let status = skip.as_deref().unwrap_or("ready");
            writeln!(
                io::stdout(),
                "\n[{row} · {status}] {}  {}\n{}",
                draft.to,
                draft.subject,
                draft.body
            )?;
        } else if let Some(reason) = skip {
            writeln!(io::stdout(), "Skipped draft {row}: {reason}")?;
        } else {
            queue.push((row, draft));
        }
    }
    if queue.is_empty() {
        return Ok(());
    }

    // Preflight the channels still needed. Reservations recheck opt-outs after any wait.
    let delivery = Delivery::new(queue.iter().map(|(_, draft)| draft.channel))?;
    if let Some(start) = at {
        writeln!(
            io::stdout(),
            "Scheduled. Keep this process running. Ctrl-C cancels."
        )?;
        // One sleeping foreground process. Check the wall clock again after waking.
        loop {
            let remaining = start - now_ms()?;
            if remaining <= 0 {
                break;
            }
            thread::sleep(Duration::from_millis(remaining as u64));
        }
    }
    for (row, draft) in queue {
        send_one(ledger, limits, draft, |d| delivery.send(d))
            .with_context(|| format!("draft {row}"))?;
    }
    Ok(())
}

fn send_one(
    ledger: &mut Ledger,
    limits: &Limits,
    draft: &Draft,
    deliver: impl FnOnce(&Draft) -> Result<()>,
) -> Result<()> {
    loop {
        match ledger.reserve(draft, limits)? {
            Slot::Skip(reason) => {
                writeln!(io::stdout(), "Skipped: {reason}")?;
                return Ok(());
            }
            Slot::Wait(delay) => {
                writeln!(
                    io::stdout(),
                    "Waiting {:.1}s for the next slot.",
                    delay.as_secs_f64()
                )?;
                thread::sleep(delay);
            }
            Slot::DailyLimit => bail!("24-hour limit reached. Run the same file again later."),
            Slot::Reserved(attempt) => {
                let id = attempt.id;
                deliver(draft).with_context(|| {
                    format!("attempt {id} pending. Check the provider before considering a retry")
                })?;
                ledger.mark_sent(&attempt).with_context(|| {
                    format!("provider accepted attempt {id} but recording it failed. Do not retry")
                })?;
                drop(attempt);
                writeln!(io::stdout(), "Accepted (attempt {id}).")?;
                return Ok(());
            }
        }
    }
}
