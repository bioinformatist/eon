# Workflows and shell scripts: actionlint over every workflow (with ShellCheck on
# its run: blocks), ShellCheck over every *.sh and *.bash file, no workflow
# trigger that hands pull request code the repository's secrets
# (docs/DISTRIBUTION.md, Pull request checks), and actions/checkout credentials.
{ pkgs }:
let
  inherit (pkgs) lib;
  # Preserve directory names without making lint depend on every file's contents.
  directories = builtins.path {
    path = ../.;
    name = "eon-directories";
    filter = _: type: type == "directory";
  };
  source = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../.github
      ../flake.nix
      (lib.fileset.fileFilter (file: lib.any file.hasExt [ "sh" "bash" ]) ../.)
    ];
  };
in
pkgs.runCommand "eon-lint" { nativeBuildInputs = [ pkgs.actionlint pkgs.shellcheck pkgs.yq-go pkgs.git ]; } ''
  cd ${source}
  # Check literal repository inputs through the default package, before unrelated checks.
  end=$(sed -n '/^ *eonPackage = compose /=' flake.nix)
  if [ -z "$end" ]; then
    echo "Cannot locate eonPackage in flake.nix" >&2
    exit 1
  fi
  inputs=$(head -n "$end" flake.nix | grep -oE '[[:space:]{(=]\./[[:alnum:]_./+-]+' |
    cut -c4- | sort -u | grep -vxF .) || {
    echo "Cannot collect package inputs from flake.nix" >&2
    exit 1
  }
  mapfile -t paths < <(sed -n "/^  push:$/,/^  [^ ]/ { /^    paths:$/,/^    [^ ]/s/^      - '\(.*\)'$/\1/p; }" \
    .github/workflows/darwin-build.yml)
  triggers_build() {
    local pattern input=$1
    if [[ -d ${directories}/$input ]]; then
      input+=/
    fi
    for pattern in "''${paths[@]}"; do
      [[ $input == $pattern ]] || continue
      [[ $input != */ || $pattern == *'/**' ]] && return 0
    done
    return 1
  }
  if (paths=(launcher 'launcher/*'); triggers_build launcher); then
    echo "A nonrecursive path cannot cover the launcher tree" >&2
    exit 1
  fi
  if (paths=('flake.nix/**'); triggers_build flake.nix); then
    echo "A directory glob cannot cover the flake.nix file" >&2
    exit 1
  fi
  missing=0
  while read -r input; do
    if ! triggers_build "$input"; then
      echo "Darwin push paths miss $input" >&2
      missing=1
    fi
  done <<< "$inputs"
  if triggers_build docs/INSTALLER.md; then
    echo "Unrelated installer documentation triggers the Darwin build" >&2
    exit 1
  fi

  shopt -s nullglob
  workflows=(.github/workflows/*.yml .github/workflows/*.yaml)
  test "''${#workflows[@]}" -gt 0
  actionlint "''${workflows[@]}"
  mapfile -d "" scripts < <(find . -type f \( -name '*.sh' -o -name '*.bash' \) -print0 | sort -z)
  test "''${#scripts[@]}" -gt 0
  shellcheck "''${scripts[@]}"
  # Exercise the actual pre-build step with only a local bare origin.
  (
    block=$(sed -n '/^      - name: Check the tag$/,/^      - name: Build the release files$/p' .github/workflows/release.yml)
    [[ $block == *"      - name: Build the release files" ]]
    step=$(sed -n '/^        run: |$/,$s/^          //p' <<< "$block")
    cd "$TMPDIR"
    export GIT_ALLOW_PROTOCOL=file GIT_AUTHOR_NAME=Test GIT_COMMITTER_NAME=Test
    export GIT_AUTHOR_EMAIL=test@example.org GIT_COMMITTER_EMAIL=test@example.org
    git init -q --bare origin.git
    tree=$(git -C origin.git mktree </dev/null)
    first=$(git -C origin.git commit-tree "$tree" -m first)
    other=$(git -C origin.git commit-tree "$tree" -m other)
    git -C origin.git tag v1.2.3 "$first"
    git -C origin.git tag -a v1.2.4 -m annotated "$first"
    git -C origin.git tag v1.2.3-rc.1 "$first"
    git init -q checkout
    cd checkout
    git remote add origin "$TMPDIR/origin.git"
    export GITHUB_SHA="$first" GITHUB_ENV="$PWD/env" GITHUB_REPOSITORY=test/repo
    nix() { echo "$VERSION"; }
    gh() { echo "release not found"; return 1; }
    export -f nix gh
    failed=0
    check_tag() {
      local rc=0 output
      : > "$GITHUB_ENV"
      output=$(TAG="$1" VERSION="$2" bash -ec "$step" 2>&1) || rc=$?
      echo "$1 at $GITHUB_SHA returned $rc $(cat "$GITHUB_ENV") $output"
      if [[ $rc != "$3" || $output != *"$4"* || $(cat "$GITHUB_ENV") != "$5" ]]; then
        echo "Expected $1 to return $3 with '$4' and '$5'" >&2
        failed=1
      fi
    }
    check_tag v1.2.3 1.2.3 0 "" ""
    check_tag v1.2.4 1.2.4 0 "" ""
    check_tag v1.2.3-rc.1 1.2.3 0 "" PRERELEASE=true
    check_tag v1.2.3-rehearsal.1 1.2.3 0 "" PRERELEASE=true
    check_tag v1.2.5 1.2.5 1 "Tag v1.2.5 is missing" ""
    GITHUB_SHA="$other"
    check_tag v1.2.3 1.2.3 1 "another commit" ""
    check_tag v1.2.3-rc.1 1.2.3 1 "another commit" PRERELEASE=true
    git remote set-url origin "$TMPDIR/unavailable.git"
    check_tag v1.2.5 1.2.5 128 "fatal:" ""
    check_tag v1.2.5-rc.1 1.2.5 128 "fatal:" PRERELEASE=true
    exit "$failed"
  )
  # Both triggers run with the base repository's secrets and a write token.
  if grep -nwE 'pull_request_target|workflow_run' "''${workflows[@]}"; then
    echo "a workflow names pull_request_target or workflow_run; pull requests use pull_request only" >&2
    exit 1
  elif test $? != 1; then
    exit 1
  fi
  check_checkout_credentials() {
    local bad
    bad=$(yq -N '
      explode(.) | select(.jobs) | .jobs[] | select(.steps) | .steps[]
      | select((.uses | tag) == "!!str") | select(.uses | test("(?i)^actions/checkout([/@]|$)"))
      | select(.["with"]["persist-credentials"] != false) | select(.["with"]["persist-credentials"] != "false")
      | filename + ":" + (.uses | line | to_string) + ": actions/checkout step must set with.persist-credentials: false"
    ' "$@") || return 1
    [ -z "$bad" ] || { printf '%s\n' "$bad" >&2; return 1; }
  }
  check_checkout_credentials "''${workflows[@]}"
  for step in \
    $'      - uses: actions/checkout@v4\n        with:\n          # persist-credentials: false' \
    $'      - uses: actions/checkout@v4\n      - uses: other/action@v1\n        with:\n          persist-credentials: false' \
    $'      - uses: actions/checkout@v4\n        with:\n          persist-credentials: true' \
    '      - { uses: Actions/Checkout/sub@v4 }' \
    '      - { name: &co actions/checkout@v4, uses: *co }'; do
    printf 'jobs:\n  a:\n    steps:\n%s\n' "$step" > "$TMPDIR/bad.yml"
    msg=$(check_checkout_credentials "$TMPDIR/bad.yml" 2>&1) && { echo "Expected checkout check to fail" >&2; exit 1; }
    [[ $msg == *"$TMPDIR/bad.yml:4:"* ]] || { echo "Expected file and line in: $msg" >&2; exit 1; }
  done
  for step in \
    $'      - uses: actions/checkout@v4\n        with:\n          persist-credentials: false\n      - uses: actions/checkout@v4\n        with: { persist-credentials: "false" }' \
    '      - { uses: actions/checkout@v4, with: { persist-credentials: false } }'; do
    printf 'jobs:\n  reuse:\n    uses: org/repo/.github/workflows/ci.yml@v1\n  a:\n    steps:\n%s\n' "$step" > "$TMPDIR/good.yml"
    check_checkout_credentials "$TMPDIR/good.yml"
  done
  printf 'jobs: [\n' > "$TMPDIR/broken.yml"
  ! check_checkout_credentials "$TMPDIR/broken.yml" 2>/dev/null || { echo "Expected invalid YAML to fail" >&2; exit 1; }
  test "$missing" = 0
  touch "$out"
''
