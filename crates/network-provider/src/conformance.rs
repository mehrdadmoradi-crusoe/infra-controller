// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Checks a [`NetworkProvider`] against the invariants of the contract.
//!
//! [`verify_provider`] uses only the trait, so it runs against the in-memory provider and, through
//! [`GrpcNetworkProvider`](crate::GrpcNetworkProvider), against a live agent. A failed check panics
//! and names the invariant it violates. For a capability the provider does not declare, the suite
//! checks that the provider refuses calls that need it.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use carbide_network_provider_api::CONTRACT_VERSION;
use mac_address::MacAddress;
use tokio::time::{Instant, sleep, timeout};
use tokio_stream::StreamExt;

use crate::{
    Capabilities, ChangedObject, Enforcement, EventStream, LeafSubnet, LldpNeighbor,
    MembershipChange, NetworkProvider, NetworkProviderError, PortContract, PortMembership, VrfRef,
    VrfSpec, Witnesses,
};

// How often the suite repeats a call the provider has not finished deploying.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// The VRFs and ports the suite uses on the provider.
#[derive(Debug, Clone)]
pub struct Fixture {
    /// Two VRFs the suite creates, peers with each other and deletes. Their names must be unused
    /// on the provider and their `peers` empty. Their per-leaf subnets, if any, are checked
    /// against the `leaf_subnets` capability.
    pub vrfs: [VrfSpec; 2],
    /// Two managed ports in quarantine, each cabled to a different host.
    pub ports: [FixturePort; 2],
    /// A contract for the host on the first port, applied to check enforcement.
    pub contract: PortContract,
    /// The longest a move or a VRF change takes to deploy. The suite repeats an unfinished call
    /// until then, and waits this long before checking that a superseded one never took effect.
    pub deploy_timeout: Duration,
}

/// A managed port and the host cabled to it.
#[derive(Debug, Clone)]
pub struct FixturePort {
    /// The provider's name for the port.
    pub name: String,
    /// Witnesses that match the host on the port.
    pub witnesses: Witnesses,
}

impl Default for Fixture {
    /// Documentation prefixes (RFC 5737) and MAC addresses (RFC 7042).
    fn default() -> Self {
        let vrf = |name: &str, subnet: &str, vni| VrfSpec {
            name: format!("conformance-{name}"),
            nico_vpc_id: format!("conformance-vpc-{name}"),
            subnet: format!("{subnet}.0/24").parse().expect("valid subnet"),
            gateway: format!("{subnet}.1").parse().expect("valid gateway"),
            vni,
            vlan: None,
            leaf_subnets: BTreeMap::new(),
            peers: BTreeSet::new(),
        };
        let port = |leaf: &str, mac: u8| FixturePort {
            name: format!("{leaf}:Ethernet1"),
            witnesses: Witnesses {
                expected_macs: vec![MacAddress::new([0x00, 0x00, 0x5e, 0x00, 0x53, mac])],
                expected_lldp: Some(LldpNeighbor {
                    chassis_id: leaf.to_owned(),
                    port_id: "Ethernet1".to_owned(),
                }),
            },
        };
        let mut a = vrf("a", "192.0.2", 10001);
        a.leaf_subnets.insert(
            "leaf1".to_owned(),
            LeafSubnet {
                subnet: "203.0.113.0/24".parse().expect("valid subnet"),
                gateway: "203.0.113.1".parse().expect("valid gateway"),
            },
        );
        let host = port("leaf1", 0x01);
        Self {
            contract: PortContract {
                allowed_macs: host.witnesses.expected_macs.clone(),
                allowed_ips: vec!["192.0.2.10".parse().expect("valid address")],
                dhcp_snooping: true,
                storm_control: true,
                isolated_port: true,
            },
            vrfs: [a, vrf("b", "198.51.100", 10002)],
            ports: [host, port("leaf2", 0x02)],
            deploy_timeout: Duration::from_secs(30),
        }
    }
}

