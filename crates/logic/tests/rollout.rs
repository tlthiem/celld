// Fork addition (tlthiem/celld). Apache-2.0 license.

//! Gradual deployments: the split, and what the decision core does with a
//! canary generation. The library target sets `test = false`, so these run
//! as an integration test (see docs/fork.md).

use celld_logic::rollout::{bucket, threshold_of_percent, Canary, Side, Split, BUCKETS};
use celld_logic::*;
use std::collections::{BTreeMap, BTreeSet};

fn split(salt: &str, percent: f64) -> Split {
    Split {
        salt: salt.to_string(),
        threshold: threshold_of_percent(percent).expect("a percentage"),
        stable_classes: BTreeSet::new(),
        canary_classes: BTreeSet::new(),
    }
}

// ---- the split ----------------------------------------------------------

#[test]
fn a_percentage_is_a_threshold_in_hundredths() {
    assert_eq!(threshold_of_percent(0.0), Some(0));
    assert_eq!(threshold_of_percent(10.0), Some(1_000));
    assert_eq!(threshold_of_percent(0.5), Some(50));
    assert_eq!(threshold_of_percent(33.333), Some(3_333));
    assert_eq!(threshold_of_percent(100.0), Some(BUCKETS));
    for bad in [-0.1, 100.01, f64::NAN, f64::INFINITY] {
        assert_eq!(threshold_of_percent(bad), None, "{bad}");
    }
}

#[test]
fn the_share_of_keys_matches_the_percentage() {
    // Keys that differ in one counter, as client addresses, user ids and
    // instance names do.
    let shapes: [&dyn Fn(u32) -> String; 4] = [
        &|n| format!("user-{n}"),
        &|n| format!("10.0.{}.{}", n / 256, n % 256),
        &|n| format!("Room:{:064x}", u64::from(n) * 0x9e37_79b9),
        &|n| n.to_string(),
    ];
    for (shape, key) in shapes.iter().enumerate() {
        for percent in [1.0, 10.0, 50.0, 90.0] {
            let split = split("version-a", percent);
            let total = 100_000;
            let canary = (0..total)
                .filter(|n| split.side_of_key(key(*n).as_bytes()) == Side::Canary)
                .count();
            let share = canary as f64 * 100.0 / f64::from(total);
            // Three standard deviations of a fair draw at 50% is 0.47
            // points for this sample.
            assert!(
                (share - percent).abs() < 0.5,
                "shape {shape}: {percent}% asked, {share:.2}% of keys got the canary"
            );
        }
    }
}

#[test]
fn raising_the_share_only_adds_keys_and_lowering_it_only_removes_them() {
    let keys: Vec<String> = (0..20_000).map(|n| format!("client-{n}")).collect();
    let on = |percent: f64| -> BTreeSet<&String> {
        let split = split("version-a", percent);
        keys.iter()
            .filter(|key| split.side_of_key(key.as_bytes()) == Side::Canary)
            .collect()
    };
    let (ten, fifty, hundred) = (on(10.0), on(50.0), on(100.0));
    assert!(on(0.0).is_empty());
    assert!(
        ten.is_subset(&fifty),
        "a key at 10% stays on the canary at 50%"
    );
    assert!(fifty.is_subset(&hundred));
    assert_eq!(hundred.len(), keys.len());
    // Back from 50% to 10%: exactly the keys that were added leave.
    assert_eq!(fifty.intersection(&on(10.0)).count(), ten.len());
}

#[test]
fn every_node_makes_the_same_choice() {
    // The choice has no input but the key and the split, so two evaluations
    // are two nodes.
    let left = split("version-a", 25.0);
    let right = split("version-a", 25.0);
    for n in 0..5_000 {
        let key = format!("Room:{n}");
        assert_eq!(left.side_of_cell(&key), right.side_of_cell(&key));
    }
}

#[test]
fn another_canary_picks_other_keys_first() {
    let keys: Vec<String> = (0..20_000).map(|n| format!("client-{n}")).collect();
    let first = split("version-a", 10.0);
    let second = split("version-b", 10.0);
    let both = keys
        .iter()
        .filter(|key| {
            first.side_of_key(key.as_bytes()) == Side::Canary
                && second.side_of_key(key.as_bytes()) == Side::Canary
        })
        .count();
    // Independent tenths overlap in a hundredth: 200 of 20,000.
    assert!((100..300).contains(&both), "{both} keys are in both tenths");
}

