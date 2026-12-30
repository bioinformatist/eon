# Changelog

Changes to rota (`rota-cli`) that a user of its commands or configuration can
see.

## Unreleased

- `eon agent launch --pane` reports recorded startup holds (75) and refusals (69)
  with reasons for direct launches and warns about duplicate agents when a failed
  or incomplete create reply leaves a wrapped launch uncertain (eon-k4zy1).
- Both checks of `eon agent launch --pane` now resolve relative paths in
  `[backends.cap.env]` from the caller's folder, even when the target tab
  uses a different folder (eon-mfg5h).
- When a backend fills up or its process count becomes unreadable during
  preparation, `rota launch` and `rota run` report the final reason in both
  the terminal and the decision log (eon-zcrdo).
- Closing an output pipe no longer interrupts `rota --help`, `rota retire --help`,
  `rota status` or `rota launch`, including dry runs (eon-py5re).
- `rota run` checks the brief and working directory paths before admission,
  stops workers across subgroups and keeps the command's exit status when the
  main process exits and its cgroup entry shows the unit root itself as deleted
  (eon-4yvtp, eon-6g8tq).
- On Linux, rota can now release a slot even when a full terminal cuts off
  the warning that a process survived KILL (eon-f396u).
- Heavy jobs now use the queue’s command matching and resolved paths for memory
  limits, keep Rune throttling, and report memory helper output failures (eon-fdyeb).
- Quiet grants return `unknown` on final slot read errors, status shows mismatched
  queue locks, and job log warnings name the program (eon-w3chq).
- After an interruption, the quiet scheduler finishes a release or manual extension and
  removes any extra wait from a grant that never took effect (eon-xrbte).
- If a quiet grant fails before its journal entry becomes visible, the scheduler restores
  the previous deadline and keeps manual holds, even with a matching owner and deadline (eon-fhp2z).
- If a folder sync fails while a busy quiet window is rebooked, the scheduler retries
  on the next tick and wakes the agent once (eon-jeihv).
- `rota retire NAME` stops if `NAME-work` or `NAME-target` has an unfinished
  session or the guard finds a `.git` entry in an inspected directory (eon-cialu).
  If the guard stops cleanup partway through, the remaining files stay and the report
  shows what was already removed (eon-qpoke).
- Quiet windows no longer send a second end notice after invalid inbox bytes or wake the agent
  twice when a manual end interrupts rebooking (eon-cxzbc).

- Booked quiet windows keep their place after a temporary inbox read failure or a failed
  update to the active grant before notification (eon-2c440).
- A full stderr pipe can no longer stall slot cleanup when rota warns
  that a process survived KILL. If rota cannot reopen the pipe, it skips the
  warning (eon-jahk6).

- Action needed: for quiet windows, set `state_file` to `<dir>/boat-state/last-pick`,
  where `<dir>` is `slots.quiet.fleet_state_dir` or, if unset, `slots.legacy_dir`.
  Set the first if neither is set. If you have state to keep, stop the scheduler,
  all jobs and every other `rota` or `eon agent` command, such as `eon agent run`,
  before changing `state_file`. Move rota's state from the old directory,
  including hidden files, into `<dir>/boat-state/` (mode `0700`) without
  overwriting existing files. The scheduler and jobs must
  use the same queue lock. If the lock is missing or the locks differ, grants
  are refused and bookings stay queued. `slot quiet grant` also returns `busy`
  if a job took a slot after the drain and still holds it (eon-qctf2).

- Queue and audit logs separate new entries from partial lines, and after two seconds waiting
  for a log lock, jobs skip the event with a warning while explicit `record-start` and
  `record-end` commands return an error (eon-qctf2).

- If booking stops after raising the quiet deadline but before saving the grant, a direct replacement
  no longer inherits that deadline, and if replacement stops just after releasing a waiting booking,
  a queued window returns to the queue and a fixed-start window keeps its place (eon-mg4ya).

- An unannounced quiet window that ended while the scheduler was down stays expired when it restarts (eon-9j83z).

- `slot ls` no longer repeats running jobs as waiters. Failed queue writes
  preserve other jobs' lines. For a local job, a stop signal still works
  while the grant message waits on a full pipe or socket or a paused
  terminal. If rota cannot reopen the pipe or terminal, it can skip the message.
  The quiet scheduler retries read errors and `slot quiet status` reports
  them as JSON with exit 2. To fix loose Quarry log permissions, run
  `chmod 600 quarry-quiet-pass.jsonl` in the fleet state directory or,
  if unset, the legacy directory. If the file exceeds 16 MiB, move it
  aside while no job is running. (eon-07hts, eon-g2jp3)

