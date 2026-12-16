mod api;
mod batch;
mod delivery;
mod instagram;
mod ledger;
mod writer;

use std::{path::PathBuf, thread, time::SystemTime};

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
        #[command(flatten)]
        limits: Limits,
    },
    /// Read recent incoming Instagram conversations as contact stubs (JSON).
    Inbox,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    last_inbound_unix: Option<u64>,
}

fn now_ms() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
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
            limits,
        } => {
            let drafts = batch::load_drafts(&drafts)?;
            run_batch(&mut Ledger::local()?, &drafts, &limits, confirm)
        }
        Command::Inbox => instagram::Instagram::from_env()?.inbox(),
        Command::Suppress { channel, to } => {
            delivery::validate_recipient(channel, &to)?;
            Ledger::local()?.suppress(channel, &to)?;
            println!("Opt-out saved.");
            Ok(())
        }
        Command::Release {
            attempt,
            verified_unsent,
        } => {
            ensure!(verified_unsent, "verify non-delivery first");
            Ledger::local()?.release(attempt)?;
            println!("Released attempt {attempt}. No messages sent.");
            Ok(())
        }
    }
}

fn run_batch(ledger: &mut Ledger, drafts: &[Draft], limits: &Limits, confirm: bool) -> Result<()> {
    let mut queue = Vec::new();
    if !confirm {
        println!("Preview only. No messages sent.");
    }
    for (index, draft) in drafts.iter().enumerate() {
        let row = index + 1;
        let skip = ledger.skip_reason(draft)?;
        if !confirm {
            let status = skip.as_deref().unwrap_or("ready");
            println!(
                "\n[{row} · {status}] {}  {}\n{}",
                draft.to, draft.subject, draft.body
            );
        } else if let Some(reason) = skip {
            println!("Skipped draft {row}: {reason}");
        } else {
            queue.push((row, draft));
        }
    }
    if queue.is_empty() {
        return Ok(());
    }

    // Preflight the channels still needed. Reservations recheck opt-outs after any wait.
    let delivery = Delivery::new(queue.iter().map(|(_, draft)| draft.channel))?;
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
        let now = now_ms()?;
        // Sleep can outlast a reply window. Check it again on every wake.
        batch::check_window(draft.channel, draft.last_inbound_unix, now)?;
        match ledger.reserve(draft, limits, now)? {
            Slot::Skip(reason) => {
                println!("Skipped: {reason}");
                return Ok(());
            }
            Slot::Wait(delay) => {
                println!("Waiting {:.1}s for the next slot.", delay.as_secs_f64());
                thread::sleep(delay);
            }
            Slot::DailyLimit => bail!("24-hour limit reached. Run the same file again later."),
            Slot::Reserved(id) => {
                deliver(draft).with_context(|| {
                    format!("attempt {id} pending. Check the provider before considering a retry")
                })?;
                ledger.mark_sent(id).with_context(|| {
                    format!("provider accepted attempt {id} but recording it failed. Do not retry")
                })?;
                println!("Accepted (attempt {id}).");
                return Ok(());
            }
        }
    }
}
