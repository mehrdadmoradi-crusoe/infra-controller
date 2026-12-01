// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use carbide_network_provider_api::CONTRACT_VERSION;
use mac_address::MacAddress;
use tokio::sync::broadcast;
use tokio::time::Instant;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;

use crate::{
    Capabilities, ChangedObject, Enforcement, Event, EventStream, LldpNeighbor, MembershipChange,
    NetworkProvider, NetworkProviderError, PortMembership, VrfRef, VrfSpec, VrfStatus, Witnesses,
};

// Events only trigger an early NICo pass, so a subscriber that falls this far behind gets an
// error instead of an unbounded backlog.
const EVENT_CAPACITY: usize = 1024;

/// A provider that keeps VRFs, ports and memberships in memory and never touches a switch.
///
/// It is NICo's test double and the reference implementation of the contract. By default it
/// declares every capability and deploys every change immediately.
#[derive(Debug)]
pub struct InMemoryNetworkProvider {
    state: Mutex<State>,
    events: broadcast::Sender<Event>,
}

#[derive(Debug)]
struct State {
    capabilities: Capabilities,
    vrfs: BTreeMap<String, VrfSpec>,
    vrf_deploys: BTreeMap<String, VrfDeploy>,
    ports: BTreeMap<String, Port>,
    deploy_delays: BTreeMap<String, Duration>,
    fail_after_apply: usize,
}

#[derive(Debug)]
struct Port {
    learned_macs: Vec<MacAddress>,
    lldp: Option<LldpNeighbor>,
    vrf: Option<String>,
    enforced: Enforcement,
    deploy: Option<Deploy>,
}

// A move that was accepted but is not on the switch yet.
#[derive(Debug)]
struct Deploy {
    change: MembershipChange,
    enforced: Enforcement,
    request_id: String,
    ready_at: Instant,
}

// An EnsureVrf that was accepted but is not on the switches yet.
#[derive(Debug)]
struct VrfDeploy {
    spec: VrfSpec,
    request_id: String,
    ready_at: Instant,
}

impl Default for InMemoryNetworkProvider {
    fn default() -> Self {
        let capabilities = Capabilities {
            contract_version: CONTRACT_VERSION.to_owned(),
            adapter: "in-memory".to_owned(),
            peering: true,
            anycast_gateway: true,
            leaf_subnets: true,
            vlan_translation: true,
            mac_limit: true,
            ip_source_guard: true,
            dhcp_snooping: true,
            storm_control: true,
            isolated_ports: true,
            lldp_witness: true,
            mac_witness: true,
            events: true,
        };
        Self {
            state: Mutex::new(State {
                capabilities,
                vrfs: BTreeMap::new(),
                vrf_deploys: BTreeMap::new(),
                ports: BTreeMap::new(),
                deploy_delays: BTreeMap::new(),
                fail_after_apply: 0,
            }),
            events: broadcast::channel(EVENT_CAPACITY).0,
        }
    }
}

impl InMemoryNetworkProvider {
    /// Replaces the declared capabilities. Calls that need an undeclared one are refused.
    pub fn set_capabilities(&self, capabilities: Capabilities) {
        self.state().capabilities = capabilities;
    }

    /// Adds a managed port in quarantine. `learned_macs` and `lldp` are what the switch observes
    /// from the host cabled to it, which witnesses are checked against.
    pub fn add_port(&self, port: &str, learned_macs: Vec<MacAddress>, lldp: Option<LldpNeighbor>) {
        self.state().ports.insert(
            port.to_owned(),
            Port {
                learned_macs,
                lldp,
                vrf: None,
                enforced: Enforcement::default(),
                deploy: None,
            },
        );
    }

    /// Makes moves into `vrf`, and EnsureVrf calls that change it, take `delay` to deploy, like a
    /// controller job. Until then the call is answered with UNAVAILABLE and the port or VRF is
    /// listed as it was.
    pub fn set_deploy_delay(&self, vrf: &str, delay: Duration) {
        self.state().deploy_delays.insert(vrf.to_owned(), delay);
    }

    /// Makes the next `count` moves that pass their checks get listed as done but answer
    /// UNAVAILABLE, like a provider that lists from its own records while its deploys fail. This
    /// breaks invariant 6 on purpose, to test callers against such a provider.
    pub fn fail_after_apply(&self, count: usize) {
        self.state().fail_after_apply = count;
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .expect("in-memory provider state poisoned; a panic left it inconsistent")
    }

    fn emit(&self, object: ChangedObject, request_id: &str) {
        let event = Event {
            object,
            request_id: Some(request_id.to_owned()),
        };
        // Without subscribers there is nobody to tell.
        self.events.send(event).ok();
    }

