//! M6.2 through M6.4. A synchronous host with both a complete view and an ordered change log.
//! Only the host chooses an input. Switch reseeds on transitions. Unified retains the same state.
#[path = "policy.rs"]
pub(super) mod policy;

use super::*;
use policy::{Input, Layout};
use std::borrow::Cow;

type Snapshot = CompleteSnapshot<Vec<Scalar>, Value>;
type Change = KeyedChange<Vec<Scalar>, Value>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    Borrow,
    Tenant,
    Cdc,
    Switch,
    Unified,
    Mean,
}

const POLICIES: [Policy; 5] = [
    Policy::Borrow,
    Policy::Tenant,
    Policy::Cdc,
    Policy::Switch,
    Policy::Unified,
];

impl Policy {
    // Only source metadata and the previous delivered views are available.
    fn use_log(self, writes: usize, group: &[Subscriber]) -> bool {
        match self {
            Self::Borrow | Self::Tenant => false,
            Self::Cdc => true,
            Self::Switch | Self::Unified => writes < group[0].view.len(),
            Self::Mean => writes * group.len() < group.iter().map(|s| s.view.len()).sum::<usize>(),
        }
    }
}

struct Subscriber {
    selection: KeyedSelection<Ticket>,
    state: KeyedCdcState<Vec<Scalar>, Value>,
    view: WireMap,
    ops: Vec<WireOp>,
}

fn snapshot(selection: &KeyedSelection<Ticket>, input: &[Ticket], rev: u64) -> Snapshot {
    let rows = selection.bind(input).unwrap().run().unwrap();
    CompleteSnapshot::with_revision(rows.into_iter().map(|r| (r.key, r.value)).collect(), rev)
}

impl Subscriber {
    // Only the M6.2 transfer control pays for a second private baseline.
    fn reseed(&mut self, previous: u64) {
        let seed = CompleteSnapshot::with_revision(
            self.view
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            previous,
        );
        let base = self.state.reset_baseline(seed).unwrap();
        assert!(base.is_baseline());
    }

    fn advance(&mut self, rows: &[Ticket], rev: u64, log: bool) -> Option<Change> {
        if !log {
            return self
                .state
                .apply_snapshot(snapshot(&self.selection, rows, rev))
                .unwrap();
        }
        match self.state.apply_cdc_batch(rev, self.ops.drain(..)).unwrap() {
            KeyedCdcOutcome::Batch(change) => Some(change),
            KeyedCdcOutcome::Unchanged => None,
            KeyedCdcOutcome::HistoryLost { .. } => panic!("unexpected revision gap"),
        }
    }
}

#[derive(Clone, Copy)]
struct Case<'a> {
    rows: usize,
    subs: usize,
    percent: usize,
    trace: &'static str,
    layout: Layout,
    input: Input<'a>,
}

impl Case<'_> {
    fn profile(self, i: usize) -> GrantProfile {
        let tenant = ((i + usize::from(self.layout == Layout::WideFirst)) % 2) as u32;
        GrantProfile {
            tenant,
            min_points: if self.layout != Layout::Equal && tenant == 0 {
                12
            } else {
                8
            },
            select_assignee: tenant == 1,
            veil_assignee: tenant == 1,
        }
    }

    fn source(self) -> FixtureDriver {
        FixtureDriver::with_band(Workload::Steady, self.rows, self.percent * 10 - 40)
    }
}

