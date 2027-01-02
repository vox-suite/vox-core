# Personal memory

Owners can save, search, edit and forget personal notes and preferences. Desktop and Android share one library per signed-in Core account. Supported general text questions can use saved content. Signed-in desktop and Android calls can open on-screen results for explicit spoken requests. Telephone calls, dedicated Meetings, Timeline and Blueprint paths have no access.

## Owner controls

On desktop, open **Connections → Personal memory**. On Android, open **Library → Connections → Personal memory**. Both clients discover the `memory_manager` slot and the owner operations in the account’s Connections catalog. Legacy Android sessions keep their existing Connections screen.

- Add a note with a subject, optional other names and an optional expiry date. Preferences cover answer length, language and whether to include an example. Edit an existing preference to change its value.
- **Use saved memories** enables relevant recall and previews in supported general text chats. It starts off. Turning it off keeps saved items. A preference accompanies unrelated questions only if the owner also checked **Apply automatically**.
- **Forget** removes a saved item across devices. **Forget all memories** asks for confirmation against the current count and preserves the account setting.
- Clients reload on opening, returning to the foreground, reconnecting and receiving a memory write or deletion. A conflicting edit preserves the local draft and offers the saved version. Unsaved drafts and unconfirmed requests stay in the open screen only. Closing the editor or switching accounts discards them.

## Deployment

Set `VOX_MEMORY_ENABLED=1` in the Core process to enable setup and writes. Leave it unset by default. All replicas need the same configuration and stable `VOX_CONNECTOR_KEY`. Core provisions `memory.controls` and `memory.items` using the existing StorageHost and the installed module declaration on startup. A migrated Core database needs no additional manual SQL. A read on a new account does not install a binding.

When the flag is off, existing owners retain read, forget and reset operations. New setup, settings changes, additions and edits are blocked. A revoked storage binding remains revoked. The flag is separate from the owner's stored `enabled` choice. For the text pilot, configure the agent and additionally set `VOX_MEMORY_CHAT_ENABLED=1` on every replica. Unset the chat flag to disable model access independently of management. A previously saved affirmative choice for future conversations remains an opt-in. No rollout flag changes an owner’s stored setting.

## Controlled pilot

Configure `VOX_MEMORY_PILOT_ACCOUNTS` consistently on Core replicas before enabling the chat and voice flags for a limited pilot. Supply a comma-separated list of invited account UUIDs. Include only people who agreed to participate. An invalid UUID stops startup. An account still needs **Use saved memories** turned on and every app call requires a separate opt-in.

| Configuration | Effect |
| --- | --- |
| Variable absent | Existing feature flags and owner consent apply. No pilot feedback or metrics. |
| List of account UUIDs | Only listed accounts with effective access can use agent memory. Owner management remains available for other accounts. |
| Empty string | Pause agent memory for all accounts. The owner can still manage and erase records. |

To pause, set the variable to the empty string or disable the chat flag. **Removing the variable lifts the account restriction.** Keep it set on every replica until a wider rollout is approved. After a change, restart Core and refresh Connections. An existing voice turn from a removed participant gets a memory-disabled response so the next turn can continue without memory.

### Feedback and measurement

In a recall review, participants can choose **Helpful** or **Wrong memory**. After an explicit text search with no match, they can select **Report missed memory**. Feedback never edits an item. Correct a note using **Edit**. Disabled, skipped, ambiguous and unsupported turns do not offer feedback. Old answers remain on screen, but a changed permission, revision or expiry invalidates the feedback request.

A supported reply can contain an opaque `memory_feedback` token. The owner-only `rate_memory` operation checks the active account, binding, generation, permissions, response type and expiration. Tokens expire after at most 15 minutes. For retries, use the original token and choice. Replicas share the standard operation receipt with a random operation ID, keyed fingerprint and control record revision. A second rating cannot replace the first or advance memory generation.

Core emits one JSON `memory_pilot` count summary per active minute per replica. Collect raw JSON lines once from each replica over the same interval and run the following command from the Core directory.

```sh
python3 scripts/memory_pilot.py < pilot-intervals.jsonl
```

The summary accepts only named counters. It excludes prompts, note contents, account IDs and feedback tokens. It counts matched text projections, explicit searches, empty and ambiguous results, selected failures, edits and voluntary feedback. Edits are a proxy for corrections. `helpful_prior_session` estimates return use when the newest referenced confirmation predates the current app process or desktop webview by at least a minute. It uses the elapsed session age supplied at rating time. Feedback is voluntary, so the helpful share applies only to rated matches. Lookup buckets measure local text snapshot time. They exclude model and audio latency. Unflushed counters can be lost on restart.

### Evaluation before expansion

