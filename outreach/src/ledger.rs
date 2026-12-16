//! Persistent pacing, opt-outs and duplicate protection shared by local processes.

use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::{Channel, Draft, Limits};

const DAY_MS: i64 = 86_400_000;

pub struct Ledger(Connection);

#[derive(Debug, PartialEq)]
pub enum Slot {
    Skip(String),
    Wait(Duration),
    DailyLimit,
    Reserved(i64),
}

// The database doesn't need plaintext addresses, message content or credentials.
fn recipient(channel: Channel, to: &str) -> [u8; 32] {
    let prefix = match channel {
        Channel::Email => "email:",
        Channel::Instagram => "instagram:",
    };
    Sha256::digest(format!("{prefix}{}", to.to_lowercase())).into()
}

impl Ledger {
    pub fn local() -> Result<Self> {
        let home = env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .context("HOME is required")?;
        let base = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        let dir = PathBuf::from(home).join(base).join("outreach");
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.recursive(true).create(&dir)?;
        Self::open(&dir.join("ledger.sqlite3"))
    }

    fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS suppressed (recipient BLOB PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS attempts (
                id INTEGER PRIMARY KEY,
                recipient BLOB NOT NULL,
                inbound INTEGER NOT NULL,
                started_ms INTEGER NOT NULL,
                status TEXT NOT NULL CHECK (status IN ('pending', 'sent', 'released'))
            );
            CREATE INDEX IF NOT EXISTS by_recipient ON attempts(recipient, inbound);
            CREATE INDEX IF NOT EXISTS by_time ON attempts(started_ms);
        ",
        )?;
        Ok(Self(db))
    }

    pub fn suppress(&self, channel: Channel, to: &str) -> Result<()> {
        self.0.execute(
            "INSERT OR IGNORE INTO suppressed VALUES (?)",
            [recipient(channel, to)],
        )?;
        Ok(())
    }

    pub fn skip_reason(&self, draft: &Draft) -> Result<Option<String>> {
        Self::check_skip(&self.0, draft)
    }

    fn check_skip(db: &Connection, draft: &Draft) -> Result<Option<String>> {
        let key = recipient(draft.channel, &draft.to);
        if db.query_row(
            "SELECT EXISTS(SELECT 1 FROM suppressed WHERE recipient = ?)",
            [key],
            |row| row.get::<_, bool>(0),
        )? {
            return Ok(Some("opted out".into()));
        }
        // Email gets one introduction. A newer inbound DM permits a fresh reply.
        Ok(db
            .query_row(
                "SELECT status, id FROM attempts
             WHERE recipient = ? AND inbound >= ? AND status != 'released'
             ORDER BY inbound DESC LIMIT 1",
                params![key, draft.last_inbound_unix.unwrap_or(0)],
                |row| {
                    let status: String = row.get(0)?;
                    let id: i64 = row.get(1)?;
                    Ok(format!("{status} (attempt {id})"))
                },
            )
            .optional()?)
    }

    pub fn reserve(&mut self, draft: &Draft, limits: &Limits, now_ms: i64) -> Result<Slot> {
        // Serialize the check and insert, then release the lock before sleep or network I/O.
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let key = recipient(draft.channel, &draft.to);
        if let Some(reason) = Self::check_skip(&tx, draft)? {
            return Ok(Slot::Skip(reason));
        }
        let (count, last): (u32, Option<i64>) = tx.query_row(
            "SELECT count(*), max(started_ms) FROM attempts WHERE started_ms > ?",
            [now_ms - DAY_MS],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if count >= limits.daily_limit {
            return Ok(Slot::DailyLimit);
        }
        if let Some(last) = last {
            ensure!(
                last <= now_ms,
                "system clock moved backwards, check the time before sending"
            );
            let remaining = last + i64::from(limits.interval_secs) * 1000 - now_ms;
            if remaining > 0 {
                return Ok(Slot::Wait(Duration::from_millis(remaining as u64)));
            }
        }
        // A crash or an ambiguous response leaves a pending attempt, never an automatic retry.
        tx.execute(
            "INSERT INTO attempts (recipient, inbound, started_ms, status) VALUES (?, ?, ?, 'pending')",
            params![key, draft.last_inbound_unix.unwrap_or(0), now_ms],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Slot::Reserved(id))
    }

    pub fn mark_sent(&self, id: i64) -> Result<()> {
        let updated = self.0.execute(
            "UPDATE attempts SET status = 'sent' WHERE id = ? AND status = 'pending'",
            [id],
        )?;
        ensure!(updated == 1, "attempt {id} is no longer pending");
        Ok(())
    }

    pub fn release(&self, id: i64) -> Result<()> {
        // Keep the timestamp. Failed deliveries still consume rate limit capacity.
        let updated = self.0.execute(
            "UPDATE attempts SET status = 'released' WHERE id = ? AND status = 'pending'",
            [id],
        )?;
        ensure!(updated == 1, "no pending attempt {id}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::send_one;

    const LIMITS: Limits = Limits {
        interval_secs: 60,
        daily_limit: 2,
    };

    fn email(to: &str) -> Draft {
        Draft {
            channel: Channel::Email,
            to: to.into(),
            last_inbound_unix: None,
            subject: "Bike maps".into(),
            body: "Would a printable version help?".into(),
        }
    }

    #[test]
    fn limits_survive_restarts_and_count_released_attempts() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("ledger.sqlite3");
        let mut first = Ledger::open(&path)?;
        let draft = email("lee@example.org");
        assert_eq!(first.reserve(&draft, &LIMITS, 0)?, Slot::Reserved(1));
        drop(first);

        let mut next = Ledger::open(&path)?;
        assert!(next.skip_reason(&draft)?.unwrap().contains("pending"));
        next.release(1)?;
        assert_eq!(
            next.reserve(&draft, &LIMITS, 59_999)?,
            Slot::Wait(Duration::from_millis(1))
        );
        assert_eq!(next.reserve(&draft, &LIMITS, 60_000)?, Slot::Reserved(2));
        next.mark_sent(2)?;
        assert!(next.release(2).is_err());
        let other = email("rae@example.org");
        assert_eq!(next.reserve(&other, &LIMITS, DAY_MS - 1)?, Slot::DailyLimit);
        assert_eq!(next.reserve(&other, &LIMITS, DAY_MS)?, Slot::Reserved(3));
        Ok(())
    }

    #[test]
    fn uncertain_outcome_does_not_trigger_a_second_delivery() -> Result<()> {
        let mut ledger = Ledger::open(Path::new(":memory:"))?;
        let draft = email("lee@example.org");
        let failed = send_one(&mut ledger, &LIMITS, &draft, |_| anyhow::bail!("timeout"));
        assert!(failed.is_err());
        send_one(&mut ledger, &LIMITS, &draft, |_| panic!("retry"))?;
        Ok(())
    }

    #[test]
    fn opt_out_and_sent_checks_are_shared_by_local_processes() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("ledger.sqlite3");
        let mut one = Ledger::open(&path)?;
        let mut two = Ledger::open(&path)?;
        let draft = email("Lee@example.org");
        send_one(&mut one, &LIMITS, &draft, |_| Ok(()))?;
        send_one(&mut two, &LIMITS, &email("lee@example.org"), |_| {
            panic!("duplicate")
        })?;
        two.suppress(Channel::Email, "other@example.org")?;
        send_one(&mut one, &LIMITS, &email("Other@example.org"), |_| {
            panic!("opted out")
        })?;
        Ok(())
    }

    #[test]
    fn only_new_inbound_messages_allow_another_instagram_reply() -> Result<()> {
        let mut ledger = Ledger::open(Path::new(":memory:"))?;
        let mut draft = Draft {
            channel: Channel::Instagram,
            to: "1234".into(),
            subject: String::new(),
            body: "Yes".into(),
            last_inbound_unix: Some(50),
        };
        ledger.reserve(&draft, &LIMITS, 60_000)?;
        ledger.mark_sent(1)?;
        for stamp in [49, 50] {
            draft.last_inbound_unix = Some(stamp);
            assert!(ledger.skip_reason(&draft)?.is_some());
        }
        draft.last_inbound_unix = Some(51);
        assert!(ledger.skip_reason(&draft)?.is_none());
        ledger.suppress(Channel::Instagram, "1234")?;
        assert!(ledger.skip_reason(&draft)?.is_some());
        Ok(())
    }
}