- Local and remote jobs respect the later quiet hold in the fleet and legacy
  folders. A local runner must honor any hold that starts after handoff.
  Quiet reports count only time held and status queries write
  nothing. Invalid times are refused and changing the requested duration
  leaves the original wait intact. `slot quiet run` now rejects `--now` and
  `slot quiet book` rejects `--booked-start` (`eon-mswqu`, `eon-ru825`).

- In a terminal, `rota slot run` now passes TERM, INT and HUP sent to the
  wrapper to its direct command and holds the slot until the command exits
  (`eon-gnb9g`). A command that handles Ctrl+C can continue and return its
  own status. In a terminal, processes the command started can keep running
  after it exits and the slot is free. Without a terminal, the wrapper also
  stops and waits for adopted children (`eon-unoxy`). Allow 60 seconds before
  escalation to KILL.
  Killing the wrapper with KILL (`eon-a66un`) or running where it cannot
  supervise children can still leave work running after the slot is released.

- `retire` no longer refuses because an unrelated process has mapped an io_uring
  or has a name that is not valid UTF-8, or, as root, because of kernel threads
  if `/proc/PID/status` has the `Kthread:` line. When it cannot inspect a process
  of the same user, it looks up to five times, 20 ms apart, before it refuses, so
  a process that ends in that time is no obstacle. It now also refuses when a
  process's main thread has ended but other threads still run, instead of
  skipping that process (`eon-bvir6`).
- `retire` takes every name that `launch --name` takes, also one with a dot, and
  `--project` takes a project name that starts with one hyphen. A name that starts
  with two is refused there, because it can be an option. It keeps the
  `CACHEDIR.TAG` that a new build writes when `retire` found the target empty, or
  when the build rewrote the tag before the removal. Thousands of store links in
  one folder no longer use up the open files (`eon-w93gm`).
- When `--wait` runs out during an admission, `launch` and `run` now hold with
  exit 75, also with `--dry-run`. After the deadline the admission reads no
  further backend and starts no quota `refresh`, folder-trust write or `prepare`
  command. A project guard, a backend check or a `prepare` command that already
  runs may still finish late. An already-started backend check may finish its
  access and quota commands, except that no `refresh` starts late. The new hold
  reason is `wait deadline expired`. No attempt starts at the deadline any more.
  When the next retry would leave less than 10 seconds and more than 10 seconds
  are left, an attempt starts 10 seconds before the deadline. With the default
  retry interval, a wait of 10 seconds or less looks once. Work after admission
  is unchanged (`eon-ud05w`).
- `inbox` saves `-h` and `--help` in option values and message text, delivers
  answers when the target file contains non-UTF-8 bytes or an earlier message
  quotes the answer, and exits 2 for an unknown argument before a help flag
  (`eon-izn9v`).
- `launch` and `run` refuse an empty or blank prompt file with exit 2 instead of
  starting an agent without a task (`eon-eon-agent-lr8sx.50`,
  `eon-eon-agent-lr8sx.51`). `run` also refuses one over 1 MiB with exit 2
  (`eon-eon-agent-lr8sx.52`).
- `eon agent launch --pane` (experimental, Eon host only; `eon agent --help` now
  lists it, `rota --help` is unchanged) takes `--tab TAB`, and `--project` is
  optional: with neither, the pane opens in the caller's tab. Relative `trusted_settings`,
  `required_files` and `excluded_roots` paths now resolve against the caller's
  folder, as `state_file` and `log_file` do, instead of the tab's folder. Exit 2,
  `caller-required` and `choose-directory-first` are passed on as refusals that
  created nothing, a lost answer (exit 4) warns that a pane may exist, and every
  failure after the pane ID is known names the pane
  (`eon-eon-agent-lr8sx.39.8`).
- `launch --popup` starts Claude Code in a new session when its backend has no
  `popup_command`, instead of `claude --resume`. To keep the session picker, set
  `popup_command = ["claude", "--resume"]` (`eon-agent-popup-resume-p681`).
- `launch --popup` no longer skips an `agy` backend without `popup_command`. If
  `popup_backend` is not set, it starts an available `agy` where that backend
  stands before the one it started, or where that one was the fallback. This `agy`
  has no `--sandbox` unless `popup_command` sets it, as the example now does
  (`eon-eon-agent-lr8sx.32`).
- The default configuration path ignores an empty or relative `HOME` instead of
  using `.config/rota/config.toml` under the current directory (eon-bhnoj).
- A backend `cap` scan does not count a program whose main thread has exited,
  even if other threads are still running.
  It treats a missing working-directory link (`NotFound`) as exit. For other
  errors reading that link or any error reading the environment, it skips a
  match only after confirming exit or a change of owner. An unrelated program
  can block one launch attempt if it exits before the scan can rule it out.
  Retrying after it exits starts a fresh scan (`eon-jz815`, `eon-50b3i`).
