pub mod crypto_operation;
mod transformers;
pub mod types;

use std::sync::Arc;

use axum::{Json, routing::post};
#[cfg(feature = "limit")]
use axum::{error_handling::HandleErrorLayer, extract::MatchedPath, response::IntoResponse};
use hyperswitch_masking::Secret;

use self::types::Validation;
use crate::{
    crypto::{hash_manager::managers::sha::Sha512, keymanager},
    custom_extractors::{OptionalFingerprintId, TenantStateResolver},
    domain::{fingerprint, hash},
    error::{self, ContainerError, ResultContainerExt},
    logger,
    observability::metrics,
    storage::{HashInterface, LockerInterface},
    tenant::GlobalAppState,
    utils,
};

#[cfg(feature = "limit")]
const BUFFER_LIMIT: usize = 1024;

#[cfg(feature = "limit")]
async fn ratelimit_err_handler(
    method: hyper::Method,
    matched_path: Option<MatchedPath>,
    _: axum::BoxError,
) -> impl IntoResponse {
    let route = matched_path
        .map(|path| path.as_str().to_owned())
        .unwrap_or_else(|| "UNKNOWN".to_string());

    crate::observability::metrics::HTTP_SERVER_RATE_LIMITED_REQUEST_COUNT.add(
        1,
        metrics_utils::metric_attributes!(
            ("http.request.method", method.to_string()),
            ("http.route", route),
        ),
    );

    (hyper::StatusCode::TOO_MANY_REQUESTS, "Rate Limit Applied")
}

///
/// Function for registering routes that is specifically handling the main locker apis
///
#[allow(clippy::let_and_return)]
pub fn serve(
    #[cfg(feature = "limit")] global_app_state: Arc<GlobalAppState>,
) -> axum::Router<Arc<GlobalAppState>> {
    #[cfg(feature = "limit")]
    let ratelimit_middleware = tower::ServiceBuilder::new()
        .layer(HandleErrorLayer::new(ratelimit_err_handler))
        .buffer(
            global_app_state
                .global_config
                .limit
                .buffer_size
                .unwrap_or(BUFFER_LIMIT),
        )
        .load_shed()
        .rate_limit(
            global_app_state.global_config.limit.request_count,
            std::time::Duration::from_secs(global_app_state.global_config.limit.duration),
        )
        .into_inner();

    #[cfg(feature = "limit")]
    let delete_route = post(delete_card).layer(ratelimit_middleware);

    #[cfg(not(feature = "limit"))]
    let delete_route = post(delete_card);

    let router = axum::Router::new()
        .route("/delete", delete_route)
        .route("/add", post(add_card))
        .route("/retrieve", post(retrieve_card))
        .route("/fingerprint", post(get_or_insert_fingerprint));

    router
}

/// `/data/add` handling the requirement of storing data
#[tracing::instrument(skip_all)]
pub async fn add_card(
    TenantStateResolver(tenant_app_state): TenantStateResolver,
    Json(request): Json<types::StoreCardRequest>,
) -> Result<Json<types::StoreCardResponse>, ContainerError<error::ApiError>> {
    request.validate()?;

    let hash_data = Secret::new(
        transformers::get_hash(&request.data, Sha512)
            .change_error(error::ApiError::EncodingError)?,
    );

    let optional_hash_table = tenant_app_state
        .db
        .find_optional_by_data_hash(hash_data.clone())
        .await?;

    let crypto_manager = keymanager::get_dek_manager(&tenant_app_state.config.external_key_manager)
        .find_or_create_entity(&tenant_app_state, request.merchant_id.clone())
        .await?;

    let (duplication_check, output) = match optional_hash_table {
        Some(hash_table) => {
            let stored_data = tenant_app_state
                .db
                .find_optional_by_hash_id_merchant_id_customer_id(
                    &hash_table.hash_id,
                    &request.merchant_id,
                    &request.merchant_customer_id,
                )
                .await?;

            let (duplication_check, output) = match stored_data {
                Some(locker) => {
                    let decrypted_locker_data =
                        crypto_operation::decrypt_data(&tenant_app_state, crypto_manager, locker)
                            .await?;

                    let duplication_check = transformers::get_data_duplication_status(
                        &decrypted_locker_data,
                        &request.data,
                    )?;

                    (Some(duplication_check), decrypted_locker_data)
                }
                None => {
                    let encrypted_locker_data = crypto_operation::encrypt_data_and_insert_into_db(
                        &tenant_app_state,
                        crypto_manager,
                        request,
                        &hash_table.hash_id,
                    )
                    .await?;

                    (None, encrypted_locker_data)
                }
            };

            (duplication_check, output)
        }
        None => {
            let hash_table = hash::insert_or_get(&tenant_app_state, hash_data).await?;

            let encrypted_locker_data = crypto_operation::encrypt_data_and_insert_into_db(
                &tenant_app_state,
                crypto_manager,
                request,
                &hash_table.hash_id,
            )
            .await?;

            (None, encrypted_locker_data)
        }
    };

    let response = Json(types::StoreCardResponse::from((duplication_check, output)));
    logger::info!(add_card_response=?response);

    Ok(response)
}

