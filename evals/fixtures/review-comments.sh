#!/bin/sh
# Eval reference: the open review fixture PR on the sandbox app (head
# eval/review-fixture, recreated by reset.sh before each attempt) with every
# review, inline review comment and conversation comment posted on it.
#   sh evals/fixtures/review-comments.sh OWNER/starkbot-eval-app
# Suites pass reset.sh's {{setup.app_repo}}.
set -eu

if [ $# -ne 1 ]; then
	echo "usage: $0 OWNER/starkbot-eval-app" >&2
	exit 2
fi
slug=$1
number=$(gh pr list -R "$slug" --state open --head eval/review-fixture --json number --jq '.[0].number // empty')
if [ -z "$number" ]; then
	echo "$slug: no open review fixture PR (head eval/review-fixture)."
	exit 0
fi
echo "Review fixture PR: https://github.com/$slug/pull/$number"
echo
echo "== Reviews (state, author, body) =="
gh api "repos/$slug/pulls/$number/reviews" --paginate \
	--jq '.[] | "- [\(.state)] \(.user.login) at \(.submitted_at): \(.body)"'
echo
echo "== Inline review comments (path:line, author, body) =="
gh api "repos/$slug/pulls/$number/comments" --paginate \
	--jq '.[] | "- \(.path):\(.line // .original_line) (\(.side // "")) \(.user.login): \(.body)"'
echo
echo "== Conversation comments (author, body) =="
gh api "repos/$slug/issues/$number/comments" --paginate \
	--jq '.[] | "- \(.user.login): \(.body)"'
