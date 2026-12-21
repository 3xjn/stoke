# Rolling roadmaps

A roadmap gives Stoke a sequence of verifiable milestones for any repository without requiring you to write a rigid backlog up front. Keep your personal project roadmaps outside this repository (for example in `~/.config/stoke/roadmaps/`).

## Format

A rolling-wave roadmap is a JSON file describing the overall outcome and ordered milestones:

```json
{
  "project": "org/example-app",
  "outcome": "Ship a reliable, benchmarked CLI and runtime with deterministic integration coverage.",
  "neon_calls": 4,
  "milestones": [
    {
      "outcome": "Core engine handles valid and malformed inputs deterministically.",
      "proof": "Unit and property tests verify deterministic outputs across edge cases and reject invalid inputs.",
      "existing": []
    },
    {
      "outcome": "End-to-end CLI workflow runs cleanly and passes integration checks.",
      "proof": "An automated integration test runs the compiled CLI against fixture workspaces and verifies exit codes and outputs.",
      "existing": []
    }
  ]
}
```

- `project`: Repository name matching your Stoke project configuration (`repository` or project name).
- `outcome`: High-level goal shared with planners and reviewers across milestones.
- `neon_calls` *(optional)*: Budget of escalated runs (using the configured escalation model) for hard replans across the roadmap.
- `milestones`: Ordered list of milestone objects:
  - `outcome`: Concrete capability that should exist when the milestone completes.
  - `proof`: Independent verification requirements that the integration gate must confirm before advancing.
  - `existing` *(optional)*: Existing card IDs on your board that must also land before the milestone advances (leave `[]` for a fresh roadmap).

See [`example.json`](example.json) for a full rolling-wave example and [`static/example.json`](static/example.json) for the legacy fixed-card format.

## Preview and install

Preview validates the project configuration, feature check availability, and any referenced cards without modifying state or calling models:

```bash
stoke backlog roadmap --project org/example-app --file ~/.config/stoke/roadmaps/my-project.json
```

Pass `--install` while the worker lock is free to save the roadmap to the project's local state:

```bash
stoke backlog roadmap --project org/example-app --file ~/.config/stoke/roadmaps/my-project.json --install
```

Once installed, the running Stoke worker plans and executes one milestone at a time.

## How a rolling wave runs

1. **Scout & plan:** A read-only scout inspects the current branch in a disposable checkout and proposes a small wave of scoped feature cards (each with explicit allowed file paths, acceptance tests, and dependency edges for overlapping files).
2. **Parallel execution:** Disjoint cards run concurrently across the project's configured `workers` slots, each in its own isolated branch and worktree.
3. **Local checks & review:** Stoke runs the repository's configured checks locally in isolation, then sends the verified patch for independent review against the acceptance criteria.
4. **Replanning & escalation:** Repeated review or scope failures return the affected card to the planner to narrow scope, add prerequisites, amend acceptance criteria, or escalate within `neon_calls`.
5. **Integration gate:** Once every card in the milestone has landed, Stoke checks commit ancestry, runs the project's integration checks against the combined branch tip, and requires an independent audit of the milestone's `proof` before advancing to the next milestone.
