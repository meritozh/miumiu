use super::*;

#[test]
fn only_explicit_owner_actions_can_assign_owner_tiers() {
    let stated = assign_tier(Provenance::OwnerEdit);
    let confirmed = assign_tier(Provenance::Confirm);
    let observed = assign_tier(Provenance::Distilled {
        includes_tool: false,
    });
    let tool = assign_tier(Provenance::Distilled {
        includes_tool: true,
    });
    assert_eq!(stated.owner(), Some(OwnerTier::Stated));
    assert_eq!(confirmed.owner(), Some(OwnerTier::Confirmed));
    assert_eq!(observed, Tier::Observed);
    assert_eq!(tool, Tier::Inferred);
    assert_eq!(assign_tier(Provenance::Remember), tool);
    for includes_tool in [true, false] {
        assert_eq!(
            assign_tier(Provenance::Merged { includes_tool }),
            Tier::Inferred
        );
    }
    assert!(tool.owner().is_none() && observed.owner().is_none());
    assert!(stated > confirmed && confirmed > observed && observed > tool);
}

#[test]
fn card_eligibility_respects_scope_and_excludes_knowledge() {
    let project = Scope::for_source(FactClass::Project, Some("p")).unwrap();
    let session = CardScope {
        project: Some("p".into()),
    };
    assert!(Scope::for_source(FactClass::Project, None).is_none());
    assert!(!session.includes(FactClass::Project, &Scope::Global));
    assert!(!session.includes(FactClass::Knowledge, &project));
    assert!(!CardScope::default().includes(FactClass::Personal, &project));
    assert!(session.includes(FactClass::Project, &project));
    assert!(session.includes(FactClass::Feedback, &Scope::Global));
}

#[test]
fn frozen_card_preserves_data_framing_whole_lines_and_input_identity() {
    let facts = [CardFact {
        id: Uuid::from_u128(1),
        class: FactClass::Personal,
        tier: OwnerTier::Stated,
        scope: Scope::Global,
        statement: "short".into(),
        since_ms: 42,
    }];
    let exact = "x".repeat(MAX_OWNER_CARD_BYTES - CARD_HEADER.len() - 2 - "短 句".len());
    let lines = vec![
        "\t短\n  句 ".into(),
        "界".repeat(900),
        exact.clone(),
        "overflow".into(),
    ];
    let card = OwnerCard::freeze(lines.clone(), &facts, 35);
    assert_eq!(card, OwnerCard::freeze(lines, &facts, 35));
    assert_eq!(card.text(), format!("{CARD_HEADER}\n短 句\n{exact}"));
    assert_eq!(card.text().len(), 1728);
    assert_eq!(card.facts(), &BTreeSet::from([facts[0].id]));
    assert_eq!(card.basis(), 35);
    assert!(OwnerCard::freeze(vec![" \t ".into()], &[], 3)
        .text()
        .is_empty());
}

#[test]
fn overflow_notice_counts_displaced_changes_and_fits_the_message_budget() {
    let mut lines = vec!["short\nchange".into(), "x".repeat(200)];
    lines.extend(vec!["界".repeat(100); 9]);
    let delta = delta_lines(lines);
    assert_eq!(
        delta,
        [CARD_HEADER, "short change", "10 more changes; use recall"]
    );
    assert!(delta.join("\n").len() <= MAX_MEMORY_DELTA_BYTES);
    assert_eq!(MAX_MEMORY_DELTA_BYTES, 280);
    assert_eq!(MAX_RECALL_BYTES, 704);
    assert_eq!(MAX_ZOOM_BYTES, 1728);
    assert_eq!(message_bytes(120), 0);
    assert!(delta_lines(vec![]).is_empty());
}
