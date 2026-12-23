# Find out who a rule change affects

**Use when** the application changes a threshold, validates input or
needs an example that distinguishes two filters. Compare the rules on
the same data. To compare different observations under the same rule,
use [snapshots](snapshots.md).

## Would lowering an alarm threshold wake anyone up?

Use `linqr` with `verify` for the counterexample. The first check uses
only the default features. Neither device in the sample would start
raising an alarm, yet the change matters.

```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Reading { online: bool, temp_c: i64 }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let current = Reading::filter(|r| r.online && r.temp_c >= 80);
    let proposed = Reading::filter(|r| r.online && r.temp_c >= 75);
    let joining = proposed.except(&current);
    let rows = vec![
        Reading { online: true, temp_c: 80 },
        Reading { online: false, temp_c: 76 },
    ];
    assert!(rows.apply(&joining).run()?.is_empty());

    let change = current.compare(&proposed);
    let witness = change.added.materialize()?.expect("thresholds disagree");
    assert!(witness.online && (75..80).contains(&witness.temp_c));
    assert!(!current.matches(&witness)? && proposed.matches(&witness)?);
    Ok(())
}
```

- Check both directions. `current.except(&proposed)` finds actual rows
  leaving the set. `change.removed` asks if any such row is possible.
  Equal totals can hide a swap.
- Replay generated witnesses against both filters. Keep a boundary case
  in a regression test. When `materialize()` yields `None`, distinguish
  `Unsatisfiable` in the modeled domain from `Unknown`. The latter
  leaves the question open.

## Should a violation block the operation?

For named rules, use `#[rules]` on an implementation and give each rule
a stable code. See the [ticket policy](queries.md). For existing rules,
check `linqr-garde` for struct validation and `linqr-cedar` for policy lifting.

- Use `validate` or `triage` to enforce `#[must]` rules.
- Use `audit(&policy)` to report both mandatory violations and warnings.
  Narrow the audit with `policy.only(RuleSeverity::Warn)` for warnings alone.
- Test one row that fails only a warning. It should pass the gate and
  appear in the audit. Keep authorization in the [caller scope](console.md).
