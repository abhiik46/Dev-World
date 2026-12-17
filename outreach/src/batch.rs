//! The JSON file is the review boundary. Treat edits as new, untrusted input.

use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};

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

// Reject terminal escapes, cursor rewrites and hidden direction overrides in reviewed copy.
pub fn safe_text(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\t' => {}
            '\r' if chars.peek() == Some(&'\n') => {}
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => return false,
            _ if c.is_control() => return false,
            _ => {}
        }
    }
    true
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
            safe_text(&draft.body) && safe_text(&draft.to) && safe_text(&draft.subject),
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
        ensure!(
            [
                &contact.name,
                &contact.to,
                &contact.subject,
                &contact.detail,
                &contact.ask,
                &contact.sender
            ]
            .iter()
            .all(|s| safe_text(s))
                && !contact.name.contains(char::is_control),
            "contact {} contains unsafe control characters",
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
    save(out, &drafts)?;
    writeln!(
        io::stdout(),
        "Wrote {} draft(s) to {}. Review before sending.",
        drafts.len(),
        out.display()
    )?;
    Ok(())
}

// Publish a complete file in one step. A concurrent editor or another run wins
// if it already created the destination. No partially written batch is visible.
pub fn save(path: &Path, rows: &[impl Serialize]) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(rows)?;
    ensure!(
        bytes.len() <= MAX_BYTES,
        "output exceeds 1 MiB. Split the batch"
    );
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("create private file in {}", dir.display()))?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path)
        .with_context(|| format!("save new file {}", path.display()))?;
    Ok(())
}
