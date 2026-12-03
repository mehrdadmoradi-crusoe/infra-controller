// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Conversions between the contract's messages and the domain types. Wire strings and enums are
//! parsed, and required messages checked, here and nowhere else.

use std::fmt::Display;
use std::str::FromStr;

use carbide_network_provider_api::v1alpha1 as pb;
use tonic::Status;

use crate::{
    Allocation, Attachment, AttachmentSpec, Capabilities, Endpoint, EndpointSpec, HostRef,
    InterfaceRef, ObjectStatus, Segment, SegmentMode, SegmentPrefix, SegmentSpec, State, Vpc,
    VpcSpec,
};

/// A message of the contract that does not parse into the domain types, such as an address field
/// that holds no address. [`NetworkProviderService`](super::NetworkProviderService) refuses such
/// a request with `INVALID_ARGUMENT`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct MalformedMessage(String);

impl From<MalformedMessage> for Status {
    fn from(malformed: MalformedMessage) -> Self {
        Self::invalid_argument(malformed.0)
    }
}

pub(super) fn required<T>(field: &str, value: Option<T>) -> Result<T, MalformedMessage> {
    value.ok_or_else(|| MalformedMessage(format!("{field} is required")))
}

fn parse<T: FromStr<Err: Display>>(field: &str, value: &str) -> Result<T, MalformedMessage> {
    value
        .parse()
        .map_err(|error| MalformedMessage(format!("{field} {value:?}: {error}")))
}

fn parse_all<T: FromStr<Err: Display>>(
    field: &str,
    values: &[String],
) -> Result<Vec<T>, MalformedMessage> {
    values.iter().map(|value| parse(field, value)).collect()
}

fn narrow<T: TryFrom<u32>>(field: &str, value: u32) -> Result<T, MalformedMessage> {
    T::try_from(value).map_err(|_| MalformedMessage(format!("{field} {value} is out of range")))
}

fn narrow_optional<T: TryFrom<u32>>(
    field: &str,
    value: Option<u32>,
) -> Result<Option<T>, MalformedMessage> {
    value.map(|value| narrow(field, value)).transpose()
}

fn status(status: Option<pb::ObjectStatus>) -> Result<ObjectStatus, MalformedMessage> {
    let status = required("status", status)?;
    let state = match status.state() {
        pb::State::Pending => State::Pending,
        pb::State::Ready => State::Ready,
        pb::State::Error => State::Error,
        pb::State::Unspecified => {
            return Err(MalformedMessage("status.state is required".to_owned()));
        }
    };
    Ok(ObjectStatus {
        state,
        message: status.message,
    })
}

impl From<ObjectStatus> for pb::ObjectStatus {
    fn from(status: ObjectStatus) -> Self {
        let state = match status.state {
            State::Pending => pb::State::Pending,
            State::Ready => pb::State::Ready,
            State::Error => pb::State::Error,
        };
        Self {
            state: state.into(),
            message: status.message,
        }
    }
}

impl From<pb::Capabilities> for Capabilities {
    fn from(capabilities: pb::Capabilities) -> Self {
        Self {
            contract_version: capabilities.contract_version,
            adapter: capabilities.adapter,
            ipv4: capabilities.ipv4,
            ipv6: capabilities.ipv6,
            bridged_segments: capabilities.bridged_segments,
            routed_segments: capabilities.routed_segments,
            tagged_attachments: capabilities.tagged_attachments,
            delegated_prefixes: capabilities.delegated_prefixes,
            overlapping_addresses: capabilities.overlapping_addresses,
            peering: capabilities.peering,
            dhcp_relay: capabilities.dhcp_relay,
        }
    }
}

impl From<Capabilities> for pb::Capabilities {
    fn from(capabilities: Capabilities) -> Self {
        Self {
            contract_version: capabilities.contract_version,
            adapter: capabilities.adapter,
            ipv4: capabilities.ipv4,
            ipv6: capabilities.ipv6,
            bridged_segments: capabilities.bridged_segments,
            routed_segments: capabilities.routed_segments,
            tagged_attachments: capabilities.tagged_attachments,
            delegated_prefixes: capabilities.delegated_prefixes,
            overlapping_addresses: capabilities.overlapping_addresses,
            peering: capabilities.peering,
            dhcp_relay: capabilities.dhcp_relay,
        }
    }
}

impl From<VpcSpec> for pb::VpcSpec {
    fn from(vpc: VpcSpec) -> Self {
        Self {
            nico_vpc_id: vpc.nico_vpc_id,
            tenant: vpc.tenant,
            name: vpc.name,
            import_from: vpc.import_from.into_iter().collect(),
        }
    }
}