#[test]
fn buckets_cover_the_whole_range() {
    let mut seen = vec![false; BUCKETS as usize];
    for n in 0..200_000u32 {
        seen[bucket("salt", n.to_string().as_bytes()) as usize] = true;
    }
    assert!(seen.iter().all(|hit| *hit));
}

#[test]
fn a_class_only_one_version_has_never_splits() {
    let mut split = split("version-a", 50.0);
    split.stable_classes = [".cron", "__Queue", "Removed"].map(String::from).into();
    split.canary_classes = ["Added"].map(String::from).into();
    for n in 0..500 {
        assert_eq!(split.side_of_cell(&format!("__Queue:{n}")), Side::Stable);
        assert_eq!(split.side_of_cell(&format!("Removed:{n}")), Side::Stable);
        assert_eq!(split.side_of_cell(&format!("Added:{n}")), Side::Canary);
    }
    assert_eq!(split.side_of_cell(".cron:app"), Side::Stable);
    // At 0% a class of the canary alone still runs on the canary: a request
    // that names the canary by header must find its objects there.
    split.threshold = 0;
    assert_eq!(split.side_of_cell("Added:1"), Side::Canary);
    assert_eq!(split.side_of_cell("Room:1"), Side::Stable);
}

#[test]
fn a_request_without_a_key_is_split_by_the_draw() {
    let split = split("version-a", 10.0);
    let canary = (0..u64::from(BUCKETS))
        .filter(|draw| split.side_of_draw(*draw) == Side::Canary)
        .count();
    assert_eq!(canary, 1_000);
}

// ---- the decision core --------------------------------------------------

fn config() -> Config {
    Config {
        max_resident: 256,
        max_activations: 64,
        max_evictions: 4,
        max_releases: 64,
        max_outbound_websockets: 4,
        ownership_on_evict: OwnershipOnEvict::Release,
        require_node_lease: false,
        peer_protocol: 1,
        operation_deadline_ms: Some(15_000),
        swap_quiesce_ms: 2_000,
        drain_grace_ms: 3_000,
        owner_log_recovery_backoff_ms: 1_000,
        owner_log_recovery_attempts: 3,
        alarm_resident_ms: 0,
        idle_evict_ms: None,
        pressure: Default::default(),
        region: None,
    }
}

/// A shell that answers every effect at once. It places a starting cell
/// the way the real one does: on the canary generation when the split it
/// was last given assigns the cell there.
struct Sim {
    state: State,
    now: u64,
    stable: u64,
    canary: Option<Canary>,
    next_request: RequestId,
    routed: BTreeMap<RequestId, Result<Route, RequestError>>,
    /// Cells stopped for a swap, in order.
    swaps: Vec<CellId>,
    /// Effects that read or write an ownership record.
    ownership_effects: usize,
    cancelled: Vec<CellId>,
}

impl Sim {
    fn new() -> Self {
        Self {
            state: State::new("node-a", config()),
            now: 1_000,
            stable: 1,
            canary: None,
            next_request: 1,
            routed: BTreeMap::new(),
            swaps: Vec::new(),
            ownership_effects: 0,
            cancelled: Vec::new(),
        }
    }

    fn event(&mut self, event: Event) {
        let mut queue = on_event(&mut self.state, event);
        while !queue.is_empty() {
            let mut next = Vec::new();
            for effect in queue {
                if let Some(answer) = self.answer(effect) {
                    next.extend(on_event(&mut self.state, answer));
                }
            }
            queue = next;
        }
    }

    fn placement(&self, cell: &str) -> u64 {
        match &self.canary {
            Some(canary) if canary.split.side_of_cell(cell) == Side::Canary => canary.generation,
            _ => self.stable,
        }
    }

