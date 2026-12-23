//! What the planner decided for each policy statement, and why (ADR 0168).
//!
//! The trace is returned beside the plan. It is never part of the plan or its hash.

use serde_json::{Value, json};
use voom_policy::compiled::{
    CompiledAndCondition, CompiledConditionalOperation, CompiledCountCondition,
    CompiledExistsCondition, CompiledFieldComparisonCondition, CompiledFieldExistsCondition,
    CompiledFieldPathValue, CompiledNotCondition, CompiledOrCondition, CompiledRulesOperation,
};
use voom_policy::{
    CompiledCondition, CompiledOperation, CompiledRule, CompiledRunIf, CompiledValue,
    MediaSnapshotInput, RuleMatchMode, TrackTarget,
};

use super::remux::{self, SnapshotFact, SnapshotStreamFact};
use super::{
    ConditionEval, SnapshotFieldValue, evaluate_condition, insufficient_facts_reason,
    operation_kind, operation_payload, snapshot_field,
};
use crate::{NodeStatus, PlanNode, TargetRef};

/// The decision for one policy statement and one file.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct PolicyDecision {
    pub target: TargetRef,
    /// Where the statement stands in its phase, for example `operations[1].operations[0]`.
    pub location: String,
    pub kind: String,
    /// The statement as compiled.
    pub statement: Value,
    /// Every condition the statement depended on, outermost first.
    pub conditions: Vec<DecisionCondition>,
    pub outcome: DecisionOutcome,
    pub reason: String,
    /// The operation with profile and defaults applied; absent for a skipped statement.
    pub settings: Option<Value>,
    pub node_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionOutcome {
    Run,
    AlreadyCompliant,
    Blocked,
    Skipped,
}

impl DecisionOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::AlreadyCompliant => "already_compliant",
            Self::Blocked => "blocked",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct DecisionCondition {
    pub source: ConditionSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    #[serde(flatten)]
    pub trace: ConditionTrace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionSource {
    RunIf,
    SkipIf,
    When,
    Rule,
}

/// A condition, its result, and the values it saw. `and`, `or` and `not` list their parts.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ConditionTrace {
    pub condition: Value,
    pub result: ConditionEval,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seen: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Self>,
}

impl DecisionCondition {
    /// The gate the coordinator resolved from what the named phase did.
    #[must_use]
    pub fn run_if(gate: &CompiledRunIf, phase_outcome: Option<&str>, admitted: bool) -> Self {
        let mut condition = json!({"type": "run_if"});
        condition["gate"] = json!(gate);
        Self {
            source: ConditionSource::RunIf,
            rule: None,
            trace: ConditionTrace {
                condition,
                result: ConditionEval::from_bool(admitted),
                seen: Some(json!({ gate.phase.as_str(): phase_outcome })),
                parts: Vec::new(),
            },
        }
    }

    pub(super) fn skip_if(condition: &CompiledCondition, snapshot: &MediaSnapshotInput) -> Self {
        Self {
            source: ConditionSource::SkipIf,
            rule: None,
            trace: trace(condition, snapshot),
        }
    }
}

/// The decisions for a phase whose `run_if` gate did not admit the file.
#[must_use]
pub fn gated_out_decisions(
    operations: &[CompiledOperation],
    target: &TargetRef,
    gate: &DecisionCondition,
) -> Vec<PolicyDecision> {
    let conditions = std::slice::from_ref(gate);
    operations
        .iter()
        .enumerate()
        .map(|(index, operation)| PolicyDecision {
            reason: "the phase's run_if condition did not match".to_owned(),
            ..undecided(
                target,
                format!("operations[{index}]"),
                operation,
                conditions,
            )
        })
        .collect()
}

fn undecided(
    target: &TargetRef,
    location: String,
    operation: &CompiledOperation,
    conditions: &[DecisionCondition],
) -> PolicyDecision {
    PolicyDecision {
        target: target.clone(),
        location,
        kind: operation_kind(operation).as_str().to_owned(),
        statement: operation_payload(operation),
        conditions: conditions.to_vec(),
        outcome: DecisionOutcome::Skipped,
        reason: String::new(),
        settings: None,
        node_id: None,
    }
}

/// Collects decisions, or nothing when the caller did not ask for them.
#[derive(Debug, Default)]
pub(super) struct DecisionLog {
    decisions: Option<Vec<PolicyDecision>>,
}

/// The position of a statement's decision; absent when decisions are not collected.
pub(super) type Statement = Option<usize>;

impl DecisionLog {
    pub(super) fn recording() -> Self {
        Self {
            decisions: Some(Vec::new()),
        }
    }

    pub(super) const fn is_recording(&self) -> bool {
        self.decisions.is_some()
    }

