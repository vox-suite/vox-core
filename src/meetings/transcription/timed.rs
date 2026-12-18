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
    let mut turns: Vec<Segment> = vec![];
    let mut previous = None;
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
                || turns.last().is_some_and(|s| s.start_ms > start_ms)
            {
                return Err(Error::Provider);
            }
            let end_ms = end_ms.max(start_ms + 1);
            let speaker = word["speaker"].as_str();
            if let Some(language) = word["language_code"].as_str() {
                foreign |= !matches!(language.split('-').next(), Some("en" | "hi" | "und"));
            }
            if let Some(turn) = turns.last_mut().filter(|t| {
                speaker == previous
                    && start_ms <= t.end_ms + 550
                    && end_ms <= t.start_ms + 9000
                    && t.text.len() + token.len() < 4000
                    && !t.text.ends_with(['.', '?', '!', '।'])
            }) {
                turn.end_ms = turn.end_ms.max(end_ms);
                turn.text.push(' ');
                turn.text.push_str(token);
            } else {
                turns.push(Segment {
                    start_ms,
                    end_ms,
                    text: token.to_owned(),
                });
            }
            previous = speaker;
            count += 1;
        }
        if count == 0 {
            return Err(Error::Provider);
        }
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
}
