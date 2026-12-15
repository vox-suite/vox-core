use serde_json::{Value, json};
use std::{collections::HashMap, sync::LazyLock};
use vox_shared::meetings::{AnalysisRequest, AudioSource, TranscriptSegment};

pub(crate) const SCHEMA: &str = include_str!("meeting-debrief.schema.json");

static VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema = serde_json::from_str(SCHEMA).expect("bundled meeting debrief JSON");
    jsonschema::validator_for(&schema).expect("bundled meeting debrief schema")
});

pub(crate) fn is_grounded(input: &AnalysisRequest, debrief: &Value) -> bool {
    if !VALIDATOR.is_valid(debrief) {
        return false;
    }
    let segments: HashMap<_, _> = input
        .segments
        .iter()
        .map(|turn| (turn.id.as_str(), turn))
        .collect();
    let turn = |id: &Value| id.as_str().and_then(|id| segments.get(id).copied());
    let known = |ids: &Value| {
        ids.as_array()
            .is_some_and(|ids| ids.iter().all(|id| turn(id).is_some()))
    };
    let cited = |text: &Value| text.is_null() || known(&text["evidence_ids"]);
    let yours = |id: &Value| {
        turn(id).filter(|turn| turn.source == AudioSource::Mic && !is_echo(turn, &input.segments))
    };

    cited(&debrief["brief_summary"])
        && items(&debrief["participant_reactions"])
            .iter()
            .all(|reaction| {
                let Some(your_turn) = yours(&reaction["your_turn_id"]) else {
                    return false;
                };
                items(&reaction["response_turn_ids"]).iter().all(|id| {
                    turn(id).is_some_and(|response| {
                        response.source == AudioSource::System
                            && response.id != your_turn.id
                            && words(&response.text) != words(&your_turn.text)
                    })
                }) && cited(&reaction["observed_outcome"])
            })
        && items(&debrief["improvement_tips"]).iter().all(|tip| {
            yours(&tip["your_turn_id"]).is_some()
                && known(&tip["related_turn_ids"])
                && !items(&tip["related_turn_ids"]).contains(&tip["your_turn_id"])
        })
}

fn words(text: &str) -> Vec<String> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

pub(crate) fn is_echo(turn: &TranscriptSegment, segments: &[TranscriptSegment]) -> bool {
    let said = words(&turn.text);
    if said.is_empty() {
        return true;
    }
    segments.iter().any(|other| {
        if other.source != AudioSource::System || other.start_ms.abs_diff(turn.start_ms) > 4_000 {
            return false;
        }
        let playback = words(&other.text);
        said == playback
            || near_playback(&said, &playback)
            || (said.len() >= 4 && playback.windows(said.len()).any(|window| window == said))
            || (playback.len() >= 4
                && said
                    .windows(playback.len())
                    .any(|window| window == playback))
    })
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

// Keep exports, commitments, and old readers on the existing analysis contract.
pub(crate) fn overview(debrief: &Value, ownership: &Value) -> Vec<Value> {
    let mut overview = Vec::new();
    if !debrief["brief_summary"].is_null() {
        overview.push(debrief["brief_summary"].clone());
    }
    overview.extend(
        items(ownership)
            .iter()
            .filter(|item| {
                item["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("[What you own] "))
            })
            .take(2)
            .cloned(),
    );
    for tip in items(&debrief["improvement_tips"]) {
        let mut text = format!(
            "[Try next time] {} {}",
            tip["suggestion"].as_str().unwrap_or_default(),
            tip["why_it_may_help"].as_str().unwrap_or_default(),
        );
        if let Some(example) = tip["example_wording"].as_str() {
            text.push_str(&format!(" You could say “{example}”"));
        }
        let ids: Vec<_> = std::iter::once(tip["your_turn_id"].clone())
            .chain(items(&tip["related_turn_ids"]).iter().cloned())
            .collect();
        overview.push(json!({ "text": text, "evidence_ids": ids }));
    }
    for reaction in items(&debrief["participant_reactions"]) {
        let ids: Vec<_> = std::iter::once(reaction["your_turn_id"].clone())
            .chain(items(&reaction["response_turn_ids"]).iter().cloned())
            .collect();
        overview.push(json!({
            "text": format!("[How people responded] {}", reaction["participant_response"].as_str().unwrap_or_default()),
            "evidence_ids": ids,
        }));
    }
    overview.truncate(8);
    overview
}

// Small ASR differences ("I'll" / "I", trailing filler) should not turn
// another participant's sentence into a personal commitment. This affects
// attribution only. Never erase speech based on a fuzzy match.
fn near_playback(mic: &[String], system: &[String]) -> bool {
    if mic.len() < 6 || system.len() < 5 {
        return false;
    }
    // Bound comparison work even for malformed, very long turns.
    if mic.len() > 160 || system.len() > 160 {
        return false;
    }
    if mic.len() == system.len() + 1 {
        // A single dropped token anywhere in an otherwise identical utterance.
        let prefix = mic.iter().zip(system).take_while(|(a, b)| a == b).count();
        if mic[prefix + 1..] == system[prefix..] {
            return true;
        }
    }
    let mut previous = vec![0usize; system.len() + 1];
    let mut best = 0;
    for word in mic {
        for j in (0..system.len()).rev() {
            previous[j + 1] = if &system[j] == word {
                previous[j] + 1
            } else {
                0
            };
            best = best.max(previous[j + 1]);
        }
    }
    best >= 5 && best * 10 >= mic.len() * 7
}
#[test]
fn echo_tolerates_trailing_filler_and_contractions() {
    assert!(near_playback(
        &words("I'll talk to him once ek baar"),
        &words("okay I'll talk to him once and then decide")
    ));
    assert!(near_playback(
        &words("main team ko jab bhi call to I'll let you know"),
        &words("Main team ko jab bhi call to I let you know")
    ));
    assert!(!near_playback(
        &words("I'll ask the team to review the design"),
        &words("I'll ask the team to schedule the call")
    ));
}
