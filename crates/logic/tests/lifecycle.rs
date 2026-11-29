// Apache-2.0 license. Added by the firecell fork of celld.

//! Request lifecycle across a generation swap and a shutdown drain.
//!
//! These drive the pure decision core through its public events and answer
//! its effects the way a healthy shell does, so each test states only the
//! one thing that goes wrong: work that does not finish, an effect that is
//! never answered, a clock that passes a deadline.

use celld_logic::*;
use std::collections::{BTreeMap, BTreeSet};

const PEER_PROTOCOL: u16 = 1;

fn config() -> Config {
    Config {
        max_resident: 64,
        max_activations: 16,
        max_evictions: 4,
        max_releases: 8,
        max_outbound_websockets: 4,
        ownership_on_evict: OwnershipOnEvict::Release,
        require_node_lease: false,
        peer_protocol: PEER_PROTOCOL,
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

/// A shell that answers every effect at once and successfully, except the
/// kinds a test withholds.
struct Sim {
    state: State,
    now: u64,
    generation: u64,
    next_request: RequestId,
    timers: Vec<(u64, Timer)>,
    routed: BTreeMap<RequestId, Result<Route, RequestError>>,
    cancelled: Vec<(CellId, Vec<RequestId>, Vec<WebSocketId>)>,
    /// The sockets of each orderly close, and of each cut.
    orderly_closes: Vec<(CellId, Vec<WebSocketId>)>,
    cuts: Vec<(CellId, Vec<WebSocketId>)>,
    durability_proofs: Vec<CellId>,
    stops: Vec<(CellId, StopCause)>,
    /// Effects of these kinds are recorded and left unanswered.
    withhold_stop: bool,
    withhold_restore: bool,
    withheld_stops: Vec<OpId>,
    withhold_release: bool,
    withheld_releases: Vec<OpId>,
    withhold_adoption: bool,
    withheld_adoptions: Vec<(OpId, Epoch)>,
    /// Adoption searches the core started.
    adoptions: usize,
}

impl Sim {
    fn new(config: Config) -> Self {
        Self {
            state: State::new("node-a", config),
            now: 1_000,
            generation: 1,
            next_request: 1,
            timers: Vec::new(),
            routed: BTreeMap::new(),
            cancelled: Vec::new(),
            orderly_closes: Vec::new(),
            cuts: Vec::new(),
            durability_proofs: Vec::new(),
            stops: Vec::new(),
            withhold_stop: false,
            withhold_restore: false,
            withheld_stops: Vec::new(),
            withhold_release: false,
            withheld_releases: Vec::new(),
            withhold_adoption: false,
            withheld_adoptions: Vec::new(),
            adoptions: 0,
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

    fn answer(&mut self, effect: Effect) -> Option<Event> {
        match effect {
            Effect::ScheduleTimer { timer, at_mono_ms } => {
                self.timers.push((at_mono_ms, timer));
                None
            }
            Effect::Complete { request, result } => {
                self.routed.insert(request, result);
                None
            }
            Effect::ReadOwner { op, .. } => Some(Event::OwnerRead {
                op,
                now_ms: self.now,
                result: Ok(None),
            }),
            Effect::ReadCapacityPeers { op, .. } => Some(Event::CapacityPeersRead {
                op,
                now_ms: self.now,
                result: Ok(Vec::new()),
            }),
            Effect::CasOwner { op, .. } => Some(Event::OwnerCasCompleted {
                op,
                result: Ok(CasOutcome::Applied),
            }),
            Effect::Restore { .. } if self.withhold_restore => None,
            Effect::Restore { op, .. } => Some(Event::RestoreCompleted {
                op,
                result: Ok(RestoreOutcome {
                    restored: false,
                    alarm: None,
                }),
            }),
            Effect::StartRuntime { op, .. } => Some(Event::RuntimeStarted {
                op,
                isolate: None,
                generation: self.generation,
                result: Ok(()),
            }),
            Effect::Publish { op, .. } => Some(Event::Published { op, result: Ok(()) }),
            Effect::EnsureDurable { op, cell, .. } => {
                self.durability_proofs.push(cell);
                Some(Event::DurabilityChecked { op, result: Ok(()) })
            }
            Effect::StopRuntime {
                op, cell, cause, ..
            } => {
                self.stops.push((cell, cause));
                if self.withhold_stop {
                    self.withheld_stops.push(op);
                    None
                } else {
                    Some(Event::RuntimeStopped { op })
                }
            }
            Effect::ReleaseOwner { op, .. } if self.withhold_release => {
                self.withheld_releases.push(op);
                None
            }
            Effect::ReleaseOwner { op, .. } => Some(Event::OwnerReleased {
                op,
                result: Ok(CasOutcome::Applied),
            }),
            Effect::AdoptReleased {
                op, released_epoch, ..
            } => {
                self.adoptions += 1;
                if self.withhold_adoption {
                    self.withheld_adoptions.push((op, released_epoch));
                    None
                } else {
                    Some(Self::adopted(op, released_epoch))
                }
            }
            Effect::CancelCellActivity {
                cell,
                requests,
                websockets,
                graceful,
                ..
            } => {
                if graceful {
                    self.orderly_closes.push((cell.clone(), websockets.clone()));
                } else {
                    self.cuts.push((cell.clone(), websockets.clone()));
                }
                self.cancelled.push((cell, requests, websockets));
                None
            }
            _ => None,
        }
    }

    fn adopted(op: OpId, released_epoch: Epoch) -> Event {
        Event::SuccessorAdopted {
            op,
            result: Ok(AdoptedCell {
                node: "node-b".into(),
                addr: "node-b:8081".into(),
                epoch: released_epoch + 1,
                peer_protocol: PEER_PROTOCOL,
            }),
        }
    }

    /// Activate `cell`, then hibernate it: the record still names this node.
    fn dormant(&mut self, cell: &str) {
        self.resident(cell);
        self.event(Event::Evict { cell: cell.into() });
        assert!(
            matches!(self.state.phase(cell), Some(Phase::Dormant { .. })),
            "{:?}",
            self.state.phase(cell)
        );
    }

    /// Route one request and return its id. A parked request has no entry
    /// in `routed` yet.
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

    fn finish(&mut self, request: RequestId) {
        self.event(Event::ActivityFinished { request });
    }

    /// Activate `cell` and leave it resident and idle.
    fn resident(&mut self, cell: &str) {
        let request = self.request(cell);
        assert_eq!(self.routed.get(&request), Some(&Ok(Route::Local)));
        self.finish(request);
        assert!(matches!(
            self.state.phase(cell),
            Some(Phase::Resident { .. })
        ));
    }

    fn deploy(&mut self, max_age_ms: u64) {
        self.generation += 1;
        self.event(Event::GenerationChanged {
            generation: self.generation,
            now_mono_ms: self.now,
            max_age_ms,
            eager_classes: Vec::new(),
            canary: None,
        });
    }

    /// Move the clock and fire every timer that came due, in order.
    fn advance(&mut self, ms: u64) {
        let target = self.now + ms;
        loop {
            self.timers.sort_by_key(|(at, _)| *at);
            let Some(index) = self.timers.iter().position(|(at, _)| *at <= target) else {
                break;
            };
            let (at, timer) = self.timers.remove(index);
            self.now = self.now.max(at);
            self.event(Event::TimerFired {
                timer,
                now_ms: self.now,
                now_mono_ms: self.now,
            });
        }
        self.now = target;
        // A load sample is the periodic event that lets the pumps see the
        // clock, as it is in production.
        self.event(Event::LoadSampled {
            load: pressure::Load {
                resident_cells: self.state.occupied(),
                rss_bytes: 0,
                in_use_bytes: 0,
                cgroup_working_set_bytes: None,
                cgroup_current_bytes: None,
                container_reserved_bytes: 0,
            },
            now_mono_ms: self.now,
        });
    }

    /// Route one frame of an open socket, as the socket's task does.
    fn frame(&mut self, cell: &str, websocket: WebSocketId) -> RequestId {
        let request = self.next_request;
        self.next_request += 1;
        self.event(Event::WebSocketRequestAt {
            request,
            cell: cell.into(),
            websocket,
            now_ms: self.now,
            now_mono_ms: self.now,
        });
        request
    }

    fn open_socket(&mut self, cell: &str, websocket: WebSocketId, kind: WebSocketKind) {
        self.event(Event::WebSocketOpened {
            cell: cell.into(),
            websocket,
            kind,
        });
    }

    fn close_socket(&mut self, cell: &str, websocket: WebSocketId) {
        self.event(Event::WebSocketClosed {
            cell: cell.into(),
            websocket,
        });
    }

    fn route(&self, request: RequestId) -> Option<&Result<Route, RequestError>> {
        self.routed.get(&request)
    }

    fn cancelled_requests(&self, cell: &str) -> BTreeSet<RequestId> {
        self.cancelled
            .iter()
            .filter(|(cancelled, _, _)| cancelled == cell)
            .flat_map(|(_, requests, _)| requests.iter().copied())
            .collect()
    }
}

// ---- generation swap ----------------------------------------------------

#[test]
fn an_idle_cell_swaps_at_once_and_parks_nothing() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    sim.deploy(60_000);
    assert_eq!(sim.stops, vec![("Room:a".to_string(), StopCause::Swap)]);
    assert_eq!(sim.state.cell_generation("Room:a"), Some(2));
    let request = sim.request("Room:a");
    assert_eq!(sim.route(request), Some(&Ok(Route::Local)));
}

#[test]
fn hibernatable_socket_events_wait_for_the_swap_instead_of_starving_it() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    sim.event(Event::WebSocketOpened {
        cell: "Room:a".into(),
        websocket: 7,
        kind: WebSocketKind::Hibernatable,
    });
    // One message handler is running when the deployment arrives.
    let running = sim.request("Room:a");
    sim.deploy(60_000);
    assert!(
        sim.stops.is_empty(),
        "the swap waits for the running handler"
    );

    // The next socket message and an HTTP request both arrive meanwhile.
    let message = 100;
    sim.event(Event::WebSocketRequestAt {
        request: message,
        cell: "Room:a".into(),
        websocket: 7,
        now_ms: sim.now,
        now_mono_ms: sim.now,
    });
    let http = sim.request("Room:a");
    assert_eq!(
        sim.route(message),
        None,
        "the message waits for the new runtime"
    );
    assert_eq!(sim.route(http), None);

    // The handler finishes: nothing else holds the cell, so it swaps, and
    // both waiters run on the new generation.
    sim.finish(running);
    assert_eq!(sim.stops, vec![("Room:a".to_string(), StopCause::Swap)]);
    assert_eq!(sim.state.cell_generation("Room:a"), Some(2));
    assert_eq!(sim.route(message), Some(&Ok(Route::Local)));
    assert_eq!(sim.route(http), Some(&Ok(Route::Local)));
    assert!(
        sim.state.holds_websocket("Room:a", 7),
        "the socket survives"
    );
}

#[test]
fn regular_socket_events_still_run_on_the_old_runtime_during_a_swap() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    sim.event(Event::WebSocketOpened {
        cell: "Room:a".into(),
        websocket: 7,
        kind: WebSocketKind::Regular,
    });
    sim.deploy(60_000);
    sim.event(Event::WebSocketRequestAt {
        request: 100,
        cell: "Room:a".into(),
        websocket: 7,
        now_ms: sim.now,
        now_mono_ms: sim.now,
    });
    // A regular socket cannot outlive the isolate, so its events cannot
    // wait for the next one.
    assert_eq!(sim.route(100), Some(&Ok(Route::Local)));
}

#[test]
fn a_swap_held_by_running_work_stands_down_after_the_quiesce_window() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    let long = sim.request("Room:a");
    sim.deploy(60_000);
    let parked = sim.request("Room:a");
    assert_eq!(sim.route(parked), None);

    sim.advance(1_999);
    assert_eq!(
        sim.route(parked),
        None,
        "inside the window the request waits"
    );
    sim.advance(1);
    assert_eq!(
        sim.route(parked),
        Some(&Ok(Route::Local)),
        "past the window the request runs on the old runtime"
    );
    assert_eq!(sim.state.cell_generation("Room:a"), Some(1));
    assert_eq!(sim.state.swapping(), 0);
    assert_eq!(sim.state.presence_snapshot().activity.swap_stand_downs, 1);

    // The cell is not nominated again while it is busy: a later request
    // routes at once instead of parking for another window.
    let later = sim.request("Room:a");
    assert_eq!(sim.route(later), Some(&Ok(Route::Local)));
    assert!(sim.stops.is_empty());

    // The moment the cell is idle it swaps, with nothing parked.
    sim.finish(parked);
    sim.finish(later);
    sim.finish(long);
    assert_eq!(sim.stops, vec![("Room:a".to_string(), StopCause::Swap)]);
    assert_eq!(sim.state.cell_generation("Room:a"), Some(2));
}

