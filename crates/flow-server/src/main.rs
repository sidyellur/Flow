mod access;
mod content;
mod coordination;
mod error;
mod integrate;
mod version;

use axum::{
    extract::{DefaultBodyLimit, State},
    routing::{delete, get, post, put},
    Json, Router,
};
use flow_storage::{Store, MAX_BLOB_BYTES};
use sqlx::{postgres::PgPoolOptions, PgPool};
use std::env;

#[derive(Clone)]
struct App {
    pool: PgPool,
    store: Store,
    admin: blake3::Hash,
}

async fn health(State(app): State<App>) -> error::Result<Json<serde_json::Value>> {
    sqlx::query("select 1").execute(&app.pool).await?;
    Ok(Json(serde_json::json!({"status":"ok"})))
}

fn router(app: App) -> Router {
    let repo = Router::new()
        .route("/branches", get(version::branches).post(version::branch))
        .route("/workspaces", get(version::workspaces).post(version::start))
        .route(
            "/workspaces/{name}",
            get(version::workspace).delete(version::remove),
        )
        .route("/workspaces/{name}/sync", post(integrate::sync))
        .route("/blobs", post(content::upload))
        .route("/blobs/{hash}", get(content::download))
        .route("/files/{*path}", get(content::file))
        .route("/tree", get(content::tree))
        .route("/diff", get(content::diff))
        .route("/merge-base", get(integrate::base))
        .route("/history", get(version::history))
        .route("/changesets/{id}", get(version::show))
        .route("/changesets", post(version::save))
        .route("/submissions", post(integrate::submit))
        .route("/reviews", get(integrate::reviews))
        .route("/approvals", post(integrate::approve))
        .route("/policy", get(access::policy).put(access::set_policy))
        .route(
            "/activity",
            get(coordination::activity).post(coordination::heartbeat),
        )
        .route("/activity/{workspace}", delete(coordination::clear))
        .route("/agents", get(access::agents).post(access::delegate))
        .route("/agents/{name}", delete(access::revoke_agent))
        .route("/members", post(access::add_member))
        .route(
            "/members/{name}",
            put(access::rotate).delete(access::revoke),
        )
        .route("/rebuild", post(content::rebuild));
    Router::new()
        .route("/health", get(health))
        .route("/repos", post(version::create))
        .nest("/repos/{repo}", repo)
        .fallback(|| async { error::Error::missing("endpoint") })
        .layer(axum::middleware::map_response(error::normalize))
        .layer(DefaultBodyLimit::max(MAX_BLOB_BYTES))
        .with_state(app)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let token = env::var("FLOW_TOKEN")?;
    anyhow::ensure!(
        access::valid_token(&token),
        "FLOW_TOKEN must contain at least 16 visible ASCII characters"
    );
    let pool = PgPoolOptions::new()
        .max_connections(24)
        .connect(&env::var("DATABASE_URL")?)
        .await?;
    sqlx::migrate!("../../migrations").run(&pool).await?;
    let dir = env::var("FLOW_DATA").unwrap_or_else(|_| ".flow-data".into());
    std::fs::create_dir_all(&dir)?;
    let app = App {
        pool,
        store: Store::new(dir.into()),
        admin: blake3::hash(token.as_bytes()),
    };
    let address = env::var("FLOW_BIND").unwrap_or_else(|_| "127.0.0.1:3000".into());
    let listener = tokio::net::TcpListener::bind(address).await?;
    eprintln!("Flow listening on {}", listener.local_addr()?);
    axum::serve(listener, router(app))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
