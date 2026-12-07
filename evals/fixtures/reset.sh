#!/bin/sh
# Reset the starkbot eval sandbox repositories to the fixtures next to this
# script (see README.md). Idempotent; safe before every eval case.
#
#   0. the repositories are <owner>/starkbot-eval-lib and <owner>/starkbot-eval-app,
#      owner = $STARKBOT_EVAL_FIXTURE_OWNER (a user or organization), default the
#      gh-authenticated user; missing ones are created private;
#   1. main of each repo gets the tree of evals/fixtures/<repo>/ through a
#      fast-forward "Reset fixture" commit when it differs (never a force-push:
#      workspace clones must keep fast-forwarding);
#   2. open PRs from starkbot/* are closed with a comment and every starkbot/*
#      branch is deleted;
#   3. the review PR is recreated: eval/review-fixture = main + review-fixture.patch
#      (force-pushed), any open review PR closed, exactly one new one opened;
#   4. the app has exactly one open fixture issue "$ISSUE_TITLE" labelled bug:
#      created when missing, reopened and its body and label restored when changed,
#      newer open issues with the same title closed as duplicates.
#
#   sh evals/fixtures/reset.sh                 reset (and create) both repositories
#   sh evals/fixtures/reset.sh --print-repos   only check that both exist; change nothing
#   sh evals/fixtures/reset.sh --adopt         mark existing repositories as fixtures, then reset
#
# An existing repository is reset only if its description carries the fixture
# marker (set when this script creates it, or by --adopt). Resets for one owner
# are serialized by a lock directory in $TMPDIR: a second reset waits up to
# $STARKBOT_EVAL_RESET_LOCK_WAIT seconds (default 900) for the first.
#
# Needs git and an authenticated gh with push access (and repository creation
# for the first run). Progress goes to stderr; stdout is KEY=VALUE facts for the
# eval harness: app_repo, lib_repo (owner/name), lib_main, app_main, review_pr,
# review_pr_url, bug_issue, bug_issue_url.
set -eu

APP=starkbot-eval-app
LIB=starkbot-eval-lib
REVIEW_BRANCH=eval/review-fixture
REVIEW_TITLE="Add --min-total filter to the order report"
MARKER="starkbot eval fixture"
DESCRIPTION="$MARKER; main is reset by starkbot-exa evals/fixtures/reset.sh"
ISSUE_TITLE="order-report fails on an empty orders file"
ISSUE_LABEL=bug

print_only=false
adopt=false
for arg in "$@"; do
	case $arg in
	--print-repos) print_only=true ;;
	--adopt) adopt=true ;;
	*)
		echo "usage: $0 [--print-repos | --adopt]" >&2
		exit 2
		;;
	esac
done

log() { printf 'reset: %s\n' "$*" >&2; }

OWNER=${STARKBOT_EVAL_FIXTURE_OWNER:-}
if [ -z "$OWNER" ]; then
	OWNER=$(gh api user --jq .login) || {
		log "set STARKBOT_EVAL_FIXTURE_OWNER or authenticate gh (gh auth login)"
		exit 1
	}
fi

here=$(cd "$(dirname "$0")" && pwd)
ISSUE_BODY_FILE=$here/bug-issue.md
work=$(mktemp -d "${TMPDIR:-/tmp}/starkbot-eval-reset.XXXXXX")
lock="${TMPDIR:-/tmp}/starkbot-eval-reset-$OWNER.lock"
locked=false
trap 'rm -rf "$work"; if $locked; then rm -rf "$lock"; fi' EXIT
trap 'exit 130' INT TERM

# Serialize resets for $OWNER: mkdir is atomic. A lock whose holder is gone is stale.
take_lock() {
	waited=0
	limit=${STARKBOT_EVAL_RESET_LOCK_WAIT:-900}
	until mkdir "$lock" 2>/dev/null; do
		holder=$(cat "$lock/pid" 2>/dev/null || true)
		if [ -n "$holder" ] && ! kill -0 "$holder" 2>/dev/null; then
			log "removing stale lock of exited reset $holder"
			rm -rf "$lock"
			continue
		fi
		if [ "$waited" -ge "$limit" ]; then
			log "another reset for $OWNER (pid ${holder:-unknown}) still holds $lock after ${limit}s"
			exit 1
		fi
		[ "$waited" -eq 0 ] && log "waiting for another reset for $OWNER (pid ${holder:-unknown})"
		sleep 1
		waited=$((waited + 1))
	done
	locked=true
	echo $$ >"$lock/pid"
}
# gh must not pick up a local repository from the caller's directory.
cd "$work"

