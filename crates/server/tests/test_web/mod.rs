// mod imports
mod routes;
mod test_auth_routes;

// lib imports
use rocket::http::{
    ContentType,
    Status,
};

// local imports
use koko::web;

// test imports
use crate::test_utils::{
    create_test_client,
    make_request,
};

#[rocket::async_test]
async fn test_openapi_schema_document() {
    let client = create_test_client(Some("openapi_schema")).await;
    let response = client.get("/openapi.json").dispatch().await;
    assert_eq!(response.status(), Status::Ok);

    let document: serde_json::Value = response.into_json().await.unwrap();
    assert_eq!(document["openapi"], "3.1.0");
    assert_eq!(
        document["paths"]["/login"]["post"]["requestBody"]["content"]["application/json"]["schema"]
            ["$ref"],
        "#/components/schemas/LoginForm"
    );

    let schemas = document["components"]["schemas"].as_object().unwrap();
    for name in [
        "LoginForm",
        "TokenResponse",
        "BootstrapResponse",
        "PackageResponse",
        "SettingsResponse",
        "Settings",
        "MediaLibrarySettings",
        "ServerCapabilitiesResponse",
    ] {
        assert!(schemas.contains_key(name), "Missing OpenAPI schema: {name}");
    }
    assert_eq!(
        schemas["LoginForm"]["properties"]["password"]["type"],
        "string"
    );
    assert!(
        schemas["LoginForm"]["required"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("password"))
    );

    fn assert_schema_references(
        document: &serde_json::Value,
        value: &serde_json::Value,
    ) {
        match value {
            serde_json::Value::Object(object) => {
                if let Some(reference) = object.get("$ref").and_then(serde_json::Value::as_str) {
                    let pointer = reference
                        .strip_prefix('#')
                        .expect("Expected a local schema");
                    assert!(
                        document.pointer(pointer).is_some(),
                        "Unresolved schema: {reference}"
                    );
                }
                for value in object.values() {
                    assert_schema_references(document, value);
                }
            }
            serde_json::Value::Array(array) => {
                for value in array {
                    assert_schema_references(document, value);
                }
            }
            _ => {}
        }
    }
    let provider = &schemas["MetadataProviderSettings"];
    assert_eq!(
        provider["properties"]["api_key_configured"]["readOnly"],
        true
    );
    assert_eq!(provider["properties"]["clear_api_key"]["writeOnly"], true);
    assert!(
        !provider["required"]
            .as_array()
            .is_some_and(|required| { required.contains(&serde_json::json!("clear_api_key")) })
    );

    let paths = &document["paths"];
    let bearer = &document["components"]["securitySchemes"]["BearerAuth"];
    assert_eq!(bearer["type"], "http");
    assert_eq!(bearer["scheme"], "bearer");
    assert_eq!(bearer["bearerFormat"], "JWT");
    assert_eq!(
        paths["/api/v1/settings"]["get"]["security"],
        serde_json::json!([{"BearerAuth": ["admin"]}])
    );
    assert_eq!(
        paths["/api/v1/bootstrap"]["get"]["security"],
        serde_json::json!([{}, {"BearerAuth": []}])
    );
    assert!(paths["/login"]["post"]["security"].is_null());
    assert_schema_references(&document, &document);
}

#[rocket::async_test]
async fn test_swagger_ui_route() {
    let client = create_test_client(Some("swagger_ui")).await;
    let redirect = client.get("/swagger-ui/").dispatch().await;
    assert_eq!(redirect.status(), Status::SeeOther);

    let index = client.get("/swagger-ui/index.html").dispatch().await;
    assert_eq!(index.status(), Status::Ok);
    assert_eq!(index.content_type(), Some(ContentType::HTML));

    let script = client
        .get("/swagger-ui/swagger-ui-bundle.js")
        .dispatch()
        .await;
    assert_eq!(script.status(), Status::Ok);
    assert_eq!(script.content_type(), Some(ContentType::JavaScript));

    let initializer = client
        .get("/swagger-ui/swagger-initializer.js")
        .dispatch()
        .await;
    assert_eq!(initializer.status(), Status::Ok);
    assert!(
        initializer
            .into_string()
            .await
            .unwrap()
            .contains("\"../openapi.json\"")
    );
}

#[rocket::async_test]
async fn test_rapidoc_route() {
    let client = create_test_client(Some("rapidoc")).await;
    let redirect = client.get("/rapidoc/").dispatch().await;
    assert_eq!(redirect.status(), Status::SeeOther);

    let index = client.get("/rapidoc/index.html").dispatch().await;
    assert_eq!(index.status(), Status::Ok);
    assert_eq!(index.content_type(), Some(ContentType::HTML));
    let html = index.into_string().await.unwrap();
    assert!(html.contains("spec-url=\"../openapi.json\""));
    assert!(html.contains("render-style=\"read\""));

    let script = client.get("/rapidoc/rapidoc-min.js").dispatch().await;
    assert_eq!(script.status(), Status::Ok);
    assert_eq!(script.content_type(), Some(ContentType::JavaScript));
}

#[rocket::async_test]
async fn test_non_existent_route() {
    make_request(
        None,
        "get",
        "/non-existent",
        None,
        None,
        Some(Status::Ok),
        Some(false),
    )
    .await;
}

#[tokio::test]
async fn test_web_server_rocket_build() {
    // Test that we can build a rocket instance without errors
    let rocket = web::rocket_with_db_path(Some(":memory:".to_string()));
    assert!(
        rocket.ignite().await.is_ok(),
        "Rocket should ignite successfully"
    );
}

#[tokio::test]
async fn test_web_server_with_custom_db_path() {
    // Test web server with custom database path
    let custom_db_path = Some(":memory:".to_string());
    let rocket = web::rocket_with_db_path(custom_db_path);
    assert!(
        rocket.ignite().await.is_ok(),
        "Rocket with custom DB path should ignite successfully"
    );
}
