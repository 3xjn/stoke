# Rolling roadmaps

[Rust to Roblox](rust-roblox.json) and [PS2lift](ps2lift.json) define outcomes and evidence. The existing lists reference previous commitments on this machine. They are not a backlog of proposed implementation steps. On a different board, map those IDs to equivalent commitments or omit the lists before adoption.

## Read-only preview

From the Stoke source directory, build the CLI locally and inspect the plans.

```text
cargo build --locked --offline --bin stoke
target/debug/stoke.exe backlog roadmap --project 3xjn/kiln --file roadmaps/rust-roblox.json
target/debug/stoke.exe backlog roadmap --project ps2lift --file roadmaps/ps2lift.json
```

Preview validates the project, availability of feature checks, Helium configuration and references. The busy array lists cards that would prevent adoption. Preview makes no model calls. The optional --install flag requires the worker lock, refuses busy cards and persists the outcome plan only. A later running worker would start planning. Existing publication settings still apply.

## What happens during a wave

1. The scout uses the current committed target in a disposable checkout. Sonnet has read-only inspection tools, up to 12 turns and six minutes. It receives the milestone proof, existing work, project constraints, prior decisions and failure evidence. Normal speculative discovery yields to the roadmap while it is installed. Unrelated queued work remains eligible.
2. A proposal may add zero to six feature cards, up to twelve per milestone. Each declares exact relative paths, one to four acceptance tests and dependencies on earlier keys. Overlapping file sets must be ordered. The scheduler checks incoming patches against these scopes as well as the usual repository policy. Existing cards preserve their acceptance contracts and wait for new prerequisites.
3. Independent cards share the project's existing worker slots. Each T3 implementation starts on a separate branch and worktree at a specific revision. Helium implements, the local test runner verifies the candidate, and Opus must approve the patch. A missing Opus verdict cannot substitute another reviewer. Existing approvals on carried ready cards are rechecked. A prerequisite needs a landed commit.
4. Repeated review failures or three implementation attempts return the affected card to Sonnet for a smaller prerequisite plan or revised guidance. The failed patch and original criteria stay on the board. A hard replan can request Astra for one implementation attempt per roadmap if astra_calls is 1. Both plans use 0 by default. Reservations count even if launch fails. Provider or quota errors cannot waive tests or review.
5. The integration gate checks commit ancestry and runs the project's checks on the combined target. Opus inspects the checkout and must confirm the required evidence against the same commit. A failed gate returns to planning. Changing the target or relevant queue invalidates an in-flight decision. Only a passing receipt advances the milestone.

The board list exposes wave state, the current milestone index, remaining work, problems and integration receipts. Six attempts per milestone cover planning, replanning and integration together, at least a minute apart. The budget is charged before the external call. Exhaustion holds the wave for operator review. There is no balance lookup, automatic budget refill or automatic Studio session. Record real platform evidence in the project before expecting platform gates to pass. Missing inputs, scope decisions, manual approvals and clear cards without a landed commit can require intervention.

## Earlier fixed plans

The static directory preserves the earlier fixed-card examples for compatibility and regression tests. Their ordering and retry rules below apply to static imports only.

## Rust to Roblox

The goal is an original playable demo with matching native and Luau behavior and measured Roblox performance. [Full plan](static/rust-roblox.json)

| Milestone | Work that can move separately | Exit evidence |
| --- | --- | --- |
| Compiler and host | Rust extraction, arithmetic, state, shared contract, host and packaging | Existing landed cards and runnable Luau |
| Typed SDK | Typed values, ordered events, handle generations, loop flow, helper effects and import diagnostics | Original SDK integration card still passes every criterion |
| Replay | Trace format and first-divergence detector | Per-tick state and event equivalence, plus a deliberately bad trace |
| Playable demo | Movement and waves, collision and restart, presentation | Rojo package, scripted replay and Studio controls check |
| Performance | Handwritten baseline and paired harness | Comparable Roblox measurements at N, 2N and 4N |

The simulation can start from the existing Rust state support. The SDK integration card waits for its pieces. Trace tooling can advance before integration. The benchmark waits for both the playable build and the comparison harness. The separate C# card is outside this outcome.

## PS2lift

The goal is an original interactive homebrew scene rendered in Roblox. [Full plan](static/ps2lift.json)

| Milestone | Work that can move separately | Exit evidence |
| --- | --- | --- |
| Execution | Integer and control-flow foundations, scalar transforms, vector lane semantics | Independent expected values, including unsupported cases |
| Runtime | Memory, descriptor validation and input polling | Correct guest buffer contents with intact guard bytes |
| Graphics | DMA, GIF dispatch, transfers, pixel rules and texture sampling | An actual guest submission produces expected pixels |
| Interactive homebrew | Scene, reference replay, effects and Roblox presenter | Controller-driven frames, first mismatch detection and Studio timing |

The simple untextured scene need not wait for vector effects. Keep Kiln read-only. Preserve the four reference stdout comparisons. Frame probes and independent state comparisons establish only the behaviors exercised.

## Preview and adoption

Run from the Stoke source directory with the locally built CLI. These commands only read project state.

```text
target/debug/stoke.exe backlog roadmap --project 3xjn/kiln --file roadmaps/static/rust-roblox.json
target/debug/stoke.exe backlog roadmap --project ps2lift --file roadmaps/static/ps2lift.json
```

The JSON describes the proposed board. A new row with stage queued is hypothetical until installed. Check new, active, waitingFor and repair. The project ID must match the local configuration and card references must exist. To reuse a plan elsewhere, change project and map existing card IDs or omit card to create a new item. List steps in prerequisite order. Each key must be unique within its project. The verify field is a single testable requirement of 20 to 500 characters.

The optional --install flag requires an offline worker lock and saves the validated plan in one state update. A subsequent worker can pick up work and publish using existing project settings. Installation never starts a worker. The importer is additive. It preserves existing edges, rejects conflicting identities and cycles, and does not reset completed or rejected work. A prerequisite must have an applied commit. A clear finding, a manual completion or a pending review cannot release dependents. An obsolete or already satisfied requirement may therefore need explicit replanning.

## Repair rules

Roadmap review rejections with a saved patch get an immediate retry when both the feedback and patch change. An unchanged patch or identical feedback triggers a three-part regression checklist on that candidate. The reviewer must check the counterexample, a valid control and the full acceptance suite. Another repeat escalates to Sonnet on Helium projects. A repeat after escalation or six automatic passes stops for review. This budget survives restart. Existing cards outside the plan retain their review policy.

A recognized launch throttle waits 15, 30 and 60 minutes before stopping. This relies on explicit CLI signals, not subscription percentages. Missing results, malformed reports, dependency waits and scope failures retain separate handling. No automatic approval or new provider credentials are involved.

Studio observations require a real Roblox environment and suitable input. Missing measurements should be reported as blocked. Local replay does not prove Studio performance.