    pub(super) fn into_decisions(self) -> Vec<PolicyDecision> {
        self.decisions.unwrap_or_default()
    }

    fn statement(
        &mut self,
        snapshot: &MediaSnapshotInput,
        location: String,
        operation: &CompiledOperation,
        conditions: &[DecisionCondition],
        reason: &str,
    ) -> Statement {
        let decisions = self.decisions.as_mut()?;
        decisions.push(PolicyDecision {
            reason: reason.to_owned(),
            ..undecided(&snapshot.target, location, operation, conditions)
        });
        Some(decisions.len() - 1)
    }

    /// Take the outcome from the node the statements led to.
    pub(super) fn resolve(&mut self, statements: &[Statement], node: &PlanNode) {
        let Some(decisions) = self.decisions.as_mut() else {
            return;
        };
        for index in statements.iter().flatten() {
            let Some(decision) = decisions.get_mut(*index) else {
                continue;
            };
            decision.outcome = match node.status {
                NodeStatus::Planned => DecisionOutcome::Run,
                NodeStatus::NoOp => DecisionOutcome::AlreadyCompliant,
                NodeStatus::Blocked => DecisionOutcome::Blocked,
            };
            decision.reason.clone_from(&node.status_reason);
            decision.settings = Some(node.operation_payload.clone());
            decision.node_id = Some(node.node_id.clone());
        }
    }
}

/// A statement that applies to the file, or that is blocked because a condition is unknown.
pub(super) struct SnapshotOperation<'a> {
    pub(super) statement: Statement,
    pub(super) operation: &'a CompiledOperation,
    pub(super) blocked: Option<String>,
}

/// Walks a phase's statements for one file and evaluates the conditions around them.
pub(super) struct StatementWalk<'a, 's> {
    snapshot: &'s MediaSnapshotInput,
    log: &'s mut DecisionLog,
    conditions: Vec<DecisionCondition>,
    operations: Vec<SnapshotOperation<'a>>,
}

impl<'a, 's> StatementWalk<'a, 's> {
    pub(super) fn new(
        snapshot: &'s MediaSnapshotInput,
        log: &'s mut DecisionLog,
        conditions: Vec<DecisionCondition>,
    ) -> Self {
        Self {
            snapshot,
            log,
            conditions,
            operations: Vec::new(),
        }
    }

    pub(super) fn finish(self) -> Vec<SnapshotOperation<'a>> {
        self.operations
    }

    pub(super) fn apply(&mut self, operations: &'a [CompiledOperation], path: &str) {
        for (index, operation) in operations.iter().enumerate() {
            let location = format!("{path}[{index}]");
            match operation {
                CompiledOperation::Conditional(CompiledConditionalOperation {
                    condition,
                    operations,
                }) => {
                    self.conditional(
                        (ConditionSource::When, None),
                        condition,
                        operations,
                        &format!("{location}.operations"),
                    );
                }
                CompiledOperation::Rules(CompiledRulesOperation { mode, rules }) => {
                    self.rules(*mode, rules, &location);
                }
                operation => self.push(operation, location, None),
            }
        }
    }

    fn rules(&mut self, mode: RuleMatchMode, rules: &'a [CompiledRule], location: &str) {
        let mut decided_by: Option<&str> = None;
        for (index, rule) in rules.iter().enumerate() {
            let path = format!("{location}.rules[{index}].operations");
            if let Some(earlier) = decided_by {
                self.skip(
                    &rule.operations,
                    &path,
                    &format!("the earlier rule `{earlier}` decided this block"),
                );
                continue;
            }
            let result = match &rule.condition {
                None => {
                    self.apply(&rule.operations, &path);
                    ConditionEval::Matched
                }
                Some(condition) => self.conditional(
                    (ConditionSource::Rule, Some(&rule.name)),
                    condition,
                    &rule.operations,
                    &path,
                ),
            };
            if mode == RuleMatchMode::First && result != ConditionEval::NotMatched {
                decided_by = Some(&rule.name);
            }
        }
    }

    fn conditional(
        &mut self,
        (source, rule): (ConditionSource, Option<&str>),
        condition: &CompiledCondition,
        operations: &'a [CompiledOperation],
        path: &str,
    ) -> ConditionEval {
        if self.log.is_recording() {
            self.conditions.push(DecisionCondition {
                source,
                rule: rule.map(str::to_owned),
                trace: trace(condition, self.snapshot),
            });
        }
        let result = evaluate_condition(condition, self.snapshot);
        match result {
            ConditionEval::Matched => self.apply(operations, path),
            ConditionEval::NotMatched => self.skip(operations, path, "the condition did not match"),
            ConditionEval::Unknown => {
                let reason = insufficient_facts_reason(Some(condition), self.snapshot);
                self.block(operations, path, &reason);
            }
        }
        if self.log.is_recording() {
            self.conditions.pop();
        }
        result
    }

    pub(super) fn skip(&mut self, operations: &[CompiledOperation], path: &str, reason: &str) {
        for (index, operation) in operations.iter().enumerate() {
            self.log.statement(
                self.snapshot,
                format!("{path}[{index}]"),
                operation,
                &self.conditions,
                reason,
            );
        }
    }

    pub(super) fn block(&mut self, operations: &'a [CompiledOperation], path: &str, reason: &str) {
        for (index, operation) in operations.iter().enumerate() {
            self.push(
                operation,
                format!("{path}[{index}]"),
                Some(reason.to_owned()),
            );
        }
    }

    fn push(
        &mut self,
        operation: &'a CompiledOperation,
        location: String,
        blocked: Option<String>,
    ) {
        let statement =
            self.log
                .statement(self.snapshot, location, operation, &self.conditions, "");
        self.operations.push(SnapshotOperation {
            statement,
            operation,
            blocked,
        });
    }
}

