//! Out-of-sample host choices. No subscription or source API depends on this experiment.
use super::*;
use rusqlite::{Connection, Row, params};

pub(super) const STRATEGIES: [Policy; 5] = [
    Policy::Borrow,
    Policy::Tenant,
    Policy::Cdc,
    Policy::Unified,
    Policy::Mean,
];

// Identical write histograms. Digits are percentages, D is 10%, S is ten writes.
// At an 8% threshold the snapshot runs last 2+4 and 5+1 revisions respectively.
const TRACES: [(&str, &str); 2] = [("two_four", "S8925D89D36S"), ("five_one", "89D89S253D6S")];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Layout {
    Equal,
    NarrowFirst,
    WideFirst,
}

#[derive(Clone, Copy)]
pub(super) enum Input<'a> {
    Ready,
    Full(&'a Archive),
    Filtered(&'a Archive),
}

impl<'a> Input<'a> {
    pub(super) fn archive(self) -> Option<&'a Archive> {
        match self {
            Self::Ready => None,
            Self::Full(db) | Self::Filtered(db) => Some(db),
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Full(_) => "full",
            Self::Filtered(_) => "filtered",
        }
    }
}

// One immutable, indexed SQLite fixture per independent input, reused across
// strategies, subscription orders and trials. Source production is external.
// The notification supplies its write count before either read takes place.
pub(super) struct Archive {
    db: Connection,
    pub(super) writes: Vec<usize>,
}

impl Archive {
    fn new(case: Case<'_>) -> rusqlite::Result<Self> {
        let mut db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE images (
                rev INTEGER, log INTEGER, seq INTEGER,
                id INTEGER, tenant INTEGER, open INTEGER, points INTEGER,
                category INTEGER, assignee TEXT, secret_note TEXT,
                PRIMARY KEY (rev, log, seq)
             ) WITHOUT ROWID;
             CREATE INDEX scoped ON images(rev, log, tenant);
             CREATE INDEX candidates ON images(rev, seq) WHERE log=0 AND open=1 AND points>=8;
             CREATE VIEW eligible AS SELECT * FROM images INDEXED BY candidates
               WHERE log=0 AND open=1 AND points>=8;",
        )?;
        let mut source = case.source();
        let mut writes = Vec::new();
        let tx = db.transaction()?;
        {
            let mut stmt = tx.prepare("INSERT INTO images VALUES (?,?,?,?,?,?,?,?,?,?)")?;
            for rev in 0..=case.trace.len() {
                let mut insert = |log: bool, seq: usize, r: &Ticket| {
                    stmt.execute(params![
                        u32::try_from(rev).unwrap(),
                        log,
                        u32::try_from(seq).unwrap(),
                        u32::try_from(r.id).unwrap(),
                        r.tenant,
                        r.open,
                        r.points,
                        r.category,
                        r.assignee,
                        r.secret_note
                    ])
                };
                if rev != 0 {
                    let pairs = churn(&mut source, rev, case.trace.as_bytes()[rev - 1]);
                    writes.push(pairs.len());
                    for (i, (before, after)) in pairs.iter().enumerate() {
                        insert(true, 2 * i, before)?;
                        insert(true, 2 * i + 1, after)?;
                    }
                }
                for (i, row) in source.rows().iter().enumerate() {
                    insert(false, i, row)?;
                }
            }
        }
        tx.commit()?;
        Ok(Self { db, writes })
    }

    fn decode(row: &Row<'_>) -> rusqlite::Result<Ticket> {
        Ok(Ticket {
            id: u64::from(row.get::<_, u32>(3)?),
            tenant: row.get(4)?,
            open: row.get(5)?,
            points: row.get(6)?,
            category: row.get(7)?,
            assignee: row.get(8)?,
            secret_note: row.get(9)?,
        })
    }

    // The SQL view narrows to a necessary condition shared by all subscriptions.
    // The trusted host still applies each complete sealed selection.
    pub(super) fn snapshot(&self, rev: u64, tenant: Option<u32>, filtered: bool) -> Vec<Ticket> {
        let rev = u32::try_from(rev).unwrap();
        let (sql, args) = match (filtered, tenant) {
            (true, Some(_)) => (
                "SELECT * FROM eligible WHERE rev=? AND tenant=?",
                params![rev, tenant],
            ),
            (true, None) => ("SELECT * FROM eligible WHERE rev=?", params![rev]),
            (false, Some(_)) => (
                "SELECT * FROM images WHERE rev=? AND log=0 AND tenant=?",
                params![rev, tenant],
            ),
            (false, None) => ("SELECT * FROM images WHERE rev=? AND log=0", params![rev]),
        };
        self.db
            .prepare_cached(sql)
            .unwrap()
            .query_map(args, Self::decode)
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    pub(super) fn log(&self, rev: u64) -> Vec<(Ticket, Ticket)> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT * FROM images WHERE rev=? AND log=1 ORDER BY seq")
            .unwrap();
        let mut rows = stmt
            .query_map([u32::try_from(rev).unwrap()], Self::decode)
            .unwrap();
        let mut pairs = Vec::with_capacity(self.writes[rev as usize - 1]);
        while let Some(before) = rows.next() {
            let after = rows.next().expect("incomplete pair");
            pairs.push((before.unwrap(), after.unwrap()));
        }
        pairs
    }
}

fn cases(rows: usize, fanout: &[usize], mut visit: impl FnMut(Case<'_>, &str)) {
    use Layout::*;
    for (name, trace) in TRACES {
        for (percent, layouts) in [(6, &[Equal][..]), (12, &[NarrowFirst, WideFirst][..])] {
            let base = Case {
                rows,
                subs: 0,
                trace,
                percent,
                layout: Equal,
                input: Input::Ready,
            };
            let db = Archive::new(base).unwrap();
            for &subs in fanout {
                for &layout in layouts {
                    for input in [Input::Ready, Input::Full(&db), Input::Filtered(&db)] {
                        visit(
                            Case {
                                subs,
                                layout,
                                input,
                                ..base
                            },
                            name,
                        );
                    }
                }
            }
        }
    }
}

pub(crate) fn validate() {
    cases(1000, &[4], |case, _| {
        for strategy in STRATEGIES {
            let cost = replay(case, strategy, Pass::Verify);
            let expected = match strategy {
                Policy::Borrow | Policy::Tenant => 0,
                Policy::Cdc => 12,
                _ if case.layout == Layout::Equal => 5,
                Policy::Mean => 6,
                _ if case.layout == Layout::NarrowFirst => 4,
                _ => 12,
            };
            assert_eq!(cost.log_ticks, expected, "{strategy:?} {:?}", case.layout);
        }
    });
    println!("Host policy: asymmetric grants, input choices and SQLite replay verified");
}

pub(crate) fn run(quick: bool) {
    println!(
        "rows subs layout trace source policy log_ticks switches setup_ms read_ms updates_ms worst_ms total_ms peak_MiB trial_totals_ms"
    );
    let (rows, fanout) = if quick {
        (1000, &[2][..])
    } else {
        (10_000, &[2, 16][..])
    };
    cases(rows, fanout, |case, name| compare(case, name, STRATEGIES));
}
