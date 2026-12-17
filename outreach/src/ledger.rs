//! Persistent pacing, opt-outs and duplicate protection shared by local processes.

use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::{Channel, Draft, Limits, batch, now_ms};

const DAY_MS: i64 = 86_400_000;

pub struct Ledger {
    db: Connection,
    lock_path: PathBuf,
}

// The OS drops this lock on error, process exit or crash. The pending database
// record survives, so a second sender cannot silently retry an ambiguous send.
#[derive(Debug)]
pub struct Attempt {
    pub id: i64,
    _lock: fs::File,
}

#[derive(Debug)]
pub enum Slot {
    Skip(String),
    Wait(Duration),
    DailyLimit,
    Reserved(Attempt),
}

// The database doesn't need plaintext addresses, message content or credentials.
fn recipient(channel: Channel, to: &str) -> [u8; 32] {
    let prefix = match channel {
        Channel::Email => "email:",
        Channel::Instagram => "instagram:",
    };
    Sha256::digest(format!("{prefix}{}", to.to_lowercase())).into()
}

// Event IDs are opaque and case-sensitive. Scope them to the recipient so a
// shared ID cannot link addresses or consume someone else's reply slot.
fn reply_hash(key: [u8; 32], draft: &Draft) -> Result<Option<[u8; 32]>> {
    let Some(id) = &draft.reply_id else {
        return Ok(None);
    };
    ensure!(
        matches!(draft.channel, Channel::Email) && !id.trim().is_empty(),
        "invalid email reply ID"
    );
    Ok(Some(
        Sha256::new()
            .chain_update(key)
            .chain_update(id.as_bytes())
            .finalize()
            .into(),
    ))
}

impl Ledger {
    pub fn local() -> Result<Self> {
        let home = PathBuf::from(env::var_os("HOME").context("HOME is required")?);
        ensure!(home.is_absolute(), "HOME must be an absolute path");
        let base = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        let dir = home.join(base).join("outreach");
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.recursive(true).create(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = dir.symlink_metadata()?;
            ensure!(meta.is_dir(), "expected a directory at {}", dir.display());
            ensure!(
                meta.permissions().mode() & 0o077 == 0,
                "ledger directory must be private. Set permissions to 700 on {}",
                dir.display()
            );
        }
        Self::open(&dir)
    }

    pub(crate) fn open(dir: &Path) -> Result<Self> {
        let dir = dir.canonicalize()?;
        let path = dir.join("ledger.sqlite3");
        let db = Connection::open_with_flags(
            &path,
            OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if path.metadata()?.permissions().mode() & 0o077 != 0 {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            }
        }
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS suppressed (recipient BLOB PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS attempts (
                id INTEGER PRIMARY KEY,
                recipient BLOB NOT NULL,
                inbound INTEGER NOT NULL,
                started_ms INTEGER NOT NULL,
                status TEXT NOT NULL CHECK (status IN ('pending', 'sent', 'released'))
            );
            CREATE TABLE IF NOT EXISTS email_replies (
                attempt_id INTEGER PRIMARY KEY REFERENCES attempts(id),
                event_hash BLOB NOT NULL
            );
            CREATE INDEX IF NOT EXISTS by_recipient ON attempts(recipient, inbound);
            CREATE INDEX IF NOT EXISTS by_time ON attempts(started_ms);
            CREATE INDEX IF NOT EXISTS pending ON attempts(id) WHERE status = 'pending';",
        )?;
        Ok(Self {
            db,
            lock_path: dir.join("ledger.lock"),
        })
    }