#[test]
fn a_stood_down_swap_is_forced_at_the_maximum_age() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    let long = sim.request("Room:a");
    sim.deploy(10_000);
    sim.advance(2_000);
    assert!(sim.cancelled.is_empty());
    sim.advance(8_000);
    assert_eq!(
        sim.cancelled_requests("Room:a"),
        BTreeSet::from([long]),
        "the maximum age cancels the work that holds the cell"
    );
    // The shell aborts the handler, which ends its activity.
    sim.event(Event::Cancel { request: long });
    assert_eq!(sim.state.cell_generation("Room:a"), Some(2));
}

#[test]
fn a_zero_quiesce_window_keeps_the_cell_quiescing_until_the_maximum_age() {
    let mut sim = Sim::new(Config {
        swap_quiesce_ms: 0,
        ..config()
    });
    sim.resident("Room:a");
    let _long = sim.request("Room:a");
    sim.deploy(60_000);
    let parked = sim.request("Room:a");
    sim.advance(5_000);
    assert_eq!(sim.route(parked), None);
    assert_eq!(sim.state.swapping(), 1);
}

// ---- parked requests ----------------------------------------------------

#[test]
fn a_request_parked_behind_a_stuck_transition_fails_at_the_operation_deadline() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    // The swap's stop is never answered: a transition with no deadline of
    // its own.
    sim.withhold_stop = true;
    sim.deploy(60_000);
    assert_eq!(sim.withheld_stops.len(), 1);
    let parked = sim.request("Room:a");
    sim.advance(14_999);
    assert_eq!(sim.route(parked), None);
    sim.advance(1);
    assert_eq!(sim.route(parked), Some(&Err(RequestError::NodeUnavailable)));
    assert_eq!(sim.state.presence_snapshot().activity.parked_expired, 1);

    // A request that parks later gets a deadline of its own.
    let second = sim.request("Room:a");
    sim.advance(14_999);
    assert_eq!(sim.route(second), None);
    sim.advance(1);
    assert_eq!(sim.route(second), Some(&Err(RequestError::NodeUnavailable)));
}

