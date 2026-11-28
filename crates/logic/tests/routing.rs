// Apache-2.0 license. Added by the firecell fork of celld.

//! The redispatch policy for a failed peer attempt.

use celld_logic::routing::{Attempt, Dispatcher, Retry};

#[test]
fn an_ambiguous_attempt_is_never_sent_again() {
    let mut dispatcher = Dispatcher::default();
    assert_eq!(dispatcher.retry(Attempt::Ambiguous, 15_000), Retry::Stop);
    // Not even after other failures were retried.
    assert_eq!(
        dispatcher.retry(Attempt::NeverConnected, 15_000),
        Retry::Redispatch
    );
    assert_eq!(dispatcher.retry(Attempt::Ambiguous, 15_000), Retry::Stop);
}

#[test]
fn an_attempt_that_never_started_is_retried_until_the_deadline() {
    let mut dispatcher = Dispatcher::default();
    // A stale pooled connection costs nothing to replace: retry at once.
    assert_eq!(
        dispatcher.retry(Attempt::NeverConnected, 15_000),
        Retry::Redispatch
    );
    // An owner that is restarting answers only after a wait.
    for remaining in [14_990, 9_000, 1] {
        assert_eq!(
            dispatcher.retry(Attempt::NeverConnected, remaining),
            Retry::RedispatchAfterBackoff
        );
    }
    assert_eq!(dispatcher.retry(Attempt::NeverConnected, 0), Retry::Stop);
}

#[test]
fn a_rejected_generation_waits_for_the_owner_once() {
    let mut dispatcher = Dispatcher::default();
    assert_eq!(
        dispatcher.retry(Attempt::NotOwner, 15_000),
        Retry::WaitForOwner
    );
    // The same generation rejected again: the route did not move.
    assert_eq!(dispatcher.retry(Attempt::NotOwner, 15_000), Retry::Stop);
    // A fresh dispatcher is what a new ownership generation gets.
    let mut dispatcher = Dispatcher::default();
    assert_eq!(
        dispatcher.retry(Attempt::NotOwner, 15_000),
        Retry::WaitForOwner
    );
}

#[test]
fn a_stale_and_unreachable_route_still_terminates() {
    let mut dispatcher = Dispatcher::default();
    assert_eq!(
        dispatcher.retry(Attempt::NotOwner, 100),
        Retry::WaitForOwner
    );
    assert_eq!(
        dispatcher.retry(Attempt::NeverConnected, 50),
        Retry::Redispatch
    );
    assert_eq!(dispatcher.retry(Attempt::NeverConnected, 0), Retry::Stop);
}

// ---- calls that only read (0.6.3-fc.4) ----------------------------------

#[test]
fn a_read_whose_owner_died_in_flight_is_sent_again_until_the_deadline() {
    let mut dispatcher = Dispatcher::default();
    let lost = Attempt::Ambiguous.of_read();
    assert_eq!(lost, Attempt::Repeatable);
    assert_eq!(dispatcher.retry(lost, 15_000), Retry::Redispatch);
    // The owner's lease has not expired yet: wait and resolve again.
    for remaining in [14_000, 6_000, 1] {
        assert_eq!(
            dispatcher.retry(lost, remaining),
            Retry::RedispatchAfterBackoff
        );
    }
    assert_eq!(dispatcher.retry(lost, 0), Retry::Stop);
}

#[test]
fn a_read_changes_nothing_about_the_other_outcomes() {
    assert_eq!(Attempt::NotOwner.of_read(), Attempt::NotOwner);
    assert_eq!(Attempt::NeverConnected.of_read(), Attempt::NeverConnected);
    // A write keeps the old result whatever was retried before it.
    let mut dispatcher = Dispatcher::default();
    assert_eq!(
        dispatcher.retry(Attempt::Repeatable, 15_000),
        Retry::Redispatch
    );
    assert_eq!(dispatcher.retry(Attempt::Ambiguous, 15_000), Retry::Stop);
}

#[test]
fn a_read_and_an_unstarted_call_share_one_immediate_retry() {
    // One free retry for each ownership generation, whichever failure
    // spends it: a dead owner must not be asked twice without a wait.
    let mut dispatcher = Dispatcher::default();
    assert_eq!(
        dispatcher.retry(Attempt::NeverConnected, 15_000),
        Retry::Redispatch
    );
    assert_eq!(
        dispatcher.retry(Attempt::Repeatable, 15_000),
        Retry::RedispatchAfterBackoff
    );
}
