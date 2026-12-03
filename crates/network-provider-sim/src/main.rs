// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Serves [`InMemoryNetworkProvider`] over the network provider contract with mTLS, so NICo can
//! run against an External VPC provider without a fabric. A plain HTTP admin endpoint injects
//! faults and reports the provider's state for test scripts.

#![cfg_attr(not(test), deny(dead_code_pub_in_binary))]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use carbide_network_provider::{InMemoryConfig, InMemoryNetworkProvider, NetworkProviderService};
use carbide_network_provider_api::v1alpha1::network_provider_server::NetworkProviderServer;
use clap::Parser;
use eyre::WrapErr;
use ipnetwork::{Ipv4Network, Ipv6Network};
use tokio::net::TcpListener;
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};

/// Serves an in-memory network provider over mTLS, with an admin endpoint for fault injection.
#[derive(Debug, Parser)]
struct Args {
    /// Address the provider agent listens on for NICo.
    #[arg(long, default_value = "127.0.0.1:50051")]
    listen: SocketAddr,
    /// PEM certificate the agent presents.
    #[arg(long)]
    server_cert: PathBuf,
    /// PEM key of the server certificate.
    #[arg(long)]
    server_key: PathBuf,
    /// PEM CA bundle that signs the certificates of the clients the agent accepts.
    #[arg(long)]
    client_ca: PathBuf,
    /// Supernet that IPv4 segment and delegated prefixes are carved from.
    #[arg(long)]
    ipv4_pool: Ipv4Network,
    /// Supernet that IPv6 prefixes are carved from. Without it the provider does not declare
    /// ipv6.
    #[arg(long)]
    ipv6_pool: Option<Ipv6Network>,
    /// How long a change takes to be realized, such as `2s`.
    #[arg(long, default_value = "0s", value_parser = humantime::parse_duration)]
    realize_delay: Duration,
    /// Address of the admin endpoint. It has no authentication, so keep it on loopback.
    #[arg(long, default_value = "127.0.0.1:50052")]
    admin_listen: SocketAddr,
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    tracing_subscriber::fmt::init();
    let args = Args::parse();
    // The workspace builds rustls with two crypto providers, so the server's TLS needs a default.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .ok();
    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(
            read(&args.server_cert)?,
            read(&args.server_key)?,
        ))
        .client_ca_root(Certificate::from_pem(read(&args.client_ca)?));
    let provider = Arc::new(InMemoryNetworkProvider::new(InMemoryConfig {
        realize_delay: args.realize_delay,
        ..InMemoryConfig::new(args.ipv4_pool, args.ipv6_pool)
    }));
    let grpc = Server::builder()
        .tls_config(tls)
        .wrap_err("invalid TLS configuration")?
        .add_service(NetworkProviderServer::new(NetworkProviderService(
            provider.clone(),
        )))
        .serve(args.listen);
    let admin_listener = TcpListener::bind(args.admin_listen)
        .await
        .wrap_err_with(|| format!("failed to listen on {}", args.admin_listen))?;
    tracing::info!(
        listen = %args.listen,
        admin = %args.admin_listen,
        "serving the in-memory network provider"
    );
    tokio::try_join!(async { grpc.await.wrap_err("gRPC server failed") }, async {
        axum::serve(admin_listener, admin(provider))
            .await
            .wrap_err("admin server failed")
    },)?;
    Ok(())
}

fn read(path: &std::path::Path) -> eyre::Result<Vec<u8>> {
    std::fs::read(path).wrap_err_with(|| format!("failed to read {}", path.display()))
}

type Provider = Arc<InMemoryNetworkProvider>;

fn admin(provider: Provider) -> Router {
    Router::new()
        .route(
            "/state",
            get(|State(provider): State<Provider>| async move { Json(provider.snapshot()) }),
        )
        .route(
            "/fail/{count}",
            post(
                |State(provider): State<Provider>, Path(count): Path<usize>| async move {
                    provider.fail_next(count);
                },
            ),
        )
        .route(
            "/lose/{count}",
            post(
                |State(provider): State<Provider>, Path(count): Path<usize>| async move {
                    provider.lose_next(count);
                },
            ),
        )
        .route(
            "/pause",
            post(|State(provider): State<Provider>| async move { provider.pause() }),
        )
        .route(
            "/resume",
            post(|State(provider): State<Provider>| async move { provider.resume() }),
        )
        .with_state(provider)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use axum::body::{Body, Bytes, to_bytes};
    use axum::http::{Request, StatusCode};
    use carbide_network_provider::{NetworkProvider, NetworkProviderError, VpcSpec};
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    async fn send(router: &Router, method: &str, uri: &str) -> Bytes {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("request");
        let response = router.clone().oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::OK, "{method} {uri}");
        to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body")
    }

    async fn state(router: &Router) -> Value {
        serde_json::from_slice(&send(router, "GET", "/state").await).expect("state is JSON")
    }

    #[tokio::test]
    async fn admin_injects_faults_and_reports_the_state() {
        let provider = Arc::new(InMemoryNetworkProvider::new(InMemoryConfig::new(
            "192.0.2.0/24".parse().expect("valid pool"),
            None,
        )));
        let router = admin(provider.clone());
        let vpc = VpcSpec {
            nico_vpc_id: "vpc".to_owned(),
            tenant: "tenant".to_owned(),
            name: "vpc".to_owned(),
            import_from: BTreeSet::new(),
        };

        send(&router, "POST", "/fail/1").await;
        let failed = provider.ensure_vpc(&vpc, "failed").await;
        assert!(
            matches!(failed, Err(NetworkProviderError::Unavailable(_))),
            "{failed:?}"
        );
        assert_eq!(state(&router).await["vpcs"], Value::Array(Vec::new()));

        send(&router, "POST", "/lose/1").await;
        let lost = provider.ensure_vpc(&vpc, "lost").await;
        assert!(
            matches!(lost, Err(NetworkProviderError::Unavailable(_))),
            "{lost:?}"
        );
        assert_eq!(state(&router).await["changes"][0]["request_id"], "lost");

        send(&router, "POST", "/pause").await;
        let renamed = VpcSpec {
            name: "renamed".to_owned(),
            ..vpc
        };
        provider
            .ensure_vpc(&renamed, "rename")
            .await
            .expect("EnsureVpc");
        assert_eq!(
            state(&router).await["vpcs"][0]["status"]["state"],
            "Pending"
        );
        send(&router, "POST", "/resume").await;
        assert_eq!(state(&router).await["vpcs"][0]["status"]["state"], "Ready");
    }
}
