// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use carbide_network_provider_api::v1 as pb;
use pb::network_provider_client::NetworkProviderClient;
use tokio_stream::StreamExt;
use tonic::codegen::http::uri::InvalidUri;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity};
use tonic::{Code, Response, Status};

use crate::{
    Capabilities, ChangedObject, Enforcement, Event, EventStream, LeafSubnet, MembershipChange,
    NetworkProvider, NetworkProviderError, PortContract, PortMembership, VrfRef, VrfSpec,
    VrfStatus, Witnesses,
};

#[cfg(test)]
mod tests;

// WatchEvents stays open indefinitely. Keepalive pings while a call is open bound how long a
// dead connection goes unnoticed.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);

/// How to reach a provider agent. NICo authenticates with a client certificate.
#[derive(Debug, Clone)]
pub struct GrpcConfig {
    /// The agent's `https` URL.
    pub endpoint: String,
    /// PEM CA bundle that signs the agent's certificate.
    pub ca_file: PathBuf,
    /// PEM certificate NICo presents to the agent.
    pub client_cert_file: PathBuf,
    /// PEM key of `client_cert_file`.
    pub client_key_file: PathBuf,
    /// Deadline for each call, including connecting.
    pub timeout: Duration,
}

/// Why a [`GrpcNetworkProvider`] could not be built.
#[derive(Debug, thiserror::Error)]
pub enum GrpcConfigError {
    /// The endpoint is not a valid URI.
    #[error("invalid endpoint")]
    InvalidEndpoint(#[source] InvalidUri),
    /// The endpoint, carried here, does not use `https`.
    #[error("endpoint {0} must use https")]
    NotHttps(String),
    /// A certificate or key file could not be read.
    #[error("failed to read {}", path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// Why reading failed.
        #[source]
        source: std::io::Error,
    },
    /// The certificates do not form a valid TLS configuration.
    #[error("invalid TLS configuration")]
    Tls(#[source] tonic::transport::Error),
}

/// [`NetworkProvider`] over gRPC with mTLS. The channel connects on first use, so an unreachable
/// agent fails calls, not construction.
#[derive(Debug, Clone)]
pub struct GrpcNetworkProvider {
    client: NetworkProviderClient<Channel>,
    timeout: Duration,
}

impl GrpcNetworkProvider {
    /// Builds a client for `config`. The PEM files are read once, so build a new client to pick up
    /// rotated credentials.
    pub async fn new(config: &GrpcConfig) -> Result<Self, GrpcConfigError> {
        let endpoint = Channel::from_shared(config.endpoint.clone())
            .map_err(GrpcConfigError::InvalidEndpoint)?;
        // tonic skips TLS for an http URI even when a TLS config is set.
        if endpoint.uri().scheme_str() != Some("https") {
            return Err(GrpcConfigError::NotHttps(config.endpoint.clone()));
        }
        let tls = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(read(&config.ca_file).await?))
            .identity(Identity::from_pem(
                read(&config.client_cert_file).await?,
                read(&config.client_key_file).await?,
            ));
        let channel = endpoint
            .tls_config(tls)
            .map_err(GrpcConfigError::Tls)?
            .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
            .keep_alive_timeout(KEEPALIVE_TIMEOUT)
            .connect_lazy();
        Ok(Self {
            client: NetworkProviderClient::new(channel),
            timeout: config.timeout,
        })
    }

    // tonic's own request timeout starts only once a connection is ready, so a hung connect or
    // TLS handshake would escape it.
    async fn call<T>(
        &self,
        call: impl Future<Output = Result<Response<T>, Status>>,
    ) -> Result<T, Status> {
        tokio::time::timeout(self.timeout, call)
            .await
            .map_err(|_| {
                Status::deadline_exceeded(format!("no response within {:?}", self.timeout))
            })?
            .map(Response::into_inner)
    }
}

async fn read(path: &Path) -> Result<Vec<u8>, GrpcConfigError> {
    tokio::fs::read(path)
        .await
        .map_err(|source| GrpcConfigError::Read {
            path: path.to_owned(),
            source,
        })
}

#[async_trait]
impl NetworkProvider for GrpcNetworkProvider {
    async fn get_capabilities(&self) -> Result<Capabilities, NetworkProviderError> {
        let request = pb::GetCapabilitiesRequest {};
        Ok(self
            .call(self.client.clone().get_capabilities(request))
            .await?
            .into())
    }

    async fn ensure_vrf(
        &self,
        vrf: &VrfSpec,
        request_id: &str,
    ) -> Result<(), NetworkProviderError> {
        let request = pb::EnsureVrfRequest {
            vrf: Some(vrf.clone().into()),
            request_id: request_id.to_owned(),
        };
        self.call(self.client.clone().ensure_vrf(request)).await?;
        Ok(())
    }

    async fn delete_vrf(&self, name: &str, request_id: &str) -> Result<(), NetworkProviderError> {
        let request = pb::DeleteVrfRequest {
            name: name.to_owned(),
            request_id: request_id.to_owned(),
        };
        self.call(self.client.clone().delete_vrf(request)).await?;
        Ok(())
    }

    async fn list_vrfs(&self) -> Result<Vec<VrfRef>, NetworkProviderError> {
        let request = pb::ListVrfsRequest {};
        let response = self.call(self.client.clone().list_vrfs(request)).await?;
        Ok(response.vrfs.into_iter().map(Into::into).collect())
    }

