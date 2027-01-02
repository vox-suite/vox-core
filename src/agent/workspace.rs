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
pub(super) fn schema(active: Option<&str>, drawing: bool) -> Value {
    let mut description = "Navigate the caller's app. agent is Home. Opens views only.".to_string();
    if drawing {
        description.push_str(" Blueprint is the user's preferred visual workspace for teaching, planning, diagrams, animation and worked examples. Supply a short subject to resume or start a sheet. Respect audio-only requests.");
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
            "mode":{"type":"string","enum":["auto","existing","library"],"description":"Default auto. Existing requires a saved sheet."},
            "fresh_request":{"type":"string","description":"Only to skip matching: quote the caller's explicit request for a separate new sheet."}
        },"required":["page"],"additionalProperties":false}}})
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    page: String,
    subject: Option<String>,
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
    Ok(json!({"reply":"","workspace":{"page":page,"subject":subject,"mode":mode}}))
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
}
