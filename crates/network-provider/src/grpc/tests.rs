// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fmt::Display;
use std::pin::Pin;
use std::str::FromStr;
use std::time::Duration;

use carbide_network_provider_api::{CONTRACT_VERSION, v1 as pb};
use pb::network_provider_server::NetworkProviderServer;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tokio_stream::{Stream, StreamExt};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic::{Request, Response, Status};

use super::{GrpcConfig, GrpcNetworkProvider};
use crate::conformance::{Fixture, verify_provider};
use crate::{
    Capabilities, ChangedObject, Enforcement, InMemoryNetworkProvider, LeafSubnet, LldpNeighbor,
    MembershipChange, NetworkProvider, NetworkProviderError, PortContract, VrfSpec, Witnesses,
};

// Serves an in-memory provider over the contract, with the status codes of design section 3.3.
struct Agent(InMemoryNetworkProvider);

fn status(error: NetworkProviderError) -> Status {
    match error {
        NetworkProviderError::Unsupported(message) => Status::unimplemented(message),
        NetworkProviderError::WitnessMismatch(message) => Status::failed_precondition(message),
        NetworkProviderError::Invalid(message) => Status::invalid_argument(message),
        NetworkProviderError::PermissionDenied(message) => Status::permission_denied(message),
        NetworkProviderError::Unavailable(message) => Status::unavailable(message),
    }
}

fn parse<T: FromStr<Err: Display>>(value: &str) -> Result<T, Status> {
    value
        .parse()
        .map_err(|error| Status::invalid_argument(format!("{value}: {error}")))
}

fn enforcement(enforced: Enforcement) -> pb::Enforcement {
    pb::Enforcement {
        mac_limit: enforced.mac_limit,
        ip_source_guard: enforced.ip_source_guard,
        dhcp_snooping: enforced.dhcp_snooping,
        storm_control: enforced.storm_control,
        isolated_port: enforced.isolated_port,
    }
}

#[tonic::async_trait]
impl pb::network_provider_server::NetworkProvider for Agent {
    async fn get_capabilities(
        &self,
        _: Request<pb::GetCapabilitiesRequest>,
    ) -> Result<Response<pb::Capabilities>, Status> {
        let capabilities = self.0.get_capabilities().await.map_err(status)?;
        Ok(Response::new(pb::Capabilities {
            contract_version: capabilities.contract_version,
            adapter: capabilities.adapter,
            peering: capabilities.peering,
            anycast_gateway: capabilities.anycast_gateway,
            leaf_subnets: capabilities.leaf_subnets,
            vlan_translation: capabilities.vlan_translation,
            mac_limit: capabilities.mac_limit,
            ip_source_guard: capabilities.ip_source_guard,
            dhcp_snooping: capabilities.dhcp_snooping,
            storm_control: capabilities.storm_control,
            isolated_ports: capabilities.isolated_ports,
            lldp_witness: capabilities.lldp_witness,
            mac_witness: capabilities.mac_witness,
            events: capabilities.events,
        }))
    }

    async fn ensure_vrf(
        &self,
        request: Request<pb::EnsureVrfRequest>,
    ) -> Result<Response<pb::EnsureVrfResponse>, Status> {
        let request = request.into_inner();
        let vrf = request.vrf.unwrap_or_default();
        let leaf_subnets = vrf
            .leaf_subnets
            .into_iter()
            .map(|(leaf, subnet)| {
                let subnet = LeafSubnet {
                    subnet: parse(&subnet.subnet)?,
                    gateway: parse(&subnet.gateway)?,
                };
                Ok((leaf, subnet))
            })
            .collect::<Result<_, Status>>()?;
        let vrf = VrfSpec {
            name: vrf.name,
            nico_vpc_id: vrf.nico_vpc_id,
            subnet: parse(&vrf.subnet)?,
            gateway: parse(&vrf.gateway)?,
            vni: vrf.vni,
            vlan: u16::try_from(vrf.vlan).ok().filter(|&vlan| vlan != 0),
            leaf_subnets,
            peers: vrf.peers.into_iter().collect(),
        };
        self.0
            .ensure_vrf(&vrf, &request.request_id)
            .await
            .map_err(status)?;
        Ok(Response::new(pb::EnsureVrfResponse {}))
    }

    async fn delete_vrf(
        &self,
        request: Request<pb::DeleteVrfRequest>,
    ) -> Result<Response<pb::DeleteVrfResponse>, Status> {
        let request = request.into_inner();
        self.0
            .delete_vrf(&request.name, &request.request_id)
            .await
            .map_err(status)?;
        Ok(Response::new(pb::DeleteVrfResponse {}))
    }

    async fn list_vrfs(
        &self,
        _: Request<pb::ListVrfsRequest>,
    ) -> Result<Response<pb::ListVrfsResponse>, Status> {
        let vrfs = self.0.list_vrfs().await.map_err(status)?;
        Ok(Response::new(pb::ListVrfsResponse {
            vrfs: vrfs
                .into_iter()
                .map(|vrf| pb::VrfRef {
                    name: vrf.name,
                    nico_vpc_id: vrf.nico_vpc_id,
                })
                .collect(),
        }))
    }

