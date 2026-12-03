# network-provider-sim

Serves the in-memory network provider from `carbide-network-provider` over the
`network_provider.v1alpha1` contract with mTLS, so NICo can run against an
External VPC provider without a fabric. Segment and delegated prefixes are
carved from the pools given on the command line, endpoint addresses from their
segment, and every change takes `--realize-delay` to be realized. State is kept
in memory for the life of the process.

```sh
network-provider-sim \
  --server-cert server.crt --server-key server-key.pem --client-ca nico-ca.crt \
  --ipv4-pool 10.10.0.0/16 --ipv6-pool fd00:10::/48 --realize-delay 2s
```

The agent listens on `127.0.0.1:50051` unless `--listen` says otherwise, and
accepts clients whose certificate is signed by `--client-ca`. Without
`--ipv6-pool` it does not declare `ipv6`. It maps any host interface.

## Admin endpoint

A plain HTTP endpoint on `--admin-listen` (default `127.0.0.1:50052`) lets test
scripts inject faults and read the state. It has no authentication, so keep it
on loopback.

| Request | Effect |
| --- | --- |
| `POST /fail/{count}` | The next `count` calls fail with `UNAVAILABLE` before they take effect. |
| `POST /lose/{count}` | The next `count` calls take effect, then fail with `UNAVAILABLE`, as if the response was lost. |
| `POST /pause` | Changes stay pending until `/resume`. |
| `POST /resume` | Changes whose delay has passed are realized on the next call. |
| `GET /state` | The VPCs, segments and endpoints as List reports them, and every change made to the fabric with the request id that caused it, as JSON. |
