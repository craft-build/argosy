//! The in-process decision backend: animist's tract `DeciderProvider` running
//! decision artifacts behind argosy's sync [`DecisionProvider`].
//!
//! The artifact is either a [`crate::decision::preset`] argosy fetched into
//! its cache or a directory the user exported through
//! `decision.tract.decision_models`. Either way it loads and compiles on
//! first use; `decision.timeout_ms` does not apply (tract cannot interrupt a
//! forward pass).

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use animist::provider::tract::{Tract, TractConfig, TractDecisionModelConfig};
use animist::provider::{
    DeciderModel, DeciderProvider, DecisionAnswer, DecisionQuestion,
    DecisionRequest as AnimistRequest, DecisionResponse as AnimistResponse,
};
use serde_json::json;

use super::{DecisionProvider, DecisionRequest, DecisionResponse, Question, Usage, fit};
use crate::config::{DecisionConfig, DecisionTractConfig, TractSelection};
use crate::error::{Error, Result};

/// A blocking client for a local decision model, run in-process on tract.
pub struct TractDecider {
    provider: DeciderProvider,
    model: DeciderModel,
    /// Estimated input-token budget every request is fitted to before
    /// inference.
    max_input_tokens: usize,
}

impl fmt::Debug for TractDecider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TractDecider")
            .field("model", &self.model.id)
            .field("max_input_tokens", &self.max_input_tokens)
            .finish()
    }
}

impl TractDecider {
    /// Builds the decider from configuration. A preset `decision.model`
    /// names must already be on disk ([`Error::ModelNotDownloaded`] names
    /// the pull); the artifacts themselves load on the first
    /// [`decide`](DecisionProvider::decide), so nothing else can fail here.
    pub fn new(config: &DecisionConfig) -> Result<Self> {
        Ok(Self::from_selection(
            config.tract_selection()?,
            config.max_input_tokens,
        ))
    }

    /// The decider over an already-resolved selection.
    pub(crate) fn from_selection(selection: TractSelection, max_input_tokens: usize) -> Self {
        Self {
            provider: DeciderProvider::new(Tract::new(tract_config(&selection.tract))),
            model: DeciderModel {
                id: selection.model,
                provider: "tract".to_string(),
            },
            max_input_tokens,
        }
    }
}

/// The argosy block in animist's shape, with `~` expanded in every path;
/// relative paths stay relative for animist to resolve against `models_dir`.
fn tract_config(tract: &DecisionTractConfig) -> TractConfig {
    let decision_models = tract
        .decision_models
        .iter()
        .map(|(id, entry)| {
            (
                id.clone(),
                TractDecisionModelConfig::builder()
                    .artifact(expand(&entry.artifact))
                    .tokenizer(expand(&entry.tokenizer))
                    .build(),
            )
        })
        .collect::<BTreeMap<String, TractDecisionModelConfig>>();
    TractConfig::builder()
        .maybe_models_dir(tract.models_dir.as_deref().map(expand))
        .runtime(tract.runtime)
        .decision_models(decision_models)
        .build()
}

/// `path` with a leading `~` expanded; anything else is returned as is.
fn expand(path: &Path) -> PathBuf {
    crate::config::expand_home(path).unwrap_or_else(|| path.to_path_buf())
}