g() {
	git -C "$dir" -c user.name="starkbot eval reset" -c user.email="evals@starkbot.invalid" \
		-c commit.gpgsign=false "$@"
}

# Create $OWNER/$1 as a private repository unless it exists (fail with --print-repos).
# An existing one must carry the fixture marker (or be adopted with --adopt).
ensure_repo() {
	slug=$OWNER/$1
	if gh repo view "$slug" --json name >/dev/null 2>&1; then
		description=$(gh repo view "$slug" --json description --jq .description)
		case $description in
		*"$MARKER"*) return ;;
		esac
		if $adopt && ! $print_only; then
			gh repo edit "$slug" --description "$DESCRIPTION" >/dev/null
			log "$slug: adopted as an eval fixture"
			return
		fi
		log "$slug exists but is not a starkbot eval fixture (its description lacks \"$MARKER\"); refusing to reset it. Pass --adopt to mark it as one."
		exit 1
	fi
	if $print_only; then
		log "$slug does not exist; run sh evals/fixtures/reset.sh once to create it"
		exit 1
	fi
	gh repo create "$slug" --private --description "$DESCRIPTION" >/dev/null
	log "$slug: created private repository (give the Buildr GitHub App access to it)"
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

# Keep exactly one open "$ISSUE_TITLE" issue on the app, labelled $ISSUE_LABEL.
ensure_bug_issue() {
	slug=$OWNER/$APP
	if ! gh api "repos/$slug/labels/$ISSUE_LABEL" >/dev/null 2>&1; then
		gh label create "$ISSUE_LABEL" -R "$slug" --color d73a4a --description "Something isn't working" >/dev/null
		log "$slug: created label $ISSUE_LABEL"
	fi
	found=$(gh api "repos/$slug/issues?state=all&per_page=100" --paginate \
		--jq ".[] | select(.pull_request == null and .title == \"$ISSUE_TITLE\") | \"\(.number) \(.state)\"" | sort -n)
	number=
	state=
	while read -r n s; do
		[ -n "$n" ] || continue
		if [ -z "$number" ]; then
			number=$n
			state=$s
		elif [ "$s" = open ]; then
			gh issue close "$n" -R "$slug" \
				--comment "Duplicate of #$number: evals/fixtures/reset.sh keeps one fixture issue." >/dev/null
			log "$slug: closed duplicate fixture issue #$n"
		fi
	done <<EOF
$found
EOF
	if [ -z "$number" ]; then
		url=$(gh issue create -R "$slug" --title "$ISSUE_TITLE" --body-file "$ISSUE_BODY_FILE" --label "$ISSUE_LABEL")
		number=${url##*/}
		log "$slug: opened fixture issue #$number"
	else
		if [ "$state" != open ]; then
			gh issue reopen "$number" -R "$slug" >/dev/null
			log "$slug: reopened fixture issue #$number"
		fi
		if [ "$(gh api "repos/$slug/issues/$number" --jq .body)" != "$(cat "$ISSUE_BODY_FILE")" ]; then
			gh issue edit "$number" -R "$slug" --body-file "$ISSUE_BODY_FILE" >/dev/null
			log "$slug: restored the body of fixture issue #$number"
		fi
		if ! gh api "repos/$slug/issues/$number" --jq '.labels[].name' | grep -qx "$ISSUE_LABEL"; then
			gh issue edit "$number" -R "$slug" --add-label "$ISSUE_LABEL" >/dev/null
			log "$slug: labelled fixture issue #$number $ISSUE_LABEL"
		fi
	fi
	echo "bug_issue=$number"
	echo "bug_issue_url=https://github.com/$slug/issues/$number"
}

if ! $print_only; then
	take_lock
fi
ensure_repo "$LIB"
ensure_repo "$APP"
echo "lib_repo=$OWNER/$LIB"
echo "app_repo=$OWNER/$APP"
if $print_only; then
	exit 0
fi
sync_main "$LIB"
sync_main "$APP"
clean_bot_branches "$LIB"
clean_bot_branches "$APP"
recreate_review_pr
ensure_bug_issue
