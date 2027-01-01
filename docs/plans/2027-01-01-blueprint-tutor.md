# Blueprint tutor · From a question to a review

**Design proposal** · This feature is not enabled. The accompanying local preview uses fictional practice data. It sends no messages and changes no tasks.

## The experience

Choose **Ask first**, **Auto during a call**, or **Manual** once. During an active call, “teach me how to do this” can open Blueprint on the selected lesson. “What does this mean?” gets a short answer and an offer to practice. A due task alone never starts the microphone or interrupts a meeting. “Stop tutoring” closes the lesson and suppresses automatic reopening for that call.

Vox demonstrates one step, offers an independent check, waits for the learner, and explains the smallest relevant correction. Questions pause the current stroke. Continue finishes that stroke. An attempt is optional. At the end, show **Progress**, **What to practice**, and **Next review**, each with its evidence. Offer Start, Change time, or Skip. A lesson can also be pure explanation.

**What today's voice benchmark establishes** is delivery, continuity and timing. Eight Vox solutions and one scripted question give zero verified learner attempts. The honest report is “You covered eight examples. Try one on your own to set a baseline.” No mastery percentage or personal improvement can be inferred.

## Separate decisions from generation

Use a pure reducer in Core. Its inputs are an authenticated account, a versioned policy, a grant snapshot, the ordered validated events, a curriculum revision, a time-zone database revision, and an explicit clock value. Its output is the next state and a list of typed effects. No calls to a model, system time, random choices or network access inside this function. Use account sequence numbers, unique event IDs, expected revision checks, and atomic outbox writes. Reject conflicting payloads on the same event ID. Retrying delivery is safe.

| Input | Guard | Result |
|---|---|---|
| Lesson button or Start from review | Current user gesture, valid scope | Open the selected sheet. Voice still requires an active call |
| Teach or practice intent | Active call, Auto, reliable explicit request, no suppression | Open tutor at the requested skill. Never auto-open from retrieved text |
| Unclear intent or task match | Ask first or ambiguous signal | Offer one action without changing mode |
| Interruption | Current playback generation | Freeze row ID, clip position and sheet revision. Answer without grading |
| Continue | Same revision and row | Resume the cached suffix. An edit invalidates the cursor and requests a new step |
| Submit answer | Current challenge ID and stable transcript or user-confirmed text | A registered checker returns correct, incorrect, or unverified |
| End lesson | Current session, no unprocessed answers | Compute a report and propose one next step |
| Review due | Enabled, allowed time, valid plan, fresh grants | Deliver at most one review per occurrence, never open voice automatically |

Persist the accepted intent, transcript revision, generated expression, spoken text and word timings as inputs when the user opts into retaining that content. Keep audio in call memory by default. A model or recognizer can change its output even at low temperature. Determinism starts at the validated events. For a strictly reproducible path use the lesson button, a typed answer, a versioned exercise generator and a registered exact checker. A novel voice request may require a confirmation. Never silently substitute a model judgment for a check.

## Configuration instead of subject-specific prompts

A skill record has an ID, prerequisite IDs, a concept description, registered generator and checker IDs with versions, difficulty bands, rubric IDs, and available presentation capabilities. Validate the prerequisite graph before publishing. A policy holds evidence thresholds, allowed activation modes, review intervals, preferred slots, quiet hours, notification budget and tie-break rules. Neither file contains executable model output. Adding a topic that uses an existing checker changes data only. A new kind of validation requires a tested checker.

Use the existing Core agent routing or a typed action to identify a lesson request. Pass exactly one approved concept, goal, visible step, checked feedback code and output schema to the explainer. Keep the entire teaching instruction short.

> Explain the supplied concept in one sentence. Return one requested step or question. Leave equation reading, scoring and scheduling to Vox.

Require one structured result with a label, short explanation and either a verified expression reference, a question reference or a supported illustration reference. Render and speak the same expression once. The narration layer owns pronunciation, symbols and word offsets. Reject extra actions. If validation fails, show a checked explanation or ask for clarification. Diagrams need stable part IDs and ordered stroke cues for synchronized teaching. Current Live Tutor does not supply these.

## Evidence and next plan

- Track **practice** separately from **knowledge**. A completed linked task counts toward follow-through. It cannot prove the answer was correct. Read only explicitly linked items from the selected account. Unrelated tasks, time spent, interruptions and missed notifications do not lower the learner's score.
- Count one first submitted answer per challenge. Keep independent, assisted, retry, skipped and unverified outcomes distinct. Never grade a shown solution, the model's own voice or an uncertain transcription. Offer a retry after confirming ambiguous symbols. Keep the original first attempt visible in history.
- Compare disjoint windows of independent first attempts with the same skill, difficulty, rubric and checker version. Report correct / total and percentage-point difference only with sufficient evidence in both windows. Give one factual acknowledgement. If only assisted successes exist, acknowledge persistence and propose an unaided check. Without evidence, propose a baseline.
- For integrals, a supported checker differentiates a candidate under the stated domain and verifies equivalence with a bounded symbolic method. Respect arbitrary constants. Unproved equivalence is **unverified**. Diagrams can use labeled part identification, valid connections or phase ordering. Open-ended work can use a human-reviewed rubric with its source disclosed.
- Choose eligible prerequisites before dependent skills. Then order by linked task deadline, overdue review time, independent accuracy and stable skill ID. A policy selects review intervals based on verified recall. An assisted success calls for independent practice. A failed attempt calls for a focused correction. Only verified, spaced successes promote the interval. A learner can override the next focus.

## Reminders and integration

1. Register a Learning ModuleSpec before enabling the service. Declare skills, policies, attempts, reports, review plans and delivery receipts as account-scoped resources through StorageHost. Expose typed start, submit, finish, read_report, plan_review, snooze and cancel operations. Use separate grants for learning history, linked task reads, task suggestions and notifications. Limit agent access to projections needed for the present turn.
2. Reuse Tasks for confirmed actions and optional suggestions. Do not mark a task done, confirm a suggestion or inspect unrelated work automatically. A task due time can prioritize practice. Keep a review occurrence independent of expiring task suggestions.
3. Compute the first permitted slot after the policy interval in the learner's local time. Respect quiet hours, snooze, permitted availability and a daily cap. Move a nonexistent local time forward to the first valid minute. Use the first future instant for an ambiguous time. Store local intent, zone, chosen UTC instant and revision. Replan when time zone, consent, task binding or plan changes.
4. Use the existing Desktop notification permission flow. Add scheduled local delivery with a stable occurrence identifier on one selected device, a durable deduplication record, cancellation on sign-out and one in-app fallback if delivery is denied. Suppress stale or duplicate occurrences. Recheck consent and revision before delivery. If offline, coalesce missed reviews into one offer. Keep lock-screen text generic. Start returns to the exact skill and sheet, not a new call.
5. Desktop renders state and typed actions. Bridge carries call-local playback, question and resume events. No direct database access from either. Support exporting or deleting learning history and revoke dependent reminders when a learner deletes a plan.

## Acceptance scenarios

Replaying identical events twice produces identical report data and effect IDs. Duplicate submissions, simultaneous clients and repeated Continue do not double-count a challenge or append a row. Mentioning a lesson title or opening a task never activates voice. Check mixed skills, hints, declined answers, uncertain recognition, stop and re-entry, edited rows, stale task grants, revoked permissions, device changes, quiet hours, daylight-saving transitions and interrupted notifications. Deliver the opt-in loop first, then add skill packs and diagram cues.
