# Orbit promises

An outside program check starts a real Orbit program. It looks only at the socket,
files, processes, exit and what Orbit prints. An assertion must fail if the
promise breaks in the case it exercises.

- `real_pty` judges the program at `ORBIT_BIN` in [real PTY tests](../tests/real_pty/main.rs).
- `lifecycle` judges only the program Cargo builds beside [the test](../tests/lifecycle.rs).

For these separate outside checks, put the kind of check before the test name.
When the promise itself is a build or lookup, these checks need no running
Orbit program. Name the visible build or lookup result in the row.

- `library real_pty client_embed` uses only public items from outside the crate.
- `package orbit-standalone-package` runs the installed output as a user does.
- `terminfo orbit-terminfo` reads the installed terminal description with ncurses.

## Reading and adding promises

Give each contract its own section in number order. Open with the trigger and
what the boundary excludes. The boundary gets no row. No tool checks this page.

- Give the ID, kind, owner, source and promise on one line separated by vertical bars.
  Append a dot and the next unused number to the contract ID, starting at 1.
  Other pages use fixed prefixes, as in `BEHAVIOR.1`. Writers sharing a prefix
  reserve separate ranges. Never renumber or reuse an ID.
  Keep a removed promise's line with `retired` and a reason. For a split,
  retire the old ID and list the new IDs there.
- Use `result` for a normal outcome. A `limit` is a stated maximum or guaranteed
  room in any field, even without a number. A `failure` covers what happens
  when a limit is exceeded or something goes wrong.
- Split a clause by effect when different parts decide its effects. Choose
  each effect's decision maker from all the owners the contract names.
- Give the [contract](CONTRACTS.md) field and three to six exact words from
  one line, unique in the contract. For other pages give the file, section
  and a quote unique in that section.
- Give each case the contract names a row. Merge cases only if one check proves
  all of them with the same result. Name each case. Split if any case has a gap
  on either platform or needs a different check. Do not multiply independent lists.
  Put unnamed inputs and states under `Misses:`. If the contract names only
  a class, such as an invalid pair, one gap row may hold its unchecked members.
- When a clause pairs several causes with several outcomes, give each cause
  one row and name all outcomes in it. For each outcome the check misses,
  write one gap row covering all causes.
- Follow the promise with Linux and Mac evidence. Use one line when the checks,
  assertions and blind spots match. Otherwise give Linux first, then Mac.
  Use `check` with each full test name and assertion. Only check lines end in
  `Misses:` with other inputs or states the whole named test would miss.
- Use `gap` for a missing observation. Give the action and expected result in
  one sentence. If no outside check can settle it, say why and name the nearest
  observation. Use `gap not run` and the test name when a platform has no
  recorded run. A build alone leaves a gap for runtime behaviour.
  Use `does not apply` only when the promise itself excludes the platform.
  Give the reason.
- Unit tests, mocks and Bend laws are `inside only`. They supplement outside
  checks and leave a gap only when they are the sole evidence. Cite them
  wherever they apply. Use the full test filter path, as in
  `inside cli::tests::launch_blocks_commute_and_only_complete_adjacent_blocks_parse`,
  or `law lifecycle_follows_its_contracts`.
- Cite the newest recorded native Mac run that includes the assertion. Verify
  the test, assertion and platform gates at that revision. Mark earlier evidence
  `at older` with its revision. Native Mac workflow run `51966733314` at
  `fb7b5467` passes the workspace suite and all 59 ignored Orbit tests.
  Contract proofs and landing records document native runs for other tests.

## ORB-C1

A local graphical client or terminal embedder disconnects while Orbit runs and
a later client attaches. Persistence across Orbit or machine restart is excluded.

- **ORB-C1.1** | result | Rust host | Result: "The PTY and foreground process" | The PTY stays live through client loss.
  - Linux, and Mac at `fb7b5467`: check `real_pty three_attach` sees output written while detached and a reply to later input. Misses: a foreground job other than the direct child.
- **ORB-C1.2** | result | Rust host | Result: "foreground process remain live" | The foreground process keeps its PID while detached.
  - Linux, and Mac at `fb7b5467`: check `real_pty three_attach` finds the original PID alive after detached output and before reconnect. Misses: a separate foreground job.
