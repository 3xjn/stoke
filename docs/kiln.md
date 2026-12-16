# Optional Kiln compiler profile

The original integration uses three specialized checks. To use them on a compatible compiler workspace, stop Stoke and set the project entry in config.projects.json to use the following available array. Include the optional feature policy below to let agents add capabilities and independent workloads.

    "available": ["performance", "differential", "validation", "feature"]

Install Lune and enable gemini_discovery for the discovery setup described below. Existing single-project configurations keep working on port 3939 with their original state.

## Project settings

Open Inbox and expand a project to edit its goal. Describe what matters to users in plain language. Clear the goal to let Stoke choose a direction. Discovery selects a supported check for each finding. Stoke also selects a check for incoming reports before investigating them. Assigned checks stay with each finding through review and Apply. Pause and Resume affect only this worker and allow an active job to finish.

Each registered checkout needs its own configuration, state directory, branch, port and matching T3 feed. Run `stoke --config PATH serve` for a separate worker. The login launcher uses the default configuration. `available` lists supported work types for that checkout. If omitted, generic project checks are used. Stoke saves the goal and pause state in the project's `work.json` under its state directory. This does not enable unrelated T3 projects. The three optional policies below require Kiln's workspace layout.

- **Performance** compares the current commit and the proposed patch on three 500-entity, 120-tick workloads in ordinary, profile-guided and release variants. A changed workload must use at least 5% less median time per tick and win at least 13 of 15 paired rounds. Any measured slowdown of 5% or more blocks approval. Identical bytecode cannot qualify.
- **Differential testing** asks the worker to compare optimized and unoptimized behavior. The added integration test must fail at runtime on the original branch and pass with the patch.
- Both modes check results against an independent Luau reference over 2,161,080 comparisons per build, run locked tests for kiln-ir, kiln-opt and kiln-luau, and repeat verification on Apply. These checks cover the selected workloads, not every possible program.
- **Validation bugs** require a regression test in kiln-ir.

## T3 threads

Expand an issue or the active project and choose **Open thread**. Each new execution or repair uses its own T3-managed worktree based on the local commit. The latest attempt is linked in Inbox. Unopened runs stay out of the custom desktop sidebar. Discovery, automated checks, independent reviews and old ephemeral runs do not have execution threads of their own.

New execution threads use Claude Auto review. If a command or question needs a response, Inbox shows **Waiting for input** and Stoke continues other jobs and scheduled scans. Answer through **Open thread**. Stoke checks waiting turns about once a minute when idle and follows the same run after a restart. You can steer the active turn in T3. If you interrupt it or a new turn takes over before collection, Stoke blocks the item for review. A disconnected wait keeps the run ID for Retry recovery. Later conversation does not change an already collected patch. T3 keeps the worktree for follow-up. It shares Git history and remotes with the project. Stoke snapshots changes with a temporary index, then tests separately and requires Apply to change the target branch.

## Conflicts with local edits

Stoke checks current, reviewed patches for conflicts when the worker is free. Separate unstaged edits can coexist with a cleanly applying patch. For an overlap, Stoke copies eligible tracked, unstaged Rust changes in the task's packages to a disposable clone. Staged changes in scope and untracked file collisions require attention. Pause stops new recovery jobs.

Git merges the independent sections. Sonnet receives the eligible local diff, reviewed patch and conflict regions through a T3 thread. Stoke accepts replacements inside those regions and single-line call adaptations on locally added lines in the same conflicted source files. A request for an intent decision stops recovery. Verification failures allow up to two retries. Stoke tests and benchmarks the result against a copy of the local baseline and asks Opus to check that both changes survive. The T3 thread and provider inputs can contain uncommitted code.

Apply requires a fresh click. Stoke checks the snapshot again and retests both the original patch and the combined result. The original fix is the only change in the commit. The reconciled local changes remain unstaged. A new branch tip or a changed snapshot invalidates the resolution.

## Behavior and limits

- For the optional Kiln profile, use one configuration per checkout. Only new or modified Rust source and test files in the selected packages are eligible. The benchmark generator is protected. Manifest changes, deletion and unrelated edits are rejected. Work starts from committed code on the configured branch. Uncommitted edits are excluded from the proposed commit.
- The investigator searches independently of the execution queue. Gemini (gemini-4-neon-medium) looks for work in an isolated clone, with Claude Sonnet 5.5 fallback on failure. Sonnet also classifies reports, investigates and repairs. Stoke makes no automatic Codex calls. The daemon tests an exported patch on a clean clone with the task-specific checks above. Claude Opus 5.5 (claude-opus-5-5) independently reviews the patch and must approve its exact digest. No-finding reports have no Apply action. Background calls consume the signed-in accounts' usage. Keep secrets out of issue reports.
- An initial failure permits two repair attempts. Exhaustion exposes Retry recovery. Each branch change invalidates open approvals. Apply repeats tests and checks touched paths before a fast-forward commit. Restarting invalidates approvals and never replays an interrupted Apply click.
- The Kiln profile has stricter package and benchmark requirements than generic projects. No cloud scheduler or T3 scheduled task is required.
- `stoke import FILE` seeds an empty state directory from a trusted local JSON snapshot with archived orders, an absolute source checkout path in archive, and an RFC 3339 next scan timestamp in next. Remove old tokens from snapshots. Applied entries remain historical. Pending patches go through testing and review. Never run the previous scheduler alongside Stoke on the same project.

Run `cargo test --release` for local tests. These tests use disposable repositories and do not spend provider usage.

## Adding a benchmark

Create a separate feature card for a new workload. Use a new Rust integration test at `crates/kiln-luau/tests/stoke_bench_<name>.rs`. Use lowercase ASCII letters, digits and underscores in the name. The non-ignored `#[test] fn stoke_bench_inputs()` must include meaningful assertions and generate two files under the workspace's `target/stoke-bench/` with the same stem as the Rust file.

- The `.luau` file starts with `--!optimize 2` on its own line and returns a factory as in the PGO generator. Its module exposes a deterministic numeric `tick(i)`.
- The `.json` file contains an independently computed array of 256 finite numeric results for inputs 1 through 256.

Stoke checks every output before accepting the benchmark. Subsequent performance trials regenerate the workload on both branches, require identical expected outputs, and time changed bytecode with the same paired rounds and thresholds as the built-in workloads. A performance patch cannot add or rewrite a benchmark.

A completed trial without a qualifying gain goes to Done as **No speedup**. The reports remain accessible. A broken test, inconsistent oracle, missing measurement data or failed build is a verification error and never qualifies as a negative timing result.