    fn answer(&mut self, effect: Effect) -> Option<Event> {
        match effect {
            Effect::Complete { request, result } => {
                self.routed.insert(request, result);
                None
            }
            Effect::ReadOwner { op, .. } => {
                self.ownership_effects += 1;
                Some(Event::OwnerRead {
                    op,
                    now_ms: self.now,
                    result: Ok(None),
                })
            }
            Effect::ReadCapacityPeers { op, .. } => Some(Event::CapacityPeersRead {
                op,
                now_ms: self.now,
                result: Ok(Vec::new()),
            }),
            Effect::CasOwner { op, .. } => {
                self.ownership_effects += 1;
                Some(Event::OwnerCasCompleted {
                    op,
                    result: Ok(CasOutcome::Applied),
                })
            }
            Effect::ReleaseOwner { .. } | Effect::AdoptReleased { .. } => {
                self.ownership_effects += 1;
                None
            }
            Effect::Restore { op, .. } => Some(Event::RestoreCompleted {
                op,
                result: Ok(RestoreOutcome {
                    restored: false,
                    alarm: None,
                }),
            }),
            Effect::StartRuntime { op, cell, .. } => Some(Event::RuntimeStarted {
                op,
                isolate: None,
                generation: self.placement(&cell),
                result: Ok(()),
            }),
            Effect::Publish { op, .. } => Some(Event::Published { op, result: Ok(()) }),
            Effect::EnsureDurable { op, .. } => {
                Some(Event::DurabilityChecked { op, result: Ok(()) })
            }
            Effect::StopRuntime {
                op, cell, cause, ..
            } => {
                assert_eq!(cause, StopCause::Swap, "{cell} stopped for another reason");
                self.swaps.push(cell);
                Some(Event::RuntimeStopped { op })
            }
            Effect::CancelCellActivity { cell, .. } => {
                self.cancelled.push(cell);
                None
            }
            _ => None,
        }
    }

    fn request(&mut self, cell: &str) -> RequestId {
        let request = self.next_request;
        self.next_request += 1;
        self.event(Event::RequestAt {
            request,
            cell: cell.into(),
            now_mono_ms: self.now,
        });
        request
    }

    fn resident(&mut self, cell: &str) {
        let request = self.request(cell);
        assert_eq!(self.routed.get(&request), Some(&Ok(Route::Local)));
        self.event(Event::ActivityFinished { request });
    }

    /// Tell the shell and the core what the fleet pointer now says.
    fn announce(&mut self, stable: u64, canary: Option<Canary>) {
        self.stable = stable;
        self.canary = canary.clone();
        self.event(Event::GenerationChanged {
            generation: stable,
            now_mono_ms: self.now,
            max_age_ms: 60_000,
            eager_classes: Vec::new(),
            canary,
        });
    }

    fn generation(&self, cell: &str) -> u64 {
        self.state.cell_generation(cell).expect("a known cell")
    }
}

fn rooms(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("Room:{n:04}")).collect()
}

fn canary(generation: u64, percent: f64) -> Option<Canary> {
    Some(Canary {
        generation,
        split: split("version-b", percent),
    })
}

#[test]
fn a_canary_moves_only_the_cells_the_split_assigns_to_it() {
    let mut sim = Sim::new();
    let cells = rooms(200);
    for cell in &cells {
        sim.resident(cell);
    }
    sim.announce(1, None);
    assert!(sim.swaps.is_empty(), "nothing moves without a canary");
    let before = sim.ownership_effects;

    sim.announce(1, canary(2, 10.0));
    let assigned: BTreeSet<&String> = cells
        .iter()
        .filter(|cell| split("version-b", 10.0).side_of_cell(cell) == Side::Canary)
        .collect();
    assert!(
        (8..=35).contains(&assigned.len()),
        "about a tenth of 200 cells: {}",
        assigned.len()
    );
    assert_eq!(
        sim.swaps.iter().collect::<BTreeSet<_>>(),
        assigned,
        "exactly the assigned cells restarted"
    );
    for cell in &cells {
        let expected = if assigned.contains(cell) { 2 } else { 1 };
        assert_eq!(sim.generation(cell), expected, "{cell}");
        assert!(matches!(
            sim.state.phase(cell),
            Some(Phase::Resident { .. })
        ));
    }
    // A move between versions is a restart of the runtime at the same
    // epoch: no ownership record is read, written or released.
    assert_eq!(sim.ownership_effects, before);
}

#[test]
fn raising_the_share_moves_more_cells_and_none_back() {
    let mut sim = Sim::new();
    let cells = rooms(200);
    for cell in &cells {
        sim.resident(cell);
    }
    sim.announce(1, canary(2, 10.0));
    let at_ten: BTreeSet<String> = cells
        .iter()
        .filter(|cell| sim.generation(cell) == 2)
        .cloned()
        .collect();
    sim.swaps.clear();

    sim.announce(1, canary(2, 50.0));
    assert!(
        sim.swaps.iter().all(|cell| !at_ten.contains(cell)),
        "a cell already on the canary is not restarted"
    );
    let at_fifty = cells
        .iter()
        .filter(|cell| sim.generation(cell) == 2)
        .count();
    assert!(at_ten.iter().all(|cell| sim.generation(cell) == 2));
    assert!((75..=125).contains(&at_fifty), "{at_fifty} of 200 at 50%");
    assert_eq!(sim.swaps.len(), at_fifty - at_ten.len());
}

