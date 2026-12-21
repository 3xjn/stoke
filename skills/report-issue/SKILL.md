---
name: report-issue
description: Add tasks to the project's Stoke kanban, board, backlog or T3 Inbox. Use when asked to queue work, defer an investigation, add a card or track a task, and for evidence-backed bugs found outside the current task.
---

For a connected project, "add it to the kanban" means Stoke by default. Use an explicitly named external tracker instead if requested. Do not create a second board, search for GitHub Projects, or ask which board when the project is clear.

1. Use the checkout root, project name or repository slug. Check existing cards with `stoke backlog list --project "example/app"`. Use the full root when names collide. If disconnected, explain that the project needs enabling in T3 Inbox. Never enable a new project implicitly.
2. For each distinct task use `stoke backlog add --project "example/app" --title "Short outcome" --description "Relevant context and how to verify the result"`. Preserve the requested intent. Call out unverified assumptions and project limitations. For a concrete bug with file references use `stoke report-issue --project "example/app" --title "Observed problem" --evidence "Expected behavior and reproduction" --file "src/main.ts:64"` instead. Both write to the same board.
3. For dependent work, submit prerequisites first and pass their receipt IDs with `--depends-on ID` when creating the dependent card. Repeat the flag for multiple prerequisites. Queue order and prose alone do not enforce dependencies. Use `stoke backlog list` to check `waitingFor`.
4. Check the JSON receipt. Report the returned ID and whether the task was new or already present. Do not resubmit duplicates or launch a second agent. T3 supplies the source thread automatically. Never invent thread IDs.

Cards are live work. Stoke picks them up automatically unless paused, consumes provider quota and can open a PR when configured. Respect planning-only and read-only requests. Do not queue tasks from inside a Stoke worker. Omit private chats, secrets and raw logs. Never turn a speculative idea into a confirmed bug.