    // Deploys run in the background on a real controller; here they land on the next call.
    fn finish_deploys(&self, state: &mut State) {
        let now = Instant::now();
        for (name, deploy) in state
            .vrf_deploys
            .extract_if(.., |_, deploy| deploy.ready_at <= now)
        {
            state.vrfs.insert(name.clone(), deploy.spec);
            self.emit(ChangedObject::Vrf(name), &deploy.request_id);
        }
        for (name, port) in &mut state.ports {
            if let Some(deploy) = port.deploy.take_if(|deploy| deploy.ready_at <= now)
                && port.realize(deploy.change.vrf, deploy.enforced)
            {
                self.emit(ChangedObject::Port(name.clone()), &deploy.request_id);
            }
        }
    }
}

impl Port {
    fn check_witnesses(&self, witnesses: &Witnesses) -> Result<(), NetworkProviderError> {
        let mac_matches = !self.learned_macs.is_empty()
            && (witnesses.expected_macs.is_empty()
                || witnesses
                    .expected_macs
                    .iter()
                    .any(|mac| self.learned_macs.contains(mac)));
        if !mac_matches {
            let show =
                |macs: &[MacAddress]| macs.iter().map(ToString::to_string).collect::<Vec<_>>();
            return Err(NetworkProviderError::WitnessMismatch(format!(
                "the switch learned {:?} on the port, expected one of {:?}",
                show(&self.learned_macs),
                show(&witnesses.expected_macs)
            )));
        }
        if let Some(lldp) = &witnesses.expected_lldp
            && self.lldp.as_ref() != Some(lldp)
        {
            return Err(NetworkProviderError::WitnessMismatch(format!(
                "the host reported LLDP neighbor {lldp:?}, the port is {:?}",
                self.lldp
            )));
        }
        Ok(())
    }

    // Returns whether the switch changed, which is when a real provider writes downstream.
    fn realize(&mut self, vrf: Option<String>, enforced: Enforcement) -> bool {
        let changed = self.vrf != vrf || self.enforced != enforced;
        self.vrf = vrf;
        self.enforced = enforced;
        changed
    }
}

#[async_trait]
impl NetworkProvider for InMemoryNetworkProvider {
    async fn get_capabilities(&self) -> Result<Capabilities, NetworkProviderError> {
        Ok(self.state().capabilities.clone())
    }

    async fn ensure_vrf(
        &self,
        vrf: &VrfSpec,
        request_id: &str,
    ) -> Result<(), NetworkProviderError> {
        let mut state = self.state();
        self.finish_deploys(&mut state);
        if !vrf.peers.is_empty() && !state.capabilities.peering {
            return Err(NetworkProviderError::Unsupported("peering".to_owned()));
        }
        if !vrf.leaf_subnets.is_empty() && !state.capabilities.leaf_subnets {
            return Err(NetworkProviderError::Unsupported("leaf_subnets".to_owned()));
        }
        // Invariant 5: repeating an unfinished change waits for it, any other call for the VRF
        // drops it.
        if state
            .vrf_deploys
            .get(&vrf.name)
            .is_some_and(|deploy| deploy.spec == *vrf)
        {
            return Err(NetworkProviderError::Unavailable(
                "the deploy has not finished".to_owned(),
            ));
        }
        state.vrf_deploys.remove(&vrf.name);
        if state.vrfs.get(&vrf.name) == Some(vrf) {
            return Ok(());
        }
        if let Some(&delay) = state.deploy_delays.get(&vrf.name) {
            state.vrf_deploys.insert(
                vrf.name.clone(),
                VrfDeploy {
                    spec: vrf.clone(),
                    request_id: request_id.to_owned(),
                    ready_at: Instant::now() + delay,
                },
            );
            return Err(NetworkProviderError::Unavailable(
                "the deploy has not finished".to_owned(),
            ));
        }
        state.vrfs.insert(vrf.name.clone(), vrf.clone());
        self.emit(ChangedObject::Vrf(vrf.name.clone()), request_id);
        Ok(())
    }

    async fn delete_vrf(&self, name: &str, request_id: &str) -> Result<(), NetworkProviderError> {
        let mut state = self.state();
        self.finish_deploys(&mut state);
        state.vrf_deploys.remove(name);
        if state.vrfs.remove(name).is_none() {
            return Ok(());
        }
        for (port_name, port) in &mut state.ports {
            if port
                .deploy
                .as_ref()
                .is_some_and(|deploy| deploy.change.vrf.as_deref() == Some(name))
            {
                port.deploy = None;
            }
            if port.vrf.as_deref() == Some(name) && port.realize(None, Enforcement::default()) {
                self.emit(ChangedObject::Port(port_name.clone()), request_id);
            }
        }
        self.emit(ChangedObject::Vrf(name.to_owned()), request_id);
        Ok(())
    }

    async fn list_vrfs(&self) -> Result<Vec<VrfRef>, NetworkProviderError> {
        let mut state = self.state();
        self.finish_deploys(&mut state);
        Ok(state
            .vrfs
            .values()
            .map(|vrf| VrfRef {
                name: vrf.name.clone(),
                nico_vpc_id: vrf.nico_vpc_id.clone(),
            })
            .collect())
    }

