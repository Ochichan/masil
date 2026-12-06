//! Pure retention policy for source-filtered automatic snapshots.

pub(super) const KEEP: usize = 20;
pub(super) const MAX_AUTO_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Candidate {
    pub name: String,
    pub created_at_ms: u64,
    pub bytes: u64,
    pub protected: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Decision {
    pub remove: Vec<String>,
    pub retained_bytes: u64,
    pub over_budget: bool,
}

pub(super) fn decide(candidates: &[Candidate]) -> Decision {
    let mut newest_first: Vec<&Candidate> = candidates.iter().collect();
    newest_first.sort_by(|left, right| {
        right
            .created_at_ms
            .cmp(&left.created_at_ms)
            .then_with(|| super::order(&right.name).cmp(&super::order(&left.name)))
            .then_with(|| right.name.cmp(&left.name))
    });

    let mut retained_count = newest_first.len();
    let mut retained_bytes = newest_first
        .iter()
        .map(|candidate| u128::from(candidate.bytes))
        .sum::<u128>();
    let max_bytes = u128::from(MAX_AUTO_BYTES);
    let mut remove = Vec::new();

    // The first item is the newest and is never eligible for removal. Walking
    // the rest in reverse makes every removal the oldest eligible one.
    for candidate in newest_first.iter().skip(1).rev() {
        if retained_count <= KEEP && retained_bytes <= max_bytes {
            break;
        }
        if candidate.protected {
            continue;
        }
        remove.push(candidate.name.clone());
        retained_count -= 1;
        retained_bytes -= u128::from(candidate.bytes);
    }

    Decision {
        remove,
        retained_bytes: retained_bytes.min(u128::from(u64::MAX)) as u64,
        over_budget: retained_count > KEEP || retained_bytes > max_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(index: u64, bytes: u64) -> Candidate {
        Candidate {
            name: format!("20260101-000000-{}-auto", index + 2),
            created_at_ms: index,
            bytes,
            protected: false,
        }
    }

    #[test]
    fn count_budget_removes_oldest_until_twenty_remain() {
        let candidates: Vec<_> = (0..23).map(|index| candidate(index, 1)).collect();

        let decision = decide(&candidates);

        assert_eq!(
            decision.remove,
            [
                "20260101-000000-2-auto",
                "20260101-000000-3-auto",
                "20260101-000000-4-auto",
            ]
        );
        assert_eq!(decision.retained_bytes, 20);
        assert!(!decision.over_budget);
    }

    #[test]
    fn byte_budget_removes_oldest_candidates_until_under_fifty_mibibytes() {
        let mib = 1024 * 1024;
        let candidates = [
            candidate(2, 30 * mib),
            candidate(0, mib),
            candidate(1, 25 * mib),
        ];

        let decision = decide(&candidates);

        assert_eq!(
            decision.remove,
            ["20260101-000000-2-auto", "20260101-000000-3-auto",]
        );
        assert_eq!(decision.retained_bytes, 30 * mib);
        assert!(!decision.over_budget);
    }

    #[test]
    fn newest_snapshot_is_retained_even_when_it_alone_is_oversized() {
        let candidates = [candidate(1, MAX_AUTO_BYTES + 1), candidate(0, 10)];

        let decision = decide(&candidates);

        assert_eq!(decision.remove, ["20260101-000000-2-auto"]);
        assert_eq!(decision.retained_bytes, MAX_AUTO_BYTES + 1);
        assert!(decision.over_budget);
    }

    #[test]
    fn protected_old_snapshot_displaces_newer_unprotected_snapshots() {
        let mut candidates: Vec<_> = (0..22).map(|index| candidate(index, 1)).collect();
        candidates[0].protected = true;

        let decision = decide(&candidates);

        assert_eq!(
            decision.remove,
            ["20260101-000000-3-auto", "20260101-000000-4-auto",]
        );
        assert!(!decision.remove.contains(&candidates[0].name));
        assert_eq!(decision.retained_bytes, 20);
        assert!(!decision.over_budget);
    }

    #[test]
    fn all_protected_candidates_can_leave_both_budgets_exceeded() {
        let mut candidates: Vec<_> = (0..21)
            .map(|index| candidate(index, 3 * 1024 * 1024))
            .collect();
        for candidate in &mut candidates {
            candidate.protected = true;
        }

        let decision = decide(&candidates);

        assert!(decision.remove.is_empty());
        assert_eq!(decision.retained_bytes, 63 * 1024 * 1024);
        assert!(decision.over_budget);
    }

    #[test]
    fn timestamps_precede_names_and_numeric_name_order_breaks_ties() {
        let timestamp_order = [
            Candidate {
                name: "20990101-000000-auto".into(),
                created_at_ms: 1,
                bytes: 1,
                protected: false,
            },
            Candidate {
                name: "20200101-000000-auto".into(),
                created_at_ms: 2,
                bytes: MAX_AUTO_BYTES,
                protected: false,
            },
        ];
        assert_eq!(decide(&timestamp_order).remove, ["20990101-000000-auto"]);

        let tied = [
            Candidate {
                name: "20260101-000000-9-auto".into(),
                created_at_ms: 3,
                bytes: 1,
                protected: false,
            },
            Candidate {
                name: "20260101-000000-10-auto".into(),
                created_at_ms: 3,
                bytes: MAX_AUTO_BYTES,
                protected: false,
            },
        ];
        assert_eq!(decide(&tied).remove, ["20260101-000000-9-auto"]);
    }

    #[test]
    fn empty_and_overflowing_inputs_have_exact_accounting() {
        assert_eq!(
            decide(&[]),
            Decision {
                remove: Vec::new(),
                retained_bytes: 0,
                over_budget: false,
            }
        );

        let candidates = [candidate(1, u64::MAX), candidate(0, u64::MAX)];
        let decision = decide(&candidates);
        assert_eq!(decision.remove, ["20260101-000000-2-auto"]);
        assert_eq!(decision.retained_bytes, u64::MAX);
        assert!(decision.over_budget);
    }
}