#[test]
fn a_request_waiting_for_a_cold_restore_is_not_failed_by_the_park_deadline() {
    let mut sim = Sim::new(config());
    sim.withhold_restore = true;
    let cold = sim.request("Room:big");
    assert!(matches!(
        sim.state.phase("Room:big"),
        Some(Phase::Restoring { .. })
    ));
    sim.advance(60_000);
    assert_eq!(sim.route(cold), None, "a restore scales with the data");
    assert_eq!(sim.state.presence_snapshot().activity.parked_expired, 0);
}

#[test]
fn a_parked_request_that_is_answered_leaves_no_deadline_behind() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    let running = sim.request("Room:a");
    sim.deploy(60_000);
    let parked = sim.request("Room:a");
    sim.finish(running);
    assert_eq!(sim.route(parked), Some(&Ok(Route::Local)));
    sim.finish(parked);
    // A new park episode long after the first must get a full deadline.
    sim.advance(14_000);
    sim.withhold_stop = true;
    sim.deploy(60_000);
    let second = sim.request("Room:a");
    sim.advance(2_000);
    assert_eq!(
        sim.route(second),
        None,
        "the first episode's timer is stale"
    );
    sim.advance(13_000);
    assert_eq!(sim.route(second), Some(&Err(RequestError::NodeUnavailable)));
}

