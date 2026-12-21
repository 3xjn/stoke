# Optional Kiln compiler profile

The original integration uses three specialized checks. To use them on a compatible compiler workspace, stop Stoke and set the project entry in config.projects.json to use the following available array. Include the optional feature policy below to let agents add capabilities and independent workloads.

    "available": ["performance", "differential", "validation", "feature"]

Install Lune and enable gemini_discovery for the discovery setup described below. Existing single-project configurations keep working on port 3939 with their original state.

## Project settings

Open Inbox and expand a project to edit its goal. Describe what matters to users in plain language. Clear the goal to let Stoke choose a direction. Discovery selects a supported check for each finding. Stoke also selects a check for incoming reports before investigating them. Assigned checks stay with each finding through review and Apply. Pause and Resume affect only this worker and allow an active job to finish.

Each registered checkout needs its own configuration, state directory, branch, port and matching T3 feed. Run `stoke --config PATH serve` for a separate worker. The login launcher uses the default configuration. `available` lists supported work types for that checkout. If omitted, generic project checks are used. Stoke saves the goal and pause state in the project's `work.json` under its state directory. This does not enable unrelated T3 projects. The three optional policies below require Kiln's workspace layout.

- **Performance** compares the current commit and the proposed patch on three 500-entity, 120-tick workloads in ordinary, profile-guided and release variants. Without a game driver, a changed workload must use at least 5% less median time per tick and win at least 13 of 15 paired rounds. Any measured slowdown of 5% or more blocks approval. Identical bytecode cannot qualify.
- **Differential testing** asks the worker to compare optimized and unoptimized behavior. The added integration test must fail at runtime on the original branch and pass with the patch.
- Both modes check results against an independent Luau reference over 2,161,080 comparisons per build, run locked tests for kiln-ir, kiln-opt and kiln-luau, and repeat verification on Apply. These checks cover the selected workloads, not every possible program.
- **Validation bugs** require a regression test in kiln-ir.

## Optional game replay

Set `game_benchmark` on a project to the absolute path of a trusted local Python driver outside the agent checkout. Stoke runs it with `python -I`. Keep the game and credentials local. The driver must emit a single compact JSON object under 4 KiB on success and exit nonzero on a missing dependency, failed replay or state mismatch.

- `profile BASE` returns a nonempty `hot` array of records with `function`, positive `calls` and numeric `percent`. Discovery requires each new performance proposal to cite a measured function in its evidence. Profile data goes to the agents, so include only information suitable for them to see.
- `compare BASE CANDIDATE` builds both compilers from the supplied directories, including staged changes. Use identical game inputs, seed and route. Check gameplay state on every tick. Exclude instrumentation and warmup from timings and alternate build order. Return `name`, `ticks` per replay and exactly 15 `rounds` of positive elapsed times in `[before, after]` order. Return `{"identical":true}` for identical game output.
- With a game driver, synthetic workloads guard correctness and regressions. They cannot qualify a patch alone. Either the replay or one preselected operation exercised by that replay must have lower median paired time and win at least 13 of 15 rounds. No minimum percentage applies. A slowdown in 13 rounds or a median slowdown of at least 5% blocks either route. Ties count as neither wins nor losses.
- For an operation-only claim, supply an additional `operation` object with its `name`, positive matched `calls` per run, and 15 timing `rounds` in the same format. Preselect the target from baseline measurements before testing gains. Time it separately so instrumentation cannot affect game timing. Missing or invalid measurements prevent approval. A simulation result alone cannot establish a frame rate improvement.

## T3 threads

Expand an issue or the active project and choose **Open thread**. Each new execution or repair uses its own T3-managed worktree based on the local commit. The latest attempt is linked in Inbox. Unopened runs stay out of the custom desktop sidebar. Discovery, automated checks, independent reviews and old ephemeral runs do not have execution threads of their own.

New execution threads use Claude Auto review. If a command or question needs a response, Inbox shows **Waiting for input** and Stoke continues other jobs and scheduled scans. Answer through **Open thread**. Stoke checks waiting turns about once a minute when idle and follows the same run after a restart. A disconnected worker retries the saved T3 task automatically. If T3 resumes work in a replacement run, Stoke can collect a completed fix only after checking the thread, worktree, branch and original base. The fix must still pass verification and independent review. Later conversation does not change an already collected patch. T3 keeps the worktree for follow-up. It shares Git history and remotes with the project. Stoke snapshots changes with a temporary index, then tests separately and requires Apply to change the target branch in local mode.

## Conflicts with local edits

Stoke checks current, reviewed patches for conflicts when the worker is free. Separate unstaged edits can coexist with a cleanly applying patch. For an overlap, Stoke copies eligible tracked, unstaged Rust changes in the task's packages to a disposable clone. Staged changes in scope and untracked file collisions require attention. Pause stops new recovery jobs.

