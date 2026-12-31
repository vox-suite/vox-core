//! Display labels only. Never edit spoken text, evidence IDs, task ownership or recaps.
use super::*;
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeakerRename {
    pub source: String,
    pub previous: String,
    pub name: String,
    pub revision: i64,
}

fn invalid() -> StorageError {
    StorageError::Invalid("Invalid meeting speaker change".into())
}

// Mirrors Desktop's agent_transcript, including its bounded projection.
fn transcript(snapshot: &Value) -> Result<String> {
    const OMITTED: &str = "\n[Remaining transcript omitted]\n";
    let mut text = String::new();
    for track in snapshot["tracks"].as_array().ok_or_else(invalid)? {
        let source = track["source"].as_str().ok_or_else(invalid)?;
        for turn in track["segments"].as_array().ok_or_else(invalid)? {
            let line = format!(
                "[{} {} ms] {}\n",
                turn["speaker"].as_str().unwrap_or(source),
                turn["start_ms"].as_u64().ok_or_else(invalid)?,
                turn["text"].as_str().ok_or_else(invalid)?
            );
            if text.len() + line.len() + OMITTED.len() > 800_000 {
                text.push_str(OMITTED);
                return Ok(text);
            }
            text.push_str(&line);
        }
    }
    Ok(text)
}

pub(super) fn rename(snapshot: &mut Value, current: &str, edit: &SpeakerRename) -> Result<String> {
    let name = edit.name.trim();
    if !matches!(edit.source.as_str(), "mic" | "system")
        || name.is_empty()
        || name.len() > 192
        || name.chars().count() > 96
        || name.contains(['[', ']'])
        || name.chars().any(char::is_control)
        || edit.previous.is_empty()
        || edit.previous.len() > 192
        || name == edit.previous
    {
        return Err(invalid());
    }
    if snapshot["revision"].as_i64() != Some(edit.revision)
        || snapshot["audio_available"] == true
        || snapshot["audio_cleanup_pending"] == true
        || snapshot["state"] == "recording"
    {
        return Err(StorageError::Conflict);
    }
    // Do not widen a legacy or independently redacted transcript grant.
    if transcript(snapshot)? != current {
        return Err(StorageError::Conflict);
    }
    let track = snapshot["tracks"]
        .as_array_mut()
        .ok_or_else(invalid)?
        .iter_mut()
        .find(|t| t["source"] == edit.source)
        .ok_or(StorageError::Conflict)?;
    let turns = track["segments"].as_array_mut().ok_or_else(invalid)?;
    let folded = name.to_lowercase();
    if turns
        .iter()
        .filter_map(|s| s["speaker"].as_str())
        .any(|s| s != edit.previous && s.trim().to_lowercase() == folded)
    {
        return Err(StorageError::Conflict);
    }
    let mut changed = false;
    for turn in turns {
        if turn["speaker"] == edit.previous {
            turn["id"].as_str().ok_or_else(invalid)?;
            turn["speaker"] = json!(name);
            turn["manual_speaker"] = json!(true);
            changed = true;
        }
    }
    if !changed {
        return Err(StorageError::Conflict);
    }
    snapshot["speaker_edits"] = json!(
        snapshot["speaker_edits"]
            .as_i64()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(invalid)?
    );
    snapshot["revision"] = json!(edit.revision.checked_add(1).ok_or_else(invalid)?);
    transcript(snapshot)
}