Run `cargo test --locked --lib memory_retrieval_gate -- --nocapture` to score the [100 synthetic cases](../src/connections/memory/evaluation.tsv). The suite fixes the model's tool choice so it tests retrieval, disambiguation, correction targets and projection boundaries. It includes English, Hinglish, Devanagari, aliases, Unicode normalization, current-turn overrides, quoted instructions and expired notes. It requires at least 95% precision and 85% recall and rejects any unrelated disclosure or incorrect correction target. It cannot establish live provider accuracy, language quality, screen-reader behavior or first-audio latency. Review opt-in feedback, provider behavior and end-to-end latency before expanding. Source-linked memories and automatic voice personalization remain outside this pilot.

## Signed-in app calls

Set `VOX_MEMORY_VOICE_ENABLED=1` in Core in addition to the memory and chat flags and the configured agent. The voice pilot defaults off. Deploy the same flags on every Core replica, a Bridge with `memory_v1` support and compatible app builds. Existing clients and calls without a negotiated version retain their ordinary voice path. Unset the voice flag to roll back independently of text chat and owner management.

1. Enable **Use saved memories** in Connections. Start a new app call and choose **Allow for this call**. Each new call starts with voice memory off.
2. Say “Remember that Atlas means onboarding redesign.” Review the suggestion, choose **Edit and save**, correct the draft if needed and explicitly save it. Closing the review discards the suggestion. Saying yes, interrupting or acknowledging audio cannot change the library.
3. On the other device, start an opted-in call and ask “What is Atlas?” Vox gives a spoken cue and shows the matching saved version on screen. Review, correct or forget it there. **Turn off memory** ends the opt-in.

The app advertises `memory_v1` separately from workspace and Blueprint support. Bridge intersects the app offer with the redeemed Core ticket response. It acknowledges a `memory_mode` change only on the bound app socket. Switching clears pending work, queued playback and history. An utterance spanning a toggle is dropped. Opted-in calls skip speculative replies and do not reuse call history, so include the subject in each question. Only a numbered, final speech transcript on the authenticated stream can request memory. Typed call input, tutoring and draft streams are excluded.

Core verifies the live session owner, checks the same account permission as general chat, and offers just the declared recall and proposal tools for memory. Automatic personalization is off. The voice model sees the current utterance and tool schemas. A `memory_review` event carries a version, session, turn, generation and either item references or an uncommitted draft based on the utterance. The stored note value is resolved by the signed-in app. It never needs to enter voice model input, speech synthesis or Bridge history. The usual speech providers still process what the user says.

While a review is open, both clients check account access and generation on load, on activity and periodically (2.5 seconds between checks). A stale or inaccessible review closes access to its contents. Each write also checks the current generation and applicable item revision on the server. A change on another replica can take a polling interval plus network time to disappear from an already visible screen. Audio already sent cannot be withdrawn.

The ignored Core voice fixture measures matched local turns with a mock model and PostgreSQL. Bridge tests cover final-only dispatch, interruption and the legacy preview path. These measurements omit recognition, real inference and playback. Measure first audible speech on both devices before wider rollout.

## General text

On desktop open **Connections → Vox Agent**. On Android open **Ask Vox**. Try “Remember that Atlas means onboarding redesign”. Review the suggestion, edit it if needed and save. Ask “What is Atlas?” on the other device. Open **Shared with Vox** to inspect the exact versions supplied. An old reference reports a changed or deleted item. Old answers do not change when a memory is edited or forgotten.

**Skip memory for this question** is single-use on desktop. Android applies **Skip memory for this conversation** until switched back or the session ends. Switching with an active conversation requires confirmation before clearing its messages and suggestions. Neither control disables ordinary model processing. Clearing chat leaves saved memories intact.

The authenticated `POST /v1/connector-accounts/agent/chat` accepts `memory_version: 1` and `memory_mode: "use"` or `"skip"`. Both fields must opt in to use. Missing or unsupported versions, skip, a selected connector source and meeting-only requests exclude all memory tools and projection. Chat history is never imported into memory.

1. Core derives the grant from the account, active binding, storage permissions, enabled policy and generation. Connections shows the Orchestrator path and three registered projections only while eligible. The additional `chat_access` discriminator describes scoped text projections separately from connector account dispatch.
2. The first model request receives no saved data. It can request `recall_memory` for a specific subject or `propose_memory` for a review. A general answer can use `memory_context`. Other tool paths never receive the projection. The final personalized answer uses a second, tool-free model request with at most five items and 1,400 serialized bytes of facts. Core checks permissions, generation and expiry before sending and again before releasing the answer. This second request adds latency. Information already transmitted cannot be withdrawn.
3. Separate `memory_references` contain only IDs and revisions, never meeting identifiers. They report which items Core shared, without attributing a particular phrase to the model. `memory_proposal` carries the observed generation, action and bounded choices. It cannot commit a write. The owner confirms each change through the ordinary revision-checked API. A failed read is distinct from an empty result. `memory_status` can report `review` or `unavailable`.

