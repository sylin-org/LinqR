//! Boundary checks for a real store prefix and a bounded local residual.
//! All scenarios run on the same five products, without reseeding on retry.
use super::*;
use linqr::guard::{GuardedError, Permit};
use linqr::{Monitor, PageError, Progress, ScopeExt};

pub(super) struct Budgeted<'a, F>(pub &'a F, pub usize);

pub(super) fn certify_budgeted(
    contract: Result<(), StorageError>,
    driver: &impl ConformanceTarget,
    max_candidates: usize,
) -> Result<TckReport, String> {
    contract.map_err(|e| format!("{} local completion: {e}", driver.name()))?;
    let mut report = certify(driver)?;
    report.local_budget = Some(max_candidates);
    Ok(report)
}

// Only products 1 and 4 match. The last product belongs to another tenant
// and must never reach the decoder. Prices are stored with their sign reversed.
pub(super) fn products() -> Vec<Product> {
    let mut rows = tck_seed_dataset();
    for (p, price) in rows.iter_mut().zip([-2, 0, 0, -4, -99]) {
        if p.available {
            p.tenant_id = PRIVATE_TENANT;
        }
        p.price = price;
    }
    rows
}

fn require(condition: bool, why: &'static str) -> Result<(), StorageError> {
    if condition {
        Ok(())
    } else {
        Err(StorageError::engine(why))
    }
}

fn decode_price(field: FieldId, value: Scalar) -> Result<Scalar, StorageError> {
    match (field, value) {
        (Product::F_PRICE, Scalar::I64(n @ (-4 | -2 | 0))) => Ok(Scalar::I64(-n)),
        _ => Err(StorageError::value(
            "unexpected or unauthorized opaque input",
        )),
    }
}

fn check_split(plan: &ExecutionPlan, progress: Progress) -> Result<(), StorageError> {
    mutants::check_scope(plan).map_err(StorageError::engine)?;
    let mut steps = plan
        .steps
        .iter()
        .filter(|s| matches!(s.kind, StepKind::StorePrefix | StepKind::LocalResidual));
    let (Some(prefix), Some(residual), None) = (steps.next(), steps.next(), steps.next()) else {
        return Err(StorageError::engine(
            "expected a single prefix and residual",
        ));
    };
    let has = |step: &PlanStep, token: &str| step.operation.split_whitespace().any(|s| s == token);
    require(
        prefix.kind == StepKind::StorePrefix
            && has(prefix, "filter=true")
            && has(prefix, "order=1")
            && has(prefix, "fields=2"),
        "expected an ordered, filtered prefix projecting only name and id",
    )?;
    require(
        residual.kind == StepKind::LocalResidual
            && has(residual, "max_candidates=4")
            && !plan.to_string().contains("RTX*"),
        "wrong residual allowance or exposed binding",
    )?;
    require(
        progress.seen == Some(4) && progress.yielded == 2 && progress.is_finished(),
        "expected four candidates and two delivered rows",
    )
}

// Change one observed fact at a time, just as for a leaking native explanation.
fn certify_split(plan: ExecutionPlan, progress: Progress) -> Result<(), StorageError> {
    check_split(&plan, progress)?;
    for kind in [StepKind::StorePrefix, StepKind::LocalResidual] {
        let mut broken = plan.clone();
        broken.steps.retain(|s| s.kind != kind);
        require(
            check_split(&broken, progress).is_err(),
            "missing split step went undetected",
        )?;
    }
    let mut wrong = progress;
    wrong.seen = Some(progress.yielded);
    require(
        check_split(&plan, wrong).is_err(),
        "counting only matching rows went undetected",
    )?;
    let mut wrong = plan;
    for step in &mut wrong.steps {
        if step.kind == StepKind::LocalResidual {
            step.operation = step
                .operation
                .replace("max_candidates=4", "max_candidates=40");
        }
    }
    require(
        check_split(&wrong, progress).is_err(),
        "wrong explained allowance went undetected",
    )
}

