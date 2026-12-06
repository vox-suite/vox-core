# Live Connections canvas

The graph shows configured dependencies. Activity lights up a dependency when Core observes an operation on it. Desktop matches the event's ordered `from` and `to` node IDs to an existing edge. The event cannot create an edge.

## First release

In Supabase auth mode, Desktop opens one authenticated WebSocket to `/v1/canvas/activity`. Each event carries an ID, source, destination, operation, and count. Core keeps the authenticated user ID on the server and sends events only to that user's connection. Connector records and credentials stay out of the stream.

Spotify and PlayStation publish storage activity after Postgres commits a changed record. Identical writes and failed transactions skip the pulse. Core batches updates per route in 250 ms windows and limits how much it buffers. Desktop animates just the affected edge and keeps at most one pulse running per edge. On reconnect it refreshes the account snapshot. During a disconnect it polls for sync status. The stream is transient, and Postgres remains the source for the latest recorded write.

The activity bus lives in one Core process. Before running connector workers separately or adding Core replicas, move delivery onto a shared stream sourced from the committed change log. The payload and canvas routing can stay the same if WebTransport becomes useful.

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
