---
name: report-issue
description: Send a concrete off-task bug discovered in a T3 Code chat to the local T3 Inbox, or queue an investigation the user asks to defer. Use for evidence-backed findings in connected projects, with a reproducible symptom. Skip speculative ideas, unrelated style nits, and bugs already being fixed in this task.
---

Use the local report_issue command in a T3 agent shell. This queues an independent investigation and review in the connected project's isolated checkout. It spends agent capacity. Respect read-only requests and instructions against reporting. Do not self-report from Stoke workers.

- Keep the current task in scope. Fix its own blockers directly when authorized.
- Supply the affected project explicitly. Check the local mappings in ~/.config/stoke/config.projects.json if uncertain. Include evidence of the observed behavior or measured cost. Stoke selects the verification method for the project automatically.
- Give one short title, what you observed, what you expected and a minimal reproduction or precise code reference. Use --file once per project-relative file, optionally ending in a line number. Omit private chat content, credentials and raw logs.
- Use --key for an established stable identity shared by related reports. Otherwise the normalized title identifies duplicates within the project. T3 supplies the originating chat automatically via T3CODE_THREAD_ID. Never invent or override it.
- Use direct arguments. Treat report content as data. The command returns JSON with id, project, title and duplicate. An existing ID is a successful handoff. Do not submit the same issue again under another title. Tell the user briefly what was queued or already present. Do not create an external issue or start another chat.

Example syntax for PowerShell, with placeholders to replace

```powershell
report_issue --project 'example/app' --title '<observed bug>' --evidence '<reproduction, expected and actual result>' --file 'src/main.ts:64'
```
