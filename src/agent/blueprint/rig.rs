//! Compact, data-only assemblies. Resolve references here so each persisted
//! step is independently renderable after navigating, deleting or restoring.
use super::Context;
use serde_json::Value;

pub(super) const GUIDE: &str = include_str!("rig.txt");

fn in_range(v: &Value, min: u64, max: u64) -> bool {
    v.as_u64().is_some_and(|x| (min..=max).contains(&x))
}

pub(super) fn parts(row: &Value) -> Option<usize> {
    let fields = row.as_array()?;
    if !matches!(fields.len(), 3 | 4) {
        return None;
    }
    let parts = row[2].as_array()?;
    if !(1..=8).contains(&parts.len()) || !in_range(&row[1], 0, parts.len() as u64) {
        return None;
    }
    if fields.len() == 4 {
        let a = row[3].as_array()?;
        if a.len() != 3
            || !in_range(&a[0], 0, 600)
            || !in_range(&a[1], 0, 320)
            || !in_range(&a[2], 120, 600)
            || a[0].as_u64()? + a[2].as_u64()? > 600
            || a[1].as_u64()?.abs_diff(160) * 4 + a[2].as_u64()? > 640
        {
            return None;
        }
    }
    for part in parts {
        let label = part[1].as_str()?;
        if part.as_array()?.len() != 4
            || label.trim() != label
            || !(1..=20).contains(&label.encode_utf16().count())
            || !matches!(
                part[0].as_str(),
                Some(
                    "duct"
                        | "rotor"
                        | "stack"
                        | "valve"
                        | "spray"
                        | "burner"
                        | "piston"
                        | "spring"
                        | "wave"
                        | "coil"
                )
            )
            || !in_range(&part[2], 28, 116)
            || !matches!(
                part[3].as_str(),
                Some("air" | "heat" | "fuel" | "liquid" | "vapor" | "current" | "none")
            )
        {
            return None;
        }
    }
    Some(parts.len())
}

// A single model response format for chat and voice. Never ask the model for
// generated IDs, repeated geometry, frame timing or speech offsets.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Assembly {
    label: String,
    note: String,
    parts: Vec<(String, String, u64, String, String)>,
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(text: &str, ctx: &Context) -> Option<T> {
    let mut data: Value = serde_json::from_str(text).ok()?;
    if data.get("assembly").is_none() {
        return serde_json::from_value(data).ok();
    }
    if !(ctx.rig_v1 && ctx.motion_v1 && ctx.scene_v1)
        || ctx.scheduled
        || data.as_object()?.len() != 1
    {
        return None;
    }
    let a: Assembly = serde_json::from_value(data["assembly"].take()).ok()?;
    if !(1..=7).contains(&a.parts.len()) || a.note.trim().is_empty() {
        return None;
    }
    let mut names = std::collections::HashSet::new();
    let mut spec = Vec::new();
    let mut flow = "none";
    for (kind, label, d, medium, note) in &a.parts {
        if !names.insert(label.to_lowercase()) || note.trim().is_empty() {
            return None;
        }
        // A passive duct continues the incoming stream when no new medium
        // is specified. The output of a burner is hot gas.
        let material = match (kind.as_str(), medium.as_str()) {
            ("duct", "none") => flow,
            ("burner", _) => "heat",
            _ => medium.as_str(),
        };
        flow = material;
        spec.push(serde_json::json!([kind, label, d, material]));
    }
    let rig = serde_json::json!(["rig", 0, spec]);
    parts(&rig)?;
    let mut steps = vec![];
    for (i, (label, note)) in std::iter::once((&a.label, &a.note))
        .chain(a.parts.iter().map(|(_, name, _, _, note)| (name, note)))
        .enumerate()
    {
        let scene = if i == 0 {
            serde_json::json!([rig])
        } else {
            serde_json::json!([["spot", i]])
        };
        let mut step = serde_json::json!({"label":label,"scene":scene,"note":note});
        if !ctx.tutor {
            step["kind"] = "add".into();
            step["id"] = uuid::Uuid::new_v4().to_string().into();
        }
        steps.push(step);
    }
    let response = if ctx.tutor {
        serde_json::json!({"steps":steps})
    } else {
        serde_json::json!({"operations":steps,"reply":a.note})
    };
    serde_json::from_value(response).ok()
}