- `launch`, `run`, `ps`, `slot` and `status` print the usage and exit 0 for
  `--help` and `-h`. The example configuration adds `code-review`, a review-only
  Codex backend whose interactive commands use `-s read-only -a on-request`
  (eon-fl52k).
- Fleet/experimental interactive pane launch (`eon agent launch --pane`,
  EON-C40 clauses 5 and 9, `eon-4q2ww`, Eon host only, hidden from user
  `--help`): pre-checks admission (quota floors, refresh, stale-reading rules,
  caps, and decision-log recording on holds and early refusals) before
  targeting the project's first non-pending tab via unfocused `eon pane create
  --tab TAB --no-focus --` or creating a single-pane unfocused tab via
  `eon tab create --dir REPO --no-focus --`, forwards canonical config and
  caller-base paths so relative `state_file`/`log_file` resolve identically
  across tab directories, pins `--name` (`<= 24` chars) and optional `--bead`
  tag, closes and confirms gone any pane whose inner admission holds or
  refuses before exiting 75/69 (or exits 1 `pane-close-failed` when cleanup
  cannot be confirmed), polls `eon session --json` within optional
  `[pane].check_seconds` (2 to 3600, default 90; optional `[pane].wrapper`
  prefix expanding `{name}`, `{bead}`, `{model}`, `{effort}`), and registers
  `--bead` launches with `inbox::register_watch` (warning only on failure).
  Leads are now admitted by `launch --pane` as well as in-terminal `launch`.
  Older builds reject `[pane]`: stage with `EON_CONFIG_HOME` or upgrade every
  reader of a shared config before adding it.

- Fleet/experimental catalog models and role aliases (EON-C40 clause 10,
  `eon-9kowd`): optional top-level `catalog` (default unset; absolute TOML path
  with `[[model]]` `id`/`cli`/`effort_levels`) is read only when `launch
  --model ID --effort LEVEL` is given (missing or bad `catalog` exits 2 only
  with `--model`; unknown id/effort exits 69 before any quota read; candidates
  must match `entry.cli` and template `{model}` and `{effort}`). `launch` also
  accepts fleet/experimental `--brief FILE` and `--cwd DIR` (all four new flags
  are hidden from user `--help`). `run` skips commands naming `{model}` without
  `--model` and refuses `run --effort` on commands lacking `{effort}` while
  keeping existing `{effort}` commands working. `builder` and `reviewer` alias
  `implement` and `review` in CLI flags and configuration (duplicate canonical
  and alias keys in role-keyed tables exit 2). Removed unused
  `launch::display_command`. Older builds reject `catalog`: upgrade every
  reader of a shared config before setting it.

- Lockfiles, including the queue lock `slot ls` reads, that are links, FIFOs
  or another user's are refused instead of used. Slot records keep their
  checks and are now also checked on the descriptor they are read from. The
  library's `slots::private` adds `owner_only`, `Access` and `lockfile`
  (`eon-57t2p.11`).

- Probes, guards and the run probe end when their command exits, even when a
  background process it started still holds the output, which no longer turns
  a probe into "check timed out". Their whole process group is then killed,
  including after a clean exit, so a guard's background process no longer
  survives it. Guard stderr past 1 MiB fails the guard. The library no longer
  exports `readings::REAP` or `readings::reap_within` (`eon-57t2p.4`).

- `run` writes started and finished JSON receipts to stdout. The finished
  receipt carries the run's outcome and exit code. `run --json` and ordinary
  `launch --json` include JSON admission errors for holds and refusals.

- `launch` and `run` take `--wait DURATION` (`300`, `30m`, `2h`; at most 24h).
  A held admission retries until it admits or the deadline passes. Each attempt
  re-reads the configuration, takes the admission lock only while it works and
  reads fresh quota. Between attempts it sleeps up to `wait_retry_seconds`, a
  new optional top-level key (1 to 3600, default 60). Only the first attempt
  may run a backend's `refresh`. Waiters are not ordered. The popup takes no
  `--wait`.
  - Builds before this one reject a config holding `wait_retry_seconds`, so
    upgrade every binary that reads a shared config before setting it.
- Admission exit codes change. A hold exits 75 where it exited 3: quota, a spent
  observation, a cap, a guard, account check or required file, a project cap,
  a busy admission lock, or the `--wait` deadline (`REASON; still held after
  waiting DURATION`). A refusal waiting cannot change exits 69 where it exited 2
  or 3: an unknown `--project` or `--only` backend, no backend with the role
  (`no backend serves role ROLE`), or every candidate disabled, excluded for
  the folder or unable to take the options. These are decided before any
  reading, so they write no decision record.
- `slot`: `[slots.boat]` and `slots.local_runner` need `eon agent`. When one
  would act (a permitted Boat shape, a nonempty runner), `rota slot` warns
  that it needs `eon agent` and runs every command on a local slot. `slot ls
  --json` has no `boat_lease_held`, `boat_lease_pid`, `boat` or `boat_error`.
  rota keeps `[slots.boat]` as an opaque table for `eon agent`: it no longer
  checks the table's values or warns about its removed `snapshot` key.
- The local runner handoff variables are `ROTA_SLOT_QUEUED_NS`,
  `ROTA_SLOT_CLASS`, `ROTA_SLOT_RUN_KEY` and `ROTA_SLOT_DELEGATE`; the names
  Eon used before have no alias.

- Project profiles: `[projects.NAME]` caps live agents in total (`max`), per
  role (`roles.ROLE.max`) and per backend (`backends.BACKEND.max`). It runs a
  role's `guard` in the working directory, and it inserts a role's `overlay`
  (keyed by command executable) at a command's `{overlay}`.
  - `launch` and `run` select a project with `--project NAME` or by the working
    directory's repository (including linked worktrees). The popup never
    selects one.
  - Admissions record their process (PID and start time) under `agents/`
    beside `state_file`, and caps count records whose process still runs.
  - Holds name the live PIDs or the guard's first stderr line, and decision
    records gain `project` and `hold`.
  - Leads are never capped.
- `launch --name NAME` fills `{name}`. `launch --add-dir DIR` repeats the
  backend's new `add_dir` template at `{add_dirs}`. `run` fills `{name}` with
  its `--name`.
  - A backend whose command needs an option that was not given is skipped with
    its reason, and the command is refused when none remains (exit 69 since
    `--wait`).
  - Launch commands fill `{cwd}` inside any argument, not only as a whole
    argument.
  - Configuration refuses `{prompt}` inside another argument, `{dir}` outside
    an `add_dir` template, and any placeholder in the program.
  - `--popup` refuses `--project`, `--name` and `--add-dir`.
- Upgrade every binary that reads a shared configuration before adding these
  keys: older builds refuse them.

- `parser = "codexbar"` reads Codex and Claude five-hour and weekly limits
  and Claude's named model weeklies through CodexBar CLI. `status --json`
  includes the provider identity when available. Upgrade every binary using
  a shared config before enabling it. When switching from native quota,
  replace duration-based keys in limits and `absent_windows` with the
  CodexBar keys documented in [Configuration](README.md#configuration).

- Native quota sources: a host reading may report where each provider's facts
  came from (`quota_source`) and why none has a provider (`quota_unreadable`).
  The source shows as `reading.source.via` in `status --json` and as
  `via SOURCE` at the end of the launch candidate line on stderr, also when
  the source's facts cannot be used; a reading without one keeps the previous
  shape. A native provider failure without usable facts names its reason.
- Ordered admission: `launch` and `run` take the first available backend in
  configured order and read candidates one at a time, stopping at the first
  that admits; unread ones show `not checked`. Nothing rotates and nothing is
  written at `state_file`.
- One admission per quota observation: a backend that sets limits needs a
  reading with `observed_at` (`claude_text` `observed_at=MS`, top-level
  `"observed_at"` in `claude_json` and `remaining_json`, the native snapshot's
  time) that is not in the future, no older than `[backends.quota]
  max_age_seconds` (default 600; 0 is a configuration error), and not yet
  spent on its account.
  Admissions record it in `admissions.json` beside `state_file`; a repeat or a
  reading too old runs `refresh` once and reads again, then holds. A native provider failure beside
  retained facts holds. A failed ledger write refuses the launch (exit 1).
- Windows: `[backends.quota] absent_windows` declares missing windows; a
  limit naming another missing window holds. `DURATIONm` keys match every
  native `DURATIONm/INDEX` window.
- Configuration errors: `allow_unknown_quota` with limits, limits without
  `account`, `limits.lead`, `run.commands.lead`, invalid `absent_windows`.
- Leads: `launch --role lead` for backends listing the `lead` role reads no
  quota, consumes nothing and checks no limits; `run --role lead` exits 2.
- Refusals: every quota hold names the account; a limit hold names each
  window under its limit, its value, the rule and its threshold
  (`quota limit on account A: five_hour used 55% (max_used < 50%)`).
- Output: readings carry `quota_problem` and `source` (account and
  `observed_at`); `status` adds a `lead` column.
