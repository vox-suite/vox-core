# Teaching with Blueprint

The short model instruction lives in [rig.txt](../src/agent/blueprint/rig.txt). This guide is for maintainers. It does not go into the model context.

## Choose the teaching action

- For a new connected mechanism, name a familiar device and show how the input produces a visible result. A question about a concept is enough. Respect explicit text-only requests.
- Return one assembly. Put the parts in physical order. Give each a unique short name, a plausible outlet diameter in drawing units, a medium and a sentence that explains cause and effect. Use those exact names in the overview for automatic word cues. Use one stage per change the learner can see.
- A rotor is one rotating blade row. A stack has three rotating rows with fixed vanes. The renderer supplies the shaft. A burner includes the injector. A duct inherits the preceding medium when given "none". Springs, coils and waves can show motion without a gas or liquid.
- Choose a vector scene for independent paths, branches, graphs or geometry that a straight assembly cannot represent. Use an ordered flow path for moving material. Use the existing gear constraint for meshing drives. Never invent hidden connectors or claim that a schematic is a numerical simulation.
- When the learner asks about a part, answer briefly. For an explicit highlight use a scene containing a single spot with the 1-based part number. For a permanent change edit the selected step by ID and preserve other work. Keep learner ink intact. Do not silently replace an existing board.

## Contract and recovery

On clients advertising scene_v1, motion_v1 and rig_v1, Core accepts a single object containing assembly. The assembly has label, note and parts. Each part is a five-field array in the exact order in the prompt. The name is at most 20 UTF-16 units, diameter is an integer from 28 through 116 and the material is an enum. The planner normally uses 3–6 parts. The overview and at most seven focused stages fit in a single tutor response.

Core validates the plan and creates independently restorable steps before sending them. Desktop validates each scene again. Only the selected scene is included in a later prompt. No generated code executes. A malformed response can use the existing single correction attempt. The validators check structure, bounds and referential integrity. Physical accuracy still needs evaluation. Keep old scenes readable. Deploy Core before a desktop build that advertises the new capability.

Use the ignored replay_plan test with VOX_RIG_PLAN pointing at a redacted local JSON lesson and VOX_RIG_OUTPUT pointing at a new file to exercise the Core expansion without calling any providers. Desktop tests cover reverse seeks, incomplete timings, explicit focus, voice handoff, theme changes, ink alignment and restoration.

## Design references

- [Motion Canvas scheduling](https://github.com/motion-canvas/motion-canvas/blob/main/packages/core/src/flow/scheduling.ts) demonstrates named time events.
- [Manim Voiceover tracking](https://github.com/ManimCommunity/manim-voiceover/blob/main/src/manim_voiceover/tracker.py) connects narration bookmarks to the speech clock. Blueprint uses the existing Vox word intervals directly.
- [Penrose](https://github.com/penrose/penrose) separates a diagram description from its visual layout. Here the agent chooses the parts and the desktop determines their positions.
- [Generative Manim](https://github.com/marcelo-earth/generative-manim) illustrates natural language animation authoring. Blueprint keeps its response format limited to validated data.
