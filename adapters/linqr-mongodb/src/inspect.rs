use super::{mongo_error, PreparedPipeline};
use linqr_store::{ExecutionPlan, PlanStep, StepKind, StorageError};
use mongodb::bson::{doc, Bson, Document};

/// Limit traversal to planner-owned fields. Rejected candidates, operands and
/// the server's echoed command can all contain application data.
fn winning_steps(node: &Document, steps: &mut Vec<PlanStep>) {
    if let Ok(stage) = node.get_str("stage") {
        let kind = match stage {
            "COLLSCAN" => StepKind::Scan,
            "IXSCAN"
            | "DISTINCT_SCAN"
            | "COUNT_SCAN"
            | "IDHACK"
            | "EXPRESS_IXSCAN"
            | "EXPRESS_CLUSTERED_IXSCAN" => StepKind::Index,
            "SORT" => StepKind::Sort,
            _ => StepKind::Other,
        };
        steps.push(PlanStep::new(stage, kind));
    }
    for key in [
        "queryPlanner",
        "winningPlan",
        "queryPlan",
        "inputStage",
        "outerStage",
        "innerStage",
        "$cursor",
    ] {
        if let Ok(child) = node.get_document(key) {
            winning_steps(child, steps);
        }
    }
    for key in ["inputStages", "stages", "shards"] {
        if let Ok(children) = node.get_array(key) {
            for child in children.iter().filter_map(Bson::as_document) {
                if key == "stages" {
                    for stage in [
                        "$sort", "$group", "$lookup", "$limit", "$skip", "$match", "$project",
                        "$unwind",
                    ] {
                        if child.contains_key(stage) {
                            steps.push(PlanStep::new(
                                stage,
                                if stage == "$sort" {
                                    StepKind::Sort
                                } else {
                                    StepKind::Other
                                },
                            ));
                        }
                    }
                }
                winning_steps(child, steps);
            }
        }
    }
    if let Ok(shards) = node.get_document("shards") {
        for child in shards.values().filter_map(Bson::as_document) {
            winning_steps(child, steps);
        }
    }
}

pub(crate) async fn explain_async(
    db: &mongodb::Database,
    coll_name: &str,
    prepared: PreparedPipeline,
    logical: String,
) -> Result<ExecutionPlan, StorageError> {
    let aggregate = doc! {
        "aggregate": coll_name,
        "pipeline": prepared.pipeline,
        "cursor": {},
        "collation": { "locale": "simple" },
    };
    let command = doc! { "explain": aggregate, "verbosity": "queryPlanner" };
    let report = db.run_command(command).await.map_err(mongo_error)?;
    let mut steps = Vec::new();
    winning_steps(&report, &mut steps);
    Ok(ExecutionPlan {
        engine: "MongoDB",
        logical,
        cache_hit: prepared.cache_hit,
        steps,
    })
}

#[cfg(feature = "sync")]
pub(crate) fn explain_sync(
    db: &mongodb::sync::Database,
    coll_name: &str,
    prepared: PreparedPipeline,
    logical: String,
) -> Result<ExecutionPlan, StorageError> {
    let aggregate = doc! {
        "aggregate": coll_name,
        "pipeline": prepared.pipeline,
        "cursor": {},
        "collation": { "locale": "simple" },
    };
    let command = doc! { "explain": aggregate, "verbosity": "queryPlanner" };
    let db = db.clone();
    let report = super::off_runtime(move || db.run_command(command).run()).map_err(mongo_error)?;
    let mut steps = Vec::new();
    winning_steps(&report, &mut steps);
    Ok(ExecutionPlan {
        engine: "MongoDB",
        logical,
        cache_hit: prepared.cache_hit,
        steps,
    })
}

#[test]
fn ignores_candidates_and_user_data() {
    let report = doc! {
        "stages": [
            { "$cursor": { "queryPlanner": {
                "winningPlan": { "queryPlan": { "stage": "FETCH", "inputStage": { "stage": "IXSCAN" } } },
                "rejectedPlans": [ { "stage": "COLLSCAN" } ]
            }}},
            { "$sort": { "stage": "PRIVATE" } }
        ],
        "command": { "stage": "PRIVATE" },
    };
    let mut steps = Vec::new();
    winning_steps(&report, &mut steps);
    assert_eq!(
        steps
            .iter()
            .map(|step| step.operation.as_str())
            .collect::<Vec<_>>(),
        ["FETCH", "IXSCAN", "$sort"]
    );
}
