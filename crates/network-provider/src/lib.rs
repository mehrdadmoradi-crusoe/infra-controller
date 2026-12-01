// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! NICo's side of the network provider contract, `network_provider.v1`.
//!
//! A network provider realizes NICo's tenant networks on the switching fabric through its own
//! controller. NICo calls it through [`NetworkProvider`], whose methods map one to one to the
//! RPCs of the contract. [`GrpcNetworkProvider`] calls a provider agent over mTLS, and
//! [`InMemoryNetworkProvider`] keeps the fabric in memory for tests and development. With the
//! `test-support` feature, `conformance` checks any implementation against the contract.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::pin::Pin;

use async_trait::async_trait;
use ipnetwork::IpNetwork;
use mac_address::MacAddress;
use tokio_stream::Stream;

#[cfg(any(test, feature = "test-support"))]
pub mod conformance;
mod grpc;
mod in_memory;

pub use grpc::{GrpcConfig, GrpcConfigError, GrpcNetworkProvider};
pub use in_memory::InMemoryNetworkProvider;

/// The calls NICo makes on a network provider, one per RPC of `network_provider.v1`.
///
/// Mutating calls take the NICo request id that the provider records on its downstream changes.
#[async_trait]
pub trait NetworkProvider: Send + Sync + std::fmt::Debug {
    /// Returns the contract version, the adapter identity and the declared capabilities.
    async fn get_capabilities(&self) -> Result<Capabilities, NetworkProviderError>;

    /// Creates the VRF or converges it to `vrf`, including its peers. A call that finds the VRF
    /// converged makes no downstream writes.
    async fn ensure_vrf(&self, vrf: &VrfSpec, request_id: &str)
    -> Result<(), NetworkProviderError>;

    /// Moves the VRF's ports to quarantine, then removes everything the provider created for it.
    /// Deleting a VRF that does not exist succeeds.
    async fn delete_vrf(&self, name: &str, request_id: &str) -> Result<(), NetworkProviderError>;

    /// Lists the VRFs the provider owns, the input to garbage collection.
    async fn list_vrfs(&self) -> Result<Vec<VrfRef>, NetworkProviderError>;

    /// Moves a port into a tenant VRF or into quarantine, applies its contract and returns what
    /// the switch enforces.
    async fn set_port_membership(
        &self,
        change: &MembershipChange,
        request_id: &str,
    ) -> Result<Enforcement, NetworkProviderError>;

    /// Lists managed ports where the switches realize them, or only those in `vrf`.
    async fn list_port_memberships(
        &self,
        vrf: Option<&str>,
    ) -> Result<Vec<PortMembership>, NetworkProviderError>;

    /// Returns the realized state of a VRF, or `None` when the provider has no such VRF.
    async fn get_vrf_status(&self, name: &str) -> Result<Option<VrfStatus>, NetworkProviderError>;

    /// Streams changes to provider-owned objects and managed ports. Needs `events`.
    async fn watch_events(&self) -> Result<EventStream, NetworkProviderError>;
}

/// A failed provider call, classified by how NICo reacts to it.
#[derive(Debug, thiserror::Error)]
pub enum NetworkProviderError {
    /// The call needs a capability the provider does not declare (`UNIMPLEMENTED`).
    #[error("not supported by the provider: {0}")]
    Unsupported(String),
    /// A move into a tenant VRF was refused because a witness disagrees with the switch or the
    /// switch has learned nothing on the port (`FAILED_PRECONDITION` on `SetPortMembership`).
    #[error("witness mismatch: {0}")]
    WitnessMismatch(String),
    /// The intent is malformed (`INVALID_ARGUMENT`).
    #[error("invalid intent: {0}")]
    Invalid(String),
    /// NICo's identity is not on the agent's allow-list (`PERMISSION_DENIED`).
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    /// The controller or agent failed, or a downstream job has not finished (`UNAVAILABLE`, and
    /// any status the contract does not define). NICo retries on a later pass.
    #[error("provider unavailable: {0}")]
    Unavailable(String),
}

/// What a provider declares it can do. NICo relies only on what is declared.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// Semantic version of the contract the provider implements.
    pub contract_version: String,
    /// Adapter identity, for status pages and logs.
    pub adapter: String,
    /// Exchanges routes between a VRF and the VRFs in its `peers`.
    pub peering: bool,
    /// Runs a distributed gateway on every leaf that carries the VRF.
    pub anycast_gateway: bool,
    /// Renders [`VrfSpec::leaf_subnets`].
    pub leaf_subnets: bool,
    /// Chooses the VLAN itself; NICo supplies only the VNI.
    pub vlan_translation: bool,
    /// Enforces [`PortContract::allowed_macs`].
    pub mac_limit: bool,
    /// Enforces [`PortContract::allowed_ips`].
    pub ip_source_guard: bool,
    /// Enforces [`PortContract::dhcp_snooping`].
    pub dhcp_snooping: bool,
    /// Enforces [`PortContract::storm_control`].
    pub storm_control: bool,
    /// Enforces [`PortContract::isolated_port`].
    pub isolated_ports: bool,
    /// Evaluates [`Witnesses::expected_lldp`].
    pub lldp_witness: bool,
    /// Evaluates [`Witnesses::expected_macs`].
    pub mac_witness: bool,
    /// [`NetworkProvider::watch_events`] produces events.
    pub events: bool,
}

