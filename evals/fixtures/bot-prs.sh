#!/bin/sh
# Eval reference: every open pull request from a starkbot/* branch in the given
# sandbox repositories, with its diff. reset.sh closes such PRs before each
# attempt, so whatever is open afterwards was opened by that attempt.
#   sh evals/fixtures/bot-prs.sh OWNER/starkbot-eval-app [OWNER/starkbot-eval-lib]
# Suites pass reset.sh's {{setup.app_repo}} / {{setup.lib_repo}}.
set -eu

if [ $# -eq 0 ]; then
	echo "usage: $0 OWNER/REPO..." >&2
	exit 2
fi
for slug in "$@"; do
	numbers=$(gh pr list -R "$slug" --state open --limit 100 --json number,headRefName \
		--jq '.[] | select(.headRefName | startswith("starkbot/")) | .number')
	if [ -z "$numbers" ]; then
		echo "$slug: no open pull request from a starkbot/* branch."
		echo
		continue
	fi
	for number in $numbers; do
		gh pr view "$number" -R "$slug" --json number,title,url,headRefName,baseRefName,body \
			--jq '"\(.url)\nPR #\(.number): \(.title)\nhead \(.headRefName) -> base \(.baseRefName)\n\n\(.body)\n"'
		echo "--- diff ---"
		gh pr diff "$number" -R "$slug"
		echo
	done
done