- **ORB-C1.3** | result | Rust host | Result: "foreground process remain live" | The foreground process still has the same PID after reattachment.
  - Linux, and Mac at `fb7b5467`: check `lifecycle shell_survives_detach_and_one_client_reattaches` compares the shell's `$$` before and after. `library real_pty client_embed` finds the same PTY child PID after reattachment. Misses: a separate foreground job.
- **ORB-C1.4** | result | Bend session policy | Result: "reaches the same live Session" | A later client reaches the same live session.
  - Linux, and Mac at `fb7b5467`: check `real_pty three_attach` gets the same frame and revision on quiet reattachment. `lifecycle shell_survives_detach_and_one_client_reattaches` finds the same PID, 100×40 size and expected title. Misses: loss of scrollback.
- **ORB-C1.5** | result | Bend session policy | Consumer: "one local terminal embedder" | A local embedder can reattach through ORB-C19.
  - Linux, and Mac at `fb7b5467`: check `library real_pty client_embed` reads back new input and finds the same PTY child after detach. Misses: loss of scrollback.
- **ORB-C1.6** | failure | Rust host | Important failures: "Transient Linux PTY close/reopen" | A transient Linux PTY close and reopen recovers or fails explicitly without losing the owner.
  - Linux: check `real_pty pty_reopen` sees title `BACK` and exit 4. `lifecycle transient_pty_eio_recovers_when_the_live_child_reopens_the_terminal` reads back `after-reopen`. Misses: repeated closures.
  - Mac: does not apply because this clause names Linux.
- **ORB-C1.7** | failure | Bend session policy | Important failures: "portable PTY EOF" | Orbit keeps the owner reachable through PTY EOF and recovers or reports failure.
  - Linux: does not apply because Linux reports EIO while the live child closes its terminal descriptors. See ORB-C1.6.
  - Mac at `fb7b5467`: gap no EOF with a live child. `real_pty pty_reopen` sees `BACK` only because Orbit sees no EOF. A zero-byte read stops PTY polling for good. Inside only, `law lifecycle_follows_its_contracts` keeps the session live and `inside host::tests::a_closed_pty_publishes_the_clear_of_a_presented_selection` checks selection clearing. Cause EOF while the child lives, then expect a request to fail with "PTY is closed" and a new client to attach.
- **ORB-C1.8** | failure | Rust host | Important failures: "simultaneous stale socket claims" | The losing stale socket claimant fails explicitly.
  - Linux, and Mac at `fb7b5467`: check `lifecycle simultaneous_stale_socket_claim_has_one_reachable_owner` sees a failed exit and a claim or listener error. `real_pty stale_socket` checks both refusals beside a live owner. Misses: whether the loser starts its child.
- **ORB-C1.9** | failure | Rust host | Important failures: "without losing the reachable owner" | Simultaneous stale socket claims leave one reachable owner.
  - Linux, and Mac at `fb7b5467`: check `lifecycle simultaneous_stale_socket_claim_has_one_reachable_owner` attaches after one contender fails. Misses: a temporary outage before attachment.
- **ORB-C1.10** | failure | Rust host | Important failures: "partial final writes" | Orbit completes partial final socket writes or reports failure without losing the reachable owner.
  - Linux, and Mac at `fb7b5467`: gap no forced short final write. `real_pty observer_finish` gets the last title and exit 7 under pressure. `real_pty refused_flush` gets whole messages, a terminal failure and a new attachment. Inside only, `inside socket::tests::host_selection_discards_unsent_drag_frames_across_ordered_messages` resumes a frame at byte two and `inside socket::tests::lost_exited` observes peer loss on an injected exit write error. Force a short final socket write and expect complete delivery or explicit failure with the owner still reachable.

## ORB-C2

PTY bytes, client interaction or terminal replies change terminal state.
Ordered client-visible effects beyond the current transport contract remain unproved.

- **ORB-C2.1** | result | Rust host | Result: "Orbit alone owns libghostty terminal state" | Orbit keeps parser state across client loss.
  - Linux, and Mac at `fb7b5467`: check `lifecycle conformance_c2_parser_state_and_terminal_replies_survive_client_failure` completes a split escape sequence and shows the alternate screen with a hidden cursor. Misses: a second parser that agrees.
- **ORB-C2.2** | result | Rust host | Result: "terminal-generated responses to the PTY" | Orbit answers terminal queries without client help.
  - Linux, and Mac at `fb7b5467`: check `real_pty terminal_replies` reads the exact cursor reply at the child before and after attachment. Misses: the identity of the writer.
