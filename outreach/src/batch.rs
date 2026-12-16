//! The JSON file is the review boundary. Treat edits as new, untrusted input.

use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::de::DeserializeOwned;

use crate::{
    Channel, Contact, Draft, delivery, now_ms,
    writer::{self, Writer},
};

const MAX_BYTES: usize = 1024 * 1024;

fn read<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    let mut bytes = Vec::new();
    File::open(path)
        .with_context(|| format!("open {}", path.display()))?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_BYTES,
        "file exceeds 1 MiB. Split the batch"
    );
    let rows: Vec<T> = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    ensure!((1..=100).contains(&rows.len()), "expected 1 to 100 entries");
    Ok(rows)
}

pub fn check_window(channel: Channel, inbound: Option<u64>, now_ms: i64) -> Result<()> {
    match channel {
        Channel::Email => ensure!(inbound.is_none(), "last_inbound_unix is only for Instagram"),
        Channel::Instagram => {
            let last = inbound.context("Instagram replies require last_inbound_unix in seconds")?;
            let age = (now_ms as u64 / 1000)
                .checked_sub(last)
                .context("last_inbound_unix is in the future")?;
            ensure!(age < 86400, "Instagram's 24-hour reply window has expired");
        }
    }
    Ok(())
}

fn validate_drafts(drafts: &[Draft]) -> Result<()> {
    let now = now_ms()?;
    let mut seen = HashSet::new();
    for (index, draft) in drafts.iter().enumerate() {
        ensure!(
            seen.insert(draft.to.to_lowercase()),
            "duplicate recipient at row {}",
            index + 1
        );
        delivery::validate(draft)
            .and_then(|()| check_window(draft.channel, draft.last_inbound_unix, now))
            .with_context(|| format!("draft {}", index + 1))?;
        ensure!(
            !draft
                .body
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
            "draft {} contains control characters",
            index + 1
        );
    }
    Ok(())
}

pub fn load_drafts(path: &Path) -> Result<Vec<Draft>> {
    let drafts = read(path)?;
    validate_drafts(&drafts)?;
    Ok(drafts)
}

pub fn compose(path: &Path, out: &Path, writer: Writer) -> Result<()> {
    ensure!(
        !out.try_exists()?,
        "{} already exists. Choose another --out",
        out.display()
    );
    let contacts: Vec<Contact> = read(path)?;
    let now = now_ms()?;
    let mut seen = HashSet::new();
    for (index, contact) in contacts.iter().enumerate() {
        ensure!(
            seen.insert(contact.to.to_lowercase()),
            "duplicate recipient at row {}",
            index + 1
        );
        delivery::validate_headers(contact.channel, &contact.to, &contact.subject)
            .and_then(|()| check_window(contact.channel, contact.last_inbound_unix, now))
            .with_context(|| format!("contact {}", index + 1))?;
        ensure!(
            [&contact.name, &contact.detail, &contact.ask]
                .iter()
                .all(|s| !s.trim().is_empty()),
            "contact {} needs a name, detail and ask",
            index + 1
        );
        if matches!(contact.channel, Channel::Email) {
            ensure!(
                !contact.sender.trim().is_empty(),
                "contact {} needs a sender",
                index + 1
            );
        }
    }
    let drafts = writer::compose(writer, contacts)?;
    validate_drafts(&drafts)?;
    let bytes = serde_json::to_vec_pretty(&drafts)?;
    ensure!(
        bytes.len() <= MAX_BYTES,
        "drafts exceed 1 MiB. Split the batch"
    );
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .write(true)
        .create_new(true)
        .open(out)
        .with_context(|| format!("create {}", out.display()))?
        .write_all(&bytes)?;
    println!(
        "Wrote {} draft(s) to {}. Review before sending.",
        drafts.len(),
        out.display()
    );
    Ok(())
}
