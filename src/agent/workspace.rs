//! A view request grants no access to records. This capability exists only on
//! an authenticated call that advertises the corresponding renderer.
use super::*;

pub(super) const NAME: &str = "show_workspace";
const PAGES: &[&str] = &[
    "agent",
    "timeline",
    "meetings",
    "tasks",
    "connections",
    "settings",
    "blueprint",
];
// Only direct requests opt into a lesson before any speech can stream.
// Ordinary questions and indirect intent stay with the general tool router.
pub(super) fn audio_only(text: &str) -> bool {
    let normalized = text
        .to_lowercase()
        .replace(['-', '‐', '‑'], " ")
        .replace('’', "'");
    let words = normalized
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let padded = format!(" {words} ");
    [
        "audio only",
        "voice only",
        "verbally",
        "without a visual",
        "without opening",
        "do not draw",
        "don't use blueprint",
        "do not use blueprint",
        "in words only",
        "no visuals",
        "no diagrams",
        "no drawing",
        "no blueprint",
        "without visuals",
        "without a blueprint",
        "without drawing",
        "don't draw",
        "don't open",
        "do not open",
        "just tell me",
        "just say it",
        "just talk",
        "no screen",
    ]
    .iter()
    .any(|phrase| padded.contains(&format!(" {phrase} ")))
}

