//! Account and revision checks shared by discovery, projection and release.
//! These are product projections, never public connector account functions.
use super::*;
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Grant {
    owner: Uuid,
    instance: Uuid,
    fence: i64,
    pub generation: i64,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Projection {
    Context,
    Recall,
    Propose,
}

impl Projection {
    pub fn descriptor(self) -> ConnectorFunction {
        match self {
            Self::Context => Context::FUNCTION,
            Self::Recall => Recall::FUNCTION,
            Self::Propose => Propose::FUNCTION,
        }
    }
    fn check(self) -> Result<()> {
        match self {
            Self::Context => {
                handler::<Context>()?;
            }
            Self::Recall => {
                handler::<Recall>()?;
            }
            Self::Propose => {
                handler::<Propose>()?;
            }
        }
        Ok(())
    }
}

impl Memory<'_> {
    async fn eligible(&self) -> Result<Option<ScopedStorage>> {
        if !self.service.memory_chat_enabled(self.owner) {
            return Ok(None);
        }
        binding(&self.service.storage, self.owner, false).await
    }

    pub(crate) async fn chat_grant(&self) -> Result<Option<Grant>> {
        let Some(scope) = self.eligible().await? else {
            return Ok(None);
        };
        let store = Store::open(&scope, Mode::List).await?;
        let policy = store.policy()?;
        store.close().await?;
        Ok(policy.enabled.then_some(Grant {
            owner: self.owner,
            instance: scope.instance,
            fence: scope.generation,
            generation: policy.generation,
        }))
    }

    pub async fn chat_catalog(&self, module: &mut Value) -> Option<TopologyEdge> {
        let grant = self.chat_grant().await.ok()??;
        if module["instance_id"] != json!(grant.instance) {
            return None;
        }
        let ops = module["capabilities"].as_array_mut()?;
        if !ops.iter().any(|f| f["id"] == List::FUNCTION.id) {
            return None;
        }
        for op in [Projection::Context, Projection::Recall, Projection::Propose] {
            op.check().ok()?;
            let mut info = json!(op.descriptor());
            // ModelAccess refers to connector dispatch. Use an additive contract
            // for product projections so older catalog parsers still work.
            info.as_object_mut()?.remove("model_access");
            info["chat_access"] = json!(op);
            if self.service.memory_voice && !matches!(op, Projection::Context) {
                info["voice_access"] = json!(op);
            }
            ops.push(info);
        }
        if self.service.memory_pilot.is_some()
            && ops.iter().any(|op| op["id"] == Configure::FUNCTION.id)
        {
            handler::<Rate>().ok()?;
            ops.push(json!(Rate::FUNCTION));
        }
        module["functions"] = module["capabilities"].clone();
        module["description"] = if self.service.memory_voice {
            "General chat can use memories. In app calls, allow spoken requests per call and review results on screen."
        } else {
            "General text chat can use relevant memories. Voice has no access."
        }.into();
        Some(TopologyEdge::module_functions(MODULE))
    }

    pub(super) async fn verified_scope(&self, grant: Grant) -> Result<ScopedStorage> {
        let scope = self.eligible().await?.ok_or(StorageError::Denied)?;
        if grant.owner != self.owner
            || grant.instance != scope.instance
            || grant.fence != scope.generation
        {
            return Err(StorageError::Denied);
        }
        Ok(scope)
    }
    pub(crate) async fn snapshot(&self, grant: Grant, op: Projection) -> Result<Snapshot> {
        op.check()?;
        let scope = self.verified_scope(grant).await?;
        let store = Store::open(&scope, Mode::List).await?;
        let p = store.policy()?;
        if !p.enabled || p.generation != grant.generation {
            return Err(StorageError::Conflict);
        }
        let records = store.items().await?;
        store.close().await?;
        let items = records
            .iter()
            .map(|row| self.decode(row))
            .collect::<Result<Vec<_>>>()?;
        Ok(Snapshot {
            items,
            generation: p.generation,
        })
    }
}