// ---- shutdown drain -----------------------------------------------------

#[test]
fn a_drain_hands_idle_cells_off_at_once_and_waits_for_running_work() {
    let mut sim = Sim::new(config());
    sim.resident("Room:idle");
    sim.resident("Room:busy");
    let running = sim.request("Room:busy");

    sim.event(Event::ReleaseAll);
    // The idle cell is already with its successor.
    assert!(matches!(
        sim.state.phase("Room:idle"),
        Some(Phase::Remote { .. })
    ));
    assert_eq!(sim.state.handed_off(), 1);
    // The busy cell quiesces, and its work is not cancelled.
    assert!(matches!(
        sim.state.phase("Room:busy"),
        Some(Phase::Resident { .. })
    ));
    assert!(sim.cancelled_requests("Room:busy").is_empty());

    // A new request for the busy cell waits for the successor.
    let parked = sim.request("Room:busy");
    assert_eq!(sim.route(parked), None);

    // The work finishes inside the grace: the cell leaves, and the waiter
    // is sent to the successor.
    sim.finish(running);
    assert_eq!(sim.state.handed_off(), 2);
    assert!(matches!(sim.route(parked), Some(Ok(Route::Remote { node, .. })) if node == "node-b"));
    assert!(sim.cancelled_requests("Room:busy").is_empty());
}