fn churn(source: &mut FixtureDriver, step: usize, tick: u8) -> Vec<(Ticket, Ticket)> {
    match tick {
        b'S' | b'G' => source.step(step, Density::Sparse),
        b'D' => source.step(step, Density::Dense),
        b'1'..=b'9' => {
            source.steady_step(step, usize::from(tick - b'0') * (source.rows.len() / 1000))
        }
        _ => unreachable!(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Pass {
    Verify,
    Time,
    Heap,
}

#[derive(Default)]
struct Cost {
    startup: Duration,
    updates: Duration,
    reseed: Duration,
    acquisition: Duration,
    log_ticks: usize,
    worst: Duration,
    switches: usize,
    peak: usize,
}

impl Cost {
    fn total(&self) -> Duration {
        self.startup + self.updates
    }
}

fn replay(case: Case, policy: Policy, pass: Pass) -> Cost {
    let archive = case.input.archive();
    let filtered = matches!(case.input, Input::Filtered(_));
    let mut source = case.source();
    let mut cost = Cost::default();
    let heap = pass == Pass::Heap;
    let verify = pass == Pass::Verify;
    if heap {
        begin_memory_tracking();
    }
    let start = Instant::now();
    let mut router = Router::new();
    let mut routes = BTreeMap::new();
    let mut group = Vec::with_capacity(case.subs);
    let mut log = matches!(
        policy,
        Policy::Cdc | Policy::Switch | Policy::Unified | Policy::Mean
    );
    let mut before = Vec::new();
    let mut after = Vec::new();
    let initial = archive.map(|db| db.snapshot(0, None, filtered));
    for i in 0..case.subs {
        let p = case.profile(i);
        let permit = make_permit_for(p.tenant, p.veil_assignee);
        let selection = make_wire_query_for(p.min_points, p.select_assignee)
            .compile_keyed_selection(Some(&permit), case.rows)
            .unwrap();
        if log {
            let (id, presenter) = selection.subscribe_router(&mut router, None).unwrap();
            assert!(presenter.columns().iter().all(|c| !c.validates));
            routes.insert(id, (i, presenter));
        }
        // Common vectorized startup, including setup of the actual reconciler.
        let initial = snapshot(&selection, initial.as_deref().unwrap_or(source.rows()), 0);
        let mut state = KeyedCdcState::new(case.rows);
        let base = state.reset_baseline(initial).unwrap();
        let mut view = WireMap::new();
        base.apply(&mut view);
        let visible = if p.min_points == 12 { 4 } else { case.percent };
        assert_eq!(view.len(), case.rows * visible / 100);
        if verify {
            assert_eq!(view, oracle_snapshot_map(source.rows(), p));
            assert_eq!(base, Change::Baseline(view.clone().into_iter().collect()));
        }
        group.push(Subscriber {
            selection,
            state,
            view,
            ops: Vec::new(),
        });
    }
    drop(initial);
    cost.startup = start.elapsed();

    let mut previous = 0;
    for (index, tick) in case.trace.bytes().enumerate() {
        // The source mutates externally. Charge all consumer work from the
        // ready revision onward. Keep both fixture allocations and frees out.
        if heap {
            TRACKING.store(false, Relaxed);
        }
        let gap = tick == b'G';
        let rev = previous + if gap { 2 } else { 1 };
        let pairs = match tick {
            _ if archive.is_some() && !verify => Vec::new(),
            b'H' => {
                // Change both denied and constantly veiled fields on a live row.
                let row = source
                    .rows
                    .iter_mut()
                    .find(|t| t.tenant == 1 && t.open && t.points >= 8)
                    .unwrap();
                let old = row.clone();
                row.secret_note.push('!');
                row.assignee.push('!');
                vec![(old, row.clone())]
            }
            _ => churn(&mut source, index + 1, tick),
        };
        if heap {
            TRACKING.store(true, Relaxed);
        }

        let started = Instant::now();
        let writes = archive.map_or(pairs.len(), |db| db.writes[index]);
        let next_log = policy.use_log(writes, &group);
        if verify {
            assert_eq!(writes, pairs.len());
            if policy == Policy::Mean {
                let percent = if case.layout == Layout::Equal {
                    case.percent
                } else {
                    8
                };
                assert_eq!(next_log, writes < case.rows * percent / 100);
            }
        }
        cost.log_ticks += usize::from(next_log);
        if !gap && next_log != log {
            if policy == Policy::Switch {
                let t = Instant::now();
                for sub in &mut group {
                    sub.reseed(previous);
                }
                cost.reseed += t.elapsed();
            }
            cost.switches += 1;
        }
        // Acquire only the chosen input. The ready-input control borrows
        // the source directly. SQLite reads and decoding are inside the timer.
        let mut samples: [Option<Vec<Ticket>>; 2] = [None, None];
        let acquired = Instant::now();
        let mut rows = Cow::Borrowed(source.rows());
        let mut edits = Cow::Borrowed(pairs.as_slice());
        if policy == Policy::Tenant {
            for i in 0..case.subs.min(2) {
                let tenant = case.profile(i).tenant;
                samples[tenant as usize] = Some(match archive {
                    Some(db) => db.snapshot(rev, Some(tenant), filtered),
                    None => source
                        .rows()
                        .iter()
                        .filter(|r| r.tenant == tenant)
                        .cloned()
                        .collect(),
                });
            }
        } else if let Some(db) = archive {
            if next_log {
                edits = Cow::Owned(db.log(rev));
                assert_eq!(edits.len(), writes);
                if verify {
                    assert_eq!(&*edits, pairs.as_slice());
                }
            } else {
                rows = Cow::Owned(db.snapshot(rev, None, filtered));
            }
        }
        cost.acquisition += acquired.elapsed();
        if verify && archive.is_some() && !next_log {
            let expected = if filtered {
                case.rows * case.percent / 50
            } else {
                case.rows
            };
            if policy == Policy::Tenant {
                for sample in samples.iter().flatten() {
                    assert_eq!(sample.len(), expected / 2);
                }
            } else {
                assert_eq!(rows.len(), expected);
            }
        }
        if !gap && next_log {
            route_membership_pairs(&router, &edits, &mut before, &mut after, |sid, b, a| {
                let (i, presenter) = &routes[&sid];
                group[*i]
                    .ops
                    .push(wire_op(presenter, b, a, BeforeImage::KeyOnly));
            });
        }
        for (i, sub) in group.iter_mut().enumerate() {
            let rows = samples[case.profile(i).tenant as usize]
                .as_deref()
                .unwrap_or(&rows);
            let change = if gap {
                // Validation only. A missing revision invalidates incremental
                // history regardless of what the size heuristic recommends.
                if log {
                    assert_eq!(
                        sub.state.apply_cdc_batch(rev, []).unwrap(),
                        KeyedCdcOutcome::HistoryLost {
                            expected: previous + 1,
                            observed: rev
                        }
                    );
                    assert!(!sub.state.has_baseline());
                }
                let fresh = snapshot(&sub.selection, rows, rev);
                Some(sub.state.reset_baseline(fresh).unwrap())
            } else {
                sub.advance(rows, rev, next_log)
            };

            let expected = verify.then(|| oracle_snapshot_map(source.rows(), case.profile(i)));
            if let Some(map) = &expected {
                let deltas = oracle_diff(&sub.view, map);
                let wanted = if gap {
                    Some(Change::Baseline(map.clone().into_iter().collect()))
                } else if deltas.is_empty() {
                    None
                } else {
                    Some(Change::Batch(deltas))
                };
                assert_eq!(change, wanted, "{policy:?} revision {rev} subscriber {i}");
            }
            match change {
                Some(change) => {
                    assert_eq!(change.is_baseline(), gap);
                    change.apply(&mut sub.view);
                }
                None => assert_eq!(tick, b'H'),
            }
            if let Some(map) = expected {
                assert_eq!(sub.view, map);
                assert_eq!(sub.state.last_revision(), Some(rev));
                assert_eq!(sub.state.len(), map.len());
            }
        }
        drop(samples);
        drop(rows);
        drop(edits);
        let elapsed = started.elapsed();
        cost.updates += elapsed;
        cost.worst = cost.worst.max(elapsed);
        log = next_log;
        previous = rev;
        if heap {
            TRACKING.store(false, Relaxed);
        }
        drop(pairs);
    }
    if heap {
        cost.peak = finish_memory_tracking().1;
    }
    std::hint::black_box(&group);
    cost
}

pub(super) fn validate() {
    for percent in [5, 10] {
        for policy in POLICIES {
            let case = Case {
                rows: 1000,
                subs: 4,
                percent,
                trace: "SDHSGDSD",
                layout: Layout::Equal,
                input: Input::Ready,
            };
            let cost = replay(case, policy, Pass::Verify);
            assert_eq!(
                cost.switches,
                if matches!(policy, Policy::Switch | Policy::Unified) {
                    5
                } else {
                    0
                }
            );
        }
    }
    println!("Mixed traces: switches, suppression and revision gap recovery verified");
}

fn ms(value: Duration) -> f64 {
    value.as_secs_f64() * 1000.0
}

fn compare(case: Case, name: &str, policies: [Policy; 5]) {
    // A separate checked rehearsal warms each path on exactly this trace.
    for policy in policies {
        replay(case, policy, Pass::Verify);
    }
    // Each strategy occupies every position once on the same revisions.
    let mut runs = policies.map(|_| Vec::with_capacity(policies.len()));
    for round in 0..policies.len() {
        for offset in [0, 1, 4, 2, 3] {
            let i = (round + offset) % policies.len();
            runs[i].push(replay(case, policies[i], Pass::Time));
        }
    }
    for (policy, costs) in policies.into_iter().zip(runs) {
        let peak = replay(case, policy, Pass::Heap).peak;
        let median_ms = |get: fn(&Cost) -> Duration| {
            let mut values: Vec<_> = costs.iter().map(get).collect();
            values.sort_unstable();
            ms(values[values.len() / 2])
        };
        let totals = costs
            .iter()
            .map(|c| format!("{:.3}", ms(c.total())))
            .collect::<Vec<_>>()
            .join(",");
        if policies.contains(&Policy::Mean) {
            let db = case.input.label();
            let layout = case.layout;
            println!(
                "{} {} {layout:?} {name} {db} {policy:?} {} {} {:.3} {:.3} {:.3} {:.3} {:.3} {:.2} {totals}",
                case.rows,
                case.subs,
                costs[0].log_ticks,
                costs[0].switches,
                median_ms(|c| c.startup),
                median_ms(|c| c.acquisition),
                median_ms(|c| c.updates),
                median_ms(|c| c.worst),
                median_ms(Cost::total),
                peak as f64 / 1048576.0
            );
            continue;
        }
        println!(
            "{} {} {} {} {policy:?} {} {:.3} {:.3} {:.3} {:.3} {:.3} {:.2} {totals}",
            case.rows,
            case.subs,
            case.percent,
            name,
            costs[0].switches,
            median_ms(|c| c.startup),
            median_ms(|c| c.updates),
            median_ms(|c| c.reseed),
            median_ms(|c| c.worst),
            median_ms(Cost::total),
            peak as f64 / 1048576.0
        );
    }
}

pub(super) fn run(args: &[String], quick: bool) {
    let reference = args.iter().any(|arg| arg == "--reference");
    assert!(
        !args.iter().any(|arg| matches!(
            arg.as_str(),
            "--ablate"
                | "--ablate-cdc"
                | "--workload"
                | "--warmup"
                | "--refreshes-1k"
                | "--refreshes-100k"
        )),
        "--mixed has its own fixed traces and checked rehearsals"
    );
    assert!(
        !(reference
            && (quick
                || args
                    .iter()
                    .any(|arg| matches!(arg.as_str(), "--rows" | "--subs")))),
        "--reference uses 100k rows and 50 subscribers"
    );
    let rows = parse_usize_flag(args, "--rows").unwrap_or(if quick { 1000 } else { 10_000 });
    let fanout = parse_usize_flag(args, "--subs").map_or_else(
        || if quick { vec![2] } else { vec![1, 10, 50] },
        |n| vec![n],
    );
    assert!(rows >= 1000 && rows.is_multiple_of(1000) && fanout[0] > 0);
    validate();
    println!(
        "rows subs visible% trace policy switches setup_ms updates_ms reseed_ms worst_ms total_ms peak_MiB trial_totals_ms"
    );
    let mixed = [("blocks", "SSSDDDDDDSSS"), ("alternating", "SDSDSDSDSDSD")];
    if reference {
        for (name, trace) in mixed {
            compare(
                Case {
                    rows: 100_000,
                    subs: 50,
                    percent: 5,
                    trace,
                    layout: Layout::Equal,
                    input: Input::Ready,
                },
                name,
                POLICIES,
            );
        }
        return;
    }
    for subs in fanout {
        for percent in [5, 10] {
            for (name, trace) in [
                ("sparse", "SSSSSSSSSSSS"),
                ("dense", "DDDDDDDDDDDD"),
                mixed[0],
                mixed[1],
            ] {
                compare(
                    Case {
                        rows,
                        subs,
                        percent,
                        trace,
                        layout: Layout::Equal,
                        input: Input::Ready,
                    },
                    name,
                    POLICIES,
                );
            }
        }
    }
}
