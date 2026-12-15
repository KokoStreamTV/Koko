//! Published OpenAPI document and API reference routes.

use std::sync::Arc;

use rocket::{
    Route,
    State,
    get,
    http::{
        ContentType,
        Status,
        uri::Segments,
        uri::fmt::Path,
    },
    response::{
        Redirect,
        content::RawHtml,
    },
    routes,
    serde::json::Json,
};
use utoipa::{
    Modify,
    OpenApi,
    ToSchema,
    openapi::{
        self,
        ContactBuilder,
        ObjectBuilder,
        RefOr,
        Schema,
        Type,
        security::{
            HttpAuthScheme,
            HttpBuilder,
            SecurityScheme,
        },
    },
};
use utoipa_swagger_ui::{
    Config as SwaggerConfig,
    serve,
};

use super::routes::ApiDoc;
use crate::config::MetadataProviderSettings;

/// Document the bearer token accepted by Koko's authorization guards.
pub(super) struct BearerAuth;

impl Modify for BearerAuth {
    fn modify(
        &self,
        api: &mut openapi::OpenApi,
    ) {
        api.components
            .get_or_insert_with(openapi::Components::new)
            .add_security_scheme(
                "BearerAuth",
                SecurityScheme::Http(
                    HttpBuilder::new()
                        .scheme(HttpAuthScheme::Bearer)
                        .bearer_format("JWT")
                        .description(Some("JWT Bearer token authentication"))
                        .build(),
                ),
            );
    }
}

pub(super) fn document() -> openapi::OpenApi {
    let mut document = ApiDoc::openapi();
    document.info.contact = Some(
        ContactBuilder::new()
            .name(Some("Homepage"))
            .url(Some(env!("CARGO_PKG_HOMEPAGE")))
            .build(),
    );
    document.info.license = document
        .info
        .license
        .filter(|license| !license.name.is_empty());

    // Utoipa omits both fields when Serde skips them in either direction.
    let provider = document.components.as_mut().and_then(|components| {
        components
            .schemas
            .get_mut(MetadataProviderSettings::name().as_ref())
    });
    if let Some(RefOr::T(Schema::Object(provider))) = provider {
        provider.properties.insert(
            "api_key_configured".to_owned(),
            ObjectBuilder::new()
                .schema_type(Type::Boolean)
                .description(Some("Whether this provider has a saved API key or token."))
                .read_only(true)
                .into(),
        );
        provider.properties.insert(
            "clear_api_key".to_owned(),
            ObjectBuilder::new()
                .schema_type(Type::Boolean)
                .description(Some(
                    "Whether the saved API key or token should be removed.",
                ))
                .write_only(true)
                .into(),
        );
    }
    document
}

pub(super) fn routes() -> Vec<Route> {
    routes![
        openapi_json,
        swagger_index,
        swagger_asset,
        rapidoc_index,
        rapidoc,
        rapidoc_script
    ]
}

#[get("/openapi.json")]
fn openapi_json(document: &State<openapi::OpenApi>) -> Json<&openapi::OpenApi> {
    Json(document.inner())
}

#[get("/swagger-ui/<file..>")]
fn swagger_asset(file: Segments<'_, Path>) -> Result<(ContentType, Vec<u8>), Status> {
    let path = file.collect::<Vec<_>>().join("/");
    let config = Arc::new(SwaggerConfig::new(["../openapi.json"]));
    let asset = serve(&path, config)
        .map_err(|error| {
            log::error!("Failed to serve Swagger UI asset: {error}");
            Status::InternalServerError
        })?
        .ok_or(Status::NotFound)?;
    let content_type = asset.content_type.parse().unwrap_or(ContentType::Binary);
    Ok((content_type, asset.bytes.into_owned()))
}

#[get("/swagger-ui")]
fn swagger_index() -> Redirect {
    Redirect::to("/swagger-ui/index.html")
}

#[get("/rapidoc")]
fn rapidoc_index() -> Redirect {
    Redirect::to("/rapidoc/index.html")
}

#[get("/rapidoc/index.html")]
fn rapidoc() -> RawHtml<&'static str> {
    RawHtml(include_str!("rapidoc.html"))
}

#[get("/rapidoc/rapidoc-min.js")]
fn rapidoc_script() -> Option<(ContentType, &'static [u8])> {
    rocket_openapi_rapidoc::asset("rapidoc-min.js").map(|script| (ContentType::JavaScript, script))
}
