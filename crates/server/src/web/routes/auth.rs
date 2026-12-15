//! Routes for the web server.

// lib imports
use diesel::QueryDsl;
use diesel::RunQueryDsl;
use diesel::{
    ExpressionMethods,
    SelectableHelper,
};
use rocket::http::{
    Cookie,
    CookieJar,
    Status,
};
use rocket::serde::{
    Deserialize,
    Serialize,
    json::Json,
};
use rocket::{
    get,
    post,
};
use serde_json::json;
use utoipa::ToSchema;

// local imports
use crate::auth::{
    AdminGuard,
    UserGuard,
};
use crate::db::DbConn;
use crate::db::models::User;

#[derive(Deserialize, ToSchema)]
pub struct LoginForm {
    username: String,
    password: String,
}

#[derive(Serialize, ToSchema)]
pub struct TokenResponse {
    token: String,
}

#[utoipa::path(
    operation_id = "auth_login",
    tag = "Auth",
    request_body = LoginForm,
    responses(
        (status = 200, description = "Success", body = TokenResponse),
        (status = "default", response = crate::web::errors::ApiError)
    )
)]
#[post("/login", format = "json", data = "<login_form>")]
pub async fn login(
    db: DbConn,
    cookies: &CookieJar<'_>,
    login_form: Json<LoginForm>,
) -> Result<Json<TokenResponse>, Status> {
    use crate::db::schema::users::dsl::{
        username,
        users,
    };

    let form = login_form.into_inner();

    let user = match db
        .run(move |conn| {
            users
                .filter(username.eq(form.username))
                .select(User::as_select())
                .first::<User>(conn)
        })
        .await
    {
        Ok(user) => user,
        Err(e) => {
            println!("Database error: {}", e);
            return Err(Status::Unauthorized);
        }
    };

    // Verify password using BCrypt
    if !crate::auth::verify_password(&form.password, &user.password) {
        println!("Password verification failed");
        return Err(Status::Unauthorized);
    }

    let token = match crate::auth::create_token(&user.id.to_string(), crate::auth::get_jwt_secret())
    {
        Ok(token) => token,
        Err(e) => {
            println!("Failed to create token: {}", e);
            return Err(Status::InternalServerError);
        }
    };

    crate::auth::set_media_auth_cookie(cookies, &token);
    Ok(Json(TokenResponse { token }))
}

#[utoipa::path(
    operation_id = "auth_logout",
    tag = "Auth",
    responses(
        (status = 200, description = "Success", body = String),
    )
)]
#[get("/logout")]
pub fn logout(cookies: &CookieJar<'_>) -> &'static str {
    cookies.remove(
        Cookie::build(crate::auth::MEDIA_AUTH_COOKIE)
            .path("/api/v1")
            .secure(crate::config::current_settings().server.use_https)
            .build(),
    );
    "Logout Page"
}

#[utoipa::path(
    operation_id = "auth_jwt_test",
    tag = "Test Auth",
    security(("BearerAuth" = [])),
    responses(
        (status = 200, description = "Success", body = String),
        (status = "default", response = crate::web::errors::ApiError)
    )
)]
#[get("/jwt_test")]
pub fn jwt_test(_user: UserGuard) -> &'static str {
    "Protected Page"
}

#[utoipa::path(
    operation_id = "auth_admin_test",
    tag = "Test Auth",
    security(("BearerAuth" = ["admin"])),
    responses(
        (status = 200, description = "Success", body = String),
        (status = "default", response = crate::web::errors::ApiError)
    )
)]
#[get("/admin_test")]
pub fn admin_test(_admin: AdminGuard) -> &'static str {
    "Admin only content"
}

#[utoipa::path(
    operation_id = "auth_user_info",
    tag = "Test Auth",
    security(("BearerAuth" = [])),
    responses(
        (
            status = 200,
            description = "Success",
            body = serde_json::Value,
            content_type = "application/json"
        ),
        (status = "default", response = crate::web::errors::ApiError)
    )
)]
#[get("/user_info")]
pub fn user_info(user: UserGuard) -> Json<serde_json::Value> {
    let claims = user.claims();
    Json(json!({
        "user_id": claims.sub,
        "expires_at": claims.exp
    }))
}