/// Runs every check against `provider` and panics on the first violation. Afterwards the fixture
/// VRFs are deleted and the fixture ports are back in quarantine.
pub async fn verify_provider(provider: &dyn NetworkProvider, fixture: &Fixture) {
    let capabilities = provider
        .get_capabilities()
        .await
        .expect("GetCapabilities failed");
    let major = |version: &str| version.split('.').next().map(str::to_owned);
    assert_eq!(
        major(&capabilities.contract_version),
        major(CONTRACT_VERSION),
        "contract version {} is not compatible with {CONTRACT_VERSION}",
        capabilities.contract_version
    );
    let events = if capabilities.events {
        Some(provider.watch_events().await.expect("WatchEvents failed"))
    } else {
        assert_unsupported(provider.watch_events().await.map(drop), "WatchEvents");
        None
    };
    let mut run = Run {
        provider,
        fixture,
        capabilities,
        events,
        issued: BTreeSet::new(),
        writes: Vec::new(),
        converged: Vec::new(),
        repeated_withdrawal: None,
    };

    // Deleting the fixture VRFs first returns ports a failed run left in them to quarantine.
    for vrf in &fixture.vrfs {
        run.delete_vrf(&vrf.name).await.expect("DeleteVrf failed");
    }
    for port in &fixture.ports {
        let membership = run.membership(&port.name).await;
        assert_eq!(
            membership.vrf, None,
            "invariant 1: {} must start in quarantine",
            port.name
        );
    }
    run.vrfs().await;
    run.ports().await;
    run.supersede().await;
    run.delete().await;
    run.audit().await;
}

struct Run<'a> {
    provider: &'a dyn NetworkProvider,
    fixture: &'a Fixture,
    capabilities: Capabilities,
    events: Option<EventStream>,
    // Every request id this run sent.
    issued: BTreeSet<String>,
    // Requests that changed the fabric and must show up as events.
    writes: Vec<String>,
    // Requests that found the fabric converged and must not show up as events.
    converged: Vec<String>,
    // A repeated peer withdrawal, which writes only if a superseded peering took effect.
    repeated_withdrawal: Option<String>,
}