Git merges the independent sections. Sonnet receives the eligible local diff, reviewed patch and conflict regions through a T3 thread. Stoke accepts replacements inside those regions and single-line call adaptations on locally added lines in the same conflicted source files. A request for an intent decision stops recovery. Verification failures allow up to two retries. Stoke tests and benchmarks the result against a copy of the local baseline and asks Opus to check that both changes survive. The T3 thread and provider inputs can contain uncommitted code.

Apply requires a fresh click. Stoke checks the snapshot again and retests both the original patch and the combined result. The original fix is the only change in the commit. The reconciled local changes remain unstaged. A new branch tip or a changed snapshot invalidates the resolution.

## Behavior and limits

- For the optional Kiln profile, use one configuration per checkout. Only new or modified Rust source and test files in the selected packages are eligible. The benchmark generator is protected. Manifest changes, deletion and unrelated edits are rejected. Work starts from committed code on the configured branch. Uncommitted edits are excluded from the proposed commit.
- The investigator searches independently of the execution queue. Gemini (gemini-helium-high) looks for work in an isolated clone, with Claude Sonnet 5.5 fallback on failure. Sonnet also classifies reports, investigates and repairs. Stoke makes no automatic Codex calls. The daemon tests an exported patch on a clean clone with the task-specific checks above. Claude Opus 5.5 (claude-opus-5-5) independently reviews the patch and must approve its exact digest. No-finding reports have no Apply action. Background calls consume the signed-in accounts' usage. Keep secrets out of issue reports.
- An initial failure permits two repair attempts. A specific review rejection or a diagnosed runtime regression can trigger one further repair. An incomplete verdict requires fresh verification and independent review. Each branch change invalidates open approvals. Apply repeats tests and checks touched paths before a fast-forward commit. Restarting invalidates approvals and never replays an interrupted Apply click.
- The Kiln profile has stricter package and benchmark requirements than generic projects. No cloud scheduler or T3 scheduled task is required.
- `stoke import FILE` seeds an empty state directory from a trusted local JSON snapshot with archived orders, an absolute source checkout path in archive, and an RFC 3339 next scan timestamp in next. Remove old tokens from snapshots. Applied entries remain historical. Pending patches go through testing and review. Never run the previous scheduler alongside Stoke on the same project.

Run `cargo test --release` for local tests. These tests use disposable repositories and do not spend provider usage.

## Adding a benchmark

Create a separate feature card for a new workload. Use a new Rust integration test at `crates/kiln-luau/tests/stoke_bench_<name>.rs`. Use lowercase ASCII letters, digits and underscores in the name. The non-ignored `#[test] fn stoke_bench_inputs()` must include meaningful assertions and generate two files under the workspace's `target/stoke-bench/` with the same stem as the Rust file.

- The `.luau` file starts with `--!optimize 2` on its own line and returns a factory as in the PGO generator. Its module exposes a deterministic numeric `tick(i)`.
- The `.json` file contains an independently computed array of 256 finite numeric results for inputs 1 through 256.

Stoke checks every output before accepting the benchmark. Subsequent performance trials regenerate the workload on both branches, require identical expected outputs, and time changed bytecode with the same paired rounds and thresholds as the built-in workloads. A performance patch cannot add or rewrite a benchmark.

A completed trial without a qualifying gain goes to Done as **No speedup**. The reports remain accessible. A broken test, inconsistent oracle, missing measurement data or failed build is a verification error and never qualifies as a negative timing result.

### Recovering a blocked optimization

With both `performance` and `feature` enabled, a diagnosis of an outdated benchmark can trigger a separate repair card. Stoke also recognizes a protected generator that landed earlier for the same task. The card can replace implementation-specific assertions in that one existing test file. It cannot edit the compiler, inputs, expected results, helper functions or test selection.

Stoke runs the original and revised tests against the same compiler in separate checkouts. It requires the same passing tests, byte-identical generated Luau and expected results, and a successful replay of all 256 inputs. An independent reviewer must confirm the assertion still catches incorrect behavior. After the repair lands, Stoke retests any saved optimization against the updated branch or starts a fresh implementation. The usual correctness and speed requirements still apply.

### Proof checks

Add `"lean"` to the trusted project's `available` list to enable explicit Lean cards. Set `STOKE_LEAN` to an absolute Lean executable path or use Lean on PATH. Windows also checks `~/.local/share/lean-4.37.1-windows/bin/lean.exe` before PATH. The pilot uses Lean 4.37.1.

Run `stoke check-lean .` from the checkout. Stoke copies Lean sources under `proofs/` into a temporary directory, builds local imports in dependency order, and audits theorem dependencies. Use one import per line. For example, `proofs/Kiln/IR.lean` is imported as `Kiln.IR`. Projects must contain a theorem. The checker rejects placeholders, new axioms, and metaprogramming. Only standard classical logic dependencies are allowed. Use trusted repositories. This is not an execution sandbox.

Proof cards can also update `proofs/README.md` and add `proof_*.rs` integration tests under kiln-ir or kiln-opt. Stoke runs those new tests in the clean candidate checkout. Reviewers must check how each theorem corresponds to the implementation. Passing Lean alone establishes only the formal claim. Existing build and CI files remain protected.
