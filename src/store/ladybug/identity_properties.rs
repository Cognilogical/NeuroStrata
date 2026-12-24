// Property tests for the identity helpers. Paths go through `super::` so the
// file compiles both before and after the identity move.
use proptest::prelude::*;

proptest! {
    // The expected kind follows from how the id was built, not from parsing
    // it again; the small namespace set makes matches as common as mismatches.
    #[test]
    fn classify_row_identity_matches_the_namespace_rules(
        namespace in prop::sample::select(vec!["alpha", "beta"]),
        id_namespace in prop::sample::select(vec!["alpha", "beta"]),
        shape in 0u8..3,
        generation in any::<u64>(),
        path in prop::sample::select(vec!["src/lib.rs", "42", "a:b", ""]),
        user_id in prop::sample::select(vec!["auto-ingestor", "agent", ""]),
    ) {
        let (id, expected) = match shape {
            0 => (
                format!("{id_namespace}::{generation}::{path}"),
                (id_namespace != namespace)
                    .then_some(super::RowIdentityMismatchKind::ScopedNamespace),
            ),
            1 => (
                format!("{id_namespace}::{path}"),
                (id_namespace != namespace)
                    .then_some(super::RowIdentityMismatchKind::ForeignQualified),
            ),
            _ => (
                path.to_string(),
                (user_id == "auto-ingestor")
                    .then_some(super::RowIdentityMismatchKind::UnqualifiedIngested),
            ),
        };
        prop_assert_eq!(
            super::classify_row_identity(&id, namespace, user_id),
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
        for descriptor in [&recorded, &serving] {
            let named = format!(
                "'{}' (provider '{}', {} dims)",
                descriptor.model, descriptor.provider, descriptor.dims
            );
            prop_assert!(
                message.contains(&named),
                "the refusal message names model, provider and dimensions: {message}"
            );
        }
        prop_assert!(
            super::embedding_identity_refusal_message(&anyhow::anyhow!("other")).is_none()
        );
    }
}