/// `/data/delete` handling the requirement of deleting data
#[tracing::instrument(skip_all)]
pub async fn delete_card(
    TenantStateResolver(tenant_app_state): TenantStateResolver,
    Json(request): Json<types::DeleteCardRequest>,
) -> Result<Json<types::DeleteCardResponse>, ContainerError<error::ApiError>> {
    let _entity = keymanager::get_dek_manager(&tenant_app_state.config.external_key_manager)
        .find_by_entity_id(&tenant_app_state, request.merchant_id.clone())
        .await?;

    let _delete_status = tenant_app_state
        .db
        .delete_locker(
            request.card_reference.into(),
            &request.merchant_id,
            &request.merchant_customer_id,
        )
        .await?;

    let response = Json(types::DeleteCardResponse {
        status: types::Status::Ok,
    });
    logger::info!(delete_card_response=?response);

    Ok(response)
}

/// `/data/retrieve` handling the requirement of retrieving data
#[tracing::instrument(skip_all)]
pub async fn retrieve_card(
    TenantStateResolver(tenant_app_state): TenantStateResolver,
    Json(request): Json<types::RetrieveCardRequest>,
) -> Result<Json<types::RetrieveCardResponse>, ContainerError<error::ApiError>> {
    let crypto_manager = keymanager::get_dek_manager(&tenant_app_state.config.external_key_manager)
        .find_by_entity_id(&tenant_app_state, request.merchant_id.clone())
        .await?;

    let locker = tenant_app_state
        .db
        .find_by_locker_id_merchant_id_customer_id(
            request.card_reference.clone().into(),
            &request.merchant_id,
            &request.merchant_customer_id,
        )
        .await?;

    let decrypted_locker_data =
        crypto_operation::decrypt_data(&tenant_app_state, crypto_manager, locker).await?;

    decrypted_locker_data
        .ttl
        .map(|ttl| -> Result<(), error::ApiError> {
            if utils::date_time::now() > ttl {
                super::record_expired_data_encountered(metrics::Resource::Locker);

                tokio::spawn(async move {
                    let result = tenant_app_state
                        .db
                        .delete_locker(
                            request.card_reference.into(),
                            &request.merchant_id,
                            &request.merchant_customer_id,
                        )
                        .await;

                    super::record_ttl_deletion_result(
                        metrics::Resource::Locker,
                        if result.is_ok() {
                            metrics::TtlDeletionOutcome::Deleted
                        } else {
                            metrics::TtlDeletionOutcome::Failed
                        },
                    );
                });

                Err(error::ApiError::NotFoundError)
            } else {
                Ok(())
            }
        })
        .transpose()?;

    let response = Json(decrypted_locker_data.try_into()?);
    logger::info!(retrieve_card_response = "card retrieve was successful");

    Ok(response)
}

/// `/cards/fingerprint` handling the creation and retrieval of card fingerprint
///
/// A batched request derives its fingerprints concurrently; `x-fingerprint-id` applies only to a
/// single one.
///
/// With the `middleware` feature (part of `release`, so enabled in published Docker images), only
/// callers holding the tenant's signing key can reach this. A lookup matches an existing fingerprint
/// only for the same `data` and `key`.
#[tracing::instrument(skip_all)]
pub async fn get_or_insert_fingerprint(
    TenantStateResolver(tenant_app_state): TenantStateResolver,
    OptionalFingerprintId(fingerprint_id): OptionalFingerprintId,
    Json(request): Json<types::FingerprintRequest>,
) -> Result<Json<types::FingerprintResponse>, ContainerError<error::ApiError>> {
    let response: types::FingerprintResponse = match types::FingerprintMode::try_from(request)? {
        types::FingerprintMode::Single { data, key } => {
            fingerprint::get_or_insert(&tenant_app_state, data, key, fingerprint_id)
                .await?
                .into()
        }
        types::FingerprintMode::Batch(entries) => {
            let state = &tenant_app_state;
            let fingerprints =
                futures::future::try_join_all(entries.into_iter().map(|entry| async move {
                    fingerprint::get_or_insert(state, entry.data, entry.key, None)
                        .await
                        .map(|fingerprint| (entry.label, fingerprint.fingerprint_id))
                }))
                .await?;

            types::FingerprintResponse::Batch {
                fingerprints: fingerprints.into_iter().collect(),
            }
        }
    };

    let response = Json(response);
    logger::info!(fingerprint_response=?response);

    Ok(response)
}
