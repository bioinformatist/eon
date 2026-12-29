# The eon closure relinked to run on the host glibc without a namespace: every
# program interpreter becomes the x86-64 psABI path, store RUNPATH entries
# become $ORIGIN-relative, and absolute store symlinks become relative. The host
# supplies glibc, the Vulkan driver and Venus's Wayland client library, so glibc,
# Mesa, Wayland and what only they reference stay out of the tree. The gates hold
# every ELF to the glibc floor and resolve each NEEDED library inside the tree or
# on the declared host libraries. A copy of the static launcher replaces each
# makeWrapper script and applies the same environment relative to wherever the
# tree is.
#
# Each wrapper may add `relocated`, environment for the bundle only that names
# data roots its programs otherwise find through compiled-in store paths, and
# `hostRuntime`, when its program loads host drivers and so must take the
# libraries it links from the host. Each fallback is a link where a program
# looks when its compiled-in store path, the target, is missing.
#
# Each substitute ships a rebuild of a closure path under that path's name, for a
# library the floor would otherwise reject.
{ pkgs, eonPackage, installer, wrappers, wrapperArgs, fallbacks, venusDrivers, nvidiaIcdStager
, darwinFontNames }:
let
  inherit (pkgs) lib;
  excluded = [ pkgs.glibc venusDrivers pkgs.wayland nvidiaIcdStager ];
  glibcFloor = "2.39";
  substitutes = [
    {
      # ncurses built on glibc 2.42 calls that release's cfgetospeed.
      original = pkgs.ncurses;
      replacement = pkgs.ncurses.overrideAttrs {
        NIX_CFLAGS_COMPILE = "-include ${./ncurses-termios-speed.h}";
      };
    }
  ];
  shipped = path: !lib.any (package: lib.hasPrefix "${package}/" path) excluded;
  # Prefix entries in excluded paths leave with them; the tree gate requires every other value.
  bundleEnvironment =
    { environment, relocated ? { }, ... }:
    assert lib.assertMsg (!(environment ? unset || relocated ? unset))
      "the bundle launcher does not support unset wrapper variables";
    {
      set = environment.set or { } // relocated.set or { };
      setDefault = environment.setDefault or { } // relocated.setDefault or { };
      prefix = lib.filterAttrs (_: paths: paths != [ ]) (
        lib.mapAttrs (_: lib.filter shipped) (
          lib.zipAttrsWith (_: lib.concatLists) [
            (environment.prefix or { })
            (relocated.prefix or { })
          ]
        )
      );
    };
  bundleWrappers = map (
    wrapper:
    wrapper
    // {
      environment = bundleEnvironment wrapper;
      target = "${dirOf wrapper.program}/.${baseNameOf wrapper.program}-wrapped";
    }
  ) wrappers;
  eonWrapper = lib.findFirst (wrapper: wrapper.program == "${eonPackage}/bin/eon")
    (throw "bundle relink requires Eon's wrapper") bundleWrappers;
  probeDirectory = "${eonPackage}/share/eon/doctor-probes";
  probeTargets = {
    hx = eonWrapper.environment.set.EON_HX;
    infocmp = eonWrapper.environment.set.EON_INFOCMP;
  };
  relativeLink = link: target: ''
    ln -s "$(realpath -s -m --relative-to="$out${dirOf link}" "$out${target}")" "$out${link}"
  '';
  paths =
    environment:
    lib.attrValues (environment.set or { } // environment.setDefault or { })
    ++ lib.concatLists (lib.attrValues (environment.prefix or { }));
  # The compiled-in store paths the tree stands in for, which programs may still probe.
  # Set-only locators have no compiled-in fallback and must never probe the host store.
  replaced =
    map (fallback: fallback.target) fallbacks
    ++ lib.concatMap (wrapper: paths ((wrapper.relocated or { }) // { set = { }; })) wrappers;

  # The launcher prefixes each store path with the tree root, so a value must be a store
  # path that needs no escaping in Rust and holds no separator.
  literal =
    value:
    assert lib.assertMsg (builtins.match "[A-Za-z0-9+._?=/-]+" value != null)
      "launcher table value needs escaping: ${value}";
    ''"${value}"'';
  storePath =
    value:
    assert lib.assertMsg (lib.hasPrefix "${builtins.storeDir}/" value)
      "launcher table value is not a store path: ${value}";
    literal value;
  pairs = render: attrs: "&[${lib.concatStrings (lib.mapAttrsToList (name: value: "(${literal name}, ${render value}), ") attrs)}]";
  table = pkgs.writeText "eon-launcher-table.rs" ''
    const WRAPPERS: &[Wrapper] = &[
    ${lib.concatMapStrings (wrapper: ''
      Wrapper {
          program: ${storePath wrapper.program},
          target: ${storePath wrapper.target},
          set: ${pairs storePath wrapper.environment.set},
          set_default: ${pairs storePath wrapper.environment.setDefault},
          prefix: ${pairs (paths: "&[${lib.concatMapStringsSep ", " storePath paths}]") wrapper.environment.prefix},
      },
    '') bundleWrappers}];
  '';
  launcher = pkgs.pkgsStatic.rustPlatform.buildRustPackage {
    pname = "eon-launcher";
    version = (builtins.fromTOML (builtins.readFile ../launcher/Cargo.toml)).package.version;
    src = lib.fileset.toSource {
      root = ../launcher;
      fileset = lib.fileset.unions [
        ../launcher/Cargo.toml
        ../launcher/Cargo.lock
        ../launcher/src
      ];
    };
    cargoLock.lockFile = ../launcher/Cargo.lock;
    cargoBuildFlags = [ "--bin" "eon-launcher" ];
    cargoTestFlags = [ "--bin" "eon-launcher" ];
    EON_LAUNCHER_TABLE = table;
  };

  relink = pkgs.rustPlatform.buildRustPackage {
    pname = "eon-relink";
    version = (builtins.fromTOML (builtins.readFile ../relink/Cargo.toml)).package.version;
    src = lib.fileset.toSource {
      root = ../relink;
      fileset = lib.fileset.unions [
        ../relink/Cargo.toml
        ../relink/Cargo.lock
        ../relink/src
      ];
    };
    cargoLock.lockFile = ../relink/Cargo.lock;
    # The tests shape and inspect a real ELF.
    nativeBuildInputs = [ pkgs.binutils pkgs.patchelf ];
  };
  closure = pkgs.closureInfo { rootPaths = [ eonPackage ]; };
  tree = pkgs.runCommand "eon-bundle-relink" {
    nativeBuildInputs = [ relink pkgs.binutils pkgs.patchelf ];
  } ''
    hostLibraries=(--host-library libgcc_s.so.1 --host-library libwayland-client.so.0)
    for library in ${pkgs.glibc}/lib/*.so.*; do
      hostLibraries+=(--host-library "''${library##*/}")
    done
    eon-relink --registration ${closure}/registration --root ${eonPackage} \
      ${lib.concatMapStringsSep " " (package: "--exclude ${package}") excluded} \
      ${lib.concatMapStrings (wrapper: "--host-runtime ${wrapper.target} ") (
        lib.filter (wrapper: wrapper.hostRuntime or false) bundleWrappers
      )} \
      ${lib.concatMapStrings ({ original, replacement }: "--substitute ${original}=${replacement} ") substitutes} \
      --glibc-floor ${glibcFloor} "''${hostLibraries[@]}" "$out"
    # The static bootstrap ships unchanged; only its launcher-supplied locator relocates.
    cp -a ${installer} "$out${installer}"
    ${lib.concatMapStrings ({ link, target }: ''
      ${relativeLink link target}
      test -d "$out${link}/"
    '') fallbacks}
    mkdir "$out${probeDirectory}"
    ${lib.concatStrings (lib.mapAttrsToList (name: target: ''
      ${relativeLink "${probeDirectory}/${name}" target}
      test -x "$out${probeDirectory}/${name}"
    '') probeTargets)}

    if [[ "$(readelf -l ${launcher}/bin/eon-launcher)" == *INTERP* ]]; then
      echo "the launcher must be static" >&2
      exit 1
    fi
    ${lib.concatMapStrings (wrapper: ''
      grep -qF 'exec -a "$0" "${wrapper.target}"' "$out${wrapper.program}"
      install -m 555 ${launcher}/bin/eon-launcher "$out${wrapper.program}"
    '') bundleWrappers}
    if grep -rlF 'exec -a "$0"' "$out/nix/store"; then
      echo "makeWrapper scripts remain outside the launcher table" >&2
      exit 1
    elif test $? != 1; then
      exit 1
    fi
    for path in ${lib.escapeShellArgs (lib.concatMap (wrapper: paths wrapper.environment) bundleWrappers)}; do
      if [[ ! -e "$out$path" ]]; then
        echo "launcher value is not in the tree: $path" >&2
        exit 1
      fi
    done
  '';

  # A host without Nix as far as the tree can tell: this nixpkgs glibc stands in for the
  # host glibc and its loader sits at the psABI path; no other store path is visible. The
  # tree needs no namespace; the check uses bwrap only to build that host.
  host = lib.escapeShellArgs [
    "--ro-bind" "${pkgs.glibc}" "${pkgs.glibc}"
    "--ro-bind" "${pkgs.glibc}/lib/ld-linux-x86-64.so.2" "/lib64/ld-linux-x86-64.so.2"
    "--ro-bind" "${pkgs.pkgsStatic.strace}/bin/strace" "/strace"
    "--dev" "/dev"
    "--proc" "/proc"
    "--clearenv"
  ];
  busybox = "${pkgs.pkgsStatic.busybox}/bin/busybox";
  isVenus = wrapper: baseNameOf wrapper.program == "eon-venus";
  venus = lib.findFirst isVenus (throw "missing Venus wrapper") wrappers;
  bundled = bundleEnvironment venus;
  writes = env: lib.attrNames (env.set // env.prefix);
  nixWrites = [
    "EON_VENUS_UI_FONT_DIR" "FONTCONFIG_FILE" "LD_LIBRARY_PATH" "XDG_DATA_DIRS" "VK_DRIVER_FILES"
  ];
  # Inputs for comparing each launcher with makeWrapper as NAME VALUE pairs: unset, empty,
  # and set to a value the launcher must replace, keep or move to the front. @ROOT@ stands
  # for the tree root.
  cases =
    environment:
    let
      assigned = environment.set // environment.setDefault;
    in
    [
      [ ]
      (lib.concatMap (name: [ name "" ]) (lib.attrNames (assigned // environment.prefix)))
      (lib.concatLists (
        lib.mapAttrsToList (name: _: [ name "/custom" ]) assigned
        ++ lib.mapAttrsToList (name: paths: [ name "/x:@ROOT@${lib.last paths}:/y" ]) environment.prefix
      ))
    ];
in
{
  inherit tree glibcFloor launcher;
  launcherPrograms = map (wrapper: wrapper.program) bundleWrappers;
  excluded = map toString excluded;
  substituted = map (lib.mapAttrs (_: toString)) substitutes;
  launch = pkgs.runCommand "eon-bundle-launch" {
    nativeBuildInputs = [ pkgs.bubblewrap pkgs.makeWrapper pkgs.jq ];
  } ''
    mkdir -p home/host
    # Runs COMMAND with the tree at ROOT into the file actual, and fails on any store path
    # the trace touches outside the stand-in host glibc and the replaced compiled-in paths.
    run() {
      local root=$1
      shift
      bwrap ${host} --ro-bind ${tree} "$root" --bind "$PWD/home" /home/eon \
        --setenv HOME /home/eon --setenv PATH "$root${eonPackage}/libexec/eon/bin" \
        -- /strace -f -qq -s 4096 -e trace=%file -o /home/eon/trace "$@" > actual
      if grep -F '"${builtins.storeDir}/' home/trace |
        grep -vF ${lib.concatMapStringsSep " " (path: "-e '\"${path}'") ([ "${pkgs.glibc}/" ] ++ replaced)}; then
        echo "the tree looked up a store path" >&2
        exit 1
      fi
    }
    # Runs the managed COMMAND from the Nix product into the file expected.
    reference() {
      HOME="$PWD/home" ${eonPackage}/libexec/eon/bin/"$@" > expected
    }
    terminfo='for term in eon xterm-256color; do "$0" -T $term colors; done'
    for root in /opt/eon /srv/moved/eon; do
      for arguments in versions --help; do
        run "$root" "$root${eonPackage}/bin/eon" $arguments
        ${eonPackage}/bin/eon $arguments | cmp - actual
      done
      run "$root" "$root${eonPackage}/bin/eon" doctor --json
      jq -e '.checks | any(.id == "terminal" and .status == "PASS")
        and any(.id == "editor" and .status == "PASS")' actual >/dev/null
      jq -e '.nvidia_icd.state == "bundle-host" and .nvidia_icd.fallback_reason == null' actual >/dev/null
      for command in nu bash eon-nu eon-bash; do
        run "$root" "$command" --version
        reference "$command" --version
        cmp expected actual
      done
      # Helix loads a grammar and its highlight queries from its runtime.
      run "$root" hx --health bash
      test "$(grep -cE '^(Tree-sitter parser|Highlight queries): .*✓' actual)" = 2
      # ncurses finds Orbit's terminal type and its own.
      run "$root" eon-bash -c "$terminfo" "$root${pkgs.ncurses}/bin/tput"
      reference eon-bash -c "$terminfo" ${pkgs.ncurses}/bin/tput
      cmp expected actual
      # zoxide runs fzf from the PATH; the filter keeps fzf off the terminal.
      run "$root" eon-bash -c "zoxide add $root && _ZO_FZF_OPTS=--filter=$root zoxide query --interactive"
      test "$(cat actual)" = "$root"
      # The history hook of a managed shell runs the Atuin that Eon chose: the fallback inside
      # the tree, or a host's, which records its calls.
      tail="$root${eonPackage}/libexec/eon/atuin-fallback/atuin"
      nu="eon-nu --config $root${eonPackage}/libexec/eon/shell/nu"
      printf '#!%s\nprintf "%%s\\n" "$*" >> /home/eon/atuin-calls\nexec %s "$@"\n' \
        "$root${pkgs.bashInteractive}/bin/bash" "$tail" > home/host/atuin
      chmod +x home/host/atuin
      for chosen in "$tail" /home/eon/host/atuin; do
        rm -f home/atuin-calls
        : > home/hook.nu
        path=/home/eon/none mask=4 calls=
        if [[ $chosen != "$tail" ]]; then
          path=/home/eon/host mask=0 calls=2
          run "$root" eon-bash -c "PATH=\$PATH:$path $nu/4/eon.nu -c '
            \$env.config.hooks.pre_prompt | last | get code | save --force /home/eon/hook.nu'"
        fi
        run "$root" eon-bash -c "PATH=\$PATH:$path eon-bash -ic '
          type -P atuin; __atuin_preexec moved; [[ -n \$ATUIN_HISTORY_ID ]] && echo hooks'"
        printf '%s\n' "$chosen" hooks | cmp - actual
        run "$root" eon-bash -c "PATH=\$PATH:$path $nu/$mask/eon.nu -c '
          source /home/eon/hook.nu
          print (which atuin | get 0.path)
          commandline edit moved
          do --env (\$env.config.hooks.pre_execution | last)
          if (\$env.ATUIN_HISTORY_ID | is-not-empty) { print hooks }'"
        printf '%s\n' "$chosen" hooks | cmp - actual
        test "$(grep -cxF 'history start -- moved' home/atuin-calls)" = "$calls"
      done
    done

    # Inside a pane, infocmp must see the shell's search path before Eon repairs it.
    mkdir home/empty
    info="$root${lib.head eonWrapper.environment.prefix.TERMINFO_DIRS}"
    for dirs in unset /home/eon/empty "$info"; do
      setting=()
      if [[ $dirs != unset ]]; then setting=(--setenv TERMINFO_DIRS "$dirs"); fi
      result=0
      bwrap ${host} --ro-bind ${tree} "$root" --bind "$PWD/home" /home/eon \
        --setenv PATH "$root${eonPackage}/libexec/eon/bin" \
        --setenv HOME /home/eon --setenv EON_TERMINAL pane --setenv TERM eon \
        "''${setting[@]}" -- "$root${eonWrapper.program}" doctor --json > diagnosis || result=$?
      status=$(jq -er '.checks[] | select(.id == "terminal") | .status' diagnosis)
      echo "$dirs $status $result" | tee -a terminal-results
    done
    printf '%s\n' 'unset FAIL 1' '/home/eon/empty FAIL 1' "$info PASS 0" | diff -u - terminal-results

    # A shell can remember the session link after the installed launcher takes
    # first place on PATH. Only update may execute the replacement.
    session="$root${eonPackage}/libexec/eon/bin"
    mkdir -p home/remembered home/prefix/bin
    ln -s "$session/eon" home/remembered/eon
    cat > home/prefix/bin/eon <<'EOF'
    #!/bin/sh
    echo "$EON_UPDATE_HANDOFF $*" >> "$HOME/calls"
    EOF
    chmod +x home/prefix/bin/eon
    remembered() {
      bwrap ${host} --ro-bind ${tree} "$root" --bind "$PWD/home" /home/eon \
        --ro-bind ${busybox} /bin/sh --setenv HOME /home/eon --setenv PATH "$path" \
        --argv0 eon -- /home/eon/remembered/eon "$@"
    }
    for path in "$session:/home/eon/prefix/bin" "/home/eon/prefix/bin:$session"; do
      : > home/calls
      result=0
      remembered update --check || result=$?
      remembered doctor --json > diagnosis || result=$?
      cat home/calls
      jq '.checks[] | select(.id == "update")' diagnosis
      printf '%s\n' '1 update --check' | cmp - home/calls
      jq -e '.checks[] | select(.id == "update") |
        .status == "PASS" and (.message | contains("external"))' diagnosis >/dev/null
      test "$result" = 0
    done

    # An explicit product argv[0] wins over an alias, even through the session link.
    bundled_cli() {
      bwrap ${host} --ro-bind ${tree} "$root" --bind "$PWD/home" /home/eon \
        --setenv HOME /home/eon --setenv PATH "$session" "$@" </dev/null
    }
    failures=0
    if ! bundled_cli --argv0 eon -- "$session/eon-commands" doctor --json > diagnosis ||
       ! jq -e '.checks | any(.id == "terminal")' diagnosis >/dev/null; then
      echo "bare eon dispatched as eon-commands" >&2
      failures=1
    fi
    result=0
    bundled_cli --setenv EON_LAUNCH_FACTS "" --setenv EON_TERMINAL pane --setenv TERM eon \
      -- "$session/eon" doctor --json > diagnosis || result=$?
    if [[ $result != 1 ]] || ! jq -e '.checks | any(.id == "terminal" and .status == "FAIL")' diagnosis >/dev/null; then
      echo "inherited launch facts masked missing terminfo" >&2
      failures=1
    fi
    # Deny both ways of rereading auxv. A static target needs no loader file opens.
    if ! bundled_cli --ro-bind ${pkgs.pkgsStatic.strace}/bin/strace "$root${eonWrapper.target}" \
        -- /strace -qq -o /dev/null --inject=prctl:error=EINVAL --inject=open,openat:error=EACCES \
        --argv0=eon -- "$session/eon" -V; then
      echo "bare eon failed without auxv access" >&2
      failures=1
    fi
    test "$failures" = 0

    # The dispatch name is eon, but maintenance still needs the actual alias chain.
    ln -s "$session/eon-commands" home/outer-alias
    for alias in "$session/eon-commands" /home/eon/outer-alias; do
      for path in "$session:/home/eon/prefix/bin" "/home/eon/prefix/bin:$session"; do
        : > home/calls
        via_alias=(--ro-bind ${busybox} /bin/sh --setenv PATH "$path" --argv0 eon -- "$alias")
        result=0
        bundled_cli "''${via_alias[@]}" update --check || result=$?
        bundled_cli "''${via_alias[@]}" doctor --json > diagnosis || result=$?
        echo "maintenance via $alias on $path"
        cat home/calls
        jq '.checks[] | select(.id == "update")' diagnosis
        printf '%s\n' '1 update --check' | cmp - home/calls
        jq -e '.checks | any(.id == "update" and .status == "PASS" and
          (.message | contains("external")))' diagnosis >/dev/null
        test "$result" = 0
      done
    done

    # A wrapper addition must also be restorable by native_command.
    sed -n '/^const VENUS_VARIABLES:/,/^];/p' ${../venus/src/native_command.rs} > restorable
    for name in ${lib.escapeShellArgs (nixWrites ++ writes venus.environment ++ darwinFontNames ++ writes bundled ++ lib.attrNames bundled.setDefault)}; do
      grep -Fq "\"$name\"" restorable || { echo "Venus cannot restore $name" >&2; exit 1; }
    done
    # Observe the Nix wrapper at exec with an empty driver host.
    substitute ${venus.program} "$TMPDIR/printenv" \
      --replace-fail 'prepare / ' "prepare \"$PWD/home/host\" " \
      --replace-fail '${dirOf venus.program}/.eon-venus-wrapped' '${pkgs.coreutils}/bin/printenv'
    for saved in - + +/custom nested; do
      inputs=()
      for name in ${lib.escapeShellArgs nixWrites}; do
        case $saved in
          nested) inputs+=("$name=/outer" "EON_VENUS_SAVED_$name=+/custom") ;;
          +*) inputs+=("$name=''${saved#+}") ;;
        esac
      done
      env -i "''${inputs[@]}" ${pkgs.bash}/bin/bash "$TMPDIR/printenv" > actual
      for name in ${lib.escapeShellArgs nixWrites}; do
        grep -Fxq "EON_VENUS_SAVED_$name=''${saved/nested/+/custom}" actual
        grep -Eq "^$name=${builtins.storeDir}/" actual
      done
    done

    # Each launcher must hand its target the environment makeWrapper builds from the same
    # definition, with store paths under the tree root. busybox stands in for the target
    # and prints what it receives.
    # The shell and bwrap add these themselves.
    received() {
      grep -Ev '^(_|SHLVL|PWD|OLDPWD)=' | sort
    }
    compare() {
      local program=$1 target=$2 root=/opt/eon reference=() launched=()
      local -A supplied=()
      shift 2
      while (($#)); do
        supplied[$1]="''${2//@ROOT@/}"
        reference+=("$1=''${2//@ROOT@/}")
        launched+=(--setenv "$1" "''${2//@ROOT@/$root}")
        shift 2
      done
      if [[ $program == ${eonWrapper.program} ]]; then
        local original=-
        if [[ -v supplied[TERMINFO_DIRS] ]]; then original="+''${supplied[TERMINFO_DIRS]}"; fi
        reference+=("EON_LAUNCH_SAVED_TERMINFO_DIRS=$original")
      elif [[ $program == ${venus.program} ]]; then
        for name in ${lib.escapeShellArgs (writes bundled)}; do
          if [[ ! -v supplied[EON_VENUS_SAVED_$name] ]]; then
            local original=-
            if [[ -v supplied[$name] ]]; then original="+''${supplied[$name]}"; fi
            reference+=("EON_VENUS_SAVED_$name=$original")
          fi
        done
        ${lib.concatStrings (lib.mapAttrsToList (name: path: ''
          if [[ ! -v supplied[${name}] ]]; then
            reference+=("EON_VENUS_SAVED_${name}=-" "EON_VENUS_SAVED_DEFAULT_${name}=${path}")
          fi
        '') bundled.setDefault)}
      fi
      env -i "''${reference[@]}" "$PWD/env" |
        sed "s|${builtins.storeDir}/|$root${builtins.storeDir}/|g" | received > expected
      bwrap ${host} --ro-bind ${tree} "$root" --ro-bind ${busybox} "$root$target" \
        "''${launched[@]}" --argv0 env -- "$root$program" | received > actual
      diff -u expected actual
    }
    ${lib.concatMapStrings (wrapper: ''
      makeWrapper ${busybox} env --inherit-argv0 ${wrapperArgs wrapper.environment}
      ${lib.concatMapStrings (inputs: ''
        compare ${lib.escapeShellArgs ([ wrapper.program wrapper.target ] ++ inputs)}
      '') (cases wrapper.environment ++ lib.optional (isVenus wrapper)
        (lib.concatMap (name: [ name "/outer" "EON_VENUS_SAVED_${name}" "+/custom" ]) (writes bundled)))}
    '') bundleWrappers}
    # A nested launch can inherit an absent marker after the person changed the default.
    ${lib.concatStrings (lib.mapAttrsToList (name: path: ''
      for value in "" /custom "/opt/eon${path}"; do
        bwrap ${host} --ro-bind ${tree} /opt/eon \
          --ro-bind ${busybox} /opt/eon${dirOf venus.program}/.eon-venus-wrapped \
          --setenv ${name} "$value" --setenv EON_VENUS_SAVED_${name} - \
          --argv0 env -- /opt/eon${venus.program} > actual
        grep -Fxq "${name}=$value" actual
        if [[ $value == "/opt/eon${path}" ]]; then
          grep -Fxq 'EON_VENUS_SAVED_${name}=-' actual
        elif grep '^EON_VENUS_SAVED_${name}=' actual; then
          exit 1
        fi
      done
    '') bundled.setDefault)}
    # Pass the actual outer environment to a launcher under a different root.
    inherited=()
    for root in /opt/eon /srv/moved/eon; do
      bwrap ${host} --ro-bind ${tree} "$root" \
        --ro-bind ${busybox} "$root${dirOf venus.program}/.eon-venus-wrapped" \
        "''${inherited[@]}" --argv0 env -- "$root${venus.program}" > nested
      ${lib.concatStrings (lib.mapAttrsToList (name: path: ''
        grep -Fxq '${name}=/opt/eon${path}' nested
        grep -Fxq 'EON_VENUS_SAVED_DEFAULT_${name}=/opt/eon${path}' nested
        grep -Fxq 'EON_VENUS_SAVED_${name}=-' nested || {
          echo "$root lost the absence marker for ${name}" >&2
          exit 1
        }
      '') bundled.setDefault)}
      while IFS='=' read -r name value; do
        inherited+=(--setenv "$name" "$value")
      done < nested
    done
    stat -c 'PASS bundle launch (eon-launcher bytes: %s)' ${launcher}/bin/eon-launcher
    touch "$out"
  '';
}