    // Serialize sending and manual recovery without holding a SQLite write
    // transaction during network I/O. Opt-outs and previews remain available.
    fn delivery_lock(&self) -> Result<fs::File> {
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock_path)?;
        file.try_lock()
            .context("could not lock the ledger. Check for an active delivery or recovery")?;
        Ok(file)
    }

    pub fn status(&self) -> Result<String> {
        // Keep the output bounded even after many unresolved deliveries.
        Ok(self.db.query_row(
            "SELECT count(*),
                    count(*) FILTER (WHERE status = 'sent'),
                    (SELECT count(*) FROM suppressed),
                    (SELECT count(*) FROM attempts WHERE status = 'pending'),
                    (SELECT group_concat(id, ', ') FROM (
                        SELECT id FROM attempts WHERE status = 'pending' ORDER BY id LIMIT 10
                    ))
             FROM attempts WHERE started_ms > ?",
            [now_ms()? - DAY_MS],
            |row| {
                let attempts: i64 = row.get(0)?;
                let accepted: i64 = row.get(1)?;
                let opt_outs: i64 = row.get(2)?;
                let pending: i64 = row.get(3)?;
                let ids: Option<String> = row.get(4)?;
                let mut summary = format!(
                    "Last 24 hours: {attempts} attempts, {accepted} accepted\nOpt-outs: {opt_outs}\nPending: {pending}"
                );
                if let Some(ids) = ids {
                    summary.push_str(&format!(" (IDs: {ids}{})", if pending > 10 { ", …" } else { "" }));
                }
                Ok(summary)
            }
        )?)
    }

    pub fn suppress(&self, channel: Channel, to: &str) -> Result<bool> {
        let inserted = self.db.execute(
            "INSERT OR IGNORE INTO suppressed VALUES (?)",
            [recipient(channel, to)],
        )?;
        Ok(inserted == 1)
    }

    pub fn skip_reason(&self, draft: &Draft) -> Result<Option<String>> {
        Self::check_skip(&self.db, draft)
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
        // Pending attempts block the entire recipient. SQLite's IS also matches
        // NULL to NULL, preserving introductions and DMs from older ledgers.
        let prior = db.query_row(
            "SELECT status, id FROM attempts
             LEFT JOIN email_replies ON attempt_id = id
             WHERE recipient = ? AND (status = 'pending' OR
                   (status = 'sent' AND inbound >= ? AND event_hash IS ?))
             ORDER BY (status = 'pending') DESC, inbound DESC LIMIT 1",
            params![
                key,
                draft.last_inbound_unix.unwrap_or(0),
                reply_hash(key, draft)?
            ],
            |row| {
                let status: String = row.get(0)?;
                let id: i64 = row.get(1)?;
                Ok(format!("{status} (attempt {id})"))
            },
        );
        Ok(prior.optional()?)
    }

    pub fn reserve(&mut self, draft: &Draft, limits: &Limits) -> Result<Slot> {
        self.reserve_with_clock(draft, limits, now_ms)
    }

    fn reserve_with_clock(
        &mut self,
        draft: &Draft,
        limits: &Limits,
        clock: impl FnOnce() -> Result<i64>,
    ) -> Result<Slot> {
        let lock = self.delivery_lock()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(reason) = Self::check_skip(&tx, draft)? {
            return Ok(Slot::Skip(reason));
        }
        // Waiting for SQLite or a previous attempt can outlast a reply window.
        let now = clock()?;
        batch::check_window(draft.channel, draft.last_inbound_unix, now)?;
        let (count, last): (u32, Option<i64>) = tx.query_row(
            "SELECT count(*), max(started_ms) FROM attempts WHERE started_ms > ?",
            [now - DAY_MS],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if let Some(last) = last {
            ensure!(
                last <= now,
                "system clock moved backwards, check the time before sending"
            );
        }
        if count >= limits.daily_limit {
            return Ok(Slot::DailyLimit);
        }
        if let Some(last) = last {
            let remaining = i64::from(limits.interval_secs) * 1000 - (now - last);
            if remaining > 0 {
                // Avoid sleeping for a slot that is already known to be too late.
                batch::check_window(draft.channel, draft.last_inbound_unix, now + remaining)
                    .context("next delivery slot falls outside the reply window")?;
                return Ok(Slot::Wait(Duration::from_millis(remaining as u64)));
            }
        }

        let key = recipient(draft.channel, &draft.to);
        tx.execute(
            "INSERT INTO attempts (recipient, inbound, started_ms, status) VALUES (?, ?, ?, 'pending')",
            params![key, draft.last_inbound_unix.unwrap_or(0), now],
        )?;
        let id = tx.last_insert_rowid();
        if let Some(event) = reply_hash(key, draft)? {
            tx.execute(
                "INSERT INTO email_replies (attempt_id, event_hash) VALUES (?, ?)",
                params![id, event],
            )?;
        }
        tx.commit()?;
        Ok(Slot::Reserved(Attempt { id, _lock: lock }))
    }

    pub fn mark_sent(&self, attempt: &Attempt) -> Result<()> {
        self.resolve(attempt.id, "sent")
    }

    pub fn confirm_sent(&self, id: i64) -> Result<()> {
        let _lock = self.delivery_lock()?;
        self.resolve(id, "sent")
    }

    pub fn release(&self, id: i64) -> Result<()> {
        let _lock = self.delivery_lock()?;
        self.resolve(id, "released")
    }

    fn resolve(&self, id: i64, status: &str) -> Result<()> {
        // Keep the timestamp. Failed deliveries still consume rate limit capacity.
        let updated = self.db.execute(
            "UPDATE attempts SET status = ? WHERE id = ? AND status = 'pending'",
            params![status, id],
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
            reply_id: None,
            last_inbound_unix: None,
            subject: "Bike maps".into(),
            body: "Would a printable version help?".into(),
        }
    }

    fn reply(timestamp: u64) -> Draft {
        Draft {
            channel: Channel::Instagram,
            to: "1234".into(),
            reply_id: None,
            subject: String::new(),
            body: "Yes".into(),
            last_inbound_unix: Some(timestamp),
        }
    }

    #[test]
    fn limits_survive_restarts_and_count_released_attempts() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut first = Ledger::open(home.path())?;
        let draft = email("lee@example.org");
        assert!(matches!(
            first.reserve_with_clock(&draft, &LIMITS, || Ok(0))?,
            Slot::Reserved(_)
        ));
        drop(first);

        let mut next = Ledger::open(home.path())?;
        assert!(next.skip_reason(&draft)?.unwrap().contains("pending"));
        next.release(1)?;
        assert!(matches!(
            next.reserve_with_clock(&draft, &LIMITS, || Ok(59_999))?,
            Slot::Wait(delay) if delay == Duration::from_millis(1)
        ));
        let Slot::Reserved(attempt) = next.reserve_with_clock(&draft, &LIMITS, || Ok(60_000))?
        else {
            panic!("expected a slot at the interval boundary");
        };
        next.mark_sent(&attempt)?;
        drop(attempt);
        assert!(next.release(2).is_err());
        let other = email("rae@example.org");
        assert!(
            next.reserve_with_clock(&other, &LIMITS, || Ok(59_000))
                .is_err()
        );
        assert!(matches!(
            next.reserve_with_clock(&other, &LIMITS, || Ok(DAY_MS - 1))?,
            Slot::DailyLimit
        ));
        assert!(matches!(
            next.reserve_with_clock(&other, &LIMITS, || Ok(DAY_MS))?,
            Slot::Reserved(_)
        ));
        Ok(())
    }

    #[test]
    fn uncertain_outcome_does_not_trigger_a_second_delivery() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut ledger = Ledger::open(home.path())?;
        let draft = email("lee@example.org");
        let failed = send_one(&mut ledger, &LIMITS, &draft, |_| anyhow::bail!("timeout"));
        assert!(failed.is_err());
        send_one(&mut ledger, &LIMITS, &draft, |_| panic!("retry"))?;
        assert!(ledger.status()?.contains("Pending: 1 (IDs: 1)"));
        ledger.confirm_sent(1)?;
        assert!(ledger.status()?.contains("1 accepted"));
        assert!(ledger.release(1).is_err());
        Ok(())
    }

    #[test]
    fn active_delivery_blocks_recovery_but_not_opt_outs() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut one = Ledger::open(home.path())?;
        let mut two = Ledger::open(home.path())?;
        let draft = email("Lee@example.org");
        let other = email("Other@example.org");
        send_one(&mut one, &LIMITS, &draft, |_| {
            assert!(two.release(1).is_err());
            assert!(two.confirm_sent(1).is_err());
            assert!(two.reserve(&other, &LIMITS).is_err());
            assert!(two.suppress(Channel::Email, "other@example.org")?);
            assert!(!two.suppress(Channel::Email, "Other@example.org")?);
            Ok(())
        })?;
        send_one(&mut two, &LIMITS, &email("lee@example.org"), |_| {
            panic!("duplicate")
        })?;
        send_one(&mut one, &LIMITS, &other, |_| panic!("opted out"))?;
        assert!(one.status()?.contains("Opt-outs: 1"));
        Ok(())
    }

    #[test]
    fn newer_inbound_dm_waits_for_prior_outcome() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut ledger = Ledger::open(home.path())?;
        assert!(matches!(
            ledger.reserve_with_clock(&reply(50), &LIMITS, || Ok(60_000))?,
            Slot::Reserved(_)
        ));
        assert!(ledger.skip_reason(&reply(51))?.is_some());
        ledger.confirm_sent(1)?;
        for stamp in [49, 50] {
            assert!(ledger.skip_reason(&reply(stamp))?.is_some());
        }
        assert!(ledger.skip_reason(&reply(51))?.is_none());
        ledger.suppress(Channel::Instagram, "1234")?;
        assert!(ledger.skip_reason(&reply(51))?.is_some());
        Ok(())
    }

    #[test]
    fn email_replies_use_exact_event_ids_and_preserve_legacy_introductions() -> Result<()> {
        let home = tempfile::tempdir()?;
        let intro = email("lee@example.org");
        let response = Draft {
            reply_id: Some("CaseSensitive".into()),
            ..email(&intro.to)
        };
        let next = Draft {
            reply_id: Some("casesensitive".into()),
            ..email(&intro.to)
        };
        {
            let ledger = Ledger::open(home.path())?;
            ledger.db.execute_batch("DROP TABLE email_replies")?;
            ledger.db.execute(
                "INSERT INTO attempts (recipient, inbound, started_ms, status) VALUES (?, 0, 0, 'sent')",
                [recipient(intro.channel, &intro.to)],
            )?;
        }
        let mut ledger = Ledger::open(home.path())?;
        assert!(ledger.skip_reason(&intro)?.is_some());
        assert!(ledger.skip_reason(&response)?.is_none());
        assert!(matches!(
            ledger.reserve_with_clock(&response, &LIMITS, || Ok(1))?,
            Slot::Wait(_)
        ));
        assert!(matches!(
            ledger.reserve_with_clock(&response, &LIMITS, || Ok(60_000))?,
            Slot::Reserved(_)
        ));
        assert!(ledger.skip_reason(&next)?.unwrap().contains("pending"));
        assert!(ledger.skip_reason(&intro)?.unwrap().contains("pending"));
        ledger.confirm_sent(2)?;
        drop(ledger);

        let mut ledger = Ledger::open(home.path())?;
        assert!(ledger.skip_reason(&response)?.is_some());
        assert!(ledger.skip_reason(&next)?.is_none());
        assert!(matches!(
            ledger.reserve_with_clock(&next, &LIMITS, || Ok(120_000))?,
            Slot::DailyLimit
        ));
        ledger.suppress(Channel::Email, &intro.to)?;
        assert_eq!(ledger.skip_reason(&next)?.as_deref(), Some("opted out"));
        Ok(())
    }

    #[test]
    fn releasing_a_reply_allows_retry_without_consuming_an_introduction() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut ledger = Ledger::open(home.path())?;
        let draft = Draft {
            reply_id: Some("event-42".into()),
            ..email("lee@example.org")
        };
        ledger.reserve_with_clock(&draft, &LIMITS, || Ok(0))?;
        ledger.release(1)?;
        assert!(ledger.skip_reason(&draft)?.is_none());
        ledger.reserve_with_clock(&draft, &LIMITS, || Ok(60_000))?;
        ledger.confirm_sent(2)?;
        assert!(ledger.skip_reason(&email(&draft.to))?.is_none());
        let other = Draft {
            to: "rae@example.org".into(),
            ..draft
        };
        assert!(ledger.skip_reason(&other)?.is_none());
        Ok(())
    }

    #[test]
    fn refuses_to_wait_past_the_reply_window() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut ledger = Ledger::open(home.path())?;
        let draft = email("lee@example.org");
        ledger.reserve_with_clock(&draft, &LIMITS, || Ok(DAY_MS))?;
        let err = ledger
            .reserve_with_clock(&reply(60), &LIMITS, || Ok(DAY_MS + 1))
            .unwrap_err();
        assert!(err.to_string().contains("next delivery slot"));
        assert!(ledger.skip_reason(&reply(60))?.is_none());
        Ok(())
    }

    #[test]
    fn status_limits_pending_ids_and_keeps_old_uncertain_attempts_visible() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut ledger = Ledger::open(home.path())?;
        for day in 0..11 {
            let draft = email(&format!("user{day}@example.org"));
            ledger.reserve_with_clock(&draft, &LIMITS, || Ok(day * DAY_MS))?;
        }
        let status = ledger.status()?;
        assert!(status.contains("Last 24 hours: 0 attempts"));
        assert!(status.contains("Pending: 11 (IDs: 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, …)"));
        assert!(!status.contains("example.org"));
        Ok(())
    }

    #[test]
    fn reply_window_checked_under_write_lock() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut sender = Ledger::open(home.path())?;
        let observer = Ledger::open(home.path())?;
        observer.db.busy_timeout(Duration::ZERO)?;
        let result = sender.reserve_with_clock(&reply(50), &LIMITS, || {
            let err = observer.db.execute_batch("BEGIN IMMEDIATE").unwrap_err();
            assert_eq!(
                err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
            Ok(DAY_MS + 50_000)
        });
        assert!(result.unwrap_err().to_string().contains("expired"));
        assert!(sender.skip_reason(&reply(50))?.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ledger_files_are_private() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir()?;
        let ledger = Ledger::open(home.path())?;
        let _lock = ledger.delivery_lock()?;
        for name in ["ledger.sqlite3", "ledger.lock"] {
            assert_eq!(
                home.path().join(name).metadata()?.permissions().mode() & 0o077,
                0
            );
        }
        Ok(())
    }
}
