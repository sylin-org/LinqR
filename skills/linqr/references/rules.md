# Find out who a rule change affects

Use when changing a threshold, validating input, or searching for a witness row that separates two filters. Compare rules against the same data. For changing data under one rule, see [snapshots](snapshots.md).

## Comparing an alarm threshold change

With default features, `except` finds readings that would start triggering the alarm.
The 80°C reading already qualifies and the 76°C sensor is offline. Enable `verify`
to generate a reading that would qualify only under the new threshold.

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
    assert!(rows.query(joining.test()).all()?.is_empty());

    match joining.is_satisfiable() {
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

- Reverse the operands for departures. Run `current.except(&proposed)` on
  the readings or ask `is_satisfiable()` about the same rule.
- Check the verdict. `materialize()` returns `Ok(None)` for both
  `Unsatisfiable` and `Unknown`. Arithmetic and `contains` can produce `Unknown`.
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
