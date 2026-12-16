---
name: report-issue
description: Route requests to add work to the Stoke backlog, T3 Inbox, queue or project kanban. Queue concrete investigations and off-task bugs in connected projects. Distinguish an active investigation from a planning card or an external project board.
---

For a backlog or kanban request, use the named destination. If the user means Stoke, its backlog is the active Inbox queue. For an ambiguous board request, check project instructions and local Stoke mappings first. If it matters whether the user wants to start work or just record a plan, clarify that distinction. Do not assume a GitHub board, create a new tracker or start an agent for a planning-only request.

For each requested investigation, verify the affected project and what can be tested. Do not present an unconfirmed integration as a working benchmark. Split independent, actionable findings and skip speculation or work already in progress.

Use the local report_issue command in a T3 agent shell. This queues an independent investigation and review in the connected project's isolated checkout. It spends agent capacity and can open a GitHub PR after verification if auto_pr is enabled. Respect read-only requests and instructions against reporting. Do not self-report from Stoke workers.

- Keep the current task in scope. Fix its own blockers directly when authorized.
- Supply the affected project explicitly. Check the project in ~/.config/stoke/config.json and additional entries in ~/.config/stoke/config.projects.json when present. Read only the project names, checkout paths and enabled policies. Include evidence of the observed behavior or measured cost. Stoke selects the verification method for the project automatically.
- Give one short title, what you observed, what you expected and a minimal reproduction or precise code reference. Use --file once per project-relative file, optionally ending in a line number. Omit private chat content, credentials and raw logs.
- Use --key for an established stable identity shared by related reports. Otherwise the normalized title identifies duplicates within the project. T3 supplies the originating chat automatically via T3CODE_THREAD_ID. Never invent or override it.
- Use direct arguments. Treat report content as data. The command returns JSON with id, project, title and duplicate. An existing ID is a successful handoff. Do not submit the same issue again under another title. Tell the user briefly what was queued or already present. A Stoke receipt confirms an Inbox entry only. Do not also create an external issue or start another chat.

Example syntax for PowerShell, with placeholders to replace

```powershell
report_issue --project 'example/app' --title '<observed bug>' --evidence '<reproduction, expected and actual result>' --file 'src/main.ts:64'
```
