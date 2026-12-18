use super::*;
use std::collections::HashMap;

pub(super) fn enable(schema: &mut Value) {
    schema["properties"]["speaker_hints"] = json!({
        "type":"array","items":{"type":"object","additionalProperties":false,
            "properties":{"question":{"type":"integer"},"answer":{"type":"integer"},"name":{"type":"string"}},
            "required":["question","answer","name"]}
    });
    schema["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("speaker_hints"));
}

fn direct(question: &str, name: &str) -> bool {
    let q = question.trim().trim_end_matches('?').trim();
    let lower = q.to_lowercase();
    let n = name.to_lowercase();
    if n.is_empty()
        || n.len() > 80
        || n.split_whitespace().count() > 4
        || !n.chars().all(|c| c.is_alphabetic() || " -'’".contains(c))
    {
        return false;
    }
    let q = lower
        .strip_prefix("hey ")
        .or_else(|| lower.strip_prefix("hi "))
        .unwrap_or(&lower);
    if let Some(rest) = q
        .strip_prefix(&n)
        .filter(|s| s.starts_with([',', ' ', ':']))
    {
        let rest = rest.trim_start_matches([',', ' ', ':']);
        return [
            "what ",
            "how ",
            "can you ",
            "could you ",
            "would you ",
            "do you ",
            "did you ",
            "are you ",
            "any ",
            "kya ",
            "aap ",
            "tum ",
            "your ",
        ]
        .iter()
        .any(|prefix| rest.starts_with(prefix));
    }
    question.trim_end().ends_with('?') && q.ends_with(&format!(", {n}"))
}

pub(super) fn validated(turns: &[&TranscriptSegment], hints: &Value) -> Vec<Value> {
    let mut unique = HashMap::new();
    for h in hints.as_array().into_iter().flatten().take(32) {
        let (Some(q), Some(a), Some(name)) = (
            h["question"].as_u64(),
            h["answer"].as_u64(),
            h["name"].as_str(),
        ) else {
            continue;
        };
        let (Some(question), Some(answer)) = (turns.get(q as usize), turns.get(a as usize)) else {
            continue;
        };
        let name = name.trim();
        if a != q + 1
            || answer.start_ms < question.end_ms.saturating_sub(300)
            || answer.start_ms > question.end_ms.saturating_add(5000)
            || !direct(&question.text, name)
            || answer.text.split_whitespace().count() < 2
            || answer.text.to_lowercase().contains(&name.to_lowercase())
            || answer.text.trim_end().ends_with('?')
        {
            continue;
        }
        unique
            .entry(a)
            .and_modify(|v| *v = None)
            .or_insert(Some(json!({
                "question_id":question.id,"answer_id":answer.id,"name":name
            })));
    }
    let mut labels: Vec<_> = unique.into_iter().collect();
    labels.sort_by_key(|p| p.0);
    labels.into_iter().filter_map(|(_, v)| v).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_direct_immediate_answers_receive_a_hint() {
        let mut q = TranscriptSegment {
            id: "q".into(),
            text: "Rahul, what do you think?".into(),
            start_ms: 0,
            end_ms: 2000,
            source: AudioSource::Mic,
        };
        let mut a = TranscriptSegment {
            id: "a".into(),
            text: "Ship the smaller version.".into(),
            start_ms: 2300,
            end_ms: 4500,
            source: AudioSource::Mic,
        };
        let h = json!([{"question":0,"answer":1,"name":"Rahul"}]);
        assert_eq!(
            validated(&[&q, &a], &h),
            [json!({"name":"Rahul","question_id":"q","answer_id":"a"})]
        );
        for text in [
            "Please ask Rahul what he thinks?",
            "Rahul and Alex, what do you think?",
            "Rahul can finish the slides.",
        ] {
            q.text = text.into();
            assert!(validated(&[&q, &a], &h).is_empty())
        }
        q.text = "What do you think, Rahul?".into();
        a.start_ms = 9000;
        assert!(validated(&[&q, &a], &h).is_empty());
        a.start_ms = 2100;
        a.text = "Rahul is away.".into();
        assert!(validated(&[&q, &a], &h).is_empty());
    }
}
