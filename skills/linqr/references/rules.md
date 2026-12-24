# Find out who a rule change affects

Use when changing a threshold, validating input, or searching for a witness row that separates two filters. Compare rules against the same data; to compare changing data under one rule, see [snapshots](snapshots.md).

## Comparing an alarm threshold change

Enable `linqr`'s `verify` feature for counterexample synthesis (the `except` check uses default features only). Neither sample reading below triggers the new alarm, yet the rules still differ:

```rust
use linqr::prelude::*;
use linqr::verify::Satisfiability;

#[derive(Queryable)]
struct Reading { online: bool, temp_c: i64 }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let current = Reading::rule(|r| r.online && r.temp_c >= 80);
    let proposed = Reading::rule(|r| r.online && r.temp_c >= 75);
    let joining = proposed.except(&current);
    let rows = vec![
        Reading { online: true, temp_c: 80 },
        Reading { online: false, temp_c: 76 },
    ];
    assert!(joining.on(&rows).all()?.is_empty());

    let change = current.compare(&proposed);
    match &change.added {
        Satisfiability::Satisfiable(w) => {
            let witness = w.materialize()?;
            assert!(witness.online && (75..80).contains(&witness.temp_c));
            assert!(!current.matches(&witness)? && proposed.matches(&witness)?);
        }
        Satisfiability::Unsatisfiable => unreachable!("thresholds disagree"),
        Satisfiability::Unknown => unreachable!("decidable fragment"),
    }
    Ok(())
}
```

- Check both directions: `current.except(&proposed)` finds actual rows
  leaving the set, and `change.removed` checks whether any such row is possible
  (equal counts can hide a swap).
- Always match `Satisfiability::{Satisfiable, Unsatisfiable, Unknown}` rather
  than treating `materialize() -> Ok(None)` as proof of equivalence, because
  unsupported expressions (such as arithmetic or `contains`) return `Unknown`.
- Run `verify` / `materialize()` in CI, admin tools, or rule-review workflows
  rather than latency-sensitive hot paths exposed to untrusted input.

## Enforcing vs auditing rules

For named rules, use `#[rules]` on an implementation and give each rule
a stable code. See the [ticket policy](queries.md). For existing rules,
check `linqr-garde` for struct validation and `linqr-cedar` for policy lifting.

- `policy.rule(&finding.code)` borrows the condition for passing that
  check. Handle an unknown code explicitly. Use `rule.failing()` to
  select rows with the same problem under the caller’s existing grant.
- Use `validate` or `triage` to enforce `#[must]` rules.
- Use `audit(&policy)` to report both mandatory violations and warnings.
  Narrow the audit with `policy.only(RuleSeverity::Warn)` for warnings alone.
- Test one row that fails only a warning. It should pass the gate and
  appear in the audit. Keep authorization in the [caller scope](console.md).
