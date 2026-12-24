use super::*;

pub(crate) fn vector<D: ConformanceTarget>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
) {
    // 32. VectorDistance: fixed-dimension `Vector<3>` storage, equality, exact `l2_distance`,
    //     `cosine_distance`, `inner_product`, optional vectors, zero-norm refusal, and pre-filtering.
    {
        let docs = vec![
            EmbeddingDoc {
                id: 1,
                tenant_id: 7,
                embedding: Vector::new([1.0, 0.0, 0.0]),
                backup: Some(Vector::new([0.0, 1.0, 0.0])),
            },
            EmbeddingDoc {
                id: 2,
                tenant_id: 7,
                embedding: Vector::new([0.0, 1.0, 0.0]),
                backup: None,
            },
            EmbeddingDoc {
                id: 3,
                tenant_id: 7,
                embedding: Vector::new([3.0, 4.0, 0.0]),
                backup: Some(Vector::new([1.0, 0.0, 0.0])),
            },
            EmbeddingDoc {
                id: 4,
                tenant_id: 9,
                embedding: Vector::new([0.0, 0.0, 0.0]),
                backup: None,
            },
        ];
        let target = Vector::new([1.0, 0.0, 0.0]);

        check_rows(
            driver,
            outcomes,
            &docs,
            "vector_round_trip_and_equality",
            CapabilityTag::VectorDistance,
            EmbeddingDoc::plan()
                .query(|d| d.embedding == target)
                .order_by(|d| d.id),
        );
        check_rows(
            driver,
            outcomes,
            &docs,
            "vector_equality_explicit_frontend",
            CapabilityTag::VectorDistance,
            EmbeddingDoc::plan()
                .query(q!(|d| d.embedding == target))
                .order_by(|d| d.id),
        );

        let l2_closure = EmbeddingDoc::plan()
            .query(|d| d.tenant_id == 7)
            .order_by(|d| d.embedding.l2_distance(&target))
            .take(2)
            .select(|d| (d.id, d.embedding.l2_distance(&target)));
        check_projected(
            driver,
            outcomes,
            &docs,
            "vector_l2_prefiltered_top_k",
            CapabilityTag::VectorDistance,
            &l2_closure,
            OrderState::TotalOrder,
        );
        let l2_q = EmbeddingDoc::plan()
            .query(q!(|d| d.tenant_id == 7))
            .order_by(q!(|d| d.embedding.l2_distance(&target)))
            .take(2)
            .select(q!(|d| (d.id, d.embedding.l2_distance(&target))));
        check_projected(
            driver,
            outcomes,
            &docs,
            "vector_l2_prefiltered_top_k_explicit",
            CapabilityTag::VectorDistance,
            &l2_q,
            OrderState::TotalOrder,
        );

        let cosine_prefiltered = EmbeddingDoc::plan()
            .query(|d| d.tenant_id == 7)
            .order_by(|d| d.embedding.cosine_distance(&target))
            .select(|d| (d.id, d.embedding.cosine_distance(&target)));
        check_projected(
            driver,
            outcomes,
            &docs,
            "vector_cosine_prefiltered_skips_zero_norm",
            CapabilityTag::VectorDistance,
            &cosine_prefiltered,
            OrderState::TotalOrder,
        );

        let inner_desc = EmbeddingDoc::plan()
            .query(|d| d.tenant_id == 7)
            .order_by(|d| d.embedding.inner_product(&target).desc())
            .select(|d| (d.id, d.embedding.inner_product(&target)));
        check_projected(
            driver,
            outcomes,
            &docs,
            "vector_inner_product_desc",
            CapabilityTag::VectorDistance,
            &inner_desc,
            OrderState::TotalOrder,
        );

        let opt_l2 = EmbeddingDoc::plan()
            .query(|d| d.tenant_id == 7)
            .order_by(|d| d.id)
            .select(|d| (d.id, d.backup.l2_distance(&target)));
        check_projected(
            driver,
            outcomes,
            &docs,
            "vector_optional_l2_distance",
            CapabilityTag::VectorDistance,
            &opt_l2,
            OrderState::TotalOrder,
        );

        let zero_norm = EmbeddingDoc::plan()
            .select(|d| d.embedding.cosine_distance(&target));
        check_projected_error(
            driver,
            outcomes,
            &docs,
            "vector_cosine_zero_norm_refusal",
            CapabilityTag::VectorDistance,
            &zero_norm,
            EvalError::NonFiniteFloat,
        );
    }
}
