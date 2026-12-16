# Stoke

Stoke looks for useful work in your local Git projects and brings tested fixes to a shared **Inbox** in T3 Code.

Give a project a goal like “Keep frame times steady when lots of enemies spawn.” Stoke looks for a specific problem, works in a separate T3 worktree, tests its patch in a disposable clone, and asks a second model to review it. Open the thread to steer the work or inspect the evidence in Inbox. **Apply** reruns checks and commits locally. Stoke never pushes.

## Install on Windows

Use Git, stable Rust with Cargo and MSVC build tools, Node (T3 pins 26.14.0), pnpm 12.26.0, and T3 Code desktop with custom frontend support. The included patch targets [T3 v0.1.16](https://github.com/pingdotgg/t3code/releases/tag/v0.1.16). Other desktop versions may need a matching patch. Sign in to Claude Code and the Claude provider in T3.

```powershell
git clone https://github.com/3xjn/stoke.git
cd stoke
cargo install --locked --path .
stoke setup --dest "$HOME\stoke-t3"
stoke serve
```

Setup clones a pinned T3 checkout into a new folder, applies the [Inbox patch](frontend/inbox.patch), installs dependencies and builds the frontend. It leaves existing configs untouched. Keep the checkout because the worker uses its local T3 bridge.

1. In T3 desktop, press Alt if the menu is hidden. Choose **View → Use Custom Frontend** and select the printed folder, normally **stoke-t3/apps/web/dist**.
2. Add a local Git project to T3. In **Inbox → All projects**, select it, describe a goal and choose **Enable Stoke**. The current branch needs at least one commit. Stoke only works on that branch.
3. Leave T3 and Stoke running. Each project has its own queue, goal and pause state. The first idle scan is scheduled 30 minutes after enabling. Submitted issues take priority.

**Only enable trusted repositories.** Builds and tests execute local code with your account's permissions. A disposable clone isolates changes but provides no sandbox. Project files, patches and eligible uncommitted edits during conflict repair can reach the signed-in providers. Each enabled project can use quota concurrently.

## Project checks

Run `stoke detect .` inside a project to preview checks without executing them. Verification uses committed files from the target branch. The proposed patch cannot change its own check definition.

| At the repository root | Default checks |
| --- | --- |
| Cargo.toml | Cargo workspace tests, locked when Cargo.lock exists |
| go.mod | Go tests across packages |
| pyproject.toml, pytest.ini, setup.py or requirements.txt | Python pytest using the installed environment |
| package.json with a test script | Dependency install with lifecycle scripts disabled, then tests using npm, pnpm, Yarn or Bun |

Install the project's toolchain and Python dependencies yourself. For monorepos, other toolchains, or a build step before testing, commit a **.stoke.json** at the root. This replaces detection. Each array starts with an executable on PATH followed by its arguments. Never put credentials here.

```json
{
  "checks": [
    ["lune", "run", "tests"]
  ]
}
```

Registration stops if no checks are found. Generic patches are limited to [supported source and test paths](src/git.rs). Hidden files, dependency directories, build tooling, manifests, deletions and executable-mode changes are excluded. A successful command alone cannot approve a patch. The reviewer must also accept the evidence. The [optional Kiln profile](docs/kiln.md) keeps compiler-specific benchmarks separate.

## Controls

```powershell
stoke --project-name "example/app" status
stoke --project-name "example/app" pause
stoke --project-name "example/app" resume
stoke report-issue --project "example/app" --title "Search skips the first result" --evidence "Search a two-item list and compare the selected row with the first match."
stoke drain
```

Use the T3 project name or full checkout path. The optional [report-issue skill](skills/report-issue/SKILL.md) can route findings from chats. For that skill, copy the installed stoke.exe alongside itself as report_issue.exe on PATH.

- **Pause** stops new automatic work for one project. Active work can finish. **Drain** stops the service after active jobs finish.
- **Open thread** opens the latest execution or repair turn. Discovery and independent review run separately. Overlapping edits are tested in isolation. If intent is unclear Stoke stops for review. Apply requires a fresh click.
- **Start at login** by draining the terminal instance and putting a shortcut to the installed stoke-login.exe in the Windows shell:startup folder. Keep it alongside stoke.exe. The computer must be awake and signed in. Remove the shortcut to undo it. **View → Restore Bundled Frontend** restores T3's original UI.
- **Local data** lives under ~/.config/stoke by default. Keep config.json, config.projects.json and the config.projects state directory private. The service uses loopback port 3939 and a separate port for each worker. Login errors go to ~/.local/state/stoke/worker.log.

## Providers

The default uses Claude Sonnet 5.5 for discovery and execution and Claude Opus 5.5 for review. Check [the model IDs](src/agents.rs) against your account. Optional Gemini discovery uses the signed-in Antigravity CLI with Sonnet fallback. Set `gemini_discovery` to true in config.json before adding projects, or in an existing project's entry while stopped. There are no automatic Codex calls.

## Development

Run `cargo test --release --locked` for local tests without provider calls. The ignored benchmark requires two Kiln copies and Lune. The frontend integrates with the desktop app through a source patch and uses the [upstream T3 license](frontend/LICENSE-T3.txt). This is an independent project.