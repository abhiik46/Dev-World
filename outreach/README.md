# Outreach

A local Rust CLI for first-contact email and support replies. Write your own copy, match incoming questions against your FAQ, or opt into GPT or Claude. The bot never runs in the background unless you arrange that yourself.

| Task | Command | Network use |
| --- | --- | --- |
| Create editable outreach | `draft` | Offline by default |
| Review or deliver a file | `send` | Only with `--confirm` |
| Check SMTP authentication | `check-smtp` | TLS, login and NOOP. No message |
| Fetch Instagram contact details | `inbox` | One API request |
| Answer support questions | `reply mail`, `reply instagram`, `reply both` | Reads inboxes. Sends only with `--confirm` |
| Connect another app | `answer` | Local stdin and JSON stdout by default |
| Review delivery history | `status` | Local SQLite |

## Install on Linux, macOS or FreeBSD

Use [current stable Rust](https://rustup.rs/) (1.89 or newer), Git and a C compiler. SQLite and the TLS backend compile with the program. On Debian or Ubuntu install `build-essential` and `cmake`. On macOS use `xcode-select --install` and install CMake if requested. On FreeBSD use the base compiler and install `cmake` and `gmake` if needed.

```sh
git clone https://github.com/abhiik46/Dev-World.git
cd Dev-World/outreach
cargo install --locked --path .
umask 077
mkdir -p local
cp examples/contacts.json local/contacts.json
cp examples/support.json local/support.json
```

For an existing checkout, update it with `git pull --ff-only`, then reinstall from `outreach/`. Use a current Rust toolchain and put `$HOME/.cargo/bin` on your PATH. The example contacts and FAQ are fictional. Replace them before going live.

### Run offline first

```sh
outreach draft local/contacts.json --out local/preview.json
outreach send local/preview.json
printf '%s\n' 'When do you open?' | outreach answer --rules local/support.json
outreach status
```

The preview shows the recipient, subject, body and any reason to skip. It does not test credentials or reserve a delivery slot. Files hold at most 100 distinct recipients and 1 MiB. The bot creates new private files and refuses to overwrite your edits.

## Set up mail

Use your provider's servers. For Apple Mail, use the settings for the account inside the app. The desktop client can stay closed. These are common settings for [Gmail](https://support.google.com/accounts/answer/185833) and [iCloud Mail](https://support.apple.com/en-us/102525).

| Variable | Gmail | iCloud Mail |
| --- | --- | --- |
| `SMTP_FROM` | Full Gmail address | Full iCloud address |
| `SMTP_HOST` | `smtp.gmail.com` (default) | `smtp.mail.me.com` |
| `SMTP_TLS` | `implicit` (default) | `starttls` |
| `SMTP_PORT` | 465 | 587 |
| `SMTP_USERNAME` | Full address (defaults to From) | Full address |
| `IMAP_HOST` | `imap.gmail.com` (default) | `imap.mail.me.com` |
| `IMAP_USERNAME` | Full address (defaults to From) | Usually the part before @, or full address |
| `IMAP_PORT` | 993 | 993 |

For other servers, use the hostnames and ports your provider specifies. Both SMTP modes require verified TLS before authentication. IMAP uses implicit TLS. Only support replies need IMAP. Use one dedicated support mailbox per local user profile.

Use a provider-issued app password if supported. Gmail requires two-step verification for app passwords. Apple provides [app-specific passwords](https://support.apple.com/en-us/102654). This Bash or zsh example avoids saving the secret in shell history.

```sh
export SMTP_FROM='your-address@gmail.com'
printf 'App password: '
read -rs SMTP_PASSWORD
printf '\n'
export SMTP_PASSWORD
outreach check-smtp
```

Set `IMAP_PASSWORD` separately. If both servers are trusted and share the same credentials, use `export IMAP_PASSWORD="$SMTP_PASSWORD"`. Each service also supports a raw XOAUTH2 access token via `SMTP_OAUTH2_TOKEN` or `IMAP_OAUTH2_TOKEN`. Supply exactly one password or token per service. Refresh expired tokens externally. Credentials come from the environment. No .env file is loaded. Unset secrets when done.

## First-contact email

Use [contacts.json](examples/contacts.json) as the input format. Write the `detail` as a genuine observation and the `ask` as one concrete next step. Supply a single bare address in `to` (Punycode for international domains), the recipient's `name`, a `subject` and a `sender` signature. Use `\n` inside the signature for extra lines. Start by addressing a test to yourself.

```sh
outreach draft local/contacts.json --out local/review.json
outreach send local/review.json
```

Edit the saved JSON before sending. You can also write a JSON array of drafts directly using `channel`, `to`, `subject` and `body`. Review required sender details, business address, consent and opt-out wording for the recipient's jurisdiction and your provider's terms. There is no guarantee of inbox placement.

**The following command sends the reviewed file.**

```sh
outreach send local/review.json --confirm
```

For a scheduled start, add `--at '2030-05-10T09:00:00+05:30'` with your own future time and UTC offset. Preview with the same option first. The confirmed process keeps the selected drafts in memory and sleeps. Leave it running and keep the machine awake. Ctrl-C cancels remaining work. Recheck the ledger before restarting a cancelled batch.

## Instagram setup

[Meta requires an incoming message first](https://developers.facebook.com/docs/instagram-platform/instagram-api-with-instagram-login/messaging-api/). The bot only replies to professional account conversations within the standard 24-hour window. It cannot initiate private DMs from a handle or follower list.

Set up Instagram Login with `instagram_business_basic` and `instagram_business_manage_messages`. Export `IG_ACCOUNT_ID` (your professional account's numeric ID), `IG_API_VERSION` (a supported Graph version such as `v27.0`) and `IG_ACCESS_TOKEN` (that account's user token). Obtain and renew access through Meta.

For manual review, run `outreach inbox --out local/incoming.json`. This requests only sender and time metadata from up to ten recent [conversations](https://developers.facebook.com/docs/instagram-platform/instagram-api-with-instagram-login/conversations-api/). Fill in `name`, `detail` and `ask`. Draft and preview like email. Keep the scoped recipient ID and the real incoming timestamp in Unix seconds. Omit the email subject. Text must fit in 1,000 UTF-8 bytes.

## Contextual support replies

Edit [support.json](examples/support.json) in your private copy. Each rule holds alternative phrases for one intent and the exact reply to send. Matching ignores case and punctuation and respects word boundaries. Include any applicable automation disclosures. Questions matching multiple rules, human requests and some sensitive topics stay in the original inbox for review.

```sh
outreach reply mail --rules local/support.json
outreach reply instagram --rules local/support.json
```

These commands read actual messages. Review the proposed answers and ensure the inbox only contains conversations you want handled. A live run reads the inbox again. **The following command enables automatic delivery and records recognized opt-outs.** Replace `both` with one channel if needed.

```sh
outreach reply both --rules local/support.json --confirm --poll-secs 300
```

Without `--poll-secs` the bot checks once and exits. Polling sleeps at least 60 seconds between passes and stops on error. It remembers human-review decisions for the current page. A pending message is checked again after you resolve the earlier delivery. Stop with Ctrl-C. Restart after changing rules or credentials.

- **Email** checks up to ten recent unread, undeleted messages no larger than 256 KiB using read-only IMAP. It rechecks read flags without changing them. When the server provides stable message IDs, the bot caches up to ten parsed messages in memory to avoid downloading unchanged bodies again. It drops cached entries when they leave the page or the server resets its identifiers. It requires a valid Message-ID, a single sender and up to 8 KiB of readable plain text. It skips common bounces, mailing lists, auto-replies and mismatched Reply-To addresses. Replies carry In-Reply-To and Auto-Submitted headers. It trims common quoted replies. Inbox filtering cannot authenticate every sender.
- **Instagram** checks the latest incoming text in each of ten recent conversations and skips messages you sent and non-text content. A newer incoming timestamp permits another answer. Messages arriving in the same second share a slot.
- **Coverage** is limited to the current page. Review older, unsupported and held mail manually, and mark handled messages read in your normal client. Use a dedicated, filtered support inbox. Do not rely on the bot for sensitive account, payment or safety decisions.

### Optional GPT or Claude

Use `--writer openai` with `OPENAI_API_KEY` and `OPENAI_MODEL`, or `--writer claude` with `ANTHROPIC_API_KEY` and `ANTHROPIC_MODEL`. Choose a text model your account supports via [Responses](https://platform.openai.com/docs/api-reference/responses) or [Messages](https://docs.anthropic.com/en/api/messages).

For `draft`, the provider receives the channel, detail and ask. For `reply` and `answer`, unmatched questions can go to the model along with your public `policy`. Incoming text itself may contain private data. Only enable this with permission to share that content. AI requests may cost money even in preview. The model must cite an excerpt from the policy internally. Unsupported responses are held. These checks cannot guarantee factual accuracy. Test on sample questions before enabling automatic delivery.

### Other platforms

Call `outreach answer --rules local/support.json` from an approved platform integration. Pass one UTF-8 message of at most 8 KiB on stdin, never through shell interpolation. Read one JSON object from stdout.

| Decision | Integration behavior |
| --- | --- |
| `{"action":"reply","text":"…"}` | Send the text to the originating conversation |
| `{"action":"hold"}` | Leave for a person |
| `{"action":"opt_out"}` | Record the opt-out and stop |
| Nonzero exit | Stop without sending |

The calling app handles authentication, permissions, delivery, rate limits and duplicate protection. This interface needs no listening port. It does not grant access to other services.

## Rate limits and recovery

- By default the two built-in channels share **60 seconds between attempts** and **30 attempts per rolling 24 hours**. Set `--interval-secs` and `--daily-limit` consistently across runs. Writer calls are separate. After a limit or delivery error, rerun the same file when appropriate. Accepted introductions do not repeat. Replies are tracked separately.
- Review `outreach status` for recent attempts, opt-outs and unresolved IDs. After an interruption, check the provider's sent folder or logs. If the provider accepted attempt 7, run `outreach confirm-sent 7`. Only for verified non-delivery use `outreach release 7 --verified-unsent`. Both preserve the rate count. Leave uncertain attempts pending.
- Explicit opt-outs such as “stop”, “unsubscribe” and “no thanks” on their own line trigger suppression during confirmed support runs, even after a greeting. Monitor other replies yourself. Use `outreach suppress email rae@example.org` or `outreach suppress instagram 123456`. Aliases and channels are independent. Already submitted messages cannot be recalled.
- Keep the SQLite file private. It stores recipient and event hashes, timestamps, status and opt-outs in `~/Library/Application Support/outreach/` on macOS or `~/.local/share/outreach/` on Linux and FreeBSD. Deleting it loses those protections. State is local to one user and machine. Contact and draft files are plaintext. Keep them in the ignored `local/` folder.

## Modify and test

Start with [writer.rs](src/writer.rs) for outreach copy, [reply.rs](src/reply.rs) for support routing and [response.rs](src/response.rs) for the optional AI fallback. The transports live in [delivery.rs](src/delivery.rs), [mailbox.rs](src/mailbox.rs) and [instagram.rs](src/instagram.rs). Keep delivery reservations and opt-outs in [ledger.rs](src/ledger.rs). The [manifest](Cargo.toml) pins the IMAP client's prerelease version. Recheck provider behavior when updating it.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The suite uses temporary data, in-memory IMAP transcripts and simulated HTTP responses. On macOS, measure preview memory with `/usr/bin/time -l outreach send local/review.json` and check Activity Monitor's Energy tab during a batch.
