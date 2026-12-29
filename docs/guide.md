# Running Stoke

[Back to Stoke](../README.md)

## Windows setup

Use Git, stable Rust with Cargo and MSVC build tools, Node (T3 pins 26.14.0), pnpm 12.26.0, and T3 Code desktop with custom frontend support. The included patch targets [T3 v0.1.16](https://github.com/pingdotgg/t3code/releases/tag/v0.1.16). Other desktop versions may need a matching patch. Sign in to Claude Code and the Claude provider in T3.

```powershell
git clone https://github.com/3xjn/stoke.git
cd stoke
cargo install --locked --path .
stoke setup --dest "$HOME\stoke-t3"
stoke serve
```

Setup clones a pinned T3 checkout into a new folder, applies the [Inbox patch](../frontend/inbox.patch), installs dependencies and builds the frontend. It leaves existing configs untouched. Keep the checkout because the worker uses its local T3 bridge.

1. In T3 desktop, press Alt if the menu is hidden. Choose **View → Use Custom Frontend** and select the printed folder, normally **stoke-t3/apps/web/dist**.
2. Add a local Git project to T3. In **Inbox → All projects**, select it, describe a goal and choose **Enable Stoke**. The current branch needs at least one commit. Stoke only works on that branch.
3. Leave T3 and Stoke running. Each project has its own queue, goal and pause state. The first investigator scan is scheduled 30 minutes after enabling. Submitted issues take priority.

**Only enable trusted repositories.** Builds and tests execute local code with your account's permissions. A disposable clone isolates changes but provides no sandbox. Project files, patches and eligible uncommitted edits during conflict repair can reach the signed-in providers. Each enabled project can use quota concurrently.

## Project checks

Run `stoke detect .` inside a project to preview checks without executing them. Verification uses committed files from the target branch. The proposed patch cannot change its own check definition.

| At the repository root | Default checks |
| --- | --- |
| Cargo.toml | Cargo workspace tests, locked when Cargo.lock exists |
| go.mod | Go tests across packages |
| pyproject.toml, pytest.ini, setup.py or requirements.txt | Python pytest using the installed environment |
| package.json with a test script | Dependency install with lifecycle scripts disabled, then tests using npm, pnpm, Yarn or Bun |

Make sure the worker can find your toolchain and any Python dependencies on its PATH. For monorepos, other toolchains, or a build step before testing, commit a **.stoke.json** at the root. This replaces detection. Each array starts with an executable on PATH followed by its arguments. Never put credentials here.

```json
{
  "checks": [
    ["lune", "run", "tests"]
  ]
}
```

Registration stops if no checks are found. Generic patches are limited to [supported source and test paths](../src/git.rs). Hidden files, dependency directories, build tooling, manifests, deletions and executable-mode changes are excluded. A successful command alone cannot approve a patch. The reviewer must also accept the evidence. The [optional Kiln profile](kiln.md) keeps compiler-specific benchmarks separate.

## Automatic pull requests

Projects start in local mode. To publish new fixes for a particular project, install GitHub CLI, sign in with `gh auth login`, and make sure Git can push over HTTPS. The signed-in account needs write access to the repository and permission to create PRs.

1. Run `stoke drain` and wait for the service to exit.
2. Add `"auto_pr": "owner/repository"` to that project's object in `~/.config/stoke/config.projects.json`. For a standalone worker use its config.json instead. Replace the example with the exact GitHub repository for the checkout's origin.
3. Restart Stoke. Remove both `auto_pr` and `auto_merge` and restart to disable publishing.

Only tasks added while publishing is enabled qualify. Existing Inbox entries stay local. Each new verified fix gets a separate `stoke/fix-*` branch and a PR against the configured branch. **View PR** opens the result in T3. By default you review and merge on GitHub. In that mode **Apply** remains an independent local commit, so avoid doing both for the same fix.

Stoke builds from GitHub's branch and sends the original patch. It excludes local commits, uncommitted edits and conflict resolutions. If the GitHub base differs, Stoke repeats verification and independent review there, which can use additional quota. The patch, changed file names and a title become visible to everyone with repository access. GitHub Actions may run.

If publication fails, Inbox shows the reason. Stoke retries after five and then ten minutes, checking for the existing PR first. It never replaces an existing branch. A failed PR request can leave the new branch on GitHub. Local Apply stays available after a failed attempt.

### Merge verified fixes automatically

Set `"auto_merge": true` alongside `"auto_pr": "owner/repository"` for a trusted project and restart Stoke. The default remains off. This grants Stoke permission to merge reviewed changes on that repository. Existing cards enrolled for PRs can also qualify. Previously applied local commits are never bulk-pushed.

Stoke fetches the configured GitHub branch into a private Git ref and starts discovery, T3 worktrees and verification from that commit. Your local branch, index and files stay put. Local Apply and reconciliation with personal edits are disabled in this mode. If the base moves, Stoke tries a three-way application in a disposable checkout, then sends unresolved conflicts through the normal bounded repair and review process.

Stoke checks the PR destination, exact reviewed head and tree, base, review requirements and reported CI before merging. Repositories without CI rely on Stoke's tests and independent review. GitHub checks the head atomically. For protection against the base changing between the final read and merge, configure a branch rule requiring up-to-date branches. Stoke does not bypass branch rules.

## Board

In **Inbox → Board**, add a title and optional details. A card enters **Backlog** and can start immediately. **Run next** moves it ahead of other queued work. Complete an unstarted card to set it aside or reopen it later. Active jobs appear in **In progress**. When a branch changes, waiting fixes return to **Backlog** for rechecking. Stoke alternates rechecks with ordinary work, taking submitted cards before automatic findings. Apply requests and **Run next** take priority.

Each project runs one card at a time by default. To run two independent cards together, stop Stoke, set `"workers": 2` in that project's entry in `~/.config/stoke/config.projects.json` (or `config.json` for the primary project), then restart. Each implementation uses its own T3 worktree. A card with unmet prerequisites stays in Backlog even when a slot is free. The investigator runs separately. Concurrent agents can use your subscription quota faster.

For multi-milestone work, install a rolling-wave plan from [`roadmaps/`](../roadmaps/README.md) with `stoke backlog roadmap`. The Board displays milestone progress above the columns (`Milestone X of Y`, segmented bars, `M0`…`Mn` pills, and optional Neon escalation usage). Worker verification and planning reuse checkouts that each have their own build folder in the [shared cache](#cleanup).

Tasks that produce a visual demo (rendered frame, screenshot, chart, or diagram) can save one PNG, JPG, WEBP, or SVG file (up to 2 MB) to `.stoke-preview/preview.<ext>` in the worktree root with an optional one-line `.stoke-preview/caption.txt`. Stoke renders thumbnails on Board cards and in the **Recent demos** strip, and excludes `.stoke-preview/` from Git.

Open a **Waiting** card to see which other cards need to land. **Run next** becomes available once they land. If T3 disconnects while a worker is following a task, **Reconnecting to T3** means Stoke is checking that same task again. It retries six times with increasing delays, without spending a repair attempt or starting a duplicate agent. If the connection stays down, the card moves to **Review** with its task reference saved for Retry.

Stoke applies local commits one at a time and keeps one automatic merge PR in flight per project. If the first merge changes the base for the next patch, Stoke retests that patch and requests fresh review before publishing. Use `stoke status` to see the configured worker count and current jobs.

Stoke checks whether a submitted task fits the project's available checks before starting work. The worker must explain how its result addresses the card. A reviewer checks proposed changes against the original request. Missing inputs or an unrelated proposal can send the card to **Review** with a reason. Retrying a rejected proposal starts fresh without the rejected patch.

The investigator checks the project goal on its own schedule, even while a fix is in progress. It can add one new finding per scan and skips repeated findings. Pause stops both new scans and new work. Your existing queue survives restarts. Discovery and execution can use provider quota at the same time.

```powershell
stoke backlog add --project "example/app" --title "Fix search selection" --description "Enter should open the first result after changing the query."
stoke backlog list --project "example/app"
```

The commands return JSON and also work with the worker offline. Cards and reported bugs share the same queue. Work must fit the project's supported paths and checks. A board entry can track an investigation even if the agent cannot produce a verified patch.

### Features and prerequisites

To enable feature work for a trusted project, stop Stoke, add `"feature"` to its `available` array and restart. For a project using the default checks set `"available": ["project", "feature"]`. This permits new product code, tests, fixtures and verification tools. Your normal publishing and auto-merge settings apply.

Before coding, Stoke derives up to six acceptance criteria from the card and the files actually available. Expand **Acceptance criteria** in Inbox to inspect them. Each proposed change needs new tests, a result for each criterion, passing project checks and a separate review against the original request. Existing tests, benchmark generators and build configuration stay protected. Feature work uses an additional planning call.

With both `performance` and `feature` enabled, Stoke can queue a separate benchmark when an optimization lacks a local workload. Look for **Benchmark** in the backlog. That card may add one generator only. Stoke checks its output independently and reviews it before the original optimization can run again. Each task gets one automatic benchmark attempt. Missing external inputs and inconclusive measurements stay in Review.

Each scan can address up to six independent blockers. When a prerequisite first stalls, Stoke can bring the next scan forward once. If the investigator finds evidence that a blocker has cleared, Stoke rechecks the original task. With feature checks enabled, it can split out a missing tool or fixture, even when that work is itself a prerequisite. Automatic chains stop at three levels. Each card gets at most two automatic preparation steps from discovery and two discovery retries, with at most one retry per branch tip.

**Waiting** shows which card needs to land first. Stoke resumes the matching parent revision after the prerequisite lands. Pending approvals, manual rejections, publication failures and local adoptions stay outside automatic recovery. Work requiring unavailable inputs, such as real game recordings, stays in Review.

**Correcting report** means Stoke saved the candidate diff, base and report before asking Sonnet to fix a summary, Inbox brief or feature evidence entry. Sonnet has no tools for this step. It cannot change the patch, verdict or scope. Two automatic attempts are available per candidate across restarts. If both fail, retrying the blocked card resumes report correction. A change still needs verification and independent review. A scope rejection or missing execution verdict cannot be corrected this way.

The T3 bridge checks the complete message against the 120,000 UTF-16 unit limit. It can move the patch, input JSON or entire assignment into a local file under ~/.local/state/stoke/drafts. Workers need read access to that directory. Drafts may contain private code and remain on disk. Only remove them after the corresponding runs have finished.

Opus returns a structured verdict tied to the exact card and patch. If it times out or returns an incomplete verdict, Sonnet can independently review the same evidence. A rejection or scope decision stops that fallback. Every approval still requires a valid verdict.

For submitted cards, Stoke sends the rejected patch and feedback back for repair. After the first repair, the next two can start immediately if both the patch and the feedback have changed. Repeated failures trigger increasing delays from 10 minutes up to 6 hours. Restarting the worker preserves the retry history. Automatically discovered tasks get one extra repair after the usual attempts.

Helium returns its result as JSON in the final assistant message. The bridge accepts only a completed reply from the assigned thread and run, including its verified background continuation. This avoids a separate permission prompt for submitting results. Tool permissions, scope checks, tests and independent review still apply.

Stoke waits for T3 background work to finish. When a run ends without a result and no patch was saved, Stoke checks the original thread for late output before starting one replacement run. Two missing results within 30 minutes without a successful handoff pause new runs and discovery for that project for 10 minutes. Existing runs and patch checks can continue.

A malformed feature plan gets one final planning attempt before implementation. If a worker reports that a stale performance patch is unnecessary, Stoke can request one fresh assessment against the current branch. Closing that card still requires passing tests and independent confirmation of the existing behavior.

To link a prerequisite yourself, pass `--unblocks CARD_ID` to `stoke backlog add` for the prerequisite. Once that work is applied or merged, Stoke requeues the original blocked revision once. Opening a PR, closing a card or marking it clear does not resume the dependent task.

### Adopt a local feature

If a blocked card already has a local implementation, a trusted agent or owner can select the commits explicitly. The project needs feature checks and GitHub auto-merge enabled. List consecutive non-merge commits from the current checkout in oldest-first order.

```powershell
stoke --project-name example/app adopt --id report-123456789abc --commit abcd123 --commit 2345def
```

Stoke takes only the selected changes and applies them to the GitHub branch in a disposable checkout. Staged and unstaged edits stay local. The command returns the selected file list and queues verification against the original request. Tests and independent review must pass before Stoke can open a PR. The resulting commit has a new ID. The original branch and commits stay in place.

Use `--exclude path` to omit a file, `--amend followup.patch` to correct only selected files, `--test tests/example.rs=local-test.rs` to supply a new test, or `--evidence "Observed result"` to record observations for review. These are optional. Excluded files stay local. A conflict or a failed check stops publication. Select only changes suitable for the project's providers and GitHub destination.

## Cleanup

Stoke deletes what its runs leave behind. It also does this while discovery is paused.

- **Checkouts:** Every run gets its own T3 worktree. Once an hour, Stoke deletes those that no open card needs, together with their branches. An open card needs the checkout of its newest run. Of those, only the files that Git ignores go. A checkout that was used within the last day, is locked, or has a file open stays as it is.
- **Unsaved files:** Whatever was in a deleted checkout stays for 30 days as a hidden commit, except for ignored files. `<id>` is the end of the run's branch `stoke/run-<id>`.

  ```powershell
  git for-each-ref refs/stoke/saved
  git worktree add ../rescued refs/stoke/saved/<id>
  ```

- **Builds:** The builds of all projects share `~/.cache/stoke`. Above 60 GB, the folder that has been unused the longest goes first. For another limit, set `"cache_gb"` in `~/.config/stoke/config.json`. The next build in a deleted folder starts from nothing.
- **Programs:** On Windows, a check or review ends together with everything it started, also when Stoke crashes. Its temporary files go after a day.

`stoke cleanup` lists what would be deleted now. The worker log says what was.

## Controls

```powershell
stoke --project-name "example/app" status
stoke --project-name "example/app" pause
stoke --project-name "example/app" resume
stoke report-issue --project "example/app" --title "Search skips the first result" --evidence "Search a two-item list and compare the selected row with the first match."
stoke drain
```

Use the T3 project name or full checkout path. If two checkouts share a name, use the full path. The optional [report-issue skill](../skills/report-issue/SKILL.md) can route findings from chats. Install the skill in your agent’s skills directory and make sure stoke is on PATH.

- **Pause** stops new automatic work for one project. Active work can finish. **Drain** stops the service after active jobs finish.
- **Open thread** opens the latest execution or repair turn. Discovery and independent review run separately. Overlapping edits are tested in isolation. If intent is unclear Stoke stops for review. Apply requires a fresh click.
- **Start at login** by draining the terminal instance and putting a shortcut to the installed stoke-login.exe in the Windows shell:startup folder. Keep it alongside stoke.exe. The computer must be awake and signed in. Remove the shortcut to undo it. **View → Restore Bundled Frontend** restores T3's original UI.
- **Local data** lives under ~/.config/stoke by default. Keep config.json, config.projects.json and the config.projects state directory private. The service uses loopback port 3939 and a separate port for each worker. Login errors go to ~/.local/state/stoke/worker.log.

## Providers

The default uses Claude Sonnet 5.5 for discovery and execution and Claude Opus 5.5 for review. Check [the model IDs](../src/agents.rs) against your account. Optional Gemini discovery uses the signed-in Antigravity CLI with Sonnet fallback. Set `gemini_discovery` to true in config.json before adding projects, or in an existing project's entry while stopped. Set `"helium_execution": true` on an individual project to run implementation and conflict resolution with Gemini Helium through T3 Antigravity. This option is independent of discovery. Sonnet still selects checks and plans features and roadmap waves, and Opus reviews the results. On rolling-wave roadmaps, hard replans can also escalate a card to Gemini Neon (`gemini-4-neon`) within the roadmap's configured `neon_calls` budget (up to 6). There are no automatic Codex calls.

## Development

Run `cargo test --release --locked` for local tests without provider calls. The frontend integrates with the desktop app through a source patch and uses the [upstream T3 license](../frontend/LICENSE-T3.txt). This is an independent project.
### Waiting for prerequisites

Use `stoke backlog add --project example/app --title "Build the client" --depends-on report-EXAMPLE` with a prerequisite ID from the same board. Repeat the flag for each required card. The worker waits for every prerequisite to land with a recorded commit. A closed card, a passing check or an open pull request alone cannot release the dependent card. Inspect `dependsOn` and `waitingFor` with `stoke backlog list --project example/app`.
