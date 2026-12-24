// Property tests for the identity helpers. Paths go through `super::` so the
// file compiles both before and after the identity move.
use proptest::prelude::*;

proptest! {
    #[test]
    fn classify_row_identity_matches_the_namespace_rules(
        id in prop_oneof![
            any::<String>(),
            (any::<String>(), 0u64..1000, any::<String>())
                .prop_map(|(namespace, generation, path)| {
                    format!("{namespace}::{generation}::{path}")
                }),
            (any::<String>(), any::<String>())
                .prop_map(|(namespace, path)| format!("{namespace}::{path}")),
        ],
        namespace in any::<String>(),
        user_id in prop_oneof![Just("auto-ingestor".to_string()), any::<String>()],
    ) {
        let expected = if let Some((id_namespace, _, _)) = super::split_scoped_id(&id) {
            if id_namespace != namespace {
                Some(super::RowIdentityMismatchKind::ScopedNamespace)
            } else {
                None
            }
        } else if let Some((prefix, _)) =
            id.split_once(crate::parser::ingest::NAMESPACE_SEPARATOR)
        {
            if prefix != namespace.as_str() {
                Some(super::RowIdentityMismatchKind::ForeignQualified)
            } else {
                None
            }
        } else if user_id == "auto-ingestor" {
            Some(super::RowIdentityMismatchKind::UnqualifiedIngested)
        } else {
            None
        };
        prop_assert_eq!(
            super::classify_row_identity(id.as_str(), namespace.as_str(), user_id.as_str()),
            expected
        );
    }

    #[test]
    fn embedding_identity_refusal_between_survives_anyhow(
        recorded_provider in any::<String>(),
        recorded_model in any::<String>(),
        recorded_dims in 0usize..4096,
        serving_provider in any::<String>(),
        serving_model in any::<String>(),
        serving_dims in 0usize..4096,
    ) {
        let recorded = crate::traits::EmbeddingDescriptor {
            provider: format!("recorded-provider-{recorded_provider}"),
            model: format!("recorded-model-{recorded_model}"),
            revision: "recorded-revision".to_string(),
            dims: recorded_dims,
            normalization: "recorded-normalization".to_string(),
            preprocessing: "recorded-preprocessing".to_string(),
            distance_metric: "recorded-distance".to_string(),
        };
        let serving = crate::traits::EmbeddingDescriptor {
            provider: format!("serving-provider-{serving_provider}"),
            model: format!("serving-model-{serving_model}"),
            revision: "serving-revision".to_string(),
            dims: serving_dims,
            normalization: "serving-normalization".to_string(),
            preprocessing: "serving-preprocessing".to_string(),
            distance_metric: "serving-distance".to_string(),
        };
        let refusal = super::EmbeddingIdentityRefusal::between(&recorded, &serving);
        let err: anyhow::Error = refusal.into();
        let message = super::embedding_identity_refusal_message(&err)
            .expect("the refusal survives the anyhow::Error chain");
        let rendered = err.to_string();
        prop_assert_eq!(message.as_str(), rendered.as_str());
        for needle in [
            recorded.provider.as_str(),
            recorded.model.as_str(),
            serving.provider.as_str(),
            serving.model.as_str(),
        ] {
            prop_assert!(
                message.contains(needle),
                "the refusal message names every descriptor field: {message}"
            );
        }
        let recorded_dims_text = recorded.dims.to_string();
        let serving_dims_text = serving.dims.to_string();
        prop_assert!(
            message.contains(recorded_dims_text.as_str()),
            "the refusal message names the recorded dimensions: {message}"
        );
        prop_assert!(
            message.contains(serving_dims_text.as_str()),
            "the refusal message names the serving dimensions: {message}"
        );
    }
}
