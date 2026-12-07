# CLI and desktop

`starkbot` is a terminal client for the v3 API. It controls Agent Chat sessions and reads team chat and task boards. It never runs code locally: all execution stays on Buildr.

## Install

```sh
cargo install --locked --path cli
```

This installs the `starkbot` binary (package `starkbot-cli`). During development, `cargo run -p starkbot-cli -- <command>` works the same.

## Log in

Bots, invitations and keys are managed in the browser; the CLI only uses an API key (see [security.md](security.md#api-keys)).

**Device login** (no key to copy):

```sh
starkbot --url https://bot.example.com login --device
```

The CLI prints `${PUBLIC_URL}/device` and a code. Open it in a browser signed in to the instance, approve the code and pick the key's scope; the CLI receives a 90-day key.

**Existing key** from **Account** (`/account`) or a bot's **API keys** page (`/bots/{bot}/keys`), read from `STARKBOT_API_KEY` or piped stdin, never from an argument:

```sh
printf '%s' "$KEY" | starkbot --url https://bot.example.com login
# or
STARKBOT_API_KEY=sbe_... starkbot --url https://bot.example.com login
```

Interactive terminal input is refused so the key is never echoed. Either way the key is checked against `GET /api/v3/me` before anything is saved; on failure the profile is left unchanged. `--url` defaults to `http://127.0.0.1:8080`.

## Profile file

Login saves `{url, api_key}` to `$XDG_CONFIG_HOME/starkbot-exa/client.json` (or `~/.config/starkbot-exa/client.json`):

- written atomically, file mode 0600, directory 0700;
- refused on load if it is a symlink or readable by group or others (`chmod 600` fixes it);
- the saved key is sent only to the saved URL. With a different `--url`, set `STARKBOT_API_KEY` or log in again.

When both `--url` and `STARKBOT_API_KEY` are given, the profile is not read at all. On non-Unix platforms nothing is saved; use the environment variables.

## Choosing a bot

Sessions, runs and approvals belong to a bot. Pass `--bot BOT` or set `STARKBOT_BOT_ID`, where `BOT` is the bot's UUID or its exact name (looked up with `GET /api/v3/bots`; a name shared by several bots is an error, so pass the id). An empty value is ignored. `starkbot bot list` shows the bots. Commands that need a bot fail with a hint when none is set. Chat, tasks, `me`, `login` and `bot` do not need one and never resolve it.

`--url`/`STARKBOT_URL` is normalized like the saved profile URL (trailing slash, host case), so `https://Host.example/` uses the profile saved for `https://host.example`.

| Variable | Same as | Purpose |
| --- | --- | --- |
| `STARKBOT_URL` | `--url` | Instance origin |
| `STARKBOT_BOT_ID` | `--bot` | Bot for session, run and approval commands |
| `STARKBOT_API_KEY` | | Key; overrides the profile's key |

## Commands

Every command prints JSON unless noted.

### Account and bots

| Command | Does |
| --- | --- |
| `login [--device]` | Save a verified key (above) |
| `me` | Your user, role and credential |
| `bot list` | All bots |
| `bot show BOT` | One bot |
| `bot create NAME [--color #RRGGBB]` | Create a bot (control or admin key; you become its creator) |

Bots can also be created in the browser at `/bots`.

### Agent Chat sessions

| Command | Does |
| --- | --- |
| `session new [--title T] [--task-id NOTE] [--provider P --model M] [--no-provision] [--no-write] [--no-shell] [--no-publish] [--no-public-preview]` | Create a session. It requests all five execution permissions unless you opt out; without provider/model it uses the default (OpenAI `gpt-6-luna`). |
| `session list [--limit N] [--after SESSION]` | Sessions, newest first; a full page prints `Next cursor: ID (use --after)` on stderr |
| `session show SESSION` | One session |
| `session runs SESSION` | All runs, newest first (paged through with `x-next-cursor`) |
| `session messages SESSION` | All messages (paged through) |
| `session rename SESSION TITLE` | Rename |
| `session configure SESSION --provider P --model M` | Change the model before the first message |
| `session archive SESSION [--restore]` | Archive or restore |
| `session queue SESSION MESSAGE` | Queue a turn for after the active run, without touching its transcript |
| `session inputs SESSION` | Queued inputs |
| `session remove-input SESSION INPUT` | Withdraw a queued input |
| `session release-workspace SESSION` | Detach the session from the bot workspace; never deletes it |

### Runs

| Command | Does |
| --- | --- |
| `send SESSION MESSAGE [--watch]` | Start a run; `--watch` streams it (below) |
| `watch RUN [--after EVENT_ID] [--json]` | Stream a run's events |
| `status RUN` | The run |
| `trace RUN [--after EVENT_ID]` | Up to 1000 stored events after the cursor |
| `steer RUN MESSAGE` | Add guidance to the running turn |
| `cancel RUN` | Cancel; remote processes may keep running |
| `reconcile RUN` | Check known remote jobs and settle unconfirmed writes of a paused or ended run; never relaunches anything |
| `approvals RUN [--pending]` | All the run's approval requests (paged through); `--pending` only unresolved ones |
| `approve APPROVAL [--reject]` | Approve (or deny) |
| `diff SESSION` | `git diff` of the session's checkout |

### Team chat and tasks

| Command | Does |
| --- | --- |
| `chat channels [--limit N] [--after CHANNEL]` | Channels |
| `chat show CHANNEL` | Channel with recent messages |
| `chat send CHANNEL MESSAGE [--reply-to MESSAGE]` | Post a message |
| `chat search QUERY` | Full-text search across channels |
| `task boards [--limit N] [--after BOARD]` | Boards |
| `task board BOARD [--before NOTE] [--limit N]` | Board with its columns and cards |
| `task show NOTE` | One task with comments and links |
| `task create BOARD TITLE [--body TEXT]` | Create a task |
| `task comment NOTE MESSAGE` | Comment on a task |

### Example

```sh
starkbot --url https://bot.example.com login --device
export STARKBOT_BOT_ID=$(starkbot bot list | jq -r '.bots[0].id')
starkbot session new --title "Plan the application"
starkbot send SESSION_ID "Inspect the application and propose a change" --watch
starkbot approvals RUN_ID
starkbot approve APPROVAL_ID
starkbot steer RUN_ID "Preserve the existing API"
starkbot reconcile RUN_ID
```

## Watch output

`watch` (and `send --watch`) follows the run's event stream (`GET /api/v3/bots/{bot}/runs/{run}/events`, server-sent events):

- **Terminal:** model text prints as it streams; other events print to stderr as `[kind #id] data`. Control characters in model text are stripped so a prompt-injected reply cannot emit terminal escape sequences.
- **Piped, or `--json`:** one JSON event per line (NDJSON) on stdout: `{id, run_id, kind, data, created_at}`.

Disconnecting is not cancelling. The stream reconnects from the last event ID by itself; to resume later, pass that ID as `--after`. The command exits when the run is finished or awaiting input, judged from the stored run status rather than the socket closing; before exiting it replays any events it missed from the stored trace. Ctrl-C stops watching only (the run keeps going).

| Exit code | When |
| --- | --- |
| 0 | The run succeeded or is awaiting input |
| 1 | Any other error (request failed, stream refused) |
| 3 | The run failed (its error is printed) |
| 4 | The run was cancelled |
| 130 | Interrupted with Ctrl-C |

`task boards` also prints the next-cursor hint. `login --device` keeps polling through network errors, 5xx and 429 until the code expires; if the approved key then can't be verified it is not saved, and the error names its key id so you can revoke it under **Account → API keys**.

## Desktop shell

`desktop/` is a Tauri 2 shell around the same web app. Build the web assets, install the Tauri 2 platform prerequisites, then:

```sh
npm --prefix web ci && npm --prefix web run build
cargo run --locked --manifest-path desktop/Cargo.toml
```

- Connect with the instance origin and an API key. The origin must be HTTPS (plain HTTP only on loopback) without credentials, path, query or fragment; the key is verified against `GET /api/v3/me`.
- The key stays in Rust memory and is never handed to JavaScript storage.
- Native requests are limited to an allowlist of v3 routes and query parameters (Agent Chat, chat, boards, connections, budget, policy, usage, models and evals). Browser-only actions (minting keys, approving devices, members and invitations, secrets, skills) are done in a browser, and so is creating bots from the app (the CLI and API keys can); the app points there.
- Previews open in your system browser.
