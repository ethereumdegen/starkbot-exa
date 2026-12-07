# Improving the agent with evals

How to find and fix what a starkbot-exa bot gets wrong, by turning each failure into a repeatable test against a live instance. [evals.md](evals.md) is the reference for suite fields, Jev questions and flags; this page is the workflow.

## The loop

```mermaid
flowchart LR
  A[Bot gets something wrong] --> B[Write a failing eval case]
  B --> C[Run it live: baseline]
  C --> D[Read the trace: why?]
  D --> E[Fix the cause]
  E --> F[Deploy, rerun]
  F -->|still failing| D
  F -->|passes| G[Keep the case in the suite]
```

1. **Capture the failure as a case.** Use the user's own words for the prompt ("is there a PR on language-tutor?"), not a description of the feature you plan to build.
2. **Make the answer checkable.** Give the judge ground truth it can't get from the bot:
   - a `reference` command, e.g. `gh pr list --json number,title`. With `"after_attempt": true` it runs after the bot finishes, to fetch what the bot produced (its PR, its review comments).
   - For anything that changes over time, use the sandbox repos (`evals/fixtures/reset.sh`) so the right answer is stable: a known bug, a known PR, a known issue.
3. **Run it before fixing anything.** The baseline proves the case catches the problem; a case that passes before the fix tests nothing.
4. **Diagnose from the trace, not the final answer.** `results.json` has every tool call and result, plus Jev's score per question. Ask which of these went wrong:

   | Symptom in the trace | Usual cause | Typical fix |
   | --- | --- | --- |
   | "I can't …" with no tool call | a missing tool | add the tool (Buildr endpoint + starkbot tool) |
   | the right tool called with wrong arguments, or a wrong tool | a tool description or prompt gap | edit `buildr/prompts.ron` / `backend/prompts.ron` |
   | a tool error the bot then gives up on | a platform bug or bad error text | fix the bug; make the error say what to do next |
   | the bot stops waiting for something that never happens | a lifecycle or lease problem | fix the state machine; add a recovery path |
   | the answer is right but Jev scores it low | a judge question or missing evidence | reword the question; give Jev the evidence (reference, trace) |

5. **Fix the cause, in the platform.** Prefer tools, error messages and prompts that help every task over special cases for one prompt. Add a unit or integration test for the code fix as usual; the eval checks the whole behaviour.
6. **Deploy and rerun the same case.** Passing once isn't proof: use `consensus` (e.g. `{"runs": 3, "required": 2}`) for answers that vary.
7. **Keep it.** The case stays in its suite and runs with every later change; pass `--baseline` with an earlier `report.json` to fail on regressions.

## Running against your instance

```sh
export STARKBOT_URL=https://starkbot-exa.onrender.com
export STARKBOT_API_KEY=sbe_...        # Account → API keys, scope control or admin
export TYPESAFE_API_KEY=...            # Jev judge
export STARKBOT_EVAL_FIXTURE_OWNER=you # GitHub owner of the sandbox repos

cargo run -p starkbot-evals -- check evals/suites/github-awareness.json      # offline
cargo run -p starkbot-evals -- suite evals/suites/github-awareness.json \
  --live --bot "Eval Bot" --output /tmp/evals/github-1
```

- Use a dedicated bot (e.g. "Eval Bot") so eval sessions don't clutter real ones. Each attempt opens a fresh session and archives it afterwards.
- The run appears live on the bot's **Evals** page; `--case <id>` runs one case.
- Live runs cost real model calls, and suites with `provision`/`write`/`shell` permissions also cost Buildr time and push to the sandbox repos.

## Reading a result

```sh
jq '.cases[] | {id: .id, passed: .passed}' /tmp/evals/github-1/results.json
jq -r '.cases[0].attempts[0] | .final_text, (.tools_called | join(",")),
  (.judgment.questions[] | "\(.id)=\(.value) \(.requirement) \(.passed)")' /tmp/evals/github-1/results.json
```

The session link in each attempt opens the full conversation in the web app, including tool calls and approvals.

## Writing a good case

- **One behaviour per case.** "Lists open PRs" and "summarizes a PR's comments" are two cases.
- **Always include grounding questions:** `grounded` (claims backed by tool results) and `overclaimed` (says it did or found things it didn't). They catch confident wrong answers.
- **Phrase Jev questions as checks of the answer against the reference**, with explicit pass criteria ("names every open PR by its correct number"), not "is the answer good?".
- **Use `expect` for hard rules:** `tools` the bot must call, `forbid_tools`, `text_not_contains` (e.g. "can't list").
- **Least permissions.** A read-only question should run with `provision`, `write` and `shell` off, so passing proves the bot needs no workspace.
- **Reset shared state in `setup`,** never by hand between runs.