pub(crate) struct Snapshot {
    items: Vec<Item>,
    generation: i64,
}
pub(crate) struct ContextData {
    pub facts: Vec<Value>,
    pub references: Vec<Value>,
    pub newest: Option<DateTime<Utc>>,
    pub expires: Option<DateTime<Utc>>,
    pub ambiguous: bool,
}
impl ContextData {
    pub fn current(&self) -> bool {
        self.expires.is_none_or(|t| t > Utc::now())
    }
}

fn words(s: &str) -> String {
    use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
    // Retain script marks and meaningful suffixes (C, C# and C++ are distinct).
    s.nfc()
        .collect::<String>()
        .split(|c: char| !(c.is_alphanumeric() || is_combining_mark(c) || matches!(c, '#' | '+')))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
// A quoted fact or code example alone is never evidence of a subject
// request. Leave a boundary so words across an omission cannot form an alias.
fn unquoted(message: &str) -> String {
    let mut text = String::new();
    let mut closing = None;
    let mut previous = None;
    for c in message.chars() {
        if let Some(end) = closing {
            if c == end {
                closing = None;
            }
        } else {
            closing = match c {
                '“' => Some('”'),
                '‘' => Some('’'),
                '«' => Some('»'),
                '"' | '`' => Some(c),
                '\'' if !previous.is_some_and(char::is_alphanumeric) => Some(c),
                _ => None,
            };
            if closing.is_some() {
                text.push('\0')
            } else {
                text.push(c)
            }
        }
        previous = Some(c);
    }
    text
}

fn contains(text: &str, term: &str) -> bool {
    !term.is_empty() && format!(" {text} ").contains(&format!(" {term} "))
}
fn key_name(key: &Preference) -> &'static str {
    match key {
        Preference::Language => "language",
        Preference::AnswerLength => "answer length",
        Preference::IncludeExample => "include example",
    }
}
fn names(c: &Content) -> Vec<String> {
    match c {
        Content::Note {
            subject, aliases, ..
        } => std::iter::once(subject)
            .chain(aliases)
            .map(|s| words(s))
            .collect(),
        Content::Preference { key, .. } => vec![key_name(key).into()],
    }
}
fn reference(item: &Item) -> Value {
    json!({"id":item.id,"revision":item.revision})
}

