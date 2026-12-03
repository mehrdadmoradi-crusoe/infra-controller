// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carbide_network_provider_api::v1alpha1 as pb;
use pb::network_provider_client::NetworkProviderClient;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity, Uri};
use tonic::{Code, Request, Response, Status};
pub use wire::MalformedMessage;
use wire::required;

use crate::{
    Capabilities, Endpoint, EndpointSpec, NetworkProvider, NetworkProviderError, ObjectRef,
    Segment, SegmentSpec, Vpc, VpcSpec,
};

#[cfg(test)]
mod tests;
mod wire;

/// How to reach a provider agent. NICo authenticates with a client certificate.
#[derive(Debug, Clone)]
pub struct GrpcConfig {
    /// The agent's `https` URI.
    pub endpoint: Uri,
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
    /// The endpoint does not use `https`.
    #[error("endpoint must use https")]
    NotHttps,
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
        // tonic skips TLS for an http URI even when a TLS config is set.
        if config.endpoint.scheme_str() != Some("https") {
            return Err(GrpcConfigError::NotHttps);
        }
        let tls = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(read(&config.ca_file).await?))
            .identity(Identity::from_pem(
                read(&config.client_cert_file).await?,
                read(&config.client_key_file).await?,
            ));
        let channel = Channel::builder(config.endpoint.clone())
            .tls_config(tls)
            .map_err(GrpcConfigError::Tls)?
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

// A response NICo cannot parse is a provider failure, so it is retried like UNAVAILABLE.
fn parsed<M, T>(message: M) -> Result<T, NetworkProviderError>
where
    T: TryFrom<M, Error = MalformedMessage>,
{
    T::try_from(message).map_err(|malformed| {
        NetworkProviderError::Unavailable(format!("malformed response: {malformed}"))
    })
}

// The contract answers Get for a missing object with NOT_FOUND.
fn found<M, T>(response: Result<M, Status>) -> Result<Option<T>, NetworkProviderError>
where
    T: TryFrom<M, Error = MalformedMessage>,
{
    match response {
        Ok(message) => parsed(message).map(Some),
        Err(status) if status.code() == Code::NotFound => Ok(None),
        Err(status) => Err(status.into()),
    }
}

fn all<M, T>(messages: Vec<M>) -> Result<Vec<T>, NetworkProviderError>
where
    T: TryFrom<M, Error = MalformedMessage>,
{
    messages.into_iter().map(parsed).collect()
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

    async fn ensure_vpc(
        &self,
        vpc: &VpcSpec,
        request_id: &str,
    ) -> Result<Vpc, NetworkProviderError> {
        let request = pb::EnsureVpcRequest {
            vpc: Some(vpc.clone().into()),
            request_id: request_id.to_owned(),
        };
        parsed(self.call(self.client.clone().ensure_vpc(request)).await?)
    }

    async fn delete_vpc(
        &self,
        vpc: &ObjectRef,
        request_id: &str,
    ) -> Result<(), NetworkProviderError> {
        let request = pb::DeleteVpcRequest {
            nico_vpc_id: vpc.nico_id.clone(),
            handle: vpc.handle.clone(),
            request_id: request_id.to_owned(),
        };
        self.call(self.client.clone().delete_vpc(request)).await?;
        Ok(())
    }

    async fn get_vpc(&self, vpc: &ObjectRef) -> Result<Option<Vpc>, NetworkProviderError> {
        let request = pb::GetVpcRequest {
            nico_vpc_id: vpc.nico_id.clone(),
            handle: vpc.handle.clone(),
        };
        found(self.call(self.client.clone().get_vpc(request)).await)
    }

    async fn list_vpcs(&self) -> Result<Vec<Vpc>, NetworkProviderError> {
        let request = pb::ListVpcsRequest {};
        all(self
            .call(self.client.clone().list_vpcs(request))
            .await?
            .vpcs)
    }

    async fn ensure_segment(
        &self,
        segment: &SegmentSpec,
        request_id: &str,
    ) -> Result<Segment, NetworkProviderError> {
        let request = pb::EnsureSegmentRequest {
            segment: Some(segment.clone().into()),
            request_id: request_id.to_owned(),
        };
        parsed(
            self.call(self.client.clone().ensure_segment(request))
                .await?,
        )
    }

    async fn delete_segment(
        &self,
        segment: &ObjectRef,
        request_id: &str,
    ) -> Result<(), NetworkProviderError> {
        let request = pb::DeleteSegmentRequest {
            nico_segment_id: segment.nico_id.clone(),
            handle: segment.handle.clone(),
            request_id: request_id.to_owned(),
        };
        self.call(self.client.clone().delete_segment(request))
            .await?;
        Ok(())
    }

    async fn get_segment(
        &self,
        segment: &ObjectRef,
    ) -> Result<Option<Segment>, NetworkProviderError> {
        let request = pb::GetSegmentRequest {
            nico_segment_id: segment.nico_id.clone(),
            handle: segment.handle.clone(),
        };
        found(self.call(self.client.clone().get_segment(request)).await)
    }

    async fn list_segments(
        &self,
        nico_vpc_id: Option<&str>,
    ) -> Result<Vec<Segment>, NetworkProviderError> {
        let request = pb::ListSegmentsRequest {
            nico_vpc_id: nico_vpc_id.map(str::to_owned),
        };
        all(self
            .call(self.client.clone().list_segments(request))
            .await?
            .segments)
    }

    async fn ensure_endpoint(
        &self,
        endpoint: &EndpointSpec,
        request_id: &str,
    ) -> Result<Endpoint, NetworkProviderError> {
        let request = pb::EnsureEndpointRequest {
            endpoint: Some(endpoint.clone().into()),
            request_id: request_id.to_owned(),
        };
        parsed(
            self.call(self.client.clone().ensure_endpoint(request))
                .await?,
        )
    }

    async fn delete_endpoint(
        &self,
        endpoint: &ObjectRef,
        request_id: &str,
    ) -> Result<(), NetworkProviderError> {
        let request = pb::DeleteEndpointRequest {
            nico_endpoint_id: endpoint.nico_id.clone(),
            handle: endpoint.handle.clone(),
            request_id: request_id.to_owned(),
        };
        self.call(self.client.clone().delete_endpoint(request))
            .await?;
        Ok(())
    }

    async fn get_endpoint(
        &self,
        endpoint: &ObjectRef,
    ) -> Result<Option<Endpoint>, NetworkProviderError> {
        let request = pb::GetEndpointRequest {
            nico_endpoint_id: endpoint.nico_id.clone(),
            handle: endpoint.handle.clone(),
        };
        found(self.call(self.client.clone().get_endpoint(request)).await)
    }

    async fn list_endpoints(
        &self,
        nico_segment_id: Option<&str>,
    ) -> Result<Vec<Endpoint>, NetworkProviderError> {
        let request = pb::ListEndpointsRequest {
            nico_segment_id: nico_segment_id.map(str::to_owned),
        };
        all(self
            .call(self.client.clone().list_endpoints(request))
            .await?
            .endpoints)
    }
}

