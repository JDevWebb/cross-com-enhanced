#!/usr/bin/env bash
# Makes a release from main, start to finish, on the machine with the release key:
#
#   scripts/release.sh 0.1.0
#
#   1. checks main is clean, up to date with GitHub, that nothing private is in any commit
#      (check-clean.sh --history), and that CI passed on it (pushing main first, and waiting for
#      CI, when it's ahead); CI doesn't run again for the version commits below, nor for release
#      notes;
#   2. sets release.toml's version to 0.1.0 (dropping -dev), commits, and tags v0.1.0;
#   3. pushes main and that one tag (never --tags: other local tags stay local);
#   4. waits for the release workflow to build the draft;
#   5. runs sign-release.sh, which checks the downloads and asks once before signing with the
#      key, then publishes;
#   6. moves main on to 0.1.1-dev and pushes it.
#
# A pre-release (0.2.0-rc.1) stops after step 5: it isn't followed by a -dev.
# Release notes go in docs/releases/v<version>.md, which the workflow puts first; it asks before
# releasing without them.
#
# Pushes go straight to GitHub ($PUSH_URL), so origin can keep pushing disabled for everything
# else. Needs gh signed in, Docker, the build image, and the release key (see sign-release.sh).
set -euo pipefail
cd "$(dirname "$0")/.."
VERSION=${1:?usage: scripts/release.sh <version, e.g. 0.1.0>}
REPO=${REPO:-JDevWebb/cross-com-enhanced}
PUSH_URL=${PUSH_URL:-https://github.com/$REPO.git}
TAG="v$VERSION"
die() { echo "error: $*" >&2; exit 1; }
say() { printf '\n\033[1m==> %s\033[0m\n' "$*"; }
ask() { printf '%s [y/N] ' "$1"; read -r a; [ "$a" = y ] || [ "$a" = Y ]; }

printf '%s' "$VERSION" | grep -Eqx '[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?' || die "$VERSION isn't a version like 0.1.0"
case "$VERSION" in *-dev*) die "a release can't be a -dev version" ;; esac
prerelease=0
case "$VERSION" in *-*) prerelease=1 ;; esac

# Whether the files in the working tree (new files too, without ignored ones and Syncthing's
# temporary copies) are exactly the tree of commit $1: the work was synced here as files, with the
# commits coming through GitHub.
same_files() {
  local idx rc
  idx=$(mktemp -u)
  GIT_INDEX_FILE=$idx git read-tree "$1" && GIT_INDEX_FILE=$idx git add -A -- . ':(exclude,glob)**/.syncthing.*.tmp' >/dev/null 2>&1 &&
    [ "$(GIT_INDEX_FILE=$idx git write-tree)" = "$(git rev-parse "$1^{tree}")" ]
  rc=$?
  rm -f "$idx"
  return $rc
}

# The run of a workflow for a commit, once GitHub has started it, watched to the end. Fails if it
# didn't succeed.
wait_for() {
  local workflow=$1 sha=$2 id="" _
  echo "Waiting for GitHub's $workflow run for ${sha:0:7}..."
  for _ in $(seq 60); do
    id=$(gh run list -R "$REPO" --workflow "$workflow" --commit "$sha" --limit 1 --json databaseId --jq '.[0].databaseId // empty')
    [ -n "$id" ] && break
    sleep 10
  done
  [ -n "$id" ] || die "GitHub didn't start the $workflow workflow for $sha"
  echo "$workflow: https://github.com/$REPO/actions/runs/$id"
  gh run watch "$id" -R "$REPO" --exit-status --interval 30 >/dev/null || die "the $workflow run failed: https://github.com/$REPO/actions/runs/$id"
}

say "Checking main"
[ "$(git rev-parse --abbrev-ref HEAD)" = main ] || die "not on main"
# .git isn't shared between the machines (Syncthing ignores it): a lock left here is this
# machine's own, from a git that died.
[ ! -e "$(git rev-parse --git-path index.lock)" ] || die "$(git rev-parse --git-path index.lock) is left over: if no git is running, delete it"
remote=""
if git ls-remote --exit-code --heads "$PUSH_URL" main >/dev/null 2>&1; then
  git fetch -q "$PUSH_URL" main
  remote=$(git rev-parse FETCH_HEAD)
  if [ "$(git rev-parse HEAD)" != "$remote" ] && ! git merge-base --is-ancestor "$remote" HEAD; then
    if git merge-base --is-ancestor HEAD "$remote"; then
      # Behind GitHub: the usual case on the machine with the key when the work was done on another
      # one (the working files sync, the commits come through GitHub). If the files here are exactly
      # GitHub's, just move to its commits; anything else is for a person to look at.
      behind=$(git rev-list --count "HEAD..$remote")
      if same_files "$remote"; then
        echo "This checkout is $behind commit(s) behind GitHub's main, and its files are exactly GitHub's."
        ask "Move to GitHub's main (git reset --hard ${remote:0:7})?" || exit 1
        git reset -q --hard "$remote"
      else
        die "GitHub's main is $behind commit(s) ahead, and this checkout's files differ from it (git status, git diff ${remote:0:7}): commit or stash them, then git pull"
      fi
    else
      die "this main and GitHub's have diverged (each has commits the other hasn't): look at git log --oneline --left-right HEAD...${remote:0:7}"
    fi
  fi