#[test]
fn the_same_announcement_twice_moves_nothing() {
    let mut sim = Sim::new();
    for cell in rooms(50) {
        sim.resident(&cell);
    }
    sim.announce(1, canary(2, 50.0));
    sim.swaps.clear();
    sim.announce(1, canary(2, 50.0));
    assert!(sim.swaps.is_empty());
}

#[test]
fn an_abort_moves_the_canary_cells_back_to_the_stable_version() {
    let mut sim = Sim::new();
    let cells = rooms(100);
    for cell in &cells {
        sim.resident(cell);
    }
    sim.announce(1, canary(2, 50.0));
    let moved: BTreeSet<String> = sim.swaps.drain(..).collect();
    assert!(!moved.is_empty());
    let before = sim.ownership_effects;

    sim.announce(1, None);
    assert_eq!(sim.swaps.iter().cloned().collect::<BTreeSet<_>>(), moved);
    assert!(cells.iter().all(|cell| sim.generation(cell) == 1));
    assert_eq!(sim.ownership_effects, before);
}

#[test]
fn a_promotion_moves_the_stable_cells_and_leaves_the_canary_cells_alone() {
    let mut sim = Sim::new();
    let cells = rooms(100);
    for cell in &cells {
        sim.resident(cell);
    }
    sim.announce(1, canary(2, 50.0));
    let on_canary: BTreeSet<String> = sim.swaps.drain(..).collect();

    // The canary's generation becomes the current one.
    sim.announce(2, None);
    assert!(sim.swaps.iter().all(|cell| !on_canary.contains(cell)));
    assert_eq!(sim.swaps.len(), cells.len() - on_canary.len());
    assert!(cells.iter().all(|cell| sim.generation(cell) == 2));
}

#[test]
fn a_cell_activated_during_a_canary_starts_on_its_version_and_stays() {
    let mut sim = Sim::new();
    sim.announce(1, canary(2, 50.0));
    let cells = rooms(100);
    for cell in &cells {
        sim.resident(cell);
    }
    assert!(sim.swaps.is_empty(), "each cell started where it belongs");
    let on_canary = cells
        .iter()
        .filter(|cell| sim.generation(cell) == 2)
        .count();
    assert!((30..=70).contains(&on_canary), "{on_canary} of 100");
}

#[test]
fn a_busy_cell_moves_when_its_request_ends() {
    let mut sim = Sim::new();
    // Any cell the split assigns to the canary.
    let cell = rooms(200)
        .into_iter()
        .find(|cell| split("version-b", 50.0).side_of_cell(cell) == Side::Canary)
        .expect("half of the cells");
    sim.resident(&cell);
    let running = sim.request(&cell);
    sim.announce(1, canary(2, 50.0));
    assert!(
        sim.swaps.is_empty(),
        "the move waits for the running request"
    );
    assert_eq!(sim.generation(&cell), 1);
    sim.event(Event::ActivityFinished { request: running });
    assert_eq!(sim.swaps, vec![cell.clone()]);
    assert_eq!(sim.generation(&cell), 2);
    assert!(sim.cancelled.is_empty(), "nothing was cancelled");
}

#[test]
fn an_older_generation_is_ignored_and_a_newer_one_ends_the_canary() {
    let mut sim = Sim::new();
    let cells = rooms(40);
    for cell in &cells {
        sim.resident(cell);
    }
    sim.announce(1, canary(2, 50.0));
    sim.swaps.clear();
    // A late message about a generation the node left behind.
    sim.event(Event::GenerationChanged {
        generation: 0,
        now_mono_ms: sim.now,
        max_age_ms: 60_000,
        eager_classes: Vec::new(),
        canary: None,
    });
    assert!(sim.swaps.is_empty());
    // A plain deployment of a third version: every cell moves to it.
    sim.announce(3, None);
    assert!(cells.iter().all(|cell| sim.generation(cell) == 3));
}
