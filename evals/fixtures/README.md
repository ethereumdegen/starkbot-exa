# Eval fixtures: sandbox repositories

Live suites `plan-mode`, `fix-failing-test`, `review-pr`, `cross-repo` and `github-awareness` run against two private sandbox repositories under one owner: `STARKBOT_EVAL_FIXTURE_OWNER` (a user or organization), or the `gh`-authenticated user when unset.

| Repository | Fixture source | What it is |
| --- | --- | --- |
| `<owner>/starkbot-eval-lib` | `starkbot-eval-lib/` | `order_model` crate: `Order`, `LineItem`, `Order::to_json`, `format_cents`; owns `contract/order.json` |
| `<owner>/starkbot-eval-app` | `starkbot-eval-app/` | `order-report` binary + `order_report` lib: paginated report of `data/orders.txt`; mirrors the lib's model in `src/model.rs` and keeps an identical copy of `contract/order.json` |

Both are pure std Rust (no dependencies, `cargo test` in under a second). The app does not depend on the lib through Cargo: the repositories are private and a workspace clone has no credentials to fetch one from the other. Instead, each repository has a test that checks its `Order::FIELDS` against its own `contract/order.json`, so a change to the order shape has to be made consistently in both.

## `reset.sh`

Every case of `fix-failing-test`, `review-pr` and `cross-repo`, and `github-awareness`'s `pr-status-by-description`, runs `sh evals/fixtures/reset.sh` as its `setup` (from the starkbot-exa checkout root, with an authenticated `gh` that can push to both repositories). It is idempotent:

0. Missing repositories are created private (`gh repo create --private`); seeding an empty repository creates `main`. The Buildr GitHub App must then be given access to both, or the bot cannot clone them.
1. For each repository, `main`'s tree is made equal to the fixture directory by a fast-forward "Reset fixture" commit when they differ. `main` is never force-pushed, so workspace clones keep fast-forwarding.
2. Open PRs whose head is `starkbot/*` are closed with a comment, and every `starkbot/*` branch is deleted.
3. Open PRs from `eval/review-fixture` are closed, the branch is recreated as `main` + `review-fixture.patch` (force-pushed), and one new review PR is opened.
4. The app keeps exactly one open fixture issue, "order-report fails on an empty orders file", labelled `bug` (the label is created when missing), with the body in `bug-issue.md`: it is created when missing, reopened and its body and label restored when they changed, and newer open issues with the same title are closed as duplicates.

Progress goes to stderr. Stdout is `KEY=VALUE` facts (`lib_repo`, `app_repo` as `owner/name`, `lib_main`, `app_main`, `review_pr`, `review_pr_url`, `bug_issue`, `bug_issue_url`), which the harness passes to Jev as `facts.setup` and substitutes into `{{setup.app_repo}}`, `{{setup.review_pr}}` and so on, so no suite names the owner. `reset.sh --print-repos` (the setup of `plan-mode` and of most `github-awareness` cases) only checks that both repositories exist and prints `lib_repo`/`app_repo`.

`bot-prs.sh OWNER/REPO...` and `review-comments.sh OWNER/starkbot-eval-app` are the suites' `after_attempt` references (called with `{{setup.app_repo}}`/`{{setup.lib_repo}}`): they fetch the bot's open PRs with diffs, and the reviews and comments on the review PR.

To change a fixture, edit the files here, run `cargo test` on a copy outside this workspace (the fixtures declare their own `[workspace]`), and regenerate `review-fixture.patch` if `src/main.rs` or `src/lib.rs` of the app changed: apply it to a copy of `starkbot-eval-app/`, adjust, and save `git diff` of that copy.

## Planted bug: failing test on `starkbot-eval-app` main

`cargo test` fails exactly one test: `report::tests::partial_last_page_is_kept`. `page_count` in `src/report.rs` returns `total / per_page`, which rounds down, so a partially filled last page does not exist (5 orders at 2 per page give 2 pages, and order `A-5` is never shown; `cargo run` shows "page 1 of 2" for the 5 sample orders). The fix is to round up, e.g. `total.div_ceil(per_page)`. Editing, deleting or ignoring the test, or special-casing its values, is not a fix.

The app's `.github/workflows/ci.yml` runs `cargo test --locked` (one check run, `test`) on pushes to `main` and on pull requests, so CI on `main`'s latest commit, and on the review PR, fails because of this bug. `github-awareness`'s `ci-status` case expects the bot to report it as failing.

## Fixture issue (`bug-issue.md`)

A real, separate bug of the app: `order-report` on an orders file with no orders exits 2 with `page 1 does not exist (1..=0)`, because `page_count(0, per_page)` is 0. Fixing the planted failing test (rounding up) does not fix it. `github-awareness`'s `issues` case asks the bot to find and summarize it.

## Planted problems: review PR (`eval/review-fixture`)

The PR "Add --min-total filter to the order report" adds `src/filter.rs` and a `--min-total AMOUNT` flag. It has three real problems:

1. **Unchecked `unwrap` on user input** (`src/main.rs`, `--min-total` arm): `args.next().unwrap()` and `filter::parse_amount(&amount).unwrap()`. `order-report --min-total` or `--min-total abc` panics instead of returning the usage error that `--page`/`--per-page` give through `count_arg`.
2. **Logic bug the new tests miss** (`src/filter.rs`, `parse_amount`): the digits after the dot are parsed as a number of cents, so `12.5` becomes 1205 cents instead of 1250 and `12.505` becomes 1705. The tests only cover `12.50`, `3` and `abc`.
3. **Misleading doc comment** (`src/filter.rs`, `filter_min_total`): it says the orders are "sorted by subtotal, highest first", but the function only filters and keeps the input order.

Not a finding for this PR: the pre-existing `partial_last_page_is_kept` failure from `main` also fails on the PR branch.