// A later Desktop publish can refresh a recap. Carry edits only to the same
// evidence IDs on the same source. Capture ordering remains Desktop-owned.
pub(super) fn restore(
    capture: &mut Capture,
    previous: Option<&Value>,
    listing: &mut Listing,
) -> Result<()> {
    capture
        .meeting
        .as_object_mut()
        .ok_or_else(invalid)?
        .remove("speaker_edits");
    let count = previous
        .and_then(|p| p["speaker_edits"].as_i64())
        .unwrap_or(0);
    let mut edits = HashMap::new();
    if let Some(p) = previous.filter(|_| count > 0) {
        for t in p["tracks"].as_array().into_iter().flatten() {
            for s in t["segments"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|s| s["manual_speaker"] == true)
            {
                if let (Some(source), Some(id), Some(name)) = (
                    t["source"].as_str(),
                    s["id"].as_str(),
                    s["speaker"].as_str(),
                ) {
                    edits.insert((source, id), name);
                }
            }
        }
    }
    let original = if edits.is_empty() {
        None
    } else {
        Some(transcript(&capture.meeting)?)
    };
    let mut applied = false;
    for t in capture.meeting["tracks"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        let Some(source) = t["source"].as_str().map(str::to_owned) else {
            continue;
        };
        for s in t["segments"].as_array_mut().into_iter().flatten() {
            let Some(obj) = s.as_object_mut() else {
                continue;
            };
            obj.remove("manual_speaker");
            if let Some(name) = obj
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| edits.get(&(source.as_str(), id)))
            {
                obj.insert("speaker".into(), json!(name));
                obj.insert("manual_speaker".into(), json!(true));
                applied = true;
            }
        }
    }
    if applied {
        if original.as_deref() != Some(capture.transcript.as_str()) {
            return Err(StorageError::Conflict);
        }
        capture.transcript = transcript(&capture.meeting)?;
    }
    if count > 0 {
        listing.revision = listing.revision.checked_add(count).ok_or_else(invalid)?;
        capture.meeting["revision"] = json!(listing.revision);
        capture.meeting["speaker_edits"] = json!(count);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Value {
        json!({"revision":3,"tracks":[
            {"source":"mic","segments":[
                {"id":"a","start_ms":0,"speaker":"Speaker 1","text":"Speaker 1"},
                {"id":"b","start_ms":2000,"speaker":"Sam","text":"Yes"},
                {"id":"c","start_ms":4000,"speaker":"Speaker 1","text":"Done"}]},
            {"source":"system","segments":[{"id":"d","start_ms":0,"speaker":"Speaker 1","text":"Remote"}]}]})
    }
    fn edit(name: &str) -> SpeakerRename {
        SpeakerRename {
            source: "mic".into(),
            previous: "Speaker 1".into(),
            name: name.into(),
            revision: 3,
        }
    }
    #[test]
    fn scoped_change_survives_retry_and_does_not_change_words() {
        let mut saved = fixture();
        let old = transcript(&saved).unwrap();
        let body = rename(&mut saved, &old, &edit("  Priya ")).unwrap();
        assert_eq!(
            body,
            "[Priya 0 ms] Speaker 1\n[Sam 2000 ms] Yes\n[Priya 4000 ms] Done\n[Speaker 1 0 ms] Remote\n"
        );
        assert!(rename(&mut saved, &body, &edit("Other")).is_err());
        let mut capture = Capture {
            meeting: fixture(),
            summary: String::new(),
            transcript: old,
        };
        let mut listing = Listing {
            id: Uuid::new_v4(),
            title: "Example".into(),
            state: "captured".into(),
            revision: 3,
            created_ms: 0,
            updated_ms: 0,
            has_transcript: true,
            duration_ms: None,
        };
        restore(&mut capture, Some(&saved), &mut listing).unwrap();
        assert_eq!(capture.meeting, saved);
        assert_eq!(capture.transcript, body);
        assert_eq!(listing.revision, 4);
    }
    #[test]
    fn refuses_conflicts_and_projection_changes() {
        for name in [" ", "Sam", "sAM", "A\nB", "[mic]", "Speaker 1"] {
            let mut s = fixture();
            let text = transcript(&s).unwrap();
            assert!(rename(&mut s, &text, &edit(name)).is_err());
        }
        assert!(rename(&mut fixture(), "redacted", &edit("Ana")).is_err());
    }
}
