//! Shared teaching preference for drawing-capable chat and spoken lessons.
//! The model chooses the example. The server can verify the drawing's
//! structure, not the scientific accuracy of an arbitrary mechanism.
use super::Context;
use serde_json::Value;

pub(super) const GUIDE: &str = "Teach new ideas through a familiar real object or event. Show the mechanism before the theory. Keep one example, check directions and explain each visible change in note. Honor explicit formats and practice. For plain text, omit math, assembly and scene, writing prose in note only. Answer interruptions verbally unless asked to edit.";
pub(super) const REPAIR: &str = "Start with a labeled working example. Show movement and explain its cause in note. Keep all requested concepts.";

// This is only the threshold for spending a second attempt. The teaching
// preference itself applies in every language, independently of these cues.
pub(super) fn asks_for_art(message: &str) -> bool {
    message.split(|c: char| !c.is_alphabetic()).any(|w| {
        matches!(
            w.to_ascii_lowercase().as_str(),
            "visualize" | "visualise" | "draw" | "animate" | "diagram"
        )
    })
}

pub(super) fn check_example(context: &Context, message: &str) -> bool {
    if !context.scene_v1 || context.scheduled || super::requested_count(message).is_some() {
        return false;
    }
    let text = message.to_lowercase();
    if [
        "text only",
        "plain text",
        "no visual",
        "no diagram",
        "no drawing",
        "no animation",
        "don’t draw",
        "don't draw",
        "without a diagram",
        "without visuals",
        "no example",
        "just the",
        "only the",
        "quiz me",
        "let me try",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        return false;
    }
    asks_for_art(&text)
        || text
            .split(|c: char| !c.is_alphabetic())
            .any(|w| matches!(w, "explain" | "teach"))
        || [
            "how does ",
            "how do ",
            "how is ",
            "why does ",
            "what is ",
            "what are ",
        ]
        .iter()
        .any(|s| text.starts_with(s))
}

pub(super) fn illustrates(scene: Option<&Value>, note: Option<&str>, motion: bool) -> bool {
    let Some(rows) = scene.and_then(Value::as_array) else {
        return false;
    };
    if note.is_none_or(|s| s.trim().is_empty()) {
        return false;
    }
    let mut label = false;
    let mut part = false;
    let mut change = false;
    for row in rows {
        match row[0].as_str() {
            Some("section" | "rig") => return motion,
            Some("flow") => change = true,
            Some("gear") => {
                label = true;
                part = true;
                change |= row[6].as_f64().is_some_and(|n| n != 0.0);
            }
            Some("mesh") => {}
            Some("text") => label = true,
            Some("arrow") if !motion => change = true,
            Some("spin" | "move") => {
                change |= if row[0] == "spin" {
                    row[3].as_f64().is_some_and(|n| n != 0.)
                } else {
                    [1, 2]
                        .iter()
                        .any(|&i| row[i].as_f64().is_some_and(|n| n != 0.))
                };
                if let Some(shapes) = row
                    .as_array()
                    .and_then(|r| r.last())
                    .and_then(Value::as_array)
                {
                    label |= shapes.iter().any(|s| s[0] == "text");
                    part |= shapes.iter().any(|s| s[0] != "text");
                }
            }
            Some("box" | "circle" | "line" | "curve" | "polygon") => part = true,
            _ => {}
        }
    }
    label && part && change
}
