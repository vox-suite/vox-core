# Vox module boundary

Every connector and product module must declare a Rust `ModuleSpec` before it is executable. Declare its owned resources, operations and their schemas, scoped storage grants, agent access, and any UI slots it contributes. Core dispatches through the registered implementation and checks the authenticated account and effective grants.

Vox has exactly one Database module, shown as **Database** on the Connections canvas. Core's `StorageHost` owns the Supabase database connections for that module. It supplies tenant- and resource-scoped storage handles to modules. Connectors, product modules, and renderers may not create their own database, SQL pool, or Supabase data client. Core-owned authentication and infrastructure clients do not grant data access to a module.

Meetings owns capture, its UI contribution, its records, and the agent read projections. Capture runs on the device. Temporary audio and recovery files may live on device. The Meetings transcription operation may stream audio through Core to its configured provider for recordings enabled for cloud transcription. Core does not persist raw capture tracks. Durable meeting records, summaries, and transcripts must live behind the Database module. The agent only calls declared Meetings read operations. The summary and transcript grants are separate and default off. A module may not grant access to its backing table or bucket as a substitute for a typed capability.

The recorder may persist temporary capture jobs locally until Core acknowledges the final record. The workspace reads saved meetings from the Database module.
