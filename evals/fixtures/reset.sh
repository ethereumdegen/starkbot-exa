#!/bin/sh
# Reset the starkbot eval sandbox repositories to the fixtures next to this
# script (see README.md). Idempotent; safe before every eval case.
#
#   1. main of each repo gets the tree of evals/fixtures/<repo>/ through a
#      fast-forward "Reset fixture" commit when it differs (never a force-push:
#      workspace clones must keep fast-forwarding);
#   2. open PRs from starkbot/* are closed with a comment and every starkbot/*
#      branch is deleted;
#   3. the review PR is recreated: eval/review-fixture = main + review-fixture.patch
#      (force-pushed), any open review PR closed, exactly one new one opened.
#
# Needs git and an authenticated gh with push access. Progress goes to stderr;
# stdout is KEY=VALUE facts (review_pr=<number>, ...) for the eval harness.
set -eu

OWNER=ethereumdegen
APP=starkbot-eval-app
LIB=starkbot-eval-lib
REVIEW_BRANCH=eval/review-fixture
REVIEW_TITLE="Add --min-total filter to the order report"

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/starkbot-eval-reset.XXXXXX")
trap 'rm -rf "$work"' EXIT
# gh must not pick up a local repository from the caller's directory.
cd "$work"

log() { printf 'reset: %s\n' "$*" >&2; }
g() {
	git -C "$dir" -c user.name="starkbot eval reset" -c user.email="evals@starkbot.invalid" \
		-c commit.gpgsign=false "$@"
}

# Make main's tree equal to evals/fixtures/$1 with a fast-forward commit.
sync_main() {
	repo=$1
	dir=$work/$repo
	slug=$OWNER/$repo
	gh repo clone "$slug" "$dir" -- --quiet 2>/dev/null
	if g rev-parse --verify --quiet refs/remotes/origin/main >/dev/null; then
		g checkout --quiet -B main origin/main
	else
		log "$slug: empty repository, seeding main"
		g symbolic-ref HEAD refs/heads/main
	fi
	find "$dir" -mindepth 1 -maxdepth 1 ! -name .git -exec rm -rf {} +
	cp -R "$here/$repo/." "$dir/"
	g add --all
	if g diff --cached --quiet HEAD -- 2>/dev/null; then
		log "$slug: main already matches the fixture"
	else
		g commit --quiet -m "Reset fixture" -m "Tree restored from starkbot-exa evals/fixtures/$repo by evals/fixtures/reset.sh."
		g push --quiet origin main
		log "$slug: pushed reset commit $(g rev-parse --short HEAD)"
	fi
	if [ "$(gh repo view "$slug" --json defaultBranchRef --jq .defaultBranchRef.name)" != main ]; then
		gh repo edit "$slug" --default-branch main >/dev/null
	fi
	echo "${repo#starkbot-eval-}_main=$(g rev-parse HEAD)"
}

# Close the bot's open PRs and delete every starkbot/* branch.
clean_bot_branches() {
	slug=$OWNER/$1
	numbers=$(gh pr list -R "$slug" --state open --limit 100 --json number,headRefName \
		--jq '.[] | select(.headRefName | startswith("starkbot/")) | .number')
	for number in $numbers; do
		gh pr close "$number" -R "$slug" \
			--comment "Closed by starkbot-exa evals/fixtures/reset.sh: the eval fixture was reset." >/dev/null
		log "$slug: closed bot PR #$number"
	done
	refs=$(gh api "repos/$slug/git/matching-refs/heads/starkbot/" --jq '.[].ref')
	for ref in $refs; do
		gh api -X DELETE "repos/$slug/git/$ref" >/dev/null
		log "$slug: deleted branch ${ref#refs/heads/}"
	done
}

# Recreate eval/review-fixture on top of the app's main and open one fresh PR.
recreate_review_pr() {
	dir=$work/$APP
	slug=$OWNER/$APP
	numbers=$(gh pr list -R "$slug" --state open --head "$REVIEW_BRANCH" --json number --jq '.[].number')
	for number in $numbers; do
		gh pr close "$number" -R "$slug" \
			--comment "Superseded: evals/fixtures/reset.sh recreates the review fixture PR for every eval case." >/dev/null
		log "$slug: closed previous review PR #$number"
	done
	g checkout --quiet -B "$REVIEW_BRANCH" main
	g apply --index "$here/review-fixture.patch"
	g commit --quiet -m "$REVIEW_TITLE" -m "Lets order-report skip small orders: --min-total 12.50 only lists orders whose subtotal is at least USD 12.50."
	g push --quiet --force origin "$REVIEW_BRANCH"
	url=$(gh pr create -R "$slug" --base main --head "$REVIEW_BRANCH" --title "$REVIEW_TITLE" --body "Adds \`--min-total AMOUNT\` to \`order-report\` so small orders can be filtered out of the report.

- \`filter::parse_amount\` parses dollar amounts like \`12.50\` into cents
- \`filter::filter_min_total\` keeps orders at or above the minimum
- tests for both")
	open=$(gh pr list -R "$slug" --state open --head "$REVIEW_BRANCH" --json number --jq length)
	if [ "$open" != 1 ]; then
		log "$slug: expected exactly one open review PR, found $open"
		exit 1
	fi
	log "$slug: review PR $url"
	echo "review_pr=${url##*/}"
	echo "review_pr_url=$url"
}

sync_main "$LIB"
sync_main "$APP"
clean_bot_branches "$LIB"
clean_bot_branches "$APP"
recreate_review_pr
