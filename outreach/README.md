# Outreach

A local Rust command-line tool for sending personal email through Gmail or another implicit-TLS SMTP service, and replying to Instagram conversations. It runs a batch and exits. There is no background service, browser automation or local language model.

**Start with a preview.** The default writer uses your own words. You can also write the entire draft yourself or ask GPT or Claude to edit it. Only `send --confirm` delivers messages.

## Try it on a Mac

Install the [stable Rust toolchain](https://rustup.rs/) and Apple's Command Line Tools (`xcode-select --install`) if needed. If a native dependency asks for CMake, install it with `brew install cmake`.

```sh
git clone https://github.com/abhiik46/Dev-World.git
cd Dev-World/outreach
cargo install --path . --locked

umask 077
mkdir -p local
cp examples/contacts.json local/contacts.json
outreach draft local/contacts.json --out local/preview.json
outreach send local/preview.json
```

The installation downloads dependencies and compiles once. These two example commands run offline. If your shell can't find `outreach`, open a new terminal or run `source "$HOME/.cargo/env"`.

### Write the message

Edit `local/contacts.json`. Each entry in the array describes one recipient. Replace the fictional example with something you know is true. For your first live test, use an address you control.

| Field | What to enter |
| --- | --- |
| `channel` | `email` or `instagram` |
| `to` | One bare email address or a numeric Instagram-scoped sender ID as a JSON string |
| `name` | The name to use after “Hi” |
| `detail` | A complete sentence explaining the specific reason you're writing |
| `ask` | One concrete question or next step |
| `subject`, `sender` | Required for email. The sender is the signature. Use `\n` for extra lines |
| `last_inbound_unix` | Required only for Instagram. Actual time of the incoming message in Unix seconds |

```sh
outreach draft local/contacts.json --out local/review.json
outreach send local/review.json
```

Read and edit `local/review.json` before delivery. The bot sends the saved subject and body as written. A draft file is a JSON array with `channel`, `to`, `body` and either `subject` for email or `last_inbound_unix` for Instagram. You can write this file directly. Drafting never overwrites an existing file. Each input is limited to 1 MiB and 100 distinct recipients.

### Send email

Gmail defaults to `smtp.gmail.com` on port 465. Enable two-step verification and create a [Google app password](https://support.google.com/accounts/answer/185833) if your account allows it. Use the 16 characters without spaces. Accounts restricted to OAuth need a different SMTP provider or an additional authentication adapter.

In macOS Terminal (zsh), read the app password without saving it in shell history.

```sh
export SMTP_FROM='your-address@gmail.com'
read -rs 'SMTP_PASSWORD?App password: ' && export SMTP_PASSWORD
echo
```

For another provider, set `SMTP_HOST`, `SMTP_PORT` and, if different from the From address, `SMTP_USERNAME`. Use implicit TLS. STARTTLS on port 587 is unsupported. Credentials come from environment variables. The program does not read .env files.

**The next command sends the reviewed file.** Check the recipient and any required business identification, postal address and opt-out wording first. Follow applicable rules and your provider's terms. Delivery to the inbox is never guaranteed.

```sh
outreach send local/review.json --confirm
unset SMTP_PASSWORD
```

### Reply on Instagram

[Meta requires the user to message your professional account first](https://developers.facebook.com/docs/instagram-platform/instagram-api-with-instagram-login/messaging-api/). A handle or follower list cannot start a conversation. Outreach uses the standard 24-hour window, even where an extended window could apply. It checks the timestamp before delivery and after waiting.

Configure a Meta app with Instagram Login, a professional account, and `instagram_business_basic` and `instagram_business_manage_messages` permissions. Supply `IG_ACCOUNT_ID`, `IG_API_VERSION` (a supported version such as `v27.0`) and an `IG_ACCESS_TOKEN` for that account. Obtain and refresh your token through Meta. Keep it in a password manager or read it as above.

```sh
umask 077
outreach inbox > local/incoming.json
```

This queries [conversations](https://developers.facebook.com/docs/instagram-platform/instagram-api-with-instagram-login/conversations-api/) once. It looks at the latest message in up to ten conversations and emits contact entries for recent inbound messages. It requests sender details and timestamps only. Use a new filename each time because shell redirection replaces the file. If the array is empty there is nothing to reply to in that page.

Keep just the entries you intend to answer. Check the conversation in Instagram, fill in `name`, `detail` and `ask`, then draft and preview as above. You can also use the scoped sender ID and timestamp from an existing messaging webhook. Meta enforces eligibility. The local time check relies on the supplied data. Include automation disclosures where required. Replies must fit in 1,000 UTF-8 bytes.

### Optional AI editing

| Writer | Environment variables | API |
| --- | --- | --- |
| `template` (default) | None | Offline |
| `openai` | `OPENAI_API_KEY`, `OPENAI_MODEL` | [Responses](https://platform.openai.com/docs/api-reference/responses) |
| `claude` | `ANTHROPIC_API_KEY`, `ANTHROPIC_MODEL` | [Messages](https://docs.anthropic.com/en/api/messages) |

Set the model to a text model ID available to your account. Each contact makes one paid API request with the writing instructions, channel, detail and ask. Keep sensitive information out of those two text fields. The address, greeting, subject, signature and email opt-out stay local. Review edits for accuracy.

```sh
outreach draft local/contacts.json --writer openai --out local/gpt.json
outreach draft local/contacts.json --writer claude --out local/claude.json
```

## Pacing, opt-outs and recovery

- The default is one attempt every **60 seconds** and **30 attempts per rolling 24 hours**, shared across channels. Adjust per run with `--interval-secs` and `--daily-limit` on `send`. Use consistent limits across runs. Writer calls are separate from delivery limits.
- The sender handles one message at a time and sleeps between attempts. It exits at the daily cap or on the first error. Rerun the same reviewed file later. An accepted email address is skipped permanently, even if the wording changes. A new incoming Instagram message allows a new reply.
- Monitor replies yourself. Record opt-outs promptly with `outreach suppress email rae@example.org` or `outreach suppress instagram 123456`. Matching ignores email case. Aliases and different channels must be suppressed separately. A reservation already in progress cannot be recalled.
- A crash, timeout or rejection leaves an attempt **pending**. Preview the file to see its number. Check the provider's sent folder or logs and stop any active sender before releasing it. Only if you verified the message was never sent, run e.g. `outreach release 7 --verified-unsent`. This enables a future attempt and preserves the rate count. Leave ambiguous attempts pending.
- SQLite stores recipient hashes, attempt status, timestamps and opt-outs under `~/Library/Application Support/outreach/ledger.sqlite3` on macOS or `~/.local/share/outreach/ledger.sqlite3` on Linux. Protect this file. Deleting it loses those safeguards. Other machines have independent histories. Contact and draft files contain plaintext. Keep them in the ignored `local/` directory.

## Customize and check

Edit the template and provider prompts in [writer.rs](src/writer.rs). The CLI and data types live in [main.rs](src/main.rs), file checks in [batch.rs](src/batch.rs), and pacing and suppression in [ledger.rs](src/ledger.rs). To add a channel, extend `Channel`, validation, recipient hashing and `Delivery` in [delivery.rs](src/delivery.rs). [instagram.rs](src/instagram.rs) shows a separate transport using the shared HTTPS helpers in [api.rs](src/api.rs).

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo install --path . --locked --force
```

Tests use temporary local data and simulated provider responses. To check actual resource use on your Mac, run `/usr/bin/time -l outreach send local/review.json` for a preview and check the Energy tab in Activity Monitor during a batch.