/// The argosy request in animist's typed shape: `state` verbatim, each wire
/// question read back into [`Question`] and mapped onto animist's vocabulary
/// (`noul` becomes `Boolean`). The `model` passthrough is dropped — the
/// entry is chosen by [`DeciderModel`].
fn to_animist(request: &DecisionRequest) -> Result<AnimistRequest> {
    let questions = request
        .questions
        .iter()
        .map(|(name, value)| {
            let question: Question =
                serde_json::from_value(value.clone()).map_err(|_| Error::Decision {
                    reason: format!(
                        "decision question `{name}` is not a typed choice/score/noul question"
                    ),
                })?;
            Ok((name.clone(), to_animist_question(question)))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    Ok(AnimistRequest::builder()
        .state(request.state.clone())
        .questions(questions)
        .build())
}

fn to_animist_question(question: Question) -> DecisionQuestion {
    match question {
        Question::Choice {
            instructions,
            criteria,
        } => DecisionQuestion::Choice {
            instructions: json!(instructions),
            options: criteria
                .into_iter()
                .map(|(label, description)| (label, Some(json!(description))))
                .collect(),
        },
        Question::Score {
            instructions,
            criteria,
        } => DecisionQuestion::Score {
            instructions: json!(instructions),
            levels: criteria.into_iter().map(|level| json!(level)).collect(),
        },
        Question::Noul { instructions } => DecisionQuestion::Boolean {
            instructions: json!(instructions),
            criteria: None,
        },
    }
}

/// Rebuilds the answer objects a Jev endpoint returns, so
/// [`DecisionResponse::answer_confidence`] / [`DecisionResponse::primary`]
/// and [`super::resolve_choice`] read a tract response unchanged.
impl From<AnimistResponse> for DecisionResponse {
    fn from(response: AnimistResponse) -> Self {
        let answers = response
            .answers
            .iter()
            .map(|(name, answer)| {
                let value = match answer {
                    DecisionAnswer::Choice {
                        choice,
                        probabilities,
                        confidence,
                    } => json!({
                        "choice": choice,
                        "probabilities": probabilities,
                        "answer_confidence": confidence,
                    }),
                    DecisionAnswer::Score {
                        score,
                        legend,
                        probabilities,
                        confidence,
                    } => json!({
                        "score": score,
                        "legend": legend,
                        "probabilities": probabilities,
                        "answer_confidence": confidence,
                    }),
                    DecisionAnswer::Boolean { probability } => json!({
                        "noul": probability,
                        "answer_confidence": probability,
                    }),
                };
                (name.clone(), value)
            })
            .collect();
        Self {
            answers,
            usage: response.usage.map(|usage| Usage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
            }),
            routing: Some(json!({"model": response.model, "provider": "tract"})),
        }
    }
}

impl DecisionProvider for TractDecider {
    fn is_enabled(&self) -> bool {
        true
    }

    fn decide(&self, request: &DecisionRequest) -> Result<DecisionResponse> {
        let request = to_animist(&fit(request, None, self.max_input_tokens))?;
        let provider = self.provider.clone();
        let model = self.model.clone();
        crate::executor::run(Box::pin(
            async move { provider.decide(&model, &request).await },
        ))
        .map_err(|err| Error::Decision {
            reason: err.to_string(),
        })?
        .map_err(|err| Error::Decision {
            reason: format!("{err:#}"),
        })
        .map(DecisionResponse::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use animist::provider::DecisionUsage;
    use animist::provider::tract::TractRuntime;

    use crate::config::{DecisionProviderConfig, TractDecisionModelConfig};
    use crate::decision::preset::Preset;
    use crate::decision::{ChoiceResolution, resolve_choice};

    fn entry(
        artifact: impl Into<PathBuf>,
        tokenizer: impl Into<PathBuf>,
    ) -> TractDecisionModelConfig {
        TractDecisionModelConfig {
            artifact: artifact.into(),
            tokenizer: tokenizer.into(),
        }
    }

    /// An enabled tract configuration over one entry named `laya`.
    fn config(tract: DecisionTractConfig) -> DecisionConfig {
        DecisionConfig {
            enabled: true,
            provider: DecisionProviderConfig::Tract,
            model: Some("laya".to_string()),
            tract: Some(tract),
            ..DecisionConfig::default()
        }
    }

    fn sample_request() -> DecisionRequest {
        DecisionRequest::new(serde_json::json!({"body": "disk full"}))
            .ask("urgent", Question::noul("Is it urgent?"))
            .ask(
                "team",
                Question::choice(
                    "Which team?",
                    [
                        ("billing", "invoices and refunds"),
                        ("tech", "bugs and outages"),
                    ],
                ),
            )
            .ask(
                "level",
                Question::score("How urgent?", ["soon", "blocking"]),
            )
            .with_model("dropped-passthrough")
    }

    #[test]
    fn requests_convert_per_question_kind_and_keep_names() {
        let converted = to_animist(&sample_request()).unwrap();
        assert_eq!(converted.state, serde_json::json!({"body": "disk full"}));
        assert!(converted.files.is_empty());
        assert_eq!(converted.questions.len(), 3);

        let DecisionQuestion::Boolean {
            instructions,
            criteria,
        } = &converted.questions["urgent"]
        else {
            panic!("a noul question is animist's boolean");
        };
        assert_eq!(instructions, &json!("Is it urgent?"));
        assert!(criteria.is_none());

        let DecisionQuestion::Choice {
            instructions,
            options,
        } = &converted.questions["team"]
        else {
            panic!("expected a choice question");
        };
        assert_eq!(instructions, &json!("Which team?"));
        assert_eq!(
            options,
            &BTreeMap::from([
                ("billing".to_string(), Some(json!("invoices and refunds"))),
                ("tech".to_string(), Some(json!("bugs and outages"))),
            ])
        );

        let DecisionQuestion::Score {
            instructions,
            levels,
        } = &converted.questions["level"]
        else {
            panic!("expected a score question");
        };
        assert_eq!(instructions, &json!("How urgent?"));
        assert_eq!(levels, &[json!("soon"), json!("blocking")]);
    }

    #[test]
    fn an_untyped_question_is_refused_not_guessed() {
        let mut request = DecisionRequest::new(serde_json::json!("x"));
        request
            .questions
            .insert("odd".to_string(), serde_json::json!({"type": "essay"}));
        let err = to_animist(&request).unwrap_err();
        assert!(matches!(err, Error::Decision { .. }));
        assert!(err.to_string().contains("`odd`"), "{err}");
    }

    #[test]
    fn responses_convert_to_the_jev_answer_shape() {
        let response = AnimistResponse {
            model: "laya".to_string(),
            answers: BTreeMap::from([
                (
                    "urgent".to_string(),
                    DecisionAnswer::Boolean { probability: 0.91 },
                ),
                (
                    "team".to_string(),
                    DecisionAnswer::Choice {
                        choice: "billing".to_string(),
                        probabilities: BTreeMap::from([
                            ("billing".to_string(), 0.8),
                            ("tech".to_string(), 0.2),
                        ]),
                        confidence: 0.8,
                    },
                ),
                (
                    "level".to_string(),
                    DecisionAnswer::Score {
                        score: 1.5,
                        legend: BTreeMap::from([(0, json!("soon")), (1, json!("blocking"))]),
                        probabilities: BTreeMap::from([(0, 0.25), (1, 0.75)]),
                        confidence: 0.75,
                    },
                ),
            ]),
            usage: Some(DecisionUsage {
                input_tokens: 12,
                output_tokens: 3,
            }),
        };
        let response: DecisionResponse = response.into();
        assert_eq!(response.answer_confidence("urgent"), Some(0.91));
        assert_eq!(response.primary("urgent").unwrap().as_f64(), Some(0.91));
        assert_eq!(response.answer_confidence("team"), Some(0.8));
        assert_eq!(response.primary("team").unwrap(), &json!("billing"));
        assert_eq!(response.answers["team"]["probabilities"]["tech"], 0.2);
        assert_eq!(response.answer_confidence("level"), Some(0.75));
        assert_eq!(response.primary("level").unwrap().as_f64(), Some(1.5));
        assert_eq!(response.answers["level"]["legend"]["1"], "blocking");
        assert!(response.answer_confidence("missing").is_none());

        let usage = response.usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (12, 3));
        let routing = response.routing.as_ref().unwrap();
        assert_eq!(routing["model"], "laya");
        assert_eq!(routing["provider"], "tract");

        let labels = vec![("billing".to_string(), "uri-billing".to_string())];
        assert_eq!(
            resolve_choice(&response, "team", "NONE", &labels),
            ChoiceResolution::Selected {
                label: "billing".to_string(),
                value: "uri-billing".to_string()
            }
        );
    }

    #[test]
    fn new_requires_the_block_a_model_and_a_matching_entry() {
        let mut config = DecisionConfig {
            enabled: true,
            provider: DecisionProviderConfig::Tract,
            ..DecisionConfig::default()
        };
        let err = TractDecider::new(&config).unwrap_err();
        assert!(
            err.to_string().contains("decision.tract is required"),
            "{err}"
        );

        config.tract = Some(DecisionTractConfig::default());
        let err = TractDecider::new(&config).unwrap_err();
        assert!(
            err.to_string().contains("decision.model is required"),
            "{err}"
        );

        config.tract.as_mut().unwrap().decision_models.insert(
            "laya".to_string(),
            entry("laya-onnx", "laya-onnx/tokenizer.json"),
        );
        config.model = Some("nope".to_string());
        let err = TractDecider::new(&config).unwrap_err();
        assert!(err.to_string().contains("`nope`"), "{err}");
        assert!(err.to_string().contains("laya"), "{err}");

        config.model = Some("laya".to_string());
        let decider = TractDecider::new(&config).unwrap();
        assert_eq!(decider.model.id, "laya");
        assert!(decider.is_enabled());
        assert!(decider.probe().is_ok(), "nothing to probe before first use");
    }

    #[test]
    fn tract_config_expands_tilde_paths_and_leaves_relative_paths_to_animist() {
        let mut decision_models = BTreeMap::new();
        decision_models.insert(
            "laya".to_string(),
            entry("~/elsewhere/laya-onnx", "laya-onnx/tokenizer.json"),
        );
        let tract = DecisionTractConfig {
            models_dir: Some("~/models".into()),
            runtime: TractRuntime::Metal,
            decision_models,
        };
        let built = tract_config(&tract);
        assert_eq!(built.runtime, TractRuntime::Metal);
        assert_eq!(built.models, BTreeMap::new(), "no embedding entries");
        let entry = &built.decision_models["laya"];
        assert_eq!(entry.tokenizer, PathBuf::from("laya-onnx/tokenizer.json"));
        if let Some(home) = crate::config::home_dir() {
            assert_eq!(built.models_dir, Some(home.join("models")));
            assert_eq!(entry.artifact, home.join("elsewhere/laya-onnx"));
        }
    }

    #[test]
    fn a_preset_selection_hands_animist_one_absolute_entry() {
        let dir = Path::new("/cache/argosy/decision/laya/rev");
        let selection = TractSelection::preset(dir, Preset::Laya, TractRuntime::Cpu);
        let built = tract_config(&selection.tract);
        assert_eq!(built.models_dir, None, "nothing to resolve against");
        assert_eq!(built.runtime, TractRuntime::Cpu);
        assert_eq!(built.decision_models.len(), 1);
        let entry = &built.decision_models["laya"];
        assert_eq!(entry.artifact, dir);
        assert_eq!(entry.tokenizer, dir.join("tokenizer/tokenizer.json"));
        let decider = TractDecider::from_selection(selection, 256);
        assert_eq!(decider.model.id, "laya");
        assert_eq!(decider.max_input_tokens, 256);
        assert!(decider.is_enabled());
    }

    #[test]
    fn a_missing_artifact_surfaces_as_a_decision_error_naming_the_path() {
        let tmp = tempfile::tempdir().unwrap();
        let artifact = tmp.path().join("laya-onnx");
        let mut tract = DecisionTractConfig::default();
        tract.decision_models.insert(
            "laya".to_string(),
            entry(&artifact, artifact.join("tokenizer.json")),
        );
        let decider = TractDecider::new(&config(tract)).unwrap();
        let err = decider.decide(&sample_request()).unwrap_err();
        assert!(matches!(err, Error::Decision { .. }));
        let msg = err.to_string();
        assert!(msg.contains("laya-onnx"), "names the artifact path: {msg}");
    }

    #[test]
    fn provider_from_config_yields_an_enabled_tract_provider() {
        let mut tract = DecisionTractConfig::default();
        tract.decision_models.insert(
            "laya".to_string(),
            entry("laya-onnx", "laya-onnx/tokenizer.json"),
        );
        let provider = super::super::provider_from_config(&config(tract)).unwrap();
        assert!(provider.is_enabled());
    }
}
