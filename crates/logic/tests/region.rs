// Fork addition (tlthiem/celld). Apache-2.0 license.

//! Region labels, the durability spread and region-scoped balancing.
//! The library target sets `test = false`, so these run as an integration
//! test (see docs/fork.md).

use celld_logic::region::{
    effective_spread, ensemble_satisfies, outside, same, select_followers, valid_label, Spread,
    SpreadSetting,
};
use celld_logic::{rebalance, CapacityPeer};

fn candidates(list: &[(&str, Option<&str>)]) -> Vec<(String, Option<String>)> {
    list.iter()
        .map(|(node, region)| (node.to_string(), region.map(str::to_string)))
        .collect()
}

#[test]
fn labels() {
    for good in ["fra", "eu-central-1", "a", "dc2"] {
        assert!(valid_label(good), "{good}");
    }
    for bad in [
        "",
        "FRA",
        "eu_central",
        "-fra",
        "fra-",
        "a b",
        "é",
        &"x".repeat(33),
    ] {
        assert!(!valid_label(bad), "{bad}");
    }
}

#[test]
fn unlabeled_nodes_are_one_region_but_never_an_outside_copy() {
    assert!(same(None, None));
    assert!(!same(Some("fra"), None));
    assert!(!outside(Some("fra"), None));
    assert!(!outside(None, Some("fra")));
    assert!(!outside(Some("fra"), Some("fra")));
    assert!(outside(Some("fra"), Some("hel")));
}

#[test]
fn auto_spread_needs_a_label_and_a_second_live_region() {
    let auto = SpreadSetting::Auto;
    assert_eq!(effective_spread(auto, None, [Some("hel")]), Spread::Any);
    assert_eq!(
        effective_spread(auto, Some("fra"), [Some("fra"), None]),
        Spread::Any
    );
    assert_eq!(
        effective_spread(auto, Some("fra"), [Some("fra"), Some("hel")]),
        Spread::Region
    );
    assert_eq!(
        effective_spread(SpreadSetting::Any, Some("fra"), [Some("hel")]),
        Spread::Any
    );
    assert_eq!(
        effective_spread(SpreadSetting::Region, Some("fra"), [Some("fra")]),
        Spread::Region
    );
    assert_eq!(SpreadSetting::parse("region"), Some(SpreadSetting::Region));
    assert_eq!(SpreadSetting::parse("Region"), None);
}

#[test]
fn region_spread_takes_one_outside_and_one_inside_follower() {
    let fleet = candidates(&[
        ("a2", Some("fra")),
        ("a3", Some("fra")),
        ("b1", Some("hel")),
        ("b2", Some("hel")),
    ]);
    assert_eq!(
        select_followers(Spread::Region, Some("fra"), &fleet, 2),
        vec!["b1".to_string(), "a2".to_string()]
    );
    // Without spread the two local followers win: the fast ensemble.
    assert_eq!(
        select_followers(Spread::Any, Some("fra"), &fleet, 2),
        vec!["a2".to_string(), "a3".to_string()]
    );
    // One seat: the outside follower, or no fleet proof is allowed.
    assert_eq!(
        select_followers(Spread::Region, Some("fra"), &fleet, 1),
        vec!["b1".to_string()]
    );
}

#[test]
fn region_spread_without_an_outside_follower_recruits_nobody() {
    let local = candidates(&[("a2", Some("fra")), ("u1", None)]);
    assert!(select_followers(Spread::Region, Some("fra"), &local, 2).is_empty());
    assert_eq!(
        select_followers(Spread::Any, Some("fra"), &local, 2).len(),
        2
    );
    // Only outside followers: both seats go outside.
    let remote = candidates(&[("b1", Some("hel")), ("c1", Some("ams"))]);
    assert_eq!(
        select_followers(Spread::Region, Some("fra"), &remote, 2),
        vec!["b1".to_string(), "c1".to_string()]
    );
}

#[test]
fn ensemble_check_matches_selection() {
    assert!(ensemble_satisfies(Spread::Any, Some("fra"), [Some("fra")]));
    assert!(!ensemble_satisfies(
        Spread::Region,
        Some("fra"),
        [Some("fra"), None]
    ));
    assert!(ensemble_satisfies(
        Spread::Region,
        Some("fra"),
        [Some("fra"), Some("hel")]
    ));
    assert!(!ensemble_satisfies(Spread::Region, Some("fra"), []));
}

fn peer(node: &str, region: Option<&str>, owned: usize) -> CapacityPeer {
    CapacityPeer {
        node: node.to_string(),
        addr: format!("{node}:1"),
        expires_ms: 100_000,
        peer_protocol: 5,
        sampled_ms: 10_000,
        owned_cells: Some(owned),
        placement_weight: Some(1),
        bucket_format: None,
        resident_cells: 0,
        host_websockets: 0,
        rss_bytes: 1,
        in_use_bytes: Some(1),
        pressured: false,
        memory_headroom: Some(true),
        restoring: 0,
        paced_handoff: true,
        rebalance_paused: false,
        draining: false,
        region: region.map(str::to_string),
    }
}

#[test]
fn balancing_never_crosses_a_region() {
    // fra holds 100 + 0, hel holds 0 + 0. Fleet-wide, a1 would feed three
    // peers; per region it feeds a2 only, and hel moves nothing.
    let peers = vec![
        peer("a1", Some("fra"), 100),
        peer("a2", Some("fra"), 0),
        peer("b1", Some("hel"), 0),
        peer("b2", Some("hel"), 0),
    ];
    assert_eq!(
        rebalance::surplus(&peers, "a1", 10_500, 5_000, 0, 32),
        Some(32)
    );
    assert_eq!(
        rebalance::receivers(&peers, "a1", 10_500, 5_000),
        vec!["a2".to_string()]
    );
    assert_eq!(rebalance::surplus(&peers, "b1", 10_500, 5_000, 0, 32), None);
    assert!(rebalance::receivers(&peers, "b1", 10_500, 5_000).is_empty());

    // The surplus is the region's own: 60/40 inside fra is 10 over target,
    // whatever hel holds.
    let peers = vec![
        peer("a1", Some("fra"), 60),
        peer("a2", Some("fra"), 40),
        peer("b1", Some("hel"), 0),
    ];
    assert_eq!(
        rebalance::surplus(&peers, "a1", 10_500, 5_000, 0, 32),
        Some(9)
    );
}

#[test]
fn a_fleet_without_labels_balances_as_before() {
    let peers = vec![
        peer("a1", None, 90),
        peer("a2", None, 0),
        peer("a3", None, 0),
    ];
    // Target 30 each, receivers fill to the 2% deadband: 29 + 29.
    assert_eq!(
        rebalance::surplus(&peers, "a1", 10_500, 5_000, 0, 100),
        Some(58)
    );
    assert_eq!(rebalance::receivers(&peers, "a1", 10_500, 5_000).len(), 2);
}

#[test]
fn a_pause_in_another_region_still_stops_every_move() {
    let mut paused = peer("b1", Some("hel"), 0);
    paused.rebalance_paused = true;
    let peers = vec![
        peer("a1", Some("fra"), 100),
        peer("a2", Some("fra"), 0),
        paused,
    ];
    assert_eq!(rebalance::surplus(&peers, "a1", 10_500, 5_000, 0, 32), None);
}