#[test]
fn a_drain_cancels_work_that_outlives_the_request_grace() {
    let mut sim = Sim::new(config());
    sim.resident("Room:busy");
    let running = sim.request("Room:busy");
    sim.event(Event::ReleaseAll);
    sim.advance(2_999);
    assert!(sim.cancelled_requests("Room:busy").is_empty());
    sim.advance(1);
    assert_eq!(
        sim.cancelled_requests("Room:busy"),
        BTreeSet::from([running])
    );
    // The shell aborts the handler; the cell can now leave.
    sim.event(Event::Cancel { request: running });
    assert_eq!(sim.state.handed_off(), 1);
}

#[test]
fn a_drain_without_a_grace_cancels_at_nomination() {
    let mut sim = Sim::new(Config {
        drain_grace_ms: 0,
        ..config()
    });
    sim.resident("Room:busy");
    let running = sim.request("Room:busy");
    sim.event(Event::ReleaseAll);
    assert_eq!(
        sim.cancelled_requests("Room:busy"),
        BTreeSet::from([running])
    );
}

#[test]
fn a_drain_closes_the_sockets_of_a_quiescing_cell_at_once() {
    let mut sim = Sim::new(config());
    sim.resident("Room:busy");
    sim.event(Event::WebSocketOpened {
        cell: "Room:busy".into(),
        websocket: 7,
        kind: WebSocketKind::Hibernatable,
    });
    let _running = sim.request("Room:busy");
    sim.event(Event::ReleaseAll);
    let sockets: Vec<WebSocketId> = sim
        .cancelled
        .iter()
        .filter(|(cell, _, _)| cell == "Room:busy")
        .flat_map(|(_, _, sockets)| sockets.iter().copied())
        .collect();
    assert_eq!(sockets, vec![7], "clients reconnect to the successor");
    assert!(sim.cancelled_requests("Room:busy").is_empty());
}

