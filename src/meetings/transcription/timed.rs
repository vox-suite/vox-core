//! Resolve provider word times before attaching names. Provider speaker numbers
//! are local to a request, so they only separate turns and never identify users.
use super::{Error, Segment};
use serde_json::Value;

fn millis(v: &Value) -> Result<u64, Error> {
    let seconds = v
        .as_str()
        .and_then(|s| s.strip_suffix('s'))
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 0. && *n <= 301.)
        .ok_or(Error::Provider)?;
    Ok((seconds * 1000.).round() as u64)
}

pub(super) fn parse(response: &Value, length: u64) -> Result<(Vec<Segment>, bool), Error> {
    if response["status"] != "completed" {
        return Err(Error::Provider);
    }
    let mut words = Vec::new();
    let mut foreign = false;
    let mut seen = false;
    for part in response["steps"]
        .as_array()
        .ok_or(Error::Provider)?
        .iter()
        .flat_map(|s| s["content"].as_array().into_iter().flatten())
    {
        let Some(text) = part["text"].as_str() else {
            continue;
        };
        seen = true;
        if text.trim().is_empty() {
            continue;
        }
        let mut count = 0;
        for word in part["annotations"]
            .as_array()
            .ok_or(Error::Provider)?
            .iter()
            .filter(|w| w["type"] == "word_info")
        {
            let token = word["text"].as_str().ok_or(Error::Provider)?.trim();
            if token.is_empty() {
                continue;
            }
            let start_ms = millis(&word["start_offset"])?;
            let end_ms = millis(&word["end_offset"])?.min(length);
            if start_ms >= length
                || end_ms < start_ms
                || token.len() > 4000
                || words.len() >= 30_000
            {
                return Err(Error::Provider);
            }
            let end_ms = end_ms.max(start_ms + 1);
            let speaker = match &word["speaker"] {
                Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            if let Some(language) = word["language_code"].as_str() {
                foreign |= !matches!(language.split('-').next(), Some("en" | "hi" | "und"));
            }
            words.push((start_ms, end_ms, speaker, token));
            count += 1;
        }
        if count == 0 {
            return Err(Error::Provider);
        }
    }
    // The provider can emit simultaneous speakers in separate blocks. Restore
    // chronological order while preserving the original order at equal offsets.
    words.sort_by_key(|word| word.0);
    let mut turns: Vec<Segment> = vec![];
    let mut latest = std::collections::HashMap::new();
    let mut last_word: Option<(usize, u64, u64)> = None;
    for (start_ms, end_ms, speaker, token) in words {
        let previous = latest.get(&speaker).copied().filter(|&i: &usize| {
            let turn = &turns[i];
            // Use word order here. Extending an earlier speaker's turn
            // does not make it the last entry in the ordered output.
            let continues = last_word.is_some_and(|(index, start, end)| {
                index == i || (speaker.is_some() && (start < turn.end_ms || end > start_ms))
            });
            continues
                && start_ms <= turn.end_ms + 550
                && end_ms <= turn.start_ms + 9000
                && turn.text.len() + token.len() < 4000
                && !turn.text.ends_with(['.', '?', '!', '।'])
        });
        let index = if let Some(i) = previous {
            let turn = &mut turns[i];
            turn.end_ms = turn.end_ms.max(end_ms);
            turn.text.push(' ');
            turn.text.push_str(token);
            i
        } else {
            latest.insert(speaker, turns.len());
            turns.push(Segment {
                start_ms,
                end_ms,
                text: token.to_owned(),
            });
            turns.len() - 1
        };
        last_word = Some((index, start_ms, end_ms));
    }
    if !seen || turns.len() > 1500 {
        return Err(Error::Provider);
    }
    Ok((turns, foreign))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn changes_in_speaker_and_silence_split_turns() {
        let word = |s, t, a, b| json!({"type":"word_info","text":t,"speaker":s,"start_offset":a,"end_offset":b});
        let response = json!({"status":"completed","steps":[{"content":[{"text":"Yes please. Ok Later","annotations":[
            word("0","Yes","0s","0.2s"),word("0","please","0.210s","0.32s"),word("1","Ok","0.32s","0.4s"),word("1","Later","2s","2.4s")
        ]}]}]});
        let (turns, _) = parse(&response, 2400).unwrap();
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0].text, "Yes please");
        assert_eq!(turns[1].start_ms, 320);
        assert!(parse(&response, 1900).is_err());
        assert!(
            parse(
                &json!({"status":"completed","steps":[{"content":[{"text":"unanchored"}]}]}),
                1000
            )
            .is_err()
        );
    }

    #[test]
    fn overlapping_speaker_blocks_survive_in_time_order() {
        let w = |s, t, a, b| json!({"type":"word_info","text":t,"speaker":s,"start_offset":a,"end_offset":b});
        let reply = json!({"status":"completed","steps":[{"content":[{"text":"speech","annotations":[
            w(1,"Ship","0s","0.5s"),w(1,"Friday","0.55s","1s"),
            w(2,"Hold","0.2s","0.6s"),w(2,"on","0.62s","1.1s"),
            w(3,"Why","1.1s","1.2s"),w(2,"Testing","1.2s","1.5s")
        ]}]}]});
        let (turns, _) = parse(&reply, 1500).unwrap();
        let result: Vec<_> = turns
            .iter()
            .map(|s| (s.start_ms, s.end_ms, s.text.as_str()))
            .collect();
        assert_eq!(
            result,
            [
                (0, 1000, "Ship Friday"),
                (200, 1100, "Hold on"),
                (1100, 1200, "Why"),
                (1200, 1500, "Testing")
            ]
        );
    }

    #[test]
    fn a_completed_interruption_does_not_absorb_the_next_reply() {
        let w = |s, t, a, b| json!({"type":"word_info","text":t,"speaker":s,"start_offset":a,"end_offset":b});
        let reply = json!({"status":"completed","steps":[{"content":[{"text":"speech","annotations":[
            w("A","Ship","0s","0.4s"), w("B","When","0.1s","0.3s"),
            w("A","Friday","0.4s","0.6s"), w("B","Great","0.6s","1s")
        ]}]}]});
        let (turns, _) = parse(&reply, 1000).unwrap();
        assert_eq!(
            turns.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
            ["Ship Friday", "When", "Great"]
        );
    }
}
