// Fork addition (tlthiem/celld). Apache-2.0 license.

//! The node-log recovery verdict: when recovery may seal a dead session's
//! log, and when it may declare a bounded loss. The library target sets
//! `test = false`, so these run as an integration test (see docs/fork.md).

use celld_logic::log_tier::{recovery_verdict, MemberEvidence, RecoveryVerdict};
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
