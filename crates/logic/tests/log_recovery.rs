// Fork addition (tlthiem/celld). Apache-2.0 license.

//! The node-log recovery verdict: when recovery may seal a dead session's
//! log, and when it may declare a bounded loss. The library target sets
//! `test = false`, so these run as an integration test (see docs/fork.md).

use celld_logic::log_tier::{
    recovery_verdict, recovery_verdict_early, MemberEvidence, RecoveryVerdict,
};
use MemberEvidence::{Absent, Unknown, Witness};

#[test]
fn one_complete_witness_seals() {
    assert_eq!(recovery_verdict(true, &[Witness]), RecoveryVerdict::Seal);
    assert_eq!(
        recovery_verdict(true, &[Witness, Unknown]),
        RecoveryVerdict::Seal
    );
    assert_eq!(
        recovery_verdict(true, &[Absent, Witness]),
        RecoveryVerdict::Seal
    );
}

#[test]
fn a_log_without_fleet_acks_seals() {
    assert_eq!(
        recovery_verdict(false, &[Unknown, Unknown]),
        RecoveryVerdict::Seal
    );
    assert_eq!(recovery_verdict(true, &[]), RecoveryVerdict::Seal);
}

// 0.6.3-fc.7 counted a member that did not answer and whose lease had expired
// more than 3 x TTL ago as gone. After an outage longer than that, the first
// node to start declared a loss over followers that had not started yet, and
// the acknowledged writes on their disks were never read.
#[test]
fn a_silent_member_keeps_recovery_waiting() {
    assert_eq!(recovery_verdict(true, &[Unknown]), RecoveryVerdict::Wait);
    assert_eq!(
        recovery_verdict(true, &[Unknown, Unknown]),
        RecoveryVerdict::Wait
    );
    assert_eq!(
        recovery_verdict(true, &[Absent, Unknown]),
        RecoveryVerdict::Wait
    );
}

#[test]
fn a_loss_needs_an_answer_from_every_member() {
    assert_eq!(
        recovery_verdict(true, &[Absent]),
        RecoveryVerdict::DeclareLoss
    );
    assert_eq!(
        recovery_verdict(true, &[Absent, Absent]),
        RecoveryVerdict::DeclareLoss
    );
}

// A real three-site fleet lost a site: each dead log had a silent member on
// the lost site and a complete witness on a surviving one, and recovery
// waited the whole peer request timeout for the silent member before it
// sealed.
#[test]
fn a_witness_decides_before_the_silent_members_answer() {
    assert_eq!(
        recovery_verdict_early(true, &[Witness], 1),
        Some(RecoveryVerdict::Seal)
    );
    assert_eq!(
        recovery_verdict_early(true, &[Absent, Witness], 3),
        Some(RecoveryVerdict::Seal)
    );
    assert_eq!(
        recovery_verdict_early(false, &[Witness], 2),
        Some(RecoveryVerdict::Seal)
    );
}

#[test]
fn without_a_witness_every_member_must_answer() {
    assert_eq!(recovery_verdict_early(true, &[], 2), None);
    assert_eq!(recovery_verdict_early(true, &[Absent], 1), None);
    assert_eq!(recovery_verdict_early(true, &[Unknown], 1), None);
    assert_eq!(
        recovery_verdict_early(true, &[Absent, Absent], 0),
        Some(RecoveryVerdict::DeclareLoss)
    );
    assert_eq!(
        recovery_verdict_early(true, &[Absent, Unknown], 0),
        Some(RecoveryVerdict::Wait)
    );
}

// The same fleet: each node that owned no written cell ran an epoch without
// fleet acknowledgements, and recovery of its log waited 10 s for the silent
// member on the lost site although every verdict for that log is Seal. The
// other member answered at once without the fragment, as an idle epoch
// ships none.
#[test]
fn a_log_without_fleet_acks_seals_before_any_member_answers() {
    assert_eq!(
        recovery_verdict_early(false, &[], 2),
        Some(RecoveryVerdict::Seal)
    );
    assert_eq!(
        recovery_verdict_early(false, &[Absent], 1),
        Some(RecoveryVerdict::Seal)
    );
    assert_eq!(
        recovery_verdict_early(false, &[Unknown], 1),
        Some(RecoveryVerdict::Seal)
    );
    // Possible fleet acknowledgements keep the fc.8 rule.
    assert_eq!(recovery_verdict_early(true, &[Absent], 1), None);
}

/// Every ensemble of up to four members, every order of answers, and every
/// point at which the pass may stop: an early verdict is the verdict of
/// every completion of the outstanding answers.
#[test]
fn an_early_verdict_never_differs_from_the_full_one() {
    const FATES: [MemberEvidence; 3] = [Witness, Absent, Unknown];
    fn every(len: usize) -> Vec<Vec<MemberEvidence>> {
        (0..len).fold(vec![Vec::new()], |sets, _| {
            sets.iter()
                .flat_map(|set| {
                    FATES.iter().map(move |fate| {
                        let mut next = set.clone();
                        next.push(*fate);
                        next
                    })
                })
                .collect()
        })
    }
    for acks in [true, false] {
        for members in 0..=4 {
            for answered in 0..=members {
                for prefix in every(answered) {
                    let Some(early) = recovery_verdict_early(acks, &prefix, members - answered)
                    else {
                        continue;
                    };
                    for rest in every(members - answered) {
                        let full: Vec<_> = prefix.iter().chain(&rest).copied().collect();
                        assert_eq!(
                            early,
                            recovery_verdict(acks, &full),
                            "acks={acks} answered={prefix:?} rest={rest:?}"
                        );
                    }
                }
            }
        }
    }
}