impl From<pb::VpcSpec> for VpcSpec {
    fn from(vpc: pb::VpcSpec) -> Self {
        Self {
            nico_vpc_id: vpc.nico_vpc_id,
            tenant: vpc.tenant,
            name: vpc.name,
            import_from: vpc.import_from.into_iter().collect(),
        }
    }
}

impl From<Vpc> for pb::Vpc {
    fn from(vpc: Vpc) -> Self {
        Self {
            nico_vpc_id: vpc.nico_vpc_id,
            handle: vpc.handle,
            status: Some(vpc.status.into()),
        }
    }
}

impl TryFrom<pb::Vpc> for Vpc {
    type Error = MalformedMessage;

    fn try_from(vpc: pb::Vpc) -> Result<Self, MalformedMessage> {
        Ok(Self {
            nico_vpc_id: vpc.nico_vpc_id,
            handle: vpc.handle,
            status: status(vpc.status)?,
        })
    }
}

impl From<SegmentSpec> for pb::SegmentSpec {
    fn from(segment: SegmentSpec) -> Self {
        let mode = match segment.mode {
            SegmentMode::Bridged => pb::SegmentMode::Bridged,
            SegmentMode::Routed => pb::SegmentMode::Routed,
        };
        Self {
            nico_segment_id: segment.nico_segment_id,
            nico_vpc_id: segment.nico_vpc_id,
            mode: mode.into(),
            ipv4: segment.ipv4,
            ipv6: segment.ipv6,
            ipv4_prefix_length: segment.ipv4_prefix_length.map(u32::from),
            ipv6_prefix_length: segment.ipv6_prefix_length.map(u32::from),
            dhcp_relay: segment.dhcp_relay.iter().map(ToString::to_string).collect(),
            service_prefixes: segment
                .service_prefixes
                .iter()
                .map(ToString::to_string)
                .collect(),
        }
    }
}

impl TryFrom<pb::SegmentSpec> for SegmentSpec {
    type Error = MalformedMessage;

    fn try_from(segment: pb::SegmentSpec) -> Result<Self, MalformedMessage> {
        let mode = match segment.mode() {
            pb::SegmentMode::Bridged => SegmentMode::Bridged,
            pb::SegmentMode::Routed => SegmentMode::Routed,
            pb::SegmentMode::Unspecified => {
                return Err(MalformedMessage("mode is required".to_owned()));
            }
        };
        Ok(Self {
            nico_segment_id: segment.nico_segment_id,
            nico_vpc_id: segment.nico_vpc_id,
            mode,
            ipv4: segment.ipv4,
            ipv6: segment.ipv6,
            ipv4_prefix_length: narrow_optional("ipv4_prefix_length", segment.ipv4_prefix_length)?,
            ipv6_prefix_length: narrow_optional("ipv6_prefix_length", segment.ipv6_prefix_length)?,
            dhcp_relay: parse_all("dhcp_relay", &segment.dhcp_relay)?,
            service_prefixes: parse_all("service_prefixes", &segment.service_prefixes)?,
        })
    }
}

impl From<Segment> for pb::Segment {
    fn from(segment: Segment) -> Self {
        Self {
            nico_segment_id: segment.nico_segment_id,
            nico_vpc_id: segment.nico_vpc_id,
            handle: segment.handle,
            status: Some(segment.status.into()),
            prefixes: segment
                .prefixes
                .into_iter()
                .map(|prefix| pb::SegmentPrefix {
                    prefix: prefix.prefix.to_string(),
                    gateway: prefix.gateway.to_string(),
                })
                .collect(),
        }
    }
}

impl TryFrom<pb::Segment> for Segment {
    type Error = MalformedMessage;

    fn try_from(segment: pb::Segment) -> Result<Self, MalformedMessage> {
        let prefixes = segment
            .prefixes
            .iter()
            .map(|prefix| {
                Ok(SegmentPrefix {
                    prefix: parse("prefix", &prefix.prefix)?,
                    gateway: parse("gateway", &prefix.gateway)?,
                })
            })
            .collect::<Result<_, MalformedMessage>>()?;
        Ok(Self {
            nico_segment_id: segment.nico_segment_id,
            nico_vpc_id: segment.nico_vpc_id,
            handle: segment.handle,
            status: status(segment.status)?,
            prefixes,
        })
    }
}

impl From<AttachmentSpec> for pb::AttachmentSpec {
    fn from(attachment: AttachmentSpec) -> Self {
        Self {
            nico_segment_id: attachment.nico_segment_id,
            tagged: attachment.tagged,
            ipv4_delegated_prefix_length: attachment.ipv4_delegated_prefix_length.map(u32::from),
            ipv6_delegated_prefix_length: attachment.ipv6_delegated_prefix_length.map(u32::from),
        }
    }
}

