//! Board commands can only mutate named annotations on the active sheet row.
//! They never share an operation batch with edits to the underlying diagram.
use super::{Edit, scene};
use std::collections::HashSet;

pub(super) const RULES: &str = r#"The selected drawing has a transparent whiteboard. board lists your editable marks. user_ink lists the learner’s read-only strokes as [left,top,right,bottom], oldest first. Use those bounds to point at their work. Never change or clear their strokes. For annotations, writing or erasing return ONLY these operations, never redraw the scene. One shape per short unique part name. Reuse its name to replace it. Place text away from the subject. Use drawing coordinates, and join the edit with a short spoken explanation.
{"kind":"mark","part":"formula","shape":["text",300,28,"F = ma"]}
{"kind":"mark","part":"pointer","shape":["arrow",120,55,190,110]}
{"kind":"erase","part":"pointer"} removes just that mark. {"kind":"wipe"} clears only your own marks when explicitly requested. Shapes use static scene primitives. Never erase a whole step to clear ink."#;

fn valid_name(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
pub(super) fn valid_bounds(board: Option<&[String]>, bounds: &[[i16; 4]]) -> bool {
    bounds.is_empty()
        || (board.is_some_and(|parts| parts.len() + bounds.len() <= 32)
            && bounds.iter().all(|b| {
                b[0] <= b[2] && b[1] <= b[3] && b.iter().all(|n| (-10000..=10000).contains(n))
            }))
}
pub(super) fn valid_names(names: &[String]) -> bool {
    names.len() <= 32
        && names.iter().all(|s| valid_name(s))
        && names.iter().collect::<HashSet<_>>().len() == names.len()
}
pub(super) fn is_ink(op: &Edit) -> bool {
    matches!(op, Edit::Mark { .. } | Edit::Erase { .. } | Edit::Wipe)
}
pub(super) fn valid(parts: Option<&[String]>, ops: &[Edit]) -> bool {
    let Some(parts) = parts else { return false };
    if !valid_names(parts) || ops.is_empty() || ops.len() > 32 {
        return false;
    }
    let mut names: HashSet<&str> = parts.iter().map(String::as_str).collect();
    ops.iter().all(|op| match op {
        Edit::Mark { part, shape } if valid_name(part) && scene::shape(shape) => {
            names.insert(part);
            names.len() <= 32
        }
        Edit::Erase { part } => names.remove(part.as_str()),
        Edit::Wipe => ops.len() == 1,
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn learner_ink_is_bounded_and_requires_an_active_board() {
        let pen = [[10, 20, 55, 70]];
        assert!(valid_bounds(Some(&[]), &pen));
        assert!(!valid_bounds(None, &pen));
        assert!(!valid_bounds(Some(&[]), &[[55, 20, 10, 70]]));
        assert!(!valid_bounds(Some(&[]), &[[1, 2, 3, 4]; 33]));
    }

    #[test]
    fn only_target_existing_ink_and_never_replace_the_base() {
        let ops: Vec<Edit> = serde_json::from_value(json!([
            {"kind":"mark","part":"ring","shape":["circle",160,100,50]},
            {"kind":"mark","part":"speed","shape":["text",300,40,"1:3"]},
            {"kind":"erase","part":"ring"}
        ]))
        .unwrap();
        assert!(valid(Some(&[]), &ops));
        assert!(!valid(None, &ops));
        assert!(!valid(Some(&[]), &ops[2..]));
        assert!(valid(Some(&["ring".into()]), &ops[2..]));
        assert!(valid(Some(&[]), &[Edit::Wipe]));
        assert!(!valid(Some(&[]), &[Edit::Wipe, Edit::Undo]));
        assert!(!valid(
            Some(&[]),
            &[Edit::Mark {
                part: "a".into(),
                shape: json!(["spin", 2, 2, 180, []])
            }]
        ));
    }
}
