# How eon-bench measures Orbit

One session compares an old and a new Orbit program on one machine in one boot. The four ratio verdicts are provisional. Report each case and statistic separately.
The tool must enable each verdict only after its planted tests fail first and pass with the fix, W51 rejects the slow program, and old against old passes in a real session.
A measure that cannot meet these conditions loses its verdict. Six printed numbers can also block an overall PASS under rule 5.
The separate Linux Sway gate stays unchanged. It uses instructions and kitten and takes no verdict from these ratios.

1. **Turns.** The tool must interleave the fixed old program A, new B and a fresh launch of A as control C.
   Use the same harness. Never import a result or advance A to the last accepted program.
2. **Members.** The tool must record the host and every helper at both ends.
   Exclude the client, harness and held terminal child with its descendants.
3. **Counters.** The tool must keep raw evidence per process. Reject partial sums.
   A failed read never gives zero. Keep units and coverage with every value.
4. **Work.** The tool must prove what ran and when. Keep faults from setup through exit.
   Reject missing evidence, protocol errors, timeouts and bad exits. Never replace a turn.
5. **Decision.** The tool must check A against C before judging B. An unreliable control gives no verdict. Report every attempt and reason, including failures.
   A clear change in any of the six printed numbers blocks an overall PASS until a person examines the change and records the reason. A failure still stands.

## Planted tests

Plant one fault at a time. Keep other evidence valid. Each test must fail when its guard is removed.
Where checks overlap, test the named check directly. “Today” names the relevant function.