#[test]
fn an_output_gate_is_admitted_while_the_drain_waits_for_its_handler() {
    let mut sim = Sim::new(config());
    sim.resident("Room:busy");
    let running = sim.request("Room:busy");
    sim.event(Event::ReleaseAll);

    // The handler makes an outbound call after a write: its gate must not
    // queue behind the handoff that waits for this same handler.
    sim.event(Event::GateRequestAt {
        request: 200,
        cell: "Room:busy".into(),
        now_mono_ms: sim.now,
    });
    assert_eq!(sim.route(200), Some(&Ok(Route::Local)));
    sim.finish(200);

    // Past the grace the handler is cancelled, and no further gate is
    // admitted for work nothing would cancel.
    sim.advance(3_000);
    assert_eq!(
        sim.cancelled_requests("Room:busy"),
        BTreeSet::from([running])
    );
    sim.event(Event::GateRequestAt {
        request: 201,
        cell: "Room:busy".into(),
        now_mono_ms: sim.now,
    });
    assert_eq!(sim.route(201), None);
}

#[test]
fn a_cell_nominated_after_the_grace_is_cancelled_at_nomination() {
    // One handoff permit, so the second cell is nominated only when the
    // first has left, which is after the grace.
    let mut sim = Sim::new(Config {
        max_releases: 1,
        ..config()
    });
    sim.resident("Room:a");
    sim.resident("Room:b");
    let on_a = sim.request("Room:a");
    let on_b = sim.request("Room:b");
    sim.event(Event::ReleaseAll);
    sim.advance(3_000);
    let first: Vec<RequestId> = sim
        .cancelled
        .iter()
        .flat_map(|(_, requests, _)| requests.iter().copied())
        .collect();
    assert_eq!(first.len(), 1, "one cell holds the only permit");
    let (first, second) = if first[0] == on_a {
        (on_a, on_b)
    } else {
        (on_b, on_a)
    };
    sim.event(Event::Cancel { request: first });
    let all: BTreeSet<RequestId> = sim
        .cancelled
        .iter()
        .flat_map(|(_, requests, _)| requests.iter().copied())
        .collect();
    assert!(all.contains(&second), "the grace is over for every cell");
}

// ---- orderly socket close in a drain (0.6.3-fc.4) -----------------------

#[test]
fn a_drain_closes_an_idle_cells_socket_in_order_and_waits_for_it() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    sim.open_socket("Room:a", 7, WebSocketKind::Hibernatable);

    sim.event(Event::ReleaseAll);
    assert_eq!(sim.orderly_closes, vec![("Room:a".to_string(), vec![7])]);
    assert!(sim.cuts.is_empty());
    // The cell has no running work, and still it stays: its socket can
    // deliver a frame the client sent before it saw the close.
    assert!(matches!(
        sim.state.phase("Room:a"),
        Some(Phase::Resident { .. })
    ));
    assert_eq!(sim.state.handed_off(), 0);
    assert_eq!(sim.state.closing_websockets("Room:a"), 1);
    assert!(sim.durability_proofs.is_empty());

    // The socket's task reports the close: the cell leaves.
    sim.close_socket("Room:a", 7);
    assert_eq!(sim.state.handed_off(), 1);
    assert_eq!(sim.durability_proofs, vec!["Room:a".to_string()]);
}