/// A tenant VRF as NICo intends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VrfSpec {
    /// Provider-facing name, unique per site.
    pub name: String,
    /// The NICo VPC the VRF realizes.
    pub nico_vpc_id: String,
    /// VRF-wide subnet.
    pub subnet: IpNetwork,
    /// Gateway address inside `subnet`.
    pub gateway: IpAddr,
    /// The VPC's VNI.
    pub vni: u32,
    /// VLAN for the host-facing segment, or `None` to let the provider pick a leaf-local one.
    /// Ignored by a provider that declares `vlan_translation`.
    pub vlan: Option<u16>,
    /// Per-leaf subnets by leaf name; every other leaf renders `subnet`. Needs `leaf_subnets`
    /// when not empty.
    pub leaf_subnets: BTreeMap<String, LeafSubnet>,
    /// The VRFs this one exchanges routes with. Ensuring the VRF withdraws any other peering.
    /// Needs `peering` when not empty.
    pub peers: BTreeSet<String>,
}

/// One leaf's subnet in a VRF with per-leaf subnets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafSubnet {
    /// The leaf's subnet.
    pub subnet: IpNetwork,
    /// Gateway address inside `subnet`.
    pub gateway: IpAddr,
}

/// A VRF the provider owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VrfRef {
    /// The VRF name.
    pub name: String,
    /// The NICo VPC the VRF was created for.
    pub nico_vpc_id: String,
}

/// A move of one port into a tenant VRF or into quarantine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MembershipChange {
    /// The provider's name for the port.
    pub port: String,
    /// The target VRF, or `None` for quarantine. A move into quarantine is never refused.
    pub vrf: Option<String>,
    /// The VRF the port is leaving, when NICo knows it.
    pub previous_vrf: Option<String>,
    /// Checked before a move into a tenant VRF.
    pub witnesses: Witnesses,
    /// Applied with the move. Sending the port's current VRF with a changed contract re-applies
    /// the contract.
    pub contract: PortContract,
}

/// Evidence that a port is cabled to the expected host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Witnesses {
    /// MAC addresses of the host's NICs. The switch must have learned one of them on the port.
    pub expected_macs: Vec<MacAddress>,
    /// The LLDP neighbor the host reported for its NIC on this port.
    pub expected_lldp: Option<LldpNeighbor>,
}

/// An LLDP neighbor as a host reports it: the switch and port it is cabled to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LldpNeighbor {
    /// The switch's chassis id.
    pub chassis_id: String,
    /// The switch port's id.
    pub port_id: String,
}

/// Per-port constraints NICo declares for a host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortContract {
    /// MAC addresses allowed on the port. Empty allows any.
    pub allowed_macs: Vec<MacAddress>,
    /// IP addresses allowed on the port. Empty allows any.
    pub allowed_ips: Vec<IpAddr>,
    /// Applies DHCP snooping.
    pub dhcp_snooping: bool,
    /// Applies storm control.
    pub storm_control: bool,
    /// Applies port isolation.
    pub isolated_port: bool,
}

impl PortContract {
    /// What a provider with `capabilities` enforces for this contract, which is what NICo expects
    /// the provider to report.
    pub fn expected_enforcement(&self, capabilities: &Capabilities) -> Enforcement {
        Enforcement {
            mac_limit: capabilities.mac_limit && !self.allowed_macs.is_empty(),
            ip_source_guard: capabilities.ip_source_guard && !self.allowed_ips.is_empty(),
            dhcp_snooping: capabilities.dhcp_snooping && self.dhcp_snooping,
            storm_control: capabilities.storm_control && self.storm_control,
            isolated_port: capabilities.isolated_ports && self.isolated_port,
        }
    }
}

/// The constraints the switch enforces on a port.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Enforcement {
    /// [`PortContract::allowed_macs`] is enforced.
    pub mac_limit: bool,
    /// [`PortContract::allowed_ips`] is enforced.
    pub ip_source_guard: bool,
    /// DHCP snooping is applied.
    pub dhcp_snooping: bool,
    /// Storm control is applied.
    pub storm_control: bool,
    /// Port isolation is applied.
    pub isolated_port: bool,
}

/// Where a managed port is realized on the switches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortMembership {
    /// The provider's name for the port.
    pub port: String,
    /// The VRF the port is in, or `None` for quarantine.
    pub vrf: Option<String>,
    /// What the switch enforces on the port.
    pub enforced: Enforcement,
}

/// The realized state of a VRF.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VrfStatus {
    /// The VRF is deployed to the switches.
    pub programmed: bool,
    /// Switches that carry the VRF.
    pub nodes: Vec<String>,
    /// The provider's operational state, for operators.
    pub operational_state: String,
    /// Provider-specific detail, stored without interpretation.
    pub detail: String,
}

/// A change to a provider-owned object or a managed port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// What changed.
    pub object: ChangedObject,
    /// The NICo request id that caused the change, or `None` for a change NICo did not request.
    pub request_id: Option<String>,
}

/// The object an [`Event`] is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangedObject {
    /// A VRF the provider owns, by name.
    Vrf(String),
    /// A managed port, by name.
    Port(String),
}

/// The stream [`NetworkProvider::watch_events`] returns.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<Event, NetworkProviderError>> + Send>>;