pub(super) fn lesson_subject(text: &str) -> Option<String> {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut request = normalized.as_str();
    for prefix in [
        "hey vox",
        "vox",
        "please",
        "can you",
        "could you",
        "would you",
        "please",
    ] {
        if request
            .get(..prefix.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
            && request[prefix.len()..].starts_with([' ', ','])
        {
            request = request[prefix.len()..].trim_start_matches([' ', ',']);
        }
    }
    let prefix = [
        "teach me ",
        "tutor me ",
        "give me a lesson ",
        "help me learn ",
        "show me how to ",
        "i want to learn ",
        "let's learn ",
    ]
    .into_iter()
    .find(|p| {
        request
            .get(..p.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(p))
    })?;
    let subject = request[prefix.len()..]
        .split(['.', '?', '!', ';', ','])
        .next()?
        .trim();
    (!subject.is_empty()).then(|| subject.chars().take(60).collect())
}

// This is the routing completion, not an extra round of inference. Only
// metadata is accepted. Neither speech nor another tool can escape this turn.
pub(super) async fn plan_lesson(
    agent: &Agent,
    transcript: &str,
    subject: &str,
) -> Result<Value, AgentError> {
    let messages = [
        json!({"role":"system","content":"Name this lesson. JSON only: { \"subject\": short topic, \"aliases\": up to two equivalent titles }. Preserve qualifiers. Omit exercise details. Only if explicitly requested, include mode 'existing' or quote a separate-sheet request in fresh_request."}),
        json!({"role":"user","content":transcript}),
    ];
    let output = timeout(
        Duration::from_millis(2600),
        agent.complete(&messages, &[], 192, true),
    )
    .await;
    let mut command = json!({"page":"blueprint","subject":subject});
    match output {
        Ok(Ok(result)) => {
            if let [choice] = result.choices.as_slice()
                && choice.finish_reason == "stop"
                && choice.message.tool_calls.is_empty()
                && let Some(raw) = choice.message.content.as_deref()
                && let Ok(info) = serde_json::from_str::<Value>(model_json(raw))
            {
                if let Some(title) = info["subject"].as_str().map(str::trim)
                    && !title.is_empty()
                    && title.encode_utf16().count() <= 120
                    && !title.chars().any(char::is_control)
                {
                    command["subject"] = json!(title);
                }
                if info["mode"] == "existing" {
                    command["mode"] = json!("existing");
                }
                if info["fresh_request"].is_string() {
                    command["fresh_request"] = info["fresh_request"].clone();
                }
                if info["aliases"]
                    .as_array()
                    .is_some_and(|a| a.iter().all(Value::is_string))
                {
                    command["aliases"] = info["aliases"].clone();
                }
            }
        }
        Ok(Err(AgentError::Upstream)) | Err(_) => {}
        Ok(Err(error)) => return Err(error),
    }
    resolve(&command.to_string(), None, true, transcript)
}

pub(super) fn schema(active: Option<&str>, drawing: bool) -> Value {
    let mut description = "Navigate the caller's app. agent is Home. Opens views only.".to_string();
    if drawing {
        description.push_str(" Use Blueprint before speaking for lessons, worked examples and visual explanations. Supply the topic to resume or start. Respect voice-only requests.");
        if active.is_some() {
            description.push_str(" Already on a sheet. Omit subject to stay here.");
        }
    }
    let pages = PAGES
        .iter()
        .filter(|p| drawing || **p != "blueprint")
        .collect::<Vec<_>>();
    json!({"type":"function","function":{"name":NAME,"description":description,
        "parameters":{"type":"object","properties":{
            "page":{"type":"string","enum":pages},
            "subject":{"type":"string","description":"Copy the caller’s main topic or saved title verbatim, excluding exercises and format. Omit to continue here."},
            "aliases":{"type":"array","items":{"type":"string"},"maxItems":2,"description":"Optional equivalent Blueprint titles for the same topic. Keep qualifiers. No broader or related topics."},
            "mode":{"type":"string","enum":["auto","existing","library"],"description":"Default auto. Existing requires a saved sheet."},
            "fresh_request":{"type":"string","description":"Only to skip matching: quote the caller's explicit request for a separate new sheet."}
        },"required":["page"],"additionalProperties":false}}})
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    page: String,
    subject: Option<String>,
    aliases: Option<Vec<String>>,
    mode: Option<String>,
    fresh_request: Option<String>,
}

pub(super) fn resolve(
    raw: &str,
    active: Option<&str>,
    drawing: bool,
    transcript: &str,
) -> Result<Value, AgentError> {
    let Request {
        page,
        subject,
        aliases,
        mode,
        fresh_request,
    } = serde_json::from_str(raw).map_err(|_| AgentError::InvalidMessage)?;
    let mode = mode.as_deref().unwrap_or("auto");
    let subject = subject.as_deref().unwrap_or("").trim();
    if !PAGES.contains(&page.as_str())
        || !matches!(mode, "new" | "auto" | "existing" | "library")
        || subject.chars().count() > 120
        || subject.chars().any(char::is_control)
    {
        return Err(AgentError::InvalidMessage);
    }
    if page == "blueprint" && !drawing {
        return Err(AgentError::Denied);
    }
    if page != "blueprint" || mode == "library" {
        return Ok(json!({"reply":"Okay.","workspace":{"page":page,"mode":mode}}));
    }
    // A model's unsupported preference for a new sheet must never skip lookup.
    let mode = if mode == "existing" {
        "existing"
    } else if fresh_request.as_deref().is_some_and(|quote| {
        let q = quote.trim().to_lowercase();
        !q.is_empty()
            && q.chars().count() <= 120
            && q != subject.to_lowercase()
            && transcript.to_lowercase().contains(&q)
    }) {
        "new"
    } else {
        "auto"
    };
    if mode == "auto"
        && active.is_some_and(|t| subject.is_empty() || t.eq_ignore_ascii_case(subject))
    {
        return Ok(Value::Null);
    }
    let mut command = json!({"page":page,"subject":subject,"mode":mode});
    if mode != "new" && !subject.is_empty() {
        let mut forms = Vec::new();
        for term in aliases.iter().flatten().map(|s| s.trim()) {
            if !term.is_empty()
                && term.encode_utf16().count() <= 120
                && !term.chars().any(char::is_control)
                && !subject.eq_ignore_ascii_case(term)
                && !forms.iter().any(|t: &&str| t.eq_ignore_ascii_case(term))
            {
                forms.push(term);
                if forms.len() == 2 {
                    break;
                }
            }
        }
        if !forms.is_empty() {
            command["aliases"] = json!(forms);
        }
    }
    Ok(json!({"reply":"","workspace":command}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routes_are_bounded_and_do_not_authorize_mutation() {
        for page in PAGES {
            assert!(resolve(&json!({"page":page}).to_string(), None, true, "").is_ok())
        }
        for req in [
            json!({"page":"settings","enable":true}),
            json!({"page":"web"}),
            json!({"page":"blueprint","mode":"delete"}),
        ] {
            assert!(resolve(&req.to_string(), None, true, "").is_err())
        }
        let open = r#"{"page":"blueprint","subject":"Integrals"}"#;
        assert!(resolve(open, None, false, "").is_err());
        assert!(
            resolve(open, Some("Integrals"), true, "")
                .unwrap()
                .is_null()
        );
        assert_eq!(
            resolve(open, None, true, "").unwrap()["workspace"]["mode"],
            "auto"
        );
    }

    #[test]
    fn skipping_lookup_requires_evidence_from_this_turn() {
        let fresh = r#"{"page":"blueprint","subject":"Air","fresh_request":"a new sheet"}"#;
        let bare = r#"{"page":"blueprint","subject":"Air","mode":"new"}"#;
        for req in [fresh, bare] {
            assert_eq!(
                resolve(req, None, true, "Explain air").unwrap()["workspace"]["mode"],
                "auto"
            );
        }
        assert_eq!(
            resolve(fresh, None, true, "Explain air on a new sheet").unwrap()["workspace"]["mode"],
            "new"
        );
        assert!(resolve(r#"{"page":"blueprint","mode":"library"}"#, None, false, "").is_err());
    }

    #[test]
    fn synonyms_are_bounded_lookup_hints_only() {
        let mut request = json!({"page":"blueprint","subject":"Lunar eclipse",
            "aliases":["LUNAR ECLIPSE","", "a\nb", "a".repeat(121), " Earth's shadow on the moon ", "Moon in shadow","Other"]});
        let call = |r: &Value| resolve(&r.to_string(), None, true, "start a new sheet").unwrap();
        assert_eq!(
            call(&request)["workspace"]["aliases"],
            json!(["Earth's shadow on the moon", "Moon in shadow"])
        );
        request["fresh_request"] = json!("new sheet");
        assert!(call(&request)["workspace"].get("aliases").is_none());
        request["page"] = json!("tasks");
        assert!(call(&request)["workspace"].get("aliases").is_none());
    }

    #[test]
    fn direct_lesson_requests_are_distinct_from_mentions_and_audio_only() {
        for (phrase, topic) in [
            (
                "Teach me integration. Walk me through one definite integral, step by step.",
                "integration",
            ),
            (
                "Hey Vox, could you please teach me cell biology?",
                "cell biology",
            ),
            ("I want to learn 中文", "中文"),
        ] {
            assert!(!audio_only(phrase));
            assert_eq!(lesson_subject(phrase).as_deref(), Some(topic));
        }
        for phrase in [
            "Remind me to teach me math",
            "Don't teach me math",
            "Walk me through my tasks",
            "What is an integral?",
            "Can you teach meditation tomorrow?",
        ] {
            assert!(lesson_subject(phrase).is_none());
        }
        for phrase in [
            "Teach me calculus, audio-only.",
            "Teach me chess without visuals",
            "Please don't open a Blueprint.",
            "Teach me verbally",
        ] {
            assert!(audio_only(phrase));
        }
    }
}