/// Serves a [`NetworkProvider`] over gRPC, wrapped in the generated `NetworkProviderServer`.
///
/// Request fields are parsed into the domain types here, so a malformed address or prefix is
/// refused with `INVALID_ARGUMENT` before it reaches the provider. Get answers a missing object
/// with `NOT_FOUND`, and provider errors map to the status codes of the contract.
#[derive(Debug, Clone)]
pub struct NetworkProviderService(pub Arc<dyn NetworkProvider>);

#[tonic::async_trait]
impl pb::network_provider_server::NetworkProvider for NetworkProviderService {
    async fn get_capabilities(
        &self,
        _: Request<pb::GetCapabilitiesRequest>,
    ) -> Result<Response<pb::Capabilities>, Status> {
        Ok(Response::new(self.0.get_capabilities().await?.into()))
    }

    async fn ensure_vpc(
        &self,
        request: Request<pb::EnsureVpcRequest>,
    ) -> Result<Response<pb::Vpc>, Status> {
        let request = request.into_inner();
        let vpc = required("vpc", request.vpc)?.into();
        let vpc = self.0.ensure_vpc(&vpc, &request.request_id).await?;
        Ok(Response::new(vpc.into()))
    }

    async fn delete_vpc(
        &self,
        request: Request<pb::DeleteVpcRequest>,
    ) -> Result<Response<pb::DeleteVpcResponse>, Status> {
        let request = request.into_inner();
        let vpc = ObjectRef {
            nico_id: request.nico_vpc_id,
            handle: request.handle,
        };
        self.0.delete_vpc(&vpc, &request.request_id).await?;
        Ok(Response::new(pb::DeleteVpcResponse {}))
    }

    async fn get_vpc(
        &self,
        request: Request<pb::GetVpcRequest>,
    ) -> Result<Response<pb::Vpc>, Status> {
        let request = request.into_inner();
        let vpc = self
            .0
            .get_vpc(&ObjectRef {
                nico_id: request.nico_vpc_id,
                handle: request.handle,
            })
            .await?
            .ok_or_else(|| Status::not_found("no such VPC"))?;
        Ok(Response::new(vpc.into()))
    }