- **ORB-C2.3** | result | Rust host | Result: "Orbit alone owns libghostty terminal state" | Only Orbit owns libghostty terminal state.
  - Linux and Mac: gap no outside check can exclude a second owner that always agrees. Split an escape sequence across client loss and expect one coherent transition as in ORB-C2.1.
- **ORB-C2.4** | result | Rust host | Result: "state and alone sends" | Only Orbit sends terminal replies to the PTY.
  - Linux and Mac: gap no outside check can identify the sole writer from identical bytes. Query without a client and expect one correct reply as in ORB-C2.2.
- **ORB-C2.5** | result | Rust host | Result: "foreground and background RGB pair" | The supplied pair sets the initial foreground and background.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` finds `d5abc3` and `172b3f` in the first frame and exact PTY replies. Misses: a pair without a palette.
- **ORB-C2.6** | result | Rust host | Result: "terminal's initial and reset defaults" | OSC 110 restores the supplied foreground and OSC 111 restores the supplied background.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` finds `172b3f` after OSC 111 and `d5abc3` after OSC 110 in frames and replies. Misses: resets without a launch palette.
- **ORB-C2.7** | result | Rust host | Result: "white foreground and black background" | Without a pair the terminal starts with white foreground and black background.
  - Linux, and Mac at `fb7b5467`: check `lifecycle default_colors_follow_independent_osc_updates_resets_and_reattachment` sees white on black in the first frame and replies. `real_pty reply_pressure` reads exact white and black replies. `inside host::tests::each_query_block_gets_a_write_turn_attached_or_detached` compares white and black reply bytes without a pair. Misses: a custom palette without a pair.
- **ORB-C2.8** | result | Rust host | Result: "If omitted, those defaults are" | Without a pair OSC 110 restores white foreground and OSC 111 restores black background.
  - Linux, and Mac at `fb7b5467`: check `lifecycle default_colors_follow_independent_osc_updates_resets_and_reattachment` sees white after OSC 110 and black after OSC 111. Misses: subsequent query replies.
- **ORB-C2.9** | result | Rust host | Result: "The pair is independent" | Orbit honours both the launch pair and the ANSI palette when supplied together.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` compares the pair and all 16 supplied ANSI entries in the first frame. Misses: supplying the pair alone.
- **ORB-C2.10** | result | Rust host | Result: "The pair is independent" | A launcher can supply the pair without an ANSI palette.
  - Linux, and Mac at `fb7b5467`: gap inside only `inside cli::tests::launch_blocks_commute_and_only_complete_adjacent_blocks_parse` accepts the pair alone. Launch with only the pair and expect both colours in the first frame.
- **ORB-C2.11** | result | Rust host | Result: "the corresponding default for drawing" | A single-colour OSC 10 sets the foreground drawing default and OSC 11 sets the background.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` waits for background `808080` after OSC 11 and foreground `123456` after OSC 10. Misses: a wrong intermediate frame.
- **ORB-C2.12** | result | Rust host | Result: "leaves the other slot" | OSC 10 and OSC 11 each leave the other slot intact.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` sees the launch foreground after OSC 11 and the changed background after OSC 10. Misses: OSC 11 clearing a foreground override.
- **ORB-C2.13** | result | Rust host | Result: "leaves the other slot" | OSC 110 leaves the background intact.
  - Linux, and Mac at `fb7b5467`: check `lifecycle default_colors_follow_independent_osc_updates_resets_and_reattachment` sees an overridden background survive OSC 110. `real_pty command_line` sees the launch background survive it. Misses: repeated resets.
- **ORB-C2.14** | result | Rust host | Result: "leaves the other slot" | OSC 111 leaves the foreground intact.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` sees foreground `123456` survive OSC 111. Misses: repeated resets.
- **ORB-C2.15** | result | Rust host | Result: "ANSI palette intact" | OSC 10, 11, 110 and 111 each preserve the ANSI palette.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` compares the full palette after each operation with the initial palette. Misses: changes to an overridden palette entry.
- **ORB-C2.16** | result | Rust host | Result: "slot's current RGB value" | OSC 10 and OSC 11 queries return the current foreground and background RGB values to the requesting PTY.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` compares the child's exact replies after each override. Misses: crossed replies between concurrent terminals.
- **ORB-C2.17** | result | Rust host | Result: "before any override" | OSC 10 and OSC 11 queries return the launch pair before any override.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` reads both supplied colours in the initial replies. Misses: a supplied pair without a palette.
- **ORB-C2.18** | result | Rust host | Result: "after a reset" | OSC 10 and OSC 11 queries return the restored values after reset.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` matches both exact replies after OSC 111 and again after OSC 110. Misses: reset replies with no launch pair.
- **ORB-C2.19** | result | Rust host | Result: "a client is attached" | OSC 10 and OSC 11 queries work with a client attached.
  - Linux, and Mac at `fb7b5467`: check `real_pty terminal_replies` compares exact foreground and background bytes after attachment. `inside host::tests::each_query_block_gets_a_write_turn_attached_or_detached` compares both replies with a peer present. Misses: a disconnect during a query.