#[test]
fn a_frame_that_crosses_the_close_runs_before_the_cell_leaves() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    sim.open_socket("Room:a", 7, WebSocketKind::Hibernatable);
    sim.event(Event::ReleaseAll);

    // A frame of the closing socket runs here, on the node that still owns
    // the cell. An ordinary request waits for the successor.
    let frame = sim.frame("Room:a", 7);
    assert_eq!(sim.route(frame), Some(&Ok(Route::Local)));
    let request = sim.request("Room:a");
    assert_eq!(sim.route(request), None);

    // The socket ends while the frame's handler still runs. The final
    // durability proof must cover what the handler writes, so it has not
    // started.
    sim.close_socket("Room:a", 7);
    assert_eq!(sim.state.handed_off(), 0);
    assert!(sim.durability_proofs.is_empty());

    sim.finish(frame);
    assert_eq!(sim.durability_proofs, vec!["Room:a".to_string()]);
    assert_eq!(sim.state.handed_off(), 1);
    assert!(matches!(sim.route(request), Some(Ok(Route::Remote { node, .. })) if node == "node-b"));
    assert!(sim.cancelled_requests("Room:a").is_empty());
}

#[test]
fn every_socket_of_the_cell_must_report_before_it_leaves() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    sim.open_socket("Room:a", 7, WebSocketKind::Hibernatable);
    sim.open_socket("Room:a", 8, WebSocketKind::Regular);
    sim.event(Event::ReleaseAll);
    assert_eq!(sim.orderly_closes, vec![("Room:a".to_string(), vec![7, 8])]);

    sim.close_socket("Room:a", 8);
    assert_eq!(sim.state.handed_off(), 0);
    sim.close_socket("Room:a", 7);
    assert_eq!(sim.state.handed_off(), 1);
}

#[test]
fn the_request_grace_cuts_a_socket_that_does_not_report() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    sim.open_socket("Room:a", 7, WebSocketKind::Hibernatable);
    sim.event(Event::ReleaseAll);
    sim.advance(2_999);
    assert!(sim.cuts.is_empty());
    assert_eq!(sim.state.handed_off(), 0);

    // The grace ends: the socket is cut, and the core no longer waits for
    // an orderly close. The shell reports the cut socket closed.
    sim.advance(1);
    assert_eq!(sim.cuts, vec![("Room:a".to_string(), vec![7])]);
    assert_eq!(sim.state.closing_websockets("Room:a"), 0);
    sim.close_socket("Room:a", 7);
    assert_eq!(sim.state.handed_off(), 1);
}

#[test]
fn a_cell_nominated_after_the_grace_has_its_sockets_cut() {
    let mut sim = Sim::new(Config {
        max_releases: 1,
        ..config()
    });
    sim.resident("Room:a");
    sim.resident("Room:b");
    sim.open_socket("Room:a", 1, WebSocketKind::Hibernatable);
    sim.open_socket("Room:b", 2, WebSocketKind::Hibernatable);
    sim.event(Event::ReleaseAll);
    assert_eq!(sim.orderly_closes.len(), 1, "one cell holds the only permit");
    let (first, first_socket) = sim.orderly_closes[0].clone();
    let (second, second_socket) = if first == "Room:a" {
        ("Room:b", 2)
    } else {
        ("Room:a", 1)
    };

    sim.advance(3_000);
    sim.close_socket(&first, first_socket[0]);
    // The second cell is nominated after the grace: no orderly close.
    assert_eq!(sim.orderly_closes.len(), 1);
    assert!(sim
        .cuts
        .iter()
        .any(|(cell, sockets)| cell == second && sockets == &vec![second_socket]));
}

#[test]
fn a_drain_without_a_grace_cuts_sockets_at_nomination() {
    let mut sim = Sim::new(Config {
        drain_grace_ms: 0,
        ..config()
    });
    sim.resident("Room:a");
    sim.open_socket("Room:a", 7, WebSocketKind::Hibernatable);
    sim.event(Event::ReleaseAll);
    assert!(sim.orderly_closes.is_empty());
    assert_eq!(sim.cuts, vec![("Room:a".to_string(), vec![7])]);
}

#[test]
fn a_forced_swap_still_cuts_its_regular_sockets() {
    let mut sim = Sim::new(config());
    sim.resident("Room:a");
    sim.open_socket("Room:a", 7, WebSocketKind::Regular);
    sim.deploy(0);
    sim.advance(1);
    assert!(sim.orderly_closes.is_empty());
    assert!(sim
        .cuts
        .iter()
        .any(|(cell, sockets)| cell == "Room:a" && sockets == &vec![7]));
}