| Case | Plant | Rule and required observation | Today | Owner |
|---|---|---|---|---|
| W1 | Switch live targets behind the same wrapper between two B turns. | 1. Record both paths and hashes. Reject the switch. W39 also checks the target. | No. `orbit::run_suite` hashes the argument. | eon-ugfaq.1.5.1 |
| W2 | Give quick mode the packaged wrapper. | 1. Observe the actual wrapper invocation and terminfo prefix. W36 checks settings. | Part. `orbit::sample` uses the path. | eon-ugfaq.1.5.1 |
| W3 | Use the last accepted package for both A and C. | 1. Reject both against the fixed package even with a perfect control. | No. `gate::snapshot` has no fixed package check. | eon-ugfaq.1.5.10 |
| W4 | Leave trace or allocator variables in one launch. | 1. Verify removal. W36 also checks effective settings. | Part. `Session::command` clears memory launches. | eon-ugfaq.1.5.10 |
| W5 | Fail both searches identically or fill the child buffer. | 2. Refuse errors. Recover every PID on growth or refuse. | No. `Processes::find` skips errors. `sys::child_pids` caps at 64. | eon-ugfaq.1.5.1 |
| W6 | Start a lasting helper after go. | 2. Reject the new final member. | No. `orbit::sample` reuses one pair. | eon-ugfaq.1.5.1 |
| W7 | Lose a busy helper after its last read. | 2. Reject the missing member even with complete data. The exit watch can also reject. | No. `usage` can return zero. | eon-ugfaq.1.5.1 |
| W8 | Reuse a PID with higher totals, even in one clock tick. | 2. Reject the changed identity. | Part. `Process::alive` checks start time. | eon-ugfaq.1.5.1 |
| W9 | Run a short fork beside a lasting helper. | 2. Count only the latter once and print the omission. W6 covers a late survivor. | No. `usage` gives no scope. | eon-ugfaq.1.5.1 |
| W10 | Supply zero or nested helpers and a busy child tree. | 2. List only actual members and check the exact sum. | Part. `tree_excluding_from` excludes a subtree. `Processes::find` takes one sibling. | eon-ugfaq.1.5.1 |
| W11 | Double-fork a marked helper before both lists. | 2. Reject the marked outsider. | Part. `Session::owned` searches Linux environments. | eon-ugfaq.1.5.1 |
| W12 | Fail one helper read amid positive values. Try each idle endpoint. | 3. Reject each sample. | No. `usage` substitutes zero. | eon-ugfaq.1.5.1 |
| W13 | Exit a thread with prior CPU while a sibling works. | 3. Count only the increment. | No. `Usage::since` clamps losses. | eon-ugfaq.1.5.1 |
| W14 | Run a busy thread wholly inside the window. | 3. Include its CPU in the lasting task. | No. `usage` lists surviving threads. `task_cpu_ns` reads one. | eon-ugfaq.1.5.1 |
| W15 | Drop one field under a rising total or overflow a sum. | 3. Reject before reporting. | Part. `sum_deltas` checks addition but clamps subtraction. | eon-ugfaq.1.5.1 |
| W16 | Repeat or reverse revisions in setup and work. Also skip ahead. | 4. Reject both faults in each phase. Allow gaps. | Part. `Received::frame` counts faults. `restart` clears them. | eon-ugfaq.1.5.10 |
| W17 | Restore the right grid after one wrong frame. | 4. Reject the transient error. | Part. `Client::attach` checks one grid. | eon-ugfaq.1.5.10 |
| W18 | Start at the right PTY size but delay the resize frame. | 4. Observe no early setup write. | No. `child::run` can start on grid alone. | eon-ugfaq.1.5.10 |
| W19 | Reuse setup silence before a delayed final frame. | 4. Wait a fresh quiet interval. W20 also needs the frame. | No. `Reader::wait_quiet` uses the last message. | eon-ugfaq.1.5.10 |
| W20 | Drop every timed frame in attached speed. Separately keep only the final frame. Preserve the reply and exit. | 4. Reject a missing final frame. W25 also checks content. Print one frame in the second case. A clear drop blocks PASS under rule 5. | Part. `Received::frame` counts. `Reader::finish` accepts clean exit. | eon-ugfaq.1.5.10 |
| W21 | Separately repeat the final content at a higher revision, move the reply across the first complete frame or give an earlier match the wrong history length. | 4. Stop at the first match of both content and length in either order. W25 checks the retained text. | No. `writer::run` ends at reply. | eon-ugfaq.1.5.10 |
| W22 | Delay peer EOF before detachment, then slow only detached B. | 4. Wait for EOF before go. Print the detached ratio. A clear change blocks PASS under rule 5. | No. `orbit::sample` sleeps on Mac. | eon-ugfaq.1.5.10 |
| W23 | Lose or duplicate a child log entry, replay an old token or supply only terminal echo. Separately enable terminal echo while the child echoes correctly. | 4. Reject each fault. Require a fresh token after child receipt. Reject echo mode itself even with a valid token. W16 also checks revision. | No. `response::measure` times a window. | eon-ugfaq.1.5.2 |
| W25 | Duplicate a retained line with correct count and tail. Separately shorten speed history but keep a full block. | 4. Reject wrong text in speed and memory. Check the oldest retained row. A clear change in valid history length blocks PASS under rule 5. | No. `memory::verify_screen` checks the tail. | eon-ugfaq.1.5.3 |
| W26 | Read early or change only the settling setting. | 4. Check actual offset and request separately. W36 checks settings too. | Part. `Session::settle` waits a configured time. | eon-ugfaq.1.5.3 |
| W27 | Add a helper in just the closing list of the memory scan. | 2. Require equal lists around that scan. Reuse W6 and W7. | Part. `Session::measure` checks listed identities. | eon-ugfaq.1.5.3 |
| W28 | Give members distinct charges. Vary only library sharers on Linux, then dirty a private file page. Try RSS or double scaling. | 3. Match exact sums. Count private copies as anonymous. Library sharing changes only file PSS. A clear change blocks PASS under rule 5. | Part. `Session::measure` sums Linux PSS. | eon-ugfaq.1.5.4 |
| W31 | Drop and reconnect the idle client during settle or measurement. | 4. Reject either loss. | Part. `Reader::ensure_connected` checks when called. | eon-ugfaq.1.5.5 |
| W33 | Use unequal known increments, then a real busy helper. | 3. Check exact synthetic rates and real attribution separately. | Part. `stat_ticks` supplies Linux ticks. | eon-ugfaq.1.5.5 |
| W34 | Stretch one read around the correct midpoint. | 4. Reject the excessive span directly. | No. `sample_cpu_pct` brackets the set. | eon-ugfaq.1.5.5 |
| W35 | Inject distinct CPU deltas below one Linux stat tick, then a true zero or a tolerance below one counter step. | 3. Recover exact deltas. Keep zero. Withhold the unresolved verdict. | No. `stat_ticks` loses fractions. | eon-ugfaq.1.5.5 |
| W36 | Change only seed, setup, bytes, schedule, idle duration, settings or warmups. | 1. Reject each mismatch against the plan. | Part. `snapshot` checks corpus and rounds. | eon-ugfaq.1.5.8 |
| W37 | Change coverage alone or label Mac footprint as Linux PSS. | 5. Refuse each change. | No. `snapshot` selects by name. | eon-ugfaq.1.5.8 |
| W38 | Remove or relax one ratio limit or one threshold for a printed number and update the report digest. | 5. Reject against independent approval. | No. `flags` uses built-in ratios. | eon-ugfaq.1.5.8 |
| W39 | Substitute a quick check, omit a turn, duplicate an ID, swap labels or group all B launches. | 5. Reject missing, misassigned or reordered slots. W1 also checks identity. | Part. `cells` checks gate keys. | eon-ugfaq.1.5.8 |
| W40 | Test zero-width intervals below, at and above limits. For each statistic make one valid turn the new worst. Separately make one key the new longest within its deadline. Cross one change threshold at a time without moving the judged statistics. Try clearing a hold without a written reason. | 5. Pass ratio equality and only the allowed side. At the change threshold block PASS until a person checks and records why. Keep the ratio verdicts. | No. `flags` checks time and work. | eon-ugfaq.1.5.8 |
| W41 | Alter a cached percentile or hide a failed launch behind a retry. | 5. Detect both against the raw log. W39 checks slots. | Part. `snapshot` recomputes from supplied results. | eon-ugfaq.1.5.8 |
| W43 | Set just one of Swap, AnonHugePages and LazyFree above zero in one rollup. | 3. Reject each independently. | No. `Session::measure` checks none of them. | eon-ugfaq.1.5.4 |
| W44 | Repeat the same suffix after every line number. | 4. Reject even if the display matches the writer. Check variation independently. | No. `memory::payload` repeats it. | eon-ugfaq.1.5.3 |
| W45 | Slow only paused keys. Separately let B poll every 100 ms from its last echo. Try regular short gaps, a fixed 1 s pause, a pause below A’s wake interval or pooling. | 4. Expose both slowdowns with pauses at different timer phases. Reject each bad schedule and pooling. W36 checks timings. | No. `response::measure` lacks seeded slots. | eon-ugfaq.1.5.2 |
| W46 | Split a reply at each byte, join keys to it or add another reply. | 4. Recover adjacent tokens. Reject surplus replies. | Part. Non-strict `wait_for_reply` finds split and joined replies but discards adjacent keys. | eon-ugfaq.1.5.2 |
| W47 | Lose or delay an echo past its slot after a proved send. | 4. Keep the failure even if W23 also rejects. | No. `response::measure` lacks this deadline. | eon-ugfaq.1.5.2 |
| W48 | Stream frames past the quiet deadline. | 4. Keep the failure even with a correct screen. | Part. `Reader::wait_quiet` reports timeout. | eon-ugfaq.1.5.10 |
| W50 | Move C outside tolerance. Separately use test p95 values A 8.0, C 7.4, B 8.7 ms with tolerance 0.10 and minimum 0.90. | 5. Withhold the first verdict. In the fixture A/C ≈ 1.08 qualifies. A/B ≈ 0.92 passes but C/B ≈ 0.85 fails. Fail the case. | No. `flags` lacks a control. | eon-ugfaq.1.5.8 |
| W51 | Run a B that delays processing every attached payload enough to breach only the speed limit. | 5. Fail speed with valid content and stable controls. | No. `flags` lacks this comparison. | eon-ugfaq.1.5.8 |
| W52 | Use an unpinned hybrid Linux mask throughout. | 1. Refuse even when W36 finds all masks equal. | Part. `gate::run` calls `probe_self` for gate suites. | eon-ugfaq.1.5.10 |
| W53 | Calibrate on a subsecond A. Separately shorten B by one repetition. | 4. Refuse both counts. W36 also checks the frozen count. | No. `orbit::sample` takes a fixed corpus. | eon-ugfaq.1.5.10 |
| W54 | Use battery at both ends, then lose each power observation in turn. | 1. Refuse every turn. | Part. `gate/power.rs` `measure` records Linux endpoints. `validate` accepts stable offline supplies. | eon-ugfaq.1.5.10 |
| W55 | Use one settle time throughout, shift only B or let B scan history on every wake. | 4. Reject either timing fault. W36 checks the plan. Require the scan cost in both idle cases with history. | No. `sample_cpu_pct` lacks triplets and a history check. | eon-ugfaq.1.5.5 |