else
  ask "GitHub has no main yet: this is the first push. Go on?" || exit 1
fi
# (Syncthing's half-copied files, .syncthing.*.tmp, are not changes.)
[ -z "$(git status --porcelain | grep -vE '^\?\? (.*/)?\.syncthing\..*\.tmp$' || true)" ] || die "the working tree has changes; commit or stash them"
! git rev-parse -q --verify "refs/tags/$TAG" >/dev/null || die "$TAG already exists here"
[ -z "$(git ls-remote --tags "$PUSH_URL" "refs/tags/$TAG" 2>/dev/null)" ] || die "$TAG already exists on GitHub"
current=$(sed -n 's/^version = "\(.*\)"$/\1/p' release.toml)
[ -n "$current" ] || die "no version in release.toml"
echo "release.toml: $current -> $VERSION"
if [ ! -f "docs/releases/$TAG.md" ]; then
  ask "No release notes in docs/releases/$TAG.md (only the verification notes then). Release anyway?" || exit 1
fi
grep -q 'BEGIN PUBLIC KEY' scripts/verify-release.sh || die "no release key in scripts/verify-release.sh (scripts/sign-release.sh --keygen)"
scripts/check-clean.sh --history

if [ "$(git rev-parse HEAD)" != "$remote" ]; then
  say "Pushing main and waiting for CI"
  git push "$PUSH_URL" HEAD:refs/heads/main
fi
# CI runs on the newest commit a push brings, unless the push only changes release.toml or release
# notes (ci.yml's paths-ignore). So the run that checked this code is on the newest commit, going
# back along main's own line, that either has a CI run (it checked everything up to it: a push of
# code and notes together runs once, on its newest commit, though that commit only changed notes)
# or changed anything besides release.toml and the notes (pushed just now: its run is starting).
has_ci() { [ -n "$(gh run list -R "$REPO" --workflow CI --commit "$1" --limit 1 --json databaseId --jq '.[0].databaseId // empty')" ]; }
tested=""
for c in $(git rev-list --first-parent --max-count=200 HEAD); do
  if has_ci "$c" || ! git rev-parse -q --verify "$c^" >/dev/null ||
    ! git diff --quiet "$c^" "$c" -- . ':(exclude)release.toml' ':(exclude)docs/releases'; then
    tested=$c
    break
  fi
done
[ -n "$tested" ] || die "no commit on main that CI would have checked"
wait_for CI "$tested"

say "Tagging $TAG"
sed -i.bak "s/^version = \".*\"$/version = \"$VERSION\"/" release.toml && rm -f release.toml.bak
grep -qx "version = \"$VERSION\"" release.toml || die "couldn't set the version in release.toml"
git commit -q -m "Release $TAG" release.toml
git tag -a "$TAG" -m "$TAG"
ask "Push main and $TAG to GitHub (this starts the release build)?" || { echo "Not pushed. To undo: git tag -d $TAG && git reset --hard HEAD~1"; exit 1; }
git push "$PUSH_URL" HEAD:refs/heads/main "refs/tags/$TAG"

say "Waiting for the release workflow to build the draft"
wait_for Release "$(git rev-parse "$TAG^{commit}")"

say "Signing"
PUBLISH=yes scripts/sign-release.sh "$TAG"

if [ "$prerelease" -eq 0 ]; then
  IFS=. read -r major minor patch <<<"$VERSION"
  next="$major.$minor.$((patch + 1))-dev"
  say "Moving main on to $next"
  sed -i.bak "s/^version = \".*\"$/version = \"$next\"/" release.toml && rm -f release.toml.bak
  git commit -q -m "Version $next" release.toml
  git push "$PUSH_URL" HEAD:refs/heads/main
fi
git fetch -q origin 2>/dev/null || true
say "Released $TAG: https://github.com/$REPO/releases/tag/$TAG"
echo "Update the community test network to it: docs/releasing.md (After a release)."
