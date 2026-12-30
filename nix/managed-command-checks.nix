# Checks the full product's managed command PATH and shells (Nushell and Bash)
# as packaged, including host mise activation against a fake mise.
{
  pkgs,
  eonPackage,
  # A real Atuin with a PTY proxy, evaluated on Linux alone.
  proxyAtuin,
}:
let
  shellPromptCheck = pkgs.runCommandCC "eon-shell-prompt-check" { nativeBuildInputs = [ pkgs.rustc ]; } ''
    rustc --edition=2024 -D warnings ${./managed-shell-check.rs} -o "$out"
  '';
  starshipBashCheck = pkgs.writeText "eon-starship-check.bash" ''
    set -e
    starship_precmd
    [[ -n $PS1 && $PS1 != $'\n'* ]]
    [[ -z ''${STARSHIP_CONFIG+x} ]]
    if ${pkgs.coreutils}/bin/env | ${pkgs.gnugrep}/bin/grep -q '^STARSHIP_CONFIG='; then exit 1; fi

    printf 'format = "from-home"\n' > "$HOME/.config/starship.toml"
    starship_precmd
    [[ $PS1 == $'\nfrom-home' ]]
    printf 'format = "from-explicit"\n' > "$HOME/explicit starship.toml"
    export STARSHIP_CONFIG="$HOME/explicit starship.toml"
    starship_precmd
    [[ $PS1 == $'\nfrom-explicit' ]]
    STARSHIP_CONFIG=""
    starship_precmd
    [[ $PS1 == $'\n'* ]]
    STARSHIP_CONFIG="$HOME/missing.toml"
    starship_precmd
    [[ $PS1 == $'\n'* ]]

    unset STARSHIP_CONFIG
    ${pkgs.coreutils}/bin/rm "$HOME/.config/starship.toml" "$HOME/explicit starship.toml"
    starship_precmd
    [[ -n $PS1 && $PS1 != $'\n'* ]]
    [[ -z ''${STARSHIP_CONFIG+x} ]]
  '';
  starshipNuCheck = pkgs.writeText "eon-starship-check.nu" ''
    use std/assert
    $env.CMD_DURATION_MS = "0"
    let prompt = do $env.PROMPT_COMMAND
    assert ($prompt | is-not-empty)
    assert (not ($prompt | str starts-with (char newline)))
    assert ('STARSHIP_CONFIG' not-in $env)
    assert (not (^${pkgs.coreutils}/bin/env | lines | any { str starts-with 'STARSHIP_CONFIG=' }))

    let home_config = $env.HOME | path join .config starship.toml
    'format = "from-home"' | save $home_config
    assert equal (do $env.PROMPT_COMMAND) "\nfrom-home"
    let explicit_config = $env.HOME | path join 'explicit starship.toml'
    'format = "from-explicit"' | save $explicit_config
    $env.STARSHIP_CONFIG = $explicit_config
    assert equal (do $env.PROMPT_COMMAND) "\nfrom-explicit"
    $env.STARSHIP_CONFIG = ""
    assert ((do $env.PROMPT_COMMAND) | str starts-with (char newline))
    $env.STARSHIP_CONFIG = ($env.HOME | path join missing.toml)
    assert ((do $env.PROMPT_COMMAND) | str starts-with (char newline))

    hide-env STARSHIP_CONFIG
    rm $home_config $explicit_config
    let prompt = do $env.PROMPT_COMMAND
    assert ($prompt | is-not-empty)
    assert (not ($prompt | str starts-with (char newline)))
    assert ('STARSHIP_CONFIG' not-in $env)
  '';
  # A host mise that activates only Bash and Nushell, or fails when asked.
  fakeMise = pkgs.writeShellScriptBin "mise" ''
    if [[ -n ''${FAKE_MISE_FAIL-} ]]; then
      echo 'export EON_MISE_PROBE=failed'
      exit 1
    fi
    case "$*" in
      "activate bash") echo '_mise_hook() { :; }; export EON_MISE_PROBE=bash' ;;
      "activate nu")
        echo 'export-env { $env.EON_MISE_PROBE = "nu" }'
        echo 'def --env mise_hook [] { $env.EON_MISE_HOOK = "ran" }'
        echo 'export def main [] {}'
        ;;
      *) exit 1 ;;
    esac
  '';
  # A host Atuin that records each call. Its init script sets a marker, and
  # breaks as FAKE_ATUIN asks; uuid and init come from the bundled Atuin.
  fakeAtuin = pkgs.writeShellScript "atuin" ''
    printf '%s|%s\n' "''${ATUIN_NOBIND-bind}" "$*" >> "$HOME/atuin-calls"
    case $1 in
      init)
        printf '%s' "$PATH" > "$HOME/atuin-init-path"
        ${pkgs.coreutils}/bin/env | ${pkgs.gnugrep}/bin/grep -E '^(EON_|TERMINFO)' > "$HOME/atuin-env"
        case ''${FAKE_ATUIN-} in
          fail) echo broken >&2; exit 1 ;;
          slow) ${pkgs.coreutils}/bin/sleep .7 ;;&
          slow | old) [[ $* != *--disable-ai ]] || { echo "error: unexpected argument '--disable-ai' found" >&2; exit 2; } ;;
          empty) exit 0 ;;
          binary) printf '\377'; exit ;;
          large) exec ${pkgs.coreutils}/bin/head -c 2000000 /dev/zero ;;
          hang) exec ${pkgs.coreutils}/bin/sleep 60 ;;
        esac
        if [[ $2 == nu ]]; then echo '$env.EON_ATUIN_PROBE = "host"'; else echo EON_ATUIN_PROBE=host; fi ;;
      uuid) ;;
      search) printf '%s' "$PATH" > "$HOME/atuin-search-path"; exit ;;
      *) exit ;;
    esac
    exec ${eonPackage}/libexec/eon/atuin-fallback/atuin "$@"
  '';
  # A Claude that still has its BASH_ENV and runs its own hook line once.
  fakeClaude = pkgs.writeScript "claude" ''
    #!/bin/sh
    [ "$BASH_ENV" = "$HOME/slow" ] || exit 1
    eval "set -- $(printf %s "$2" | ${pkgs.jq}/bin/jq -r '.hooks.UserPromptSubmit[0].hooks[0].args | @sh')"
    export CLAUDE_PID=$$ CLAUDE_CODE_SESSION_ID=00000000-0000-4000-8000-000000000001
    ${pkgs.coreutils}/bin/timeout 4 ${pkgs.coreutils}/bin/env "$@" < /dev/null || true
  '';