    async fn list_vpcs(
        &self,
        _: Request<pb::ListVpcsRequest>,
    ) -> Result<Response<pb::ListVpcsResponse>, Status> {
        let vpcs = self.0.list_vpcs().await?;
        Ok(Response::new(pb::ListVpcsResponse {
            vpcs: vpcs.into_iter().map(Into::into).collect(),
        }))
    }

    async fn ensure_segment(
        &self,
        request: Request<pb::EnsureSegmentRequest>,
    ) -> Result<Response<pb::Segment>, Status> {
        let request = request.into_inner();
        let segment: SegmentSpec = required("segment", request.segment)?.try_into()?;
        let segment = self.0.ensure_segment(&segment, &request.request_id).await?;
        Ok(Response::new(segment.into()))
    }

    async fn delete_segment(
        &self,
        request: Request<pb::DeleteSegmentRequest>,
    ) -> Result<Response<pb::DeleteSegmentResponse>, Status> {
        let request = request.into_inner();
        let segment = ObjectRef {
            nico_id: request.nico_segment_id,
            handle: request.handle,
        };
        self.0.delete_segment(&segment, &request.request_id).await?;
        Ok(Response::new(pb::DeleteSegmentResponse {}))
    }

    async fn get_segment(
        &self,
        request: Request<pb::GetSegmentRequest>,
    ) -> Result<Response<pb::Segment>, Status> {
        let request = request.into_inner();
        let segment = self
            .0
            .get_segment(&ObjectRef {
                nico_id: request.nico_segment_id,
                handle: request.handle,
            })
            .await?
            .ok_or_else(|| Status::not_found("no such segment"))?;
        Ok(Response::new(segment.into()))
    }

    async fn list_segments(
        &self,
        request: Request<pb::ListSegmentsRequest>,
    ) -> Result<Response<pb::ListSegmentsResponse>, Status> {
        let vpc = request.into_inner().nico_vpc_id;
        let segments = self.0.list_segments(vpc.as_deref()).await?;
        Ok(Response::new(pb::ListSegmentsResponse {
            segments: segments.into_iter().map(Into::into).collect(),
        }))
    }

    async fn ensure_endpoint(
        &self,
        request: Request<pb::EnsureEndpointRequest>,
    ) -> Result<Response<pb::Endpoint>, Status> {
        let request = request.into_inner();
        let endpoint: EndpointSpec = required("endpoint", request.endpoint)?.try_into()?;
        let endpoint = self
            .0
            .ensure_endpoint(&endpoint, &request.request_id)
            .await?;
        Ok(Response::new(endpoint.into()))
    }

    async fn delete_endpoint(
        &self,
        request: Request<pb::DeleteEndpointRequest>,
    ) -> Result<Response<pb::DeleteEndpointResponse>, Status> {
        let request = request.into_inner();
        let endpoint = ObjectRef {
            nico_id: request.nico_endpoint_id,
            handle: request.handle,
        };
        self.0
            .delete_endpoint(&endpoint, &request.request_id)
            .await?;
        Ok(Response::new(pb::DeleteEndpointResponse {}))
    }

    async fn get_endpoint(
        &self,
        request: Request<pb::GetEndpointRequest>,
    ) -> Result<Response<pb::Endpoint>, Status> {
        let request = request.into_inner();
        let endpoint = self
            .0
            .get_endpoint(&ObjectRef {
                nico_id: request.nico_endpoint_id,
                handle: request.handle,
            })
            .await?
            .ok_or_else(|| Status::not_found("no such endpoint"))?;
        Ok(Response::new(endpoint.into()))
    }

    async fn list_endpoints(
        &self,
        request: Request<pb::ListEndpointsRequest>,
    ) -> Result<Response<pb::ListEndpointsResponse>, Status> {
        let segment = request.into_inner().nico_segment_id;
        let endpoints = self.0.list_endpoints(segment.as_deref()).await?;
        Ok(Response::new(pb::ListEndpointsResponse {
            endpoints: endpoints.into_iter().map(Into::into).collect(),
        }))
    }
}

impl From<Status> for NetworkProviderError {
    fn from(status: Status) -> Self {
        let message = status.message().to_owned();
        match status.code() {
            Code::Unimplemented => Self::Unsupported(message),
            Code::NotFound => Self::NotFound(message),
            Code::FailedPrecondition => Self::FailedPrecondition(message),
            Code::InvalidArgument => Self::Invalid(message),
            Code::PermissionDenied => Self::PermissionDenied(message),
            Code::ResourceExhausted => Self::Exhausted(message),
            // The contract defines no other code, so the rest come from the transport or a
            // failing agent and are retried.
            code => Self::Unavailable(format!("{code:?}: {message}")),
        }
    }
}