    async fn set_port_membership(
        &self,
        request: Request<pb::SetPortMembershipRequest>,
    ) -> Result<Response<pb::SetPortMembershipResponse>, Status> {
        let request = request.into_inner();
        let witnesses = request.witnesses.unwrap_or_default();
        let contract = request.contract.unwrap_or_default();
        let change = MembershipChange {
            port: request.port,
            vrf: (!request.vrf.is_empty()).then_some(request.vrf),
            previous_vrf: (!request.previous_vrf.is_empty()).then_some(request.previous_vrf),
            witnesses: Witnesses {
                expected_macs: witnesses
                    .expected_macs
                    .iter()
                    .map(|mac| parse(mac))
                    .collect::<Result<_, _>>()?,
                expected_lldp: witnesses.expected_lldp.map(|lldp| LldpNeighbor {
                    chassis_id: lldp.chassis_id,
                    port_id: lldp.port_id,
                }),
            },
            contract: PortContract {
                allowed_macs: contract
                    .allowed_macs
                    .iter()
                    .map(|mac| parse(mac))
                    .collect::<Result<_, _>>()?,
                allowed_ips: contract
                    .allowed_ips
                    .iter()
                    .map(|ip| parse(ip))
                    .collect::<Result<_, _>>()?,
                dhcp_snooping: contract.dhcp_snooping,
                storm_control: contract.storm_control,
                isolated_port: contract.isolated_port,
            },
        };
        let enforced = self
            .0
            .set_port_membership(&change, &request.request_id)
            .await
            .map_err(status)?;
        Ok(Response::new(pb::SetPortMembershipResponse {
            enforced: Some(enforcement(enforced)),
        }))
    }

    async fn list_port_memberships(
        &self,
        request: Request<pb::ListPortMembershipsRequest>,
    ) -> Result<Response<pb::ListPortMembershipsResponse>, Status> {
        let vrf = request.into_inner().vrf;
        let memberships = self
            .0
            .list_port_memberships((!vrf.is_empty()).then_some(vrf.as_str()))
            .await
            .map_err(status)?;
        Ok(Response::new(pb::ListPortMembershipsResponse {
            memberships: memberships
                .into_iter()
                .map(|membership| pb::PortMembership {
                    port: membership.port,
                    vrf: membership.vrf.unwrap_or_default(),
                    enforced: Some(enforcement(membership.enforced)),
                })
                .collect(),
        }))
    }

    async fn get_vrf_status(
        &self,
        request: Request<pb::GetVrfStatusRequest>,
    ) -> Result<Response<pb::VrfStatus>, Status> {
        let name = request.into_inner().name;
        let status = self.0.get_vrf_status(&name).await.map_err(status)?;
        Ok(Response::new(status.map_or_else(
            pb::VrfStatus::default,
            |status| pb::VrfStatus {
                present: true,
                programmed: status.programmed,
                nodes: status.nodes,
                operational_state: status.operational_state,
                detail: status.detail,
            },
        )))
    }

    type WatchEventsStream = Pin<Box<dyn Stream<Item = Result<pb::Event, Status>> + Send>>;

    async fn watch_events(
        &self,
        _: Request<pb::WatchEventsRequest>,
    ) -> Result<Response<Self::WatchEventsStream>, Status> {
        let events = self.0.watch_events().await.map_err(status)?;
        Ok(Response::new(Box::pin(events.map(|event| {
            let event = event.map_err(status)?;
            let object = match event.object {
                ChangedObject::Vrf(name) => pb::event::Object::Vrf(name),
                ChangedObject::Port(name) => pb::event::Object::Port(name),
            };
            Ok(pb::Event {
                object: Some(object),
                request_id: event.request_id.unwrap_or_default(),
            })
        }))))
    }
}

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
// agent trusts, and the directory holding its files.
async fn serve(provider: InMemoryNetworkProvider) -> (TempDir, GrpcConfig) {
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
        .add_service(NetworkProviderServer::new(Agent(provider)))
        .serve_with_incoming(TcpListenerStream::new(listener));
    tokio::spawn(server);

    let dir = TempDir::new().expect("temporary directory");
    let write = |name: &str, pem: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, pem).expect("write PEM file");
        path
    };
    let config = GrpcConfig {
        endpoint: format!("https://{address}"),
        ca_file: write("ca.pem", &ca),
        client_cert_file: write("client.pem", &client_cert),
        client_key_file: write("client.key", &client_key),
        timeout: Duration::from_secs(10),
    };
    (dir, config)
}

// Paused time would jump ahead while a call waits on the socket, so these tests run in real
// time, with a short deploy timeout to keep the supersession wait short.
fn fixture() -> Fixture {
    Fixture {
        deploy_timeout: Duration::from_secs(1),
        ..Fixture::default()
    }
}

#[tokio::test]
async fn passes_conformance_over_mtls() {
    let fixture = fixture();
    let (_dir, config) = serve(InMemoryNetworkProvider::cabled(&fixture)).await;
    let provider = GrpcNetworkProvider::new(&config).await.expect("client");
    verify_provider(&provider, &fixture).await;
}

// The refusals of undeclared capabilities cross the wire as UNIMPLEMENTED.
#[tokio::test]
async fn passes_conformance_without_optional_capabilities_over_mtls() {
    let fixture = fixture();
    let in_memory = InMemoryNetworkProvider::cabled(&fixture);
    in_memory.set_capabilities(Capabilities {
        contract_version: CONTRACT_VERSION.to_owned(),
        ..Capabilities::default()
    });
    let (_dir, config) = serve(in_memory).await;
    let provider = GrpcNetworkProvider::new(&config).await.expect("client");
    verify_provider(&provider, &fixture).await;
}

#[tokio::test]
#[should_panic(expected = "invariant 6")]
async fn conformance_catches_moves_listed_before_they_deploy_over_mtls() {
    let fixture = fixture();
    let in_memory = InMemoryNetworkProvider::cabled(&fixture);
    in_memory.fail_after_apply(2);
    let (_dir, config) = serve(in_memory).await;
    let provider = GrpcNetworkProvider::new(&config).await.expect("client");
    verify_provider(&provider, &fixture).await;
}

#[tokio::test]
async fn refuses_a_client_certificate_from_another_ca() {
    let (_dir, config) = serve(InMemoryNetworkProvider::default()).await;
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
