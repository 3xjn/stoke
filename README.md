<p align="center">
  <img src="docs/stoke.png" width="116" height="116" alt="Stoke purple flame">
</p>
<h1 align="center">Stoke</h1>
<p align="center">Background agents that bring tested fixes to your T3 Code Inbox.</p>
<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="docs/guide.md#project-checks">Project checks</a> ·
  <a href="docs/guide.md#providers">Models</a> ·
  <a href="docs/guide.md#controls">Controls</a>
</p>

Give a project a goal like **“Make search work without a mouse.”** Stoke looks for bugs, tries a fix in a separate checkout, runs your tests, and asks a second model to review the patch.

![Example Inbox result for a search bug. Pressing Enter opened the second match. The fix selects the first match and passes tests and review.](docs/inbox.svg)

**Open thread** to steer the agent, **Diff** to inspect the change, or **Apply** to rerun checks and commit locally. You can also [open GitHub pull requests automatically](docs/guide.md#automatic-pull-requests) for new verified fixes. Merging is manual by default. You can [enable automatic merging](docs/guide.md#merge-verified-fixes-automatically) per project.

- **Rolling-wave roadmaps:** Define milestone outcomes in [`roadmaps/`](roadmaps/README.md) so Stoke plans one milestone at a time, runs parallel cards across worker slots, and verifies an integration gate before advancing.
- **Flexible model routing:** Run Claude-only (Sonnet 5.5 + Opus 5.5), or enable Gemini Helium execution with optional Neon escalation on roadmaps alongside Claude planning and Opus review.
- **Cleans up after itself:** Old checkouts, branches, builds and leftover programs go away on their own. Unsaved work stays recoverable for 30 days, and the build folders of all projects share [one size limit](docs/guide.md#cleanup).
- **Media attachments:** Agents can attach screenshots or screen recordings (PNG/JPG/WEBP/GIF/SVG ≤ 4 MB, MP4/WEBM ≤ 25 MB) in `.stoke-attachments/` to show directly on cards without committing them to Git.

## Quick start

For Windows with [T3 Code v0.1.16](https://github.com/pingdotgg/t3code/releases/tag/v0.1.16). You’ll need Git, Rust with MSVC, Node, pnpm, and a Claude login in both T3 and Claude Code. [Exact versions and setup](docs/guide.md#windows-setup)

```powershell
cargo install --locked --git https://github.com/3xjn/stoke.git stoke
stoke setup --dest "$HOME\stoke-t3"
stoke serve
```

1. In T3, choose **View → Use Custom Frontend** and select the folder printed by setup.
2. Open **Inbox → All projects**, pick a trusted repo, enter a goal, and click **Enable Stoke**.

Leave T3 and Stoke running. Open **Stoke** to add work, inspect live implementer threads and native diffs, or [queue tasks from a chat](docs/guide.md#board). The investigator keeps looking for new cards every 30 minutes, even while the worker is busy.

Stoke detects Rust, Go, Python, and JavaScript test suites. [Define custom checks](docs/guide.md#project-checks) for other setups.

> [!IMPORTANT]
> Tests run locally with your permissions. Agents can send project code to your signed-in providers. Each enabled project uses subscription quota independently.