// ---- a balancing move and a request for its cell (0.6.3-fc.4) -----------

fn sticky() -> Config {
    Config {
        ownership_on_evict: OwnershipOnEvict::Sticky,
        ..config()
    }
}

#[test]
fn a_balancing_move_without_demand_hands_the_cell_to_a_peer() {
    let mut sim = Sim::new(sticky());
    sim.dormant("Room:a");
    sim.event(Event::Rebalance { cells: 1 });
    assert_eq!(sim.adoptions, 1);
    assert!(matches!(
        sim.state.phase("Room:a"),
        Some(Phase::Remote { node, .. }) if node == "node-b"
    ));
    assert_eq!(sim.state.presence_snapshot().activity.rebalanced, 1);
    assert_eq!(sim.state.presence_snapshot().activity.rebalance_stood_down, 0);
}

#[test]
fn a_request_does_not_wait_for_a_balancing_move_to_find_a_successor() {
    let mut sim = Sim::new(sticky());
    sim.dormant("Room:a");
    // The peer the move chose is leaving: nobody answers the search.
    sim.withhold_adoption = true;
    sim.event(Event::Rebalance { cells: 1 });
    assert!(matches!(
        sim.state.phase("Room:a"),
        Some(Phase::Adopting { .. })
    ));

    // The record is released and unowned, so this node serves the request
    // at once instead of parking it until the search ends.
    let request = sim.request("Room:a");
    assert_eq!(sim.route(request), Some(&Ok(Route::Local)));
    assert!(matches!(
        sim.state.phase("Room:a"),
        Some(Phase::Resident { .. })
    ));
    assert_eq!(sim.state.presence_snapshot().activity.rebalance_stood_down, 1);

    // The search answers late: there is no adoption left to complete, and
    // the cell stays where the request put it.
    let (op, released_epoch) = sim.withheld_adoptions[0];
    sim.event(Sim::adopted(op, released_epoch));
    assert!(matches!(
        sim.state.phase("Room:a"),
        Some(Phase::Resident { .. })
    ));
    assert_eq!(sim.state.presence_snapshot().activity.rebalanced, 0);
    sim.finish(request);
}

#[test]
fn a_request_during_the_release_write_cancels_the_search() {
    let mut sim = Sim::new(sticky());
    sim.dormant("Room:a");
    sim.withhold_release = true;
    sim.event(Event::Rebalance { cells: 1 });
    // The release write is in flight: the request waits for its answer,
    // because the record decides who owns the cell.
    let request = sim.request("Room:a");
    assert_eq!(sim.route(request), None);

    let op = sim.withheld_releases[0];
    sim.event(Event::OwnerReleased {
        op,
        result: Ok(CasOutcome::Applied),
    });
    assert_eq!(sim.adoptions, 0, "no search starts while a caller waits");
    assert_eq!(sim.route(request), Some(&Ok(Route::Local)));
    assert_eq!(sim.state.presence_snapshot().activity.rebalance_stood_down, 1);
}

#[test]
fn a_drain_still_parks_requests_until_the_successor_has_the_cell() {
    // A leaving node cannot serve the request itself: the stand-down is
    // for balancing moves only.
    let mut sim = Sim::new(sticky());
    sim.dormant("Room:a");
    sim.withhold_adoption = true;
    sim.event(Event::ReleaseAll);
    let request = sim.request("Room:a");
    assert_eq!(sim.route(request), None);
    let (op, released_epoch) = sim.withheld_adoptions[0];
    sim.event(Sim::adopted(op, released_epoch));
    assert!(matches!(sim.route(request), Some(Ok(Route::Remote { node, .. })) if node == "node-b"));
    assert_eq!(sim.state.presence_snapshot().activity.rebalance_stood_down, 0);
}