## One session on x86-64 Linux or Apple Silicon macOS

The tool must fix A and C at `1176f1350530d00a31fb492fd963087f366670a5` with these `packages.<system>.orbit.outPath` values.

- x86_64-linux — `/nix/store/48mc2mfvjdz91dx6cix5aq6ai71ampnq-eon-orbit-0.1.0`
- aarch64-darwin — `/nix/store/dx1smfrgr1fdgw4shlf89aqzhjkzfgqs-eon-orbit-0.1.0`

The tool must verify each release package against its requested identity. Keep it. Launch its wrapper even in quick mode. Verify its terminfo prefix.
Require the spawned PID as socket peer (Linux `SO_PEERCRED`, Mac `LOCAL_PEERPID`).
Check immutable paths and SHA-256 for wrapper, live host and helpers against the package at both ends.
Use Linux `/proc/PID/exe` or Mac `proc_pidpath`. Reject ambiguity, deletion or change.

**What identifies the work?** On both systems the tool must freeze harness, protocol, generator,
arguments, setup and payload hashes and lengths, seed, grid, PTY mode, client state, schedule,
deadlines, warmups, sample counts and Linux CPU placement. Clear the environment. Match effective
allowlisted settings except for fresh directories, markers and corresponding package paths.
Use an isolated awake machine. Pin one core class on hybrid Linux. Mac placement is unknown. Run alone with a fresh PTY. Clean up between turns.
The tool must record power at both ends of each turn. Reject battery or unknown power. Require Linux `Mains` online or Mac [IOPSGetSupportedPowerSources](https://github.com/apple-oss-distributions/IOKitUser/blob/main/ps.subproj/IOPowerSourcesPrivate.h) success with active AC.
Run all six orders of ABC twice per case. Shuffle by seed. Exclude equal warmups and quick checks.
Huge pages set to `always` on Linux or missing mains data on either system can leave the session without a verdict.
Turns balance position. They cannot rule out noise, heat or a scheduling policy tied to one program.

## Process records and counters

The tool must list the complete tree around each window and again around memory reads.
Build parent links first. Identify the held child by readiness and ancestry. Record PID, start, parent, role and inclusion.
Reject changed parents, membership or live identities. Check liveness and identity around each read.
Only a confirmed exit during initial discovery permits a fresh list within the setup deadline.
On Linux read state, parent and start ticks in `/proc/PID/stat` after the last closing parenthesis. Hold a [pidfd](https://man7.org/linux/man-pages/man2/pidfd_open.2.html) to catch reuse.
On Mac read whole `kinfo_proc` records with `sysctl(CTL_KERN, KERN_PROC, KERN_PROC_ALL)`.
Grow on full lists or [ENOMEM](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/kern_sysctl.c). Verify start time. Arm `EVFILT_PROC` with `NOTE_EXIT` before accepting a PID.
Require a private tree. Reject outsiders with the unique `EON_BENCH_MEMORY_ROOT` in same-user Linux `/proc/PID/environ` or Mac `KERN_PROCARGS2`.
Check it on known members. [Mac may hide variables](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/kern_sysctl.c). Absence cannot prove isolation.
Reject lost watches, incomplete lists, hidden members and external services. Report that a process born and gone between lists
affects elapsed time but supplies no process counters. Neither system gives an atomic tree snapshot.

The tool must timestamp both sides of each read. Reject incomplete, duplicate, malformed or nonfinite data, clock errors and nonpositive durations.
Check subtraction per identity and cumulative field before summing. Reject decreases and overflow. Round only for display.

- Both use `clock_gettime(CLOCK_MONOTONIC)` in seconds and ns (−1 on error).
  Elapsed time includes blocking and work by children that exit. [Linux](https://man7.org/linux/man-pages/man3/clock_gettime.3.html)
  excludes suspend and uses `clock_getres` for its step. [Mac](https://github.com/apple-oss-distributions/Libc/blob/main/gen/clock_gettime.c) includes sleep in 1 µs steps.
- Linux uses [clock_getcpuclockid](https://man7.org/linux/man-pages/man3/clock_getcpuclockid.3.html) on each leader (positive error on failure), then `clock_gettime` on that [process clock](https://github.com/torvalds/linux/blob/v6.12/kernel/time/posix-cpu-timers.c).
  User plus kernel CPU includes [exited threads](https://github.com/torvalds/linux/blob/v6.12/kernel/exit.c) and excludes even reaped children. Step q is `clock_getres`, normally 1 ns.
- Linux reads [`/proc/PID/smaps_rollup`](https://github.com/torvalds/linux/blob/v6.12/fs/proc/task_mmu.c) to EOF (−1 on error). Judge the sum of `Pss_Anon` and `Pss_Shmem` across members.
  Convert kB to bytes once (× 1,024). Linux rounds each accumulated category down to whole kB once per process.
  Require `Swap: 0 kB`, `AnonHugePages: 0 kB` and `LazyFree: 0 kB` in that read. Smaller transparent huge pages can escape this check.
  PSS excludes swap and explicit HugeTLB. An exited child can change sharing but adds no charge.
- Mac uses [proc_pid_rusage](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/proc_info.c) with `RUSAGE_INFO_V4` (−1 on error).
  Require live [task totals](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/bsd_kern.c). Exclude children even after wait.
  Sum `ri_user_time` and `ri_system_time` deltas including [exited threads](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/recount.c).
  One [Mach tick](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/arm/rtclock.c) q is `mach_timebase_info` numerator / denominator ns. Require success and positive factors.
  Sum current `ri_phys_footprint` in bytes (unit step 1 byte). This [ledger](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/task.c)
  charges compressed internal memory, page tables and some I/O. It omits uncharged mappings and exited tasks. [Freed pages](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/vm/vm_map.c#L20154) can still count after plain `MADV_FREE`.

**How does sharing count?** Linux divides resident pages by mapping count. [Private file copies](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L4725) count as anonymous.
The tool must print the sum of `Pss_File` beside the judged value. Library sharing affects it. Apply rule 5 to this sum.
Mac sums task charges even on shared pages. Both systems can miss unmapped files, shared storage such as Linux memfd, and kernel buffers.

## What a turn measures

**Which size counts?** On both systems the tool must see a distinct intermediate grid then 80 by 24
in decoded frames before any setup writes. Check the child's PTY grid at readiness, go and completion.
Keep that grid through measurement and content checks. Text frames prove no pixel size.

**What survives setup?** The tool must retain one decoder, highest revision and first fault from Hello
through EOF on both systems. Require strictly increasing frame revisions. Allow gaps. Drain continuously.
Require a private socket, no other client, clean message boundaries and successful child and host exits.
For detachment half-close the client write side and require peer EOF with the host alive before starting.
Keep each attached connection through the check. After idle with a client require a fresh frame on resize.

**Who reads input?** One raw child on both systems parses keys and split or adjacent `ESC[0n` replies.
Allow one pending `ESC[5n` question. Require exactly one reply per question. Reject surplus or incomplete input.

**Which bytes count?** The tool must check full writes and actual bytes. Count only accepted prefixes
once. Blocked writes, setup and queries add nothing. No output batches overlap keys.

**Can a writer finish during a send?** Both systems measure keys only in quiet turns without a bulk writer.

**Can echoes split commands?** Both use one child queue. Finish each command before echo. No bulk writer resumes.

The tool must generate blocks of 10,000 numbered ASCII lines. Follow five digits and a space with
66 varied printable characters from a fixed seed. Require distinct suffixes within and across blocks. Use CRLF only between lines.
Begin setup blank without history in raw mode without echo or output processing. Complete setup status before sending text or keys.
Ask for status after the last byte, even for empty memory. Verify every retained row against an independently generated tail after speed with a client, after text memory and before idle.
Walk back with `ScrollVertical`. Require at least the last block. Check history length and `rows_from_live` at each step. Evicted rows cannot be checked.

- **Attached speed.** The tool must choose one repeat count on A before comparison. Require at least 1 s in both calibration runs, attached and detached.
  Use that count for A, B and C in both modes. Time the continuous stream from first write attempt to the first decoded frame with all 24 final rows and final history length.
  Confirm that length at quiet. Require the reply in either order. Later identical frames add no time. Keep text and length fixed from the match until scrolling.
  After each reply require 100 ms of silence within 2 s. Restart silence on each message. Divide payload bytes by 1,000,000 and timed seconds for MB/s.
  Beside MB/s print frames decoded in the timed span and final history rows for A, B and C. Apply rule 5 to both counts.
- **Detached speed.** The tool must print the old/new MB/s ratio for the same payload from first write to final reply.
  This turn has no content check. Most agent terminals run without a client. Apply rule 5 to the detached ratio.
- **Quiet key delay.** The tool must separate short uneven seeded gaps from longer quiet pauses. Never pool the two cases. Measure gaps from setup completion or the preceding echo.
  Before the first run fix a seeded schedule. Vary pauses across triplets. Give A, B and C the same pause in each triplet. Always exceed A’s longest idle wake interval.
  Send one printable key at a time outside the reply alphabet. Check raw mode before and after. Match all sends to the child log through an untimed drain key and status.
  Time in ns from first send attempt to first decoded newer frame with the fresh row-24 token for turn, byte and ordinal. Require child receipt first.
  A full socket write proves a send. Reject stale tokens and missed slots. Fail missing or late echoes. The test misses the cost of deeper rest that starts only after the longest pause.
- **Memory.** The tool must measure empty and one block separately with a client. Begin the scan 1,000 ms
  after final status reply. Enforce fixed lateness and scan span. Afterwards check the last frame before the
  scan and every update through its end. Require no text or history for empty and all 10,000 lines with 9,976 in history for text. Packing may still run.
- **Idle CPU.** In each idle turn the tool must load and verify one full text block with history. Block the child on a pipe and return to the live screen.
  Settle from that return with one idle client or from confirmed detach without one. Vary the delay across triplets by seed. Use one delay for A, B and C in each triplet.
  Fix T ≥ 60 s and skew on A in advance. Send no probes. Read just before and after each boundary within skew.
  Use inner and outer deltas to bracket CPU seconds × 100 / T in percent of one core. Each periodic task can be off by one occurrence per window.
  The nominal step is 100 × q / T with q in seconds. Accounting may update more slowly.
  Check against a busy process's own clock. Use the coarser verified step. Unknown precision gives no verdict.

## How the tool decides

The tool must log each launch independently in advance. Match each turn to its ordered slot, session and target exactly once.
Recompute from raw data. Use median turn MB/s, bytes and idle rates per case and program. For keys use all timed delays per case and program.
Require at least 20 keys. Judge median and nearest-rank p95. Print the longest key delay under rule 5. Average the middle pair for an even median.
Print A, B, C and all three ratios A/C, A/B and C/B per judged statistic. Never combine cases.
Before the first run record an independent tolerance for the distance of A/C from 1. Any excess invalidates the whole session.
Before the first real run approve both sets of numbers together. Limits for A/B and C/B are speed maximum [ ], delay minimum [ ], memory minimum [ ] and idle minimum [ ].
Approve numeric change thresholds per case and unit for timed frames [ ], history rows [ ], file PSS [ ], worst turn [ ], longest key delay [ ] and detached ratio [ ].
For each case and program print the worst turn and its value under rule 5. Use lowest speed and highest memory, idle rate, turn median delay and turn p95.
Compare B with each old copy in reported units, within triplets for turn data. An absolute difference at or above threshold is clear. For the detached ratio use distance from 1.

The tool must withhold the verdict for invalid evidence, missing limits or thresholds, or an unreliable control. Require all applicable printed numbers. Show every failed send, missed echo and quiet timeout. Never retry away a failure.
Require positive resolved operands. Carry read brackets and counter steps through statistics and ratios. Choose the worse ratio at each interval endpoint.
Give no verdict if an operand or allowed change from parity is below one effective step or an interval crosses a limit. This includes idle 0/0. Resolved equality passes.
The tool must judge the worse of A/B and C/B. Use the larger ratio for speed against its maximum and the smaller for costs against their minima. One breach fails. Overall PASS requires all four verdicts to pass and all holds to clear.
