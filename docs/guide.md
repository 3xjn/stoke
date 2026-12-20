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

Only tasks added while publishing is enabled qualify. Existing Inbox entries stay local. Each new verified fix gets a separate `stoke/fix-?` branch and a PR against the configured branch. **View PR** opens the result in T3. By default you review and merge on GitHub. In that mode **Apply** remains an independent local commit, so avoid doing both for the same fix.

Stoke builds from GitHub's branch and sends the original patch. It excludes local commits, uncommitted edits and conflict resolutions. If the GitHub base differs, Stoke repeats verification and independent review there, which can use additional quota. The patch, changed file names and a title become visible to everyone with repository access. GitHub Actions may run.

If publication fails, Inbox shows the reason. Stoke retries after five and then ten minutes, checking for the existing PR first. It never replaces an existing branch. A failed PR request can leave the new branch on GitHub. Local Apply stays available after a failed attempt.

### Merge verified fixes automatically

Set `"auto_merge": true` alongside `"auto_pr": "owner/repository"` for a trusted project and restart Stoke. The default remains off. This grants Stoke permission to merge reviewed changes on that repository. Existing cards enrolled for PRs can also qualify. Previously applied local commits are never bulk-pushed.

Stoke fetches the configured GitHub branch into a private Git ref and starts discovery, T3 worktrees and verification from that commit. Your local branch, index and files stay put. Local Apply and reconciliation with personal edits are disabled in this mode. If the base moves, Stoke tries a three-way application in a disposable checkout, then sends unresolved conflicts through the normal bounded repair and review process.

Stoke checks the PR destination, exact reviewed head and tree, base, review requirements and reported CI before merging. Repositories without CI rely on Stoke's tests and independent review. GitHub checks the head atomically. For protection against the base changing between the final read and merge, configure a branch rule requiring up-to-date branches. Stoke does not bypass branch rules.

## Board

In **Inbox ? Board**, add a title and optional details. A card enters **Backlog** and can start immediately. **Run next** moves it ahead of other queued work. Complete an unstarted card to set it aside or reopen it later. Only the active job appears in **In progress**. When a branch changes, waiting fixes return to **Backlog** for rechecking. Stoke alternates rechecks with ordinary work, taking submitted cards before automatic findings. Apply requests and **Run next** take priority.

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

Each scheduled scan also considers up to six blocked investigations. If the investigator finds concrete evidence that a blocker has cleared, Stoke rechecks the original task. With feature checks enabled it may instead queue a missing tool or fixture. It skips pending approvals, publication failures and tasks waiting for a linked card. An investigation gets at most one discovery retry per branch tip and two overall. Missing external inputs stay in Review.

To link a prerequisite yourself, pass `--unblocks CARD_ID` to `stoke backlog add` for the prerequisite. Once that work is applied or merged, Stoke requeues the original blocked revision once. Opening a PR, closing a card or marking it clear does not resume the dependent task.

**Correcting report** means Stoke saved the candidate diff, base and report before asking Sonnet to fix a summary, Inbox brief or feature evidence entry. Sonnet has no tools for this step. It cannot change the patch, verdict or scope. Two automatic attempts are available per candidate across restarts. If both fail, retrying the blocked card resumes report correction. A change still needs verification and independent review. A scope rejection or missing execution verdict cannot be corrected this way.

The T3 bridge checks the complete message against the 120,000 UTF-16 unit limit. It can move the patch, input JSON or entire assignment into a local file under ~/.local/state/stoke/drafts. Workers need read access to that directory. Drafts may contain private code and remain on disk. Only remove them after the corresponding runs have finished.

### Adopt a local feature

If a blocked card already has a local implementation, a trusted agent or owner can select the commits explicitly. The project needs feature checks and GitHub auto-merge enabled. List consecutive non-merge commits from the current checkout in oldest-first order.

```powershell
stoke --project-name example/app adopt --id report-123456789abc --commit abcd123 --commit 2345def
```

Stoke takes only the selected changes and applies them to the GitHub branch in a disposable checkout. Staged and unstaged edits stay local. The command returns the selected file list and queues verification against the original request. Tests and independent review must pass before Stoke can open a PR. The resulting commit has a new ID. The original branch and commits stay in place.

Use `--exclude path` to omit a file, `--amend followup.patch` to correct only selected files, `--test tests/example.rs=local-test.rs` to supply a new test, or `--evidence "Observed result"` to record observations for review. These are optional. Excluded files stay local. A conflict or a failed check stops publication. Select only changes suitable for the project's providers and GitHub destination.

## Controls

```powershell
stoke --project-name "example/app" status
stoke --project-name "example/app" pause
stoke --project-name "example/app" resume
stoke report-issue --project "example/app" --title "Search skips the first result" --evidence "Search a two-item list and compare the selected row with the first match."
stoke drain
```

Use the T3 project name or full checkout path. If two checkouts share a name, use the full path. The optional [report-issue skill](../skills/report-issue/SKILL.md) can route findings from chats. Install the skill in your agent?s skills directory and make sure stoke is on PATH.

- **Pause** stops new automatic work for one project. Active work can finish. **Drain** stops the service after active jobs finish.
- **Open thread** opens the latest execution or repair turn. Discovery and independent review run separately. Overlapping edits are tested in isolation. If intent is unclear Stoke stops for review. Apply requires a fresh click.
- **Start at login** by draining the terminal instance and putting a shortcut to the installed stoke-login.exe in the Windows shell:startup folder. Keep it alongside stoke.exe. The computer must be awake and signed in. Remove the shortcut to undo it. **View → Restore Bundled Frontend** restores T3's original UI.
- **Local data** lives under ~/.config/stoke by default. Keep config.json, config.projects.json and the config.projects state directory private. The service uses loopback port 3939 and a separate port for each worker. Login errors go to ~/.local/state/stoke/worker.log.

## Providers

The default uses Claude Sonnet 5.5 for discovery and execution and Claude Opus 5.5 for review. Check [the model IDs](../src/agents.rs) against your account. Optional Gemini discovery uses the signed-in Antigravity CLI with Sonnet fallback. Set `gemini_discovery` to true in config.json before adding projects, or in an existing project's entry while stopped. There are no automatic Codex calls.

## Development

Run `cargo test --release --locked` for local tests without provider calls. The ignored benchmark requires two Kiln copies and Lune. The frontend integrates with the desktop app through a source patch and uses the [upstream T3 license](../frontend/LICENSE-T3.txt). This is an independent project.