    async fn set_port_membership(
        &self,
        change: &MembershipChange,
        request_id: &str,
    ) -> Result<Enforcement, NetworkProviderError> {
        let change = change.clone();
        let request = pb::SetPortMembershipRequest {
            port: change.port,
            vrf: change.vrf.unwrap_or_default(),
            previous_vrf: change.previous_vrf.unwrap_or_default(),
            witnesses: Some(change.witnesses.into()),
            contract: Some(change.contract.into()),
            request_id: request_id.to_owned(),
        };
        let response = self
            .call(self.client.clone().set_port_membership(request))
            .await
            .map_err(|status| match status.code() {
                Code::FailedPrecondition => {
                    NetworkProviderError::WitnessMismatch(status.message().to_owned())
                }
                _ => status.into(),
            })?;
        Ok(response.enforced.map(Into::into).unwrap_or_default())
    }

    async fn list_port_memberships(
        &self,
        vrf: Option<&str>,
    ) -> Result<Vec<PortMembership>, NetworkProviderError> {
        let request = pb::ListPortMembershipsRequest {
            vrf: vrf.unwrap_or_default().to_owned(),
        };
        let response = self
            .call(self.client.clone().list_port_memberships(request))
            .await?;
        Ok(response.memberships.into_iter().map(Into::into).collect())
    }

    async fn get_vrf_status(&self, name: &str) -> Result<Option<VrfStatus>, NetworkProviderError> {
        let request = pb::GetVrfStatusRequest {
            name: name.to_owned(),
        };
        let status = self
            .call(self.client.clone().get_vrf_status(request))
            .await?;
        Ok(status.present.then_some(VrfStatus {
            programmed: status.programmed,
            nodes: status.nodes,
            operational_state: status.operational_state,
            detail: status.detail,
        }))
    }

    async fn watch_events(&self) -> Result<EventStream, NetworkProviderError> {
        let request = pb::WatchEventsRequest {};
        let events = self.call(self.client.clone().watch_events(request)).await?;
        Ok(Box::pin(events.map(|event| Event::try_from(event?))))
    }
}

impl From<Status> for NetworkProviderError {
    fn from(status: Status) -> Self {
        let message = status.message().to_owned();
        match status.code() {
            Code::Unimplemented => Self::Unsupported(message),
            Code::InvalidArgument => Self::Invalid(message),
            Code::PermissionDenied => Self::PermissionDenied(message),
            code => Self::Unavailable(format!("{code:?}: {message}")),
        }
    }
}

impl From<VrfSpec> for pb::VrfSpec {
    fn from(vrf: VrfSpec) -> Self {
        Self {
            name: vrf.name,
            nico_vpc_id: vrf.nico_vpc_id,
            subnet: vrf.subnet.to_string(),
            gateway: vrf.gateway.to_string(),
            vni: vrf.vni,
            vlan: vrf.vlan.map_or(0, u32::from),
            leaf_subnets: vrf
                .leaf_subnets
                .into_iter()
                .map(|(leaf, subnet)| (leaf, subnet.into()))
                .collect(),
            peers: vrf.peers.into_iter().collect(),
        }
    }
}

impl From<LeafSubnet> for pb::LeafSubnet {
    fn from(subnet: LeafSubnet) -> Self {
        Self {
            subnet: subnet.subnet.to_string(),
            gateway: subnet.gateway.to_string(),
        }
    }
}

impl From<Witnesses> for pb::Witnesses {
    fn from(witnesses: Witnesses) -> Self {
        Self {
            expected_macs: witnesses
                .expected_macs
                .iter()
                .map(ToString::to_string)
                .collect(),
            expected_lldp: witnesses.expected_lldp.map(|lldp| pb::LldpNeighbor {
                chassis_id: lldp.chassis_id,
                port_id: lldp.port_id,
            }),
        }
    }
}

impl From<PortContract> for pb::PortContract {
    fn from(contract: PortContract) -> Self {
        Self {
            allowed_macs: contract
                .allowed_macs
                .iter()
                .map(ToString::to_string)
                .collect(),
            allowed_ips: contract
                .allowed_ips
                .iter()
                .map(ToString::to_string)
                .collect(),
            dhcp_snooping: contract.dhcp_snooping,
            storm_control: contract.storm_control,
            isolated_port: contract.isolated_port,
        }
    }
}

impl From<pb::Capabilities> for Capabilities {
    fn from(capabilities: pb::Capabilities) -> Self {
        Self {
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
        }
    }
}

impl From<pb::Enforcement> for Enforcement {
    fn from(enforcement: pb::Enforcement) -> Self {
        Self {
            mac_limit: enforcement.mac_limit,
            ip_source_guard: enforcement.ip_source_guard,
            dhcp_snooping: enforcement.dhcp_snooping,
            storm_control: enforcement.storm_control,
            isolated_port: enforcement.isolated_port,
        }
    }
}

impl From<pb::PortMembership> for PortMembership {
    fn from(membership: pb::PortMembership) -> Self {
        Self {
            port: membership.port,
            vrf: (!membership.vrf.is_empty()).then_some(membership.vrf),
            enforced: membership.enforced.map(Into::into).unwrap_or_default(),
        }
    }
}

impl From<pb::VrfRef> for VrfRef {
    fn from(vrf: pb::VrfRef) -> Self {
        Self {
            name: vrf.name,
            nico_vpc_id: vrf.nico_vpc_id,
        }
    }
}

impl TryFrom<pb::Event> for Event {
    type Error = NetworkProviderError;

    fn try_from(event: pb::Event) -> Result<Self, Self::Error> {
        let object = match event.object {
            Some(pb::event::Object::Vrf(name)) => ChangedObject::Vrf(name),
            Some(pb::event::Object::Port(name)) => ChangedObject::Port(name),
            None => {
                return Err(NetworkProviderError::Unavailable(
                    "event without an object".to_owned(),
                ));
            }
        };
        Ok(Self {
            object,
            request_id: (!event.request_id.is_empty()).then_some(event.request_id),
        })
    }
}
