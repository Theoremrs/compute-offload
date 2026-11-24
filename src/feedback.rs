//! Quality feedback into calibration.
//!
//! The `IsotonicCalibrator` exists but nothing feeds it from execution. This
//! module closes that loop: every verified operation becomes a
//! [`CalibrationSample`], a [`recalibrate`] refits the calibrator and versions
//! it, and the versioned router stamps that version onto every decision. The
//! router self-improves from receipts, with auditable isotonic math rather than
//! a trained black box.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::executors::ExecutionReceipt;
use crate::{CalibrationSample, CascadeRouter, CostWeights, ExecutorKind, IsotonicCalibrator};

/// Ground-truth feedback; confidence alone is never an observed success.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Failure,
}

/// Portable calibration seam. A host can supply its authoritative implementation.
pub trait Calibrator: Send + Sync {
    fn fitness(&self, executor: &ExecutorKind, raw_confidence: f64) -> f64;
    fn observe(&mut self, executor: &ExecutorKind, raw_confidence: f64, outcome: Outcome);
}

/// Standalone calibration retains the existing isotonic feedback behavior,
/// separately keyed by executor identity and version.
#[derive(Clone, Debug, Default)]
pub struct DefaultCalibrator {
    samples: std::collections::BTreeMap<String, Vec<CalibrationSample>>,
}
impl Calibrator for DefaultCalibrator {
    fn fitness(&self, executor: &ExecutorKind, raw_confidence: f64) -> f64 {
        if !raw_confidence.is_finite() {
            return 0.0;
        }
        let key = serde_json::to_string(executor).expect("executor serializes");
        self.samples
            .get(&key)
            .map(|samples| IsotonicCalibrator::fit(samples).predict(raw_confidence))
            .unwrap_or_else(|| raw_confidence.clamp(0.0, 1.0))
    }
    fn observe(&mut self, executor: &ExecutorKind, raw_confidence: f64, outcome: Outcome) {
        if !raw_confidence.is_finite() {
            return;
        }
        let key = serde_json::to_string(executor).expect("executor serializes");
        self.samples
            .entry(key)
            .or_default()
            .push(CalibrationSample {
                raw_score: raw_confidence.clamp(0.0, 1.0),
                observed_success: outcome == Outcome::Success,
                weight: 1.0,
            });
    }
}

/// Every invocation retains its calibration identity, including unlabelled runs.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LearnedFeedback {
    pub operation_id: String,
    pub executor_id: String,
    pub executor_version: String,
    pub raw_confidence: f64,
    pub outcome: Option<Outcome>,
}

pub fn observe_learned_feedback(calibrator: &mut dyn Calibrator, samples: &[LearnedFeedback]) {
    for sample in samples {
        if let Some(outcome) = sample.outcome {
            calibrator.observe(
                &ExecutorKind::Learned {
                    executor_id: sample.executor_id.clone(),
                    version: sample.executor_version.clone(),
                },
                sample.raw_confidence,
                outcome,
            );
        }
    }
}

fn default_weight() -> f64 {
    1.0
}

/// The caller's ground-truth signal for one operation: the model's raw
/// confidence and whether the result actually succeeded (a verification receipt
/// passed, a human accepted, a test went green).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ObservedOutcome {
    pub operation_id: String,
    pub raw_confidence: f64,
    pub success: bool,
    #[serde(default = "default_weight")]
    pub weight: f64,
}

/// Build calibration samples from execution receipts and the caller's observed
/// outcomes. Only operations that a model actually executed contribute a sample;
/// the receipts scope the outcomes to real model runs.
pub fn samples_from_receipts(
    receipts: &[ExecutionReceipt],
    outcomes: &[ObservedOutcome],
) -> Vec<CalibrationSample> {
    let model_operations: BTreeSet<&str> = receipts
        .iter()
        .filter(|receipt| {
            !crate::costs::is_uncalibrated_speech(receipt)
                && matches!(
                    receipt.executor,
                    ExecutorKind::CheapModel
                        | ExecutorKind::ExpensiveModel
                        | ExecutorKind::Learned { .. }
                )
        })
        .map(|receipt| receipt.operation_id.as_str())
        .collect();

    outcomes
        .iter()
        .filter(|outcome| model_operations.contains(outcome.operation_id.as_str()))
        .map(|outcome| CalibrationSample {
            raw_score: outcome.raw_confidence,
            observed_success: outcome.success,
            weight: if outcome.weight > 0.0 {
                outcome.weight
            } else {
                1.0
            },
        })
        .collect()
}

/// A versioned recalibration: the refit isotonic calibrator plus the new version
/// and the number of samples it was fit on. This is the maintenance record.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Recalibration {
    pub version: u64,
    pub sample_count: usize,
    pub calibrator: IsotonicCalibrator,
}

/// Refit the calibrator from accumulated samples and bump the version.
pub fn recalibrate(previous_version: u64, samples: &[CalibrationSample]) -> Recalibration {
    Recalibration {
        version: previous_version + 1,
        sample_count: samples.iter().filter(|sample| sample.is_usable()).count(),
        calibrator: IsotonicCalibrator::fit(samples),
    }
}