/// Evaluate every part of a condition, also those the plan did not need, with the values seen.
fn trace(condition: &CompiledCondition, snapshot: &MediaSnapshotInput) -> ConditionTrace {
    let parts: &[CompiledCondition] = match condition {
        CompiledCondition::And(CompiledAndCondition { conditions })
        | CompiledCondition::Or(CompiledOrCondition { conditions }) => conditions,
        CompiledCondition::Not(CompiledNotCondition { inner }) => std::slice::from_ref(inner),
        _ => &[],
    };
    let described = match condition {
        CompiledCondition::And(_) => json!({"type": "and"}),
        CompiledCondition::Or(_) => json!({"type": "or"}),
        CompiledCondition::Not(_) => json!({"type": "not"}),
        leaf => json!(leaf),
    };
    ConditionTrace {
        condition: described,
        result: evaluate_condition(condition, snapshot),
        seen: values_seen(condition, snapshot),
        parts: parts.iter().map(|part| trace(part, snapshot)).collect(),
    }
}

fn values_seen(condition: &CompiledCondition, snapshot: &MediaSnapshotInput) -> Option<Value> {
    match condition {
        CompiledCondition::FieldComparison(CompiledFieldComparisonCondition {
            path,
            value,
            ..
        }) => {
            let mut seen = json!({ path.join("."): field_value(path, snapshot) });
            if let CompiledValue::FieldPath(CompiledFieldPathValue { path }) = value {
                seen[path.join(".")] = field_value(path, snapshot);
            }
            Some(seen)
        }
        CompiledCondition::FieldExists(CompiledFieldExistsCondition { path }) => {
            Some(json!({ path.join("."): field_value(path, snapshot) }))
        }
        CompiledCondition::Exists(CompiledExistsCondition { target, .. })
        | CompiledCondition::Count(CompiledCountCondition { target, .. }) => {
            Some(tracks_seen(*target, snapshot))
        }
        CompiledCondition::Predicate(_)
        | CompiledCondition::Not(_)
        | CompiledCondition::And(_)
        | CompiledCondition::Or(_) => None,
    }
}

fn field_value(path: &[String], snapshot: &MediaSnapshotInput) -> Value {
    match snapshot_field(path, snapshot) {
        None => Value::Null,
        Some(SnapshotFieldValue::String(value)) => json!(value),
        Some(SnapshotFieldValue::Number(value)) => json!(value),
        Some(SnapshotFieldValue::Ratio(value)) => json!(value.to_string()),
        Some(SnapshotFieldValue::Boolean(value)) => json!(value),
    }
}

/// The tracks of one kind, or null when the scan facts do not describe the tracks.
fn tracks_seen(target: TrackTarget, snapshot: &MediaSnapshotInput) -> Value {
    let tracks = remux::stream_facts(snapshot).ok().map(|facts| {
        facts
            .iter()
            .filter(|fact| fact.kind == target)
            .map(track_value)
            .collect::<Vec<_>>()
    });
    json!({ "tracks": tracks })
}

fn track_value(fact: &SnapshotStreamFact) -> Value {
    json!({
        "index": fact.provider_stream_index,
        "codec": fact.codec_name,
        "language": known(&fact.language),
        "channels": fact.channels,
        "title": fact.title,
        "commentary": known(&fact.commentary),
        "default": known(&fact.is_default),
        "forced": known(&fact.is_forced),
    })
}

const fn known<T>(fact: &SnapshotFact<T>) -> Option<&T> {
    match fact {
        SnapshotFact::Value(value) => Some(value),
        SnapshotFact::Missing | SnapshotFact::Malformed => None,
    }
}

#[cfg(test)]
#[path = "decisions_test.rs"]
mod tests;
