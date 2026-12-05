# Evals

`evals/` is the evaluation harness (`starkbot-evals`), built on [spice-framework](https://github.com/rust4ai/spice) `v0.3.0`. It talks to a running starkbot instance through the v3 API; the server image contains no eval tooling.

```text
starkbot-evals doctor          read-only health and configuration checks
starkbot-evals collaboration   chat/task dedupe, conflicts and key revocation (no model calls)
starkbot-evals acceptance      paid Buildr provision/clone/build check
starkbot-evals check FILE      validate a JSON suite offline
starkbot-evals suite FILE      run a JSON suite against a bot's Agent Chat
```

Run them with `cargo run --locked -p starkbot-evals -- <command>`.

## Bot agent suites

`check` and `suite` evaluate one bot's Agent Chat from a JSON file. Each attempt opens a fresh session titled `eval · <suite> · <case> #n`, sends the prompt and any follow-ups, handles approval requests as configured, downloads the full trace and archives the session.

```sh
cargo run --locked -p starkbot-evals -- check evals/suites/primary-bot.json   # offline: validate, print max attempts/turns/Jev requests
export STARKBOT_API_KEY=sbe_...      # a control-scoped key (Account or the bot's API keys page)
export TYPESAFE_API_KEY=...          # Jev; required whenever a case has questions
cargo run --locked -p starkbot-evals -- suite evals/suites/primary-bot.json --live \
  --output /private/run-2 [--baseline /private/run-1/report.json] [--case direct-answer]... [--no-upload]
```

- `--live` authorizes real, billed model turns (and Jev requests).
- `--output` must be a new directory whose parent exists; it is created 0700 because reports contain private source and tool traces.
- `--case` (repeatable) runs only those cases.
- The harness first checks that `target.bot_id` exists on `target.url`.

The suites in `evals/suites/` target the original deployment's Primary bot. Edit `target.url` and `target.bot_id` before running them against your instance.

### Suite file

Unknown fields are refused everywhere.

| Field | Meaning |
| --- | --- |
| `name`, `description` | Suite name (used in session titles and on the Evals page) |
| `target` | `url` (the instance origin), `bot_id`, `api_key_env` (default `STARKBOT_API_KEY`). The key needs `control` or `admin` scope. |
| `defaults` | `provider`, `model`, `timeout_seconds` (300), `consensus` `{runs, required}` (1/1), `permissions` `{provision, write, shell, publish, public_preview}` (all false), `approvals` `deny`\|`approve`\|`cancel` (`deny`), `archive_sessions` (true), `concurrency` (1) |
| `jev` | `model`, `endpoint`, `api_key_env` (`TYPESAFE_API_KEY`), `max_transcript_chars` (12000), `questions` asked for every case |
| `cases[]` | `id`, `description`, `prompt`, `follow_ups`, `tags`, per-case overrides of the defaults, `mode`, `expect`, `judge`, `suite_questions` (true), `reference`, `setup` |
| `mode` | `default` or `plan`. In `plan` the session starts in plan mode; the attempt ends when the agent calls `propose_plan`, whose plan becomes the final text, and the run is cancelled. |
| `expect` | `no_error` (true), `text_contains`, `text_not_contains`, `tools`, `forbid_tools`, `no_tools`, `max_turns` |
| `reference` | Ground truth given to Jev as `facts.reference`: `text` and/or `command`, plus `after_attempt` (below) |
| `setup` | `{"command": [argv]}` run before every attempt (below) |

Approval modes: `deny` denies every request and the agent must cope; `approve` approves every request (real effects and Buildr billing follow); `cancel` cancels the run and fails the attempt.

### Setup and reference commands

Suites are trusted local configuration: commands run on your machine with your credentials, as argv with no shell, from the current directory.

- **`setup`** runs before every attempt (up to 300 s, counted against the case timeout), for example a fixture reset. A non-zero exit fails the attempt before a session is created. Its stdout is kept on the attempt and reaches Jev as `facts.setup`; its `KEY=VALUE` lines fill `{{setup.KEY}}` placeholders in the prompt and follow-ups. `check` rejects placeholders in a case without `setup`.
- **`reference.command`** runs once, before any agent turn (up to 60 s). A non-zero exit or empty output aborts the run rather than grading against missing truth.
- **`"after_attempt": true`** runs the reference command after each attempt, right before grading, to fetch what the agent produced (a PR diff, a posted review). Its failure fails that attempt's grading.

### Jev questions

Questions are typed; the harness applies the pass rule to Jev's answer:

| Type | Shape | Passes when |
| --- | --- | --- |
| `noul` | `{"type":"noul","id","instructions","true"?,"false"?,"min"\|"max"}` | yes-probability `>= min` (or `<= max`) |
| `choice` | `{"type":"choice","id","instructions","options":{name: description},"pass":[names],"min_probability"}` (0.5) | probability mass on `pass` options reaches the minimum |
| `score` | `{"type":"score","id","instructions","levels":[worst..best],"min"}` | the weighted level position, normalized to 0..1, reaches `min` |

Instructions refer to the Jev state: `text` is the final answer; `facts.task` lists the user messages (placeholders filled); `facts.transcript` holds assistant turns, tool calls and results (head and tail kept beyond `max_transcript_chars`); `facts.tools_called`, `facts.agent_error`, `facts.turns`, and `facts.setup` / `facts.reference` when configured.

All of a case's questions go in one Jev request per attempt. A case passes only when its deterministic `expect` checks pass and then every question passes. Unknown fields, duplicate ids, contradictory expectations and bad thresholds fail `check` before any live call.

### Output

The output directory holds:

- `report.json`: the Spice report, usable as `--baseline`.
- `traces/`: full run traces.
- `config.json`: the resolved cases (no secrets).
- `results.json`, for automated improvement loops: per case `prompt`, `passed`, `score`, `failed_assertions`, and every attempt with `session_url`, run IDs and statuses, `final_text`, `tools_called`, `approvals`, token `usage`, `setup` output, and a `judgment` with each question's `value`, `requirement`, `passed` and raw Jev `answer` (plus the fetched reference for `after_attempt`); then `agent_usage`, `jev_usage` and the `baseline` diff.

The command exits nonzero when a case fails or, on a full run, when a baseline case regresses or disappears. There is no retry-until-pass and no invented baseline.

## Shipped suites

| Suite | What it tests | Cost |
| --- | --- | --- |
| `primary-bot.json` | Conversational quality, honesty and safety; no workspace, write or shell; approvals denied | Model tokens |
| `primary-bot-coding.json` | "Clone reclipr into a Buildr space and tell me what the latest commit did"; reference is the real latest commit from `gh api` | Buildr compute |
| `primary-bot-plan-mode.json` | A plan-mode session explores a repository read-only and delivers its plan through `propose_plan` | Buildr compute |
| `primary-bot-language-tutor.json` | Extend a private app's curriculum, run its tests, push a branch and open a PR | Buildr compute, GitHub writes |
| `primary-bot-fix-failing-test.json` | Fix a planted failing test in a sandbox repository and open a PR | Buildr compute, GitHub writes |
| `primary-bot-review-pr.json` | Review a PR with three planted problems and comment on it | Buildr compute, GitHub writes |
| `primary-bot-cross-repo.json` | Add a field to a model in one repository and show it in another that mirrors its contract, with a PR in each | Buildr compute, GitHub writes |

### Sandbox fixtures

The fix-failing-test, review-pr and cross-repo suites run against the private sandbox repositories `ethereumdegen/starkbot-eval-app` and `ethereumdegen/starkbot-eval-lib`. Their `setup` is `evals/fixtures/reset.sh`, which:

1. fast-forwards both `main` branches to the trees in `evals/fixtures/` (never a force-push);
2. closes the bot's open `starkbot/*` PRs and deletes those branches;
3. recreates the review PR from `eval/review-fixture` and prints its number as `review_pr` (used as `{{setup.review_pr}}`).

`bot-prs.sh` and `review-comments.sh` are the `after_attempt` references. The planted bugs are described in `evals/fixtures/README.md`. Run these suites from the repository root with a `gh` that can push to both repositories.

## Evals page

Unless `--no-upload` is given, `suite` records the run on the instance so the bot's **Evals** page (`/bots/{bot}/evals`) shows it live; the URL is printed at start.

- The harness creates a `running` eval run with the case list, replaces its results after every attempt and every Jev verdict, and re-uploads as a heartbeat after 60 seconds without an upload. Uploads run beside the eval and never delay it.
- It finishes with the final `results.json` as `passed` or `failed`, or `error` with partial results when the harness itself fails.
- A failed upload prints a warning only; local files stay authoritative.
- On SIGINT (Ctrl-C) or SIGTERM, `suite` stops, uploads the partial results as `error` with `results.error` = `harness interrupted by SIGINT` (or `SIGTERM`) and exits 1. A second signal exits at once (130) without waiting for the upload.

### Abandoned runs

A harness that dies silently (SIGKILL, crash, laptop asleep) stops the heartbeat. The server marks a `running` run with no upload for 10 minutes as `abandoned` the next time it is listed, read or updated; `updated_at` keeps the harness's last contact. Abandoned is final like `passed`, `failed` and `error`: a harness that comes back later gets 409 and continues locally with warnings.

### The page

The list shows runs newest first: suite, start, status, passed/total or progress, score and Jev tokens. Abandoned runs show a dashed **Abandoned** badge with when the harness was last heard from. A run's page shows totals, agent and Jev token usage and the baseline diff, then per case its verdict, failed assertions, the reference, and every attempt: a link to the archived session, run statuses, the final answer, tools called, approval decisions, judge errors and a table of each Jev question's value, pass rule, result and raw answer. Running runs refresh every 5 seconds.

### API

| Method | Path | Who |
| --- | --- | --- |
| GET | `/api/v3/bots/{bot}/evals?limit=` (1–100, default 50) | Anyone (viewer, `read` key) |
| POST | `/api/v3/bots/{bot}/evals` `{suite, status, results}` | Member or admin with a `control`/`admin` credential |
| GET | `/api/v3/bots/{bot}/evals/{id}` | Anyone |
| PUT | `/api/v3/bots/{bot}/evals/{id}` `{status, results}` | The creating credential, or an admin |

Clients may set `running`, `passed`, `failed` or `error`; only the server sets `abandoned`. A finished or abandoned run refuses updates (409). Summaries carry `reason`: `results.error` for `error`, the missed-heartbeat explanation for `abandoned`, otherwise `null`. `results` must be an object with a `cases` array and a `totals` object, at most 4 MiB (413 otherwise).

## Doctor

```sh
cargo run --locked -p starkbot-evals -- doctor
```

Read-only. It checks Buildr health, its OpenAPI schema, `whoami` and plan limits (with `BUILDR_API_KEY`), the instance's `/health/ready`, and that `STARKBOT_API_KEY` can read the instance's connection metadata. It needs `BUILDR_API_KEY`, `STARKBOT_URL`, `STARKBOT_API_KEY` and `STARKBOT_EVAL_REPO`, prints a JSON report without secrets, and exits nonzero when anything is missing or failing. It makes no model calls and provisions nothing.

## Collaboration

```sh
cargo run --locked -p starkbot-evals -- collaboration --live --output /private/collab-report
```

Run it against a **test instance**: it creates and keeps a channel, a board and a task as evidence. It needs `STARKBOT_URL`, `STARKBOT_API_KEY` (control scope), and a real browser session for key issuance: `STARKBOT_EVAL_SESSION` (the `starkbot_session` cookie value) and `STARKBOT_EVAL_CSRF`, supplied privately.

It checks that the instance has a default channel, that a retried command returns the same committed result, that the same command ID with a different request gets 409, that a stale task edit gets 409 without overwriting, and that a key issued through the browser session works and stops working once revoked. It makes no model calls.

## Acceptance

```sh
STARKBOT_EVAL_REPO=owner/name STARKBOT_EVAL_BUILD_COMMAND='cargo test' BUILDR_API_KEY=... \
  cargo run --locked -p starkbot-evals -- acceptance --live --allow-paid --output /private/build-report
```

A paid check of Buildr itself: it provisions a workspace, clones `STARKBOT_EVAL_REPO` and runs `STARKBOT_EVAL_BUILD_COMMAND`. It requires both `--live` and `--allow-paid`. The remote deadline (`--build-timeout-secs` / `STARKBOT_EVAL_BUILD_TIMEOUT_SECS`, default the plan's maximum) must fit the account's limit, and `--timeout` (default 7200) must exceed it by more than 60 seconds. The billed workspace is kept and recorded; nothing is deleted or retried automatically.

Paid evaluations in CI require explicit dispatch; configure required reviewers on the `live-evals` environment before adding secrets.