    async fn set_port_membership(
        &self,
        change: &MembershipChange,
        request_id: &str,
    ) -> Result<Enforcement, NetworkProviderError> {
        let mut state = self.state();
        self.finish_deploys(&mut state);
        if let Some(vrf) = &change.vrf
            && !state.vrfs.contains_key(vrf)
        {
            return Err(NetworkProviderError::Invalid(format!(
                "vrf {vrf} does not exist"
            )));
        }
        let enforced = change.contract.expected_enforcement(&state.capabilities);
        let delay = change
            .vrf
            .as_ref()
            .and_then(|vrf| state.deploy_delays.get(vrf))
            .copied();
        let Some(port) = state.ports.get_mut(&change.port) else {
            return Err(NetworkProviderError::Invalid(format!(
                "port {} is not managed",
                change.port
            )));
        };
        // Invariant 5: repeating an unfinished move waits for it, any other request drops it.
        if port
            .deploy
            .as_ref()
            .is_some_and(|deploy| deploy.change == *change)
        {
            return Err(NetworkProviderError::Unavailable(
                "the deploy has not finished".to_owned(),
            ));
        }
        port.deploy = None;
        if change.vrf.is_some() {
            port.check_witnesses(&change.witnesses)?;
        }
        let converged = port.vrf == change.vrf && port.enforced == enforced;
        if let Some(delay) = delay
            && !converged
        {
            port.deploy = Some(Deploy {
                change: change.clone(),
                enforced,
                request_id: request_id.to_owned(),
                ready_at: Instant::now() + delay,
            });
            return Err(NetworkProviderError::Unavailable(
                "the deploy has not finished".to_owned(),
            ));
        }
        if port.realize(change.vrf.clone(), enforced) {
            self.emit(ChangedObject::Port(change.port.clone()), request_id);
        }
        if state.fail_after_apply > 0 {
            state.fail_after_apply -= 1;
            return Err(NetworkProviderError::Unavailable(
                "injected failure after the move took effect".to_owned(),
            ));
        }
        Ok(enforced)
    }

    async fn list_port_memberships(
        &self,
        vrf: Option<&str>,
    ) -> Result<Vec<PortMembership>, NetworkProviderError> {
        let mut state = self.state();
        self.finish_deploys(&mut state);
        Ok(state
            .ports
            .iter()
            .filter(|(_, port)| vrf.is_none() || port.vrf.as_deref() == vrf)
            .map(|(name, port)| PortMembership {
                port: name.clone(),
                vrf: port.vrf.clone(),
                enforced: port.enforced,
            })
            .collect())
    }

    async fn get_vrf_status(&self, name: &str) -> Result<Option<VrfStatus>, NetworkProviderError> {
        let mut state = self.state();
        self.finish_deploys(&mut state);
        Ok(state.vrfs.contains_key(name).then(|| VrfStatus {
            programmed: true,
            ..VrfStatus::default()
        }))
    }

    async fn watch_events(&self) -> Result<EventStream, NetworkProviderError> {
        if !self.state().capabilities.events {
            return Err(NetworkProviderError::Unsupported("events".to_owned()));
        }
        let events = BroadcastStream::new(self.events.subscribe());
        Ok(Box::pin(events.map(|event| {
            event.map_err(|lagged| NetworkProviderError::Unavailable(lagged.to_string()))
        })))
    }
}

#[cfg(test)]
impl InMemoryNetworkProvider {
    // A provider with the fixture's ports cabled to their hosts.
    pub(crate) fn cabled(fixture: &crate::conformance::Fixture) -> Self {
        let provider = Self::default();
        for port in &fixture.ports {
            provider.add_port(
                &port.name,
                port.witnesses.expected_macs.clone(),
                port.witnesses.expected_lldp.clone(),
            );
        }
        provider
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::{Fixture, verify_provider};

    // Paused time lets deferred deploys and the suite's waits run instantly.
    #[tokio::test(start_paused = true)]
    async fn passes_conformance() {
        let fixture = Fixture::default();
        let provider = InMemoryNetworkProvider::cabled(&fixture);
        // The supersession checks then meet an attach into this VRF and a peering of it that are
        // still deploying.
        provider.set_deploy_delay(&fixture.vrfs[0].name, Duration::from_secs(10));
        verify_provider(&provider, &fixture).await;
    }

    #[tokio::test(start_paused = true)]
    async fn passes_conformance_without_optional_capabilities() {
        let fixture = Fixture::default();
        let provider = InMemoryNetworkProvider::cabled(&fixture);
        provider.set_capabilities(Capabilities {
            contract_version: CONTRACT_VERSION.to_owned(),
            ..Capabilities::default()
        });
        verify_provider(&provider, &fixture).await;
    }

    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "invariant 6")]
    async fn conformance_catches_moves_listed_before_they_deploy() {
        let fixture = Fixture::default();
        let provider = InMemoryNetworkProvider::cabled(&fixture);
        // After a single failure, a listed move could simply have finished late.
        provider.fail_after_apply(2);
        verify_provider(&provider, &fixture).await;
    }
}
