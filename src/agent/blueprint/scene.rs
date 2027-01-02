//! Bounded declarative geometry. The client independently checks the same
//! grammar before constructing SVG. No shape is an expression or markup.
use serde_json::Value;
use std::collections::HashSet;

pub(super) const RULES: &str = include_str!("scene.txt");

pub(super) const MOTION: &str = r#"For physical processes show the working internals. Prefer a full cutaway when applicable. A cutaway fills the scene alone: [["section","cooling","all"]] for vapor compression (or replace all with compressor, condenser, valve, evaporator), [["section","engine","all"]] for port injection (or intake, compression, power, exhaust). For other systems trace material or energy through drawn parts with ["flow","air",[[x,y],[x2,y2],...]] (air, fuel, heat, liquid, vapor or current, 2–24 points inside 600×320). Follow the same device through the stages. Each note names what moves and why."#;

pub(super) fn supported(scene: &Value, motion: bool) -> bool {
    valid(scene)
        && (motion
            || !scene
                .as_array()
                .unwrap()
                .iter()
                .any(|row| matches!(row[0].as_str(), Some("section" | "flow" | "rig"))))
}

fn route(v: &Value) -> bool {
    v.as_array().is_some_and(|points| {
        (2..=24).contains(&points.len())
            && points.iter().all(|p| {
                p.as_array().is_some_and(|xy| {
                    xy.len() == 2 && range(&xy[0], 0., 600.) && range(&xy[1], 0., 320.)
                })
            })
            && points.iter().any(|p| {
                p[0].as_f64() != points[0][0].as_f64() || p[1].as_f64() != points[0][1].as_f64()
            })
    })
}

fn range(v: &Value, low: f64, high: f64) -> bool {
    v.as_f64().is_some_and(|n| (low..=high).contains(&n))
}
fn coord(v: &Value) -> bool {
    range(v, -1200., 1200.)
}
fn positive(v: &Value) -> bool {
    coord(v) && v.as_f64().is_some_and(|n| n > 0.)
}
fn text(v: &Value, len: usize) -> bool {
    v.as_str()
        .is_some_and(|s| !s.trim().is_empty() && s == s.trim() && s.encode_utf16().count() <= len)
}
pub(super) fn shape(row: &Value) -> bool {
    let Some(v) = row.as_array() else {
        return false;
    };
    match row[0].as_str() {
        Some("line" | "arrow") => v.len() == 5 && v[1..].iter().all(coord),
        Some("box") => v.len() == 5 && v[1..3].iter().all(coord) && v[3..].iter().all(positive),
        Some("polygon") => {
            v.len() == 2
                && row[1].as_array().is_some_and(|points| {
                    (3..=32).contains(&points.len())
                        && points.iter().all(|p| {
                            p.as_array()
                                .is_some_and(|xy| xy.len() == 2 && xy.iter().all(coord))
                        })
                })
        }
        Some("circle") => v.len() == 4 && v[1..3].iter().all(coord) && positive(&v[3]),
        Some("curve") => v.len() == 7 && v[1..].iter().all(coord),
        Some("dim") => v.len() == 6 && v[1..5].iter().all(coord) && text(&v[5], 64),
        Some("text") => v.len() == 4 && v[1..3].iter().all(coord) && text(&v[3], 64),
        _ => false,
    }
}
fn teeth(v: &Value) -> bool {
    v.as_u64().is_some_and(|n| (18..=96).contains(&n))
}
pub(super) fn valid(scene: &Value) -> bool {
    let Some(rows) = scene.as_array() else {
        return false;
    };
    if !(1..=32).contains(&rows.len()) || scene.to_string().encode_utf16().count() > 2400 {
        return false;
    }
    let mut names = HashSet::new();
    let mut count = 0;
    let mut parts = 0;
    for row in rows {
        let Some(v) = row.as_array() else {
            return false;
        };
        if shape(row) {
            count += 1;
            continue;
        }
        match row[0].as_str() {
            Some("rig") => {
                let Some(n) = super::rig::parts(row) else {
                    return false;
                };
                parts += n;
                if parts > 12 {
                    return false;
                }
                count += n;
            }
            Some("section") => {
                return rows.len() == 1
                    && v.len() == 3
                    && matches!(
                        (row[1].as_str(), row[2].as_str()),
                        (
                            Some("engine"),
                            Some("all" | "intake" | "compression" | "power" | "exhaust")
                        ) | (
                            Some("cooling"),
                            Some("all" | "compressor" | "condenser" | "valve" | "evaporator")
                        )
                    );
            }
            Some("flow")
                if v.len() == 3
                    && matches!(
                        row[1].as_str(),
                        Some("air" | "fuel" | "heat" | "liquid" | "vapor" | "current")
                    )
                    && route(&row[2]) =>
            {
                count += 1
            }
            Some("gear" | "mesh") => {
                if !text(&row[1], 24) {
                    return false;
                }
                let valid = if row[0] == "gear" {
                    v.len() == 7
                        && coord(&v[2])
                        && coord(&v[3])
                        && teeth(&v[4])
                        && range(&v[5], 1., 10.)
                        && range(&v[6], -10., 10.)
                } else {
                    v.len() == 5
                        && v[2].as_str().is_some_and(|s| names.contains(s))
                        && teeth(&v[3])
                        && coord(&v[4])
                };
                if !valid || !names.insert(row[1].as_str().unwrap()) || names.len() > 8 {
                    return false;
                }
                count += 1;
            }
            Some("spin" | "move") => {
                let n = if row[0] == "spin" { 4 } else { 3 };
                if v.len() != n + 1
                    || !coord(&v[1])
                    || !coord(&v[2])
                    || (n == 4 && !range(&v[3], -3600., 3600.))
                {
                    return false;
                }
                let Some(children) = v[n].as_array() else {
                    return false;
                };
                if !(1..=16).contains(&children.len()) || !children.iter().all(shape) {
                    return false;
                }
                count += children.len();
            }
            _ => return false,
        }
    }
    count <= 64
}

#[test]
fn bounded_motion_is_negotiated_and_sections_own_their_plane() {
    use serde_json::json;
    for scene in [
        json!([["section", "engine", "intake"]]),
        json!([["section", "cooling", "evaporator"]]),
        json!([["flow", "liquid", [[0, 20], [50, 60], [600, 320]]]]),
    ] {
        assert!(supported(&scene, true));
        assert!(!supported(&scene, false));
    }
    for scene in [
        json!([["section", "engine", "valve"]]),
        json!([["section", "cooling", "all"], ["circle", 2, 3, 4]]),
        json!([["flow", "air", [[50, 2], [50, 2]]]]),
        json!([["flow", "heat", [[0, 0], [700, 0]]]]),
        json!([["flow", "current", [[0, 0]]]]),
        json!([["flow", "svg", [[0, 0], [600, 0]]]]),
    ] {
        assert!(!valid(&scene));
    }
}
