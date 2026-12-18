# Live Connections canvas

The graph shows configured dependencies. Activity lights up a dependency when Core observes an operation on it. Desktop matches the event's ordered `from` and `to` node IDs to an existing edge. The event cannot create an edge.

## Delivery

In Supabase auth mode, Desktop prefers WebTransport and falls back to WebSocket at `/v1/canvas/activity`. Each storage event carries an ID, source, destination, operation, and count. Core keeps the authenticated user ID on the server and sends events only to that user's connection. Connector records and credentials stay out of the stream.

Spotify and PlayStation publish storage activity after Postgres commits a changed record. Identical writes and failed transactions skip the pulse. Core batches updates per route in 250 ms windows and limits how much it buffers. Desktop animates just the affected edge and keeps at most one pulse running per edge. On reconnect it refreshes the account snapshot. During a disconnect it polls for sync status. The stream is transient, and Postgres remains the source for the latest recorded write.

The activity bus lives in one Core process. Before running connector workers separately or adding Core replicas, move delivery onto a shared stream sourced from the committed change log. Both transports share the same events and account checks.

## Workspace refresh plan

Use one authenticated stream per signed-in account for the canvas, Timeline, Meetings, Tasks and Home. Publish after the transaction that saves a change, including model-generated recaps, task suggestions and estimates. A model response alone is insufficient. Avoid streaming raw model output, amounts or meeting contents. Clients treat these messages as invalidations and read the committed state through their normal scoped APIs.

| Surface | Trigger | Read |
| --- | --- | --- |
| Timeline | Timeline storage write or deletion, connector status or legacy timeline update | Invalidate cached days and rerun the active range or filtered query. Wait for the Timeline projection commit because source writes can arrive before projection. |
| Meetings | Meetings storage changes or meeting_changed | Refresh the list and reconcile the open meeting. |
| Tasks | Tasks storage changes | Refresh the active list, including suggested tasks. |
| Home | Finance and Timeline changes for spending, Meetings changes for recorded time | POST /v1/connector-accounts/home/widgets with timezone and spending and meetings booleans. Refresh selected totals hourly and at local midnight while visible. Skip reads with both widgets disabled. |

Use the same reconciliation rules on Android. Refresh after reconnect and on foreground entry because delivery has no replay. Coalesce bursts and repeat a read if a change arrives in flight. Keep widget preferences on each device. Before scaling to multiple processes, publish committed notifications from the shared change log and test replay and tenant isolation across replicas.

## Native client contract

Desktop and future Android clients can subscribe with HTTP/3 WebTransport at `https://api.callvox.in:4433/v1/canvas/activity`. Use a verified TLS connection and the `Authorization: Bearer <Supabase access token>` CONNECT header. Never send credentials in a URL. Core authenticates the token before accepting the session and derives the account from it. No subscription message is needed.

Core opens a single reliable unidirectional stream. Read UTF-8 JSON objects separated by LF. A blank line signals readiness, then serves as a heartbeat every 20 seconds. Ignore unknown event types. Desktop limits lines to 64 KiB and falls back to the authenticated WebSocket on the normal API port if the stream does not open within three seconds. WebSocket sends the same JSON in text frames with protocol pings.

For Tasks, match `type=canvas_activity`, `from=tasks`, `to=database` and `operation=storage.write` or `storage.delete`. Fetch the current list with an authorized GET to `/v1/connector-accounts/tasks`. Events carry no task titles or descriptions. If another event arrives while reading, schedule one additional read. Refresh on every connection, including the first. A connection lasts at most five minutes or until token expiry. Reconnect with a current token, discard the connection on sign-out and reconcile on foreground entry. There is no replay cursor. Desktop retains its periodic refresh for missed events and time-based expiry.

## Operator setup

The production overlay is opt-in. Place the API hostname's PEM certificate chain and private key in `$VOX_DEPLOY_ROOT/activity-tls/fullchain.pem` and `privkey.pem` (default root `$HOME/vox`). Restrict the key to the operator and container user 65532. Keep both files outside the release bundle. Allow inbound UDP 4433 to Core, create the marker file `$VOX_DEPLOY_ROOT/webtransport.enabled`, and run the normal release. The overlay mounts only this directory read-only. Restart Core after certificate rotation. Remove the marker and redeploy to disable the listener. The existing TCP reverse proxy continues serving HTTP and WebSocket.

For standalone Core set `VOX_ACTIVITY_UDP_BIND`, `VOX_ACTIVITY_CERT` and `VOX_ACTIVITY_KEY`. For a custom HTTPS connector host set `VOX_ACTIVITY_UDP_PORT` on Desktop at build time or runtime. Desktop uses 4433 on api.callvox.in and skips WebTransport on custom hosts unless configured. Port 0 forces WebSocket.

## Next routes

| Route | Event source |
| --- | --- |
| Agent → Orchestrator | The runtime accepts a tool request. |
| Orchestrator → connector or module | The orchestrator dispatches a concrete tool call. |
| Spotify → Timeline | The recipe worker successfully applies a playback event. |
| Timeline → Database | Timeline commits its projection. |
| Orchestrator or module → Files | The file service completes a scoped read or commits a write. |

The caller can propagate a shared trace ID when one action crosses several nodes, so the canvas can follow one request through the graph. Dependency configuration, transient activity, and durable execution records have different lifecycles. Animation may coalesce bursts while execution records retain their original detail.

## File-backed context and MCPFS

Give each user a scoped file workspace for context, preferences, and user-authored reflections. The file service owns authorization, persistence, and file-operation events. Start with explicit read, list, and write capabilities and per-user roots. File activity sends route and operation metadata only. File contents, paths, and reflections stay in the file service.

OpenAI MCPFS is a Linux FUSE or VM prototype that projects MCP resources, skills, and callable tools into a read-only filesystem. Use it to validate file-shaped discovery and invoking trusted tools from a managed runtime. The writable workspace still needs a file service. [OpenAI MCPFS](https://github.com/openai/mcpfs)

The Go MCPFS project also exposes MCP reads as files and calls write tools through its CLI. This is another way to test the interaction with Linux FUSE or macFUSE. [Airshelf MCPFS](https://github.com/airshelf/mcpfs)

For file-first workflows, let explicit recipes and tool calls drive execution. Add a model-driven node only where the workflow needs interpretation or judgment. The same activity messages work for both.
