//! A loopback build server so the example runs without a remote service or credentials.
use super::Artifact;
use axum::{Json, Router, extract::Query, routing::get};
use reqwest::Url;
use serde::Deserialize;
use tokio::net::TcpListener;

#[derive(Deserialize)]
struct Cursor {
    after: u64,
}

async fn artifacts(Query(cursor): Query<Cursor>) -> Json<Vec<Artifact>> {
    let builds = [
        ("draft.zip", false, false, 150),
        ("cli.zip", true, false, 12),
        ("assets.zip", true, true, 140),
        ("desktop.zip", true, false, 180),
        ("docs.zip", true, true, 100),
    ];
    // Return one new build per poll.
    Json(
        builds
            .into_iter()
            .zip(1..)
            .filter(|(_, id)| *id > cursor.after)
            .take(1)
            .map(|((name, release, signed, size_mb), id)| Artifact {
                id,
                name: name.into(),
                release,
                signed,
                size_mb,
            })
            .collect(),
    )
}

pub async fn start() -> Result<Url, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = Url::parse(&format!("http://{}/artifacts", listener.local_addr()?))?;
    let app = Router::new().route("/artifacts", get(artifacts));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Ok(url)
}