/// Build a cascade router that consumes the recalibrated, versioned calibrator.
/// The version rides every [`crate::CascadeDecision`] the router produces.
pub fn router_from_recalibration(
    recalibration: &Recalibration,
    weights: CostWeights,
) -> CascadeRouter {
    CascadeRouter {
        calibrator: recalibration.calibrator.clone(),
        weights,
        calibrator_version: recalibration.version,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CostEstimate, ModelCandidate, Operation, OperationKind};
    use serde_json::json;

    fn model_receipt(
        operation_id: &str,
        model_id: &str,
        executor: ExecutorKind,
    ) -> ExecutionReceipt {
        let op = Operation::new(operation_id, OperationKind::NeuralSynthesis);
        ExecutionReceipt::finalize_with_model(
            &op,
            executor,
            Some(model_id.to_string()),
            CostEstimate::default(),
            json!({}),
        )
    }

    fn candidate(model_id: &str, raw_confidence: f64, prompt_tokens: f64) -> ModelCandidate {
        ModelCandidate {
            model_id: model_id.to_string(),
            raw_confidence,
            cost: CostEstimate {
                prompt_tokens,
                quality: raw_confidence,
                ..CostEstimate::default()
            },
        }
    }

    #[test]
    fn recalibration_escalates_where_raw_confidence_was_overconfident() {
        // History: the cheap model's raw 0.8 confidence actually succeeded only
        // 40% of the time (2 of 5); the expensive model's 0.95 always succeeded.
        let mut receipts = Vec::new();
        let mut outcomes = Vec::new();
        for i in 0..5 {
            let id = format!("cheap-{i}");
            receipts.push(model_receipt(&id, "cheap", ExecutorKind::CheapModel));
            outcomes.push(ObservedOutcome {
                operation_id: id,
                raw_confidence: 0.8,
                success: i < 2,
                weight: 1.0,
            });
        }
        for i in 0..5 {
            let id = format!("exp-{i}");
            receipts.push(model_receipt(
                &id,
                "expensive",
                ExecutorKind::ExpensiveModel,
            ));
            outcomes.push(ObservedOutcome {
                operation_id: id,
                raw_confidence: 0.95,
                success: true,
                weight: 1.0,
            });
        }

        let cheap = candidate("cheap", 0.8, 10.0);
        let expensive = candidate("expensive", 0.95, 100.0);
        let floor = 0.6;

        // Pre-refit: the empty calibrator trusts the raw 0.8, so the cheap model
        // is selected with no escalation.
        let pre = CascadeRouter::default()
            .route(&[cheap.clone(), expensive.clone()], floor)
            .unwrap();
        assert_eq!(pre.selected_model_id, "cheap");
        assert_eq!(pre.calibrator_version, 0);

        // Refit from the receipts and outcomes.
        let samples = samples_from_receipts(&receipts, &outcomes);
        assert_eq!(samples.len(), 10);
        let recalibration = recalibrate(0, &samples);
        let router = router_from_recalibration(&recalibration, CostWeights::default());

        // Post-refit: the cheap model's 0.8 now calibrates to 0.4, below the
        // floor, so routing escalates to the expensive model.
        let post = router.route(&[cheap, expensive], floor).unwrap();
        assert_eq!(post.selected_model_id, "expensive");
        assert!(post.escalated_models.contains(&"cheap".to_string()));
        assert_eq!(post.calibrator_version, 1);
    }

    #[test]
    fn samples_only_come_from_model_executions() {
        // A CPU receipt for the same operation id must not produce a sample.
        let cpu = {
            let op = Operation::new("cpu-op", OperationKind::GraphPageRank);
            ExecutionReceipt::finalize_with_model(
                &op,
                ExecutorKind::CpuAffordance,
                None,
                CostEstimate::default(),
                json!({}),
            )
        };
        let outcomes = vec![ObservedOutcome {
            operation_id: "cpu-op".to_string(),
            raw_confidence: 0.9,
            success: true,
            weight: 1.0,
        }];
        assert!(samples_from_receipts(&[cpu], &outcomes).is_empty());
    }

    #[test]
    fn isotonic_refit_pools_tied_scores_before_enforcing_monotonicity() {
        let failure = CalibrationSample {
            raw_score: 0.8,
            observed_success: false,
            weight: 1.0,
        };
        let success = CalibrationSample {
            observed_success: true,
            weight: 3.0,
            ..failure.clone()
        };
        let prior = CalibrationSample {
            raw_score: 0.7,
            ..failure.clone()
        };
        let forward = IsotonicCalibrator::fit(&[
            prior.clone(),
            CalibrationSample {
                observed_success: true,
                ..prior.clone()
            },
            failure.clone(),
            success.clone(),
        ]);
        let reverse = IsotonicCalibrator::fit(&[
            success,
            failure,
            CalibrationSample {
                observed_success: true,
                ..prior.clone()
            },
            prior,
        ]);
        assert_eq!(forward, reverse);
        assert_eq!(forward.points.len(), 2);
        assert_eq!(forward.predict(0.7), 0.5);
        assert_eq!(forward.predict(0.8), 0.75);
    }

    #[test]
    fn calibration_ignores_nonfinite_samples_and_never_promotes_nonfinite_scores() {
        let sample = |raw_score, weight, observed_success| CalibrationSample {
            raw_score,
            weight,
            observed_success,
        };
        let calibrator = IsotonicCalibrator::fit(&[
            sample(0.8, f64::MAX, false),
            sample(0.8, f64::MAX, true),
            sample(0.8, f64::INFINITY, true),
            sample(f64::NAN, 1.0, true),
        ]);
        assert_eq!(calibrator.predict(0.8), 0.5);
        assert_eq!(calibrator.predict(f64::NAN), 0.0);
        let router = CascadeRouter {
            calibrator,
            ..Default::default()
        };
        assert_eq!(
            router
                .route(
                    &[
                        candidate("invalid", f64::NAN, 1.0),
                        candidate("valid", 0.8, 5.0)
                    ],
                    0.0
                )
                .unwrap()
                .selected_model_id,
            "valid"
        );
    }
}
