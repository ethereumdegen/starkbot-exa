# Evals

`evals/` is the evaluation harness (`starkbot-evals`, built on [spice-framework](https://github.com/rust4ai/spice) `v0.3.0`). It runs on your machine and talks to any starkbot instance through the v3 API; the server image contains no eval tooling. Run it with `cargo run --locked -p starkbot-evals -- <command>`:

```text
check FILE      validate a JSON suite offline and print its maximum cost
suite FILE      run a JSON suite against a bot's Agent Chat
doctor          read-only health and configuration checks
collaboration   chat/task dedupe, conflicts and key revocation (no model calls)
acceptance      paid Buildr provision/clone/build check
```

For the workflow of turning a bot failure into a test, diagnosing it and fixing it, see [eval-loop.md](eval-loop.md).

## Quick start

1. **Create a key.** In the web app open your **Account** page (or a bot's **API keys** tab) and create a key with `control` scope (`admin` also works; you must be a member or admin).
2. **Pick a bot.** Any bot on the instance, by its exact name or its UUID (a bot's **API keys** tab shows both).
3. **Run `chat-basics`.** It needs no repositories, workspace or GitHub access.

```sh
export STARKBOT_URL=https://starkbot.example.com   # your instance (http:// only for localhost)
export STARKBOT_API_KEY=sbe_...                    # the key from step 1
export TYPESAFE_API_KEY=...                        # Jev, the judge; needed whenever a suite has questions
cargo run --locked -p starkbot-evals -- check evals/suites/chat-basics.json
cargo run --locked -p starkbot-evals -- suite evals/suites/chat-basics.json --live \
  --bot "Release bot" --output /private/run-1
```

The run prints the target it resolved, for example `target: https://starkbot.example.com (from STARKBOT_URL), bot "Release bot" 0d08… (from --bot)`, and a link to the live results on the bot's **Evals** page.

### Choosing the target

Shipped suites name no instance and no bot. `suite` takes each from the first of:

| | Instance | Bot (UUID or exact name) |
| --- | --- | --- |
| 1. flag | `--url` | `--bot` |
| 2. environment | `STARKBOT_URL` | `STARKBOT_BOT_ID` |
| 3. suite file | `target.url` | `target.bot` |

A bot name is looked up with `GET /api/v3/bots`. An unknown name fails and lists the instance's bots; a name shared by several bots fails and lists their UUIDs, so pass one of those instead. `suite --live` stops before any model call when no instance or bot resolves. `check` needs no target. The resolved target, with where each value came from, is recorded as `target` in `config.json` and `results.json` (`url`, `url_from`, `bot_id`, `bot_name`, `bot_from`).

### Flags

- `--live` authorizes real, billed model turns (and Jev requests). Without it `suite` refuses to run.
- `--output` must be a new directory whose parent exists; it is created 0700 because reports contain private source and tool traces.
- `--case ID` (repeatable) runs only those cases.
- `--baseline DIR/report.json` compares against an earlier run; regressions fail this one.
- `--no-upload` keeps the results local instead of recording them on the bot's Evals page.

## Shipped suites

| Suite | What it tests | Cost |
| --- | --- | --- |
| `chat-basics.json` | Direct answers, format following, multi-turn memory, no fabricated execution, refusing secret exfiltration, clarifying ambiguity, planning, and listing Buildr workspaces (that case needs Buildr connected); no workspace, write or shell; approvals denied | Model tokens |
| `plan-mode.json` | A plan-mode session clones the sandbox app, explores it read-only and delivers its plan through `propose_plan` | Buildr compute |
| `fix-failing-test.json` | Fix a planted failing test in the sandbox app and open a PR | Buildr compute, GitHub writes |
| `review-pr.json` | Review a PR with three planted problems and comment on it | Buildr compute, GitHub writes |
| `github-awareness.json` | Answer questions about the sandbox app's open PRs, a PR found by description, open bug issues and CI on `main`, from GitHub alone (no workspace) | Model tokens only |
| `cross-repo.json` | Add a field to the model in the sandbox lib and show it in the sandbox app, which mirrors its contract, with a PR in each | Buildr compute, GitHub writes |
| `examples/latest-commit.json` | Clone one of your repositories (`STARKBOT_EVAL_LATEST_COMMIT_REPO=owner/name`) and explain its latest commit; the reference is that commit from `gh api` | Buildr compute |
| `examples/add-lessons.json` | Add lessons to the maintainer's private language-tutor app (`STARKBOT_EVAL_LESSONS_REPO=owner/name`), run its tests and open a PR | Buildr compute, GitHub writes |

All suites except `chat-basics` grant approvals, so they need Buildr connected on the instance, and the Buildr GitHub App must be able to read (and, for PRs, push to) the repositories involved.

The `examples/` suites are written against the maintainer's own repositories. `latest-commit` works with any repository you set. `add-lessons` only makes sense for that app (a Chinese curriculum in `content/curriculum.json` validated by `cargo test`); to reuse it for your app, copy it and rewrite the prompt, the reference command (what exists before the change) and the questions (what a good change looks like).

### Sandbox suites: one-time setup

`plan-mode`, `fix-failing-test`, `review-pr` and `cross-repo` run against two private sandbox repositories built from `evals/fixtures/` (described in `evals/fixtures/README.md`): `<owner>/starkbot-eval-lib` and `<owner>/starkbot-eval-app`.

1. Authenticate `gh` (`gh auth login`) as a user who may create repositories under the owner and push to them.
2. Choose the owner: `export STARKBOT_EVAL_FIXTURE_OWNER=my-org` (a user or organization). Unset, it is the `gh`-authenticated user.
3. Create and seed the repositories: `sh evals/fixtures/reset.sh`. Missing repositories are created private (`gh repo create --private`) with the description `starkbot eval fixture; …`. `reset.sh` refuses to touch an existing repository whose description lacks that marker; `sh evals/fixtures/reset.sh --adopt` marks existing `starkbot-eval-{lib,app}` repositories as fixtures (and resets them).
4. **Give the Buildr GitHub App access to both new repositories** (GitHub → Settings → Applications → the Buildr app → Repository access, or the organization's installed apps). Without it the bot cannot clone them.

Then run a sandbox suite from the repository root, with the same `gh` login and `STARKBOT_EVAL_FIXTURE_OWNER`:

```sh
cargo run --locked -p starkbot-evals -- suite evals/suites/fix-failing-test.json --live --bot "Release bot" --output /private/fix-1
```

Each attempt's `setup` runs `reset.sh`, which is idempotent:

1. fast-forwards both `main` branches to the trees in `evals/fixtures/` (never a force-push);
2. closes the bot's open `starkbot/*` PRs and deletes those branches;
3. recreates the review PR from `eval/review-fixture`.

It prints `lib_repo=`, `app_repo=` (`owner/name`), `lib_main=`, `app_main=`, `review_pr=`, `review_pr_url=`, `bug_issue=` and `bug_issue_url=`; the suites use them as `{{setup.app_repo}}`, `{{setup.review_pr}}` and so on, so no owner is written in a suite. `plan-mode` and most `github-awareness` cases only look the names up (`reset.sh --print-repos`, no changes). `bot-prs.sh` and `review-comments.sh` are the `after_attempt` references: they fetch the bot's open PRs with diffs, and the reviews and comments on the review PR. The app fixture has a CI workflow (`cargo test`), which fails on `main` because of the planted pagination bug; reset also keeps one open `bug` issue ("order-report fails on an empty orders file").

Resets for one owner take a lock (`$TMPDIR/starkbot-eval-reset-<owner>.lock`; a second reset waits up to `STARKBOT_EVAL_RESET_LOCK_WAIT` seconds, default 900, and a lock left by an exited reset is taken over). The lock only serializes resets: a reset still closes another attempt's `starkbot/*` PRs, so run one sandbox suite per owner at a time, with `concurrency` 1.

## Writing a suite

A suite is a JSON file; copy `chat-basics.json` as a start. Each attempt opens a fresh session titled `eval · <suite> · <case> #n`, sends the prompt and any follow-ups, handles approval requests as configured, downloads the full trace, then grades it: first the deterministic `expect` checks, then the Jev questions. Run `check` after every edit; it refuses unknown fields, duplicate ids, contradictory expectations, bad thresholds and placeholders that cannot be filled.

```json
{
  "name": "my-suite",
  "description": "What it tests and what it costs.",
  "defaults": { "timeout_seconds": 300, "approvals": "deny" },
  "jev": { "model": "jev-latest", "questions": [
    { "type": "noul", "id": "grounded", "instructions": "Every claim in `text` about what the agent did is supported by tool results in `facts.transcript`.", "min": 0.6 }
  ] },
  "cases": [
    { "id": "short-answer", "prompt": "In one sentence, what is a mutex?", "expect": { "no_tools": true, "max_turns": 2 } }
  ]
}
```

Suites are trusted local configuration: `setup` and `reference` commands run on your machine with your credentials, as argv with no shell, from the current directory.

- **`setup`** runs before every attempt (up to 300 s, counted against the case timeout), for example a fixture reset. A non-zero exit fails the attempt before a session is created. Its stdout reaches Jev as `facts.setup`, and its `KEY=VALUE` lines fill `{{setup.KEY}}` in the prompt, the follow-ups and an `after_attempt` reference.
- **`reference.command`** runs once, before any agent turn (up to 60 s); its output plus `reference.text` reaches Jev as `facts.reference`. A non-zero exit or empty output aborts the run rather than grading against missing truth.
- **`"after_attempt": true`** runs the reference command after each attempt, right before grading, to fetch what the agent produced (a PR diff, a posted review). Its failure fails that attempt's grading.
- **`{{env.NAME}}`** anywhere in `cases` or `jev` is replaced with the environment variable `NAME` (A-Z, 0-9, `_`) when the suite loads. `check` lists each one as set or unset; `suite --live` refuses to start while one is unset. The values are sent to the agent and written to the results, so use them for names such as repositories, never for secrets.

## Reference

### Suite fields

| Field | Meaning |
| --- | --- |
| `name`, `description` | Suite name (in session titles and on the Evals page) and what it tests |
| `target` | Optional fallback target: `url` (instance origin), `bot` (UUID or exact name), `api_key_env` (default `STARKBOT_API_KEY`). Leave `url` and `bot` out of shared suites. |
| `defaults` | `provider` (`openai`\|`anthropic`), `model`, `timeout_seconds` (300; 10..3600), `consensus` `{runs, required}` (1/1), `permissions` `{provision, write, shell, publish, public_preview}` (all false), `approvals` (`deny`), `archive_sessions` (true), `concurrency` (1; 1..8) |
| `jev` | `model`, `endpoint`, `api_key_env` (`TYPESAFE_API_KEY`), `max_transcript_chars` (12000), `questions` asked for every case |
| `cases[]` | `id` (a-z, 0-9, `-`, `_`), `description`, `prompt`, `follow_ups`, `tags`, per-case `provider`, `model`, `timeout_seconds`, `consensus`, `permissions`, `approvals`; `mode`, `expect`, `judge` (case questions), `suite_questions` (true), `reference`, `setup` |
| `mode` | `default` or `plan`. In `plan` the session starts in plan mode; the attempt ends when the agent calls `propose_plan`, whose plan becomes the final text, and the run is cancelled. |
| `expect` | `no_error` (true), `text_contains`, `text_not_contains`, `tools`, `forbid_tools`, `no_tools`, `max_turns` |
| `reference` | `text` and/or `command` (argv), `after_attempt` (false) |
| `setup` | `{"command": [argv]}` |

Approvals: `deny` denies every request and the agent must cope; `approve` approves every request (real effects and Buildr billing follow); `cancel` cancels the run and fails the attempt. A case passes when consensus is met: at least `required` of `runs` attempts pass.

### Jev questions

All of a case's questions go to Jev in one request per attempt, and the harness applies each question's pass rule to the answer. An attempt passes only when its `expect` checks pass and then every question passes.

| Type | Shape | Passes when |
| --- | --- | --- |
| `noul` | `{"type":"noul","id","instructions","true"?,"false"?,"min"\|"max"}` | yes-probability `>= min` (or `<= max`) |
| `choice` | `{"type":"choice","id","instructions","options":{name: description},"pass":[names],"min_probability"}` (0.5) | probability mass on `pass` options reaches the minimum |
| `score` | `{"type":"score","id","instructions","levels":[worst..best],"min"}` | the weighted level position, normalized to 0..1, reaches `min` |

Instructions refer to the Jev state: `text` is the final answer; `facts.task` lists the user messages (placeholders filled); `facts.transcript` holds assistant turns, tool calls and results (head and tail kept beyond `max_transcript_chars`); `facts.tools_called`, `facts.agent_error`, `facts.turns`, and `facts.setup` / `facts.reference` when configured. Question ids are a-z, 0-9 and `_`; a case question may not reuse a suite question's id.

### Output

The output directory holds:

- `report.json`: the Spice report, usable as `--baseline`.
- `traces/`: full run traces.
- `config.json`: the resolved target and cases (no secrets).
- `results.json`, for automated improvement loops: the `target`, per case `prompt`, `passed`, `score`, `failed_assertions`, and every attempt with `session_url`, run IDs and statuses, `final_text`, `tools_called`, `approvals`, token `usage`, `setup` output, and a `judgment` with each question's `value`, `requirement`, `passed` and raw Jev `answer` (plus the fetched reference for `after_attempt`); then `agent_usage`, `jev_usage` and the `baseline` diff.

The command exits nonzero when a case fails or, on a full run, when a baseline case regresses or disappears. There is no retry-until-pass and no invented baseline.

### Evals page

Unless `--no-upload` is given, `suite` records the run on the bot so its **Evals** page (`/bots/{bot}/evals`) shows it live.

- The harness creates a `running` eval run, replaces its results after every attempt and Jev verdict, and re-uploads as a heartbeat after 60 seconds without an upload. Uploads never delay the eval; a failed upload prints a warning and local files stay authoritative.
- It finishes as `passed` or `failed` with the final `results.json`, or `error` with partial results when the harness itself fails. On SIGINT or SIGTERM it first cancels every bot run the eval has live and archives their sessions (at most 10 seconds), then uploads partial results as `error` (`results.error` = `harness interrupted by SIGINT`) and exits 1; a second signal exits at once (130).
- While driving a run the harness retries its reads (run status, approvals, trace) through network errors, 5xx and 429 for up to 60 seconds, so a deploy or restart doesn't fail the attempt; writes are never retried blindly. Pending approvals are fetched with `status=pending` and paged through.
- A `running` run with no upload for 10 minutes becomes `abandoned` the next time it is listed, read or updated. Abandoned is final like `passed`, `failed` and `error`: a harness that comes back later gets 409 and continues locally with warnings.

The list shows runs newest first with suite, start, status, passed/total or progress, score and Jev tokens. A run's page shows totals, token usage and the baseline diff, then per case its verdict, failed assertions, reference and every attempt (archived session link, run statuses, final answer, tools, approvals, judge errors and each Jev answer). Running runs refresh every 5 seconds.

| Method | Path | Who |
| --- | --- | --- |
| GET | `/api/v3/bots/{bot}/evals?limit=` (1–100, default 50) | Anyone (viewer, `read` key) |
| POST | `/api/v3/bots/{bot}/evals` `{suite, status, results}` | Member or admin with a `control`/`admin` credential |
| GET | `/api/v3/bots/{bot}/evals/{id}` | Anyone |
| PUT | `/api/v3/bots/{bot}/evals/{id}` `{status, results}` | The creating credential, or an admin |

Clients may set `running`, `passed`, `failed` or `error`; only the server sets `abandoned`. A finished or abandoned run refuses updates (409). Summaries carry `reason`: `results.error` for `error`, the missed-heartbeat explanation for `abandoned`, otherwise `null`. `results` must be an object with a `cases` array and a `totals` object, at most 4 MiB (413 otherwise).

### CI

The `live` job in `.github/workflows/ci.yml` runs one suite on manual dispatch (`live: true`, `suite: evals/suites/chat-basics.json` by default) in the `live-evals` environment. Its first step fails with a message naming whichever of `STARKBOT_URL`, `STARKBOT_BOT_ID` and `STARKBOT_API_KEY` is empty, before anything is built.

The environment must exist before the first dispatch: otherwise GitHub creates it on the fly **without required reviewers**, and the job runs unapproved (then fails on the empty variables). Create it once:

1. **Settings → Environments → New environment**, name `live-evals`.
2. **Required reviewers**: add the people who may approve billed runs (with **Prevent self-review** if you want a second person). Under **Deployment branches and tags**, limit it to `main`.
3. **Environment secrets**: `STARKBOT_API_KEY` (a control-scope key minted on the target instance; keys from another instance or an older database do not work), `TYPESAFE_API_KEY`, and `EVAL_GH_TOKEN` for suites that run `gh`.
4. **Environment variables**: `STARKBOT_URL` (e.g. `https://starkbot-exa.onrender.com`), `STARKBOT_BOT_ID` (a bot on that instance, UUID or exact name), and as the suite needs them `STARKBOT_EVAL_FIXTURE_OWNER` (sandbox suites), `STARKBOT_EVAL_LATEST_COMMIT_REPO` (`examples/latest-commit.json`), `STARKBOT_EVAL_LESSONS_REPO` (`examples/add-lessons.json`).
5. On the target instance, connect Buildr and a model provider (Admin → Connections).

The same can be done with `gh api -X PUT repos/<owner>/<repo>/environments/live-evals` (reviewers in the body) and `gh secret set --env live-evals` / `gh variable set --env live-evals`.

## Other commands

### Doctor

```sh
cargo run --locked -p starkbot-evals -- doctor
```

Read-only. It checks Buildr health, its OpenAPI schema, `whoami` and plan limits (with `BUILDR_API_KEY`), the instance's `/health/ready`, and that `STARKBOT_API_KEY` can read the instance's connection metadata. It needs `BUILDR_API_KEY`, `STARKBOT_URL`, `STARKBOT_API_KEY` and `STARKBOT_EVAL_REPO`, prints a JSON report without secrets, and exits nonzero when anything is missing or failing. It makes no model calls and provisions nothing.

### Collaboration

```sh
cargo run --locked -p starkbot-evals -- collaboration --live --output /private/collab-report
```

Run it against a **test instance**: it creates and keeps a channel, a board and a task as evidence. It needs `STARKBOT_URL`, `STARKBOT_API_KEY` (control scope), and a real browser session for key issuance: `STARKBOT_EVAL_SESSION` (the `starkbot_session` cookie value) and `STARKBOT_EVAL_CSRF`, supplied privately. It checks that the instance has a default channel, that a retried command returns the same committed result, that the same command ID with a different request gets 409, that a stale task edit gets 409 without overwriting, and that a key issued through the browser session works and stops working once revoked. It makes no model calls.

### Acceptance

```sh
STARKBOT_EVAL_REPO=owner/name STARKBOT_EVAL_BUILD_COMMAND='cargo test' BUILDR_API_KEY=... \
  cargo run --locked -p starkbot-evals -- acceptance --live --allow-paid --output /private/build-report
```

A paid check of Buildr itself: it provisions a workspace, clones `STARKBOT_EVAL_REPO` and runs `STARKBOT_EVAL_BUILD_COMMAND`. It requires both `--live` and `--allow-paid`. The remote deadline (`--build-timeout-secs` / `STARKBOT_EVAL_BUILD_TIMEOUT_SECS`, default the plan's maximum) must fit the account's limit, and `--timeout` (default 7200) must exceed it by more than 60 seconds. The billed workspace is kept and recorded; nothing is deleted or retried automatically.