pub(super) fn expand<'a>(context: &Context, scenes: impl Iterator<Item = &'a mut Value>) -> bool {
    let enabled = context.scene_v1 && context.motion_v1 && context.rig_v1;
    let mut base = context
        .steps
        .iter()
        .find(|s| Some(&s.id) == context.selected.as_ref())
        .and_then(|s| s.scene.clone());
    for scene in scenes {
        let Some(rows) = scene.as_array() else {
            return false;
        };
        // Keep old saved cutaways readable without generating presets.
        if enabled && rows.iter().any(|r| r[0] == "section") {
            return false;
        }
        if rows.iter().any(|r| r[0] == "spot") {
            if !enabled || rows.len() != 1 || !rows[0].as_array().is_some_and(|a| a.len() == 2) {
                return false;
            }
            let Some(mut copy) = base.clone() else {
                return false;
            };
            let Some(assemblies) = copy.as_array_mut() else {
                return false;
            };
            let mut rigs = assemblies.iter_mut().filter(|r| r[0] == "rig");
            let Some(rig) = rigs.next() else { return false };
            if rigs.next().is_some()
                || !parts(rig).is_some_and(|n| in_range(&rows[0][1], 0, n as u64))
            {
                return false;
            }
            rig[1] = rows[0][1].clone();
            *scene = copy;
        } else if rows.iter().any(|r| r[0] == "rig") {
            if !enabled || !super::scene::valid(scene) {
                return false;
            }
            base = Some(scene.clone());
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn context() -> Context {
        serde_json::from_value(json!({"token":uuid::Uuid::new_v4(),"scene_v1":true,"motion_v1":true,"rig_v1":true,"revision":0,"total":0,"steps":[],"links":[],"title":"Untitled","selected":null})).unwrap()
    }

    #[test]
    fn focus_requires_a_single_negotiated_valid_assembly() {
        let mut ctx = context();
        let rig = json!([[
            "rig",
            0,
            [
                ["spring", "Load", 64, "none"],
                ["piston", "Driver", 64, "air"]
            ]
        ]]);
        let mut steps = [rig.clone(), json!([["spot", 2]]), json!([["spot", 1]])];
        assert!(expand(&ctx, steps.iter_mut()));
        assert_eq!(steps[1][0][1], 2);
        assert_eq!(steps[2][0][2], rig[0][2]);
        assert_eq!(steps[0], rig);
        for bad in [
            json!([["spot", 3]]),
            json!([["spot", -1]]),
            json!([["rig", 0, [["spring", "x", 200, "none"]]]]),
            json!([["rig", 0, [["html", "x", 50, "none"]]]]),
            json!([["rig", 0, [["wave", "x", 40, "none"]], [50, 280, 500]]]),
        ] {
            assert!(!expand(&ctx, [rig.clone(), bad].iter_mut()));
        }
        assert!(!expand(&ctx, [json!([["spot", 1]])].iter_mut()));
        ctx.rig_v1 = false;
        assert!(!expand(&ctx, [rig].iter_mut()));
    }

    #[test]
    fn compact_assembly_works_in_chat_and_voice() {
        use super::super::{Edit, Lesson, Plan};
        let mut ctx = context();
        let mut request = json!({"assembly":{"label":"Pump","note":"Observe the transfer.","parts":[["piston","Driver",52,"liquid","The driver creates pressure."],["duct","Outlet",40,"none","The outlet carries water."]]}});
        let mut chat = decode::<Plan>(&request.to_string(), &ctx).unwrap();
        assert_eq!(chat.operations.len(), 3);
        assert!(expand(
            &ctx,
            chat.operations.iter_mut().filter_map(|op| match op {
                Edit::Add(s) => s.scene.as_mut(),
                _ => None,
            })
        ));
        assert!(matches!(&chat.operations[2],Edit::Add(s) if s.scene.as_ref().unwrap()[0][1]==2));
        ctx.tutor = true;
        let mut voice = decode::<Lesson>(&request.to_string(), &ctx).unwrap();
        assert!(expand(
            &ctx,
            voice.steps.iter_mut().filter_map(|s| s.scene.as_mut())
        ));
        let out = super::super::tutor_response(&ctx, voice).unwrap();
        assert_eq!(
            out["blueprint"]["operations"][2]["scene"][0][2][1][3],
            "liquid"
        );
        ctx.scheduled = true;
        assert!(decode::<Lesson>(&request.to_string(), &ctx).is_none());
        ctx.scheduled = false;
        request["assembly"]["parts"][0][1] = "Outlet".into();
        assert!(decode::<Lesson>(&request.to_string(), &ctx).is_none());
    }

    // Replay the exact, redacted output of a live planner through the same
    // normalization and tutor validation as an incoming request.
    #[test]
    fn replay_plan() {
        let mut ctx = context();
        ctx.tutor = true;
        let bytes = match std::env::var_os("VOX_RIG_PLAN") {
            Some(path) => std::fs::read(path).unwrap(),
            None => serde_json::to_vec(&json!({"assembly":{
                "label":"Pump", "note":"Watch the driver and the outlet.",
                "parts":[["piston","Driver",52,"liquid","The driver creates pressure."],
                         ["duct","Outlet",40,"liquid","The outlet carries water."]]
            }}))
            .unwrap(),
        };
        let mut plan: super::super::Lesson =
            decode(std::str::from_utf8(&bytes).unwrap(), &ctx).unwrap();
        assert!(expand(
            &ctx,
            plan.steps.iter_mut().filter_map(|s| s.scene.as_mut())
        ));
        let result = super::super::tutor_response(&ctx, plan).unwrap();
        let ops = result["blueprint"]["operations"].as_array().unwrap();
        assert!(!ops.is_empty());
        if let Some(path) = std::env::var_os("VOX_RIG_OUTPUT") {
            let writer = std::fs::File::create_new(path).unwrap();
            serde_json::to_writer(writer, ops).unwrap();
        }
    }
}