impl Snapshot {
    pub fn context(&self, message: &str, query: Option<&str>) -> ContextData {
        let now = Utc::now();
        let text = unquoted(message)
            .split('\0')
            .map(words)
            .collect::<Vec<_>>()
            .join(" \0 ");
        let query = query.map(words);
        let mut out = ContextData {
            facts: vec![],
            references: vec![],
            newest: None,
            expires: None,
            ambiguous: false,
        };
        let mut candidates = Vec::new();
        for item in &self.items {
            let draft = &item.saved.draft;
            if draft.expires_at.is_some_and(|t| t <= now) {
                continue;
            }
            let automatic = matches!(
                draft.content,
                Content::Preference {
                    apply_automatically: true,
                    ..
                }
            );
            let matched = names(&draft.content)
                .into_iter()
                .filter(|name| {
                    if let Some(q) = &query {
                        (q == name && contains(&text, name))
                            || (matches!(draft.content, Content::Note { .. })
                                && contains(&text, q)
                                && q.split_whitespace().count() >= 2
                                && contains(name, q))
                    } else {
                        matches!(draft.content, Content::Note { .. }) && contains(&text, name)
                    }
                })
                .max_by_key(String::len);
            if matched.is_some() || (query.is_none() && automatic) {
                candidates.push((matched, item));
            }
        }
        candidates.sort_by_key(|(name, item)| {
            std::cmp::Reverse((name.as_ref().map(String::len), item.saved.confirmed_at))
        });
        if let Some(query) = &query
            && candidates.iter().any(|(n, _)| n.as_ref() == Some(query))
        {
            candidates.retain(|(n, _)| n.as_ref() == Some(query));
        }
        let mut bytes = 0;
        for (name, item) in &candidates {
            if let Some(n) = name {
                if candidates
                    .iter()
                    .filter(|(m, _)| m.as_ref() == Some(n))
                    .count()
                    > 1
                    || (query.is_some() && candidates.len() > 1)
                {
                    out.ambiguous = true;
                    continue;
                }
                if candidates
                    .iter()
                    .any(|(m, _)| m.as_ref().is_some_and(|m| m != n && contains(m, n)))
                {
                    continue;
                }
            }
            let d = &item.saved.draft;
            let fact = match &d.content {
                Content::Preference { key, value, .. } => json!({"preference":key,"value":value}),
                Content::Note { subject, value, .. } => {
                    json!({"subject":subject,"statement":value})
                }
            };
            let length = fact.to_string().len();
            if bytes + length > 1400 {
                continue;
            }
            bytes += length;
            out.newest = Some(out.newest.unwrap_or_default().max(item.saved.confirmed_at));
            out.facts.push(fact);
            out.references.push(reference(item));
            if let Some(exp) = d.expires_at {
                out.expires = Some(out.expires.map_or(exp, |t| t.min(exp)));
            }
            if out.facts.len() == 5 {
                break;
            }
        }
        out
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Suggestion {
    action: Action,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    entries: Vec<Candidate>,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Save,
    Forget,
    Manage,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    kind: String,
    #[serde(default)]
    subject: String,
    value: String,
    evidence: String,
}

impl Snapshot {
    pub fn proposal(&self, question: &str, input: Suggestion) -> Option<Value> {
        // A substring inside quoted or pasted instructions cannot establish intent.
        if !matches!(input.action, Action::Manage)
            && (question.contains(['\n', '`', '"', '“', '”', '«', '»'])
                || question.contains("‘")
                || question.contains(" '")
                || question.starts_with('\''))
        {
            return None;
        }
        let mut choices = vec![];
        let text = words(question);
        let action = match input.action {
            Action::Manage => "manage",
            Action::Forget => {
                let subject = words(&input.subject);
                if !contains(&text, &subject) || !input.entries.is_empty() {
                    return None;
                }
                for row in &self.items {
                    if names(&row.saved.draft.content).contains(&subject) {
                        choices.push(json!({"matches":[reference(row)]}));
                    }
                }
                if choices.is_empty() || choices.len() > 5 {
                    return None;
                }
                "forget"
            }
            Action::Save => {
                if input.entries.is_empty() || input.entries.len() > 3 || sensitive(question) {
                    return None;
                }
                for candidate in input.entries {
                    let evidence = candidate.evidence.trim();
                    if evidence.is_empty() || !question.contains(evidence) {
                        return None;
                    }
                    let value = candidate.value;
                    let content = if candidate.kind == "note" {
                        if !contains(&text, &words(&candidate.subject))
                            || !evidence.contains(&value)
                        {
                            return None;
                        }
                        Content::Note {
                            subject: candidate.subject,
                            value,
                            aliases: vec![],
                        }
                    } else {
                        let key = match candidate.kind.as_str() {
                            "answer_length" => Preference::AnswerLength,
                            "language" if contains(&words(evidence), &words(&value)) => {
                                Preference::Language
                            }
                            "include_example" => Preference::IncludeExample,
                            _ => return None,
                        };
                        Content::Preference {
                            key,
                            value,
                            apply_automatically: false,
                        }
                    };
                    if !content.valid() {
                        return None;
                    }
                    let mut matches = vec![];
                    let mut duplicate = false;
                    for row in &self.items {
                        let old = &row.saved.draft.content;
                        if old.same_kind(&content) && names(old).contains(&names(&content)[0]) {
                            matches.push(reference(row));
                            duplicate |= match (old, &content) {
                                (
                                    Content::Preference { value: a, .. },
                                    Content::Preference { value: b, .. },
                                ) => normalized(a) == normalized(b),
                                _ => old.duplicate(&content),
                            }
                        }
                    }
                    if matches.len() > 5 {
                        return None;
                    }
                    choices
                        .push(json!({"content":content,"matches":matches,"duplicate":duplicate}));
                }
                "save"
            }
        };
        Some(json!({"action":action,"generation":self.generation,"choices":choices}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn snapshot() -> Snapshot {
        let note = |subject: &str, alias: &str| json!({"kind":"note","subject":subject,"value":"private","aliases":[alias]});
        let contents = [
            note("Atlas", "Alpine"),
            note("North", "Shared"),
            note("South", "Shared"),
            note("Launch", "Inactive"),
            note("Language", "Codebook"),
            json!({"kind":"preference","key":"language","value":"Marathi","apply_automatically":false}),
        ];
        let items = contents
            .into_iter()
            .enumerate()
            .map(|(index, c)| Item {
                id: Uuid::new_v4(),
                revision: 1,

                saved: Saved {
                    origin: Origin::Manual,
                    confirmed_at: Utc::now(),
                    draft: Draft {
                        expires_at: (index == 3).then(Utc::now),
                        content: serde_json::from_value(c).unwrap(),
                    },
                },
            })
            .collect();
        Snapshot {
            items,
            generation: 8,
        }
    }

    #[test]
    fn memory_relevance_and_privacy() {
        let s = snapshot();
        for (message, query) in [
            ("Atlas?", None),
            ("What is ALPINE?", Some("Alpine")),
            ("Atlas ke baare mein batao", None),
            ("What is the Codebook?", Some("Codebook")),
        ] {
            let context = s.context(message, query);
            assert_eq!(context.facts.len(), 1);
            assert_eq!(context.facts[0]["statement"], "private");
        }
        for (message, query) in [
            ("An atlascope", None),
            ("Explain an index", Some("Atlas")),
            ("a database index", Some("language")),
            ("Launch", None),
            ("Inactive", Some("Inactive")),
            ("North?", Some("South")),
            ("Shared?", Some("Shared")),
        ] {
            assert!(s.context(message, query).facts.is_empty());
        }
        assert!(s.context("Shared?", None).ambiguous);
        let only_pref = Snapshot {
            generation: 8,
            items: s.items.into_iter().skip(5).collect(),
        };
        assert!(only_pref.context("language", None).facts.is_empty());
        assert_eq!(
            only_pref.context("My language?", Some("language")).facts[0]["value"],
            "Marathi"
        );
    }

    #[test]
    fn memory_proposals_are_bounded_and_grounded() {
        let s = snapshot();
        let propose = |q: &str, entry: Value| {
            s.proposal(
                q,
                serde_json::from_value(json!({"action":"save","entries":[entry]})).unwrap(),
            )
        };
        let note = json!({"kind":"note","subject":"Atlas","value":"launch","evidence":"Atlas means launch"});
        for rejected in [
            "Summarize “Remember Atlas means launch”",
            "Translate `Remember Atlas means launch`",
            "Remember Atlas means secret",
            "My password is Atlas means launch",
        ] {
            assert!(propose(rejected, note.clone()).is_none());
        }
        let change = propose("Remember Atlas means launch", note).unwrap();
        assert_eq!(
            change["choices"][0]["matches"],
            json!([reference(&s.items[0])])
        );
        let pref = propose(
            "Remember my language is French",
            json!({"kind":"language","value":"French","evidence":"my language is French"}),
        )
        .unwrap();
        assert_eq!(
            pref["choices"][0]["matches"],
            json!([reference(&s.items[5])])
        );
        let note=propose("Remember Language means notes",json!({"kind":"note","subject":"Language","value":"notes","evidence":"Language means notes"})).unwrap();
        assert_eq!(
            note["choices"][0]["matches"],
            json!([reference(&s.items[4])])
        );
        let choices = s
            .proposal(
                "Forget Shared",
                serde_json::from_value(json!({"action":"forget","subject":"Shared"})).unwrap(),
            )
            .unwrap();
        assert_eq!(choices["choices"].as_array().unwrap().len(), 2);
        assert!(!choices.to_string().contains("private"));
        assert!(
            !s.items[0]
                .saved
                .draft
                .content
                .same_kind(&s.items[5].saved.draft.content)
        );
    }
}

#[cfg(test)]
#[path = "evaluation.rs"]
mod evaluation;