Before broad rollout, evaluate provider-specific behavior, relevance, latency and retention using the [pilot plan](plans/2027-01-02-personal-memory.md).

## Requests

Use the signed-in user's bearer token and the base path `/v1/connector-accounts/memory`. Core derives the account from authentication. Responses use `Cache-Control: no-store`. Do not log request bodies or persist lists in client caches.

| Method and path | Purpose |
| --- | --- |
| GET /access | Returns `enabled`, `generation` and `agent_access`. Defaults are false, 0 and false. Optional `chat_available` indicates server support. `agent_access` reports effective eligibility for compatible text chat. |
| GET /items | Returns `generation`, `total`, `items` and `next_cursor`. Use `limit` from 1 to 100, default 50. To continue send `after` and the same `generation`. Restart on conflict. |
| GET /items/{id} | Returns one item with ID, revision, content, expiry, confirmation time and origin (`manual`, `chat` or `voice`). |
| POST /access | Set `change` to `{"enabled":true}` or `{"enabled":false}`. |
| POST /items | Set `change.item` to a new draft. |
| POST /items/{id} | Set `change.expected_revision` and the complete replacement `change.item`. |
| POST /items/{id}/forget | Provide `change.expected_revision` for the selected item. |
| POST /feedback | Send the token, a rating (`helpful`, `wrong` or `missed`) and nonnegative `session_ms`. Returns `{"accepted":true}` when accepted. |
| POST /reset | After explicit confirmation send `change.confirm=true` and `change.expected_count` equal to the latest list total. Keeps the account preference. |

Each owner mutation uses an operation UUID and the last observed generation. When `GET /access` advertises `supports_origin`, owner-confirmed suggestions may include `change.origin` set to `chat` or `voice`. This client-supplied label describes the latest confirmation and grants no authority. Earlier entries and ordinary edits default to `manual`. Feedback uses its own receipt token. For example, to create a preference on a new account, POST to `/items` with this body.

```json
{
  "operation_id": "b33d16c7-0b99-497c-bf9d-1a44353866c9",
  "expected_generation": 0,
  "change": {
    "item": {
      "content": {
        "kind": "preference",
        "key": "answer_length",
        "value": "concise",
        "apply_automatically": true
      }
    }
  }
}
```

A preference key has one saved value. Supported keys are `answer_length` (concise, balanced, detailed), `include_example` (yes, no) and `language` (a language name up to 48 characters). Automatic use defaults to false. It has no effect in Phase 1.

A personal note draft can look like this.

```json
{
  "content": {
    "kind": "note",
    "subject": "Atlas",
    "value": "Internal name for the onboarding redesign",
    "aliases": ["Project Atlas"]
  },
  "expires_at": null
}
```

Subjects allow 96 characters, values 320 and up to five aliases 80 each. Exact duplicate subject and value pairs ignore case and whitespace. A future RFC 3339 `expires_at` marks the end of eligibility for future recall. Expiry does not erase an item. It remains visible to its owner and counts toward the 500-item limit. Explicitly forget it to remove it. Basic validation rejects some recognizable credential phrases. Do not use memory for secrets.

## Receipts and failure recovery

A committed change returns `operation_id`, the resulting `generation` and `replayed`. An individual item change also returns `id` and `revision`. A generation changes once per committed request, including a settings change or an empty reset. The binding lock serializes concurrent writes. Item changes, control revision and receipt commit in one transaction.

After an ambiguous timeout, retry the identical request with the same operation ID. A replay confirms the original operation and can refer to an item since removed. Refresh before displaying current state. Use a new operation ID for a new intention.

- A 409 with `operation_reused` means the ID already belongs to different input.
- A 409 with `duplicate_memory` means the owner should select the existing item to edit. Do not silently overwrite it.
- A 409 with `memory_limit` means an item must be removed before another can be added.
- A 409 with `stale_memory` or `conflict` requires a fresh list and review. Never replace a failed edit with an add.
- A 401, 403, 404 or server failure does not imply an empty library. Recheck authentication, access and availability.

## Storage and verification

The connector cipher seals the draft and confirmation time with account and item context before writing them to the scoped database. Core can decrypt owner requests. The database retains identifiers, timestamps, revisions, control settings and keyed receipt fingerprints. Forget and reset clear the sealed payload in the same transaction as the deletion marker. This does not purge prior database backups, existing answers or unrelated source records.

For isolated tests, set `VOX_TEST_ADMIN_URL` and `VOX_TEST_RUNTIME_URL` to a disposable migrated PostgreSQL instance. Use the normal restricted runtime role. Tests create temporary accounts with mocked authentication and do not require an inference provider.

```sh
cargo test --locked --lib --bin connector-api
cargo test --locked --lib --bin connector-api memory -- --include-ignored
cargo test --locked --test storage_e2e -- --ignored
```