// As in store_contract!, the only timing difference is the await at each terminal.
macro_rules! local_contract {
    ($source:ident $(, $wait:ident)?) => {{
        macro_rules! run {
            ($call:expr) => { ($call)$(.$wait)? };
        }
        let scope = Product::rule(|p| p.tenant_id == PRIVATE_TENANT);
        let scoped = (&$source).under(&scope);
        let plan = Product::plan()
            .query(|p| p.name.matches_pattern("RTX*", None))
            .order_by(|p| p.id)
            .select(|p| p.id);
        let zero = scoped.locally(0);
        require(run!((&zero).count())? == 4, "native count consumed a local allowance")?;
        // An engine may support the pattern itself. In that case make the
        // name opaque so the same boundary cases still exercise a real split.
        let native = match run!(plan.on(&scoped).all()) {
            Err(StorageError::Unsupported(_)) => false,
            Ok(ids) if ids == [1, 4] => true,
            _ => return Err(StorageError::engine("unexpected native wildcard result")),
        };
        if native {
            let explanation = run!(plan.on(&zero).explain())?;
            require(!explanation.steps.iter().any(|step| matches!(
                step.kind, StepKind::StorePrefix | StepKind::LocalResidual
            )) && run!(plan.on(&zero).all())? == [1, 4],
                "a native wildcard must not need a local allowance")?;
        } else {
            let sealed = (&$source).scoped(|p| p.name.matches_pattern("RTX*", None)).locally(5);
            require(matches!(run!((&sealed).count()), Err(StorageError::Unsupported(_))),
                "an unsupported mandatory filter cannot run in the residual")?;
        }
        let bounded = |limit| {
            let table = scoped.locally(limit);
            if native { table.opaque(&[Product::F_NAME]) } else { table }
        };
        require(matches!(run!(plan.on(&bounded(0)).all()), Err(StorageError::Unsupported(_))),
            "zero allowance admitted a candidate")?;
        let empty = (&$source).scoped(|p| p.id == 0).locally(0).opaque(&[Product::F_NAME]);
        require(run!(plan.on(&empty).all())?.is_empty(), "empty prefix exceeded a zero allowance")?;
        let exact = bounded(4);
        let detail = run!(plan.on(&exact).explain())?;
        let (ids, report) = run!(plan.on(&exact).measure().all())?;
        require(ids == [1, 4], "wrong ordered local result")?;
        certify_split(detail, report.progress)?;
        let (count, count_report) = run!(plan.on(&exact).measure().count())?;
        require((count, count_report.progress.seen, count_report.progress.yielded) == (2, Some(4), 1),
            "count must see four candidates and yield a single answer")?;
        let window = Product::plan().query(q!(|p| p.name.matches_pattern("RTX*", None)))
            .order_by(q!(|p| p.id)).skip(1).take(1).select(q!(|p| p.id));
        require(run!(window.on(&exact).all())? == [4], "result window moved ahead of the wildcard")?;
        let inherited = Product::plan().order_by(|p| p.id).take(2)
            .query(|p| p.name.matches_pattern("RTX*", None)).select(|p| p.available);
        require(run!(inherited.on(&exact).all())? == [true],
            "a local filter crossed the preceding window")?;
        let after = run!(inherited.on(&exact).explain())?;
        require(after.steps.iter().any(|s| s.kind == StepKind::StorePrefix
                && s.operation.split_whitespace().any(|t| t == "fields=2")),
            "the residual requested a redundant inherited sort key")?;

        let first = bounded(1);
        require(run!(plan.on(&first).first())? == Some(1), "first read past its witness")?;
        require(run!(plan.on(&first).exists())?, "exists read past its witness")?;

        let events = Mutex::new(Vec::new());
        let observe = || Monitor::new()
            .on_cancel(|p| events.lock().unwrap().push(("cancel", p.seen, p.yielded)))
            .on_error(|_, p| events.lock().unwrap().push(("error", p.seen, p.yielded)))
            .on_finish(|r| events.lock().unwrap().push(("finish", r.progress.seen, r.progress.yielded)));
        let short = bounded(3);
        require(matches!(run!(plan.on(&short).count()), Err(StorageError::Unsupported(_))),
            "count returned a partial answer on overflow")?;
        {
            let mut rows = plan.on(&short).observe(observe()).stream();
            require(run!(rows.next()).map_err(StorageError::engine)? == Some(1),
                "first match was buffered until overflow")?;
        }
        require(*events.lock().unwrap() == [("cancel", Some(1), 1)],
            "dropping a split cursor must cancel it after one candidate")?;
        events.lock().unwrap().clear();
        {
            let mut rows = plan.on(&short).observe(observe()).stream();
            require(run!(rows.next()).map_err(StorageError::engine)? == Some(1),
                "fresh read after cancellation lost its first row")?;
            require(matches!(run!(rows.next()), Err(PageError::Source(StorageError::Unsupported(_))))
                && rows.is_closed() && rows.report().is_none()
                && rows.progress().seen == Some(4) && rows.position() == 1
                && matches!(run!(rows.next()), Err(PageError::Closed)),
                "the fourth candidate must fail and close the cursor after one delivery")?;
        }
        require(*events.lock().unwrap() == [("error", Some(4), 1)],
            "overflow must report one failure with the probe and prior delivery")?;
        {
            let mut rows = plan.on(&exact).with_total().stream();
            require(run!(rows.pull(3)).map_err(StorageError::engine)? == Some(vec![1, 4])
                && rows.total() == Some(2) && rows.progress().seen == Some(4),
                "exact total must count outputs and preserve candidate progress")?;
        }

        // Restore prices before filtering, aggregating or sorting. A decoder
        // that sees the fifth row also detects a scope applied after transfer.
        let restore = $source.locally(4).opaque(&[Product::F_PRICE]).decode_with(decode_price);
        let prices = (&restore).under(&scope);
        let permit = Permit::from(scope.clone());
        let permitted = (&restore).under(&permit);
        let positive = Product::plan().query(|p| p.price > 0)
            .order_by(|p| (p.price.desc(), p.id)).select(|p| p.id);
        require(run!(positive.on(&prices).all())? == [4, 1]
            && run!(positive.on(&permitted).all()).map_err(StorageError::engine)? == [4, 1],
            "opaque values or row scopes changed the result")?;
        let grouped = Product::plan().group_by(|p| p.price)
            .select(|g| (g.key(), g.count())).order_by(|r| r.0);
        require(run!(grouped.on(&prices).all())? == [(0, 2), (2, 1), (4, 1)],
            "grouping used stored prices")?;
        let page = run!(positive.on(&prices).seek_after(None, 1)).map_err(StorageError::engine)?;
        let next = run!(positive.on(&prices).seek_after(page.next_cursor.as_ref(), 1))
            .map_err(StorageError::engine)?;
        require(page.items == [4] && page.has_more && next.items == [1] && !next.has_more,
            "a seek did not resume in decoded order")?;
        let invalid = scoped.locally(4).opaque(&[Product::F_PRICE]).decode_with(|_, _| Ok(Scalar::Null));
        require(matches!(run!(positive.on(&invalid).count()), Err(StorageError::Value(_))),
            "decoder returned a null non-nullable price")?;
        let guarded = Product::plan().query(q!(|p| p.name.matches_pattern("RTX*", None)
            && 8 / p.price > 1));
        let reversed = Product::plan().query(q!(|p| 8 / p.price > 1
            && p.name.matches_pattern("RTX*", None)));
        let (sum, report) = run!(guarded.on(&prices).measure().sum(|p| p.price))?;
        require((sum, report.progress.seen) == (6, Some(4)),
            "a guard must precede checked arithmetic")?;
        require(matches!(run!(reversed.on(&prices).count()),
            Err(StorageError::Eval(EvalError::DivisionByZero))),
            "a later filter hid the first evaluation error")?;
        let forbidden = $source.locally(5).opaque(&[Product::F_TENANT_ID]);
        require(matches!(run!((&forbidden).under(&scope).count()), Err(StorageError::Unsupported(_)))
            && matches!(run!((&forbidden).under(&permit).take(1).count()),
                Err(GuardedError::Source(StorageError::Unsupported(_)))),
            "a mandatory predicate on an opaque field must be refused")?;
        Ok(())
    }};
}

pub(super) fn check_sync<D>(source: Dataset<'_, D, Product>) -> Result<(), StorageError>
where
    D: SplitDriver + SyncDriver<Explanation = Result<ExecutionPlan, StorageError>>,
{
    local_contract!(source)
}

pub(super) async fn check_async<D>(source: Dataset<'static, D, Product>) -> Result<(), StorageError>
where
    D: SplitDriver + AsyncDriver<'static, Explanation = ExplainFuture<'static>> + 'static,
{
    local_contract!(source, await)
}