impl TryFrom<pb::AttachmentSpec> for AttachmentSpec {
    type Error = MalformedMessage;

    fn try_from(attachment: pb::AttachmentSpec) -> Result<Self, MalformedMessage> {
        Ok(Self {
            nico_segment_id: attachment.nico_segment_id,
            tagged: attachment.tagged,
            ipv4_delegated_prefix_length: narrow_optional(
                "ipv4_delegated_prefix_length",
                attachment.ipv4_delegated_prefix_length,
            )?,
            ipv6_delegated_prefix_length: narrow_optional(
                "ipv6_delegated_prefix_length",
                attachment.ipv6_delegated_prefix_length,
            )?,
        })
    }
}

impl From<EndpointSpec> for pb::EndpointSpec {
    fn from(endpoint: EndpointSpec) -> Self {
        Self {
            nico_endpoint_id: endpoint.nico_endpoint_id,
            host: Some(pb::HostRef {
                nico_machine_id: endpoint.host.nico_machine_id,
                serial_number: endpoint.host.serial_number,
            }),
            interface: Some(pb::InterfaceRef {
                name: endpoint.interface.name,
                mac_address: endpoint.interface.mac_address.to_string(),
            }),
            attachments: endpoint.attachments.into_iter().map(Into::into).collect(),
        }
    }
}

impl TryFrom<pb::EndpointSpec> for EndpointSpec {
    type Error = MalformedMessage;

    fn try_from(endpoint: pb::EndpointSpec) -> Result<Self, MalformedMessage> {
        let host = required("host", endpoint.host)?;
        let interface = required("interface", endpoint.interface)?;
        Ok(Self {
            nico_endpoint_id: endpoint.nico_endpoint_id,
            host: HostRef {
                nico_machine_id: host.nico_machine_id,
                serial_number: host.serial_number,
            },
            interface: InterfaceRef {
                mac_address: parse("mac_address", &interface.mac_address)?,
                name: interface.name,
            },
            attachments: endpoint
                .attachments
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl From<Endpoint> for pb::Endpoint {
    fn from(endpoint: Endpoint) -> Self {
        Self {
            nico_endpoint_id: endpoint.nico_endpoint_id,
            handle: endpoint.handle,
            status: Some(endpoint.status.into()),
            attachments: endpoint.attachments.into_iter().map(Into::into).collect(),
        }
    }
}

impl TryFrom<pb::Endpoint> for Endpoint {
    type Error = MalformedMessage;

    fn try_from(endpoint: pb::Endpoint) -> Result<Self, MalformedMessage> {
        Ok(Self {
            nico_endpoint_id: endpoint.nico_endpoint_id,
            handle: endpoint.handle,
            status: status(endpoint.status)?,
            attachments: endpoint
                .attachments
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl From<Attachment> for pb::Attachment {
    fn from(attachment: Attachment) -> Self {
        Self {
            nico_segment_id: attachment.nico_segment_id,
            status: Some(attachment.status.into()),
            vlan: attachment.vlan.map(u32::from),
            addresses: attachment.addresses.into_iter().map(Into::into).collect(),
            delegated_prefixes: attachment
                .delegated_prefixes
                .iter()
                .map(ToString::to_string)
                .collect(),
        }
    }
}

impl TryFrom<pb::Attachment> for Attachment {
    type Error = MalformedMessage;

    fn try_from(attachment: pb::Attachment) -> Result<Self, MalformedMessage> {
        Ok(Self {
            nico_segment_id: attachment.nico_segment_id,
            status: status(attachment.status)?,
            vlan: narrow_optional("vlan", attachment.vlan)?,
            addresses: attachment
                .addresses
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            delegated_prefixes: parse_all("delegated_prefixes", &attachment.delegated_prefixes)?,
        })
    }
}

impl From<Allocation> for pb::Allocation {
    fn from(allocation: Allocation) -> Self {
        Self {
            address: allocation.address.to_string(),
            prefix_length: allocation.prefix_length.into(),
            gateway: allocation.gateway.to_string(),
            handle: allocation.handle,
        }
    }
}

impl TryFrom<pb::Allocation> for Allocation {
    type Error = MalformedMessage;

    fn try_from(allocation: pb::Allocation) -> Result<Self, MalformedMessage> {
        Ok(Self {
            address: parse("address", &allocation.address)?,
            prefix_length: narrow("prefix_length", allocation.prefix_length)?,
            gateway: parse("gateway", &allocation.gateway)?,
            handle: allocation.handle,
        })
    }
}