impl Run<'_> {
    /// Invariants 2 and 3 for VRFs, and peer withdrawal, also of a peering that is still
    /// deploying (invariant 5).
    async fn vrfs(&mut self) {
        let [mut a, mut b] = self.fixture.vrfs.clone();
        if !self.capabilities.leaf_subnets {
            for vrf in [&mut a, &mut b] {
                if !vrf.leaf_subnets.is_empty() {
                    let result = self.ensure_vrf(vrf).await;
                    assert_unsupported(result, "EnsureVrf with per-leaf subnets");
                    vrf.leaf_subnets.clear();
                }
            }
        }
        for vrf in [&a, &b] {
            let id = self.ensure_vrf(vrf).await.expect("EnsureVrf failed");
            self.writes.push(id);
        }
        let owned = self.provider.list_vrfs().await.expect("ListVrfs failed");
        for vrf in [&a, &b] {
            let listed = VrfRef {
                name: vrf.name.clone(),
                nico_vpc_id: vrf.nico_vpc_id.clone(),
            };
            assert!(
                owned.contains(&listed),
                "invariant 3: ListVrfs does not report {listed:?}"
            );
            let status = self.provider.get_vrf_status(&vrf.name).await;
            assert!(
                status.expect("GetVrfStatus failed").is_some(),
                "GetVrfStatus reports {} absent",
                vrf.name
            );
        }
        let id = self
            .ensure_vrf(&a)
            .await
            .expect("repeated EnsureVrf failed");
        self.converged.push(id);

        let peered = VrfSpec {
            peers: BTreeSet::from([b.name.clone()]),
            ..a.clone()
        };
        if !self.capabilities.peering {
            let result = self.ensure_vrf(&peered).await;
            assert_unsupported(result, "EnsureVrf with peers");
            return;
        }
        let id = self.ensure_vrf(&peered).await.expect("peering failed");
        self.writes.push(id);
        // Ensuring the VRF without the peer withdraws it, which is a write. Repeating it is not.
        let id = self.ensure_vrf(&a).await.expect("peer withdrawal failed");
        self.writes.push(id);
        let id = self
            .ensure_vrf(&a)
            .await
            .expect("repeated EnsureVrf failed");
        self.converged.push(id);

        let id = self.request_id();
        match self.provider.ensure_vrf(&peered, &id).await {
            Ok(()) | Err(NetworkProviderError::Unavailable(_)) => {}
            Err(error) => panic!("peering {} failed: {error}", a.name),
        }
        self.ensure_vrf(&a).await.expect("peer withdrawal failed");
        sleep(self.fixture.deploy_timeout).await;
        // The contract does not report a VRF's peers, but if the superseded peering came back,
        // withdrawing it again is a write, which the audit sees.
        let id = self
            .ensure_vrf(&a)
            .await
            .expect("repeated EnsureVrf failed");
        self.repeated_withdrawal = Some(id);
    }

    /// Invariants 1, 2, 4 and 6 for moves, and contract re-apply on the same VRF.
    async fn ports(&mut self) {
        let fixture = self.fixture;
        let [a, b] = &fixture.vrfs;
        let [host, other] = &fixture.ports;
        if self.capabilities.mac_witness || self.capabilities.lldp_witness {
            // The first host's witnesses on the second port, as from a wrong cabling record.
            let miscabled = MembershipChange {
                port: other.name.clone(),
                vrf: Some(a.name.clone()),
                witnesses: self.witnesses(host),
                ..MembershipChange::default()
            };
            let (_, result) = self.set_port(&miscabled).await;
            assert!(
                matches!(result, Err(NetworkProviderError::WitnessMismatch(_))),
                "invariant 4: moving {} with another host's witnesses returned {result:?}",
                other.name
            );
        }
        let attach = MembershipChange {
            port: host.name.clone(),
            vrf: Some(a.name.clone()),
            witnesses: self.witnesses(host),
            ..MembershipChange::default()
        };
        let id = self.set_port_ok(&attach).await;
        self.writes.push(id);
        let id = self.set_port_ok(&attach).await;
        self.converged.push(id);

        let reapply = MembershipChange {
            contract: fixture.contract.clone(),
            ..attach.clone()
        };
        self.set_port_ok(&reapply).await;

        let in_a = self
            .provider
            .list_port_memberships(Some(&a.name))
            .await
            .expect("ListPortMemberships failed");
        let ports: Vec<_> = in_a.iter().map(|m| m.port.as_str()).collect();
        assert_eq!(
            ports,
            [host.name.as_str()],
            "ListPortMemberships filtered by {} must list only {}",
            a.name,
            host.name
        );

        let to_b = MembershipChange {
            vrf: Some(b.name.clone()),
            previous_vrf: Some(a.name.clone()),
            ..attach
        };
        self.set_port_ok(&to_b).await;
    }

    /// Invariant 5: a newer request supersedes an older one that has not finished, as when an
    /// instance is released while its attach is still deploying. Also invariant 4: a move to
    /// quarantine needs no witnesses.
    async fn supersede(&mut self) {
        let fixture = self.fixture;
        let [a, _] = &fixture.vrfs;
        let host = &fixture.ports[0];
        let attach = MembershipChange {
            port: host.name.clone(),
            vrf: Some(a.name.clone()),
            witnesses: self.witnesses(host),
            ..MembershipChange::default()
        };
        let id = self.request_id();
        match self.provider.set_port_membership(&attach, &id).await {
            Ok(_) | Err(NetworkProviderError::Unavailable(_)) => {}
            Err(error) => panic!("attaching {} failed: {error}", host.name),
        }
        let release = MembershipChange {
            port: host.name.clone(),
            ..MembershipChange::default()
        };
        self.set_port_ok(&release).await;
        sleep(fixture.deploy_timeout).await;
        let membership = self.membership(&host.name).await;
        assert_eq!(
            membership.vrf, None,
            "invariant 5: the superseded attach of {} took effect after the release",
            host.name
        );
    }

    /// DeleteVrf returns the VRF's ports to quarantine and can be repeated (invariants 1 to 3).
    async fn delete(&mut self) {
        let fixture = self.fixture;
        let [a, b] = &fixture.vrfs;
        let host = &fixture.ports[0];
        let attach = MembershipChange {
            port: host.name.clone(),
            vrf: Some(a.name.clone()),
            witnesses: self.witnesses(host),
            ..MembershipChange::default()
        };
        let id = self.set_port_ok(&attach).await;
        self.writes.push(id);
        let id = self.delete_vrf(&a.name).await.expect("DeleteVrf failed");
        self.writes.push(id);
        let owned = self.provider.list_vrfs().await.expect("ListVrfs failed");
        assert!(
            owned.iter().all(|vrf| vrf.name != a.name),
            "invariant 3: ListVrfs still reports {} after DeleteVrf",
            a.name
        );
        let membership = self.membership(&host.name).await;
        assert_eq!(
            membership.vrf, None,
            "invariant 1: DeleteVrf of {} left {} out of quarantine",
            a.name, host.name
        );
        let id = self
            .delete_vrf(&a.name)
            .await
            .expect("repeated DeleteVrf failed");
        self.converged.push(id);
        let id = self.delete_vrf(&b.name).await.expect("DeleteVrf failed");
        self.writes.push(id);
    }

    /// Invariants 2 and 7, which only events make visible: every change to a fixture object
    /// carries a request id this run sent, every write shows up, and converged calls do not. Also
    /// invariant 5 for the peering withdrawn while it was still deploying.
    async fn audit(&mut self) {
        let Some(events) = self.events.as_mut() else {
            return;
        };
        let fixture = self.fixture;
        let ours = |object: &ChangedObject| match object {
            ChangedObject::Vrf(name) => fixture.vrfs.iter().any(|vrf| &vrf.name == name),
            ChangedObject::Port(name) => fixture.ports.iter().any(|port| &port.name == name),
        };
        let mut seen = BTreeSet::new();
        while let Some(missing) = self.writes.iter().find(|id| !seen.contains(*id)) {
            let event = timeout(fixture.deploy_timeout, events.next())
                .await
                .unwrap_or_else(|_| panic!("no event for request {missing}"))
                .expect("the event stream ended")
                .expect("the event stream failed");
            if !ours(&event.object) {
                continue;
            }
            let id = event.request_id.unwrap_or_else(|| {
                panic!(
                    "invariant 7: {:?} changed without a request id",
                    event.object
                )
            });
            assert!(
                self.issued.contains(&id),
                "invariant 7: {:?} changed under request {id}, which this run did not send",
                event.object
            );
            seen.insert(id);
        }
        for id in &self.converged {
            assert!(
                !seen.contains(id),
                "invariant 2: request {id} found the fabric converged but wrote to it"
            );
        }
        if let Some(id) = &self.repeated_withdrawal {
            assert!(
                !seen.contains(id),
                "invariant 5: request {id} had to withdraw a peering again, so a superseded \
                 EnsureVrf took effect after the withdrawal"
            );
        }
    }

    fn request_id(&mut self) -> String {
        let id = format!("conformance-{}", self.issued.len() + 1);
        self.issued.insert(id.clone());
        id
    }

    // Repeats an unfinished EnsureVrf under the same request id, as `set_port` does for moves.
    async fn ensure_vrf(&mut self, vrf: &VrfSpec) -> Result<String, NetworkProviderError> {
        let id = self.request_id();
        let deadline = Instant::now() + self.fixture.deploy_timeout;
        loop {
            match self.provider.ensure_vrf(vrf, &id).await {
                Err(NetworkProviderError::Unavailable(_)) if Instant::now() < deadline => {
                    sleep(RETRY_INTERVAL).await;
                }
                result => return result.map(|()| id),
            }
        }
    }

    async fn delete_vrf(&mut self, name: &str) -> Result<String, NetworkProviderError> {
        let id = self.request_id();
        self.provider.delete_vrf(name, &id).await.map(|()| id)
    }

    // The host's witnesses, limited to the ones the provider evaluates.
    fn witnesses(&self, port: &FixturePort) -> Witnesses {
        let mut witnesses = port.witnesses.clone();
        if !self.capabilities.mac_witness {
            witnesses.expected_macs.clear();
        }
        if !self.capabilities.lldp_witness {
            witnesses.expected_lldp = None;
        }
        witnesses
    }

    /// Invariant 1: every managed port is listed exactly once.
    async fn membership(&self, port: &str) -> PortMembership {
        let listing = self
            .provider
            .list_port_memberships(None)
            .await
            .expect("ListPortMemberships failed");
        let mut listed = BTreeSet::new();
        for membership in &listing {
            assert!(
                listed.insert(&membership.port),
                "invariant 1: {} is listed more than once",
                membership.port
            );
        }
        listing
            .into_iter()
            .find(|membership| membership.port == port)
            .unwrap_or_else(|| panic!("invariant 1: managed port {port} is not listed"))
    }

    /// Sends a move under one request id, repeats it while the provider reports it unfinished,
    /// and checks the listing after every attempt (invariants 5 and 6).
    async fn set_port(
        &mut self,
        change: &MembershipChange,
    ) -> (String, Result<Enforcement, NetworkProviderError>) {
        let id = self.request_id();
        let expected = change.contract.expected_enforcement(&self.capabilities);
        let before = self.membership(&change.port).await;
        let deadline = Instant::now() + self.fixture.deploy_timeout;
        let mut listed_early = false;
        loop {
            let result = self.provider.set_port_membership(change, &id).await;
            let after = self.membership(&change.port).await;
            let listed = after.vrf == change.vrf && after.enforced == expected;
            let error = match result {
                Ok(enforced) => {
                    assert_eq!(
                        enforced, expected,
                        "invariant 6: enforcement on {} must be its contract limited to the \
                         declared capabilities",
                        change.port
                    );
                    assert!(
                        listed,
                        "invariant 6: moving {} to {:?} succeeded, but it is listed as {after:?}",
                        change.port, change.vrf
                    );
                    return (id, Ok(enforced));
                }
                Err(error) => error,
            };
            // A move can finish just after the provider answered. Then repeating it succeeds,
            // while a provider that lists moves it failed to deploy fails again.
            assert!(
                !listed_early,
                "invariant 6: {} is listed as moved to {:?}, but the move still fails: {error}",
                change.port, change.vrf
            );
            if matches!(error, NetworkProviderError::Unavailable(_)) && Instant::now() < deadline {
                listed_early = listed && after != before;
                sleep(RETRY_INTERVAL).await;
                continue;
            }
            assert_eq!(
                after, before,
                "invariant 5: a failed move of {} changed it: {error}",
                change.port
            );
            return (id, Err(error));
        }
    }

    async fn set_port_ok(&mut self, change: &MembershipChange) -> String {
        let (id, result) = self.set_port(change).await;
        if let Err(error) = result {
            panic!("moving {} to {:?} failed: {error}", change.port, change.vrf);
        }
        id
    }
}

fn assert_unsupported<T: std::fmt::Debug>(result: Result<T, NetworkProviderError>, call: &str) {
    assert!(
        matches!(result, Err(NetworkProviderError::Unsupported(_))),
        "{call} needs an undeclared capability and must be refused with UNIMPLEMENTED, got \
         {result:?}"
    );
}
