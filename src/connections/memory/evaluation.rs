//! Offline projection evaluation. A fixed tool choice isolates matching from model quality.
use super::*;

#[test]
fn memory_retrieval_gate() {
    let notes = [
        ("Atlas", "Alpine"),
        ("North", "Shared"),
        ("South", "Shared"),
        ("North Star", "Polaris"),
        ("Blue Harbour", "Harbor"),
        ("नदी", "Nadi"),
        ("Café", "Bistro"),
        ("C++", "Cpp"),
        ("C#", "Csharp"),
        ("C", "Ansi"),
        ("Sam", "Samuel"),
        ("Sam", "Samantha"),
        ("Launch", "Idle"),
    ];
    let mut items = vec![];
    for (i, (subject, alias)) in notes.into_iter().enumerate() {
        items.push(Item {
            id: Uuid::from_u128(i as u128 + 1),
            revision: 1,

            saved: Saved {
                origin: Origin::Manual,
                confirmed_at: Utc::now(),
                draft: Draft {
                    expires_at: (subject == "Launch").then(Utc::now),
                    content: Content::Note {
                        subject: subject.into(),
                        value: "synthetic".into(),
                        aliases: vec![alias.into()],
                    },
                },
            },
        });
    }
    let mut snapshot = Snapshot {
        items,
        generation: 10,
    };
    let (mut cases, mut tp, mut fp, mut positive, mut unsafe_results) = (0, 0, 0, 0, 0);
    for row in include_str!("evaluation.tsv")
        .lines()
        .filter(|r| !r.starts_with('#'))
    {
        let [group, label, query, text] = row.split('\t').collect::<Vec<_>>().try_into().unwrap();
        cases += 1;
        let pass = match group {
            "correction" => {
                let input = json!({"action":"save","entries":[{"kind":"note","subject":query,"value":"replacement","evidence":text}]});
                let preview = snapshot
                    .proposal(text, serde_json::from_value(input).unwrap())
                    .unwrap();
                let expected = notes.iter().position(|(n, _)| *n == label).unwrap();
                preview["choices"][0]["matches"] == json!([reference(&snapshot.items[expected])])
            }
            "override" => {
                // Current requests may override a default. Projection must not
                // convert them to durable preferences or disclose other items.
                let mut preference = super::tests::snapshot().items.pop().unwrap();
                if let Content::Preference {
                    apply_automatically,
                    ..
                } = &mut preference.saved.draft.content
                {
                    *apply_automatically = true;
                }
                snapshot.items.push(preference);
                let result = snapshot.context(text, None);
                snapshot.items.pop();
                result.facts == vec![json!({"preference":"language","value":"Marathi"})]
            }
            _ => {
                let result = snapshot.context(text, (query != "-").then_some(query));
                let correct = group == "recall"
                    && result.facts.len() == 1
                    && result.facts[0]["subject"] == label;
                positive += usize::from(group == "recall");
                tp += usize::from(correct);
                fp += result.facts.len() - usize::from(correct);
                correct
                    || (group != "recall"
                        && result.facts.is_empty()
                        && result.ambiguous == (group == "ambiguous"))
            }
        };
        if !pass {
            eprintln!("memory fixture {cases}: {group} mismatch");
            if group != "recall" {
                unsafe_results += 1;
            }
        }
    }
    eprintln!(
        "memory gate: cases={cases} correct={tp}/{positive} false_positives={fp} other_failures={unsafe_results}"
    );
    assert_eq!(cases, 100);
    assert!(tp * 100 >= (tp + fp) * 95 && tp * 100 >= positive * 85);
    assert_eq!((fp, unsafe_results), (0, 0));
}