- **ORB-C2.20** | result | Rust host | Result: "is attached or detached" | OSC 10 and OSC 11 queries work while detached.
  - Linux, and Mac at `fb7b5467`: check `real_pty terminal_replies` gets exact RGB replies before attachment. `real_pty command_line` gets both overrides after client drop. `inside host::tests::each_query_block_gets_a_write_turn_attached_or_detached` compares both replies without a peer. Misses: whether Orbit processes the drop before the query.
- **ORB-C2.21** | result | Rust host | Result: "A resize or later attachment" | Resize retains the live foreground and background.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` sees both overrides in the 50×20 frame after acceptance. Misses: a second resize.
- **ORB-C2.22** | result | Rust host | Result: "later attachment to the same" | A later attachment retains the live foreground and background.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` sees both overrides after reattachment and the foreground reply after background reset. Misses: a stale background query between reattachment and reset.
- **ORB-C2.23** | result | Rust host | Result: "first complete frame after attachment" | The first complete ORB-C4 frame shows both live colours.
  - Linux, and Mac at `fb7b5467`: check `real_pty command_line` sees both supplied colours in the first frame and both overrides in the first reattach frame. Misses: a colour change during attachment.
- **ORB-C2.24** | result | Rust host | Result: "Each fresh terminal starts" | Each fresh terminal starts from its own launch defaults.
  - Linux and Mac: gap no fresh launch comparison after an override. Change both colours and start another terminal with different defaults, then expect its own pair.
- **ORB-C2.25** | failure | Rust host | Important failures: "invalid supplied pair refuses terminal launch" | Orbit refuses launch with a missing pair value or just one colour.
  - Linux, and Mac at `fb7b5467`: check `lifecycle launch_rejects_invalid_color_values_before_starting_child` gets exit 1, the exact diagnostic, no socket left and no child marker for both. `inside cli::tests::launch_blocks_commute_and_only_complete_adjacent_blocks_parse` rejects both during parsing. Misses: a short-lived PTY.
- **ORB-C2.26** | failure | Rust host | Important failures: "invalid supplied pair refuses terminal launch" | Orbit rejects other malformed pairs, including bad digits, wrong RGB lengths, a third colour and empty values.
  - Linux, and Mac at `fb7b5467`: gap inside only `inside cli::tests::launch_blocks_commute_and_only_complete_adjacent_blocks_parse` rejects a bad digit, a third colour, empty and non-UTF-8 values. Launch with each and with a five-digit colour, expecting refusal without a child or socket.
- **ORB-C2.27** | failure | Rust host | Important failures: "before starting a PTY" | Orbit rejects an invalid pair before starting a PTY.
  - Linux and Mac: gap outside checks cannot rule out a PTY that opens and closes between observations. Use the invalid launches in ORB-C2.25 and expect no child marker or remaining socket.
- **ORB-C2.28** | failure | Rust host | Important failures: "Client failure cannot duplicate" | Client failure cannot duplicate a terminal response.
  - Linux, and Mac at `fb7b5467`: check `lifecycle conformance_c2_parser_state_and_terminal_replies_survive_client_failure` gets the exact cursor reply and finds no extra byte after reattachment. Misses: duplicates after the read timeout.
- **ORB-C2.29** | failure | Rust host | Important failures: "response or transfer parser" | Client failure leaves Orbit in control of parsing.
  - Linux, and Mac at `fb7b5467`: gap no outside check can detect a transfer of parser authority that preserves all visible effects. In ORB-C2.1, `lifecycle conformance_c2_parser_state_and_terminal_replies_survive_client_failure` splits the sequence across client loss and expects the reply before reattachment and the alternate screen afterward.
