//! Poll a build API once for all subscribers. Run without a URL for the local HTTP demo.
mod demo;

use async_stream::stream;
use futures_util::{Stream, StreamExt};
use linqr::prelude::*;
use linqr_stream::{Feed, FeedError};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::{error::Error, time::Duration};

#[derive(Deserialize, Serialize, Queryable)]
struct Artifact {
    id: u64,
    name: String,
    release: bool,
    signed: bool,
    size_mb: u64,
}

async fn check_signature(artifact: Artifact) -> Result<(), FeedError> {
    println!("Signing: {} is unsigned", artifact.name);
    Ok(())
}

fn check_size(artifact: &Artifact) {
    println!("Storage: {} is {} MB", artifact.name, artifact.size_mb);
}

async fn watch(
    incoming: impl Stream<Item = Artifact>,
    signing_only: bool,
) -> Result<(), Box<dyn Error>> {
    // Building the query does not poll the API.
    let releases = Feed::new(incoming).query(|a| a.release);
    let unsigned = Artifact::filter(|a| !a.signed);

    if signing_only {
        releases
            .apply(&unsigned)
            .rows()
            .try_for_each(check_signature)
            .await?;
        return Ok(());
    }

    let mut checks = Router::new();
    let signing = checks.subscribe(unsigned)?;
    let storage = checks.subscribe(Artifact::filter(|a| a.size_mb > 100))?;

    let mut rows = releases.rows();
    while let Some(artifact) = rows.next().await? {
        let matches = checks.route(&artifact)?;
        if matches.contains(&storage) {
            check_size(&artifact);
        }
        if matches.contains(&signing) {
            check_signature(artifact).await?;
        }
    }
    Ok(())
}

// GET ?after=N returns an array in ascending ID order. An empty array means "nothing new".
fn poll_artifacts(client: Client, url: Url, delay: Duration) -> impl Stream<Item = Artifact> {
    stream! {
        let mut after = 0;
        loop {
            println!("Polling after ID {after}");
            match fetch(&client, &url, after).await {
                Ok(page) => {
                    for artifact in page {
                        if artifact.id <= after {
                            continue;
                        }
                        after = artifact.id;
                        println!("Received {}", artifact.name);
                        yield artifact;
                    }
                }
                Err(error) => eprintln!("Poll failed, retrying after ID {after}: {}", error.without_url()),
            }
            tokio::time::sleep(delay).await;
        }
    }
}

async fn fetch(client: &Client, url: &Url, after: u64) -> reqwest::Result<Vec<Artifact>> {
    client
        .get(url.clone())
        .query(&[("after", after)])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1).peekable();
    let signing_only = args.next_if(|s| s == "--signing-only").is_some();
    let client = Client::builder().timeout(Duration::from_secs(10));
    if let Some(endpoint) = args.next() {
        let url = Url::parse(&endpoint)?;
        if args.next().is_some() || !matches!(url.scheme(), "http" | "https") {
            return Err("usage: artifact_watch [--signing-only] [URL]".into());
        }
        let incoming = poll_artifacts(client.build()?, url, Duration::from_secs(5));
        watch(incoming, signing_only).await
    } else {
        let url = demo::start().await?;
        let incoming = poll_artifacts(client.no_proxy().build()?, url, Duration::from_millis(250));
        tokio::time::timeout(
            Duration::from_secs(10),
            watch(incoming.take(5), signing_only),
        )
        .await?
    }
}