in
pkgs.runCommandCC "eon-managed-command-path-check" { } ''
  # Only the isolated silent-drive PTYs load this temporary library.
  cat > "$TMPDIR/stall.c" <<'EOF'
  #define _GNU_SOURCE
  #include <dlfcn.h>
  #include <errno.h>
  #include <fcntl.h>
  #include <stdio.h>
  #include <stdlib.h>
  #include <string.h>
  #include <sys/file.h>
  #include <sys/stat.h>
  #include <unistd.h>

  static void gate(const char *path) {
      if (!path) return;
      if (strstr(path, "/host/atuin")) close(open("atuin-lookup", O_CREAT | O_WRONLY, 0600));
      if (strstr(path, "/host/mise")) {
          close(open("mise-lookup", O_CREAT | O_WRONLY, 0600));
      } else if (!strstr(path, "/slow/atuin") && strcmp(path, "/eon-stalled") && strncmp(path, "/eon-stalled/mise", 17)) return;
      int fd = open("../gate", O_RDONLY);
      if (fd < 0) abort();
      if (flock(fd, LOCK_SH | LOCK_NB)) {
          if (errno != EWOULDBLOCK) abort();
          fputs("LOOKUP_BLOCKED\n", stderr);
          if (flock(fd, LOCK_SH)) abort();
      }
      close(fd);
  }

  #ifdef __APPLE__
  #define HOOK(name, result, params, args) \
      static result slow_##name params { gate(path); return name args; } \
      __attribute__((used, section("__DATA,__interpose"))) \
      static __typeof__(&name) pair_##name[] = {slow_##name, name};
  // Rust's libc and a shell can import different Darwin variants.
  extern char *standard(const char *, char *) __asm("_realpath");
  extern char *extended(const char *, char *) __asm("_realpath$DARWIN_EXTSN");
  HOOK(standard, char *, (const char *path, char *out), (path, out))
  HOOK(extended, char *, (const char *path, char *out), (path, out))
  #else
  #define HOOK(name, result, params, args) \
      result name params { \
          gate(path); \
          return ((__typeof__(&name))dlsym(RTLD_NEXT, #name)) args; \
      }
  HOOK(realpath, char *, (const char *path, char *out), (path, out))
  HOOK(stat64, int, (const char *path, struct stat64 *out), (path, out))
  HOOK(lstat64, int, (const char *path, struct stat64 *out), (path, out))
  HOOK(statx, int, (int fd, const char *path, int flags, unsigned mask, struct statx *out),
       (fd, path, flags, mask, out))
  #endif
  HOOK(stat, int, (const char *path, struct stat *out), (path, out))
  HOOK(lstat, int, (const char *path, struct stat *out), (path, out))
  HOOK(access, int, (const char *path, int mode), (path, mode))
  EOF
  cc -fPIC ${if pkgs.stdenv.isDarwin then "-dynamiclib" else "-shared"} "$TMPDIR/stall.c" -o "$TMPDIR/stall.so"
  fail() {
    echo "managed-command-path: $*" >&2
    exit 1
  }
  export HOME="$TMPDIR" EON_CONFIG_HOME="$TMPDIR/config" PATH=${eonPackage}/libexec/eon/bin
  popup_commands=$(${pkgs.gawk}/bin/awk '
    /^[ \t]*#/ { next }
    /^[ \t]*(\[|```)/ { popup = /^[ \t]*\[popups\./ }
    (popup || /\[popups\./ || /\[[ \t]*["\047]eon-/) &&
        match($0, /(^|[ \t`])command[ \t]*=[ \t]*\[[ \t]*/) {
      args = substr($0, RSTART + RLENGTH)
      if (!match(args, /^("[^"]+"|\047[^\047]+\047)/) ||
          substr(args, RLENGTH + 1) !~ /^[ \t]*(,.*)?\]/) {
        print "CONFIGURATION.md:" NR ": unreadable popup command array" > "/dev/stderr"
        exit 1
      }
      name = substr(args, 2, RLENGTH - 2)
      if (name != "btop") print name # The custom monitor uses an external btop.
    }' ${../docs/CONFIGURATION.md}) || fail "could not read popup commands"
  test -n "$popup_commands" || fail "no managed popup commands found in CONFIGURATION.md"
  while IFS= read -r command; do
    test -f "$PATH/$command" && test -x "$PATH/$command" || fail "missing popup command: $command"
  done <<< "$popup_commands"
  test "$(${pkgs.coreutils}/bin/readlink "$PATH/eon-yazi")" = ../../../bin/eon-yazi \
    || fail "eon-yazi does not point to this package's launcher"

  # Model the PATH left by a system bashrc that discarded Runtime's prefix.
  PATH=/usr/bin:/bin ${pkgs.bashInteractive}/bin/bash \
    --rcfile ${eonPackage}/libexec/eon/shell/eon.bashrc -i -c \
    'test "$(command -v eon)" = "${eonPackage}/libexec/eon/shell/../bin/eon" && test "$(command -v hx)" = "${eonPackage}/libexec/eon/shell/../bin/hx"' \
    || fail "managed Bash did not restore Eon's commands after system startup"
  EON_SESSION_BIN=${eonPackage}/libexec/eon/bin \
    PATH=${eonPackage}/libexec/eon/bin:/usr/bin:/bin ${pkgs.bashInteractive}/bin/bash \
    --rcfile ${eonPackage}/libexec/eon/shell/eon.bashrc -i -c '
      expected=$(${pkgs.coreutils}/bin/realpath -m "$EON_SESSION_BIN")
      IFS=: read -ra entries <<< "$PATH"
      count=0
      for entry in "''${entries[@]}"; do
        if [[ $(${pkgs.coreutils}/bin/realpath -m "$entry") == "$expected" ]]; then
          ((count += 1))
        fi
      done
      test "$count" = 1
    ' || fail "managed Bash duplicated the existing session bin"

  # Model a system bashrc that prepended competing commands without dropping Eon's bin.
  ${pkgs.coreutils}/bin/mkdir "$HOME/other"
  for name in eon hx; do
    ${pkgs.coreutils}/bin/ln -s ${pkgs.coreutils}/bin/true "$HOME/other/$name"
  done
  printf '%s\n' \
    'incoming_path=$PATH' \
    'incoming_eon=$(command -v eon)' \
    'incoming_hx=$(command -v hx)' \
    'PATH=$other:$PATH' \
    > "$HOME/.bashrc"
  EON_SESSION_BIN=${eonPackage}/libexec/eon/bin \
    ${pkgs.bashInteractive}/bin/bash --norc -i -c '
      other=$HOME/other
      bin=$EON_SESSION_BIN
      PATH=$other::$bin:$bin:/usr/bin:/bin:
      source ${eonPackage}/libexec/eon/shell/eon.bashrc
      if [[ $incoming_eon != "$bin/eon" || $incoming_hx != "$bin/hx" ||
            $incoming_path != "$bin:$other::/usr/bin:/bin::${eonPackage}/libexec/eon/atuin-fallback" ]]; then
        echo ".bashrc saw eon=$incoming_eon hx=$incoming_hx PATH=$incoming_path" >&2
        exit 1
      fi
      [[ $(command -v eon) == "$other/eon" && $(command -v hx) == "$other/hx" ]]
    ' || fail "wrong managed Bash command precedence before or after .bashrc"

  # Interactive Bash reads the host's /etc/bashrc before eon.bashrc, and
  # macOS builds have no sandbox to hide it. The user's ~/.bashrc, which
  # eon.bashrc sources before its integrations, undoes what a host file
  # may change: PATH, PROMPT_COMMAND, and integrations already set up.
  printf '%s\n' \
    'if [[ -z ''${EON_CHECK_INHERIT-} ]]; then PATH=$EON_CHECK_PATH; fi' \
    'unset PROMPT_COMMAND' \
    'unset -f starship_precmd __zoxide_hook __atuin_history _carapace_completer _mise_hook' \
    'if [[ ''${EON_CHECK_CUSTOM_PROMPT-} == 1 ]]; then PS1=custom; fi' \
    'eval "''${EON_CHECK_RC-}"' \
    > "$HOME/.bashrc"
  # Runs COMMAND in managed Bash with PATH set to SEARCH_PATH.
  managed_bash() {
    EON_CHECK_PATH=$1 PATH=$1 eon-bash -i -c "$2"
  }
  test "$(${pkgs.coreutils}/bin/readlink -f "$(command -v eon)")" = "$(${pkgs.coreutils}/bin/readlink -f ${eonPackage}/bin/eon)" \
    || fail "eon on the managed PATH is not the package's eon"
  # A slow BASH_ENV file never costs a report through this package's Bash wrapper (EON-C10).
  ${pkgs.coreutils}/bin/mkdir -p "$HOME/window" "$HOME/claude"
  ${pkgs.coreutils}/bin/ln -s ${eonPackage}/libexec/eon/bin/eon "$HOME/window/eon"
  ${pkgs.coreutils}/bin/ln -s ${fakeClaude} "$HOME/claude/claude"
  echo '${pkgs.coreutils}/bin/sleep 5' > "$HOME/slow"
  BASH_ENV="$HOME/slow" EON_TERMINAL=terminal-1.run EON_TAB=t1 PATH="$HOME/claude:$PATH" "$HOME/window/eon" \
    --eon-agent-conversation "$HOME/agent-conversations/window.json" "$HOME/window" < /dev/null \
    || fail "the Agent popup's Claude did not start or lost its BASH_ENV"
  ${pkgs.gnugrep}/bin/grep -qF 00000000-0000-4000-8000-000000000001 "$HOME/agent-conversations/window.json" \
    || fail "a slow BASH_ENV file cost the report"
  for command in nu bash; do
    version_output=$("$command" --version) || fail "$command --version failed"
    test -n "$version_output" && test "$("eon-$command" --version)" = "$version_output" \
      || fail "eon-$command --version differs from $command --version"
  done
  eon-nu -c 'help clip copy | ignore; help clip paste | ignore' \
    || fail "Nushell lacks clip copy or clip paste"
  test "$(eon-nu --config ${eonPackage}/libexec/eon/shell/nu/0/eon.nu -c 'scope aliases | where name == "clc" | get expansion.0')" = 'clip copy' \
    || fail "Nushell alias clc is not clip copy"
  test "$(eon-nu --config ${eonPackage}/libexec/eon/shell/nu/0/eon.nu -c 'scope aliases | where name == "clp" | get expansion.0')" = 'clip paste' \
    || fail "Nushell alias clp is not clip paste"
  # A scoped overlay leaves directory completion's working directory stale.
  eon-nu --config ${eonPackage}/libexec/eon/shell/nu/15/eon.nu -c '
    use std/assert
    assert equal (overlay list | get name) [zero]
    assert equal $env.STARSHIP_SHELL nu
    assert equal ($env.PROMPT_COMMAND | describe) closure' \
    || fail "Nushell Starship activation changes overlays or loses its prompt"
  managed_bash "$PATH" 'for tool in starship zoxide atuin carapace; do name=_eon_$tool; test -x "''${!name}" || exit 1; done' \
    || fail "managed Bash did not set up Starship, Zoxide, Atuin and Carapace"

  # Exercise shell-owned prompts, including configs created after startup.
  # XDG_CONFIG_HOME deliberately differs: Starship discovers only ~/.config.
  (
    unset STARSHIP_CONFIG
    export XDG_CONFIG_HOME="$TMPDIR/starship-xdg"
    ${pkgs.coreutils}/bin/mkdir -p "$HOME/.config" "$XDG_CONFIG_HOME" "$EON_CONFIG_HOME"
    printf 'format = "from-xdg"\n' > "$XDG_CONFIG_HOME/starship.toml"
    managed_bash "$PATH" 'source ${starshipBashCheck}' \
      || fail "managed Bash lost Starship default or user-config precedence"
    eon-nu --config ${eonPackage}/libexec/eon/shell/nu/1/eon.nu -c 'source ${starshipNuCheck}' \
      || fail "managed Nushell lost Starship default or user-config precedence"

    printf '[shell]\nstarship = false\n' > "$EON_CONFIG_HOME/config.toml"
    managed_bash "$PATH" '! declare -F _eon_starship_prompt >/dev/null' \
      || fail "managed Bash applied its Starship default while disabled"
    eon-nu --config ${eonPackage}/libexec/eon/shell/nu/0/eon.nu -c \
      'if (scope commands | any { $in.name == "_eon_starship_prompt" }) { exit 1 }' \
      || fail "managed Nushell applied its Starship default while disabled"
    ${pkgs.coreutils}/bin/rm "$EON_CONFIG_HOME/config.toml"
    EON_CHECK_CUSTOM_PROMPT=1 managed_bash "$PATH" \
      '[[ $PS1 == custom ]] && ! declare -F _eon_starship_prompt >/dev/null' \
      || fail "managed Bash replaced a custom prompt"
    printf '%s\n' '$env.PROMPT_COMMAND = {|| "custom" }' \
      'source ${eonPackage}/libexec/eon/shell/nu/1/eon.nu' > "$TMPDIR/custom-prompt.nu"
    eon-nu --config "$TMPDIR/custom-prompt.nu" -c \
      'use std/assert; assert equal (do $env.PROMPT_COMMAND) custom' \
      || fail "managed Nushell replaced a custom prompt"
  )
  if ${pkgs.gnugrep}/bin/grep -rl ${builtins.storeDir} ${eonPackage}/libexec/eon/shell; then
    fail "the shell tree names store paths"
  elif test $? != 1; then
    fail "cannot search the shell tree"
  fi

  # Each managed shell activates the host's mise, and starts without it
  # when mise is missing, fails, or [shell] mise is false. Nushell's
  # activation is a pre_prompt string hook; the check evaluates it.
  eon_nu=${eonPackage}/libexec/eon/shell/nu/0/eon.nu
  mise_hooks() {
    eon-nu --config "$eon_nu" -c '$env.config.hooks.pre_prompt? | default [] | length'
  }
  no_mise_hooks=$(mise_hooks) || fail "Nushell cannot load eon.nu"
  managed_bash "$PATH" 'test -z "''${EON_MISE_PROBE-}"' \
    || fail "managed Bash activated mise with none on PATH"
  managed_bash "$PATH:${fakeMise}/bin" 'test "$EON_MISE_PROBE" = bash' \
    || fail "managed Bash did not activate the mise on PATH"
  # The hook is due before activation. Its condition turns false once
  # the hook's own `use mise` defines the command mise, or once a
  # sourced activation defines mise_hook.
  PATH="$PATH:${fakeMise}/bin" eon-nu --config "$eon_nu" -c '
    let hook = $env.config.hooks.pre_prompt | first
    if not (do $hook.condition) { exit 1 }
    $hook.code | save mise-hook.nu' \
    || fail "Nushell's mise hook is not due before activation"
  test "$(PATH="$PATH:${fakeMise}/bin" eon-nu --config "$eon_nu" -c '
    source mise-hook.nu
    if (do ($env.config.hooks.pre_prompt | first | get condition)) { exit 1 }
    print $"($env.EON_MISE_PROBE) ($env.EON_MISE_HOOK)"')" = 'nu ran' \
    || fail "Nushell's mise hook did not activate mise, or stayed due after it"
  PATH="$PATH:${fakeMise}/bin" eon-nu --config "$eon_nu" -c '
    def --env mise_hook [] {}
    if (do ($env.config.hooks.pre_prompt | first | get condition)) { exit 1 }' \
    || fail "Nushell's mise hook stays due after a sourced activation"
  export FAKE_MISE_FAIL=1
  managed_bash "$PATH:${fakeMise}/bin" 'test -z "''${EON_MISE_PROBE-}"' \
    || fail "managed Bash kept a failed mise activation"
  test "$(PATH="$PATH:${fakeMise}/bin" mise_hooks)" = "$no_mise_hooks" \
    || fail "Nushell added a mise hook when mise fails"
  unset FAKE_MISE_FAIL
  ${pkgs.coreutils}/bin/mkdir -p "$EON_CONFIG_HOME"
  printf '[shell]\nmise = false\n' > "$EON_CONFIG_HOME/config.toml"
  managed_bash "$PATH:${fakeMise}/bin" 'test -z "''${EON_MISE_PROBE-}"' \
    || fail "managed Bash activated mise with [shell] mise = false"
  test "$(PATH="$PATH:${fakeMise}/bin" mise_hooks)" = "$no_mise_hooks" \
    || fail "Nushell added a mise hook with [shell] mise = false"
  ${pkgs.coreutils}/bin/rm "$EON_CONFIG_HOME/config.toml"

  # The first Atuin on the host's PATH owns Eon's hooks and the plain command,
  # even behind Eon's own directories. The bundled one is only the fallback.
  tail=${eonPackage}/libexec/eon/atuin-fallback
  # Each character that Bash, the popup's sh or Nushell could read as syntax.
  host=$TMPDIR/$'it\'s a $h`o"s\\t\nbin' later="$TMPDIR/later"
  ${pkgs.coreutils}/bin/mkdir -p "$TMPDIR/directory/atuin" "$TMPDIR/plain" "$host" "$later" "$TMPDIR/cwd"
  : > "$TMPDIR/plain/atuin"
  ${pkgs.coreutils}/bin/cp ${fakeAtuin} "$host/atuin"
  printf '#!${pkgs.runtimeShell}\necho later >> "$HOME/atuin-calls"\n' > "$later/atuin"
  ${pkgs.coreutils}/bin/chmod +x "$later/atuin"
  ${pkgs.coreutils}/bin/cp "$later/atuin" "$TMPDIR/cwd/atuin"
  ${pkgs.coreutils}/bin/ln -s ${eonPackage}/libexec/eon/bin "$TMPDIR/bin-alias"
  ${pkgs.coreutils}/bin/ln -s "$tail" "$TMPDIR/tail-alias"
  skipped="$TMPDIR/missing:$TMPDIR/directory:$TMPDIR/plain:$TMPDIR/bin-alias"
  init_flags='--disable-up-arrow --disable-ai'
  # Fails with MESSAGE unless the fake Atuins ran exactly the EXPECTED calls.
  atuin_calls() {
    local calls=
    if test -e "$HOME/atuin-calls"; then calls=$(< "$HOME/atuin-calls"); fi
    test "$calls" = "$1" || fail "$2: the host Atuin ran: $calls"
    ${pkgs.coreutils}/bin/rm -f "$HOME/atuin-calls"
  }
  # Runs Nushell code after eon.nu for MASK (4 is Atuin),
  # with a native configuration that sets PATH as ~/.bashrc does above.
  managed_nu() {
    printf '%s\n' '$env.PATH = ($env.EON_CHECK_PATH | split row ":")' \
      "source ${eonPackage}/libexec/eon/shell/nu/$1/eon.nu" > "$TMPDIR/managed.nu"
    EON_CHECK_PATH=$2 PATH=$2 eon-nu --config "$TMPDIR/managed.nu" -c "$3"
  }
  export TAIL=$tail HOST=$host/atuin
  cd "$TMPDIR/cwd"

  # Keep the conflicting ./atuin but skip the fixture .bashrc that resets PATH.
  path_errors=
  for initial in empty unset; do
    HOME=$PWD EON_SESSION_BIN=$PATH ${pkgs.bashInteractive}/bin/bash --norc -i -c '
      EON_SHELL_ATUIN=0 EON_SHELL_STARSHIP=0 EON_SHELL_ZOXIDE=0 EON_SHELL_CARAPACE=0 EON_SHELL_MISE=0
      if [[ $1 == empty ]]; then PATH=; else unset PATH; fi
      source ${eonPackage}/libexec/eon/shell/eon.bashrc
      found=$(type -P atuin)
      if [[ $PATH != "$EON_SESSION_BIN:$TAIL" || $found != "$TAIL/atuin" ]]; then
        echo "$1 PATH became $PATH, found atuin at $found" >&2
        exit 1
      fi
    ' bash "$initial" || path_errors+=" $initial"
  done
  test -z "$path_errors" || fail "managed Bash added cwd to PATH:$path_errors"

  # With default integrations and no Carapace bin, keep the pins from ~/.bashrc.
  printf '#!${pkgs.runtimeShell}\necho ordinary\n' > "$HOME/plain/pin-probe"
  printf '#!${pkgs.runtimeShell}\necho pinned\n' > "$HOME/directory/pin-probe"
  ${pkgs.coreutils}/bin/chmod +x "$HOME/plain/pin-probe" "$HOME/directory/pin-probe"
  EON_CHECK_RC='
    unset XDG_CONFIG_HOME
    [[ $(type -P pin-probe) == "$HOME/plain/pin-probe" ]] || exit 1
    hash -p "$HOME/directory/pin-probe" pin-probe
    hash -p "$HOME/directory/pin-probe" atuin
  ' managed_bash "$PATH:$HOME/plain:$tail" '
    [[ $(hash -t pin-probe) == "$HOME/directory/pin-probe" && $(pin-probe) == pinned ]] || exit 1
    [[ $(hash -t atuin) == "$HOME/directory/pin-probe" && $(atuin) == pinned ]] || exit 1
    [[ $PATH == "$EON_CHECK_PATH" ]]' \
    || fail "managed Bash lost commands pinned by ~/.bashrc with Atuin already last"
  ${pkgs.coreutils}/bin/mkdir -p "$HOME/xdg config/carapace/bin"
  path_failures=
  printf '#!${pkgs.runtimeShell}\necho "export EON_MISE_PROBE=local"\n' > mise
  ${pkgs.coreutils}/bin/chmod +x mise
  EON_CHECK_RC='hash -p "$PWD/mise" mise' managed_bash "$PATH:${fakeMise}/bin:$tail" '
    [[ $(hash -t mise) == "$PWD/mise" && $EON_MISE_PROBE == local ]]' || path_failures+=" Bash-mise-pin"
  managed_bash "$PATH::${fakeMise}/bin:$tail" '
    [[ $EON_MISE_PROBE == local && $_eon_atuin -ef $TAIL/atuin ]]' || path_failures+=" Bash-mise-cwd"
  ${pkgs.coreutils}/bin/rm mise
  printf '%s\n' 'let path = "mine"' 'let mask = "mine"' \
    "source ${eonPackage}/libexec/eon/shell/nu/0/eon.nu" \
    'if $path != "mine" or $mask != "mine" { exit 1 }' > "$TMPDIR/names.nu"
  eon-nu --config "$TMPDIR/names.nu" -c 'null' || path_failures+=" Nu-names"
  EON_CHECK_RC='export XDG_CONFIG_HOME="$HOME/xdg config"' managed_bash "$PATH:$tail" '
    [[ $PATH == "$XDG_CONFIG_HOME/carapace/bin:$EON_CHECK_PATH" ]]' \
    || path_failures+=" Bash-XDG"
  (
    export XDG_CONFIG_HOME="$HOME/xdg config" EON_CHECK_INHERIT=1
    # These read the PATH that ~/.bashrc receives, so the host's /etc/bashrc must not change it.
    export start="source ${eonPackage}/libexec/eon/shell/eon.bashrc"
    managed_bash() {
      EON_CHECK_PATH=$1 PATH=$1 eon-bash --norc -i -c "$start; $2"
    }
    EON_CHECK_RC='
      incoming=$PATH
      hash -p "$HOME/directory/pin-probe" pin-probe
    ' managed_bash "$PATH:$HOME/plain:$tail" '
      [[ $(hash -t pin-probe) == "$HOME/directory/pin-probe" && $(pin-probe) == pinned ]] || exit 1
      [[ $incoming == "$XDG_CONFIG_HOME/carapace/bin:$EON_CHECK_PATH" && $PATH == "$incoming" ]] || exit 1
      export outer=$PATH
      eon-bash --norc -i -c "$start; [[ \$PATH == \"\$outer\" ]]"' \
      || fail "managed Bash lost a pin or repeated the Carapace directory"
    EON_CHECK_RC='PATH=$HOME/plain:$PATH' managed_bash "$PATH:$tail" '
      [[ $PATH == "$HOME/plain:$XDG_CONFIG_HOME/carapace/bin:$EON_CHECK_PATH" ]]' \
      || fail "managed Bash moved Carapace ahead of a directory prepended by ~/.bashrc"
    EON_CHECK_RC='export XDG_CONFIG_HOME="$HOME/no-bin"' managed_bash "$PATH:$tail" '
      [[ $PATH == "$EON_CHECK_PATH" ]]' || fail "Bash retained the previous Carapace directory"
  ) || path_failures+=" Bash-XDG-removal"
  (
  XDG_CONFIG_HOME="$HOME/xdg config" EON_CHECK_RC='export -n PATH; set -eu' \
    managed_bash "$PATH:$tail" '
      [[ $(${pkgs.coreutils}/bin/printenv PATH) == "$XDG_CONFIG_HOME/carapace/bin:$EON_CHECK_PATH" ]]' \
    || fail "managed Bash did not export the existing Carapace directory first on PATH"
  ) || path_failures+=" Bash-export"

  # A binary mask of the right length can still contradict both known entries.
  probe=$TMPDIR/probe
  base=$probe/libexec/eon
  ${pkgs.coreutils}/bin/mkdir -p "$probe/bin" "$base"/{bin,atuin-fallback,shell/init,shell/nu/0}
  ${pkgs.coreutils}/bin/cp ${eonPackage}/libexec/eon/shell/eon.bashrc "$base/shell/"
  ${pkgs.coreutils}/bin/cp "$eon_nu" "$base/shell/nu/0/"
  printf '#!${pkgs.runtimeShell}\necho 100\nexit 3\n' > "$probe/bin/.eon-wrapped"
  ${pkgs.coreutils}/bin/chmod +x "$probe/bin/.eon-wrapped"
  expected="$base/bin:$host:$base/atuin-fallback"
  EON_SESSION_BIN="$base/bin" EON_CHECK_PATH="$expected" ${pkgs.bashInteractive}/bin/bash --norc -i -c '
    EON_SHELL_ATUIN=0 EON_SHELL_STARSHIP=0 EON_SHELL_ZOXIDE=0 EON_SHELL_CARAPACE=0 EON_SHELL_MISE=0
    source "$1"
    [[ $PATH == "$EON_CHECK_PATH" ]]' bash "$base/shell/eon.bashrc" || path_failures+=" Bash-mask"
  printf '%s\n' '$env.PATH = ($env.WANT | split row ":")' "source $base/shell/nu/0/eon.nu" > "$probe/check.nu"
  WANT="$expected" eon-nu --config "$probe/check.nu" -c '
    if ($env.PATH | str join ":") != $env.WANT { exit 1 }' || path_failures+=" Nu-mask"

  printf '[shell]\ncarapace = false\n' > "$EON_CONFIG_HOME/config.toml"
  bash_fallback='
    declare -F __atuin_history >/dev/null && [[ $_eon_atuin -ef $TAIL/atuin ]] || exit 1
    [[ $PATH == "$WANT" && ( $PATH == *::* || $(type -P atuin) -ef $TAIL/atuin ) ]]'
  nu_fallback='
    use std/assert
    assert (($env.config.keybindings | where name == atuin | get 0.event.cmd) =~ "atuin-fallback/atuin")
    assert equal ($env.PATH | str join ":") $env.WANT
    assert ("" in $env.PATH or (which atuin | get 0.path | path expand) == ($env.TAIL | path join atuin | path expand))'
  # An empty entry is the working directory. The plain command may find the
  # Atuin there, but Eon's hooks must not run it.
  for case in "$PATH:$tail|$PATH:$tail" \
    "$PATH:$TMPDIR/tail-alias:$skipped:$tail/|$PATH:$skipped:$tail" \
    "$PATH::$skipped:$tail|$PATH::$skipped:$tail"; do
    export WANT=''${case#*|}
    managed_bash "''${case%%|*}" "$bash_fallback" || fail "managed Bash lost the bundled Atuin: $case"
    managed_nu 4 "''${case%%|*}" "$nu_fallback" || fail "Nushell lost the bundled Atuin: $case"
  done
  atuin_calls "" "no host Atuin"

  for case in "$PATH:$tail:$skipped:$host:$later|$PATH:$skipped:$host:$later:$tail" \
    "$host::$PATH:$TMPDIR/tail-alias:$later|$host::$PATH:$later:$tail" \
    "$PATH:$host|$PATH:$host"; do
    export WANT=''${case#*|}
    for strict in ":" "set -eu"; do
      EON_CHECK_RC=$strict managed_bash "''${case%%|*}" '
        [[ $_eon_atuin == "$HOST" && $EON_ATUIN_PROBE == host && $PATH == "$WANT" ]] || exit 1
        [[ $(type -P atuin) == "$HOST" ]] || exit 1
        ${pkgs.coreutils}/bin/env | ${pkgs.gnugrep}/bin/grep -E "^(EON_|TERMINFO)" \
          | ${pkgs.diffutils}/bin/diff - "$HOME/atuin-env"' \
        || fail "managed Bash did not use the host Atuin after $strict: $case"
      [[ $(< "$HOME/atuin-init-path") == "$WANT" ]] || path_failures+=" Bash-host-init"
      atuin_calls "bind|init bash $init_flags
  bind|uuid" "managed Bash"
    done
    managed_nu 4 "''${case%%|*}" '
      use std/assert
      assert equal ($env.PATH | str join ":") $env.WANT
      assert equal (which atuin | get 0.path) $env.HOST
      $env.config.hooks.pre_prompt | last | get code | save --force ($env.HOME | path join atuin-hook.nu)' \
      || fail "Nushell did not take the host Atuin: $case"
    [[ $(< "$HOME/atuin-init-path") == "$WANT" ]] || path_failures+=" Nu-host-init"
    managed_nu 0 "$PATH" 'source ($nu.home-dir | path join atuin-hook.nu)
      use std/assert
      assert equal $env.EON_ATUIN_PROBE host
      let binding = $env.config.keybindings | where name == atuin | get 0.event.cmd
      assert ($binding | str contains $"run-external ($env.HOST | to nuon) search")' \
      || fail "Nushell's Atuin hook does not use the host Atuin: $case"
    atuin_calls "bind|init nu $init_flags" "Nushell"
  done

  # Bash searches the PATH that ~/.bashrc leaves, exported or not, set or not.
  EON_CHECK_RC='unset PATH; PATH=$EON_CHECK_PATH; set -eu' managed_bash "$PATH:$host" '[[ $_eon_atuin == "$HOST" ]]' \
    || fail "managed Bash did not search a PATH that is not exported"
  atuin_calls "bind|init bash $init_flags
  bind|uuid" "a PATH that is not exported"
  EON_CHECK_RC='unset PATH; set -eu' managed_bash "$PATH:$host" '[[ $_eon_atuin -ef $TAIL/atuin ]]' \
    || fail "managed Bash without a PATH lost the bundled Atuin"
  atuin_calls "" "no PATH"

  # A shell inside a managed shell chooses again from the same PATH.
  WANT="$PATH:$host:$tail" managed_bash "$PATH:$tail:$host" 'EON_CHECK_PATH=$PATH eon-bash -i -c \
    "[[ \$_eon_atuin == \"\$HOST\" && \$PATH == \"\$WANT\" ]]"' || fail "a nested Bash changed Atuin or PATH"
  atuin_calls "bind|init bash $init_flags
  bind|uuid
  bind|init bash $init_flags" "nested Bash"

  # Atuin's tmux popup hands `sh` a command string, so both paths are quoted.
  tools=${pkgs.lib.makeBinPath [ pkgs.coreutils pkgs.gnused pkgs.bash ]}
  managed_bash "$PATH:$host:$tools" '
    tmux() { while [[ $1 != -- ]]; do shift; done; "''${@:2}"; }
    __atuin_tmux_popup_check() { :; }
    READLINE_LINE="it'"'"'s" __atuin_search_cmd "two words"
    [[ $(< "$HOME/atuin-search-path") == "$PATH" ]]' \
    || fail "Atuin's tmux popup lost the host Atuin or PATH"
  atuin_calls "bind|init bash $init_flags
  bind|uuid
  bind|search two words -i" "the tmux popup"

  # ATUIN_NOBIND counts even when empty, and drops the key binding alone.
  ATUIN_NOBIND= managed_bash "$PATH:$host" '[[ $__atuin_bind_ctrl_r == false ]]' \
    || fail "managed Bash bound the host Atuin's keys with ATUIN_NOBIND set"
  ATUIN_NOBIND= managed_nu 4 "$PATH:$host" '
    if ($env.config.hooks.pre_prompt | last | get code) =~ "keycode: char_r" { exit 1 }' \
    || fail "Nushell bound the host Atuin's keys in its no-bind form"
  atuin_calls "1|init bash $init_flags
  |uuid
  1|init nu $init_flags" "no-bind shells"

  # Use the directory Runtime selects before native configuration, then
  # source its initializer after env.nu and the user's config.nu commands.
  nu_bindings() (
    unset ATUIN_NOBIND
    : > "$TMPDIR/env.nu"
    : > "$TMPDIR/config.nu"
    mode=1
    case $1 in
      set-env) echo '$env.ATUIN_NOBIND = ""' > "$TMPDIR/env.nu" ;;
      set-config) echo '$env.ATUIN_NOBIND = ""' > "$TMPDIR/config.nu" ;;
      remove-env)
        export ATUIN_NOBIND=1
        echo 'hide-env ATUIN_NOBIND' > "$TMPDIR/env.nu"
        mode=bind ;;
    esac
    dir=$(eon-nu -c 'print $env.NU_VENDOR_AUTOLOAD_DIR') || exit 1
    printf '%s\n' '$env.PATH = ($env.EON_CHECK_PATH | split row ":")' \
      "source $dir/eon.nu" >> "$TMPDIR/config.nu"
    search=$PATH:$tail
    if [[ $2 == host ]]; then search=$PATH:$host; fi
    EON_CHECK_PATH=$search CLIENT=$2 MODE=$mode eon-nu \
      --env-config "$TMPDIR/env.nu" --config "$TMPDIR/config.nu" -c '
        use std/assert
        let bind = $env.MODE == "bind"
        assert equal ("ATUIN_NOBIND" not-in $env) $bind
        if $env.CLIENT == "host" {
          let code = $env.config.hooks.pre_prompt | last | get code
          assert ($code =~ "EON_ATUIN_PROBE")
          assert equal ($code =~ "keycode: char_r") $bind
        } else {
          assert ($env.config.hooks.pre_execution | is-not-empty)
          assert equal ($env.config.keybindings | any {|key| $key.name == "atuin" }) $bind
        }' || exit 1
    if [[ $2 == host ]]; then atuin_calls "$mode|init nu $init_flags" "$1"; fi
  )
  binding_errors=
  for change in set-env remove-env set-config; do
    for client in host bundled; do
      ${pkgs.coreutils}/bin/rm -f "$HOME/atuin-calls"
      nu_bindings "$change" "$client" || binding_errors+=" $change/$client"
    done
  done
  test -z "$binding_errors" || fail "Nushell ignored ATUIN_NOBIND:$binding_errors"

  # An existing integration and [shell] atuin = false leave the host Atuin alone.
  EON_CHECK_RC='__atuin_history() { :; }' managed_bash "$PATH:$host" 'test -z "''${_eon_atuin-}"' \
    || fail "managed Bash replaced an existing Atuin integration"
  printf '[shell]\natuin = false\n' > "$EON_CONFIG_HOME/config.toml"
  managed_bash "$PATH:$tail:$host" \
    '! declare -F __atuin_history >/dev/null && [[ $(type -P atuin) == "$HOST" ]]' \
    || fail "managed Bash activated Atuin with [shell] atuin = false"
  ${pkgs.coreutils}/bin/rm "$EON_CONFIG_HOME/config.toml"
  managed_nu 0 "$PATH:$tail:$host" 'if (which atuin | get 0.path) != $env.HOST { exit 1 }' \
    || fail "Nushell without Atuin's integration hides the host Atuin"
  atuin_calls "" "disabled Atuin"

  # A host Atuin that fails is reported and never replaced by the bundled one.
  export WANT="$PATH:$host:$tail"
  for case in "fail|init failed (exit status: 1) broken" "empty|Eon does not support this init script" \
    "binary|invalid utf-8" "large|init printed more than 1 MiB" "hang|init did not finish within 1 second" \
    "slow|init did not finish within 1 second"; do
    export FAKE_ATUIN=''${case%%|*}
    mode=$FAKE_ATUIN error="eon: cannot initialize Atuin: $HOST: ''${case#*|}"
    managed_bash "$PATH:$tail:$host" '
      ! declare -F __atuin_history >/dev/null && declare -F __zoxide_hook >/dev/null &&
        [[ $PATH == "$WANT" ]]' 2> "$TMPDIR/atuin.log" || path_failures+=" Bash-$mode"
    managed_nu 4 "$PATH:$tail:$host" '
      if "atuin" in $env.config.keybindings.name or ($env.PATH | str join ":") != $env.WANT { exit 1 }
    ' 2>> "$TMPDIR/atuin.log" || path_failures+=" Nu-$mode"
    log=$(< "$TMPDIR/atuin.log")
    [[ $log == *"$error"*"$error"* && $log != *"$error"*"$error"*"$error"* ]] \
      || fail "each shell must report a failed host Atuin once: $mode: $log"
    # Two slow runs share one second. A loaded machine may cut the first, so nothing counts them.
    if [[ $mode == slow ]]; then ${pkgs.coreutils}/bin/rm -f "$HOME/atuin-calls"; continue; fi
    atuin_calls "bind|init bash $init_flags
  bind|init nu $init_flags" "a host Atuin that breaks with $mode"
  done
  export FAKE_ATUIN=old
  managed_bash "$PATH:$host" '[[ $_eon_atuin == "$HOST" && $EON_ATUIN_PROBE == host ]]' \
    || fail "managed Bash did not use a host Atuin without --disable-ai"
  managed_nu 4 "$PATH:$host" '
    if ($env.config.hooks.pre_prompt | last | get code) !~ "EON_ATUIN_PROBE" { exit 1 }' \
    || fail "Nushell did not use a host Atuin without --disable-ai"
  atuin_calls "bind|init bash $init_flags
  bind|init bash --disable-up-arrow
  bind|uuid
  bind|init nu $init_flags
  bind|init nu --disable-up-arrow" "a host Atuin without --disable-ai"
  unset FAKE_ATUIN
  cd "$TMPDIR"
  if [[ -n $path_failures ]]; then echo "managed PATH failures:$path_failures" >&2; fi
  ${shellPromptCheck} ${eonPackage} ${if pkgs.stdenv.isLinux then "${pkgs.util-linux}/bin/script" else "/usr/bin/script"} \
    - - ${pkgs.lib.makeBinPath [ pkgs.coreutils pkgs.gnused pkgs.gnugrep pkgs.gawk pkgs.ncurses pkgs.bashInteractive ]} \
    ${pkgs.bash}/bin/bash "$TMPDIR/stall.so" || path_failures+=" prompt"
  test -z "$path_failures" || fail "managed PATH or activation after native config and host init failures:$path_failures"
  ${pkgs.lib.optionalString pkgs.stdenv.isLinux ''
    ${shellPromptCheck} ${eonPackage} ${pkgs.util-linux}/bin/script \
      ${pkgs.bash-preexec}/share/bash/bash-preexec.sh ${pkgs.blesh}/share/blesh/ble.sh \
      ${pkgs.lib.makeBinPath [ pkgs.coreutils pkgs.gnused pkgs.gnugrep pkgs.gawk pkgs.ncurses pkgs.procps pkgs.bashInteractive ]} \
      ${pkgs.bash}/bin/bash ${proxyAtuin}/bin

    # Eon's Helix is built without Steel (EON-C9): hx runs no init.scm, from a
    # repository's .helix or from Eon's Helix directory. Helix needs a
    # terminal, which script gives it. A Steel build runs init.scm before
    # its first frame, so the check waits until Helix has drawn the file's
    # name.
    ${pkgs.coreutils}/bin/mkdir -p "$TMPDIR/repo/.helix" "$EON_CONFIG_HOME/helix"
    : > "$TMPDIR/repo/.helix/helix.scm"
    : > "$EON_CONFIG_HOME/helix/helix.scm"
    printf '(create-directory! "%s")\n' "$TMPDIR/repo-steel" > "$TMPDIR/repo/.helix/init.scm"
    printf '(create-directory! "%s")\n' "$TMPDIR/user-steel" > "$EON_CONFIG_HOME/helix/init.scm"
    (cd "$TMPDIR/repo" && TERM=xterm-256color exec ${pkgs.util-linux}/bin/script -qec 'hx notes.txt' /dev/null) \
      < /dev/null > "$TMPDIR/helix.log" 2>&1 &
    helix=$!
    drawn=
    for _ in $(${pkgs.coreutils}/bin/seq 600); do
      if ${pkgs.gnugrep}/bin/grep -aq 'notes\.txt' "$TMPDIR/helix.log"; then
        drawn=1
        break
      fi
      ${pkgs.coreutils}/bin/sleep 0.1
    done
    kill "$helix" 2> /dev/null || true
    wait "$helix" || true
    if test -z "$drawn" || test -e "$TMPDIR/repo-steel" || test -e "$TMPDIR/user-steel"; then
      ${pkgs.coreutils}/bin/tail -c 4096 "$TMPDIR/helix.log" | ${pkgs.coreutils}/bin/cat -v >&2
      test -n "$drawn" || fail "Helix did not draw notes.txt"
      test ! -e "$TMPDIR/repo-steel" \
        || fail "Helix ran the repository's .helix/init.scm"
      fail "Helix ran init.scm from Eon's Helix directory"
    fi
  ''}
  ${pkgs.coreutils}/bin/touch "$out"
''
