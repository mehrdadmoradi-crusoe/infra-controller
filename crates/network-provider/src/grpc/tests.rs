// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;
use std::time::Duration;

use carbide_network_provider_api::{CONTRACT_VERSION, v1alpha1 as pb};
use pb::network_provider_server::NetworkProviderServer;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};

use super::{GrpcConfig, GrpcNetworkProvider, NetworkProviderService};
use crate::conformance::{Fixture, verify_provider};
use crate::{
    Capabilities, InMemoryConfig, InMemoryNetworkProvider, NetworkProvider, NetworkProviderError,
};

fn authority() -> (String, Issuer<'static, KeyPair>) {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate().expect("generate CA key");
    let certificate = params.self_signed(&key).expect("sign CA certificate");
    (certificate.pem(), Issuer::new(params, key))
}

fn issue(issuer: &Issuer<'static, KeyPair>, name: &str) -> (String, String) {
    let params = CertificateParams::new(vec![name.to_owned()]).expect("certificate name");
    let key = KeyPair::generate().expect("generate key");
    let certificate = params.signed_by(&key, issuer).expect("sign certificate");
    (certificate.pem(), key.serialize_pem())
}

// Serves `provider` over mTLS on a loopback port. Returns a client config with a certificate the
// server trusts, and the directory holding its files.
async fn serve(provider: Arc<dyn NetworkProvider>) -> (TempDir, GrpcConfig) {
    // The workspace builds rustls with two crypto providers, so its server TLS needs a default.
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let (ca, issuer) = authority();
    let (server_cert, server_key) = issue(&issuer, "127.0.0.1");
    let (client_cert, client_key) = issue(&issuer, "nico");
    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(server_cert, server_key))
        .client_ca_root(Certificate::from_pem(&ca));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local address");
    let server = Server::builder()
        .tls_config(tls)
        .expect("server TLS")
        .add_service(NetworkProviderServer::new(NetworkProviderService(provider)))
        .serve_with_incoming(TcpListenerStream::new(listener));
    tokio::spawn(server);

    let dir = TempDir::new().expect("temporary directory");
    let write = |name: &str, pem: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, pem).expect("write PEM file");
        path
    };
    let config = GrpcConfig {
        endpoint: format!("https://{address}").parse().expect("valid URI"),
        ca_file: write("ca.pem", &ca),
        client_cert_file: write("client.pem", &client_cert),
        client_key_file: write("client.key", &client_key),
        timeout: Duration::from_secs(10),
    };
    (dir, config)
}

// Paused time would jump ahead while a call waits on the socket, so these tests run in real
// time, with a short timeout to keep the supersession wait short.
fn fixture() -> Fixture {
    Fixture {
        ready_timeout: Duration::from_secs(1),
        ..Fixture::default()
    }
}

#[tokio::test]
async fn passes_conformance_over_mtls() {
    let fixture = fixture();
    let in_memory = InMemoryNetworkProvider::new(InMemoryConfig::for_conformance(&fixture));
    let (_dir, config) = serve(Arc::new(in_memory)).await;
    let provider = GrpcNetworkProvider::new(&config).await.expect("client");
    verify_provider(&provider, &fixture).await;
}

// The refusals of undeclared capabilities cross the wire as UNIMPLEMENTED.
#[tokio::test]
async fn passes_conformance_without_optional_capabilities_over_mtls() {
    let fixture = fixture();
    let in_memory = InMemoryNetworkProvider::new(InMemoryConfig {
        capabilities: Capabilities {
            contract_version: CONTRACT_VERSION.to_owned(),
            adapter: "in-memory".to_owned(),
            ipv4: true,
            bridged_segments: true,
            ..Capabilities::default()
        },
        ..InMemoryConfig::for_conformance(&fixture)
    });
    let (_dir, config) = serve(Arc::new(in_memory)).await;
    let provider = GrpcNetworkProvider::new(&config).await.expect("client");
    verify_provider(&provider, &fixture).await;
}

#[tokio::test]
async fn refuses_a_client_certificate_from_another_ca() {
    let in_memory = InMemoryNetworkProvider::new(InMemoryConfig::new(
        "192.0.2.0/24".parse().expect("valid pool"),
        None,
    ));
    let (_dir, config) = serve(Arc::new(in_memory)).await;
    let (_, other_issuer) = authority();
    let (cert, key) = issue(&other_issuer, "nico");
    std::fs::write(&config.client_cert_file, cert).expect("write client certificate");
    std::fs::write(&config.client_key_file, key).expect("write client key");
    let provider = GrpcNetworkProvider::new(&config).await.expect("client");
    let error = provider
        .get_capabilities()
        .await
        .expect_err("untrusted client accepted");
    // tonic reports the refused handshake as an UNKNOWN transport error.
    assert!(
        matches!(error, NetworkProviderError::Unavailable(_)),
        "{error}"
    );
}
