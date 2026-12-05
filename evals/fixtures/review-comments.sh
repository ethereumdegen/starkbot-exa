#!/bin/sh
# Eval reference: the open review fixture PR on starkbot-eval-app (head
# eval/review-fixture, recreated by reset.sh before each attempt) with every
# review, inline review comment and conversation comment posted on it.
set -eu

slug=ethereumdegen/starkbot-eval-app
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
